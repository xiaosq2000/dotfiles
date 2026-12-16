"""User-services domain: user systemd units, WG drop-in, and Alma live process verification."""

from __future__ import annotations

import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import stat
from typing import Any

from .common import (
    DomainOutcome,
    ReconcileContext,
    parse_legacy_user_units_state,
    resolve_tool,
    run_cmd,
)

VALID_NAME_RE = re.compile(r"^[A-Za-z0-9._-]+$")


def _read_regular_small(path: Path, max_bytes: int) -> bytes | None:
    try:
        fd = os.open(str(path), os.O_RDONLY | os.O_NONBLOCK)
    except OSError:
        return None
    try:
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


def alma_artifact_id(home: Path) -> str:
    """Compute a FIFO-safe cryptographic identity for the installed alma-server payload."""
    cur_path = home / ".local/opt/dotfiles/alma-server/current"
    bin_path = cur_path / "bin/alma-server"
    try:
        fd = os.open(str(bin_path), os.O_RDONLY | os.O_NONBLOCK)
    except OSError:
        return "absent"
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            return "absent"
        fh = os.fdopen(fd, "rb")
        fd = -1
        with fh:
            h = hashlib.sha256()
            for chunk in iter(lambda: fh.read(1 << 20), b""):
                h.update(chunk)
            bin_sha = h.hexdigest()
    except OSError:
        return "absent"
    finally:
        if fd >= 0:
            with contextlib.suppress(OSError):
                os.close(fd)

    rel = ""
    with contextlib.suppress(OSError):
        if cur_path.is_symlink():
            rel = re.sub(r"[^A-Za-z0-9._-]+", "_", os.readlink(cur_path).strip())

    raw_art = _read_regular_small(cur_path / ".dotfiles-artifact.json", 8192)
    if raw_art is not None:
        with contextlib.suppress(ValueError, UnicodeDecodeError):
            art = json.loads(raw_art.decode("utf-8"))
            if isinstance(art, dict):
                ver = re.sub(r"[^A-Za-z0-9._-]+", "_", str(art.get("version") or "").strip())
                arch = re.sub(r"[^A-Za-z0-9._-]+", "_", str(art.get("archive_sha256") or "").strip())
                if ver or arch:
                    return f"artifact:{ver}:{arch}:rel:{rel}:bin:{bin_sha}"

    ver = ""
    raw_ver = _read_regular_small(cur_path / "VERSION", 256)
    if raw_ver is not None:
        ver = re.sub(r"[^A-Za-z0-9._-]+", "_", raw_ver.decode("utf-8", errors="replace").strip())
    if rel or ver:
        return f"rel:{rel}:ver:{ver}:sha256:{bin_sha}"
    return f"sha256:{bin_sha}"


def _alma_running_stale_release(ctx: ReconcileContext, systemctl: str) -> str | None:
    """Return a reason string if any process in alma-server.service runs a non-current release."""
    alma_root = ctx.home / ".local/opt/dotfiles/alma-server"
    cur_path = alma_root / "current"
    if not cur_path.exists():
        return None
    want_dir = os.path.realpath(str(cur_path))
    alma_root_real = os.path.realpath(str(alma_root))
    want_prefix = want_dir.rstrip("/") + "/"
    root_prefix = alma_root_real.rstrip("/") + "/"

    pids: set[int] = set()
    cg = run_cmd([systemctl, "--user", "show", "-p", "ControlGroup", "--value", "alma-server.service"], env=ctx.env, timeout=5)
    if cg.returncode == 0 and cg.stdout.strip():
        rel_cg = cg.stdout.strip().lstrip("/")
        for base in (Path("/sys/fs/cgroup"), Path("/sys/fs/cgroup/systemd")):
            cg_dir = base / rel_cg
            if not cg_dir.is_dir():
                continue
            with contextlib.suppress(OSError):
                for dirpath, _dirnames, filenames in os.walk(cg_dir, followlinks=False):
                    if "cgroup.procs" not in filenames:
                        continue
                    procs = Path(dirpath) / "cgroup.procs"
                    with contextlib.suppress(OSError):
                        for line in procs.read_text(encoding="utf-8").splitlines():
                            if line.strip().isdigit():
                                pids.add(int(line.strip()))
    if not pids:
        mp = run_cmd([systemctl, "--user", "show", "-p", "MainPID", "--value", "alma-server.service"], env=ctx.env, timeout=5)
        if mp.returncode == 0 and mp.stdout.strip().isdigit():
            pid = int(mp.stdout.strip())
            if pid > 0:
                pids.add(pid)

    for pid in sorted(pids):
        exe_path = Path(f"/proc/{pid}/exe")
        with contextlib.suppress(OSError):
            target = os.readlink(exe_path)
            clean_target = target.removesuffix(" (deleted)")
            if clean_target.startswith(root_prefix):
                if target.endswith(" (deleted)") or not clean_target.startswith(want_prefix):
                    return f"pid {pid} running stale binary {target} (expected under {want_dir})"
        cmd_path = Path(f"/proc/{pid}/cmdline")
        with contextlib.suppress(OSError):
            argv = [part for part in cmd_path.read_bytes().decode("utf-8", errors="replace").split("\x00") if part]
            for tok in argv:
                if tok.startswith(root_prefix) and not tok.startswith(want_prefix) and not tok.startswith(str(cur_path) + "/"):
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
    df_bin = resolve_tool("dotfiles", ctx.env, ctx.home)
    if df_bin:
        res = run_cmd([df_bin, "--version"], env=ctx.env, timeout=5)
        if res.returncode == 0 and res.stdout.strip():
            return res.stdout.strip().split()[-1]
    return str(ctx.config.get("dotfiles_version") or "")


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


def _ensure_symlink(link: Path, target: str, dry_run: bool, actions: list[str]) -> bool:
    if link.is_dir() and not link.is_symlink():
        raise OSError(f"user-services: refusing to overwrite directory {link}")
    if link.is_symlink() and os.readlink(link) == target:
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
    if not path.exists() and not path.is_symlink():
        return False
    if path.is_dir() and not path.is_symlink():
        raise OSError(f"user-services: refusing to remove directory {path}")
    if dry_run:
        actions.append(f"remove {path}")
        return True
    path.unlink()
    actions.append(f"removed {path.name}")
    return True


def _merge_digests(
    prev_digests: dict[str, str],
    expected_digests: dict[str, str],
    only: set[str] | None,
) -> dict[str, str]:
    if only is None:
        return dict(expected_digests)
    merged = dict(prev_digests)
    for k, v in expected_digests.items():
        if (
            ("refresh" in only and k.startswith("refresh-"))
            or ("tunnels" in only and k in ("tunnel-unit", "ssh-config"))
            or ("vpns" in only and k in ("vpn-unit", "vpns-config"))
            or ("wg" in only and k.startswith("wg-"))
            or ("alma" in only and k.startswith("alma-"))
        ):
            merged[k] = v
    return merged


def _build_final_state(
    prev_state: dict[str, Any],
    tunnels: list[str],
    vpns: list[str],
    has_wg: bool,
    has_alma: bool,
    merged_digests: dict[str, str],
    only: set[str] | None,
) -> dict[str, Any]:
    if only is None:
        return {
            "tunnels": tunnels,
            "vpns": vpns,
            "wg": has_wg,
            "alma": has_alma,
            "digests": merged_digests,
        }
    return {
        "tunnels": tunnels if "tunnels" in only else list(prev_state.get("tunnels") or []),
        "vpns": vpns if "vpns" in only else list(prev_state.get("vpns") or []),
        "wg": has_wg if "wg" in only else bool(prev_state.get("wg")),
        "alma": has_alma if "alma" in only else bool(prev_state.get("alma")),
        "digests": merged_digests,
    }


def _refresh_wg_dropin(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> bool:
    dropin = ctx.home / ".ssh/config.d/10-dotfiles-wg.conf"
    if not dropin.is_file():
        return True
    df_bin = resolve_tool("dotfiles", ctx.env, ctx.home)
    if df_bin:
        res = run_cmd([df_bin, "network", "wg", "on"], env=ctx.env, timeout=15)
        if res.returncode == 0:
            actions.append("refreshed 10-dotfiles-wg.conf")
            return True
        msg = f"failed to refresh {dropin}; run 'dotfiles network wg on'"
    else:
        msg = f"dotfiles not found; run 'dotfiles network wg on' to refresh {dropin}"
    ctx.warn(f"user-services: {msg}")
    issues.append(msg)
    return False


def reconcile_user_services(
    ctx: ReconcileContext,
    prev_entry: dict[str, Any] | None = None,
    only: set[str] | None = None,
) -> DomainOutcome:
    """Reconcile user systemd units, enablement links, WG drop-in, and Alma live version."""
    has_laptop = ctx.has_bundle("laptop")
    has_wg = bool(ctx.config.get("wg"))
    has_alma = bool(ctx.config.get("alma"))
    tunnels = [str(t) for t in (ctx.config.get("tunnels") or [])]
    vpns = [str(v) for v in (ctx.config.get("vpns") or [])]
    for t in tunnels:
        if not VALID_NAME_RE.match(t):
            return DomainOutcome("user-services", status="error", summary=f"invalid tunnel name {t!r}", issues=[f"invalid tunnel {t!r}"])
    for v in vpns:
        if not VALID_NAME_RE.match(v):
            return DomainOutcome("user-services", status="error", summary=f"invalid vpn name {v!r}", issues=[f"invalid vpn {v!r}"])

    prev_state = (prev_entry or {}).get("state")
    if not isinstance(prev_state, dict):
        migrated = parse_legacy_user_units_state(ctx.state_dir / "user-units.state")
        prev_state = migrated if migrated is not None else {}

    prev_digests = prev_state.get("digests")
    if not isinstance(prev_digests, dict):
        prev_digests = {}
    prev_tunnels = [str(t) for t in (prev_state.get("tunnels") or []) if VALID_NAME_RE.match(str(t))]
    prev_vpns = [str(v) for v in (prev_state.get("vpns") or []) if VALID_NAME_RE.match(str(v))]
    prev_wg = bool(prev_state.get("wg"))
    prev_alma = bool(prev_state.get("alma"))

    digests = ctx.config.get("digests") or {}
    alma_id = alma_artifact_id(ctx.home) if has_alma else "absent"
    alma_present = alma_id != "absent"
    alma_enabled = _read_alma_desired_enabled(ctx) if has_alma else False
    app_version = _installed_dotfiles_version(ctx) if has_wg else ""

    expected_digests: dict[str, str] = {}
    if has_laptop:
        expected_digests["refresh-unit"] = str(digests.get("refresh_unit") or "")
        expected_digests["refresh-helper"] = str(digests.get("refresh_helper") or "")
    if tunnels:
        expected_digests["tunnel-unit"] = str(digests.get("tunnel_unit") or "")
        expected_digests["ssh-config"] = str(digests.get("ssh_config") or "")
    if vpns:
        expected_digests["vpn-unit"] = str(digests.get("vpn_unit") or "")
        expected_digests["vpns-config"] = str(digests.get("vpns_config") or "")
    if has_wg:
        expected_digests["wg-unit"] = str(digests.get("wg_unit") or "")
        expected_digests["wg-topology"] = str(digests.get("wg_topology") or "")
        expected_digests["wg-cli"] = app_version
        expected_digests["wg-ssh-config"] = str(digests.get("ssh_config") or "")
    if has_alma:
        expected_digests["alma-unit"] = str(digests.get("alma_unit") or "")
        expected_digests["alma-sandbox"] = str(digests.get("alma_sandbox") or "")
        expected_digests["alma-policy"] = str(digests.get("alma_policy") or "")
        expected_digests["alma-bin"] = alma_id
        expected_digests["alma-enabled"] = "1" if alma_enabled else "0"

    run_all = only is None
    refresh_changed = (
        has_laptop
        and (run_all or "refresh" in only)
        and (
            prev_digests.get("refresh-unit") != expected_digests.get("refresh-unit")
            or prev_digests.get("refresh-helper") != expected_digests.get("refresh-helper")
        )
    )
    tunnel_changed = (
        bool(tunnels)
        and (run_all or "tunnels" in only)
        and (
            prev_digests.get("tunnel-unit") != expected_digests.get("tunnel-unit")
            or prev_digests.get("ssh-config") != expected_digests.get("ssh-config")
            or prev_tunnels != tunnels
        )
    )
    vpn_changed = (
        bool(vpns)
        and (run_all or "vpns" in only)
        and (
            prev_digests.get("vpn-unit") != expected_digests.get("vpn-unit")
            or prev_digests.get("vpns-config") != expected_digests.get("vpns-config")
            or prev_vpns != vpns
        )
    )
    wg_changed = (
        has_wg
        and (run_all or "wg" in only)
        and (
            not prev_wg
            or prev_digests.get("wg-unit") != expected_digests.get("wg-unit")
            or prev_digests.get("wg-topology") != expected_digests.get("wg-topology")
        )
    )
    wg_dropin_changed = (
        has_wg
        and (run_all or "wg" in only)
        and (
            wg_changed
            or prev_digests.get("wg-cli") != expected_digests.get("wg-cli")
            or prev_digests.get("wg-ssh-config") != expected_digests.get("wg-ssh-config")
        )
    )
    alma_changed = (
        has_alma
        and (run_all or "alma" in only)
        and (
            not prev_alma
            or prev_digests.get("alma-unit") != expected_digests.get("alma-unit")
            or prev_digests.get("alma-sandbox") != expected_digests.get("alma-sandbox")
            or prev_digests.get("alma-policy") != expected_digests.get("alma-policy")
            or prev_digests.get("alma-bin") != expected_digests.get("alma-bin")
            or prev_digests.get("alma-enabled") != expected_digests.get("alma-enabled")
        )
    )

    user_unit_dir = ctx.xdg_config / "systemd/user"
    wants_dir = user_unit_dir / "default.target.wants"
    actions: list[str] = []
    issues: list[str] = []

    # 1. Reconcile on-disk links, directories, and legacy nat-traversal units.
    legacy_present = False
    removed_tunnel_units: list[str] = []
    removed_vpn_units: list[str] = []
    missing_tunnel_links: list[str] = []
    missing_alma_link = False

    if run_all:
        if wants_dir.is_dir():
            for link in sorted(wants_dir.glob("nat-traversal@*.service")):
                if _remove_file_or_link(link, ctx.dry_run, actions):
                    legacy_present = True
            for link in sorted(wants_dir.glob("ssh-tunnel@*.service")):
                target_name = link.name.removeprefix("ssh-tunnel@").removesuffix(".service")
                if target_name not in tunnels:
                    _remove_file_or_link(link, ctx.dry_run, actions)
                    removed_tunnel_units.append(link.name)
            for link in sorted(wants_dir.glob("vpn@*.service")):
                target_name = link.name.removeprefix("vpn@").removesuffix(".service")
                if target_name not in vpns:
                    _remove_file_or_link(link, ctx.dry_run, actions)
                    removed_vpn_units.append(link.name)

        for legacy_name in ("nat-traversal@.service", "nat-traversal-notify@.service"):
            if _remove_file_or_link(user_unit_dir / legacy_name, ctx.dry_run, actions):
                legacy_present = True

        for old_t in prev_tunnels:
            if old_t not in tunnels:
                unit = f"ssh-tunnel@{old_t}.service"
                if unit not in removed_tunnel_units:
                    removed_tunnel_units.append(unit)
        for old_v in prev_vpns:
            if old_v not in vpns:
                unit = f"vpn@{old_v}.service"
                if unit not in removed_vpn_units:
                    removed_vpn_units.append(unit)

        for t in tunnels:
            if _ensure_symlink(wants_dir / f"ssh-tunnel@{t}.service", "../ssh-tunnel@.service", ctx.dry_run, actions):
                missing_tunnel_links.append(t)

        if vpns:
            _ensure_private_dir(ctx.xdg_data / "dotfiles/vpn", ctx.dry_run, actions)

    if run_all or "wg" in only:
        if has_wg:
            _ensure_private_dir(ctx.xdg_data / "dotfiles/wg", ctx.dry_run, actions)
        else:
            _remove_file_or_link(wants_dir / "wg.service", ctx.dry_run, actions)

    if run_all or "alma" in only:
        if has_alma:
            _ensure_private_dir(ctx.xdg_data / "dotfiles/alma", ctx.dry_run, actions)
            _ensure_private_dir(ctx.xdg_config / "dotfiles/alma", ctx.dry_run, actions)
            if alma_enabled:
                missing_alma_link = _ensure_symlink(
                    wants_dir / "alma-server.service",
                    "../alma-server.service",
                    ctx.dry_run,
                    actions,
                )
            else:
                _remove_file_or_link(wants_dir / "alma-server.service", ctx.dry_run, actions)
        else:
            _remove_file_or_link(wants_dir / "alma-server.service", ctx.dry_run, actions)

    # Check whether any systemd operations are needed at all.
    has_any_unit = has_laptop or bool(tunnels) or bool(vpns) or has_wg or has_alma
    removed_wg = prev_wg and not has_wg
    removed_alma = prev_alma and not has_alma
    needs_systemd = bool(
        legacy_present
        or removed_tunnel_units
        or removed_vpn_units
        or removed_wg
        or removed_alma
        or refresh_changed
        or tunnel_changed
        or missing_tunnel_links
        or vpn_changed
        or wg_changed
        or alma_changed
        or missing_alma_link
    )

    systemctl = resolve_tool("systemctl", ctx.env, ctx.home)
    bus_ok = bool(systemctl and run_cmd([systemctl, "--user", "show-environment"], env=ctx.env, timeout=5).returncode == 0)

    # Check live Alma process even when digests match!
    alma_stale_reason: str | None = None
    if (run_all or "alma" in only) and has_alma and alma_enabled and alma_present and bus_ok and systemctl:
        active_res = run_cmd([systemctl, "--user", "is-active", "--quiet", "alma-server.service"], env=ctx.env, timeout=5)
        if active_res.returncode == 0:
            alma_stale_reason = _alma_running_stale_release(ctx, systemctl)
            if alma_stale_reason:
                alma_changed = True
                needs_systemd = True
                ctx.log(f"user-services: alma-server stale ({alma_stale_reason}); restarting")
        else:
            alma_changed = True
            needs_systemd = True

    # Refresh WG SSH drop-in even without user systemd bus (daemonless initiators such as laptop!).
    wg_restarted = False
    if not has_any_unit and not removed_wg and not removed_alma and not removed_tunnel_units and not removed_vpn_units and not legacy_present:
        return DomainOutcome("user-services", status="ok", summary="no user services declared", state={})

    if not needs_systemd and not wg_dropin_changed:
        merged_digests = _merge_digests(prev_digests, expected_digests, only)
        final_state = _build_final_state(prev_state, tunnels, vpns, has_wg, has_alma, merged_digests, only)
        return DomainOutcome(
            "user-services",
            status="ok",
            summary=", ".join(actions) if actions else "up to date",
            actions=actions,
            state=final_state,
        )

    if ctx.dry_run:
        if alma_stale_reason:
            actions.append(f"restart alma-server.service ({alma_stale_reason})")
        elif alma_changed and has_alma and alma_enabled and alma_present:
            actions.append("start/restart alma-server.service")
        if wg_dropin_changed:
            actions.append("refresh 10-dotfiles-wg.conf")
        return DomainOutcome(
            "user-services",
            status="ok",
            summary=", ".join(actions) if actions else "would reconcile user services",
            actions=actions,
            state=prev_state,
        )

    # 2. Live systemd reconciliation
    if needs_systemd and not bus_ok:
        deferred_state = dict(prev_state)
        if has_wg and wg_dropin_changed:
            if _refresh_wg_dropin(ctx, actions, issues):
                def_digests = dict(prev_digests)
                for k in ("wg-cli", "wg-ssh-config"):
                    if k in expected_digests:
                        def_digests[k] = expected_digests[k]
                deferred_state["digests"] = def_digests
        msg = "user systemd bus unavailable; live unit reload deferred"
        ctx.warn(f"user-services: {msg}")
        issues.append(msg)
        return DomainOutcome(
            "user-services",
            status="deferred",
            summary="user systemd bus unavailable",
            reason="no_systemd_bus",
            retry_hint="Run `dotfiles reconcile --domain user-services` from an active user session",
            actions=actions,
            issues=issues,
            state=deferred_state,
        )

    if needs_systemd and systemctl:
        lu = run_cmd(
            [
                systemctl,
                "--user",
                "list-units",
                "--full",
                "--all",
                "--no-legend",
                "ssh-tunnel@*.service",
                "vpn@*.service",
                "wg.service",
                "alma-server.service",
                "nat-traversal@*",
                "nat-traversal-notify@*",
            ],
            env=ctx.env,
            timeout=10,
        )
        loaded_units = {line.split()[0] for line in lu.stdout.splitlines() if line.strip()}

        if legacy_present or any(u.startswith("nat-traversal") for u in loaded_units):
            run_cmd([systemctl, "--user", "stop", "nat-traversal@*", "nat-traversal-notify@*"], env=ctx.env, timeout=15)
            run_cmd([systemctl, "--user", "reset-failed", "nat-traversal@*", "nat-traversal-notify@*"], env=ctx.env, timeout=10)

        for active_u in sorted(loaded_units):
            if active_u.startswith("ssh-tunnel@") and active_u.endswith(".service"):
                t_name = active_u.removeprefix("ssh-tunnel@").removesuffix(".service")
                if t_name not in tunnels and active_u not in removed_tunnel_units:
                    removed_tunnel_units.append(active_u)
            elif active_u.startswith("vpn@") and active_u.endswith(".service"):
                v_name = active_u.removeprefix("vpn@").removesuffix(".service")
                if v_name not in vpns and active_u not in removed_vpn_units:
                    removed_vpn_units.append(active_u)

        for old_u in removed_tunnel_units:
            if old_u in loaded_units:
                run_cmd([systemctl, "--user", "stop", old_u], env=ctx.env, timeout=15)
                run_cmd([systemctl, "--user", "reset-failed", old_u], env=ctx.env, timeout=10)
                actions.append(f"stopped {old_u}")

        df_bin = resolve_tool("dotfiles", ctx.env, ctx.home)
        for old_u in dict.fromkeys(removed_vpn_units):
            if old_u in loaded_units:
                run_cmd([systemctl, "--user", "stop", old_u], env=ctx.env, timeout=15)
                run_cmd([systemctl, "--user", "reset-failed", old_u], env=ctx.env, timeout=10)
                actions.append(f"stopped {old_u}")
            old_vpn_id = old_u.removeprefix("vpn@").removesuffix(".service")
            if df_bin and old_vpn_id:
                run_cmd([df_bin, "network", "vpn", "off", old_vpn_id], env=ctx.env, timeout=15)

        if not tunnels:
            _remove_file_or_link(user_unit_dir / "ssh-tunnel@.service", False, actions)
        if not vpns:
            _remove_file_or_link(user_unit_dir / "vpn@.service", False, actions)

        if not has_wg:
            wg_needs_off = False
            if "wg.service" in loaded_units:
                run_cmd([systemctl, "--user", "stop", "wg.service"], env=ctx.env, timeout=15)
                run_cmd([systemctl, "--user", "reset-failed", "wg.service"], env=ctx.env, timeout=10)
                wg_needs_off = True
                actions.append("stopped wg.service")
            dropin = ctx.home / ".ssh/config.d/10-dotfiles-wg.conf"
            if wg_needs_off or dropin.exists():
                if df_bin:
                    run_cmd([df_bin, "network", "wg", "off"], env=ctx.env, timeout=15)
                else:
                    dropin.unlink(missing_ok=True)
            _remove_file_or_link(user_unit_dir / "wg.service", False, actions)

        if not has_alma:
            if "alma-server.service" in loaded_units:
                run_cmd([systemctl, "--user", "stop", "alma-server.service"], env=ctx.env, timeout=15)
                run_cmd([systemctl, "--user", "reset-failed", "alma-server.service"], env=ctx.env, timeout=10)
                actions.append("stopped alma-server.service")
            _remove_file_or_link(user_unit_dir / "alma-server.service", False, actions)

        dr = run_cmd([systemctl, "--user", "daemon-reload"], env=ctx.env, timeout=15)
        if dr.returncode != 0:
            msg = f"systemctl --user daemon-reload failed: {dr.stderr.strip()}"
            ctx.warn(msg)
            return DomainOutcome("user-services", status="error", summary=msg, issues=[msg], state=prev_state)

        if refresh_changed:
            if run_cmd([systemctl, "--user", "is-active", "--quiet", "refresh-rate-on-power.service"], env=ctx.env, timeout=5).returncode == 0:
                rr = run_cmd([systemctl, "--user", "restart", "refresh-rate-on-power.service"], env=ctx.env, timeout=15)
                if rr.returncode != 0:
                    msg = f"failed to restart refresh-rate-on-power.service: {rr.stderr.strip()}"
                    ctx.warn(msg)
                    issues.append(msg)
                else:
                    actions.append("restarted refresh-rate-on-power.service")

        for t in tunnels:
            unit = f"ssh-tunnel@{t}.service"
            if tunnel_changed:
                rr = run_cmd([systemctl, "--user", "restart", "--no-block", unit], env=ctx.env, timeout=15)
                if rr.returncode != 0:
                    msg = f"failed to restart {unit}: {rr.stderr.strip()}"
                    ctx.warn(msg)
                    issues.append(msg)
                else:
                    actions.append(f"restarted {unit}")
            elif t in missing_tunnel_links:
                sr = run_cmd([systemctl, "--user", "start", "--no-block", unit], env=ctx.env, timeout=15)
                if sr.returncode != 0:
                    msg = f"failed to start {unit}: {sr.stderr.strip()}"
                    ctx.warn(msg)
                    issues.append(msg)
                else:
                    actions.append(f"started {unit}")

        for v in vpns:
            unit = f"vpn@{v}.service"
            if vpn_changed and run_cmd([systemctl, "--user", "is-active", "--quiet", unit], env=ctx.env, timeout=5).returncode == 0:
                rr = run_cmd([systemctl, "--user", "restart", "--no-block", unit], env=ctx.env, timeout=15)
                if rr.returncode != 0:
                    msg = f"failed to restart {unit}: {rr.stderr.strip()}"
                    ctx.warn(msg)
                    issues.append(msg)
                else:
                    actions.append(f"restarted {unit}")

        if has_wg and wg_changed:
            if run_cmd([systemctl, "--user", "is-active", "--quiet", "wg.service"], env=ctx.env, timeout=5).returncode == 0:
                rr = run_cmd([systemctl, "--user", "restart", "--no-block", "wg.service"], env=ctx.env, timeout=15)
                if rr.returncode != 0:
                    msg = f"failed to restart wg.service: {rr.stderr.strip()}"
                    ctx.warn(msg)
                    issues.append(msg)
                else:
                    wg_restarted = True
                    actions.append("restarted wg.service")

        if has_alma and (run_all or "alma" in only):
            if alma_enabled and alma_present:
                if alma_changed:
                    if run_cmd([systemctl, "--user", "is-active", "--quiet", "alma-server.service"], env=ctx.env, timeout=5).returncode == 0:
                        rr = run_cmd([systemctl, "--user", "restart", "alma-server.service"], env=ctx.env, timeout=20)
                        if rr.returncode != 0:
                            msg = f"failed to restart alma-server.service: {rr.stderr.strip()}"
                            ctx.warn(msg)
                            issues.append(msg)
                        else:
                            actions.append("restarted alma-server.service")
                    else:
                        sr = run_cmd([systemctl, "--user", "start", "alma-server.service"], env=ctx.env, timeout=20)
                        if sr.returncode != 0:
                            msg = f"failed to start alma-server.service: {sr.stderr.strip()}"
                            ctx.warn(msg)
                            issues.append(msg)
                        else:
                            actions.append("started alma-server.service")
                elif missing_alma_link:
                    sr = run_cmd([systemctl, "--user", "start", "alma-server.service"], env=ctx.env, timeout=20)
                    if sr.returncode != 0:
                        msg = f"failed to start alma-server.service: {sr.stderr.strip()}"
                        ctx.warn(msg)
                        issues.append(msg)
                    else:
                        actions.append("started alma-server.service")
            elif not alma_enabled:
                if run_cmd([systemctl, "--user", "is-active", "--quiet", "alma-server.service"], env=ctx.env, timeout=5).returncode == 0:
                    sr = run_cmd([systemctl, "--user", "stop", "alma-server.service"], env=ctx.env, timeout=15)
                    if sr.returncode != 0:
                        msg = f"failed to stop alma-server.service: {sr.stderr.strip()}"
                        ctx.warn(msg)
                        issues.append(msg)
                    else:
                        actions.append("stopped alma-server.service")

    if has_wg and wg_dropin_changed and not wg_restarted:
        _refresh_wg_dropin(ctx, actions, issues)

    merged_digests = _merge_digests(prev_digests, expected_digests, only)
    final_state = _build_final_state(prev_state, tunnels, vpns, has_wg, has_alma, merged_digests, only)
    if issues:
        return DomainOutcome(
            "user-services",
            status="error",
            summary=f"{len(issues)} service error(s)",
            actions=actions,
            issues=issues,
            state=prev_state,
        )
    return DomainOutcome(
        "user-services",
        status="ok",
        summary=", ".join(actions) if actions else "up to date",
        actions=actions,
        state=final_state,
    )
