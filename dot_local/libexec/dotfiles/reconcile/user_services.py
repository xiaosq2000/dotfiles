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
    cmd_err,
    parse_legacy_user_units_state,
    resolve_tool,
    run_cmd,
)
from .handoff import evaluate_service_handoff, parse_companion_ownership

VALID_NAME_RE = re.compile(r"^[A-Za-z0-9._-]+$")


def _companion_owner_for_unit(companion_owned: dict[str, str], unit: str) -> str | None:
    owner = companion_owned.get(unit)
    if owner is not None:
        return owner
    if "@" in unit and unit.endswith(".service"):
        tmpl = unit.split("@", 1)[0] + "@.service"
        return companion_owned.get(tmpl)
    return None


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


def _deployed_file_digest(path: Path) -> str:
    """Hash a deployed non-empty regular non-symlink plaintext file in $HOME, or return 'absent'."""
    flags = os.O_RDONLY | os.O_NONBLOCK
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    try:
        fd = os.open(str(path), flags)
    except OSError:
        return "absent"
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_size <= 0:
            return "absent"
        fh = os.fdopen(fd, "rb")
        fd = -1
        with fh:
            h = hashlib.sha256()
            for chunk in iter(lambda: fh.read(1 << 20), b""):
                h.update(chunk)
            return h.hexdigest()
    except OSError:
        return "absent"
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


def _merge_digests(
    prev_digests: dict[str, str],
    expected_digests: dict[str, str],
    only: set[str] | None,
) -> dict[str, str]:
    if only is None:
        return dict(expected_digests)
    merged = {k: v for k, v in prev_digests.items() if not _key_in_only(k, only)}
    for k, v in expected_digests.items():
        if _key_in_only(k, only):
            merged[k] = v
    return merged


def _unit_is_active(
    ctx: ReconcileContext,
    systemctl: str,
    unit: str,
    issues: list[str],
) -> bool | None:
    """Return True if active (rc=0), False if inactive/not-found (rc=3/4), or None on probe error."""
    res = run_cmd([systemctl, "--user", "is-active", "--quiet", unit], env=ctx.env, timeout=5)
    if res.returncode == 0:
        return True
    if res.returncode in (3, 4):
        return False
    detail = cmd_err(res)
    msg = (
        f"systemctl --user is-active {unit} failed: {detail}"
        if detail
        else f"systemctl --user is-active {unit} failed (exit {res.returncode})"
    )
    ctx.warn(f"user-services: {msg}")
    issues.append(msg)
    return None


def _error_item(sub_issues: list[str], reason: str = "service_failed", retry_hint: str = "Resolve the issue and run `dotfiles sync`") -> dict[str, Any]:
    return {
        "status": "error",
        "summary": sub_issues[0] if len(sub_issues) == 1 else f"{len(sub_issues)} service error(s)",
        "reason": reason,
        "retry_hint": retry_hint,
        "issues": list(sub_issues),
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
        return {
            "tunnels": tunnels,
            "vpns": vpns,
            "wg": has_wg,
            "alma": has_alma,
            "digests": merged_digests,
            "items": items,
        }
    return {
        "tunnels": tunnels if "tunnels" in only else list(prev_state.get("tunnels") or []),
        "vpns": vpns if "vpns" in only else list(prev_state.get("vpns") or []),
        "wg": has_wg if "wg" in only else bool(prev_state.get("wg")),
        "alma": has_alma if "alma" in only else bool(prev_state.get("alma")),
        "digests": merged_digests,
        "items": items,
    }


def persisted_user_services_entry(
    outcome: DomainOutcome,
    prev_entry: dict[str, Any] | None = None,
    sub_filter: set[str] | None = None,
) -> dict[str, Any]:
    """Derive persisted reconcile-state.json entry from merged per-sub-service item states."""
    state = outcome.state if isinstance(outcome.state, dict) else {}
    items = state.get("items")
    if not isinstance(items, dict):
        return outcome.to_state_entry()

    order = ("legacy", "refresh", "tunnels", "vpns", "wg", "alma")
    ordered_items = [items[k] for k in order if isinstance(items.get(k), dict)] + [
        v for k, v in items.items() if k not in order and isinstance(v, dict)
    ]

    error_items = [it for it in ordered_items if it.get("status") == "error"]
    deferred_items = [it for it in ordered_items if it.get("status") == "deferred"]

    if outcome.status == "error" and not error_items:
        return outcome.to_state_entry()

    if error_items:
        all_issues: list[str] = []
        for it in (*error_items, *deferred_items):
            for iss in it.get("issues") or []:
                if isinstance(iss, str) and iss not in all_issues:
                    all_issues.append(iss)
        first = error_items[0]
        summary = (
            str(first.get("summary") or "service error")
            if len(error_items) == 1
            else f"{len(error_items)} service error(s)"
        )
        return {
            "status": "error",
            "summary": summary,
            "reason": str(first.get("reason") or "service_failed"),
            "retry_hint": str(first.get("retry_hint") or "Resolve the issue and run `dotfiles sync`"),
            "issues": all_issues,
            "state": state,
        }

    if deferred_items:
        all_issues = []
        for it in deferred_items:
            for iss in it.get("issues") or []:
                if isinstance(iss, str) and iss not in all_issues:
                    all_issues.append(iss)
        first = deferred_items[0]
        entry: dict[str, Any] = {
            "status": "deferred",
            "summary": str(first.get("summary") or "user services deferred"),
            "issues": all_issues,
            "state": state,
        }
        if first.get("reason"):
            entry["reason"] = str(first["reason"])
        if first.get("retry_hint"):
            entry["retry_hint"] = str(first["retry_hint"])
        return entry

    if sub_filter is not None and not ordered_items and isinstance(prev_entry, dict):
        prev_status = str(prev_entry.get("status") or "")
        if prev_status in {"deferred", "error"} and not isinstance((prev_entry.get("state") or {}).get("items"), dict):
            merged = dict(prev_entry)
            merged["state"] = state
            return merged

    if ordered_items:
        return {
            "status": "ok",
            "summary": outcome.summary or "up to date",
            "issues": [],
            "state": state,
        }

    return outcome.to_state_entry()


def _refresh_wg_dropin(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> bool:
    dropin = ctx.home / ".ssh/config.d/10-dotfiles-wg.conf"
    if not dropin.is_file():
        return True
    df_bin = resolve_tool("dotfiles", ctx.env, ctx.home)
    if df_bin:
        res = run_cmd([df_bin, "network", "wg", "refresh-ssh"], env=ctx.env, timeout=15)
        if res.returncode == 0:
            actions.append("refreshed 10-dotfiles-wg.conf")
            return True
        msg = f"failed to refresh {dropin}; run 'dotfiles network wg refresh-ssh'"
    else:
        msg = f"dotfiles not found; run 'dotfiles network wg refresh-ssh' to refresh {dropin}"
    ctx.warn(f"user-services: {msg}")
    issues.append(msg)
    return False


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
        migrated = parse_legacy_user_units_state(ctx.state_dir / "user-units.state")
        prev_state = migrated if migrated is not None else {}

    raw_prev_items = prev_state.get("items")
    items: dict[str, dict[str, Any]] = (
        {str(k): dict(v) for k, v in raw_prev_items.items() if isinstance(v, dict)}
        if isinstance(raw_prev_items, dict)
        else {}
    )

    # Validate companions fail-closed BEFORE any stops, unlinks, or prunes.
    companion_owned, companion_errors = parse_companion_ownership(ctx.config.get("companions"))
    if companion_errors:
        summary = (
            companion_errors[0]
            if len(companion_errors) == 1
            else f"{len(companion_errors)} invalid companion config error(s)"
        )
        for err in companion_errors:
            ctx.warn(f"user-services: {err}")
        return DomainOutcome(
            "user-services",
            status="error",
            summary=summary,
            reason="invalid_companion_config",
            retry_hint="Fix companions config in reconcile.json and run `dotfiles sync`",
            issues=companion_errors,
            state=prev_state,
        )

    # Defer reading/parsing config fields until after scope checks so malformed non-target
    # config cannot break an unrelated scoped hook.
    refresh_companion_owner = _companion_owner_for_unit(companion_owned, "refresh-rate-on-power.service")
    wg_companion_owner = _companion_owner_for_unit(companion_owned, "wg.service")
    alma_companion_owner = _companion_owner_for_unit(companion_owned, "alma-server.service")
    tunnel_template_claimed = (
        _companion_owner_for_unit(companion_owned, "ssh-tunnel@.service") is not None
        or any(u.startswith("ssh-tunnel@") and u.endswith(".service") for u in companion_owned)
    )
    vpn_template_claimed = (
        _companion_owner_for_unit(companion_owned, "vpn@.service") is not None
        or any(u.startswith("vpn@") and u.endswith(".service") for u in companion_owned)
    )
    nat_claimed = any(
        u.startswith(("nat-traversal@", "nat-traversal-notify@")) for u in companion_owned
    )

    has_refresh = bool(ctx.config.get("refresh_service")) and refresh_companion_owner is None if do_refresh else False
    has_wg = bool(ctx.config.get("wg")) and wg_companion_owner is None if do_wg else False
    has_alma = bool(ctx.config.get("alma")) and alma_companion_owner is None if do_alma else False

    tunnels: list[str] = []
    if do_tunnels:
        raw_tunnels = ctx.config.get("tunnels")
        if raw_tunnels is not None and not isinstance(raw_tunnels, list):
            err_msg = f"invalid tunnels config (expected list, got {type(raw_tunnels).__name__})"
            items["tunnels"] = _error_item([err_msg], reason="invalid_config", retry_hint="Fix tunnels config and run `dotfiles sync`")
            err_state = {**prev_state, "items": items}
            return DomainOutcome(
                "user-services",
                status="error",
                summary=err_msg,
                reason="invalid_config",
                retry_hint="Fix tunnels config and run `dotfiles sync`",
                issues=[err_msg],
                state=err_state,
            )
        tunnels = [str(t) for t in (raw_tunnels or [])]
        for t in tunnels:
            if not VALID_NAME_RE.match(t):
                err_msg = f"invalid tunnel name {t!r}"
                items["tunnels"] = _error_item([f"invalid tunnel {t!r}"], reason="invalid_config", retry_hint="Fix the invalid tunnel name and run `dotfiles sync`")
                err_state = {**prev_state, "items": items}
                return DomainOutcome(
                    "user-services",
                    status="error",
                    summary=err_msg,
                    reason="invalid_config",
                    retry_hint="Fix the invalid tunnel name and run `dotfiles sync`",
                    issues=[f"invalid tunnel {t!r}"],
                    state=err_state,
                )

        tunnels = [
            t
            for t in tunnels
            if _companion_owner_for_unit(companion_owned, f"ssh-tunnel@{t}.service") is None
        ]

    vpns: list[str] = []
    if do_vpns:
        raw_vpns = ctx.config.get("vpns")
        if raw_vpns is not None and not isinstance(raw_vpns, list):
            err_msg = f"invalid vpns config (expected list, got {type(raw_vpns).__name__})"
            items["vpns"] = _error_item([err_msg], reason="invalid_config", retry_hint="Fix vpns config and run `dotfiles sync`")
            err_state = {**prev_state, "items": items}
            return DomainOutcome(
                "user-services",
                status="error",
                summary=err_msg,
                reason="invalid_config",
                retry_hint="Fix vpns config and run `dotfiles sync`",
                issues=[err_msg],
                state=err_state,
            )
        vpns = [str(v) for v in (raw_vpns or [])]
        for v in vpns:
            if not VALID_NAME_RE.match(v):
                err_msg = f"invalid vpn name {v!r}"
                items["vpns"] = _error_item([f"invalid vpn {v!r}"], reason="invalid_config", retry_hint="Fix the invalid vpn name and run `dotfiles sync`")
                err_state = {**prev_state, "items": items}
                return DomainOutcome(
                    "user-services",
                    status="error",
                    summary=err_msg,
                    reason="invalid_config",
                    retry_hint="Fix the invalid vpn name and run `dotfiles sync`",
                    issues=[f"invalid vpn {v!r}"],
                    state=err_state,
                )

        vpns = [
            v
            for v in vpns
            if _companion_owner_for_unit(companion_owned, f"vpn@{v}.service") is None
        ]

    prev_digests = prev_state.get("digests")
    if not isinstance(prev_digests, dict):
        prev_digests = {}
    raw_prev_tunnels = prev_state.get("tunnels")
    prev_tunnels = (
        [str(t) for t in raw_prev_tunnels if VALID_NAME_RE.match(str(t))]
        if isinstance(raw_prev_tunnels, list)
        else []
    )
    raw_prev_vpns = prev_state.get("vpns")
    prev_vpns = (
        [str(v) for v in raw_prev_vpns if VALID_NAME_RE.match(str(v))]
        if isinstance(raw_prev_vpns, list)
        else []
    )
    prev_wg = bool(prev_state.get("wg"))
    prev_alma = bool(prev_state.get("alma"))
    prev_tunnels_builtin = [
        t
        for t in prev_tunnels
        if _companion_owner_for_unit(companion_owned, f"ssh-tunnel@{t}.service") is None
    ]
    prev_vpns_builtin = [
        v
        for v in prev_vpns
        if _companion_owner_for_unit(companion_owned, f"vpn@{v}.service") is None
    ]

    digests = ctx.config.get("digests") or {}
    alma_id = alma_artifact_id(ctx.home) if (do_alma and has_alma) else "absent"
    alma_present = alma_id != "absent"
    alma_enabled = _read_alma_desired_enabled(ctx) if (do_alma and has_alma) else False
    alma_binary_missing = do_alma and has_alma and alma_enabled and not alma_present
    app_version = _installed_dotfiles_version(ctx) if (do_wg and has_wg) else ""
    wg_topology_digest = (
        _deployed_file_digest(ctx.home / ".config/dotfiles/wireguard/topology.toml")
        if (do_wg and has_wg)
        else "absent"
    )
    wg_topology_missing = do_wg and has_wg and wg_topology_digest == "absent"
    ssh_config_digest = (
        _deployed_file_digest(ctx.home / ".ssh/config")
        if ((do_tunnels and tunnels) or (do_wg and has_wg))
        else "absent"
    )
    ssh_config_missing = do_tunnels and bool(tunnels) and ssh_config_digest == "absent"

    expected_digests: dict[str, str] = {}
    if do_refresh and has_refresh:
        expected_digests["refresh-unit"] = str(digests.get("refresh_unit") or "")
        expected_digests["refresh-helper"] = str(digests.get("refresh_helper") or "")
    if do_tunnels and tunnels:
        expected_digests["tunnel-unit"] = str(digests.get("tunnel_unit") or "")
        expected_digests["ssh-config"] = ssh_config_digest
    if do_vpns and vpns:
        expected_digests["vpn-unit"] = str(digests.get("vpn_unit") or "")
        expected_digests["vpns-config"] = str(digests.get("vpns_config") or "")
    if do_wg and has_wg:
        expected_digests["wg-unit"] = str(digests.get("wg_unit") or "")
        expected_digests["wg-topology"] = wg_topology_digest
        expected_digests["wg-cli"] = app_version
        expected_digests["wg-ssh-config"] = ssh_config_digest
    if do_alma and has_alma:
        expected_digests["alma-unit"] = str(digests.get("alma_unit") or "")
        expected_digests["alma-sandbox"] = str(digests.get("alma_sandbox") or "")
        expected_digests["alma-policy"] = str(digests.get("alma_policy") or "")
        expected_digests["alma-bin"] = alma_id
        expected_digests["alma-enabled"] = "1" if alma_enabled else "0"

    legacy_wg_topo_cipher = str(digests.get("wg_topology") or "")
    legacy_ssh_cipher = str(digests.get("ssh_config") or "")
    wg_topo_migrated = bool(
        legacy_wg_topo_cipher and prev_digests.get("wg-topology") == legacy_wg_topo_cipher
    )
    ssh_cfg_migrated = bool(
        legacy_ssh_cipher and prev_digests.get("ssh-config") == legacy_ssh_cipher
    )
    wg_ssh_migrated = bool(
        legacy_ssh_cipher and prev_digests.get("wg-ssh-config") == legacy_ssh_cipher
    )

    refresh_changed = (
        do_refresh
        and has_refresh
        and (
            prev_digests.get("refresh-unit") != expected_digests.get("refresh-unit")
            or prev_digests.get("refresh-helper") != expected_digests.get("refresh-helper")
        )
    )
    tunnel_changed = (
        do_tunnels
        and bool(tunnels)
        and not ssh_config_missing
        and (
            prev_digests.get("tunnel-unit") != expected_digests.get("tunnel-unit")
            or (
                prev_digests.get("ssh-config") != expected_digests.get("ssh-config")
                and not ssh_cfg_migrated
            )
            or prev_tunnels_builtin != tunnels
        )
    )
    vpn_changed = (
        do_vpns
        and bool(vpns)
        and (
            prev_digests.get("vpn-unit") != expected_digests.get("vpn-unit")
            or prev_digests.get("vpns-config") != expected_digests.get("vpns-config")
            or prev_vpns_builtin != vpns
        )
    )
    wg_changed = (
        do_wg
        and has_wg
        and not wg_topology_missing
        and (
            not prev_wg
            or prev_digests.get("wg-unit") != expected_digests.get("wg-unit")
            or (
                prev_digests.get("wg-topology") != expected_digests.get("wg-topology")
                and not wg_topo_migrated
            )
        )
    )
    wg_dropin_changed = (
        do_wg
        and has_wg
        and not wg_topology_missing
        and (
            wg_changed
            or prev_digests.get("wg-cli") != expected_digests.get("wg-cli")
            or (
                prev_digests.get("wg-ssh-config") != expected_digests.get("wg-ssh-config")
                and not wg_ssh_migrated
            )
        )
    )
    alma_changed = (
        do_alma
        and has_alma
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
    legacy_issues: list[str] = []
    refresh_issues: list[str] = []
    tunnels_issues: list[str] = []
    vpns_issues: list[str] = []
    wg_issues: list[str] = []
    alma_issues: list[str] = []

    # 1. Read-only planning of strictly scoped disk & unit changes (zero mutations before bus probe).
    # Only ever remove/stop deselected units that dotfiles previously managed (never touch unmanaged user units).
    legacy_wants_to_remove: list[Path] = []
    legacy_units_to_remove: list[Path] = []
    tunnel_wants_to_remove: dict[str, Path] = {}
    vpn_wants_to_remove: dict[str, Path] = {}
    removed_tunnel_units: list[str] = []
    removed_vpn_units: list[str] = []
    missing_tunnel_links: list[str] = []
    tunnel_unit_to_remove = False
    vpn_unit_to_remove = False
    wg_wants_to_remove = False
    wg_unit_to_remove = False
    missing_alma_link = False
    alma_wants_to_remove = False
    alma_unit_to_remove = False

    wg_decision = evaluate_service_handoff(
        "wg.service",
        selected=has_wg,
        previously_managed=prev_wg,
        companion_owner=wg_companion_owner,
    )
    alma_decision = evaluate_service_handoff(
        "alma-server.service",
        selected=has_alma,
        previously_managed=prev_alma,
        companion_owner=alma_companion_owner,
    )
    removed_wg = do_wg and wg_decision.allowed
    removed_alma = do_alma and alma_decision.allowed
    tunnels_managed = bool(tunnels) or bool(prev_tunnels)
    vpns_managed = bool(vpns) or bool(prev_vpns)

    if do_legacy:
        if wants_dir.is_dir():
            for link in sorted(wants_dir.glob("nat-traversal@*.service")):
                decision = evaluate_service_handoff(
                    link.name,
                    selected=False,
                    previously_managed=True,
                    companion_owner=_companion_owner_for_unit(companion_owned, link.name),
                )
                if decision.allowed and _path_present_for_removal(link):
                    legacy_wants_to_remove.append(link)
        if not nat_claimed:
            for legacy_name in ("nat-traversal@.service", "nat-traversal-notify@.service"):
                p = user_unit_dir / legacy_name
                if _path_present_for_removal(p):
                    legacy_units_to_remove.append(p)
    legacy_present = bool(legacy_wants_to_remove or legacy_units_to_remove)

    if do_tunnels and tunnels_managed:
        for old_t in prev_tunnels:
            unit = f"ssh-tunnel@{old_t}.service"
            decision = evaluate_service_handoff(
                unit,
                selected=(old_t in tunnels),
                previously_managed=True,
                companion_owner=_companion_owner_for_unit(companion_owned, unit),
            )
            if decision.allowed:
                if unit not in removed_tunnel_units:
                    removed_tunnel_units.append(unit)
                link = wants_dir / unit
                if _path_present_for_removal(link):
                    tunnel_wants_to_remove[unit] = link
        if not ssh_config_missing:
            for t in tunnels:
                if _needs_symlink(wants_dir / f"ssh-tunnel@{t}.service", "../ssh-tunnel@.service"):
                    missing_tunnel_links.append(t)
        if not tunnels and removed_tunnel_units and not tunnel_template_claimed:
            tunnel_unit_to_remove = _path_present_for_removal(user_unit_dir / "ssh-tunnel@.service")

    if do_vpns and vpns_managed:
        for old_v in prev_vpns:
            unit = f"vpn@{old_v}.service"
            decision = evaluate_service_handoff(
                unit,
                selected=(old_v in vpns),
                previously_managed=True,
                companion_owner=_companion_owner_for_unit(companion_owned, unit),
            )
            if decision.allowed:
                if unit not in removed_vpn_units:
                    removed_vpn_units.append(unit)
                link = wants_dir / unit
                if _path_present_for_removal(link):
                    vpn_wants_to_remove[unit] = link
        if not vpns and removed_vpn_units and not vpn_template_claimed:
            vpn_unit_to_remove = _path_present_for_removal(user_unit_dir / "vpn@.service")

    if removed_wg:
        wg_wants_to_remove = _path_present_for_removal(wants_dir / "wg.service")
        wg_unit_to_remove = _path_present_for_removal(user_unit_dir / "wg.service")

    if do_alma:
        if has_alma:
            if alma_enabled:
                missing_alma_link = _needs_symlink(wants_dir / "alma-server.service", "../alma-server.service")
            else:
                alma_wants_to_remove = _path_present_for_removal(wants_dir / "alma-server.service")
        elif removed_alma:
            alma_wants_to_remove = _path_present_for_removal(wants_dir / "alma-server.service")
            alma_unit_to_remove = _path_present_for_removal(user_unit_dir / "alma-server.service")

    private_dirs_needed: list[Path] = []
    if do_vpns and vpns:
        private_dirs_needed.append(ctx.xdg_data / "dotfiles/vpn")
    if do_wg and has_wg:
        private_dirs_needed.append(ctx.xdg_data / "dotfiles/wg")
    if do_alma and has_alma:
        private_dirs_needed.append(ctx.xdg_data / "dotfiles/alma")
        private_dirs_needed.append(ctx.xdg_config / "dotfiles/alma")

    def _update_in_scope_items(
        *,
        bus_deferred: bool = False,
        global_err: str | None = None,
    ) -> None:
        bus_rec = {
            "status": "deferred",
            "summary": "user systemd bus unavailable",
            "reason": "no_systemd_bus",
            "retry_hint": "Run `dotfiles sync` from an active user session",
            "issues": ["user systemd bus unavailable; live unit reload deferred"],
        }
        if do_legacy:
            if legacy_issues:
                items["legacy"] = _error_item(legacy_issues)
            elif global_err and legacy_present:
                items["legacy"] = _error_item([global_err])
            elif bus_deferred and legacy_present:
                items["legacy"] = dict(bus_rec)
            else:
                items.pop("legacy", None)
        if do_refresh:
            if refresh_issues:
                items["refresh"] = _error_item(refresh_issues)
            elif global_err and refresh_changed:
                items["refresh"] = _error_item([global_err])
            elif bus_deferred and refresh_changed:
                items["refresh"] = dict(bus_rec)
            elif has_refresh:
                items["refresh"] = {"status": "ok"}
            else:
                items.pop("refresh", None)
        if do_tunnels:
            t_needed = bool(removed_tunnel_units or tunnel_changed or missing_tunnel_links)
            if tunnels_issues:
                items["tunnels"] = _error_item(tunnels_issues)
            elif global_err and t_needed:
                items["tunnels"] = _error_item([global_err])
            elif bus_deferred and t_needed:
                items["tunnels"] = dict(bus_rec)
            elif ssh_config_missing:
                items["tunnels"] = {
                    "status": "deferred",
                    "summary": "SSH config not decrypted yet",
                    "reason": "ssh_config_missing",
                    "retry_hint": "Unlock secrets and run `dotfiles sync`",
                    "issues": [],
                }
            elif tunnels:
                items["tunnels"] = {"status": "ok"}
            else:
                items.pop("tunnels", None)
        if do_vpns:
            v_needed = bool(removed_vpn_units or vpn_changed)
            if vpns_issues:
                items["vpns"] = _error_item(vpns_issues)
            elif global_err and v_needed:
                items["vpns"] = _error_item([global_err])
            elif bus_deferred and v_needed:
                items["vpns"] = dict(bus_rec)
            elif vpns:
                items["vpns"] = {"status": "ok"}
            else:
                items.pop("vpns", None)
        if do_wg:
            w_needed = bool(removed_wg or wg_changed)
            if wg_issues:
                items["wg"] = _error_item(wg_issues)
            elif global_err and w_needed:
                items["wg"] = _error_item([global_err])
            elif bus_deferred and w_needed:
                items["wg"] = dict(bus_rec)
            elif wg_topology_missing:
                items["wg"] = {
                    "status": "deferred",
                    "summary": "WireGuard topology not decrypted yet",
                    "reason": "wg_topology_missing",
                    "retry_hint": "Unlock secrets and run `dotfiles sync`",
                    "issues": [],
                }
            elif has_wg:
                items["wg"] = {"status": "ok"}
            else:
                items.pop("wg", None)
        if do_alma:
            a_needed = bool(removed_alma or alma_changed or missing_alma_link or (has_alma and not alma_enabled and alma_wants_to_remove))
            if alma_issues:
                items["alma"] = _error_item(alma_issues)
            elif global_err and a_needed:
                items["alma"] = _error_item([global_err])
            elif bus_deferred and a_needed:
                items["alma"] = dict(bus_rec)
            elif alma_binary_missing:
                items["alma"] = {
                    "status": "deferred",
                    "summary": "alma-server binary not installed",
                    "reason": "alma_binary_missing",
                    "retry_hint": "Run `dotfiles sync` without `--no-externals`",
                    "issues": [],
                }
            elif has_alma:
                items["alma"] = {"status": "ok"}
            else:
                items.pop("alma", None)

    # Check whether any scoped systemd operations are needed at all.
    needs_systemd = bool(
        legacy_present
        or removed_tunnel_units
        or removed_vpn_units
        or removed_wg
        or removed_alma
        or (do_alma and has_alma and not alma_enabled and alma_wants_to_remove)
        or refresh_changed
        or tunnel_changed
        or missing_tunnel_links
        or vpn_changed
        or wg_changed
        or alma_changed
        or missing_alma_link
    )

    has_scoped_unit = (
        (do_refresh and has_refresh)
        or (do_tunnels and bool(tunnels))
        or (do_vpns and bool(vpns))
        or (do_wg and has_wg)
        or (do_alma and has_alma)
    )
    persisted_tunnels = prev_tunnels_builtin if ssh_config_missing else tunnels
    persisted_wg = (prev_wg and wg_companion_owner is None) if wg_topology_missing else has_wg

    if not has_scoped_unit and not needs_systemd:
        _update_in_scope_items()
        if run_all:
            return DomainOutcome(
                "user-services",
                status="ok",
                summary="no user services declared",
                reason="not_selected",
                state={"items": {}},
            )
        merged_digests = _merge_digests(prev_digests, expected_digests, only)
        scoped_state = _build_final_state(
            prev_state, persisted_tunnels, vpns, persisted_wg, has_alma, merged_digests, items, only
        )
        return DomainOutcome(
            "user-services",
            status="ok",
            summary="up to date",
            reason="not_selected",
            state=prev_state if ctx.dry_run else scoped_state,
        )

    # Probe user systemd bus BEFORE mutating any wants/ symlinks or unit files.
    systemctl = resolve_tool("systemctl", ctx.env, ctx.home)
    bus_ok = bool(systemctl and run_cmd([systemctl, "--user", "show-environment"], env=ctx.env, timeout=5).returncode == 0)

    # Check live Alma process even when digests match!
    alma_stale_reason: str | None = None
    if do_alma and has_alma and alma_enabled and alma_present and bus_ok and systemctl:
        alma_active = _unit_is_active(ctx, systemctl, "alma-server.service", alma_issues)
        if alma_active is True:
            alma_stale_reason = _alma_running_stale_release(ctx, systemctl)
            if alma_stale_reason:
                alma_changed = True
                needs_systemd = True
                ctx.log(f"user-services: alma-server stale ({alma_stale_reason}); restarting")
        elif alma_active is False:
            alma_changed = True
            needs_systemd = True
        else:
            # Only update Alma's item here; do not overwrite other un-executed sub-service items.
            items["alma"] = _error_item(alma_issues)
            return DomainOutcome(
                "user-services",
                status="error",
                summary=alma_issues[0],
                reason="service_failed",
                retry_hint="Resolve the issue and run `dotfiles sync`",
                actions=actions,
                issues=list(alma_issues),
                state={**prev_state, "items": items},
            )

    def _deferred_missing_outcome(state_out: dict[str, Any]) -> DomainOutcome | None:
        if ssh_config_missing:
            return DomainOutcome(
                "user-services",
                status="deferred",
                summary="SSH config not decrypted yet",
                reason="ssh_config_missing",
                retry_hint="Unlock secrets and run `dotfiles sync`",
                actions=actions,
                state=state_out,
            )
        if wg_topology_missing:
            return DomainOutcome(
                "user-services",
                status="deferred",
                summary="WireGuard topology not decrypted yet",
                reason="wg_topology_missing",
                retry_hint="Unlock secrets and run `dotfiles sync`",
                actions=actions,
                state=state_out,
            )
        if alma_binary_missing:
            return DomainOutcome(
                "user-services",
                status="deferred",
                summary="alma-server binary not installed",
                reason="alma_binary_missing",
                retry_hint="Run `dotfiles sync` without `--no-externals`",
                actions=actions,
                state=state_out,
            )
        return None

    if not needs_systemd and not wg_dropin_changed:
        for d in private_dirs_needed:
            _ensure_private_dir(d, ctx.dry_run, actions)
        _update_in_scope_items()
        merged_digests = _merge_digests(prev_digests, expected_digests, only)
        final_state = _build_final_state(
            prev_state, persisted_tunnels, vpns, persisted_wg, has_alma, merged_digests, items, only
        )
        deferred_missing = _deferred_missing_outcome(prev_state if ctx.dry_run else final_state)
        if deferred_missing is not None:
            return deferred_missing
        return DomainOutcome(
            "user-services",
            status="ok",
            summary=", ".join(actions) if actions else "up to date",
            actions=actions,
            state=prev_state if ctx.dry_run else final_state,
        )

    if ctx.dry_run:
        for d in private_dirs_needed:
            _ensure_private_dir(d, True, actions)
        for p in (
            *legacy_wants_to_remove,
            *legacy_units_to_remove,
            *tunnel_wants_to_remove.values(),
            *vpn_wants_to_remove.values(),
        ):
            _remove_file_or_link(p, True, actions)
        for t in missing_tunnel_links:
            _ensure_symlink(wants_dir / f"ssh-tunnel@{t}.service", "../ssh-tunnel@.service", True, actions)
        if wg_wants_to_remove:
            _remove_file_or_link(wants_dir / "wg.service", True, actions)
        if wg_unit_to_remove:
            _remove_file_or_link(user_unit_dir / "wg.service", True, actions)
        if missing_alma_link:
            _ensure_symlink(wants_dir / "alma-server.service", "../alma-server.service", True, actions)
        if alma_wants_to_remove:
            _remove_file_or_link(wants_dir / "alma-server.service", True, actions)
        if alma_unit_to_remove:
            _remove_file_or_link(user_unit_dir / "alma-server.service", True, actions)
        if tunnel_unit_to_remove:
            _remove_file_or_link(user_unit_dir / "ssh-tunnel@.service", True, actions)
        if vpn_unit_to_remove:
            _remove_file_or_link(user_unit_dir / "vpn@.service", True, actions)
        if alma_stale_reason:
            actions.append(f"restart alma-server.service ({alma_stale_reason})")
        elif alma_changed and has_alma and alma_enabled and alma_present:
            actions.append("start/restart alma-server.service")
        if wg_dropin_changed:
            actions.append("refresh 10-dotfiles-wg.conf")
        deferred_missing = _deferred_missing_outcome(prev_state)
        if deferred_missing is not None:
            return deferred_missing
        return DomainOutcome(
            "user-services",
            status="ok",
            summary=", ".join(actions) if actions else "would reconcile user services",
            actions=actions,
            state=prev_state,
        )

    # 2. Live systemd reconciliation (deferred cleanly before disk mutations when bus is unavailable).
    # Refresh WG SSH drop-in even without user systemd bus (daemonless initiators).
    wg_restarted = False
    if needs_systemd and not bus_ok:
        deferred_state = dict(prev_state)
        if do_wg and has_wg and wg_dropin_changed:
            if _refresh_wg_dropin(ctx, actions, wg_issues):
                def_digests = dict(prev_digests)
                for k in ("wg-cli", "wg-ssh-config"):
                    if k in expected_digests:
                        def_digests[k] = expected_digests[k]
                deferred_state["digests"] = def_digests
        msg = "user systemd bus unavailable; live unit reload deferred"
        ctx.warn(f"user-services: {msg}")
        _update_in_scope_items(bus_deferred=True)
        deferred_state["items"] = items
        return DomainOutcome(
            "user-services",
            status="deferred",
            summary="user systemd bus unavailable",
            reason="no_systemd_bus",
            retry_hint="Run `dotfiles sync` from an active user session",
            actions=actions,
            issues=[*wg_issues, msg],
            state=deferred_state,
        )

    for d in private_dirs_needed:
        _ensure_private_dir(d, False, actions)

    if needs_systemd and systemctl:
        list_patterns: list[str] = []
        if do_tunnels and (tunnels or removed_tunnel_units):
            list_patterns.append("ssh-tunnel@*.service")
        if do_vpns and (vpns or removed_vpn_units):
            list_patterns.append("vpn@*.service")
        if do_wg and (has_wg or removed_wg):
            list_patterns.append("wg.service")
        if do_alma and (has_alma or removed_alma):
            list_patterns.append("alma-server.service")
        if do_legacy:
            list_patterns.extend(["nat-traversal@*", "nat-traversal-notify@*"])

        loaded_units: set[str] = set()
        if list_patterns:
            lu = run_cmd(
                [
                    systemctl,
                    "--user",
                    "list-units",
                    "--full",
                    "--all",
                    "--no-legend",
                    *list_patterns,
                ],
                env=ctx.env,
                timeout=10,
            )
            if lu.returncode != 0:
                detail = cmd_err(lu)
                msg = f"systemctl --user list-units failed: {detail}" if detail else f"systemctl --user list-units failed (exit {lu.returncode})"
                ctx.warn(f"user-services: {msg}")
                _update_in_scope_items(global_err=msg)
                return DomainOutcome(
                    "user-services",
                    status="error",
                    summary=msg,
                    reason="service_failed",
                    retry_hint="Resolve the issue and run `dotfiles sync`",
                    actions=actions,
                    issues=[msg],
                    state={**prev_state, "items": items},
                )
            loaded_units = {line.split()[0] for line in (lu.stdout or "").splitlines() if line.strip()}

        # Stop/remove legacy units only if stop succeeds.
        if do_legacy:
            legacy_stop_failed = False
            loaded_legacy = sorted(
                u
                for u in loaded_units
                if u.startswith(("nat-traversal@", "nat-traversal-notify@"))
                and evaluate_service_handoff(
                    u,
                    selected=False,
                    previously_managed=True,
                    companion_owner=_companion_owner_for_unit(companion_owned, u),
                ).allowed
            )
            if nat_claimed:
                valid_legacy_re = re.compile(r"^nat-traversal(?:-notify)?@[A-Za-z0-9._-]+\.(?:service|timer)$")
                stop_targets = sorted(
                    u
                    for u in (set(loaded_legacy) | {p.name for p in legacy_wants_to_remove})
                    if valid_legacy_re.fullmatch(u)
                )
                for unit in stop_targets:
                    st = run_cmd([systemctl, "--user", "stop", unit], env=ctx.env, timeout=15)
                    if st.returncode != 0:
                        detail = cmd_err(st)
                        msg = f"failed to stop legacy unit {unit}: {detail}" if detail else f"failed to stop legacy unit {unit} (exit {st.returncode})"
                        ctx.warn(f"user-services: {msg}")
                        legacy_issues.append(msg)
                        legacy_stop_failed = True
                    else:
                        run_cmd([systemctl, "--user", "reset-failed", unit], env=ctx.env, timeout=10)
                        actions.append(f"stopped {unit}")
            elif legacy_present or loaded_legacy:
                st = run_cmd([systemctl, "--user", "stop", "nat-traversal@*", "nat-traversal-notify@*"], env=ctx.env, timeout=15)
                if st.returncode != 0:
                    detail = cmd_err(st)
                    msg = f"failed to stop legacy nat-traversal units: {detail}" if detail else f"failed to stop legacy nat-traversal units (exit {st.returncode})"
                    ctx.warn(f"user-services: {msg}")
                    legacy_issues.append(msg)
                    legacy_stop_failed = True
                else:
                    run_cmd([systemctl, "--user", "reset-failed", "nat-traversal@*", "nat-traversal-notify@*"], env=ctx.env, timeout=10)
            if not legacy_stop_failed:
                for p in (*legacy_wants_to_remove, *legacy_units_to_remove):
                    _remove_file_or_link(p, False, actions)

        # Tunnels: only stop/remove units previously managed by dotfiles (prev_tunnels).
        if do_tunnels and tunnels_managed:
            failed_tunnel_stops: set[str] = set()
            for old_u in removed_tunnel_units:
                if old_u in loaded_units:
                    st = run_cmd([systemctl, "--user", "stop", old_u], env=ctx.env, timeout=15)
                    if st.returncode != 0:
                        detail = cmd_err(st)
                        msg = f"failed to stop {old_u}: {detail}" if detail else f"failed to stop {old_u} (exit {st.returncode})"
                        ctx.warn(f"user-services: {msg}")
                        tunnels_issues.append(msg)
                        failed_tunnel_stops.add(old_u)
                        continue
                    run_cmd([systemctl, "--user", "reset-failed", old_u], env=ctx.env, timeout=10)
                    actions.append(f"stopped {old_u}")
                if old_u in tunnel_wants_to_remove:
                    _remove_file_or_link(tunnel_wants_to_remove[old_u], False, actions)
            for t in missing_tunnel_links:
                _ensure_symlink(wants_dir / f"ssh-tunnel@{t}.service", "../ssh-tunnel@.service", False, actions)
            if not tunnels and removed_tunnel_units and not failed_tunnel_stops and not tunnel_template_claimed:
                other_tunnels = any(
                    u.startswith("ssh-tunnel@") and u.endswith(".service") and u not in removed_tunnel_units
                    for u in loaded_units
                ) or (
                    wants_dir.is_dir()
                    and any(
                        p.name.startswith("ssh-tunnel@") and p.name.endswith(".service") and p.name not in removed_tunnel_units
                        for p in wants_dir.iterdir()
                    )
                )
                if not other_tunnels:
                    _remove_file_or_link(user_unit_dir / "ssh-tunnel@.service", False, actions)

        # VPNs: only stop/remove units previously managed by dotfiles (prev_vpns).
        df_bin = resolve_tool("dotfiles", ctx.env, ctx.home) if ((do_vpns and vpns_managed) or removed_wg) else None
        if do_vpns and vpns_managed:
            failed_vpn_stops: set[str] = set()
            for old_u in dict.fromkeys(removed_vpn_units):
                if old_u in loaded_units:
                    st = run_cmd([systemctl, "--user", "stop", old_u], env=ctx.env, timeout=15)
                    if st.returncode != 0:
                        detail = cmd_err(st)
                        msg = f"failed to stop {old_u}: {detail}" if detail else f"failed to stop {old_u} (exit {st.returncode})"
                        ctx.warn(f"user-services: {msg}")
                        vpns_issues.append(msg)
                        failed_vpn_stops.add(old_u)
                        continue
                    run_cmd([systemctl, "--user", "reset-failed", old_u], env=ctx.env, timeout=10)
                    actions.append(f"stopped {old_u}")
                old_vpn_id = old_u.removeprefix("vpn@").removesuffix(".service")
                if df_bin and old_vpn_id:
                    vo = run_cmd([df_bin, "network", "vpn", "off", old_vpn_id], env=ctx.env, timeout=15)
                    if vo.returncode != 0:
                        detail = cmd_err(vo)
                        msg = f"failed to tear down vpn {old_vpn_id}: {detail}" if detail else f"failed to tear down vpn {old_vpn_id} (exit {vo.returncode})"
                        ctx.warn(f"user-services: {msg}")
                        vpns_issues.append(msg)
                        failed_vpn_stops.add(old_u)
                        continue
                if old_u in vpn_wants_to_remove:
                    _remove_file_or_link(vpn_wants_to_remove[old_u], False, actions)
            if not vpns and removed_vpn_units and not failed_vpn_stops and not vpn_template_claimed:
                other_vpns = any(
                    u.startswith("vpn@") and u.endswith(".service") and u not in removed_vpn_units
                    for u in loaded_units
                ) or (
                    wants_dir.is_dir()
                    and any(
                        p.name.startswith("vpn@") and p.name.endswith(".service") and p.name not in removed_vpn_units
                        for p in wants_dir.iterdir()
                    )
                )
                if not other_vpns:
                    _remove_file_or_link(user_unit_dir / "vpn@.service", False, actions)

        # WireGuard: only stop/remove if previously managed (removed_wg).
        if removed_wg:
            wg_needs_off = False
            wg_stop_failed = False
            if "wg.service" in loaded_units:
                st = run_cmd([systemctl, "--user", "stop", "wg.service"], env=ctx.env, timeout=15)
                if st.returncode != 0:
                    detail = cmd_err(st)
                    msg = f"failed to stop wg.service: {detail}" if detail else f"failed to stop wg.service (exit {st.returncode})"
                    ctx.warn(f"user-services: {msg}")
                    wg_issues.append(msg)
                    wg_stop_failed = True
                else:
                    run_cmd([systemctl, "--user", "reset-failed", "wg.service"], env=ctx.env, timeout=10)
                    wg_needs_off = True
                    actions.append("stopped wg.service")
            if not wg_stop_failed:
                wg_off_failed = False
                dropin = ctx.home / ".ssh/config.d/10-dotfiles-wg.conf"
                if wg_needs_off or dropin.exists():
                    if df_bin:
                        wo = run_cmd([df_bin, "network", "wg", "off"], env=ctx.env, timeout=15)
                        if wo.returncode != 0:
                            detail = cmd_err(wo)
                            msg = f"failed to run 'dotfiles network wg off': {detail}" if detail else f"failed to run 'dotfiles network wg off' (exit {wo.returncode})"
                            ctx.warn(f"user-services: {msg}")
                            wg_issues.append(msg)
                            wg_off_failed = True
                    else:
                        dropin.unlink(missing_ok=True)
                if not wg_off_failed:
                    if wg_wants_to_remove:
                        _remove_file_or_link(wants_dir / "wg.service", False, actions)
                    _remove_file_or_link(user_unit_dir / "wg.service", False, actions)

        # Alma removal: only stop/remove if previously managed (removed_alma).
        if removed_alma:
            alma_stop_failed = False
            if "alma-server.service" in loaded_units:
                st = run_cmd([systemctl, "--user", "stop", "alma-server.service"], env=ctx.env, timeout=15)
                if st.returncode != 0:
                    detail = cmd_err(st)
                    msg = f"failed to stop alma-server.service: {detail}" if detail else f"failed to stop alma-server.service (exit {st.returncode})"
                    ctx.warn(f"user-services: {msg}")
                    alma_issues.append(msg)
                    alma_stop_failed = True
                else:
                    run_cmd([systemctl, "--user", "reset-failed", "alma-server.service"], env=ctx.env, timeout=10)
                    actions.append("stopped alma-server.service")
            if not alma_stop_failed:
                if alma_wants_to_remove:
                    _remove_file_or_link(wants_dir / "alma-server.service", False, actions)
                _remove_file_or_link(user_unit_dir / "alma-server.service", False, actions)

        # Alma enabled wants symlink (when has_alma and enabled).
        if do_alma and has_alma and missing_alma_link:
            _ensure_symlink(wants_dir / "alma-server.service", "../alma-server.service", False, actions)

        dr = run_cmd([systemctl, "--user", "daemon-reload"], env=ctx.env, timeout=15)
        if dr.returncode != 0:
            detail = cmd_err(dr)
            msg = f"systemctl --user daemon-reload failed: {detail}" if detail else f"systemctl --user daemon-reload failed (exit {dr.returncode})"
            ctx.warn(msg)
            _update_in_scope_items(global_err=msg)
            all_errs = [*legacy_issues, *refresh_issues, *tunnels_issues, *vpns_issues, *wg_issues, *alma_issues, msg]
            return DomainOutcome("user-services", status="error", summary=msg, reason="service_failed", retry_hint="Run `dotfiles sync` from an active user session", issues=all_errs, state={**prev_state, "items": items})

        if do_refresh and refresh_changed:
            if _unit_is_active(ctx, systemctl, "refresh-rate-on-power.service", refresh_issues) is True:
                rr = run_cmd([systemctl, "--user", "restart", "refresh-rate-on-power.service"], env=ctx.env, timeout=15)
                if rr.returncode != 0:
                    detail = cmd_err(rr)
                    msg = f"failed to restart refresh-rate-on-power.service: {detail}" if detail else f"failed to restart refresh-rate-on-power.service (exit {rr.returncode})"
                    ctx.warn(msg)
                    refresh_issues.append(msg)
                else:
                    actions.append("restarted refresh-rate-on-power.service")

        if do_tunnels:
            for t in tunnels:
                unit = f"ssh-tunnel@{t}.service"
                if tunnel_changed:
                    rr = run_cmd([systemctl, "--user", "restart", "--no-block", unit], env=ctx.env, timeout=15)
                    if rr.returncode != 0:
                        detail = cmd_err(rr)
                        msg = f"failed to restart {unit}: {detail}" if detail else f"failed to restart {unit} (exit {rr.returncode})"
                        ctx.warn(msg)
                        tunnels_issues.append(msg)
                    else:
                        actions.append(f"restarted {unit}")
                elif t in missing_tunnel_links:
                    sr = run_cmd([systemctl, "--user", "start", "--no-block", unit], env=ctx.env, timeout=15)
                    if sr.returncode != 0:
                        detail = cmd_err(sr)
                        msg = f"failed to start {unit}: {detail}" if detail else f"failed to start {unit} (exit {sr.returncode})"
                        ctx.warn(msg)
                        tunnels_issues.append(msg)
                    else:
                        actions.append(f"started {unit}")

        if do_vpns:
            for v in vpns:
                unit = f"vpn@{v}.service"
                if vpn_changed and _unit_is_active(ctx, systemctl, unit, vpns_issues) is True:
                    rr = run_cmd([systemctl, "--user", "restart", "--no-block", unit], env=ctx.env, timeout=15)
                    if rr.returncode != 0:
                        detail = cmd_err(rr)
                        msg = f"failed to restart {unit}: {detail}" if detail else f"failed to restart {unit} (exit {rr.returncode})"
                        ctx.warn(msg)
                        vpns_issues.append(msg)
                    else:
                        actions.append(f"restarted {unit}")

        if do_wg and has_wg and wg_changed:
            if _unit_is_active(ctx, systemctl, "wg.service", wg_issues) is True:
                rr = run_cmd([systemctl, "--user", "restart", "--no-block", "wg.service"], env=ctx.env, timeout=15)
                if rr.returncode != 0:
                    detail = cmd_err(rr)
                    msg = f"failed to restart wg.service: {detail}" if detail else f"failed to restart wg.service (exit {rr.returncode})"
                    ctx.warn(msg)
                    wg_issues.append(msg)
                else:
                    wg_restarted = True
                    actions.append("restarted wg.service")

        if do_alma and has_alma:
            if alma_enabled and alma_present:
                if alma_changed:
                    active_now = _unit_is_active(ctx, systemctl, "alma-server.service", alma_issues)
                    if active_now is True:
                        rr = run_cmd([systemctl, "--user", "restart", "alma-server.service"], env=ctx.env, timeout=20)
                        if rr.returncode != 0:
                            detail = cmd_err(rr)
                            msg = f"failed to restart alma-server.service: {detail}" if detail else f"failed to restart alma-server.service (exit {rr.returncode})"
                            ctx.warn(msg)
                            alma_issues.append(msg)
                        else:
                            actions.append("restarted alma-server.service")
                    elif active_now is False:
                        sr = run_cmd([systemctl, "--user", "start", "alma-server.service"], env=ctx.env, timeout=20)
                        if sr.returncode != 0:
                            detail = cmd_err(sr)
                            msg = f"failed to start alma-server.service: {detail}" if detail else f"failed to start alma-server.service (exit {sr.returncode})"
                            ctx.warn(msg)
                            alma_issues.append(msg)
                        else:
                            actions.append("started alma-server.service")
                elif missing_alma_link:
                    sr = run_cmd([systemctl, "--user", "start", "alma-server.service"], env=ctx.env, timeout=20)
                    if sr.returncode != 0:
                        detail = cmd_err(sr)
                        msg = f"failed to start alma-server.service: {detail}" if detail else f"failed to start alma-server.service (exit {sr.returncode})"
                        ctx.warn(msg)
                        alma_issues.append(msg)
                    else:
                        actions.append("started alma-server.service")
            elif not alma_enabled:
                alma_disable_failed = False
                active_now = _unit_is_active(ctx, systemctl, "alma-server.service", alma_issues)
                if active_now is None:
                    alma_disable_failed = True
                elif active_now is True:
                    sr = run_cmd([systemctl, "--user", "stop", "alma-server.service"], env=ctx.env, timeout=15)
                    if sr.returncode != 0:
                        detail = cmd_err(sr)
                        msg = f"failed to stop alma-server.service: {detail}" if detail else f"failed to stop alma-server.service (exit {sr.returncode})"
                        ctx.warn(msg)
                        alma_issues.append(msg)
                        alma_disable_failed = True
                    else:
                        actions.append("stopped alma-server.service")
                if not alma_disable_failed and alma_wants_to_remove:
                    _remove_file_or_link(wants_dir / "alma-server.service", False, actions)

    if do_wg and has_wg and wg_dropin_changed and not wg_restarted:
        _refresh_wg_dropin(ctx, actions, wg_issues)

    _update_in_scope_items()
    issues = [*legacy_issues, *refresh_issues, *tunnels_issues, *vpns_issues, *wg_issues, *alma_issues]
    merged_digests = _merge_digests(prev_digests, expected_digests, only)
    final_state = _build_final_state(
        prev_state, persisted_tunnels, vpns, persisted_wg, has_alma, merged_digests, items, only
    )
    if issues:
        # Preserve ownership for sub-services that succeeded during this run, while
        # retaining previous ownership for any sub-service that failed or was deferred.
        partial_tunnels = persisted_tunnels if (do_tunnels and not tunnels_issues) else prev_tunnels
        partial_vpns = vpns if (do_vpns and not vpns_issues) else prev_vpns
        partial_wg = persisted_wg if (do_wg and not wg_issues) else prev_wg
        partial_alma = has_alma if (do_alma and not alma_issues) else prev_alma
        partial_state = _build_final_state(
            prev_state,
            partial_tunnels,
            partial_vpns,
            partial_wg,
            partial_alma,
            prev_digests,
            items,
            only,
        )
        return DomainOutcome(
            "user-services",
            status="error",
            summary=f"{len(issues)} service error(s)",
            reason="service_failed",
            retry_hint="Resolve the issue and run `dotfiles sync`",
            actions=actions,
            issues=issues,
            state=partial_state,
        )
    deferred_missing = _deferred_missing_outcome(final_state)
    if deferred_missing is not None:
        return deferred_missing
    return DomainOutcome(
        "user-services",
        status="ok",
        summary=", ".join(actions) if actions else "up to date",
        actions=actions,
        state=final_state,
    )
