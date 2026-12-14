"""Sheldon layer adapter: XDG-aware read-only `git ls-remote` probe and strictly-scoped apply."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path
import time
from typing import Callable

from ..model import (
    ApprovedOp,
    Change,
    GITHUB_REMOTE_RE,
    LayerProbe,
    LayerResult,
    PlanItem,
    TargetCatalog,
    UpgradeFilter,
)
from ..runner import run_cmd, tail_output, which, xdg_data_home


def _plugin_dir(name: str, catalog: TargetCatalog, env: dict[str, str]) -> Path | None:
    d = catalog.sheldon_dirs.get(name)
    if d and d.is_dir():
        return d
    # Fallback scan under $XDG_DATA_HOME/sheldon/repos/
    repos_root = xdg_data_home(env) / "sheldon/repos"
    if repos_root.is_dir():
        for match in repos_root.rglob(name):
            if match.is_dir() and (match / ".git").exists():
                return match
    return None


def _github_compare_url(remote_url: str, old_sha: str, new_sha: str) -> str | None:
    m = GITHUB_REMOTE_RE.match(remote_url.strip())
    if not m:
        return None
    owner, repo = m.group(1), m.group(2)
    return f"https://github.com/{owner}/{repo}/compare/{old_sha[:7]}...{new_sha[:7]}"


def _probe_one_plugin(
    git_bin: str,
    env: dict[str, str],
    name: str,
    repo_dir: Path | None,
) -> tuple[str, PlanItem | None, str | None]:
    if repo_dir is None or not repo_dir.is_dir():
        return name, None, "plugin checkout not found (run `sheldon lock`)"

    rc_head, out_head, err_head = run_cmd(
        [git_bin, "-C", str(repo_dir), "rev-parse", "HEAD"], env, timeout=10.0
    )
    if rc_head != 0 or not out_head.strip():
        return name, None, err_head.strip() or "git rev-parse HEAD failed"
    local_sha = out_head.strip()

    rc_rem, out_rem, err_rem = run_cmd(
        [git_bin, "-C", str(repo_dir), "remote", "get-url", "origin"], env, timeout=10.0
    )
    remote_url = out_rem.strip() if rc_rem == 0 else ""

    # Determine upstream ref: current branch if attached, otherwise remote HEAD
    rc_br, out_br, _ = run_cmd(
        [git_bin, "-C", str(repo_dir), "symbolic-ref", "--short", "-q", "HEAD"], env, timeout=10.0
    )
    branch = out_br.strip() if rc_br == 0 else ""
    ref_spec = f"refs/heads/{branch}" if branch else "HEAD"

    rc_ls, out_ls, err_ls = run_cmd(
        [git_bin, "-C", str(repo_dir), "ls-remote", "origin", ref_spec], env, timeout=20.0
    )
    resolved_ref = ref_spec
    if rc_ls != 0 or not out_ls.strip():
        # Retry HEAD if branch ref didn't exist on remote
        if ref_spec != "HEAD":
            resolved_ref = "HEAD"
            rc_ls, out_ls, err_ls = run_cmd(
                [git_bin, "-C", str(repo_dir), "ls-remote", "origin", "HEAD"], env, timeout=20.0
            )
        if rc_ls != 0 or not out_ls.strip():
            return name, None, err_ls.strip() or f"git ls-remote origin {ref_spec} failed"

    remote_sha = out_ls.splitlines()[0].split()[0].strip()
    if not remote_sha or remote_sha == local_sha:
        return name, None, None

    compare_url = _github_compare_url(remote_url, local_sha, remote_sha) if remote_url else None
    item = PlanItem(
        layer="sheldon",
        id=name,
        backend_id=name,
        old=local_sha[:7],
        new=remote_sha[:7],
        status="available",
        kind="zsh",
        bump="git",
        release_url=compare_url,
        default_selected=True,
        planned_ref=resolved_ref,
        planned_commit=remote_sha,
    )
    return name, item, None


def probe_sheldon(
    env: dict[str, str],
    catalog: TargetCatalog,
    filt: UpgradeFilter,
    *,
    on_progress: Callable[[str], None] | None = None,
) -> LayerProbe:
    started = time.monotonic()
    sheldon_bin = which("sheldon", env)
    if not sheldon_bin:
        return LayerProbe("sheldon", "skipped", time.monotonic() - started, summary="sheldon not installed")

    git_bin = which("git", env)
    plugins = [e.id for e in catalog.by_layer("sheldon") if filt.allows("sheldon", e.id)]
    if not plugins:
        return LayerProbe("sheldon", "ok", time.monotonic() - started, summary="0 matching plugins")

    if not git_bin:
        return LayerProbe(
            "sheldon",
            "error",
            time.monotonic() - started,
            attempted_count=len(plugins),
            failed_count=len(plugins),
            summary="git not installed",
            error_output="git executable not found on PATH",
        )

    items: list[PlanItem] = []
    failed_count = 0
    errors: list[str] = []
    completed = 0
    total = len(plugins)

    workers = min(6, total)
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futs = {
            pool.submit(_probe_one_plugin, git_bin, env, name, _plugin_dir(name, catalog, env)): name
            for name in plugins
        }
        for fut in as_completed(futs):
            pname, maybe_item, err = fut.result()
            completed += 1
            if on_progress:
                on_progress(f"checking {completed}/{total} ({pname})")
            if err:
                failed_count += 1
                errors.append(f"{pname}: {err}")
                items.append(
                    PlanItem(
                        layer="sheldon",
                        id=pname,
                        backend_id=pname,
                        old="-",
                        new=None,
                        status="failed",
                        kind="zsh",
                        note=err.splitlines()[0][:80],
                        default_selected=False,
                    )
                )
            elif maybe_item is not None:
                items.append(maybe_item)

    items.sort(key=lambda it: it.id)
    up_to_date = max(0, total - len(items))
    status = "warn" if failed_count > 0 else "ok"
    return LayerProbe(
        layer="sheldon",
        status=status,
        elapsed=time.monotonic() - started,
        items=items,
        attempted_count=total,
        up_to_date_count=up_to_date,
        failed_count=failed_count,
        notes=[f"{failed_count} sheldon probe(s) failed"] if failed_count else [],
        error_output="\n".join(errors),
    )


def _update_single_plugin_git(
    git_bin: str,
    env: dict[str, str],
    repo_dir: Path,
    *,
    planned_ref: str | None = None,
    planned_commit: str | None = None,
) -> tuple[Change | None, str | None]:
    rc_before, out_before, err_before = run_cmd(
        [git_bin, "-C", str(repo_dir), "rev-parse", "HEAD"], env, timeout=10.0
    )
    if rc_before != 0:
        return None, err_before.strip() or "git rev-parse HEAD failed"
    old_sha = out_before.strip()

    rc_br, out_br, _ = run_cmd(
        [git_bin, "-C", str(repo_dir), "symbolic-ref", "--short", "-q", "HEAD"], env, timeout=10.0
    )
    branch = out_br.strip() if rc_br == 0 else ""

    # Fetch the exact intended ref (never ambiguous bare `git fetch origin` on detached HEAD)
    fetch_ref = planned_ref or (f"refs/heads/{branch}" if branch else "HEAD")
    rc_f, out_f, err_f = run_cmd(
        [git_bin, "-C", str(repo_dir), "fetch", "--quiet", "origin", fetch_ref], env, timeout=60.0
    )
    if rc_f != 0:
        return None, tail_output(out_f, err_f, max_lines=4) or f"git fetch origin {fetch_ref} failed"

    rc_fh, out_fh, err_fh = run_cmd(
        [git_bin, "-C", str(repo_dir), "rev-parse", "FETCH_HEAD"], env, timeout=10.0
    )
    if rc_fh != 0 or not out_fh.strip():
        return None, err_fh.strip() or "git rev-parse FETCH_HEAD failed"
    fetched_sha = out_fh.strip()

    # Refuse stale plans: if upstream advanced past the approved commit, require re-probing!
    if planned_commit and fetched_sha != planned_commit:
        return (
            None,
            f"stale plan: upstream advanced to {fetched_sha[:7]} (approved {planned_commit[:7]}); re-run upgrade",
        )
    target_sha = planned_commit or fetched_sha

    # Verify fast-forward relationship for BOTH attached and detached HEAD before mutating checkout
    rc_anc, _, _ = run_cmd(
        [git_bin, "-C", str(repo_dir), "merge-base", "--is-ancestor", "HEAD", target_sha],
        env,
        timeout=10.0,
    )
    if rc_anc != 0:
        return None, f"refusing non-fast-forward update to {target_sha[:7]}"

    if branch:
        rc_m, out_m, err_m = run_cmd(
            [git_bin, "-C", str(repo_dir), "merge", "--ff-only", target_sha], env, timeout=30.0
        )
    else:
        rc_m, out_m, err_m = run_cmd(
            [git_bin, "-C", str(repo_dir), "checkout", "--detach", target_sha], env, timeout=30.0
        )
    if rc_m != 0:
        return None, tail_output(out_m, err_m, max_lines=4) or "git fast-forward failed"

    rc_after, out_after, _ = run_cmd(
        [git_bin, "-C", str(repo_dir), "rev-parse", "HEAD"], env, timeout=10.0
    )
    new_sha = out_after.strip() if rc_after == 0 else old_sha
    if new_sha != old_sha:
        return Change(name=repo_dir.name, old=old_sha[:7], new=new_sha[:7], kind="updated"), None
    return None, None


def apply_sheldon(
    env: dict[str, str],
    catalog: TargetCatalog,
    approved: list[ApprovedOp],
    *,
    verbose: bool = False,
    on_progress: Callable[[str], None] | None = None,
) -> LayerResult:
    """Apply strictly approved sheldon plugin updates selectively.

    NEVER calls unscoped `sheldon lock --update` (which could advance other plugins that
    pushed commits after probing). Always updates each approved plugin checkout to its exact
    approved commit via fast-forward git fetch + `sheldon --non-interactive lock`.
    """
    started = time.monotonic()
    sheldon_bin = which("sheldon", env)
    if not sheldon_bin:
        return LayerResult("sheldon", "skipped", time.monotonic() - started, did_mutate=False, summary="sheldon not installed")
    if not approved:
        return LayerResult("sheldon", "ok", time.monotonic() - started, did_mutate=False, summary="nothing approved")

    git_bin = which("git", env)
    if not git_bin:
        return LayerResult(
            layer="sheldon",
            status="error",
            elapsed=time.monotonic() - started,
            failed_keys=[op.key for op in approved],
            did_mutate=False,
            error_output="git not found on PATH for selective sheldon update",
        )

    changes: list[Change] = []
    failed_keys: list[str] = []
    errors: list[str] = []
    any_updated = False

    for op in approved:
        repo_dir = _plugin_dir(op.id, catalog, env)
        if repo_dir is None:
            # NEVER widen to `sheldon lock --update` on missing plugin checkout!
            failed_keys.append(op.key)
            errors.append(f"{op.id}: plugin checkout missing; refusing unscoped `sheldon lock --update`")
            continue
        if on_progress:
            on_progress(f"updating sheldon:{op.id}...")
        chg, err = _update_single_plugin_git(
            git_bin,
            env,
            repo_dir,
            planned_ref=op.planned_ref,
            planned_commit=op.planned_commit,
        )
        if err:
            failed_keys.append(op.key)
            errors.append(f"{op.id}: {err}")
        elif chg is not None:
            changes.append(Change(name=op.id, old=chg.old, new=chg.new, kind="updated"))
            any_updated = True

    if any_updated:
        if on_progress:
            on_progress("refreshing sheldon lock...")
        rc_lock, out_lock, err_lock = run_cmd(
            [sheldon_bin, "--non-interactive", "lock"],
            env,
            timeout=120.0,
            verbose=verbose,
        )
        if rc_lock != 0:
            errors.append(tail_output(out_lock, err_lock) or f"sheldon lock exited {rc_lock}")

    status = "error" if (failed_keys or errors) else "ok"
    return LayerResult(
        layer="sheldon",
        status=status,
        elapsed=time.monotonic() - started,
        changes=changes,
        failed_keys=failed_keys,
        did_mutate=any_updated,
        error_output="\n".join(errors),
    )
