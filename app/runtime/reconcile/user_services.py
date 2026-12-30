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
    df_bin: str | None
    prev_digests: dict[str, str]
    pending: dict[str, list[str]]


@dataclass
class _TemplatedPlan:
    prefix: str
    template: str
    current: list[str] = field(default_factory=list)
    prev_builtin: list[str] = field(default_factory=list)
    managed: bool = False
    changed: bool = False
    removed_units: list[str] = field(default_factory=list)
    wants_to_remove: dict[str, Path] = field(default_factory=dict)
    missing_links: list[str] = field(default_factory=list)
    unit_to_remove: bool = False


@dataclass
class _SingleUnitPlan:
    selected: bool = False
    previously_managed: bool = False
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


def _change_unit(run: _ServiceRun, action: str, unit: str, issues: list[str], *flags: str, timeout: float = 15) -> bool:
    if not run.ctx.dry_run and not run_checked(
        run.ctx, [run.systemctl, "--user", action, *flags, unit], f"failed to {action} {unit}",
        issues, warn_prefix="user-services", timeout=timeout,
    ):
        return False
    run.actions.append(f"{action} {unit}")
    return True


def _stop_and_reset_unit(run: _ServiceRun, unit: str, issues: list[str]) -> bool:
    if not _change_unit(run, "stop", unit, issues):
        return False
    if not run.ctx.dry_run:
        run_cmd([run.systemctl, "--user", "reset-failed", unit], env=run.ctx.env, timeout=10)
    return True


def _reconcile_network_unit(run: _ServiceRun, unit: str, group: str, managed: bool, issues: list[str]) -> bool:
    active = _unit_is_active(run.ctx, run.systemctl, unit, issues)
    # VPN and WireGuard are started on demand, never by reconciliation.
    if not active:
        return False
    keys = ("vpn-unit", "vpns-config") if group == "vpns" else ("wg-unit", "wg-topology")
    digests = (run.prev_digests.get(key) for key in keys)
    if managed and all(isinstance(digest, str) and digest not in ("", "absent") for digest in digests):
        return _change_unit(run, "restart", unit, issues, "--no-block")
    run.pending.setdefault(group, []).append(unit)
    return False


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
    plan = _TemplatedPlan(prefix, template, current, prev_builtin, bool(current) or bool(prev_all))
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
                run.actions.append(f"disable {old_u}")
                _remove_file_or_link(plan.wants_to_remove[old_u], run.ctx.dry_run, run.actions)
        for name in plan.missing_links:
            _ensure_symlink(run.wants_dir / f"{plan.prefix}{name}.service", f"../{plan.template}", run.ctx.dry_run, run.actions)
        if plan.unit_to_remove and not failed_stops:
            other = any(u.startswith(plan.prefix) and u.endswith(".service") and u not in plan.removed_units for u in run.loaded_units) or (
                run.wants_dir.is_dir()
                and any(p.name.startswith(plan.prefix) and p.name.endswith(".service") and p.name not in plan.removed_units for p in run.wants_dir.iterdir())
            )
            if not other:
                _remove_file_or_link(run.user_unit_dir / plan.template, run.ctx.dry_run, run.actions)
        return

    for name in plan.current:
        unit = f"{plan.prefix}{name}.service"
        if restart_if_inactive:
            if plan.changed:
                _change_unit(run, "restart", unit, issues, "--no-block")
            elif name in plan.missing_links:
                _change_unit(run, "start", unit, issues, "--no-block")
        elif plan.changed:
            _reconcile_network_unit(run, unit, "vpns", name in plan.prev_builtin, issues)


# --- Core built-in service handlers -------------------------------------------------------------


def _reconcile_refresh(run: _ServiceRun, changed: bool, issues: list[str]) -> None:
    unit = "refresh-rate-on-power.service"
    if changed and _unit_is_active(run.ctx, run.systemctl, unit, issues) is True:
        _change_unit(run, "restart", unit, issues)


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


def _remove_managed_dropin(dropin: Path, actions: list[str], headers: tuple[bytes, ...]) -> None:
    """Fallback only when the lifecycle CLI is unavailable."""
    for directory in (dropin.parent.parent, dropin.parent):
        meta = directory.lstat()
        if not stat.S_ISDIR(meta.st_mode) or meta.st_uid != os.getuid() or meta.st_mode & 0o022:
            raise OSError(f"unsafe SSH directory for {dropin.name}")
    meta = dropin.lstat()
    if not stat.S_ISREG(meta.st_mode) or meta.st_uid != os.getuid():
        raise OSError(f"refusing to remove unmanaged {dropin.name}")
    with os.fdopen(os.open(dropin, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
        if not os.path.samestat(meta, os.fstat(f.fileno())) or f.readline(max(map(len, headers)) + 1).rstrip(b"\n") not in headers:
            raise OSError(f"refusing to remove unmanaged {dropin.name}")
        dropin.unlink()
    actions.append(f"removed {dropin.name}")


def _reconcile_mesh_dropin(ctx: ReconcileContext, actions: list[str]) -> dict[str, Any] | None:
    """Let the locked CLI project active auto instances or retire managed aliases."""
    dropin = ctx.home / ".ssh/config.d/10-dotfiles-mesh.conf"
    selected = ctx.has_bundle("mesh")
    if not selected and not _path_present_for_removal(dropin):
        return None
    if ctx.dry_run:
        actions.append(f"refresh {dropin.name}")
    elif df_bin := resolve_tool("dotfiles", ctx.env, ctx.home):
        if run_cmd([df_bin, "network", "mesh", "refresh-ssh"], env=ctx.env, timeout=15).returncode:
            raise OSError("failed to refresh mesh aliases; run 'dotfiles network mesh refresh-ssh'")
        actions.append(f"refreshed {dropin.name}")
    elif not selected:
        _remove_managed_dropin(dropin, actions, (b"# Managed by dotfiles network mesh",))
    else:
        return {"status": "deferred", "reason": "mesh_cli_missing", "summary": "mesh SSH refresh needs dotfiles",
                "retry_hint": "Run `dotfiles sync` after installing dotfiles"}
    return None


def _refresh_wg_dropin(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> bool:
    dropin = ctx.home / ".ssh/config.d/10-dotfiles-wg.conf"
    if not dropin.is_file():
        return True
    if ctx.dry_run:
        actions.append("refresh 10-dotfiles-wg.conf")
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
        run.actions.append(f"vpn off {vpn_id}")
        return run.ctx.dry_run or run_checked(run.ctx, [run.df_bin, "network", "vpn", "off", vpn_id], f"failed to tear down vpn {vpn_id}", issues, warn_prefix="user-services", timeout=15)

    _reconcile_templated_units(run, plan, phase, issues, teardown=_vpn_off, restart_if_inactive=False)


_WG_RETIRE = "retire wg (wg.service, nm wg0, 10-dotfiles-wg.conf)"
_WG_HEADERS = (
    b"# Managed by `dotfiles network wg` (kernel L3 wg0). Removed automatically on `wg off`.",
    b"# Managed by `dotfiles network wg` (role: responder, kernel L3 wg0). Removed automatically on `wg off`.",
)


def _retire_wg_without_cli(run: _ServiceRun) -> None:
    """Remove managed aliases, but never guess which NetworkManager UUID to delete."""
    ctx = run.ctx
    with contextlib.suppress(FileNotFoundError):
        _remove_managed_dropin(ctx.home / ".ssh/config.d/10-dotfiles-wg.conf", run.actions, _WG_HEADERS)
    state = ctx.state_dir / "wg"
    if state.is_symlink():
        raise OSError("refusing symlinked wg state directory")
    (state / "enabled").unlink(missing_ok=True)
    nmcli = resolve_tool("nmcli", ctx.env, ctx.home)
    if not nmcli:
        raise OSError("nmcli missing; cannot verify wg0 retirement")
    inventory = run_cmd([nmcli, "-t", "-f", "UUID,TYPE", "connection", "show"], env=ctx.env, timeout=10)
    if inventory.returncode:
        raise OSError("cannot list NetworkManager profiles to verify wg0 retirement")
    for line in inventory.stdout.splitlines():
        uuid, _, kind = line.partition(":")
        if not uuid or not kind or ":" in kind:
            raise OSError("invalid NetworkManager inventory")
        if kind == "wireguard":
            probe = run_cmd([nmcli, "-g", "connection.interface-name", "connection", "show", "uuid", uuid], env=ctx.env, timeout=10)
            if probe.returncode or probe.stdout.strip() in ("", "wg0") or "\n" in probe.stdout.strip():
                raise OSError("cannot confirm wg0 retirement; install dotfiles and run `dotfiles sync`")


def _reconcile_wg(run: _ServiceRun, plan: _SingleUnitPlan, phase: str, issues: list[str]) -> bool:
    if phase != "pre":
        return plan.selected and plan.changed and _reconcile_network_unit(run, "wg.service", "wg", plan.previously_managed, issues)
    if not plan.removed:
        return False
    try:
        # The CLI stops the keeper under its lifecycle lock, even if it started
        # after list-units. Only the thin fallback needs to stop it here.
        if "wg.service" in run.loaded_units:
            if run.df_bin:
                run.actions.append("stop wg.service")
            elif not _stop_and_reset_unit(run, "wg.service", issues):
                return False
        run.actions.append(_WG_RETIRE)
        if not run.ctx.dry_run and run.df_bin:
            if not run_checked(
                run.ctx, [run.df_bin, "network", "wg", "off", "--retire"],
                "failed to retire wg", issues, warn_prefix="user-services", timeout=30,
            ):
                return False
        elif not run.ctx.dry_run:
            _retire_wg_without_cli(run)
        if plan.wants_to_remove:
            run.actions.append("disable wg.service")
            _remove_file_or_link(run.wants_dir / "wg.service", run.ctx.dry_run, run.actions)
        if plan.unit_to_remove:
            _remove_file_or_link(run.user_unit_dir / "wg.service", run.ctx.dry_run, run.actions)
    except (OSError, subprocess.TimeoutExpired, UnicodeError) as exc:
        issues.append(f"failed to retire wg: {exc}")
    return False


def _reconcile_alma(run: _ServiceRun, plan: _SingleUnitPlan, phase: str, issues: list[str]) -> None:
    unit = "alma-server.service"
    if phase == "pre":
        if plan.removed and (unit not in run.loaded_units or _stop_and_reset_unit(run, unit, issues)):
            if plan.wants_to_remove:
                _remove_file_or_link(run.wants_dir / unit, run.ctx.dry_run, run.actions)
            if plan.unit_to_remove:
                _remove_file_or_link(run.user_unit_dir / unit, run.ctx.dry_run, run.actions)
        if plan.selected and plan.missing_link:
            _ensure_symlink(run.wants_dir / unit, "../alma-server.service", run.ctx.dry_run, run.actions)
        return

    if not plan.selected:
        return
    if plan.enabled and plan.present and plan.runtime_version:
        if plan.changed:
            active = _unit_is_active(run.ctx, run.systemctl, unit, issues)
            if active is not None:
                _change_unit(run, "restart" if active else "start", unit, issues, timeout=20)
        elif plan.missing_link:
            _change_unit(run, "start", unit, issues, timeout=20)
    elif not plan.enabled:
        active = _unit_is_active(run.ctx, run.systemctl, unit, issues)
        if active is None or (active and not _change_unit(run, "stop", unit, issues)):
            return
        if plan.wants_to_remove:
            run.actions.append(f"disable {unit}")
            _remove_file_or_link(run.wants_dir / unit, run.ctx.dry_run, run.actions)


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
    do_refresh = run_all or "refresh" in only
    do_tunnels = run_all or "tunnels" in only
    do_vpns = run_all or "vpns" in only
    do_wg = run_all or "wg" in only
    do_mesh = run_all or "mesh" in only
    do_alma = run_all or "alma" in only

    prev_state = (prev_entry or {}).get("state")
    if not isinstance(prev_state, dict):
        prev_state = {}
    raw_prev_items = prev_state.get("items")
    items: dict[str, dict[str, Any]] = (
        {str(k): dict(v) for k, v in raw_prev_items.items() if isinstance(v, dict)} if isinstance(raw_prev_items, dict) else {}
    )
    items.pop("legacy", None)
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
    has_refresh = ctx.config.get("refresh_service") is True and refresh_owner is None if do_refresh else False
    has_wg = ctx.config.get("wg") is True and wg_owner is None if do_wg else False
    has_alma = ctx.has_bundle("alma") and alma_owner is None if do_alma else False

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
            or prev_digests.get("ssh-config") != expected_digests.get("ssh-config")
            or tunnel_plan.prev_builtin != tunnels
        )
    )
    # Adopt the canonical catalog digest without bouncing an active VPN for a format change.
    old_config = prev_digests.get("vpns-config")
    new_config = expected_digests.get("vpns-config", "")
    migrating = isinstance(old_config, str) and re.fullmatch(r"[0-9a-fA-F]{64}", old_config) and new_config.startswith("json:")
    vpn_plan.changed = (
        do_vpns and bool(vpns)
        and (
            prev_digests.get("vpn-unit") != expected_digests.get("vpn-unit")
            or (old_config != new_config and not migrating)
            or set(vpn_plan.prev_builtin) != set(vpns)
        )
    )
    removed_wg = do_wg and evaluate_service_handoff("wg.service", selected=has_wg, previously_managed=prev_wg, companion_owner=wg_owner).allowed
    wg_plan = _SingleUnitPlan(
        selected=has_wg,
        previously_managed=prev_wg,
        changed=(
            do_wg and has_wg and not wg_topology_missing
            and (
                not prev_wg
                or prev_digests.get("wg-unit") != expected_digests.get("wg-unit")
                or prev_digests.get("wg-topology") != expected_digests.get("wg-topology")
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
            or prev_digests.get("wg-ssh-config") != expected_digests.get("wg-ssh-config")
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

    private_dirs_needed = [
        *([ctx.xdg_data / "dotfiles/vpn"] if do_vpns and vpns else []),
        *([ctx.xdg_data / "dotfiles/wg"] if do_wg and has_wg else []),
        *([ctx.xdg_data / "dotfiles/alma", ctx.xdg_config / "dotfiles/alma"] if do_alma and has_alma else []),
    ]
    sub_issues: dict[str, list[str]] = {k: [] for k in ("refresh", "tunnels", "vpns", "wg", "mesh", "alma")}

    # This item needs neither a user bus nor a systemd restart.
    try:
        mesh_deferred = _reconcile_mesh_dropin(ctx, actions) if do_mesh else None
    except OSError as exc:
        items["mesh"] = error_item_record([str(exc)], reason="service_failed", plural_noun="service")
        return _err(str(exc), [str(exc)], state={**prev_state, "items": items})

    pending: dict[str, list[str]] = {}

    def _update_in_scope_items(*, bus_deferred: bool = False, global_err: str | None = None) -> None:
        table = (
            ("refresh", do_refresh, refresh_changed, None, has_refresh),
            ("tunnels", do_tunnels, bool(tunnel_plan.removed_units or tunnel_plan.changed or tunnel_plan.missing_links), _SSH_MISSING_REC if ssh_config_missing else None, bool(tunnels)),
            ("vpns", do_vpns, bool(vpn_plan.removed_units or vpn_plan.changed), None, bool(vpns)),
            ("mesh", do_mesh, False, mesh_deferred, ctx.has_bundle("mesh")),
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
            elif key in pending:
                summary = f"no previous digests; left active {', '.join(pending[key])} connected"
                items[key] = {
                    "status": "deferred", "reason": "missing_service_digests", "summary": summary,
                    "retry_hint": "When safe, stop the listed services and run `dotfiles sync`",
                    "issues": [summary],
                }
            elif deferred_rec is not None:
                items[key] = dict(deferred_rec)
            elif active:
                items[key] = {"status": "ok"}
            else:
                items.pop(key, None)

    def _deferred_missing(state_out: dict[str, Any]) -> DomainOutcome | None:
        records = [
            items[key] for key in sub_issues
            if (only is None or key in only) and items.get(key, {}).get("status") == "deferred"
        ]
        if not records:
            return None
        summary = "; ".join(rec["summary"] for rec in records)
        if ctx.dry_run and actions:
            summary += "; " + ", ".join(actions)
        return DomainOutcome("user-services", status="deferred", summary=summary, reason=records[0]["reason"], retry_hint=records[0]["retry_hint"], actions=actions, state=state_out)

    needs_systemd = bool(
        refresh_changed or tunnel_plan.removed_units or tunnel_plan.changed or tunnel_plan.missing_links
        or vpn_plan.removed_units or vpn_plan.changed or wg_plan.removed or wg_plan.changed
        or alma_plan.removed or alma_plan.changed or alma_plan.missing_link or (do_alma and has_alma and not alma_enabled and alma_plan.wants_to_remove)
    )
    has_scoped_unit = (do_refresh and has_refresh) or (do_tunnels and bool(tunnels)) or (do_vpns and bool(vpns)) or (do_wg and has_wg) or (do_alma and has_alma)
    persisted_tunnels = tunnel_plan.prev_builtin if ssh_config_missing else tunnels
    persisted_wg = (prev_wg and wg_owner is None) if wg_topology_missing else has_wg

    if not has_scoped_unit and not needs_systemd:
        _update_in_scope_items()
        if actions or "mesh" in items:
            state_out = {"items": items} if run_all else {**prev_state, "items": items}
            return _deferred_missing(state_out) or DomainOutcome(
                "user-services", status="ok", summary=", ".join(actions) or "up to date", actions=actions, state=state_out)
        if run_all:
            return DomainOutcome("user-services", status="ok", summary="no user services declared", reason="not_selected", state={"items": {}})
        scoped_state = _build_final_state(prev_state, persisted_tunnels, vpns, persisted_wg, has_alma, _merge_digests(prev_digests, expected_digests, only), items, only)
        return DomainOutcome("user-services", status="ok", summary="up to date", reason="not_selected", state=prev_state if ctx.dry_run else scoped_state)

    # Probe user systemd bus BEFORE mutating any wants/ symlinks or unit files.
    systemctl = resolve_tool("systemctl", ctx.env, ctx.home)
    bus_ok = bool(systemctl and run_cmd([systemctl, "--user", "show-environment"], env=ctx.env, timeout=5).returncode == 0)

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

    wg_restarted = False
    if needs_systemd and not bus_ok:
        deferred_state = dict(prev_state)
        if ctx.dry_run and wg_plan.removed:
            actions.append(_WG_RETIRE)
        if do_wg and has_wg and wg_dropin_changed and _refresh_wg_dropin(ctx, actions, sub_issues["wg"]):
            deferred_state["digests"] = {**prev_digests, **{k: expected_digests[k] for k in ("wg-cli", "wg-ssh-config") if k in expected_digests}}
        msg = "user systemd bus unavailable; live unit reload deferred"
        ctx.warn(f"user-services: {msg}")
        _update_in_scope_items(bus_deferred=True)
        deferred_state["items"] = items
        summary = "user systemd bus unavailable"
        if ctx.dry_run and actions:
            summary += "; " + ", ".join(actions)
        return DomainOutcome("user-services", status="deferred", summary=summary, reason="no_systemd_bus", retry_hint="Run `dotfiles sync` from an active user session", actions=actions, issues=[*sub_issues["wg"], msg], state=deferred_state)

    for d in private_dirs_needed:
        _ensure_private_dir(d, ctx.dry_run, actions)

    if needs_systemd and systemctl:
        list_patterns = [
            *(["ssh-tunnel@*.service"] if do_tunnels and (tunnels or tunnel_plan.removed_units) else []),
            *(["vpn@*.service"] if do_vpns and (vpns or vpn_plan.removed_units) else []),
            *(["wg.service"] if do_wg and (has_wg or wg_plan.removed) else []),
            *(["alma-server.service"] if do_alma and (has_alma or alma_plan.removed) else []),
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
        run = _ServiceRun(ctx, systemctl, loaded_units, user_unit_dir, wants_dir, actions, df_bin, prev_digests, pending)

        if do_tunnels:
            _reconcile_tunnels(run, tunnel_plan, "pre", sub_issues["tunnels"])
        if do_vpns:
            _reconcile_vpns(run, vpn_plan, "pre", sub_issues["vpns"])
        if do_wg:
            _reconcile_wg(run, wg_plan, "pre", sub_issues["wg"])
        if do_alma:
            _reconcile_alma(run, alma_plan, "pre", sub_issues["alma"])

        if not ctx.dry_run:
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
    # Do not claim the active service uses a configuration we did not apply.
    if pending:
        groups = set(pending)
        expected_digests = {k: v for k, v in expected_digests.items() if not _key_in_only(k, groups)}
    final_state = prev_state if ctx.dry_run else _build_final_state(prev_state, persisted_tunnels, vpns, persisted_wg, has_alma, _merge_digests(prev_digests, expected_digests, only), items, only)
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
