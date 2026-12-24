"""Proof-based handoff verification and fail-closed companion boundary checks."""

from __future__ import annotations

import os
import re
import stat
import subprocess
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any

from .common import DomainOutcome, ReconcileContext, resolve_tool

COMPANION_ID_RE = re.compile(r"^[a-z0-9][a-z0-9_-]*$")
COMPANION_DIR_COMPONENTS: tuple[tuple[str, str], ...] = (
    (".local", ".local"),
    ("libexec", ".local/libexec"),
    ("dotfiles", ".local/libexec/dotfiles"),
    ("reconcile.d", ".local/libexec/dotfiles/reconcile.d"),
)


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
    for root in roots:
        try:
            if path.is_relative_to(root):
                return True
        except ValueError:
            continue
    return False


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
    if forbidden_roots is None:
        raw_home = (env.get("HOME") if env is not None else os.environ.get("HOME")) or ""
        home_dir = Path(raw_home) if raw_home else Path.home()
        raw_xdg_data = (env.get("XDG_DATA_HOME") if env is not None else os.environ.get("XDG_DATA_HOME")) or ""
        xdg_data = Path(raw_xdg_data) if raw_xdg_data else (home_dir / ".local/share")
        effective_forbidden: tuple[Path, ...] = (
            home_dir / ".local/opt/dotfiles",
            xdg_data / "fonts/dotfiles",
        )
    else:
        effective_forbidden = forbidden_roots
    try:
        resolved_forbidden = tuple(r.resolve() for r in effective_forbidden)
    except OSError as exc:
        return False, f"cannot resolve forbidden root: {exc}"

    access_mode = os.X_OK if executable else os.R_OK
    if not probe_path.is_file() or not os.access(probe_path, access_mode):
        return False, f"missing replacement path {probe_path}"
    try:
        if _under_any(probe_path.resolve(), resolved_forbidden):
            return False, f"replacement path {probe_path} resolves inside forbidden root"
    except OSError as exc:
        return False, f"cannot resolve replacement path {probe_path}: {exc}"

    for extra in extra_paths:
        if not extra.is_file() or not os.access(extra, os.R_OK):
            return False, f"missing replacement path {extra}"
        try:
            if _under_any(extra.resolve(), resolved_forbidden):
                return False, f"replacement path {extra} resolves inside forbidden root"
        except OSError as exc:
            return False, f"cannot resolve replacement path {extra}: {exc}"

    try:
        status = subprocess.run(
            ["dpkg-query", "-W", "-f=${db:Status-Status}", package],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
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
        parent_resolved = candidate.parent.resolve()
        if _under_any(parent_resolved, resolved_forbidden) and not _under_any(
            parent_resolved, resolved_allowed
        ):
            return False
        target = candidate.resolve()
    except OSError:
        return False
    return not (_under_any(target, resolved_forbidden) and not _under_any(target, resolved_allowed))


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
        res = subprocess.run(
            [mise_bin, "which", bin_name],
            env=env,
            cwd=str(home),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    resolved_raw = (res.stdout or "").strip()
    if res.returncode != 0 or not resolved_raw:
        return False
    resolved_path = Path(resolved_raw)
    if not resolved_path.is_absolute():
        resolved_path = home / resolved_path
    return verify_independent_replacement(
        resolved_path,
        forbidden_roots,
        allowed_roots=allowed_roots,
    )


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
        return HandoffDecision(
            allowed=False,
            intent=RemovalIntent.TRANSFER,
            reason="companion_owned",
            detail=companion_owner,
        )
    if not selected and previously_managed:
        return HandoffDecision(
            allowed=True,
            intent=RemovalIntent.DESELECT,
            reason="deselected",
        )
    return HandoffDecision(
        allowed=False,
        intent=RemovalIntent.DESELECT,
        reason="not_retirable",
    )


def parse_companion_ownership(raw: Any) -> tuple[dict[str, str], list[str]]:
    """Validate declared companions and return ({unit_name: companion_id}, validation_errors)."""
    if raw is None:
        return {}, []
    if not isinstance(raw, list):
        return {}, [f"invalid companions config (expected list, got {type(raw).__name__})"]

    owned: dict[str, str] = {}
    errors: list[str] = []
    seen_ids: set[str] = set()
    seen_resources: dict[str, str] = {}

    for idx, entry in enumerate(raw):
        if not isinstance(entry, dict):
            errors.append(f"companions[{idx}] must be an object")
            continue
        cid = entry.get("id")
        if not isinstance(cid, str) or not COMPANION_ID_RE.fullmatch(cid):
            errors.append(f"companions[{idx}] has invalid id {cid!r}")
            continue
        if cid in seen_ids:
            errors.append(f"duplicate companion id '{cid}'")
        else:
            seen_ids.add(cid)

        if "required" in entry and not isinstance(entry["required"], bool):
            errors.append(f"companion '{cid}' field 'required' must be a boolean")

        owns = entry.get("owns", [])
        if not isinstance(owns, list) or not all(
            isinstance(r, str) and bool(r) and r == r.strip() for r in owns
        ):
            errors.append(
                f"companion '{cid}' field 'owns' must be a list of non-empty trimmed strings"
            )
            continue

        for res in owns:
            prev_owner = seen_resources.get(res)
            if prev_owner is not None:
                if prev_owner == cid:
                    errors.append(f"companion '{cid}' lists duplicate resource '{res}'")
                else:
                    errors.append(
                        f"resource '{res}' is claimed by multiple companions ('{prev_owner}' and '{cid}')"
                    )
            else:
                seen_resources[res] = cid
            if res.startswith("service:"):
                unit = res.removeprefix("service:").strip()
                if unit:
                    owned.setdefault(unit, cid)

    return owned, errors


def companion_owned_services(config: dict[str, Any]) -> dict[str, str]:
    """Return {unit_name: companion_id} for all valid declared companion service claims."""
    owned, _errors = parse_companion_ownership(config.get("companions"))
    return owned


def _validate_trusted_dir(
    path: Path,
    label: str,
    euid: int,
    domain: str,
    companion_id: str,
    *,
    missing_is_error: bool = False,
) -> DomainOutcome | None:
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        if missing_is_error:
            msg = f"{label} directory does not exist"
            return DomainOutcome(
                domain,
                status="error",
                summary=msg,
                reason="unsafe_companion_path",
                retry_hint=f"Fix {label} and run `dotfiles sync`",
                issues=[msg],
            )
        return DomainOutcome(
            domain,
            status="deferred",
            summary=f"companion '{companion_id}' not installed",
            reason="companion_not_installed",
            retry_hint=f"Install companion '{companion_id}' and run `dotfiles sync`",
        )
    except OSError as exc:
        msg = f"cannot stat {label}: {exc}"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Fix permissions/ownership on {label} and run `dotfiles sync`",
            issues=[msg],
        )
    if stat.S_ISLNK(st.st_mode):
        msg = f"{label} must not be a symlink"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Replace symlink at {label} with a directory and run `dotfiles sync`",
            issues=[msg],
        )
    if not stat.S_ISDIR(st.st_mode):
        msg = f"{label} is not a directory"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Fix {label} and run `dotfiles sync`",
            issues=[msg],
        )
    if st.st_uid not in (euid, 0):
        msg = f"{label} has untrusted owner uid {st.st_uid}"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Fix ownership on {label} and run `dotfiles sync`",
            issues=[msg],
        )
    mode = st.st_mode & 0o7777
    if mode & 0o022:
        msg = f"{label} is group/world-writable (mode 0o{mode:04o})"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Run `chmod go-w {path}` and retry `dotfiles sync`",
            issues=[msg],
        )
    return None


def inspect_companion_path(home: Path, companion_id: str) -> DomainOutcome:
    """Inspect $HOME down through ~/.local/libexec/dotfiles/reconcile.d/<id> without executing it."""
    domain = f"companion:{companion_id}"
    euid = os.geteuid()
    cur = home
    home_err = _validate_trusted_dir(cur, "home", euid, domain, companion_id, missing_is_error=True)
    if home_err is not None:
        return home_err
    for comp, label in COMPANION_DIR_COMPONENTS:
        cur = cur / comp
        dir_err = _validate_trusted_dir(cur, label, euid, domain, companion_id)
        if dir_err is not None:
            return dir_err

    candidate = cur / companion_id
    cand_label = f".local/libexec/dotfiles/reconcile.d/{companion_id}"
    try:
        st = os.lstat(candidate)
    except FileNotFoundError:
        return DomainOutcome(
            domain,
            status="deferred",
            summary=f"companion '{companion_id}' not installed",
            reason="companion_not_installed",
            retry_hint=f"Install companion '{companion_id}' and run `dotfiles sync`",
        )
    except OSError as exc:
        msg = f"cannot stat {cand_label}: {exc}"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Fix permissions/ownership on {cand_label} and run `dotfiles sync`",
            issues=[msg],
        )
    if stat.S_ISLNK(st.st_mode):
        msg = f"{cand_label} must not be a symlink"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Install a regular executable file at {cand_label} and run `dotfiles sync`",
            issues=[msg],
        )
    if not stat.S_ISREG(st.st_mode):
        msg = f"{cand_label} is not a regular file"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Install a regular executable file at {cand_label} and run `dotfiles sync`",
            issues=[msg],
        )
    if st.st_uid not in (euid, 0):
        msg = f"{cand_label} has untrusted owner uid {st.st_uid}"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Fix ownership on {cand_label} and run `dotfiles sync`",
            issues=[msg],
        )
    mode = st.st_mode & 0o7777
    if mode & 0o022:
        msg = f"{cand_label} is group/world-writable (mode 0o{mode:04o})"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Run `chmod go-w {candidate}` and retry `dotfiles sync`",
            issues=[msg],
        )
    if not os.access(candidate, os.X_OK):
        msg = f"{cand_label} is not executable"
        return DomainOutcome(
            domain,
            status="error",
            summary=msg,
            reason="unsafe_companion_path",
            retry_hint=f"Run `chmod u+x {candidate}` and retry `dotfiles sync`",
            issues=[msg],
        )
    return DomainOutcome(
        domain,
        status="ok",
        summary=f"companion '{companion_id}' installed",
        reason="companion_present",
    )


def reconcile_companions(ctx: ReconcileContext) -> list[DomainOutcome]:
    """Validate declared companions and inspect reconcile.d/<id> presence without executing."""
    raw = ctx.config.get("companions")
    if raw is None:
        return []
    if not isinstance(raw, list):
        msg = f"invalid companions config (expected list, got {type(raw).__name__})"
        ctx.warn(f"companions: {msg}")
        return [
            DomainOutcome(
                "companions",
                status="error",
                summary=msg,
                reason="invalid_companion_config",
                retry_hint="Fix companions config in reconcile.json and run `dotfiles sync`",
                issues=[msg],
            )
        ]
    if not raw:
        return []

    ordered_ids: list[str] = []
    id_errors: dict[str, list[str]] = {}
    global_errors: list[str] = []
    seen_resources: dict[str, str] = {}

    for idx, entry in enumerate(raw):
        if not isinstance(entry, dict):
            global_errors.append(f"companions[{idx}] must be an object")
            continue
        cid = entry.get("id")
        if not isinstance(cid, str) or not COMPANION_ID_RE.fullmatch(cid):
            global_errors.append(f"companions[{idx}] has invalid id {cid!r}")
            continue
        if cid not in id_errors:
            ordered_ids.append(cid)
            id_errors[cid] = []
        else:
            id_errors[cid].append(f"duplicate companion id '{cid}'")

        if "required" in entry and not isinstance(entry["required"], bool):
            id_errors[cid].append(f"companion '{cid}' field 'required' must be a boolean")

        owns = entry.get("owns", [])
        if not isinstance(owns, list) or not all(isinstance(r, str) and bool(r.strip()) for r in owns):
            id_errors[cid].append(f"companion '{cid}' field 'owns' must be a list of non-empty strings")
            continue

        for res in owns:
            prev_owner = seen_resources.get(res)
            if prev_owner is not None:
                if prev_owner == cid:
                    id_errors[cid].append(f"companion '{cid}' lists duplicate resource '{res}'")
                else:
                    msg = f"resource '{res}' is claimed by multiple companions ('{prev_owner}' and '{cid}')"
                    if msg not in id_errors[prev_owner]:
                        id_errors[prev_owner].append(msg)
                    id_errors[cid].append(msg)
            else:
                seen_resources[res] = cid

    outcomes: list[DomainOutcome] = []
    if global_errors:
        for err in global_errors:
            ctx.warn(f"companions: {err}")
        outcomes.append(
            DomainOutcome(
                "companions",
                status="error",
                summary=(
                    global_errors[0]
                    if len(global_errors) == 1
                    else f"{len(global_errors)} companion config error(s)"
                ),
                reason="invalid_companion_config",
                retry_hint="Fix companions config in reconcile.json and run `dotfiles sync`",
                issues=global_errors,
            )
        )

    for cid in ordered_ids:
        errs = id_errors[cid]
        if errs:
            for err in errs:
                ctx.warn(f"companion:{cid}: {err}")
            outcomes.append(
                DomainOutcome(
                    f"companion:{cid}",
                    status="error",
                    summary=errs[0] if len(errs) == 1 else f"{len(errs)} config error(s)",
                    reason="invalid_companion_config",
                    retry_hint="Fix companions config in reconcile.json and run `dotfiles sync`",
                    issues=errs,
                )
            )
            continue
        outcome = inspect_companion_path(ctx.home, cid)
        if outcome.status == "error":
            ctx.warn(f"{outcome.domain}: {outcome.summary}")
        outcomes.append(outcome)

    return outcomes
