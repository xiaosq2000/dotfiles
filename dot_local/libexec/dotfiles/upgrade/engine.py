"""Core upgrade orchestration: parallel probe, immutable approval boundary, locked apply, NDJSON session."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import sys
import time
from typing import Callable

from .adapters.fetch import apply_fetch, probe_fetch
from .adapters.mise import apply_mise, probe_mise
from .adapters.pixi import apply_pixi, probe_pixi
from .adapters.sheldon import apply_sheldon, probe_sheldon
from .cache import invalidate_cache, load_cached_probes, save_cached_probes, state_fingerprint
from .catalog import load_catalog
from .changelog import fetch_item_changelog
from .model import (
    ALL_LAYERS,
    ApprovedOp,
    LayerProbe,
    LayerResult,
    PlanItem,
    TargetCatalog,
    UpgradeFilter,
)
from .postflight import run_doctor, run_reconcile
from .render import (
    ScanProgress,
    emit_ndjson,
    retry_command_for_failures,
)
from .runner import (
    build_env,
    check_metered_proxy,
    read_pending_reconcile,
    set_pending_reconcile,
    upgrade_lock,
    write_pending_reconcile,
)


def run_parallel_probe(
    caller_env: dict[str, str],
    catalog: TargetCatalog,
    filt: UpgradeFilter,
    *,
    now_flag: bool = False,
    check_rolling: bool = False,
    refresh: bool = False,
    show_progress: bool = False,
    on_event: Callable[[str, dict], None] | None = None,
) -> tuple[dict[str, LayerProbe], float | None]:
    """Probe all filtered layers concurrently (with optional short-TTL cache)."""
    probe_env = build_env(caller_env, batch_mode=False)
    sig = filt.signature()
    cat_digest = catalog.snapshot_digest()

    if not refresh:
        cached = load_cached_probes(
            probe_env,
            filter_sig=sig,
            catalog_digest=cat_digest,
            now_flag=now_flag,
            check_rolling=check_rolling,
        )
        if cached is not None:
            probes_map, age = cached
            if all(l in probes_map for l in filt.layers) and all(
                catalog.allows_entry(it.layer, it.id) and filt.allows(it.layer, it.id)
                for l in filt.layers
                for it in probes_map[l].items
            ):
                if on_event:
                    for l in filt.layers:
                        on_event("probe_done", {"layer": l, "status": probes_map[l].status, "cached": True})
                return {l: probes_map[l] for l in filt.layers}, age

    if not filt.layers:
        return {}, None

    pre_fingerprint = state_fingerprint(probe_env)

    progress = ScanProgress(filt.layers, enabled=show_progress and on_event is None)
    progress.start()

    def _make_cb(layer: str) -> Callable[[str], None]:
        def _cb(msg: str) -> None:
            progress.set_detail(layer, msg)
            if on_event:
                on_event("probe_progress", {"layer": layer, "detail": msg})
        return _cb

    def _probe_one(layer: str) -> LayerProbe:
        cb = _make_cb(layer)
        if layer == "mise":
            return probe_mise(probe_env, catalog, filt, now_flag=now_flag, on_progress=cb)
        if layer == "pixi":
            return probe_pixi(probe_env, catalog, filt, check_rolling=check_rolling, on_progress=cb)
        if layer == "fetch":
            return probe_fetch(probe_env, catalog, filt, check_rolling=check_rolling, on_progress=cb)
        if layer == "sheldon":
            return probe_sheldon(probe_env, catalog, filt, on_progress=cb)
        return LayerProbe(layer, "skipped", 0.0, summary="unknown layer")

    results: dict[str, LayerProbe] = {}
    try:
        with ThreadPoolExecutor(max_workers=max(1, len(filt.layers))) as pool:
            futs = {pool.submit(_probe_one, layer): layer for layer in filt.layers}
            for fut in as_completed(futs):
                layer = futs[fut]
                probe = fut.result()
                results[layer] = probe
                progress.mark_done(layer, probe.status)
                if on_event:
                    on_event(
                        "probe_done",
                        {
                            "layer": layer,
                            "status": probe.status,
                            "elapsed": round(probe.elapsed, 3),
                            "count": sum(1 for it in probe.items if it.default_selected),
                            "cached": False,
                        },
                    )
    finally:
        progress.finish()

    ordered = {l: results[l] for l in filt.layers if l in results}
    save_cached_probes(
        probe_env,
        ordered,
        filter_sig=sig,
        catalog_digest=cat_digest,
        now_flag=now_flag,
        check_rolling=check_rolling,
        expected_fingerprint=pre_fingerprint,
    )
    return ordered, None


def collect_plan_items(probes: dict[str, LayerProbe], layers: list[str]) -> list[PlanItem]:
    items: list[PlanItem] = []
    for layer in layers:
        probe = probes.get(layer)
        if probe:
            items.extend(probe.items)
    return items


def build_approved_ops(
    selected_items: list[PlanItem],
    probed_by_key: dict[str, PlanItem],
) -> list[ApprovedOp]:
    """Validate selected items against probed items and construct immutable ApprovedOps."""
    ops: list[ApprovedOp] = []
    seen: set[str] = set()
    for item in selected_items:
        if item.key in seen:
            continue
        probed = probed_by_key.get(item.key)
        if probed is None or not probed.is_selectable:
            raise ValueError(f"cannot approve unprobed or non-selectable target {item.key!r}")
        seen.add(item.key)
        ops.append(
            ApprovedOp(
                layer=probed.layer,
                id=probed.id,
                backend_id=probed.backend_id,
                planned_version=probed.new,
                allow_cooldown=(probed.status == "cooldown"),
                kind=probed.kind,
                planned_ref=probed.planned_ref,
                planned_commit=probed.planned_commit,
            )
        )
    return ops


def recover_pending(caller_env: dict[str, str], *, verbose: bool = False) -> tuple[list[str], LayerResult | None]:
    """Retry postflight only. Never infer new work from the current catalog."""
    layers: list[str] = []
    try:
        with upgrade_lock() as acquired:
            if not acquired:
                raise OSError("another upgrade is running")
            layers = read_pending_reconcile(caller_env)
            if not layers:
                return [], None
            result = run_reconcile(caller_env, layers, verbose=verbose)
            if result.status == "ok" and read_pending_reconcile(caller_env):
                raise OSError("could not clear upgrade recovery record")
            return layers, result
    except OSError as exc:
        return layers, LayerResult("reconcile", "error", 0.0, did_mutate=False, error_output=str(exc))


def execute_approved_ops(
    caller_env: dict[str, str],
    catalog: TargetCatalog,
    filt: UpgradeFilter,
    probes: dict[str, LayerProbe],
    approved_ops: list[ApprovedOp],
    *,
    now_flag: bool = False,
    verbose: bool = False,
    run_doctor_check: bool = True,
    on_event: Callable[[str, dict], None] | None = None,
) -> tuple[list[LayerResult], LayerResult | None, LayerResult | None, int]:
    """Apply approved operations under node lock with crash-safe reconcile & read-only doctor."""
    del filt, probes
    batch_env = build_env(caller_env, batch_mode=True)
    by_layer: dict[str, list[ApprovedOp]] = {l: [] for l in ALL_LAYERS}
    for op in approved_ops:
        by_layer[op.layer].append(op)

    results: list[LayerResult] = []
    mutated_layers: list[str] = []
    reconcile_res: LayerResult | None = None
    doctor_res: LayerResult | None = None

    try:
        lock_cm = upgrade_lock(nonblocking=False)
        acquired = lock_cm.__enter__()
    except OSError as exc:
        err = LayerResult("upgrade", "error", 0.0, did_mutate=False, error_output=f"lock failure: {exc}")
        return [err], None, None, 1

    try:
        if not acquired:
            err = LayerResult(
                "upgrade",
                "error",
                0.0,
                did_mutate=False,
                error_output="another dotfiles upgrade is already running",
            )
            return [err], None, None, 1

        # An interactive approval can outlive a sync. Never reinterpret it under new policies.
        try:
            if load_catalog(caller_env).snapshot_digest() != catalog.snapshot_digest():
                raise ValueError("upgrade catalog changed; review a new plan")
            prior_pending = set(read_pending_reconcile(caller_env))
        except (ValueError, OSError) as exc:
            message = f"refusing to apply: {exc}"
            if on_event:
                on_event("error", {"message": message})
            err = LayerResult("upgrade", "error", 0.0, did_mutate=False, error_output=message)
            return [err], None, None, 1

        # Invalidate probe cache before mutating anything
        if approved_ops:
            invalidate_cache(batch_env)

        for layer in ALL_LAYERS:
            ops = by_layer[layer]
            if not ops:
                continue
            # Fail closed BEFORE mutating mise/fetch if the crash-recovery breadcrumb cannot be written!
            if layer in ("mise", "fetch"):
                try:
                    write_pending_reconcile(caller_env, [layer])
                except OSError as exc:
                    err = LayerResult(
                        layer=layer,
                        status="error",
                        elapsed=0.0,
                        failed_keys=[op.key for op in ops],
                        did_mutate=False,
                        error_output=f"refusing to mutate {layer}: failed to persist pending-reconcile breadcrumb: {exc}",
                    )
                    results.append(err)
                    if on_event:
                        on_event(
                            "layer_done",
                            {
                                "layer": layer,
                                "status": err.status,
                                "elapsed": 0.0,
                                "changes": [],
                                "failed_keys": err.failed_keys,
                                "notes": [],
                                "error_output": err.error_output,
                            },
                        )
                    continue

            if on_event:
                on_event("apply_start", {"layer": layer, "keys": [op.key for op in ops]})

            def _progress_cb(msg: str, _layer: str = layer) -> None:
                if on_event:
                    on_event("layer_progress", {"layer": _layer, "detail": msg})

            if layer == "mise":
                res = apply_mise(
                    batch_env,
                    catalog,
                    ops,
                    now_flag=now_flag,
                    verbose=verbose,
                    on_progress=_progress_cb,
                )
            elif layer == "pixi":
                res = apply_pixi(batch_env, ops, verbose=verbose, on_progress=_progress_cb)
            elif layer == "fetch":
                res = apply_fetch(batch_env, ops, verbose=verbose, on_progress=_progress_cb)
            elif layer == "sheldon":
                res = apply_sheldon(
                    batch_env,
                    catalog,
                    ops,
                    verbose=verbose,
                    on_progress=_progress_cb,
                )
            else:
                res = LayerResult(layer, "skipped", 0.0, did_mutate=False)

            results.append(res)
            if res.status != "skipped" and res.did_mutate:
                mutated_layers.append(layer)
            elif layer in ("mise", "fetch") and layer not in prior_pending:
                # Confirmed no-mutation (skipped or unchanged rolling resource): roll back our speculative breadcrumb
                remaining_pending = sorted(prior_pending | {l for l in mutated_layers if l in ("mise", "fetch")})
                try:
                    set_pending_reconcile(caller_env, remaining_pending)
                except OSError:
                    pass

            if on_event:
                on_event(
                    "layer_done",
                    {
                        "layer": layer,
                        "status": res.status,
                        "elapsed": round(res.elapsed, 3),
                        "changes": [
                            {"name": c.name, "old": c.old, "new": c.new, "kind": c.kind}
                            for c in res.changes
                        ],
                        "failed_keys": res.failed_keys,
                        "notes": res.notes,
                        "error_output": res.error_output,
                    },
                )

        # Invalidate cache again after mutations so post-apply probes never reuse pre-apply state
        if mutated_layers:
            invalidate_cache(batch_env)

        # Phase 3a: Reconcile ONLY when actual mutations occurred (or recovering from a prior interrupted run)
        reconcile_layers = sorted(
            {l for l in mutated_layers if l in ("mise", "fetch")}
            | {l for l in read_pending_reconcile(caller_env) if l in ("mise", "fetch")}
        )
        if reconcile_layers:
            if on_event:
                on_event("apply_start", {"layer": "reconcile", "keys": []})
            reconcile_res = run_reconcile(
                caller_env,
                reconcile_layers,
                verbose=verbose,
                on_progress=(lambda m: on_event("layer_progress", {"layer": "reconcile", "detail": m}))
                if on_event
                else None,
            )
            if on_event:
                on_event(
                    "postflight_done",
                    {
                        "layer": "reconcile",
                        "status": reconcile_res.status,
                        "elapsed": round(reconcile_res.elapsed, 3),
                        "summary": reconcile_res.summary,
                        "notes": reconcile_res.notes,
                        "error_output": reconcile_res.error_output,
                    },
                )
    finally:
        lock_cm.__exit__(None, None, None)

    # Phase 3b: Read-only doctor (never mutates; preserves caller env; skipped on --no-doctor)
    if run_doctor_check:
        if on_event:
            on_event("apply_start", {"layer": "doctor", "keys": []})
        doctor_res = run_doctor(
            caller_env,
            verbose=verbose,
            on_progress=(lambda m: on_event("layer_progress", {"layer": "doctor", "detail": m}))
            if on_event
            else None,
        )
        if on_event:
            on_event(
                "postflight_done",
                {
                    "layer": "doctor",
                    "status": doctor_res.status,
                    "elapsed": round(doctor_res.elapsed, 3),
                    "summary": doctor_res.summary,
                    "issues": [{"severity": s, "message": m} for s, m in doctor_res.issues],
                    "error_output": doctor_res.error_output,
                },
            )

    has_error = (
        any(r.status == "error" for r in results)
        or (reconcile_res is not None and reconcile_res.status == "error")
        or (doctor_res is not None and doctor_res.status == "error")
    )
    return results, reconcile_res, doctor_res, (1 if has_error else 0)


def run_ndjson_session(
    caller_env: dict[str, str],
    catalog: TargetCatalog,
    filt: UpgradeFilter,
    *,
    now_flag: bool = False,
    check_rolling: bool = False,
    refresh: bool = False,
    dry_run: bool = False,
    yes_flag: bool = False,
    run_doctor_check: bool = True,
) -> int:
    """Bidirectional NDJSON protocol for the Rust Ratatui `Viewport::Inline` UI.

    Single process: probes once, stays alive to answer inline `changelog` queries,
    then executes strictly validated `apply` keys streaming live events.
    """
    started = time.monotonic()

    def _emit(event: str, payload: dict) -> None:
        emit_ndjson(event, payload)

    proxy_warning = check_metered_proxy(caller_env)
    _emit("phase", {"phase": "probe", "layers": filt.layers})
    probes, cache_age = run_parallel_probe(
        caller_env,
        catalog,
        filt,
        now_flag=now_flag,
        check_rolling=check_rolling,
        refresh=refresh,
        show_progress=False,
        on_event=_emit,
    )
    all_items = collect_plan_items(probes, filt.layers)
    probed_by_key = {it.key: it for it in all_items}

    _emit(
        "plan_ready",
        {
            "layers": filt.layers,
            "targets": filt.raw_targets,
            "excludes": filt.raw_excludes,
            "notices": filt.notices,
            "proxy_warning": proxy_warning,
            "cache_age": round(cache_age, 1) if cache_age is not None else None,
            "probes": {
                l: {
                    "status": probes[l].status,
                    "elapsed": round(probes[l].elapsed, 3),
                    "attempted": probes[l].attempted_count,
                    "up_to_date": probes[l].up_to_date_count,
                    "failed": probes[l].failed_count,
                    "summary": probes[l].summary,
                    "error_output": probes[l].error_output,
                }
                for l in filt.layers
                if l in probes
            },
            "items": [it.to_dict() for it in all_items],
        },
    )

    has_probe_err = any(probes[l].status == "error" for l in filt.layers if l in probes)

    if dry_run:
        code = 1 if has_probe_err else 0
        _emit("finished", {"status": "error" if code else "ok", "exit_code": code, "elapsed": round(time.monotonic() - started, 3)})
        return code

    if yes_flag:
        selected = [it for it in all_items if it.default_selected]
        if not selected:
            # No mutations; still run read-only doctor if requested
            doctor_res = run_doctor(caller_env) if run_doctor_check else None
            if doctor_res is not None:
                _emit(
                    "postflight_done",
                    {
                        "layer": "doctor",
                        "status": doctor_res.status,
                        "elapsed": round(doctor_res.elapsed, 3),
                        "summary": doctor_res.summary,
                        "issues": [{"severity": s, "message": m} for s, m in doctor_res.issues],
                    },
                )
            code = 1 if (has_probe_err or (doctor_res and doctor_res.status == "error")) else 0
            _emit("finished", {"status": "error" if code else "noop", "exit_code": code, "elapsed": round(time.monotonic() - started, 3)})
            return code
        ops = build_approved_ops(selected, probed_by_key)
        results, _rec, _doc, apply_code = execute_approved_ops(
            caller_env,
            catalog,
            filt,
            probes,
            ops,
            now_flag=now_flag,
            verbose=False,
            run_doctor_check=run_doctor_check,
            on_event=_emit,
        )
        code = 1 if (apply_code != 0 or has_probe_err) else 0
        failed_keys = [k for r in results for k in r.failed_keys]
        _emit(
            "finished",
            {
                "status": "error" if code else "ok",
                "exit_code": code,
                "elapsed": round(time.monotonic() - started, 3),
                "retry_command": retry_command_for_failures(failed_keys),
            },
        )
        return code

    # Interactive command loop driven by Rust Ratatui frontend over stdin
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            _emit("error", {"message": "invalid NDJSON command"})
            _emit("finished", {"status": "error", "exit_code": 2, "elapsed": round(time.monotonic() - started, 3)})
            return 2
        if not isinstance(msg, dict):
            _emit("error", {"message": "NDJSON command must be a JSON object"})
            _emit("finished", {"status": "error", "exit_code": 2, "elapsed": round(time.monotonic() - started, 3)})
            return 2
        cmd = msg.get("cmd")
        if not isinstance(cmd, str):
            _emit("error", {"message": "NDJSON command missing string 'cmd'"})
            _emit("finished", {"status": "error", "exit_code": 2, "elapsed": round(time.monotonic() - started, 3)})
            return 2
        if cmd == "cancel":
            code = 1 if has_probe_err else 0
            _emit("finished", {"status": "error" if code else "cancelled", "exit_code": code, "elapsed": round(time.monotonic() - started, 3)})
            return code
        if cmd == "changelog":
            key = msg.get("key")
            if not isinstance(key, str) or not key.strip():
                _emit("changelog_result", {"key": "", "title": "", "body": "Invalid target key.", "url": ""})
                continue
            item = probed_by_key.get(key)
            if item is None:
                _emit("changelog_result", {"key": key, "title": key, "body": "Target not found in current plan.", "url": ""})
            else:
                info = fetch_item_changelog(item, catalog, build_env(caller_env, batch_mode=False))
                _emit("changelog_result", info)
            continue
        if cmd == "apply":
            raw_keys = msg.get("keys")
            # Strictly require a JSON array containing exclusively non-empty strings (never dicts/mixed!)
            if not isinstance(raw_keys, list) or not all(isinstance(k, str) and k.strip() for k in raw_keys):
                _emit("error", {"message": "refusing malformed apply payload: 'keys' must be a list of non-empty strings"})
                _emit("finished", {"status": "error", "exit_code": 2, "elapsed": round(time.monotonic() - started, 3)})
                return 2
            chosen_items: list[PlanItem] = []
            try:
                for k in raw_keys:
                    it = probed_by_key.get(k)
                    if it is None or not it.is_selectable:
                        raise ValueError(f"refusing unprobed or non-selectable key {k!r}")
                    chosen_items.append(it)
                ops = build_approved_ops(chosen_items, probed_by_key)
            except ValueError as exc:
                _emit("error", {"message": str(exc)})
                _emit("finished", {"status": "error", "exit_code": 2, "elapsed": round(time.monotonic() - started, 3)})
                return 2
            if not ops:
                code = 1 if has_probe_err else 0
                _emit("finished", {"status": "error" if code else "cancelled", "exit_code": code, "elapsed": round(time.monotonic() - started, 3)})
                return code
            results, _rec, _doc, apply_code = execute_approved_ops(
                caller_env,
                catalog,
                filt,
                probes,
                ops,
                now_flag=now_flag,
                verbose=False,
                run_doctor_check=run_doctor_check,
                on_event=_emit,
            )
            code = 1 if (apply_code != 0 or has_probe_err) else 0
            failed_keys = [k for r in results for k in r.failed_keys]
            _emit(
                "finished",
                {
                    "status": "error" if code else "ok",
                    "exit_code": code,
                    "elapsed": round(time.monotonic() - started, 3),
                    "retry_command": retry_command_for_failures(failed_keys),
                },
            )
            return code
        _emit("error", {"message": f"unknown NDJSON command {cmd!r}"})
        _emit("finished", {"status": "error", "exit_code": 2, "elapsed": round(time.monotonic() - started, 3)})
        return 2

    # Stdin closed cleanly without `apply` -> cancel safely with zero mutations
    code = 1 if has_probe_err else 0
    _emit("finished", {"status": "error" if code else "cancelled", "exit_code": code, "elapsed": round(time.monotonic() - started, 3)})
    return code
