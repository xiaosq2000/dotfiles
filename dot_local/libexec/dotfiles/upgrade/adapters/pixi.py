"""Pixi layer adapter: JSON global snapshot, parallel conda-forge estimates, and strict scoped apply."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import re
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
    is_newer_version,
    parse_human_size,
    strip_ansi,
)
from ..runner import run_cmd, tail_output, which


def _parse_pixi_global_json(raw: str) -> dict[str, str] | None:
    if not raw.strip():
        return {}
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        return None
    if not isinstance(data, dict):
        return None
    envs = data.get("envs")
    if not isinstance(envs, dict):
        return None
    snap: dict[str, str] = {}
    for env_name, env_info in envs.items():
        if not isinstance(env_name, str) or not isinstance(env_info, dict):
            continue
        deps = env_info.get("dependencies")
        if not isinstance(deps, dict):
            continue
        chosen = deps.get(env_name)
        if chosen is None and deps:
            chosen = next(iter(deps.values()))
        if isinstance(chosen, str) and chosen:
            snap[env_name] = chosen
        elif isinstance(chosen, dict) and chosen.get("version"):
            snap[env_name] = str(chosen["version"])
    return snap


def snapshot_pixi(env: dict[str, str]) -> dict[str, str] | None:
    """Snapshot installed pixi global environment primary versions via `--json`, or None."""
    pixi_bin = which("pixi", env)
    if not pixi_bin:
        return None
    rc, stdout, _ = run_cmd([pixi_bin, "global", "list", "--json"], env, timeout=30.0)
    if rc != 0:
        return None
    return _parse_pixi_global_json(stdout)


def _pixi_platform(pixi_bin: str, env: dict[str, str]) -> str | None:
    rc, stdout, _ = run_cmd([pixi_bin, "info", "--json"], env, timeout=15.0)
    if rc != 0 or not stdout.strip():
        return None
    try:
        data = json.loads(stdout)
    except json.JSONDecodeError:
        return None
    if isinstance(data, dict) and isinstance(data.get("platform"), str) and data["platform"]:
        return data["platform"]
    return None


def parse_pixi_search_output(raw: str) -> dict[str, str | int | None]:
    """Parse the FIRST package block of `pixi search <pkg>` output.

    Stops strictly before trailing sections like `Other Versions (...)` so table
    headers such as `Version   Build` never overwrite the real Version field.
    """
    info: dict[str, str | int | None] = {
        "version": None,
        "size_bytes": None,
        "published_at": None,
        "url": None,
    }
    in_first_block = False
    for raw_line in raw.splitlines():
        line = strip_ansi(raw_line).strip()
        if not line:
            continue
        if in_first_block and (
            line.lower().startswith("other versions")
            or line.startswith("────")
            or (set(line) <= {"-", "─", " "} and len(line) >= 4)
        ):
            break
        m = re.match(r"^(Version|Size|Timestamp|URL|Home|Package URL)\s{2,}(.+)$", line, re.IGNORECASE)
        if not m:
            continue
        key = m.group(1).lower()
        val = m.group(2).strip()
        if key == "version":
            if info["version"] is not None:
                break
            in_first_block = True
            info["version"] = val
        elif key == "size" and info["size_bytes"] is None:
            info["size_bytes"] = parse_human_size(val)
        elif key == "timestamp" and info["published_at"] is None:
            # Convert "2026-01-12 08:30:00 UTC" -> ISO-8601
            ts = val.replace(" UTC", "Z").replace(" ", "T")
            info["published_at"] = ts
        elif key in ("url", "home", "package url") and info["url"] is None:
            if val.startswith(("http://", "https://")):
                info["url"] = val
    return info


def _search_one_pixi_env(
    pixi_bin: str,
    env: dict[str, str],
    env_name: str,
    current: str,
    platform: str,
    channels: tuple[str, ...],
) -> tuple[str, PlanItem | None, str | None]:
    cmd = [pixi_bin, "search", env_name, "--platform", platform]
    for ch in channels or ("conda-forge",):
        cmd.extend(["-c", ch])
    rc, stdout, stderr = run_cmd(cmd, env, timeout=25.0)
    if rc != 0:
        return env_name, None, tail_output(stdout, stderr, max_lines=3) or f"pixi search exited {rc}"
    parsed = parse_pixi_search_output(stdout)
    latest = parsed.get("version")
    if not isinstance(latest, str) or not latest:
        return env_name, None, "pixi search returned no version"
    if not is_newer_version(current, latest):
        return env_name, None, None
    size_b = parsed.get("size_bytes")
    pub = parsed.get("published_at")
    url = parsed.get("url")
    item = PlanItem(
        layer="pixi",
        id=env_name,
        backend_id=env_name,
        old=current,
        new=latest,
        status="estimated",
        kind="env",
        bump=classify_bump(current, latest),
        size_bytes=size_b if isinstance(size_b, int) else None,
        published_at=pub if isinstance(pub, str) else None,
        release_url=url if isinstance(url, str) else None,
        note="conda-forge estimate",
        default_selected=True,
    )
    return env_name, item, None


def probe_pixi(
    env: dict[str, str],
    catalog: TargetCatalog,
    filt: UpgradeFilter,
    *,
    check_rolling: bool = False,
    on_progress: Callable[[str], None] | None = None,
) -> LayerProbe:
    started = time.monotonic()
    pixi_bin = which("pixi", env)
    if not pixi_bin:
        return LayerProbe("pixi", "skipped", time.monotonic() - started, summary="pixi not installed")

    catalog_envs = [e for e in catalog.by_layer("pixi") if filt.allows("pixi", e.id)]
    if catalog.authoritative and not catalog_envs:
        return LayerProbe("pixi", "ok", time.monotonic() - started, summary="0 matching environments")

    if on_progress:
        on_progress("reading pixi global environments...")
    installed = snapshot_pixi(env)
    platform = _pixi_platform(pixi_bin, env) if installed is not None else None

    # Fallback if pixi doesn't support `global list --json` or `info --json`:
    # NEVER emit a wildcard `*`! Enumerate concrete filtered env names strictly
    # and preserve rolling/git opt-in policy!
    if installed is None or platform is None:
        if not catalog_envs:
            if not filt.is_layer_unfiltered("pixi"):
                return LayerProbe(
                    "pixi",
                    "error",
                    time.monotonic() - started,
                    failed_count=1,
                    summary="pixi probe unavailable and no concrete environments could be resolved",
                    error_output="refusing unscoped `pixi global update` while target/exclude filters are active",
                )
            return LayerProbe(
                "pixi",
                "warn",
                time.monotonic() - started,
                summary="pixi --json probe unsupported; no environments found in catalog",
            )
        explicit_inc = filt.include.get("pixi")
        live_items: list[PlanItem] = []
        for entry in sorted(catalog_envs, key=lambda e: e.id):
            explicitly_targeted = explicit_inc is not None and entry.id in explicit_inc
            if entry.is_git or entry.policy == "rolling":
                live_items.append(
                    PlanItem(
                        layer="pixi",
                        id=entry.id,
                        backend_id=entry.backend_id,
                        old="-",
                        new="git HEAD",
                        status="rolling",
                        kind="env",
                        bump="git",
                        note="git dependency; live check on apply (pixi probe unavailable)",
                        default_selected=bool(check_rolling or explicitly_targeted),
                    )
                )
            else:
                live_items.append(
                    PlanItem(
                        layer="pixi",
                        id=entry.id,
                        backend_id=entry.backend_id,
                        old="-",
                        new="live check",
                        status="live_check",
                        kind="env",
                        bump="update",
                        note="pixi probe unavailable; live check on apply",
                        default_selected=True,
                    )
                )
        return LayerProbe(
            "pixi",
            "warn",
            time.monotonic() - started,
            items=live_items,
            attempted_count=len(live_items),
            up_to_date_count=0,
            failed_count=0,
            notes=["pixi --json probe unavailable; enumerated explicit environments for live check"],
        )

    # Filter installed envs strictly through `filt.allows` and authoritative catalog bounds
    candidate_names = sorted(
        name for name in installed if filt.allows("pixi", name) and catalog.allows_entry("pixi", name)
    )
    if not candidate_names:
        return LayerProbe("pixi", "ok", time.monotonic() - started, summary="0 matching environments")

    items: list[PlanItem] = []
    search_targets: list[tuple[str, str, tuple[str, ...]]] = []
    for name in candidate_names:
        entry = catalog.entries.get(("pixi", name))
        cur = installed[name]
        if entry and entry.is_git:
            explicitly_targeted = filt.include.get("pixi") is not None and name in (filt.include.get("pixi") or set())
            items.append(
                PlanItem(
                    layer="pixi",
                    id=name,
                    backend_id=name,
                    old=cur,
                    new="git HEAD",
                    status="rolling",
                    kind="env",
                    bump="git",
                    note="git dependency; live check on apply",
                    default_selected=bool(check_rolling or explicitly_targeted),
                )
            )
            continue
        channels = entry.channels if entry else ("conda-forge",)
        search_targets.append((name, cur, channels))

    failed_count = 0
    errors: list[str] = []
    completed = 0
    total = len(search_targets)
    if search_targets:
        workers = min(8, total)
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futs = {
                pool.submit(_search_one_pixi_env, pixi_bin, env, name, cur, platform, ch): name
                for name, cur, ch in search_targets
            }
            for fut in as_completed(futs):
                env_name, maybe_item, err = fut.result()
                completed += 1
                if on_progress:
                    on_progress(f"checking {completed}/{total} ({env_name})")
                if err:
                    failed_count += 1
                    errors.append(f"{env_name}: {err}")
                    items.append(
                        PlanItem(
                            layer="pixi",
                            id=env_name,
                            backend_id=env_name,
                            old=installed.get(env_name, "-"),
                            new=None,
                            status="failed",
                            kind="env",
                            note=err.splitlines()[0][:80],
                            default_selected=False,
                        )
                    )
                elif maybe_item is not None:
                    items.append(maybe_item)

    items.sort(key=lambda it: it.id)
    attempted = len(candidate_names)
    non_up_to_date = len(items)
    up_to_date = max(0, attempted - non_up_to_date)
    status = "warn" if failed_count > 0 else "ok"
    return LayerProbe(
        layer="pixi",
        status=status,
        elapsed=time.monotonic() - started,
        items=items,
        attempted_count=attempted,
        up_to_date_count=up_to_date,
        failed_count=failed_count,
        notes=[f"{failed_count} pixi lookup(s) failed"] if failed_count else [],
        error_output="\n".join(errors),
    )


def apply_pixi(
    env: dict[str, str],
    approved: list[ApprovedOp],
    *,
    verbose: bool = False,
    on_progress: Callable[[str], None] | None = None,
) -> LayerResult:
    """Apply strictly approved pixi environment updates (NEVER bare unscoped `pixi global update`)."""
    started = time.monotonic()
    pixi_bin = which("pixi", env)
    if not pixi_bin:
        return LayerResult("pixi", "skipped", time.monotonic() - started, summary="pixi not installed")
    if not approved:
        return LayerResult("pixi", "ok", time.monotonic() - started, summary="nothing approved")

    env_names = [op.backend_id for op in approved if op.backend_id and op.backend_id != "*"]
    if not env_names:
        return LayerResult(
            "pixi",
            "error",
            time.monotonic() - started,
            failed_keys=[op.key for op in approved],
            error_output="refusing wildcard pixi update without concrete environment names",
        )

    before = snapshot_pixi(env)
    if on_progress:
        on_progress(f"updating {len(env_names)} pixi env(s)...")
    rc, stdout, stderr = run_cmd(
        [pixi_bin, "global", "update"] + env_names,
        env,
        timeout=600.0,
        verbose=verbose,
        on_progress=on_progress,
    )
    after = snapshot_pixi(env)
    diff = diff_snapshots(before, after)
    diff_ok = diff is not None
    changes: list[Change] = diff if diff is not None else []
    notes = [] if diff_ok else ["pixi version diff unavailable (snapshot failed)"]

    if rc != 0:
        return LayerResult(
            layer="pixi",
            status="error",
            elapsed=time.monotonic() - started,
            changes=changes,
            failed_keys=[op.key for op in approved],
            diff_available=diff_ok,
            notes=notes,
            error_output=tail_output(stdout, stderr),
        )
    return LayerResult(
        layer="pixi",
        status="ok",
        elapsed=time.monotonic() - started,
        changes=changes,
        diff_available=diff_ok,
        notes=notes,
    )
