"""User-services domain: user systemd units, WG drop-in, and Alma live process verification."""

from __future__ import annotations

import contextlib
import hashlib
import json
import os
import re
import stat
import subprocess
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from .common import (
    DomainOutcome,
    ReconcileContext,
    error_item_record,
    format_cmd_failure,
    parse_legacy_user_units_state,
    resolve_tool,
    run_checked,
    run_cmd,
)
from .handoff import evaluate_service_handoff, parse_companion_ownership

VALID_NAME_RE = re.compile(r"^[A-Za-z0-9._-]+$")
_BUS_DEFERRED_REC: dict[str, Any] = {
    "status": "deferred",
    "summary": "user systemd bus unavailable",
    "reason": "no_systemd_bus",
    "retry_hint": "Run `dotfiles sync` from an active user session",
    "issues": ["user systemd bus unavailable; live unit reload deferred"],
}
_SSH_MISSING_REC: dict[str, Any] = {
    "status": "deferred",
    "summary": "SSH config not decrypted yet",
    "reason": "ssh_config_missing",
    "retry_hint": "Unlock secrets and run `dotfiles sync`",
    "issues": [],
}
_WG_MISSING_REC: dict[str, Any] = {
    "status": "deferred",
    "summary": "WireGuard topology not decrypted yet",
    "reason": "wg_topology_missing",
    "retry_hint": "Unlock secrets and run `dotfiles sync`",
    "issues": [],
}
_ALMA_RUNTIME_REC: dict[str, Any] = {
    "status": "deferred",
    "summary": "alma-server sandbox runtime unavailable",
    "reason": "alma_runtime_missing",
    "retry_hint": "Install the matching dotfiles release and run `dotfiles sync`",
    "issues": [],
}
_ALMA_MISSING_REC: dict[str, Any] = {
    "status": "deferred",
    "summary": "alma-server binary not installed",
    "reason": "alma_binary_missing",
    "retry_hint": "Run `dotfiles sync` without `--no-externals`",
    "issues": [],
}


@dataclass
class _ServiceRun:
    ctx: ReconcileContext
    systemctl: str
    loaded_units: set[str]
    user_unit_dir: Path
    wants_dir: Path
    actions: list[str]
    df_bin: str | None = None


@dataclass
class _TemplatedPlan:
    prefix: str
    template: str
    current: list[str] = field(default_factory=list)
    prev_builtin: list[str] = field(default_factory=list)
    managed: bool = False
    changed: bool = False
    template_claimed: bool = False
    removed_units: list[str] = field(default_factory=list)
    wants_to_remove: dict[str, Path] = field(default_factory=dict)
    missing_links: list[str] = field(default_factory=list)
    unit_to_remove: bool = False


@dataclass
class _SingleUnitPlan:
    selected: bool = False
    changed: bool = False
    removed: bool = False
    wants_to_remove: bool = False
    unit_to_remove: bool = False
    missing_link: bool = False
    enabled: bool = False
    present: bool = False
    runtime_version: str = ""


def _companion_owner_for_unit(companion_owned: dict[str, str], unit: str) -> str | None:
    if (owner := companion_owned.get(unit)) is not None:
        return owner
    if "@" in unit and unit.endswith(".service"):
        return companion_owned.get(unit.split("@", 1)[0] + "@.service")
    return None


def _read_regular_small(path: Path, max_bytes: int) -> bytes | None:
    fd = -1
    try:
        fd = os.open(str(path), os.O_RDONLY | os.O_NONBLOCK)
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_size > max_bytes:
            return None
        fh = os.fdopen(fd, "rb")
        fd = -1
        with fh:
            return fh.read(max_bytes)
    except OSError:
        return None
    finally:
        if fd >= 0:
            with contextlib.suppress(OSError):
                os.close(fd)


def _sha256_regular_fd(path: Path, *, nofollow: bool = False, require_nonempty: bool = False) -> str | None:
    """FIFO-safe SHA-256 of a regular file (optionally rejecting symlinks and empty files)."""
    flags = os.O_RDONLY | os.O_NONBLOCK | (getattr(os, "O_NOFOLLOW", 0) if nofollow else 0)
    fd = -1
    try:
        fd = os.open(str(path), flags)
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or (require_nonempty and st.st_size <= 0):
            return None
        fh = os.fdopen(fd, "rb")
        fd = -1
        with fh:
            h = hashlib.sha256()
            for chunk in iter(lambda: fh.read(1 << 20), b""):
                h.update(chunk)
            return h.hexdigest()
    except OSError:
        return None
    finally:
        if fd >= 0:
            with contextlib.suppress(OSError):
                os.close(fd)


def _deployed_file_digest(path: Path) -> str:
    return _sha256_regular_fd(path, nofollow=True, require_nonempty=True) or "absent"


def _systemctl_checked(
    ctx: ReconcileContext,
    systemctl: str,
    args: list[str],
    label: str,
    issues: list[str],
    *,
    timeout: float = 15,
    warn_prefix: str = "user-services",
) -> bool:
    return run_checked(ctx, [systemctl, "--user", *args], label, issues, warn_prefix=warn_prefix, timeout=timeout)


def _stop_and_reset_unit(run: _ServiceRun, unit: str, issues: list[str]) -> bool:
    if not _systemctl_checked(run.ctx, run.systemctl, ["stop", unit], f"failed to stop {unit}", issues):
        return False
    run_cmd([run.systemctl, "--user", "reset-failed", unit], env=run.ctx.env, timeout=10)
    run.actions.append(f"stopped {unit}")
    return True


def _unit_is_active(ctx: ReconcileContext, systemctl: str, unit: str, issues: list[str]) -> bool | None:
    """Return True if active (rc=0), False if inactive/not-found (rc=3/4), or None on probe error."""
    res = run_cmd([systemctl, "--user", "is-active", "--quiet", unit], env=ctx.env, timeout=5)
    if res.returncode == 0:
        return True
    if res.returncode in (3, 4):
        return False
    msg = format_cmd_failure(f"systemctl --user is-active {unit} failed", res)
    ctx.warn(f"user-services: {msg}")
    issues.append(msg)
    return None


def _ensure_private_dir(path: Path, dry_run: bool, actions: list[str]) -> None:
    if path.is_symlink():
        raise OSError(f"user-services: refusing symlink at {path}")
    if path.exists() and not path.is_dir():
        raise OSError(f"user-services: refusing non-directory at {path}")
    if dry_run:
        if not path.is_dir():
            actions.append(f"mkdir 0700 {path}")
        return
    path.mkdir(parents=True, exist_ok=True)
    os.chmod(path, 0o700)


def _needs_symlink(link: Path, target: str) -> bool:
    if link.is_dir() and not link.is_symlink():
        raise OSError(f"user-services: refusing to overwrite directory {link}")
    return not (link.is_symlink() and os.readlink(link) == target)


def _path_present_for_removal(path: Path) -> bool:
    if not path.exists() and not path.is_symlink():
        return False
    if path.is_dir() and not path.is_symlink():
        raise OSError(f"user-services: refusing to remove directory {path}")
    return True


def _ensure_symlink(link: Path, target: str, dry_run: bool, actions: list[str]) -> bool:
    if not _needs_symlink(link, target):
        return False
    if dry_run:
        actions.append(f"link {link} -> {target}")
        return True
    link.parent.mkdir(parents=True, exist_ok=True)
    if link.exists() or link.is_symlink():
        link.unlink()
    link.symlink_to(target)
    actions.append(f"linked {link.name}")
    return True


def _remove_file_or_link(path: Path, dry_run: bool, actions: list[str]) -> bool:
    if not _path_present_for_removal(path):
        return False
    if dry_run:
        actions.append(f"remove {path}")
        return True
    path.unlink()
    actions.append(f"removed {path.name}")
    return True


def _key_in_only(key: str, only: set[str]) -> bool:
    return (
        ("refresh" in only and key.startswith("refresh-"))
        or ("tunnels" in only and key in ("tunnel-unit", "ssh-config"))
        or ("vpns" in only and key in ("vpn-unit", "vpns-config"))
        or ("wg" in only and key.startswith("wg-"))
        or ("alma" in only and key.startswith("alma-"))
    )


def _merge_digests(prev_digests: dict[str, str], expected_digests: dict[str, str], only: set[str] | None) -> dict[str, str]:
    if only is None:
        return dict(expected_digests)
    return {
        **{k: v for k, v in prev_digests.items() if not _key_in_only(k, only)},
        **{k: v for k, v in expected_digests.items() if _key_in_only(k, only)},
    }


def _build_final_state(
    prev_state: dict[str, Any],
    tunnels: list[str],
    vpns: list[str],
    has_wg: bool,
    has_alma: bool,
    merged_digests: dict[str, str],
    items: dict[str, dict[str, Any]],
    only: set[str] | None,
) -> dict[str, Any]:
    if only is None:
        return {"tunnels": tunnels, "vpns": vpns, "wg": has_wg, "alma": has_alma, "digests": merged_digests, "items": items}
    return {
        "tunnels": tunnels if "tunnels" in only else list(prev_state.get("tunnels") or []),
        "vpns": vpns if "vpns" in only else list(prev_state.get("vpns") or []),
        "wg": has_wg if "wg" in only else bool(prev_state.get("wg")),
        "alma": has_alma if "alma" in only else bool(prev_state.get("alma")),
        "digests": merged_digests,
        "items": items,
    }


def _plan_templated_units(
    prefix: str,
    template: str,
    current: list[str],
    prev_all: list[str],
    companion_owned: dict[str, str],
    user_unit_dir: Path,
    wants_dir: Path,
    *,
    link_instances: bool,
) -> _TemplatedPlan:
    template_claimed = _companion_owner_for_unit(companion_owned, template) is not None or any(
        u.startswith(prefix) and u.endswith(".service") for u in companion_owned
    )
    prev_builtin = [x for x in prev_all if _companion_owner_for_unit(companion_owned, f"{prefix}{x}.service") is None]
    plan = _TemplatedPlan(prefix, template, current, prev_builtin, bool(current) or bool(prev_all), False, template_claimed)
    if not plan.managed:
        return plan
    for old_name in prev_all:
        unit = f"{prefix}{old_name}.service"
        if evaluate_service_handoff(
            unit, selected=(old_name in current), previously_managed=True, companion_owner=_companion_owner_for_unit(companion_owned, unit)
        ).allowed:
            if unit not in plan.removed_units:
                plan.removed_units.append(unit)
            if _path_present_for_removal(link := wants_dir / unit):
                plan.wants_to_remove[unit] = link
    if link_instances:
        plan.missing_links = [n for n in current if _needs_symlink(wants_dir / f"{prefix}{n}.service", f"../{template}")]
    if not current and plan.removed_units and not template_claimed:
        plan.unit_to_remove = _path_present_for_removal(user_unit_dir / template)
    return plan


def _reconcile_templated_units(
    run: _ServiceRun,
    plan: _TemplatedPlan,
    phase: str,
    issues: list[str],
    *,
    teardown: Callable[[str], bool] | None = None,
    restart_if_inactive: bool = False,
) -> None:
    if phase == "pre":
        if not plan.managed:
            return
        failed_stops: set[str] = set()
        for old_u in dict.fromkeys(plan.removed_units):
            if old_u in run.loaded_units and not _stop_and_reset_unit(run, old_u, issues):
                failed_stops.add(old_u)
                continue
            if teardown is not None and (inst := old_u.removeprefix(plan.prefix).removesuffix(".service")) and not teardown(inst):
                failed_stops.add(old_u)
                continue
            if old_u in plan.wants_to_remove:
                _remove_file_or_link(plan.wants_to_remove[old_u], False, run.actions)
        for name in plan.missing_links:
            _ensure_symlink(run.wants_dir / f"{plan.prefix}{name}.service", f"../{plan.template}", False, run.actions)
        if not plan.current and plan.removed_units and not failed_stops and not plan.template_claimed:
            other = any(u.startswith(plan.prefix) and u.endswith(".service") and u not in plan.removed_units for u in run.loaded_units) or (
                run.wants_dir.is_dir()
                and any(p.name.startswith(plan.prefix) and p.name.endswith(".service") and p.name not in plan.removed_units for p in run.wants_dir.iterdir())
            )
            if not other:
                _remove_file_or_link(run.user_unit_dir / plan.template, False, run.actions)
        return

    for name in plan.current:
        unit = f"{plan.prefix}{name}.service"
        if restart_if_inactive:
            if plan.changed:
                if _systemctl_checked(run.ctx, run.systemctl, ["restart", "--no-block", unit], f"failed to restart {unit}", issues, warn_prefix=""):
                    run.actions.append(f"restarted {unit}")
            elif name in plan.missing_links and _systemctl_checked(
                run.ctx, run.systemctl, ["start", "--no-block", unit], f"failed to start {unit}", issues, warn_prefix=""
            ):
                run.actions.append(f"started {unit}")
        elif (
            plan.changed
            and _unit_is_active(run.ctx, run.systemctl, unit, issues) is True
            and _systemctl_checked(run.ctx, run.systemctl, ["restart", "--no-block", unit], f"failed to restart {unit}", issues, warn_prefix="")
        ):
            run.actions.append(f"restarted {unit}")


# --- Core built-in service handlers -------------------------------------------------------------


def _reconcile_legacy(run: _ServiceRun, wants_to_remove: list[Path], units_to_remove: list[Path], issues: list[str]) -> None:
    loaded_legacy = [u for u in run.loaded_units if u.startswith(("nat-traversal@", "nat-traversal-notify@"))]
    if not (wants_to_remove or units_to_remove or loaded_legacy):
        return
    if not _systemctl_checked(run.ctx, run.systemctl, ["stop", "nat-traversal@*", "nat-traversal-notify@*"], "failed to stop legacy nat-traversal units", issues):
        return
    run_cmd([run.systemctl, "--user", "reset-failed", "nat-traversal@*", "nat-traversal-notify@*"], env=run.ctx.env, timeout=10)
    for p in (*wants_to_remove, *units_to_remove):
        _remove_file_or_link(p, False, run.actions)


def _reconcile_refresh(run: _ServiceRun, changed: bool, issues: list[str]) -> None:
    if (
        changed
        and _unit_is_active(run.ctx, run.systemctl, "refresh-rate-on-power.service", issues) is True
        and _systemctl_checked(
            run.ctx, run.systemctl, ["restart", "refresh-rate-on-power.service"], "failed to restart refresh-rate-on-power.service", issues, warn_prefix=""
        )
    ):
        run.actions.append("restarted refresh-rate-on-power.service")


def _reconcile_tunnels(run: _ServiceRun, plan: _TemplatedPlan, phase: str, issues: list[str]) -> None:
    _reconcile_templated_units(run, plan, phase, issues, restart_if_inactive=True)


# --- Companion-extractable service group (vpns, wg, alma; M4 boundary) --------------------------


def alma_artifact_id(home: Path) -> str:
    """Compute a FIFO-safe cryptographic identity for the installed alma-server payload."""
    cur_path = home / ".local/opt/dotfiles/alma-server/current"
    bin_sha = _sha256_regular_fd(cur_path / "bin/alma-server")
    if bin_sha is None:
        return "absent"
    rel = ""
    with contextlib.suppress(OSError):
        if cur_path.is_symlink():
            rel = re.sub(r"[^A-Za-z0-9._-]+", "_", os.readlink(cur_path).strip())
    if (raw_art := _read_regular_small(cur_path / ".dotfiles-artifact.json", 8192)) is not None:
        with contextlib.suppress(ValueError, UnicodeDecodeError):
            art = json.loads(raw_art.decode("utf-8"))
            if isinstance(art, dict):
                ver = re.sub(r"[^A-Za-z0-9._-]+", "_", str(art.get("version") or "").strip())
                arch = re.sub(r"[^A-Za-z0-9._-]+", "_", str(art.get("archive_sha256") or "").strip())
                if ver or arch:
                    return f"artifact:{ver}:{arch}:rel:{rel}:bin:{bin_sha}"
    ver = ""
    if (raw_ver := _read_regular_small(cur_path / "VERSION", 256)) is not None:
        ver = re.sub(r"[^A-Za-z0-9._-]+", "_", raw_ver.decode("utf-8", errors="replace").strip())
    return f"rel:{rel}:ver:{ver}:sha256:{bin_sha}" if (rel or ver) else f"sha256:{bin_sha}"


def _alma_running_stale_release(ctx: ReconcileContext, systemctl: str) -> str | None:
    """Return a reason string if any process in alma-server.service runs a non-current release."""
    alma_root = ctx.home / ".local/opt/dotfiles/alma-server"
    cur_path = alma_root / "current"
    if not cur_path.exists():
        return None
    want_dir = os.path.realpath(str(cur_path))
    want_prefix = want_dir.rstrip("/") + "/"
    root_prefix = os.path.realpath(str(alma_root)).rstrip("/") + "/"

    pids: set[int] = set()
    cg = run_cmd([systemctl, "--user", "show", "-p", "ControlGroup", "--value", "alma-server.service"], env=ctx.env, timeout=5)
    if cg.returncode == 0 and cg.stdout.strip():
        rel_cg = cg.stdout.strip().lstrip("/")
        for base in (Path("/sys/fs/cgroup"), Path("/sys/fs/cgroup/systemd")):
            if not (cg_dir := base / rel_cg).is_dir():
                continue
            with contextlib.suppress(OSError):
                for dirpath, _dirnames, filenames in os.walk(cg_dir, followlinks=False):
                    if "cgroup.procs" in filenames:
                        with contextlib.suppress(OSError):
                            pids.update(int(ln.strip()) for ln in (Path(dirpath) / "cgroup.procs").read_text(encoding="utf-8").splitlines() if ln.strip().isdigit())
    if not pids:
        mp = run_cmd([systemctl, "--user", "show", "-p", "MainPID", "--value", "alma-server.service"], env=ctx.env, timeout=5)
        if mp.returncode == 0 and mp.stdout.strip().isdigit() and int(mp.stdout.strip()) > 0:
            pids.add(int(mp.stdout.strip()))

    for pid in sorted(pids):
        with contextlib.suppress(OSError):
            target = os.readlink(Path(f"/proc/{pid}/exe"))
            clean = target.removesuffix(" (deleted)")
            if clean.startswith(root_prefix) and (target.endswith(" (deleted)") or not clean.startswith(want_prefix)):
                return f"pid {pid} running stale binary {target} (expected under {want_dir})"
        with contextlib.suppress(OSError):
            for tok in Path(f"/proc/{pid}/cmdline").read_bytes().decode("utf-8", errors="replace").split("\x00"):
                if tok.startswith(root_prefix) and not tok.startswith(want_prefix) and not tok.startswith(f"{cur_path}/"):
                    return f"pid {pid} running stale payload arg {tok} (expected under {want_dir})"
    return None


def _read_alma_desired_enabled(ctx: ReconcileContext) -> bool:
    enabled_path = ctx.state_dir / "alma/enabled"
    if enabled_path.is_file():
        with contextlib.suppress(OSError):
            raw = enabled_path.read_text(encoding="utf-8").strip().lower()
            if raw in ("1", "true", "on"):
                return True
            if raw in ("0", "false", "off"):
                return False
    return ctx.config.get("alma_always_on") is True


def _installed_dotfiles_version(ctx: ReconcileContext) -> str:
    if df_bin := resolve_tool("dotfiles", ctx.env, ctx.home):
        res = run_cmd([df_bin, "--version"], env=ctx.env, timeout=5)
        if res.returncode == 0 and res.stdout.strip():
            return res.stdout.strip().split()[-1]
    return str(ctx.config.get("dotfiles_version") or "")


def _alma_runtime_version(ctx: ReconcileContext) -> str:
    # systemd does not inherit the invoking engine (which may be a disposable
    # bootstrap). Prefer the same persistent paths as the service launcher.
    system_engine = Path(ctx.env.get("DOTFILES_SYSTEM_ENGINE_BIN") or "/usr/local/bin/dotfiles")
    for path in (ctx.home / ".local/share/mise/shims/dotfiles", system_engine):
        if path.is_file() and os.access(path, os.X_OK):
            engine = str(path)
            break
    else:
        return ""
    try:
        if run_cmd([engine, "__runtime-check"], env=ctx.env, timeout=5).returncode != 0:
            return ""
        version = run_cmd([engine, "--version"], env=ctx.env, timeout=5)
    except (OSError, subprocess.TimeoutExpired, UnicodeError):
        return ""
    return version.stdout.strip() if version.returncode == 0 else ""


def _refresh_wg_dropin(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> bool:
    dropin = ctx.home / ".ssh/config.d/10-dotfiles-wg.conf"
    if not dropin.is_file():
        return True
    if df_bin := resolve_tool("dotfiles", ctx.env, ctx.home):
        if run_cmd([df_bin, "network", "wg", "refresh-ssh"], env=ctx.env, timeout=15).returncode == 0:
            actions.append("refreshed 10-dotfiles-wg.conf")
            return True
        msg = f"failed to refresh {dropin}; run 'dotfiles network wg refresh-ssh'"
    else:
        msg = f"dotfiles not found; run 'dotfiles network wg refresh-ssh' to refresh {dropin}"
    ctx.warn(f"user-services: {msg}")
    issues.append(msg)
    return False


def _reconcile_vpns(run: _ServiceRun, plan: _TemplatedPlan, phase: str, issues: list[str]) -> None:
    def _vpn_off(vpn_id: str) -> bool:
        if not run.df_bin:
            return True
        return run_checked(run.ctx, [run.df_bin, "network", "vpn", "off", vpn_id], f"failed to tear down vpn {vpn_id}", issues, warn_prefix="user-services", timeout=15)

    _reconcile_templated_units(run, plan, phase, issues, teardown=_vpn_off, restart_if_inactive=False)


def _reconcile_wg(run: _ServiceRun, plan: _SingleUnitPlan, phase: str, issues: list[str]) -> bool:
    if phase == "pre":
        if not plan.removed:
            return False
        wg_needs_off = False
        if "wg.service" in run.loaded_units:
            if not _stop_and_reset_unit(run, "wg.service", issues):
                return False
            wg_needs_off = True
        dropin = run.ctx.home / ".ssh/config.d/10-dotfiles-wg.conf"
        if wg_needs_off or dropin.exists():
            if run.df_bin:
                if not run_checked(run.ctx, [run.df_bin, "network", "wg", "off"], "failed to run 'dotfiles network wg off'", issues, warn_prefix="user-services", timeout=15):
                    return False
            else:
                dropin.unlink(missing_ok=True)
        if plan.wants_to_remove:
            _remove_file_or_link(run.wants_dir / "wg.service", False, run.actions)
        _remove_file_or_link(run.user_unit_dir / "wg.service", False, run.actions)
        return False

    if (
        plan.selected
        and plan.changed
        and _unit_is_active(run.ctx, run.systemctl, "wg.service", issues) is True
        and _systemctl_checked(run.ctx, run.systemctl, ["restart", "--no-block", "wg.service"], "failed to restart wg.service", issues, warn_prefix="")
    ):
        run.actions.append("restarted wg.service")
        return True
    return False


def _reconcile_alma(run: _ServiceRun, plan: _SingleUnitPlan, phase: str, issues: list[str]) -> None:
    if phase == "pre":
        if plan.removed and ("alma-server.service" not in run.loaded_units or _stop_and_reset_unit(run, "alma-server.service", issues)):
            if plan.wants_to_remove:
                _remove_file_or_link(run.wants_dir / "alma-server.service", False, run.actions)
            _remove_file_or_link(run.user_unit_dir / "alma-server.service", False, run.actions)
        if plan.selected and plan.missing_link:
            _ensure_symlink(run.wants_dir / "alma-server.service", "../alma-server.service", False, run.actions)
        return

    if not plan.selected:
        return
    if plan.enabled and plan.present and plan.runtime_version:
        if plan.changed:
            active_now = _unit_is_active(run.ctx, run.systemctl, "alma-server.service", issues)
            if active_now is True and _systemctl_checked(run.ctx, run.systemctl, ["restart", "alma-server.service"], "failed to restart alma-server.service", issues, timeout=20, warn_prefix=""):
                run.actions.append("restarted alma-server.service")
            elif active_now is False and _systemctl_checked(run.ctx, run.systemctl, ["start", "alma-server.service"], "failed to start alma-server.service", issues, timeout=20, warn_prefix=""):
                run.actions.append("started alma-server.service")
        elif plan.missing_link and _systemctl_checked(run.ctx, run.systemctl, ["start", "alma-server.service"], "failed to start alma-server.service", issues, timeout=20, warn_prefix=""):
            run.actions.append("started alma-server.service")
    elif not plan.enabled:
        active_now = _unit_is_active(run.ctx, run.systemctl, "alma-server.service", issues)
        disable_failed = active_now is None
        if active_now is True:
            if _systemctl_checked(run.ctx, run.systemctl, ["stop", "alma-server.service"], "failed to stop alma-server.service", issues, warn_prefix=""):
                run.actions.append("stopped alma-server.service")
            else:
                disable_failed = True
        if not disable_failed and plan.wants_to_remove:
            _remove_file_or_link(run.wants_dir / "alma-server.service", False, run.actions)


# --- Orchestrator -------------------------------------------------------------------------------


def _parse_service_names(raw: Any, prefix: str, companion_owned: dict[str, str]) -> tuple[list[str], str | None]:
    names = [str(x) for x in raw] if isinstance(raw, list) else []
    for name in names:
        if not VALID_NAME_RE.match(name):
            return [], name
    return [x for x in names if _companion_owner_for_unit(companion_owned, f"{prefix}{x}.service") is None], None


def reconcile_user_services(
    ctx: ReconcileContext,
    prev_entry: dict[str, Any] | None = None,
    only: set[str] | None = None,
) -> DomainOutcome:
    """Reconcile user systemd units, enablement links, WG drop-in, and Alma live version."""
    run_all = only is None
    do_legacy = run_all
    do_refresh = run_all or "refresh" in only
    do_tunnels = run_all or "tunnels" in only
    do_vpns = run_all or "vpns" in only
    do_wg = run_all or "wg" in only
    do_alma = run_all or "alma" in only

    prev_state = (prev_entry or {}).get("state")
    if not isinstance(prev_state, dict):
        prev_state = parse_legacy_user_units_state(ctx.state_dir / "user-units.state") or {}
    raw_prev_items = prev_state.get("items")
    items: dict[str, dict[str, Any]] = (
        {str(k): dict(v) for k, v in raw_prev_items.items() if isinstance(v, dict)} if isinstance(raw_prev_items, dict) else {}
    )
    actions: list[str] = []

    def _err(
        summary: str,
        err_issues: list[str],
        *,
        reason: str = "service_failed",
        hint: str = "Resolve the issue and run `dotfiles sync`",
        state: dict[str, Any] | None = None,
    ) -> DomainOutcome:
        return DomainOutcome("user-services", status="error", summary=summary, reason=reason, retry_hint=hint, actions=actions, issues=err_issues, state=state)

    # Validate companions fail-closed BEFORE any stops, unlinks, or prunes.
    companion_owned, companion_errors = parse_companion_ownership(ctx.config.get("companions"))
    if companion_errors:
        for err in companion_errors:
            ctx.warn(f"user-services: {err}")
        summary = companion_errors[0] if len(companion_errors) == 1 else f"{len(companion_errors)} invalid companion config error(s)"
        return _err(summary, companion_errors, reason="invalid_companion_config", hint="Fix companions config in reconcile.json and run `dotfiles sync`", state=prev_state)

    refresh_owner = _companion_owner_for_unit(companion_owned, "refresh-rate-on-power.service")
    wg_owner = _companion_owner_for_unit(companion_owned, "wg.service")
    alma_owner = _companion_owner_for_unit(companion_owned, "alma-server.service")
    has_refresh = bool(ctx.config.get("refresh_service")) and refresh_owner is None if do_refresh else False
    has_wg = bool(ctx.config.get("wg")) and wg_owner is None if do_wg else False
    has_alma = bool(ctx.config.get("alma")) and alma_owner is None if do_alma else False

    parsed_lists: dict[str, list[str]] = {"tunnels": [], "vpns": []}
    for key, singular, prefix, enabled in (("tunnels", "tunnel", "ssh-tunnel@", do_tunnels), ("vpns", "vpn", "vpn@", do_vpns)):
        if not enabled:
            continue
        parsed, bad = _parse_service_names(ctx.config.get(key), prefix, companion_owned)
        if bad is not None:
            hint = f"Fix the invalid {singular} name and run `dotfiles sync`"
            items[key] = error_item_record([f"invalid {singular} {bad!r}"], reason="invalid_config", retry_hint=hint, plural_noun="service")
            return _err(f"invalid {singular} name {bad!r}", [f"invalid {singular} {bad!r}"], reason="invalid_config", hint=hint, state={**prev_state, "items": items})
        parsed_lists[key] = parsed
    tunnels, vpns = parsed_lists["tunnels"], parsed_lists["vpns"]

    prev_digests = prev_state["digests"] if isinstance(prev_state.get("digests"), dict) else {}
    prev_tunnels = [str(t) for t in prev_state["tunnels"] if VALID_NAME_RE.match(str(t))] if isinstance(prev_state.get("tunnels"), list) else []
    prev_vpns = [str(v) for v in prev_state["vpns"] if VALID_NAME_RE.match(str(v))] if isinstance(prev_state.get("vpns"), list) else []
    prev_wg, prev_alma = bool(prev_state.get("wg")), bool(prev_state.get("alma"))

    digests = ctx.config.get("digests") or {}
    alma_id = alma_artifact_id(ctx.home) if (do_alma and has_alma) else "absent"
    alma_present = alma_id != "absent"
    alma_enabled = _read_alma_desired_enabled(ctx) if (do_alma and has_alma) else False
    alma_binary_missing = do_alma and has_alma and alma_enabled and not alma_present
    alma_runtime = _alma_runtime_version(ctx) if do_alma and has_alma and alma_enabled and alma_present else ""
    alma_runtime_missing = do_alma and has_alma and alma_enabled and alma_present and not alma_runtime
    alma_deferred = _ALMA_MISSING_REC if alma_binary_missing else _ALMA_RUNTIME_REC if alma_runtime_missing else None
    wg_topology_digest = _deployed_file_digest(ctx.home / ".config/dotfiles/wireguard/topology.toml") if (do_wg and has_wg) else "absent"
    wg_topology_missing = do_wg and has_wg and wg_topology_digest == "absent"
    ssh_config_digest = _deployed_file_digest(ctx.home / ".ssh/config") if ((do_tunnels and tunnels) or (do_wg and has_wg)) else "absent"
    ssh_config_missing = do_tunnels and bool(tunnels) and ssh_config_digest == "absent"

    expected_digests: dict[str, str] = {}
    if do_refresh and has_refresh:
        expected_digests.update({"refresh-unit": str(digests.get("refresh_unit") or ""), "refresh-helper": str(digests.get("refresh_helper") or "")})
    if do_tunnels and tunnels:
        expected_digests.update({"tunnel-unit": str(digests.get("tunnel_unit") or ""), "ssh-config": ssh_config_digest})
    if do_vpns and vpns:
        expected_digests.update({"vpn-unit": str(digests.get("vpn_unit") or ""), "vpns-config": str(digests.get("vpns_config") or "")})
    if do_wg and has_wg:
        expected_digests.update({
            "wg-unit": str(digests.get("wg_unit") or ""),
            "wg-topology": wg_topology_digest,
            "wg-cli": _installed_dotfiles_version(ctx),
            "wg-ssh-config": ssh_config_digest,
        })
    if do_alma and has_alma:
        expected_digests.update({
            "alma-unit": str(digests.get("alma_unit") or ""),
            "alma-sandbox": alma_runtime,
            "alma-policy": str(digests.get("alma_policy") or ""),
            "alma-bin": alma_id,
            "alma-enabled": "1" if alma_enabled else "0",
        })

    legacy_wg_cipher, legacy_ssh_cipher = str(digests.get("wg_topology") or ""), str(digests.get("ssh_config") or "")
    wg_topo_migrated = bool(legacy_wg_cipher and prev_digests.get("wg-topology") == legacy_wg_cipher)
    ssh_cfg_migrated = bool(legacy_ssh_cipher and prev_digests.get("ssh-config") == legacy_ssh_cipher)
    wg_ssh_migrated = bool(legacy_ssh_cipher and prev_digests.get("wg-ssh-config") == legacy_ssh_cipher)

    user_unit_dir = ctx.xdg_config / "systemd/user"
    wants_dir = user_unit_dir / "default.target.wants"

    # 1. Read-only planning of strictly scoped disk & unit changes (zero mutations before bus probe).
    tunnel_plan = (
        _plan_templated_units("ssh-tunnel@", "ssh-tunnel@.service", tunnels, prev_tunnels, companion_owned, user_unit_dir, wants_dir, link_instances=not ssh_config_missing)
        if do_tunnels
        else _TemplatedPlan("ssh-tunnel@", "ssh-tunnel@.service")
    )
    vpn_plan = (
        _plan_templated_units("vpn@", "vpn@.service", vpns, prev_vpns, companion_owned, user_unit_dir, wants_dir, link_instances=False)
        if do_vpns
        else _TemplatedPlan("vpn@", "vpn@.service")
    )

    refresh_changed = do_refresh and has_refresh and any(prev_digests.get(k) != expected_digests.get(k) for k in ("refresh-unit", "refresh-helper"))
    tunnel_plan.changed = (
        do_tunnels and bool(tunnels) and not ssh_config_missing
        and (
            prev_digests.get("tunnel-unit") != expected_digests.get("tunnel-unit")
            or (prev_digests.get("ssh-config") != expected_digests.get("ssh-config") and not ssh_cfg_migrated)
            or tunnel_plan.prev_builtin != tunnels
        )
    )
    vpn_plan.changed = (
        do_vpns and bool(vpns)
        and (
            prev_digests.get("vpn-unit") != expected_digests.get("vpn-unit")
            or prev_digests.get("vpns-config") != expected_digests.get("vpns-config")
            or vpn_plan.prev_builtin != vpns
        )
    )
    removed_wg = do_wg and evaluate_service_handoff("wg.service", selected=has_wg, previously_managed=prev_wg, companion_owner=wg_owner).allowed
    wg_plan = _SingleUnitPlan(
        selected=has_wg,
        changed=(
            do_wg and has_wg and not wg_topology_missing
            and (
                not prev_wg
                or prev_digests.get("wg-unit") != expected_digests.get("wg-unit")
                or (prev_digests.get("wg-topology") != expected_digests.get("wg-topology") and not wg_topo_migrated)
            )
        ),
        removed=removed_wg,
        wants_to_remove=_path_present_for_removal(wants_dir / "wg.service") if removed_wg else False,
        unit_to_remove=_path_present_for_removal(user_unit_dir / "wg.service") if removed_wg else False,
    )
    wg_dropin_changed = (
        do_wg and has_wg and not wg_topology_missing
        and (
            wg_plan.changed
            or prev_digests.get("wg-cli") != expected_digests.get("wg-cli")
            or (prev_digests.get("wg-ssh-config") != expected_digests.get("wg-ssh-config") and not wg_ssh_migrated)
        )
    )
    removed_alma = do_alma and evaluate_service_handoff("alma-server.service", selected=has_alma, previously_managed=prev_alma, companion_owner=alma_owner).allowed
    alma_plan = _SingleUnitPlan(
        selected=has_alma,
        changed=(
            do_alma and has_alma and not alma_runtime_missing
            and (not prev_alma or any(prev_digests.get(k) != expected_digests.get(k) for k in ("alma-unit", "alma-sandbox", "alma-policy", "alma-bin", "alma-enabled")))
        ),
        removed=removed_alma,
        wants_to_remove=_path_present_for_removal(wants_dir / "alma-server.service") if (do_alma and ((has_alma and not alma_enabled) or removed_alma)) else False,
        unit_to_remove=_path_present_for_removal(user_unit_dir / "alma-server.service") if removed_alma else False,
        missing_link=_needs_symlink(wants_dir / "alma-server.service", "../alma-server.service") if (do_alma and has_alma and alma_enabled and not alma_runtime_missing) else False,
        enabled=alma_enabled,
        present=alma_present,
        runtime_version=alma_runtime,
    )

    legacy_wants: list[Path] = [p for p in sorted(wants_dir.glob("nat-traversal@*.service")) if _path_present_for_removal(p)] if (do_legacy and wants_dir.is_dir()) else []
    legacy_units: list[Path] = [p for n in ("nat-traversal@.service", "nat-traversal-notify@.service") if _path_present_for_removal(p := user_unit_dir / n)] if do_legacy else []
    legacy_present = bool(legacy_wants or legacy_units)

    private_dirs_needed = [
        *([ctx.xdg_data / "dotfiles/vpn"] if do_vpns and vpns else []),
        *([ctx.xdg_data / "dotfiles/wg"] if do_wg and has_wg else []),
        *([ctx.xdg_data / "dotfiles/alma", ctx.xdg_config / "dotfiles/alma"] if do_alma and has_alma else []),
    ]
    sub_issues: dict[str, list[str]] = {k: [] for k in ("legacy", "refresh", "tunnels", "vpns", "wg", "alma")}

    def _update_in_scope_items(*, bus_deferred: bool = False, global_err: str | None = None) -> None:
        table = (
            ("legacy", do_legacy, legacy_present, None, False),
            ("refresh", do_refresh, refresh_changed, None, has_refresh),
            ("tunnels", do_tunnels, bool(tunnel_plan.removed_units or tunnel_plan.changed or tunnel_plan.missing_links), _SSH_MISSING_REC if ssh_config_missing else None, bool(tunnels)),
            ("vpns", do_vpns, bool(vpn_plan.removed_units or vpn_plan.changed), None, bool(vpns)),
            ("wg", do_wg, bool(wg_plan.removed or wg_plan.changed), _WG_MISSING_REC if wg_topology_missing else None, has_wg),
            ("alma", do_alma, bool(alma_plan.removed or alma_plan.changed or alma_plan.missing_link or (has_alma and not alma_enabled and alma_plan.wants_to_remove)), alma_deferred, has_alma),
        )
        for key, in_scope, needs_bus, deferred_rec, active in table:
            if not in_scope:
                continue
            if sub_issues[key]:
                items[key] = error_item_record(sub_issues[key], reason="service_failed", plural_noun="service")
            elif global_err and needs_bus:
                items[key] = error_item_record([global_err], reason="service_failed", plural_noun="service")
            elif bus_deferred and needs_bus:
                items[key] = dict(_BUS_DEFERRED_REC)
            elif deferred_rec is not None:
                items[key] = dict(deferred_rec)
            elif active:
                items[key] = {"status": "ok"}
            else:
                items.pop(key, None)

    def _deferred_missing(state_out: dict[str, Any]) -> DomainOutcome | None:
        for flag, rec in ((ssh_config_missing, _SSH_MISSING_REC), (wg_topology_missing, _WG_MISSING_REC), (alma_binary_missing, _ALMA_MISSING_REC), (alma_runtime_missing, _ALMA_RUNTIME_REC)):
            if flag:
                return DomainOutcome("user-services", status="deferred", summary=rec["summary"], reason=rec["reason"], retry_hint=rec["retry_hint"], actions=actions, state=state_out)
        return None

    needs_systemd = bool(
        legacy_present or refresh_changed or tunnel_plan.removed_units or tunnel_plan.changed or tunnel_plan.missing_links
        or vpn_plan.removed_units or vpn_plan.changed or wg_plan.removed or wg_plan.changed
        or alma_plan.removed or alma_plan.changed or alma_plan.missing_link or (do_alma and has_alma and not alma_enabled and alma_plan.wants_to_remove)
    )
    has_scoped_unit = (do_refresh and has_refresh) or (do_tunnels and bool(tunnels)) or (do_vpns and bool(vpns)) or (do_wg and has_wg) or (do_alma and has_alma)
    persisted_tunnels = tunnel_plan.prev_builtin if ssh_config_missing else tunnels
    persisted_wg = (prev_wg and wg_owner is None) if wg_topology_missing else has_wg

    if not has_scoped_unit and not needs_systemd:
        _update_in_scope_items()
        if run_all:
            return DomainOutcome("user-services", status="ok", summary="no user services declared", reason="not_selected", state={"items": {}})
        scoped_state = _build_final_state(prev_state, persisted_tunnels, vpns, persisted_wg, has_alma, _merge_digests(prev_digests, expected_digests, only), items, only)
        return DomainOutcome("user-services", status="ok", summary="up to date", reason="not_selected", state=prev_state if ctx.dry_run else scoped_state)

    # Probe user systemd bus BEFORE mutating any wants/ symlinks or unit files.
    systemctl = resolve_tool("systemctl", ctx.env, ctx.home)
    bus_ok = bool(systemctl and run_cmd([systemctl, "--user", "show-environment"], env=ctx.env, timeout=5).returncode == 0)

    alma_stale_reason: str | None = None
    if alma_plan.runtime_version and bus_ok and systemctl:
        alma_active = _unit_is_active(ctx, systemctl, "alma-server.service", sub_issues["alma"])
        if alma_active is True:
            if alma_stale_reason := _alma_running_stale_release(ctx, systemctl):
                alma_plan.changed = needs_systemd = True
                ctx.log(f"user-services: alma-server stale ({alma_stale_reason}); restarting")
        elif alma_active is False:
            alma_plan.changed = needs_systemd = True
        else:
            items["alma"] = error_item_record(sub_issues["alma"], reason="service_failed", plural_noun="service")
            return _err(sub_issues["alma"][0], list(sub_issues["alma"]), state={**prev_state, "items": items})

    if not needs_systemd and not wg_dropin_changed:
        for d in private_dirs_needed:
            _ensure_private_dir(d, ctx.dry_run, actions)
        _update_in_scope_items()
        final_state = _build_final_state(prev_state, persisted_tunnels, vpns, persisted_wg, has_alma, _merge_digests(prev_digests, expected_digests, only), items, only)
        state_out = prev_state if ctx.dry_run else final_state
        return _deferred_missing(state_out) or DomainOutcome("user-services", status="ok", summary=", ".join(actions) if actions else "up to date", actions=actions, state=state_out)

    if ctx.dry_run:
        for d in private_dirs_needed:
            _ensure_private_dir(d, True, actions)
        for p in (*legacy_wants, *legacy_units, *tunnel_plan.wants_to_remove.values(), *vpn_plan.wants_to_remove.values()):
            _remove_file_or_link(p, True, actions)
        for t in tunnel_plan.missing_links:
            _ensure_symlink(wants_dir / f"ssh-tunnel@{t}.service", "../ssh-tunnel@.service", True, actions)
        for flag, path in (
            (wg_plan.wants_to_remove, wants_dir / "wg.service"),
            (wg_plan.unit_to_remove, user_unit_dir / "wg.service"),
            (alma_plan.wants_to_remove, wants_dir / "alma-server.service"),
            (alma_plan.unit_to_remove, user_unit_dir / "alma-server.service"),
            (tunnel_plan.unit_to_remove, user_unit_dir / "ssh-tunnel@.service"),
            (vpn_plan.unit_to_remove, user_unit_dir / "vpn@.service"),
        ):
            if flag:
                _remove_file_or_link(path, True, actions)
        if alma_plan.missing_link:
            _ensure_symlink(wants_dir / "alma-server.service", "../alma-server.service", True, actions)
        if alma_stale_reason:
            actions.append(f"restart alma-server.service ({alma_stale_reason})")
        elif alma_plan.changed and has_alma and alma_enabled and alma_present:
            actions.append("start/restart alma-server.service")
        if wg_dropin_changed:
            actions.append("refresh 10-dotfiles-wg.conf")
        return _deferred_missing(prev_state) or DomainOutcome("user-services", status="ok", summary=", ".join(actions) if actions else "would reconcile user services", actions=actions, state=prev_state)

    # 2. Live systemd reconciliation (deferred cleanly before disk mutations when bus is unavailable).
    wg_restarted = False
    if needs_systemd and not bus_ok:
        deferred_state = dict(prev_state)
        if do_wg and has_wg and wg_dropin_changed and _refresh_wg_dropin(ctx, actions, sub_issues["wg"]):
            deferred_state["digests"] = {**prev_digests, **{k: expected_digests[k] for k in ("wg-cli", "wg-ssh-config") if k in expected_digests}}
        msg = "user systemd bus unavailable; live unit reload deferred"
        ctx.warn(f"user-services: {msg}")
        _update_in_scope_items(bus_deferred=True)
        deferred_state["items"] = items
        return DomainOutcome("user-services", status="deferred", summary="user systemd bus unavailable", reason="no_systemd_bus", retry_hint="Run `dotfiles sync` from an active user session", actions=actions, issues=[*sub_issues["wg"], msg], state=deferred_state)

    for d in private_dirs_needed:
        _ensure_private_dir(d, False, actions)

    if needs_systemd and systemctl:
        list_patterns = [
            *(["ssh-tunnel@*.service"] if do_tunnels and (tunnels or tunnel_plan.removed_units) else []),
            *(["vpn@*.service"] if do_vpns and (vpns or vpn_plan.removed_units) else []),
            *(["wg.service"] if do_wg and (has_wg or wg_plan.removed) else []),
            *(["alma-server.service"] if do_alma and (has_alma or alma_plan.removed) else []),
            *(["nat-traversal@*", "nat-traversal-notify@*"] if do_legacy else []),
        ]
        loaded_units: set[str] = set()
        if list_patterns:
            lu = run_cmd([systemctl, "--user", "list-units", "--full", "--all", "--no-legend", *list_patterns], env=ctx.env, timeout=10)
            if lu.returncode != 0:
                msg = format_cmd_failure("systemctl --user list-units failed", lu)
                ctx.warn(f"user-services: {msg}")
                _update_in_scope_items(global_err=msg)
                return _err(msg, [msg], state={**prev_state, "items": items})
            loaded_units = {line.split()[0] for line in (lu.stdout or "").splitlines() if line.strip()}

        df_bin = resolve_tool("dotfiles", ctx.env, ctx.home) if ((do_vpns and vpn_plan.managed) or wg_plan.removed) else None
        run = _ServiceRun(ctx, systemctl, loaded_units, user_unit_dir, wants_dir, actions, df_bin)

        if do_legacy:
            _reconcile_legacy(run, legacy_wants, legacy_units, sub_issues["legacy"])
        if do_tunnels:
            _reconcile_tunnels(run, tunnel_plan, "pre", sub_issues["tunnels"])
        if do_vpns:
            _reconcile_vpns(run, vpn_plan, "pre", sub_issues["vpns"])
        if do_wg:
            _reconcile_wg(run, wg_plan, "pre", sub_issues["wg"])
        if do_alma:
            _reconcile_alma(run, alma_plan, "pre", sub_issues["alma"])

        dr = run_cmd([systemctl, "--user", "daemon-reload"], env=ctx.env, timeout=15)
        if dr.returncode != 0:
            msg = format_cmd_failure("systemctl --user daemon-reload failed", dr)
            ctx.warn(msg)
            _update_in_scope_items(global_err=msg)
            return _err(msg, [*(i for errs in sub_issues.values() for i in errs), msg], hint="Run `dotfiles sync` from an active user session", state={**prev_state, "items": items})

        if do_refresh:
            _reconcile_refresh(run, refresh_changed, sub_issues["refresh"])
        if do_tunnels:
            _reconcile_tunnels(run, tunnel_plan, "post", sub_issues["tunnels"])
        if do_vpns:
            _reconcile_vpns(run, vpn_plan, "post", sub_issues["vpns"])
        if do_wg:
            wg_restarted = _reconcile_wg(run, wg_plan, "post", sub_issues["wg"])
        if do_alma:
            _reconcile_alma(run, alma_plan, "post", sub_issues["alma"])

    if do_wg and has_wg and wg_dropin_changed and not wg_restarted:
        _refresh_wg_dropin(ctx, actions, sub_issues["wg"])

    _update_in_scope_items()
    issues = [i for errs in sub_issues.values() for i in errs]
    final_state = _build_final_state(prev_state, persisted_tunnels, vpns, persisted_wg, has_alma, _merge_digests(prev_digests, expected_digests, only), items, only)
    if issues:
        partial_state = _build_final_state(
            prev_state,
            persisted_tunnels if (do_tunnels and not sub_issues["tunnels"]) else prev_tunnels,
            vpns if (do_vpns and not sub_issues["vpns"]) else prev_vpns,
            persisted_wg if (do_wg and not sub_issues["wg"]) else prev_wg,
            has_alma if (do_alma and not sub_issues["alma"]) else prev_alma,
            prev_digests,
            items,
            only,
        )
        return _err(f"{len(issues)} service error(s)", issues, state=partial_state)
    return _deferred_missing(final_state) or DomainOutcome("user-services", status="ok", summary=", ".join(actions) if actions else "up to date", actions=actions, state=final_state)
