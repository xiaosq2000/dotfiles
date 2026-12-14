"""Post-upgrade reconcile (mutations only) and read-only doctor verification."""

from __future__ import annotations

import json
import time
from typing import Callable

from .model import LayerResult
from .runner import clear_pending_reconcile, resolve_helper, run_cmd, set_pending_reconcile, tail_output, which


def run_reconcile(
    caller_env: dict[str, str],
    mutated_layers: list[str],
    *,
    verbose: bool = False,
    on_progress: Callable[[str], None] | None = None,
) -> LayerResult:
    """Reconcile runtime integrations after actual mutations using caller's original environment.

    Uses the production `dotfiles-reconcile --trigger upgrade --layers <csv> --json` contract.
    Only clears `upgrade-pending.json` when reconcile finishes with status == "ok";
    `deferred` or `error` retains pending layers for later recovery.
    """
    started = time.monotonic()
    reconcile_layers = [l for l in ("mise", "fetch") if l in mutated_layers]
    if not reconcile_layers:
        clear_pending_reconcile(caller_env)
        return LayerResult("reconcile", "skipped", time.monotonic() - started, did_mutate=False, summary="no reconcile layers needed")

    helper = resolve_helper("dotfiles-reconcile", caller_env)
    if helper is None:
        return LayerResult("reconcile", "skipped", time.monotonic() - started, did_mutate=False, summary="dotfiles-reconcile not installed")

    clean_env = dict(caller_env)
    clean_env.pop("DOTFILES_UPGRADE_BATCH", None)

    layers_csv = ",".join(reconcile_layers)
    cmd = [str(helper), "--trigger", "upgrade", "--layers", layers_csv, "--json"]
    if on_progress:
        on_progress(f"reconciling upgrade layers ({layers_csv})...")
    # Always capture JSON stdout even when verbose=True so `status="deferred"` is never lost!
    rc, stdout, stderr = run_cmd(cmd, clean_env, timeout=180.0, verbose=False, on_progress=on_progress)
    if verbose:
        if stderr.strip():
            import sys
            sys.stderr.write(stderr)
            sys.stderr.flush()
        if stdout.strip():
            import sys
            sys.stderr.write(stdout)
            sys.stderr.flush()

    notes: list[str] = []
    issues: list[tuple[str, str]] = []
    # Default to "warn" on rc == 0 until an explicit recognized status ("ok") is parsed
    status = "warn" if rc == 0 else "error"
    parsed_dict = False

    if stdout.strip():
        try:
            data = json.loads(stdout)
            if isinstance(data, dict):
                parsed_dict = True
                raw_status = str(data.get("status") or "").lower()
                if raw_status in ("ok", "deferred", "warn", "error"):
                    status = raw_status if rc == 0 else "error"
                elif rc == 0:
                    status = "warn"
                    issues.append(("warn", "reconcile returned missing/unrecognized status; pending marker kept"))
                # Production schema: top-level `actions: [...]` and `domains: {name: {...}}`
                top_actions = data.get("actions")
                if isinstance(top_actions, list):
                    for act in top_actions:
                        if isinstance(act, str) and act and act not in notes:
                            notes.append(act)
                domains_raw = data.get("domains")
                if isinstance(domains_raw, dict):
                    for d_name, d_item in domains_raw.items():
                        if not isinstance(d_item, dict):
                            continue
                        d_status = str(d_item.get("status") or "").lower()
                        if d_status == "deferred":
                            d_sum = str(d_item.get("summary") or "deferred")
                            notes.append(f"{d_name}: {d_sum}")
                        for act in d_item.get("actions") or []:
                            if isinstance(act, str) and act:
                                entry = f"{d_name}: {act}"
                                if act not in notes and entry not in notes:
                                    notes.append(entry)
                        for iss in d_item.get("issues") or []:
                            if isinstance(iss, str) and iss:
                                sev = "error" if (rc != 0 or d_status == "error") else "warn"
                                issues.append((sev, f"{d_name}: {iss}"))
                elif isinstance(domains_raw, list):
                    for d_item in domains_raw:
                        if not isinstance(d_item, dict):
                            continue
                        d_name = str(d_item.get("domain") or "reconcile")
                        for act in d_item.get("actions") or []:
                            if isinstance(act, str) and act:
                                notes.append(f"{d_name}: {act}")
                        for iss in d_item.get("issues") or []:
                            if isinstance(iss, str) and iss:
                                issues.append(("warn" if rc == 0 else "error", f"{d_name}: {iss}"))
        except json.JSONDecodeError:
            if rc == 0:
                status = "warn"
                issues.append(("warn", "reconcile emitted non-JSON output"))
    elif rc == 0:
        # Empty stdout when expecting JSON means reconcile status is unconfirmed; fail-safe by keeping marker
        status = "warn"
        issues.append(("warn", "reconcile produced no JSON status; pending marker kept"))

    # Clear pending marker ONLY after explicit confirmed status == "ok" JSON response
    if rc == 0 and parsed_dict and status == "ok":
        clear_pending_reconcile(caller_env)
    else:
        # Preserve pending layers for deferred / unconfirmed / failed reconcile so the next sync/upgrade recovers cleanly
        try:
            set_pending_reconcile(caller_env, reconcile_layers)
        except OSError:
            pass

    if status == "ok":
        summary = f"reconciled ({layers_csv})"
    elif status == "deferred":
        summary = f"reconcile deferred ({layers_csv}; pending marker kept)"
    else:
        summary = f"reconcile failed ({layers_csv})"

    return LayerResult(
        layer="reconcile",
        status=status,
        elapsed=time.monotonic() - started,
        summary=summary,
        notes=notes,
        issues=issues,
        error_output="" if rc == 0 else tail_output(stdout, stderr),
    )


def run_doctor(
    caller_env: dict[str, str],
    *,
    verbose: bool = False,
    on_progress: Callable[[str], None] | None = None,
) -> LayerResult:
    """Run read-only `dotfiles doctor --json` using the caller's original environment."""
    started = time.monotonic()
    clean_env = dict(caller_env)
    clean_env.pop("DOTFILES_UPGRADE_BATCH", None)

    dotfiles_bin = which("dotfiles", clean_env)
    if not dotfiles_bin:
        return LayerResult("doctor", "skipped", time.monotonic() - started, summary="dotfiles CLI not installed")

    if on_progress:
        on_progress("running dotfiles doctor...")
    rc, stdout, stderr = run_cmd([dotfiles_bin, "doctor", "--json"], clean_env, timeout=60.0)

    issues: list[tuple[str, str]] = []
    status = "ok"
    summary: str | None = None

    parsed: dict | None = None
    if stdout.strip():
        try:
            raw = json.loads(stdout)
            if isinstance(raw, dict):
                parsed = raw
        except json.JSONDecodeError:
            parsed = None

    if parsed is not None:
        raw_status = str(parsed.get("status") or "").lower()
        if raw_status in ("ok", "warn", "error"):
            status = raw_status
        elif rc != 0:
            status = "error"
        for item in parsed.get("issues") or []:
            if isinstance(item, dict):
                sev = str(item.get("severity") or "warn").lower()
                msg = str(item.get("message") or item.get("summary") or "").strip()
                if msg:
                    issues.append((sev, msg))
            elif isinstance(item, str) and item.strip():
                issues.append(("warn", item.strip()))
        # Also detect check-level errors/warnings if `issues` list is empty
        checks = parsed.get("checks")
        if isinstance(checks, dict) and not issues and status != "ok":
            for cname, cdata in checks.items():
                if isinstance(cdata, dict) and cdata.get("status") in ("warn", "error"):
                    issues.append((str(cdata["status"]), f"{cname}: {cdata.get('summary') or cdata['status']}"))
        if status == "ok":
            summary = "all checks passed"
        elif status == "warn":
            summary = f"{len(issues) or 1} warning(s)"
        else:
            summary = f"{len(issues) or 1} error(s)"
    else:
        if rc != 0:
            status = "error"
            summary = f"dotfiles doctor exited {rc}"
        else:
            summary = "all checks passed"

    return LayerResult(
        layer="doctor",
        status=status,
        elapsed=time.monotonic() - started,
        summary=summary,
        issues=issues,
        error_output="" if status == "ok" else tail_output(stdout, stderr),
    )
