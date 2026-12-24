"""Proof-based handoff verification and fail-closed companion boundary checks."""

from __future__ import annotations

import json
import os
import re
import subprocess
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any

from .common import DomainOutcome, ReconcileContext, resolve_tool, run_cmd

COMPANION_ID_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")


class RemovalIntent(str, Enum):
    """Explicit intent governing whether an existing artifact may be retired."""

    DESELECT = "deselect"
    REPLACE = "replace"
    TRANSFER = "transfer"


@dataclass(frozen=True)
class HandoffDecision:
    """Decision returned by proof-based handoff checks."""

    allowed: bool
    intent: RemovalIntent
    reason: str
    detail: str = ""


def _under_any(path: Path, roots: tuple[Path, ...]) -> bool:
    return any(path.is_relative_to(root) for root in roots)


def verify_apt_replacement(
    package: str,
    probe_path: Path,
    *,
    executable: bool = False,
    extra_paths: tuple[Path, ...] = (),
    env: dict[str, str] | None = None,
    forbidden_roots: tuple[Path, ...] | None = None,
) -> tuple[bool, str]:
    """Verify live dpkg installation status and consumer-facing replacement files."""
    if not package:
        return False, "missing package name"
    eff_env = os.environ if env is None else env
    if forbidden_roots is None:
        home_dir = Path(eff_env.get("HOME") or "") if eff_env.get("HOME") else Path.home()
        xdg_data = Path(eff_env["XDG_DATA_HOME"]) if eff_env.get("XDG_DATA_HOME") else (home_dir / ".local/share")
        effective_forbidden: tuple[Path, ...] = (home_dir / ".local/opt/dotfiles", xdg_data / "fonts/dotfiles")
    else:
        effective_forbidden = forbidden_roots
    try:
        resolved_forbidden = tuple(r.resolve() for r in effective_forbidden)
    except OSError as exc:
        return False, f"cannot resolve forbidden root: {exc}"

    checks = [(probe_path, os.X_OK if executable else os.R_OK), *((p, os.R_OK) for p in extra_paths)]
    for target, access_mode in checks:
        if not target.is_file() or not os.access(target, access_mode):
            return False, f"missing replacement path {target}"
        try:
            if _under_any(target.resolve(), resolved_forbidden):
                return False, f"replacement path {target} resolves inside forbidden root"
        except OSError as exc:
            return False, f"cannot resolve replacement path {target}: {exc}"

    try:
        status = run_cmd(["dpkg-query", "-W", "-f=${db:Status-Status}", package], env=dict(eff_env), timeout=10)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return False, f"dpkg-query failed: {exc}"
    pkg_status = (status.stdout or "").strip()
    if status.returncode != 0 or pkg_status != "installed":
        return False, f"package {package} not installed (status={pkg_status or 'absent'})"
    return True, "installed"


def verify_independent_replacement(
    candidate: Path,
    forbidden_roots: tuple[Path, ...],
    *,
    allowed_roots: tuple[Path, ...] = (),
) -> bool:
    """Verify candidate is an executable file independent of forbidden_roots."""
    try:
        if not candidate.is_file() or not os.access(candidate, os.X_OK):
            return False
        resolved_forbidden = tuple(r.resolve() for r in forbidden_roots)
        resolved_allowed = tuple(r.resolve() for r in allowed_roots)
        return not any(
            _under_any(p, resolved_forbidden) and not _under_any(p, resolved_allowed)
            for p in (candidate.parent.resolve(), candidate.resolve())
        )
    except OSError:
        return False


def verify_mise_replacement(
    bin_name: str,
    *,
    home: Path,
    env: dict[str, str],
    forbidden_roots: tuple[Path, ...],
    allowed_roots: tuple[Path, ...] = (),
) -> bool:
    """Verify a live mise replacement via shim + `mise which` (fail-closed if mise is absent)."""
    shim = home / ".local/share/mise/shims" / bin_name
    if not verify_independent_replacement(shim, forbidden_roots, allowed_roots=allowed_roots):
        return False
    mise_bin = resolve_tool("mise", env, home)
    if not mise_bin:
        return False
    try:
        res = run_cmd([mise_bin, "which", bin_name], env=env, cwd=home, timeout=10)
    except (OSError, subprocess.TimeoutExpired):
        return False
    resolved_raw = (res.stdout or "").strip()
    if res.returncode != 0 or not resolved_raw:
        return False
    resolved_path = Path(resolved_raw)
    if not resolved_path.is_absolute():
        resolved_path = home / resolved_path
    return verify_independent_replacement(resolved_path, forbidden_roots, allowed_roots=allowed_roots)


def evaluate_service_handoff(
    unit_name: str,
    *,
    selected: bool,
    previously_managed: bool,
    companion_owner: str | None,
) -> HandoffDecision:
    """Determine whether built-in user-services may retire a systemd user unit."""
    del unit_name
    if companion_owner:
        return HandoffDecision(False, RemovalIntent.TRANSFER, "companion_owned", companion_owner)
    if not selected and previously_managed:
        return HandoffDecision(True, RemovalIntent.DESELECT, "deselected")
    return HandoffDecision(False, RemovalIntent.DESELECT, "not_retirable")


def _parse_companions(raw: Any) -> tuple[list[str], dict[str, list[str]], list[str], dict[str, str]]:
    """Single strict parser for reconcile.json `companions` entries."""
    if raw is None:
        return [], {}, [], {}
    if not isinstance(raw, list):
        return [], {}, [f"invalid companions config (expected list, got {type(raw).__name__})"], {}

    ordered_ids: list[str] = []
    id_errors: dict[str, list[str]] = {}
    global_errors: list[str] = []
    owned: dict[str, str] = {}
    seen_resources: dict[str, str] = {}
    conflict = False

    for idx, entry in enumerate(raw):
        if not isinstance(entry, dict):
            global_errors.append(f"companions[{idx}] must be an object")
            continue
        cid = entry.get("id")
        if not isinstance(cid, str) or not COMPANION_ID_RE.fullmatch(cid):
            global_errors.append(f"companions[{idx}] has invalid id {cid!r}")
            continue
        if cid in id_errors:
            id_errors[cid].append(f"duplicate companion id '{cid}'")
            continue
        ordered_ids.append(cid)
        id_errors[cid] = []

        if "required" in entry and not isinstance(entry["required"], bool):
            id_errors[cid].append(f"companion '{cid}' field 'required' must be a boolean")

        owns = entry.get("owns", [])
        if not isinstance(owns, list) or not all(isinstance(r, str) and bool(r) and r == r.strip() for r in owns):
            id_errors[cid].append(f"companion '{cid}' field 'owns' must be a list of non-empty trimmed strings")
            continue

        for res in owns:
            if res.startswith("service:") and (unit := res.removeprefix("service:").strip()):
                owned.setdefault(unit, cid)
                res = f"service:{unit}"
            if res not in seen_resources:
                seen_resources[res] = cid
            else:
                conflict = True
                owner = seen_resources[res]
                msg = f"duplicate ownership of '{res}' ('{owner}' and '{cid}')"
                for claimant in {owner, cid}:
                    id_errors[claimant].append(msg)

    # Check after collection so declaration order cannot affect template coverage.
    for unit, cid in owned.items():
        prefix, sep, instance = unit.partition("@")
        template = f"{prefix}@.service"
        if sep and instance.endswith(".service") and unit != template and template in owned:
            conflict = True
            for claimant in {cid, owned[template]}:
                id_errors[claimant].append(f"conflicting ownership of '{unit}' and '{template}'")
    if any(id_errors.values()):
        cause = "conflicting resource ownership" if conflict else "invalid companion configuration"
        for errs in id_errors.values():
            if not errs:
                errs.append(f"companion execution blocked by {cause}")

    return ordered_ids, id_errors, global_errors, owned


def parse_companion_ownership(raw: Any) -> tuple[dict[str, str], list[str]]:
    """Validate declared companions and return ({unit_name: companion_id}, validation_errors)."""
    ordered_ids, id_errors, global_errors, owned = _parse_companions(raw)
    errors = list(dict.fromkeys([*global_errors, *(err for cid in ordered_ids for err in id_errors[cid])]))
    return owned, errors


def _run_companion(ctx: ReconcileContext, engine: str | None, cid: str) -> DomainOutcome:
    domain = f"companion:{cid}"
    unavailable = DomainOutcome(
        domain, status="deferred", summary=f"companion '{cid}' waiting for dotfiles engine",
        reason="companion_executor_unavailable", retry_hint="Install/upgrade dotfiles and run `dotfiles sync`",
    )
    if not engine or not Path(engine).is_file() or not os.access(engine, os.X_OK):
        return unavailable
    cmd = [engine, "__companion", cid]
    if ctx.dry_run:
        cmd.append("--dry-run")
    if ctx.no_sudo:
        cmd.append("--no-sudo")
    if ctx.no_externals:
        cmd.append("--no-externals")
    try:
        with subprocess.Popen(cmd, env=ctx.env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            try:
                stdout, _ = proc.communicate(timeout=35)
            except BaseException:
                # Let the engine kill its companion group before releasing reconcile.lock.
                proc.terminate()
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                raise
        if proc.returncode == 2:  # Older engines reject the hidden subcommand.
            return unavailable
        if proc.returncode:
            raise ValueError(f"engine exited with code {proc.returncode}")
        data = json.loads(stdout)
        if not isinstance(data, dict) or data.get("domain") != domain:
            raise ValueError("unexpected companion domain")
        if data.get("status") not in ("ok", "deferred", "error", "skipped") or not isinstance(data.get("summary"), str) or not data["summary"].strip():
            raise ValueError("invalid companion status or summary")
        for key in ("reason", "retry_hint"):
            if data.get(key) is not None and not isinstance(data[key], str):
                raise ValueError(f"invalid companion {key}")
        for key in ("actions", "issues"):
            if not isinstance(data.get(key), list) or not all(isinstance(item, str) for item in data[key]):
                raise ValueError(f"invalid companion {key}")
        return DomainOutcome(
            domain, status=data["status"], summary=data["summary"], reason=data.get("reason"),
            retry_hint=data.get("retry_hint"), actions=data["actions"], issues=data["issues"],
        )
    except (OSError, ValueError, subprocess.TimeoutExpired, RecursionError) as exc:
        msg = f"companion '{cid}' execution failed: {exc}"
        return DomainOutcome(domain, status="error", summary=msg, reason="companion_exec_failed", issues=[msg])


def _invalid_config_outcome(domain: str, errs: list[str], plural_label: str) -> DomainOutcome:
    return DomainOutcome(
        domain,
        status="error",
        summary=errs[0] if len(errs) == 1 else f"{len(errs)} {plural_label}",
        reason="invalid_companion_config",
        retry_hint="Fix companions config in reconcile.json and run `dotfiles sync`",
        issues=errs,
    )


def reconcile_companions(ctx: ReconcileContext) -> list[DomainOutcome]:
    """Validate ownership before dispatching declared companions to the engine."""
    ordered_ids, id_errors, global_errors, _owned = _parse_companions(ctx.config.get("companions"))
    outcomes: list[DomainOutcome] = []
    if global_errors:
        for err in global_errors:
            ctx.warn(f"companions: {err}")
        return [_invalid_config_outcome("companions", global_errors, "companion config error(s)")]

    engine = (ctx.env.get("DOTFILES_ENGINE_BIN") or "").strip() or resolve_tool("dotfiles", ctx.env, ctx.home)
    for cid in ordered_ids:
        if errs := id_errors[cid]:
            for err in errs:
                ctx.warn(f"companion:{cid}: {err}")
            outcomes.append(_invalid_config_outcome(f"companion:{cid}", errs, "config error(s)"))
            continue
        outcome = _run_companion(ctx, engine, cid)
        if outcome.status == "error":
            ctx.warn(f"{outcome.domain}: {outcome.summary}")
        outcomes.append(outcome)
    return outcomes
