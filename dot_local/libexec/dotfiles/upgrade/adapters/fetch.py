"""Fetch layer adapter: scoped `dotfiles-fetch outdated` probe and strictly isolated `update`."""

from __future__ import annotations

import json
import time
from typing import Callable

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
)
from ..runner import resolve_helper, run_cmd, tail_output, xdg_state_home


def snapshot_fetch(env: dict[str, str]) -> dict[str, str] | None:
    lock_path = xdg_state_home(env) / "dotfiles/downloads.lock.json"
    if not lock_path.is_file():
        return {}
    try:
        data = json.loads(lock_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    resources = data.get("resources") if isinstance(data, dict) else None
    if not isinstance(resources, dict):
        return None
    out: dict[str, str] = {}
    for fid, info in resources.items():
        if isinstance(fid, str) and isinstance(info, dict) and info.get("version"):
            out[fid] = str(info["version"])
    return out


def _snapshot_fetch_payloads(env: dict[str, str]) -> dict[str, tuple[str, str, str]] | None:
    """Snapshot `(version, sha256, commit)` per resource to detect same-version payload reinstalls.

    Ignores HTTP validator-only backfills (`etag` / `last_modified`) so unchanged rolling URLs
    stay classified as no-ops while same-version archive byte changes still trigger reconcile.
    """
    lock_path = xdg_state_home(env) / "dotfiles/downloads.lock.json"
    if not lock_path.is_file():
        return {}
    try:
        data = json.loads(lock_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    resources = data.get("resources") if isinstance(data, dict) else None
    if not isinstance(resources, dict):
        return None
    out: dict[str, tuple[str, str, str]] = {}
    for fid, info in resources.items():
        if isinstance(fid, str) and isinstance(info, dict):
            out[fid] = (
                str(info.get("version") or ""),
                str(info.get("sha256") or ""),
                str(info.get("commit") or ""),
            )
    return out


def probe_fetch(
    env: dict[str, str],
    catalog: TargetCatalog,
    filt: UpgradeFilter,
    *,
    check_rolling: bool = False,
    on_progress: Callable[[str], None] | None = None,
) -> LayerProbe:
    started = time.monotonic()
    helper = resolve_helper("dotfiles-fetch", env)
    if helper is None:
        return LayerProbe("fetch", "skipped", time.monotonic() - started, summary="dotfiles-fetch not installed")

    allowed_ids = sorted(e.id for e in catalog.by_layer("fetch") if filt.allows("fetch", e.id))
    if catalog.authoritative and not allowed_ids:
        return LayerProbe("fetch", "ok", time.monotonic() - started, summary="0 matching downloads")
    scoped_ids: list[str] = []
    if not filt.is_layer_unfiltered("fetch"):
        scoped_ids = allowed_ids
        if not scoped_ids:
            return LayerProbe("fetch", "ok", time.monotonic() - started, summary="0 matching downloads")
    elif catalog.authoritative:
        scoped_ids = allowed_ids

    if on_progress:
        on_progress(f"checking {len(scoped_ids) if scoped_ids else 'all'} fetch item(s)...")

    cmd = [str(helper), "outdated", "--json"] + scoped_ids
    rc, stdout, stderr = run_cmd(cmd, env, timeout=120.0)
    if rc != 0 and scoped_ids and "unrecognized arguments" in stderr.lower():
        # Legacy deployed dotfiles-fetch without positional ID support
        rc, stdout, stderr = run_cmd([str(helper), "outdated", "--json"], env, timeout=120.0)

    payload: dict | None = None
    if stdout.strip():
        try:
            parsed = json.loads(stdout)
            if isinstance(parsed, dict):
                payload = parsed
        except json.JSONDecodeError:
            payload = None

    if payload is None:
        return LayerProbe(
            "fetch",
            "error",
            time.monotonic() - started,
            attempted_count=len(allowed_ids),
            failed_count=len(allowed_ids) or 1,
            summary="dotfiles-fetch outdated failed",
            error_output=tail_output(stdout, stderr),
        )

    raw_items = payload.get("items") if isinstance(payload.get("items"), list) else []
    raw_errors = payload.get("errors") if isinstance(payload.get("errors"), list) else []
    reported_failed = int(payload.get("failed") or 0)

    items: list[PlanItem] = []
    seen_ids: set[str] = set()
    explicit_inc = filt.include.get("fetch")

    for entry in raw_items:
        if not isinstance(entry, dict):
            continue
        fid = str(entry.get("id") or "")
        if not fid or not filt.allows("fetch", fid) or not catalog.allows_entry("fetch", fid):
            continue
        seen_ids.add(fid)
        raw_status = str(entry.get("status") or "outdated")
        cur = str(entry.get("current") or "-")
        latest = str(entry.get("latest") or "") if entry.get("latest") is not None else None
        kind = str(entry.get("kind") or "")
        if not kind:
            cat_entry = catalog.entries.get(("fetch", fid))
            kind = cat_entry.kind if cat_entry else "app"
        size_b = entry.get("size") if isinstance(entry.get("size"), int) else None
        pub = entry.get("published_at") if isinstance(entry.get("published_at"), str) else None
        rel_url = entry.get("release_url") if isinstance(entry.get("release_url"), str) else None

        if raw_status == "pinned":
            pin_val = str(entry.get("pinned") or "")
            items.append(
                PlanItem(
                    layer="fetch",
                    id=fid,
                    backend_id=fid,
                    old=cur,
                    new=latest,
                    status="pinned",
                    kind=kind,
                    bump=classify_bump(cur, latest),
                    size_bytes=size_b,
                    published_at=pub,
                    release_url=rel_url,
                    note=f"catalog pin: {pin_val}" if pin_val else "catalog pin",
                    default_selected=False,
                )
            )
        elif raw_status == "untracked":
            explicitly_targeted = explicit_inc is not None and fid in explicit_inc
            items.append(
                PlanItem(
                    layer="fetch",
                    id=fid,
                    backend_id=fid,
                    old=cur,
                    new="rolling",
                    status="rolling",
                    kind=kind,
                    bump="update",
                    size_bytes=size_b,
                    published_at=pub,
                    release_url=rel_url,
                    note=str(entry.get("note") or "rolling URL (use --check-rolling or target directly)"),
                    default_selected=bool(check_rolling or explicitly_targeted),
                )
            )
        else:
            items.append(
                PlanItem(
                    layer="fetch",
                    id=fid,
                    backend_id=fid,
                    old=cur,
                    new=latest,
                    status="available",
                    kind=kind,
                    bump=classify_bump(cur, latest),
                    size_bytes=size_b,
                    published_at=pub,
                    release_url=rel_url,
                    default_selected=True,
                )
            )

    failed_count = 0
    error_lines: list[str] = []
    for err_entry in raw_errors:
        if not isinstance(err_entry, dict):
            continue
        fid = str(err_entry.get("id") or "")
        if fid and (not filt.allows("fetch", fid) or not catalog.allows_entry("fetch", fid)):
            continue
        msg = str(err_entry.get("error") or "lookup failed")
        failed_count += 1
        error_lines.append(f"{fid}: {msg}" if fid else msg)
        if fid and fid not in seen_ids:
            seen_ids.add(fid)
            cat_entry = catalog.entries.get(("fetch", fid))
            items.append(
                PlanItem(
                    layer="fetch",
                    id=fid,
                    backend_id=fid,
                    old="-",
                    new=None,
                    status="failed",
                    kind=cat_entry.kind if cat_entry else "app",
                    note=msg.splitlines()[0][:80],
                    default_selected=False,
                )
            )

    # Handle legacy dotfiles-fetch without `errors` array but nonzero `failed`
    if failed_count == 0 and reported_failed > 0:
        failed_count = reported_failed
        err_tail = tail_output("", stderr, max_lines=6)
        if err_tail:
            error_lines.append(err_tail)

    items.sort(key=lambda it: it.id)
    checked = int(payload.get("checked") or 0)
    attempted = len(scoped_ids) if scoped_ids else (checked if checked > 0 else len(allowed_ids))
    # Never inflate up_to_date with failed items!
    non_ok = len({it.id for it in items})
    unaccounted_failures = max(0, failed_count - sum(1 for it in items if it.status == "failed"))
    up_to_date = max(0, attempted - non_ok - unaccounted_failures)

    status = "warn" if failed_count > 0 or rc != 0 else "ok"
    notes = [f"{failed_count} fetch lookup(s) failed"] if failed_count else []
    return LayerProbe(
        layer="fetch",
        status=status,
        elapsed=time.monotonic() - started,
        items=items,
        attempted_count=attempted,
        up_to_date_count=up_to_date,
        failed_count=failed_count,
        notes=notes,
        error_output="\n".join(error_lines) if error_lines else (tail_output("", stderr) if rc != 0 else ""),
    )


def apply_fetch(
    env: dict[str, str],
    approved: list[ApprovedOp],
    *,
    verbose: bool = False,
    on_progress: Callable[[str], None] | None = None,
) -> LayerResult:
    """Apply strictly approved fetch updates via isolated `dotfiles-fetch update <ids...>`."""
    started = time.monotonic()
    helper = resolve_helper("dotfiles-fetch", env)
    if helper is None:
        return LayerResult("fetch", "skipped", time.monotonic() - started, did_mutate=False, summary="dotfiles-fetch not installed")
    if not approved:
        return LayerResult("fetch", "ok", time.monotonic() - started, did_mutate=False, summary="nothing approved")

    ids = [op.backend_id for op in approved if op.backend_id]
    before = snapshot_fetch(env)
    before_payloads = _snapshot_fetch_payloads(env)
    if on_progress:
        on_progress(f"updating {len(ids)} fetch item(s)...")
    rc, stdout, stderr = run_cmd(
        [str(helper), "update"] + ids,
        env,
        timeout=600.0,
        verbose=verbose,
        on_progress=on_progress,
    )
    after = snapshot_fetch(env)
    after_payloads = _snapshot_fetch_payloads(env)
    diff = diff_snapshots(before, after)
    diff_ok = diff is not None
    changes: list[Change] = diff if diff is not None else []
    payload_changed = (
        before_payloads is None
        or after_payloads is None
        or before_payloads != after_payloads
    )
    notes = [] if diff_ok else ["fetch version diff unavailable (lock read failed)"]
    if diff_ok and not changes and payload_changed:
        notes.append("fetch payload reinstalled under the same version")

    if rc != 0:
        # Identify which approved items did NOT advance if snapshot succeeded
        changed_names = {c.name for c in changes}
        failed_keys = [op.key for op in approved if op.id not in changed_names] or [op.key for op in approved]
        return LayerResult(
            layer="fetch",
            status="error",
            elapsed=time.monotonic() - started,
            changes=changes,
            failed_keys=failed_keys,
            diff_available=diff_ok,
            did_mutate=True,
            notes=notes,
            error_output=tail_output(stdout, stderr),
        )
    did_mutate = bool(changes) or payload_changed or (not diff_ok)
    return LayerResult(
        layer="fetch",
        status="ok",
        elapsed=time.monotonic() - started,
        changes=changes,
        diff_available=diff_ok,
        did_mutate=did_mutate,
        notes=notes,
    )
