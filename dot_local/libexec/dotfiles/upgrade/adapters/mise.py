"""Mise layer adapter: read-only probe (normal + cooldown + pinned/track) and partitioned apply."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import re
import time
from typing import Callable
import urllib.error
import urllib.parse
import urllib.request

from ..model import (
    ApprovedOp,
    Change,
    LayerProbe,
    LayerResult,
    PlanItem,
    TargetCatalog,
    UpgradeFilter,
    classify_bump,
    diff_snapshots,
    is_newer_version,
    short_mise_name,
)
from ..runner import resolve_github_token, run_cmd, tail_output, which


def _parse_mise_outdated_json(raw: str) -> dict[str, dict]:
    if not raw.strip():
        return {}
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        return {}
    if isinstance(data, dict):
        return {k: v for k, v in data.items() if isinstance(v, dict)}
    if isinstance(data, list):
        out: dict[str, dict] = {}
        for entry in data:
            if isinstance(entry, dict) and entry.get("name"):
                out[str(entry["name"])] = entry
        return out
    return {}


def _run_mise_outdated(
    mise_bin: str,
    env: dict[str, str],
    *,
    backends: list[str] | None = None,
    bump: bool = False,
    bypass_cooldown: bool = False,
    timeout: float = 90.0,
) -> tuple[int, dict[str, dict], str]:
    sub_env = dict(env)
    if bypass_cooldown:
        sub_env["MISE_MINIMUM_RELEASE_AGE"] = "0"
    base_cmd = [mise_bin, "outdated", "--global", "--json"]
    if bump:
        base_cmd.append("--bump")
    cmd = base_cmd + (backends or [])
    rc, stdout, stderr = run_cmd(cmd, sub_env, timeout=timeout)
    if rc != 0 and ("unexpected argument '--global'" in stderr or "unknown flag" in stderr.lower()):
        alt = [mise_bin, "outdated", "--json"]
        if bump:
            alt.append("--bump")
        alt.extend(backends or [])
        rc, stdout, stderr = run_cmd(alt, sub_env, timeout=timeout)
    if rc != 0:
        return rc, {}, tail_output(stdout, stderr)
    return 0, _parse_mise_outdated_json(stdout), ""


def _github_repo_for_mise_backend(backend: str) -> str | None:
    if ":" not in backend:
        return None
    prefix, rest = backend.split(":", 1)
    if prefix in ("github", "aqua", "ubi"):
        parts = rest.split("/")
        if len(parts) >= 2 and parts[0] and parts[1]:
            return f"{parts[0]}/{parts[1]}"
    return None


def _enrich_github_release(item: PlanItem, env: dict[str, str]) -> None:
    """Best-effort GitHub release date/URL enrichment (respects DOTFILES_UPGRADE_GITHUB_API)."""
    mode = (env.get("DOTFILES_UPGRADE_GITHUB_API") or "auto").strip().lower()
    if mode in ("0", "off", "false", "no"):
        return
    repo = _github_repo_for_mise_backend(item.backend_id)
    if not repo or not item.new:
        return
    token = resolve_github_token(env)
    if mode == "auto" and not token:
        # Avoid unauthenticated GitHub rate limits by default, still attach release link.
        if not item.release_url:
            item.release_url = f"https://github.com/{repo}/releases"
        return
    base_api = (env.get("DOTFILES_GITHUB_API") or "https://api.github.com").rstrip("/")
    candidates = [item.new] if item.new.startswith("v") else [f"v{item.new}", item.new]
    headers = {
        "User-Agent": "dotfiles-upgrade",
        "Accept": "application/vnd.github+json",
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    for tag in candidates:
        url = f"{base_api}/repos/{repo}/releases/tags/{urllib.parse.quote(tag, safe='')}"
        req = urllib.request.Request(url, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=4) as resp:
                data = json.loads(resp.read().decode("utf-8", errors="replace"))
        except (urllib.error.URLError, OSError, json.JSONDecodeError):
            continue
        if isinstance(data, dict):
            pub = data.get("published_at")
            html = data.get("html_url")
            if isinstance(pub, str) and pub:
                item.published_at = pub
            if isinstance(html, str) and html:
                item.release_url = html
            return
    if not item.release_url:
        item.release_url = f"https://github.com/{repo}/releases"


def snapshot_mise(env: dict[str, str], friendly_map: dict[str, str]) -> dict[str, str] | None:
    """Snapshot installed global mise tool versions, or None if unavailable."""
    mise_bin = which("mise", env)
    if not mise_bin:
        return None
    rc, stdout, stderr = run_cmd([mise_bin, "ls", "--global", "--json"], env, timeout=30.0)
    if rc != 0 and ("unexpected argument '--global'" in stderr or "unknown flag" in stderr.lower()):
        rc, stdout, _ = run_cmd([mise_bin, "ls", "--json"], env, timeout=30.0)
    if rc != 0:
        return None
    try:
        data = json.loads(stdout)
    except json.JSONDecodeError:
        return None
    if not isinstance(data, dict):
        return None
    snap: dict[str, str] = {}
    for tool_key, entries in data.items():
        if not isinstance(entries, list):
            continue
        chosen: str | None = None
        for entry in entries:
            if not isinstance(entry, dict):
                continue
            ver = entry.get("version")
            if not ver:
                continue
            if entry.get("active"):
                chosen = str(ver)
                break
            chosen = str(ver)
        if chosen:
            snap[short_mise_name(str(tool_key), friendly_map)] = chosen
    return snap


def probe_mise(
    env: dict[str, str],
    catalog: TargetCatalog,
    filt: UpgradeFilter,
    *,
    now_flag: bool = False,
    on_progress: Callable[[str], None] | None = None,
) -> LayerProbe:
    started = time.monotonic()
    mise_bin = which("mise", env)
    if not mise_bin:
        return LayerProbe("mise", "skipped", time.monotonic() - started, summary="mise not installed")

    all_entries = catalog.by_layer("mise")
    allowed_entries = [e for e in all_entries if filt.allows("mise", e.id)]
    if catalog.authoritative and not allowed_entries:
        return LayerProbe("mise", "ok", time.monotonic() - started, summary="0 matching tools")
    if filt.include.get("mise") is not None:
        backends_arg = [e.backend_id for e in allowed_entries]
        if not backends_arg:
            return LayerProbe("mise", "ok", time.monotonic() - started, summary="0 matching tools")
    else:
        backends_arg = [e.backend_id for e in allowed_entries] if catalog.authoritative else None

    if on_progress:
        on_progress("checking mise outdated...")

    rc_norm, norm_map, err_norm = _run_mise_outdated(
        mise_bin, env, backends=backends_arg, bypass_cooldown=now_flag
    )
    if rc_norm != 0:
        return LayerProbe(
            "mise",
            "error",
            time.monotonic() - started,
            attempted_count=len(allowed_entries),
            failed_count=len(allowed_entries) or 1,
            summary="mise outdated failed",
            error_output=err_norm,
        )

    # Probe with cooldown bypassed to identify cooldown-held updates
    age0_map: dict[str, dict] = {}
    if not now_flag:
        if on_progress:
            on_progress("checking cooldown window...")
        rc_age0, parsed_age0, _ = _run_mise_outdated(
            mise_bin, env, backends=backends_arg, bypass_cooldown=True
        )
        if rc_age0 == 0:
            age0_map = parsed_age0

    # Probe exact/track pinned tools via read-only `--bump` so held-back tools are visible
    pinned_entries = [e for e in allowed_entries if e.policy in ("exact", "track")]
    bump_map: dict[str, dict] = {}
    if pinned_entries:
        if on_progress:
            on_progress("checking pinned/track tools...")
        rc_bump, parsed_bump, _ = _run_mise_outdated(
            mise_bin,
            env,
            backends=[e.backend_id for e in pinned_entries],
            bump=True,
            bypass_cooldown=now_flag,
        )
        if rc_bump == 0:
            bump_map = parsed_bump

    items_by_id: dict[str, PlanItem] = {}
    age_label = catalog.mise_release_age or "1d"

    def _entry_for_backend(backend_key: str) -> tuple[str, str]:
        fid = short_mise_name(backend_key, catalog.mise_friendly)
        entry = catalog.entries.get(("mise", fid))
        return fid, (entry.backend_id if entry else backend_key)

    # 1. Eligible normal outdated items
    for backend_key, info in sorted(norm_map.items()):
        fid, canonical_backend = _entry_for_backend(backend_key)
        if not filt.allows("mise", fid) or not catalog.allows_entry("mise", fid):
            continue
        cur = str(info.get("current") or "-")
        latest = str(info.get("latest") or "")
        if not latest or latest == cur:
            continue
        items_by_id[fid] = PlanItem(
            layer="mise",
            id=fid,
            backend_id=canonical_backend,
            old=cur,
            new=latest,
            status="available",
            kind="cli",
            bump=classify_bump(cur, latest),
            default_selected=True,
        )

    # 2. Cooldown-held items (present in age=0 but not normal)
    for backend_key, info in sorted(age0_map.items()):
        fid, canonical_backend = _entry_for_backend(backend_key)
        if not filt.allows("mise", fid) or not catalog.allows_entry("mise", fid) or fid in items_by_id:
            continue
        cur = str(info.get("current") or "-")
        latest = str(info.get("latest") or "")
        if not latest or latest == cur:
            continue
        items_by_id[fid] = PlanItem(
            layer="mise",
            id=fid,
            backend_id=canonical_backend,
            old=cur,
            new=latest,
            status="cooldown",
            kind="cli",
            bump=classify_bump(cur, latest),
            note=f"cooldown ({age_label})",
            default_selected=False,
        )

    # 3. Pinned / track-held items (`dotfiles-cli` exact pin, `node` `lts` track)
    for backend_key, info in sorted(bump_map.items()):
        fid, canonical_backend = _entry_for_backend(backend_key)
        if not filt.allows("mise", fid) or not catalog.allows_entry("mise", fid) or fid in items_by_id:
            continue
        cur = str(info.get("current") or "-")
        latest = str(info.get("latest") or "")
        if not latest or latest == cur or not is_newer_version(cur, latest):
            continue
        entry = catalog.entries.get(("mise", fid))
        req = str(info.get("requested") or (entry.requested if entry else ""))
        note = f"track: {req}" if entry and entry.policy == "track" else f"pinned: {req}"
        items_by_id[fid] = PlanItem(
            layer="mise",
            id=fid,
            backend_id=canonical_backend,
            old=cur,
            new=latest,
            status="pinned",
            kind="cli",
            bump=classify_bump(cur, latest),
            note=note,
            default_selected=False,
        )

    items = [items_by_id[k] for k in sorted(items_by_id)]

    # Best-effort GitHub release date/URL enrichment in parallel
    gh_candidates = [it for it in items if _github_repo_for_mise_backend(it.backend_id)]
    if gh_candidates:
        workers = min(6, len(gh_candidates))
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [pool.submit(_enrich_github_release, it, env) for it in gh_candidates]
            for fut in as_completed(futs):
                fut.result()

    attempted = max(len(allowed_entries), len(items))
    up_to_date = max(0, attempted - len(items))
    return LayerProbe(
        layer="mise",
        status="ok",
        elapsed=time.monotonic() - started,
        items=items,
        attempted_count=attempted,
        up_to_date_count=up_to_date,
        failed_count=0,
    )


def _run_mise_upgrade_batch(
    mise_bin: str,
    env: dict[str, str],
    backends: list[str],
    *,
    bypass_cooldown: bool,
    verbose: bool,
    on_progress: Callable[[str], None] | None,
) -> tuple[int, str]:
    sub_env = dict(env)
    if bypass_cooldown:
        sub_env["MISE_MINIMUM_RELEASE_AGE"] = "0"
    cmd = [mise_bin, "upgrade", "--global"] + backends
    rc, stdout, stderr = run_cmd(cmd, sub_env, timeout=600.0, verbose=verbose, on_progress=on_progress)
    if rc != 0 and ("unexpected argument '--global'" in stderr or "unknown flag" in stderr.lower()):
        alt = [mise_bin, "upgrade"] + backends
        rc, stdout, stderr = run_cmd(alt, sub_env, timeout=600.0, verbose=verbose, on_progress=on_progress)
    return rc, tail_output(stdout, stderr)


def apply_mise(
    env: dict[str, str],
    catalog: TargetCatalog,
    approved: list[ApprovedOp],
    *,
    now_flag: bool = False,
    verbose: bool = False,
    on_progress: Callable[[str], None] | None = None,
) -> LayerResult:
    """Apply strictly approved mise upgrades, partitioning normal vs cooldown batches."""
    started = time.monotonic()
    mise_bin = which("mise", env)
    if not mise_bin:
        return LayerResult("mise", "skipped", time.monotonic() - started, did_mutate=False, summary="mise not installed")
    if not approved:
        return LayerResult("mise", "ok", time.monotonic() - started, did_mutate=False, summary="nothing approved")

    before = snapshot_mise(env, catalog.mise_friendly)
    # Partition strictly: normal items NEVER inherit MISE_MINIMUM_RELEASE_AGE=0 from a cooldown item!
    normal_ops = [op for op in approved if not op.allow_cooldown and not now_flag]
    cooldown_ops = [op for op in approved if op.allow_cooldown or now_flag]

    errors: list[str] = []
    failed_keys: list[str] = []

    if normal_ops:
        if on_progress:
            on_progress(f"upgrading {len(normal_ops)} mise tool(s)...")
        rc, err = _run_mise_upgrade_batch(
            mise_bin,
            env,
            [op.backend_id for op in normal_ops],
            bypass_cooldown=False,
            verbose=verbose,
            on_progress=on_progress,
        )
        if rc != 0:
            errors.append(err or f"mise upgrade exited {rc}")
            failed_keys.extend(op.key for op in normal_ops)

    if cooldown_ops:
        if on_progress:
            on_progress(f"upgrading {len(cooldown_ops)} cooldown mise tool(s)...")
        rc, err = _run_mise_upgrade_batch(
            mise_bin,
            env,
            [op.backend_id for op in cooldown_ops],
            bypass_cooldown=True,
            verbose=verbose,
            on_progress=on_progress,
        )
        if rc != 0:
            errors.append(err or f"mise cooldown upgrade exited {rc}")
            failed_keys.extend(op.key for op in cooldown_ops)

    # Always reshim after upgrades
    run_cmd([mise_bin, "reshim"], env, timeout=30.0)

    after = snapshot_mise(env, catalog.mise_friendly)
    diff = diff_snapshots(before, after)
    diff_ok = diff is not None
    changes: list[Change] = diff if diff is not None else []

    notes: list[str] = []
    if not diff_ok:
        notes.append("mise version diff unavailable (snapshot failed)")

    status = "error" if errors else "ok"
    did_mutate = bool(changes) or (not diff_ok) or bool(errors)
    return LayerResult(
        layer="mise",
        status=status,
        elapsed=time.monotonic() - started,
        changes=changes,
        failed_keys=failed_keys,
        diff_available=diff_ok,
        did_mutate=did_mutate,
        notes=notes,
        error_output="\n".join(e for e in errors if e),
    )
