"""Integrations domain: pnpm, herdr, source-repo hooks, and Zotero profile."""

from __future__ import annotations

import contextlib
import fcntl
import json
import os
import re
import subprocess
import tempfile
from collections.abc import Callable
from configparser import ConfigParser
from configparser import Error as ConfigParserError
from fnmatch import fnmatchcase
from pathlib import Path
from typing import Any
from zipfile import BadZipFile, ZipFile

from .common import (
    DomainOutcome,
    ReconcileContext,
    atomic_write_text,
    cmd_err,
    error_item_record,
    resolve_tool,
    run_checked,
    run_cmd,
    sha256_file,
)


def _tool_selection_state(ctx: ReconcileContext, tool_id: str) -> tuple[bool, bool]:
    """Return (should_run, strictly_selected) for a mise-managed integration tool."""
    selection = ctx.config.get("selection")
    if isinstance(selection, dict) and isinstance(selection.get("mise"), list):
        selected = tool_id in selection["mise"]
        return selected, selected
    # Minimal synthetic configs without `selection` only run opportunistically on dev/agents hosts.
    return (ctx.has_bundle("dev") or ctx.has_bundle("agents")), False


def _reconcile_pnpm(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> bool:
    should_run, strictly_selected = _tool_selection_state(ctx, "pnpm")
    if not should_run:
        return False
    pnpm = resolve_tool("pnpm", ctx.env, ctx.home)
    if not pnpm:
        if strictly_selected:
            if ctx.dry_run:
                actions.append("configure pnpm after mise install")
                return True
            issues.append("pnpm: selected in mise catalog but executable not found")
            return True
        return False

    pnpm_home = Path(ctx.env.get("PNPM_HOME") or (ctx.xdg_data / "pnpm"))
    bin_dir = pnpm_home / "bin"
    env = {**ctx.env, "PNPM_HOME": str(pnpm_home)}
    path_parts = [p for p in env.get("PATH", "").split(os.pathsep) if p]
    if str(bin_dir) not in path_parts:
        env["PATH"] = os.pathsep.join([str(bin_dir), *path_parts])

    if not ctx.dry_run:
        bin_dir.mkdir(parents=True, exist_ok=True)

    cur_bin = run_cmd([pnpm, "config", "get", "global-bin-dir"], env=env, timeout=10)
    if (cur_bin.returncode != 0 or (cur_bin.stdout or "").strip() != str(bin_dir)) and (
        ctx.dry_run
        or run_checked(ctx, [pnpm, "config", "set", "global-bin-dir", str(bin_dir)], "pnpm: could not set global-bin-dir", issues, warn_prefix=None, env=env, timeout=10)
    ):
        actions.append(f"pnpm global-bin-dir -> {bin_dir}")

    root_res = run_cmd([pnpm, "root", "--global"], env=env, timeout=10)
    global_root = (root_res.stdout or "").strip() if root_res.returncode == 0 else ""
    if root_res.returncode != 0 or not global_root:
        detail = cmd_err(root_res)
        msg = f"pnpm: `pnpm root --global` failed (exit {root_res.returncode})"
        issues.append(f"{msg}: {detail}" if detail else msg)
        return True

    ws_path = Path(global_root) / "pnpm-workspace.yaml"
    want_ws = "nodeLinker: hoisted\n"
    cur_ws = ""
    if ws_path.is_file():
        with contextlib.suppress(OSError):
            cur_ws = ws_path.read_text(encoding="utf-8")
    if cur_ws != want_ws:
        if ctx.dry_run:
            actions.append(f"write {ws_path} (hoisted)")
        else:
            try:
                ws_path.parent.mkdir(parents=True, exist_ok=True)
                ws_path.write_text(want_ws, encoding="utf-8")
                actions.append(f"pnpm hoisted store at {global_root}")
            except OSError as exc:
                issues.append(f"pnpm: could not write {ws_path}: {exc}")
    return True


def _entries_match(got_list: Any, want_list: list[dict[str, Any]], keys: tuple[str, ...]) -> bool:
    if not isinstance(got_list, list) or len(got_list) != len(want_list):
        return False
    return all(any(isinstance(g, dict) and all(g.get(k) == w.get(k) for k in keys) for g in got_list) for w in want_list)


def _herdr_registry_matches(registry_path: Path, plugin_dir: Path, manifest: dict[str, Any]) -> bool:
    if not registry_path.is_file() or not manifest:
        return False
    try:
        entries = json.loads(registry_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return False
    if not isinstance(entries, list):
        return False
    manifest_path = str(plugin_dir / "herdr-plugin.toml")
    return any(
        isinstance(e, dict)
        and e.get("plugin_id") == str(manifest.get("id") or "")
        and e.get("plugin_root") == str(plugin_dir)
        and e.get("manifest_path") == manifest_path
        and e.get("version") == str(manifest.get("version") or "")
        and e.get("enabled") is True
        and _entries_match(e.get("actions") or [], manifest.get("actions") or [], ("id", "contexts", "command"))
        and _entries_match(e.get("panes") or [], manifest.get("panes") or [], ("id", "placement", "command"))
        for e in entries
    )


def _reconcile_herdr(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> bool:
    should_run, strictly_selected = _tool_selection_state(ctx, "herdr")
    if not should_run:
        return False

    manifest = ctx.config.get("herdr_plugin_manifest") or {}
    plugin_dir = ctx.home / ".local/libexec/dotfiles/herdr-nav-plugin"
    applied = False

    # 1. Maintain ~/.local/bin/herdr pointing directly at the active mise herdr binary.
    mise_bin = resolve_tool("mise", ctx.env, ctx.home)
    real_herdr: Path | None = None
    mise_which_err = ""
    if mise_bin:
        res = run_cmd([mise_bin, "which", "herdr"], env=ctx.env, cwd=ctx.home, timeout=10)
        if res.returncode == 0 and (res.stdout or "").strip():
            cand = Path(os.path.realpath((res.stdout or "").strip()))
            if cand.is_file() and os.access(cand, os.X_OK):
                real_herdr = cand
            elif strictly_selected:
                mise_which_err = f"mise which herdr returned non-executable path {cand}"
        elif strictly_selected:
            detail = cmd_err(res)
            mise_which_err = f"mise which herdr failed (exit {res.returncode})" + (f": {detail}" if detail else "")

    if real_herdr is not None:
        applied = True
        local_link = ctx.home / ".local/bin/herdr"
        try:
            want_target = os.path.relpath(str(real_herdr), str(local_link.parent))
        except ValueError:
            want_target = str(real_herdr)
        if not (local_link.is_symlink() and os.readlink(local_link) == want_target):
            if local_link.exists() and not local_link.is_symlink():
                issues.append(f"herdr: {local_link} is a real file, refusing to replace")
            elif ctx.dry_run:
                actions.append(f"link {local_link} -> {want_target}")
            else:
                local_link.parent.mkdir(parents=True, exist_ok=True)
                if local_link.is_symlink():
                    local_link.unlink()
                local_link.symlink_to(want_target)
                actions.append(f"linked ~/.local/bin/herdr -> {want_target}")

    fallback_herdr = resolve_tool("herdr", ctx.env, ctx.home)
    broken_local_shim = bool(
        strictly_selected and mise_bin and real_herdr is None and fallback_herdr
        and Path(fallback_herdr).parent == ctx.home / ".local/share/mise/shims"
    )
    herdr_bin = str(real_herdr) if real_herdr else fallback_herdr
    if not herdr_bin or broken_local_shim:
        if strictly_selected:
            if ctx.dry_run and not broken_local_shim:
                actions.append("link herdr binary and plugin after mise install")
                return True
            issues.append(f"herdr: {mise_which_err}" if mise_which_err else "herdr: selected in mise catalog but executable not found")
            return True
        return applied

    # 2. Ensure the local Herdr navigation plugin matches herdr-plugin.toml.
    if ("herdr_plugin_manifest" in ctx.config and not manifest) or not (plugin_dir / "herdr-plugin.toml").is_file():
        return applied or strictly_selected
    applied = True
    if _herdr_registry_matches(ctx.xdg_config / "herdr/plugins.json", plugin_dir, manifest):
        return applied
    if ctx.dry_run:
        actions.append(f"herdr plugin link {plugin_dir}")
        return applied

    if run_checked(ctx, [herdr_bin, "plugin", "link", str(plugin_dir)], "herdr plugin link failed", issues, warn_prefix=None, timeout=15):
        actions.append("linked herdr navigation plugin")
    return applied


def _git_repo_common_dir(ctx: ReconcileContext, git_bin: str, repo: Path) -> Path | None:
    if repo.is_symlink() or not repo.is_dir():
        return None
    try:
        st = repo.stat()
    except OSError:
        return None
    if st.st_uid != os.getuid():
        return None
    top = run_cmd([git_bin, "-C", str(repo), "rev-parse", "--show-toplevel"], env=ctx.env, timeout=10)
    if top.returncode != 0 or not (top.stdout or "").strip():
        return None
    try:
        if Path((top.stdout or "").strip()).resolve() != repo.resolve():
            return None
    except OSError:
        return None
    cdir = run_cmd([git_bin, "-C", str(repo), "rev-parse", "--git-common-dir"], env=ctx.env, timeout=10)
    if cdir.returncode != 0 or not (cdir.stdout or "").strip():
        return None
    raw = Path((cdir.stdout or "").strip())
    resolved = (raw if raw.is_absolute() else repo / raw).resolve()
    try:
        if resolved.stat().st_uid != os.getuid():
            return None
    except OSError:
        return None
    return resolved


def _git_hook_path(ctx: ReconcileContext, git_bin: str, src: Path, common_dir: Path, hook_name: str) -> Path | None:
    res = run_cmd([git_bin, "-C", str(src), "rev-parse", "--git-path", f"hooks/{hook_name}"], env=ctx.env, timeout=10)
    hook = Path((res.stdout or "").strip()) if res.returncode == 0 else src / f".git/hooks/{hook_name}"
    if not hook.is_absolute():
        hook = src / hook
    try:
        resolved_parent = hook.parent.resolve()
        if not resolved_parent.is_relative_to(common_dir):
            return None
    except OSError:
        return None
    return hook


def _reconcile_git_repo(
    ctx: ReconcileContext,
    git_bin: str,
    repo: Path,
    *,
    label: str,
    digest_key: str,
    want_pc_digest: str,
    manage_textconv: bool,
    out_digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> bool:
    common_dir = _git_repo_common_dir(ctx, git_bin, repo)
    if common_dir is None:
        return False

    applied = False
    if manage_textconv:
        identity = ctx.home / str((ctx.config.get("secrets") or {}).get("ageIdentity") or ".config/chezmoi/key.txt")
        want_textconv = f"{resolve_tool('chezmoi', ctx.env, ctx.home) or 'chezmoi'} decrypt"
        cur_tc = run_cmd([git_bin, "-C", str(repo), "config", "--local", "--get", "diff.age.textconv"], env=ctx.env, timeout=10)
        if cur_tc.returncode not in (0, 1):
            applied = True
            detail = cmd_err(cur_tc)
            msg = f"{label}: could not read local diff.age.textconv in {repo}"
            issues.append(f"{msg}: {detail}" if detail else msg)
        elif identity.is_file():
            applied = True
            if cur_tc.returncode != 0 or (cur_tc.stdout or "").strip() != want_textconv:
                if ctx.dry_run:
                    actions.append(f"git config diff.age.textconv ({label})")
                elif run_checked(
                    ctx, [git_bin, "-C", str(repo), "config", "--local", "diff.age.textconv", want_textconv],
                    f"{label}: could not set diff.age.textconv in {repo}", issues, warn_prefix=None, timeout=10,
                ):
                    actions.append(f"configured git diff.age.textconv ({label})")
        elif cur_tc.returncode == 0 and (cur_tc.stdout or "").strip():
            applied = True
            if ctx.dry_run:
                actions.append(f"git config --unset diff.age.textconv ({label})")
            elif run_checked(
                ctx, [git_bin, "-C", str(repo), "config", "--local", "--unset", "diff.age.textconv"],
                f"{label}: could not unset diff.age.textconv in {repo}", issues, warn_prefix=None, timeout=10,
            ):
                actions.append(f"unset git diff.age.textconv ({label})")

    pre_commit = resolve_tool("pre-commit", ctx.env, ctx.home)
    pc_hook = _git_hook_path(ctx, git_bin, repo, common_dir, "pre-commit")
    if pre_commit and (repo / ".pre-commit-config.yaml").is_file() and pc_hook is not None:
        applied = True
        if not pc_hook.is_file() or out_digests.get(digest_key) != want_pc_digest:
            if ctx.dry_run:
                actions.append("pre-commit install" if label == "source-repo" else f"pre-commit install ({label})")
            elif run_checked(
                ctx, [pre_commit, "install"], f"{label}: pre-commit install failed in {repo}",
                issues, warn_prefix=None, cwd=repo, timeout=30,
            ):
                out_digests[digest_key] = want_pc_digest
                actions.append("installed pre-commit hooks" if label == "source-repo" else f"installed pre-commit hooks ({label})")

    pp_hook = _git_hook_path(ctx, git_bin, repo, common_dir, "pre-push")
    target = repo / ".github/scripts/check-secrets.py"
    if target.is_file() and pp_hook is not None:
        applied = True
        if pp_hook.is_symlink() and os.readlink(pp_hook) == str(target):
            pass
        elif pp_hook.exists() or pp_hook.is_symlink():
            ctx.warn(f"{label}: an unrelated pre-push hook exists; leaving it unchanged")
        elif ctx.dry_run:
            actions.append(f"link {pp_hook} -> {target}")
        else:
            try:
                pp_hook.parent.mkdir(parents=True, exist_ok=True)
                pp_hook.symlink_to(target)
                actions.append("installed pre-push secret hook" if label == "source-repo" else f"installed pre-push secret hook ({label})")
            except OSError as exc:
                issues.append(f"{label}: could not install pre-push hook ({exc})")
    return applied


def _reconcile_source_repo(
    ctx: ReconcileContext,
    prev_state: dict[str, Any],
    actions: list[str],
    issues: list[str],
) -> tuple[dict[str, str], bool]:
    """Configure git diff.age.textconv, pre-commit hooks, and pre-push secret hooks."""
    src_raw = str(ctx.config.get("working_tree") or ctx.config.get("source_dir") or "").strip()
    out_digests = dict(prev_state.get("source_repo_digests") or {})
    git_bin = resolve_tool("git", ctx.env, ctx.home)
    if not git_bin:
        return out_digests, False

    applied = False
    if src_raw:
        want_pc_digest = str((ctx.config.get("digests") or {}).get("pre_commit_config") or "")
        applied |= _reconcile_git_repo(
            ctx, git_bin, Path(src_raw),
            label="source-repo", digest_key="pre_commit_config", want_pc_digest=want_pc_digest,
            manage_textconv=True, out_digests=out_digests, actions=actions, issues=issues,
        )

    # Also protect an attached private overlay repository (where encrypted .age files live).
    if not ctx.private.is_symlink() and ctx.private.is_dir():
        priv_pc = ctx.private / ".pre-commit-config.yaml"
        priv_digest = sha256_file(priv_pc) if priv_pc.is_file() else ""
        applied |= _reconcile_git_repo(
            ctx, git_bin, ctx.private,
            label="private-overlay", digest_key="private_pre_commit_config", want_pc_digest=priv_digest,
            manage_textconv=True, out_digests=out_digests, actions=actions, issues=issues,
        )

    return out_digests, applied


def _zotero_profile(home: Path) -> Path:
    root = home / ".zotero/zotero"
    profiles = ConfigParser(interpolation=None)
    with (root / "profiles.ini").open(encoding="utf-8") as handle:
        profiles.read_file(handle)
    sections = [s for s in profiles.sections() if s.startswith("Profile")]
    choices = [s for s in sections if profiles.getboolean(s, "Default", fallback=False)] or sections
    if len(choices) != 1:
        raise ValueError("cannot identify the default profile")
    section = choices[0]
    path = Path(profiles.get(section, "Path"))
    if profiles.getboolean(section, "IsRelative", fallback=True):
        if path.is_absolute() or ".." in path.parts or path == Path("."):
            raise ValueError("invalid relative profile path")
        path = root / path
    if not path.is_absolute() or not path.is_dir():
        raise ValueError("default profile directory does not exist")
    return path.resolve()


@contextlib.contextmanager
def _profile_lock(profile: Path):
    fd = os.open(profile / ".parentlock", os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "wb") as lock:
        fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def _download_plugin(ctx: ReconcileContext, plugin_id: str, spec: dict[str, str], path: Path) -> None:
    env = {**ctx.env, "GH_HOST": "github.com", "GH_PROMPT_DISABLED": "1", "GH_NO_UPDATE_NOTIFIER": "1"}

    def release(command: str, *args: str) -> str:
        result = run_cmd(["gh", "release", command, "--repo", spec["repo"], *args], env=env, cwd=ctx.home, timeout=120)
        if result.returncode:
            raise ValueError(f"gh release {command} failed; check network and `gh auth login`")
        return result.stdout

    info = json.loads(release("view", "--json", "tagName,assets"))
    matches = [a for a in info["assets"] if fnmatchcase(a["name"], spec["asset"])]
    if len(matches) != 1:
        raise ValueError("expected exactly one matching release asset")
    asset = matches[0]
    digest = asset.get("digest") or ""
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError("missing GitHub SHA-256")
    release("download", "--pattern", asset["name"], "--output", str(path), "--", info["tagName"])
    if digest != "sha256:" + sha256_file(path):
        raise ValueError("GitHub SHA-256 mismatch")
    with ZipFile(path) as package:
        manifest = json.loads(package.read("manifest.json"))
    app = manifest["applications"]["zotero"]
    if app["id"] != plugin_id or not manifest["version"] or not app["update_url"].startswith("https://"):
        raise ValueError("unexpected plugin ID or invalid update metadata")


def _installed_plugins(profile: Path, pending: set[str]) -> set[str]:
    extensions = profile / "extensions"
    if extensions.is_symlink():
        raise ValueError("refusing symlinked extensions directory")
    found = {key for key in pending if any(os.path.lexists(extensions / name) for name in (key, key + ".xpi"))}
    registry = profile / "extensions.json"
    if found != pending and registry.is_file():
        addons = json.loads(registry.read_text(encoding="utf-8"))["addons"]
        found.update(pending.intersection(addon["id"] for addon in addons))
    return found


def _bootstrap_plugins(ctx: ReconcileContext, profile: Path, actions: list[str], issues: list[str]) -> bool:
    specs = ctx.config.get("zotero_plugins", {})
    receipt = profile / ".dotfiles-bootstrap.json"
    if receipt.is_symlink():
        raise ValueError("refusing symlinked bootstrap record")
    records = json.loads(receipt.read_text(encoding="utf-8"))["plugins"] if receipt.exists() else []
    if not isinstance(records, list) or not all(isinstance(key, str) and key for key in records):
        raise ValueError("invalid Zotero bootstrap record")
    done = set(records)
    pending = specs.keys() - done
    if not pending:
        return False
    if any(not re.fullmatch(r"[A-Za-z0-9._+-]+@[A-Za-z0-9.-]+", key) for key in pending):
        raise ValueError("invalid Zotero plugin ID")

    def remember(ids: set[str]) -> None:
        done.update(ids)
        atomic_write_text(receipt, json.dumps({"plugins": sorted(done)}) + "\n")

    if ctx.dry_run:
        installed = _installed_plugins(profile, pending)
        if not ctx.no_externals:
            actions.extend(f"bootstrap Zotero plugin {specs[k]['name']}" for k in sorted(pending - installed))
        return False

    with _profile_lock(profile):
        existing = _installed_plugins(profile, pending)
        if existing:
            remember(existing)
            actions.append(f"recorded {len(existing)} existing Zotero plugin(s)")
    remaining = pending - existing
    if ctx.no_externals:
        return bool(remaining)

    # Don't block a concurrent Zotero launch on network I/O; recheck under the lock before publishing.
    for key in sorted(remaining):
        spec = specs[key]
        try:
            with tempfile.TemporaryDirectory(dir=profile, prefix=".dotfiles-xpi-") as tmp:
                package = Path(tmp) / "plugin.xpi"
                _download_plugin(ctx, key, spec, package)
                with _profile_lock(profile):
                    if not _installed_plugins(profile, {key}):
                        target = profile / "extensions" / f"{key}.xpi"
                        target.parent.mkdir(exist_ok=True)
                        os.link(package, target)
                        actions.append(f"installed {spec['name']}")
                        ctx.log(f"Zotero: enable {spec['name']} in Tools → Plugins")
                    remember({key})
        except BlockingIOError:
            raise
        except (OSError, subprocess.TimeoutExpired, ValueError, KeyError, TypeError, AttributeError, BadZipFile, RuntimeError) as exc:
            issues.append(f"Zotero plugin {key}: {exc}")
    return False


def _reconcile_zotero(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> tuple[str | None, str | None, str | None]:
    before = len(issues)
    try:
        profile = _zotero_profile(ctx.home)
    except (OSError, ConfigParserError, ValueError) as exc:
        issues.append(f"Zotero profile unavailable: {exc}")
        return ("zotero_profile_missing", "Zotero profile unavailable", "Open Zotero once, close it, then run `dotfiles sync`")

    shared = ctx.xdg_config / "dotfiles/zotero-user.js"
    user_js = profile / "user.js"
    externals_skipped = False
    try:
        if not shared.is_file():
            raise ValueError("shared Zotero preferences missing")
        if not (user_js.is_symlink() or user_js.exists()):
            if not ctx.dry_run:
                with _profile_lock(profile):
                    user_js.symlink_to(shared)
            actions.append(f"link {user_js} -> {shared}")
        elif not user_js.is_symlink() or user_js.resolve() != shared.resolve():
            ctx.warn(f"zotero setup: {user_js} already exists; left it unchanged")
        externals_skipped = _bootstrap_plugins(ctx, profile, actions, issues)
    except BlockingIOError:
        return ("zotero_locked", "Zotero is running", "Close Zotero and run `dotfiles sync`")
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as exc:
        issues.append(f"Zotero setup: {exc}")

    if len(issues) != before:
        return ("zotero_plugin_failed", issues[before], "Resolve the issue and run `dotfiles sync`")
    if externals_skipped:
        return ("zotero_externals_skipped", "Zotero plugins skipped (--no-externals)", "Run `dotfiles sync` without `--no-externals`")
    return (None, None, None)


def _seed_theme(root: Path) -> None:
    current = root / "current"
    catalog = root / "catalog.json"
    if root.is_symlink() or current.is_symlink() or current.exists() or catalog.is_symlink() or not catalog.is_file():
        return
    try:
        data = json.loads(catalog.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return
    slug = data.get("default_theme") if isinstance(data, dict) else None
    if not isinstance(slug, str) or not re.fullmatch(r"[a-z0-9][a-z0-9-]*", slug):
        return
    pack = root / "packs" / slug
    if not pack.parent.is_symlink() and not pack.is_symlink() and pack.is_dir():
        # symlink(2) publishes atomically with no replacement, even if the
        # activator wins the race. A normal rename would overwrite its choice.
        with contextlib.suppress(FileExistsError):
            current.symlink_to(f"packs/{slug}")


def reconcile_integrations(
    ctx: ReconcileContext,
    prev_entry: dict[str, Any] | None = None,
    only: set[str] | None = None,
) -> DomainOutcome:
    """Reconcile pnpm, herdr, source repo, and Zotero profile."""
    prev_state = (prev_entry or {}).get("state") or {}
    actions: list[str] = []
    fatal_issues: list[str] = []
    zotero_issues: list[str] = []
    new_state = {k: v for k, v in prev_state.items() if k not in ("zotero_status", "zotero_reason")}
    raw_prev_items = prev_state.get("items")
    items: dict[str, dict[str, Any]] = (
        {str(k): dict(v) for k, v in raw_prev_items.items() if isinstance(v, dict)} if isinstance(raw_prev_items, dict) else {}
    )
    run_all = only is None
    if run_all and ctx.trigger == "chezmoi" and not ctx.dry_run:
        _seed_theme(ctx.xdg_config / "dotfiles/themes")
    if not run_all and not items and isinstance(prev_entry, dict) and prev_entry.get("status") == "deferred":
        # Preserve legacy pre-items deferred state (e.g. Zotero) across scoped runs.
        items["zotero"] = {
            "status": "deferred",
            "summary": str(prev_entry.get("summary") or "Zotero setup deferred"),
            "reason": str(prev_entry.get("reason") or "zotero_deferred"),
            "retry_hint": str(prev_entry.get("retry_hint") or "Run `dotfiles sync`"),
            "issues": list(prev_entry.get("issues") or []),
        }

    applied = False

    def _run_item(key: str, fn: Callable[[list[str]], bool]) -> None:
        nonlocal applied
        if not (run_all or key in (only or ())):
            return
        item_issues: list[str] = []
        item_applied = fn(item_issues)
        if item_issues:
            applied = True
            fatal_issues.extend(item_issues)
            items[key] = error_item_record(item_issues, reason="integration_failed")
        elif item_applied:
            applied = True
            items[key] = {"status": "ok"}
        else:
            items.pop(key, None)

    _run_item("pnpm", lambda iss: _reconcile_pnpm(ctx, actions, iss))
    _run_item("herdr", lambda iss: _reconcile_herdr(ctx, actions, iss))

    def _source_repo_step(iss: list[str]) -> bool:
        sr_digests, sr_applied = _reconcile_source_repo(ctx, prev_state, actions, iss)
        new_state["source_repo_digests"] = sr_digests
        return sr_applied

    _run_item("source_repo", _source_repo_step)

    zotero_reason = zotero_summary = zotero_hint = None
    if run_all:
        if ctx.has_bundle("desktop"):
            applied = True
            zotero_reason, zotero_summary, zotero_hint = _reconcile_zotero(ctx, actions, zotero_issues)
            for issue in zotero_issues:
                ctx.warn(issue)
            items["zotero"] = (
                {
                    "status": "deferred",
                    "summary": zotero_summary or "Zotero setup deferred",
                    "reason": zotero_reason,
                    "retry_hint": zotero_hint or "Resolve the issue and run `dotfiles sync`",
                    "issues": list(zotero_issues),
                }
                if zotero_reason is not None
                else {"status": "ok"}
            )
        else:
            items.pop("zotero", None)

    new_state["items"] = items
    if fatal_issues:
        for issue in fatal_issues:
            ctx.warn(issue)
        return DomainOutcome(
            "integrations",
            status="error",
            summary=fatal_issues[0] if len(fatal_issues) == 1 else f"{len(fatal_issues)} integration error(s)",
            reason="integration_failed",
            retry_hint="Resolve the issue and run `dotfiles sync`",
            actions=actions,
            issues=[*fatal_issues, *zotero_issues],
            state=new_state,
        )
    if zotero_reason is not None:
        return DomainOutcome(
            "integrations",
            status="deferred",
            summary=zotero_summary or "Zotero setup deferred",
            reason=zotero_reason,
            retry_hint=zotero_hint or "Resolve the issue and run `dotfiles sync`",
            actions=actions,
            issues=zotero_issues,
            state=new_state,
        )
    if not applied and not actions:
        return DomainOutcome("integrations", status="ok", summary="up to date", reason="not_selected", actions=actions, state=new_state)
    return DomainOutcome("integrations", status="ok", summary=", ".join(actions) if actions else "up to date", actions=actions, state=new_state)
