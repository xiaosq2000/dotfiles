"""System domain: root-owned files under /, manifest-driven pruning, distro packages, and reloads."""

from __future__ import annotations

import contextlib
import os
from pathlib import Path
import re
import tempfile
from typing import Any

from .common import DomainOutcome, ReconcileContext, cmd_err, resolve_tool, run_cmd, sha256_bytes

DEFAULT_MANIFEST_PATH = "/var/lib/dotfiles/managed-system-files"
INITRAMFS_PREFIXES = (
    "/etc/udev/rules.d/",
    "/etc/modprobe.d/",
    "/etc/dracut.conf.d/",
    "/etc/initramfs-tools/",
)
UNIT_NAME_RE = re.compile(r"^/etc/systemd/system/[^/]+\.(service|socket|timer|path)$")
DROPIN_FILE_RE = re.compile(r"^/etc/systemd/(?:system/[^/]+\.d|logind\.conf\.d)/[^/]+$")


def _run_checked(
    ctx: ReconcileContext,
    cmd: list[str],
    label: str,
    issues: list[str],
) -> bool:
    r = run_cmd(cmd, env=ctx.env)
    if r.returncode != 0:
        detail = cmd_err(r)
        msg = f"{label} failed: {detail}" if detail else f"{label} failed (exit {r.returncode})"
        ctx.warn(f"system-files: {msg}")
        issues.append(msg)
        return False
    return True


def is_prune_path_allowed(path: str, allowed_prefixes: list[str]) -> bool:
    if not path.startswith("/") or path == ".." or "/../" in path or path.endswith("/.."):
        return False
    for prefix in allowed_prefixes:
        if prefix.endswith("/"):
            if path.startswith(prefix) and len(path) > len(prefix):
                return True
        elif path == prefix:
            return True
    return False


def _raise_walk_error(exc: OSError) -> None:
    raise exc


def _resolve_trusted_sshd(ctx: ReconcileContext, test_root_prefix: str) -> str | None:
    if test_root_prefix:
        return resolve_tool("sshd", ctx.env, ctx.home)
    for cand in ("/usr/sbin/sshd", "/usr/bin/sshd", "/sbin/sshd"):
        p = Path(cand)
        if p.is_file() and os.access(p, os.X_OK):
            return cand
    return None


def _collect_desired_system_files(
    source_dir: Path,
    machine: str,
    bundles: list[str],
) -> dict[str, tuple[Path, int]]:
    if not source_dir.is_dir():
        raise OSError(f"chezmoi source directory unavailable: {source_dir}")
    sys_root = source_dir / "system"
    if not sys_root.is_dir():
        raise OSError(f"system source directory unavailable: {sys_root}")
    # Ensure sys_root itself is readable (fail closed on permission/mount errors).
    list(sys_root.iterdir())

    roots: list[Path] = []
    for b in bundles:
        if b != machine:
            roots.append(sys_root / b)
    roots.append(sys_root / machine)

    by_dst: dict[str, tuple[Path, int]] = {}
    for root in roots:
        if not root.exists():
            continue
        if not root.is_dir():
            raise OSError(f"expected directory at {root}")
        for dirpath, dirnames, filenames in os.walk(root, onerror=_raise_walk_error):
            dirnames[:] = sorted(
                d
                for d in dirnames
                if d != "__pycache__" and not (Path(dirpath) / d).is_symlink()
            )
            for fname in sorted(filenames):
                if fname.endswith((".pyc", ".pyo")):
                    continue
                src = Path(dirpath) / fname
                if src.is_symlink():
                    continue
                rel = src.relative_to(root).as_posix()
                dst = f"/{rel}"
                mode = 0o755 if (src.stat().st_mode & 0o100) else 0o644
                by_dst[dst] = (src, mode)
    return by_dst


def _parse_manifest(text: str) -> tuple[list[str], str, str]:
    entries: list[str] = []
    logind_sha = ""
    initramfs_sha = ""
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("# logind-sha256:"):
            logind_sha = line.removeprefix("# logind-sha256:").strip()
        elif line.startswith("# initramfs-sha256:"):
            initramfs_sha = line.removeprefix("# initramfs-sha256:").strip()
        elif line and not line.startswith("#"):
            entries.append(line)
    return entries, logind_sha, initramfs_sha


def _build_manifest_text(
    desired_paths: list[str],
    logind_sha: str | None,
    initramfs_sha: str | None = None,
) -> str:
    lines = ["# Managed by dotfiles (chezmoi system/)"]
    if logind_sha:
        lines.append(f"# logind-sha256: {logind_sha}")
    if initramfs_sha:
        lines.append(f"# initramfs-sha256: {initramfs_sha}")
    lines.extend(desired_paths)
    return "\n".join(lines) + "\n"


def _publish_manifest(ctx: ReconcileContext, sudo: str, manifest_path: str, content: str) -> bool:
    manifest_dir = str(Path(manifest_path).parent)
    fd, tmp_local = tempfile.mkstemp(prefix="dotfiles-manifest-")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(content)
        r_dir = run_cmd([sudo, "-n", "install", "-d", "-o", "root", "-g", "root", "-m", "0755", manifest_dir], env=ctx.env)
        if r_dir.returncode != 0:
            return False
        r_tmp = run_cmd([sudo, "-n", "mktemp", f"{manifest_dir}/.managed-system-files.tmp.XXXXXX"], env=ctx.env)
        if r_tmp.returncode != 0 or not r_tmp.stdout.strip():
            return False
        stage = r_tmp.stdout.strip()
        r_inst = run_cmd([sudo, "-n", "install", "-o", "root", "-g", "root", "-m", "0644", tmp_local, stage], env=ctx.env)
        if r_inst.returncode == 0:
            r_mv = run_cmd([sudo, "-n", "mv", "-fT", stage, manifest_path], env=ctx.env)
            if r_mv.returncode == 0:
                return True
        run_cmd([sudo, "-n", "rm", "-f", stage], env=ctx.env)
        return False
    finally:
        with contextlib.suppress(OSError):
            os.unlink(tmp_local)


def reconcile_system(ctx: ReconcileContext) -> DomainOutcome:
    """Reconcile system/ files, manifest-driven pruning, system_packages, and reloads."""
    has_sudo_host = bool(ctx.config.get("sudo"))
    manage_system = bool(ctx.config.get("manage_system"))
    if not has_sudo_host or not manage_system:
        if not has_sudo_host:
            return DomainOutcome("system", status="skipped", summary="skipped (rootless host)", reason="rootless_host")
        return DomainOutcome("system", status="skipped", summary="skipped (manageSystem=false)", reason="not_selected")

    source_dir_raw = str(ctx.config.get("source_dir") or "").strip()
    if not source_dir_raw:
        return DomainOutcome("system", status="error", summary="missing source_dir in reconcile.json", issues=["missing source_dir"])
    source_dir = Path(source_dir_raw)

    policy = ctx.config.get("system_policy") or {}
    manifest_path = str(policy.get("manifest_path") or DEFAULT_MANIFEST_PATH)
    allowed_prefixes = [str(p) for p in (policy.get("allowed_prune_prefixes") or [])]
    superseded = policy.get("superseded_files") or []
    test_root_prefix = str(policy.get("test_root_prefix") or "").rstrip("/")

    try:
        by_dst = _collect_desired_system_files(source_dir, ctx.machine, ctx.bundles)
    except OSError as exc:
        msg = f"system-files: source scan failed ({exc}); refusing to reconcile or prune"
        ctx.warn(msg)
        return DomainOutcome("system", status="error", summary=msg, reason="source_unavailable", issues=[msg])
    desired_paths = sorted(by_dst)

    logind_parts = [
        f"{dst}={sha256_bytes(by_dst[dst][0].read_bytes())}"
        for dst in desired_paths
        if dst.startswith("/etc/systemd/logind.conf.d/")
    ]
    expected_logind_sha = sha256_bytes(",".join(logind_parts).encode("utf-8")) if logind_parts else ""
    initramfs_parts = [
        f"{dst}={sha256_bytes(by_dst[dst][0].read_bytes())}"
        for dst in desired_paths
        if dst.startswith(INITRAMFS_PREFIXES)
    ]
    expected_initramfs_sha = (
        sha256_bytes(",".join(initramfs_parts).encode("utf-8")) if initramfs_parts else ""
    )
    expected_manifest = _build_manifest_text(
        desired_paths,
        expected_logind_sha or None,
        expected_initramfs_sha or None,
    )

    manifest_file = Path(manifest_path)
    manifest_needs_write = True
    manifest_entries: list[str] = []
    cur_logind_sha = ""
    cur_initramfs_sha = ""
    published_manifest_text: str | None = None
    if manifest_file.is_file():
        with contextlib.suppress(OSError):
            cur_text = manifest_file.read_text(encoding="utf-8")
            cur_mode = manifest_file.stat().st_mode & 0o777
            if cur_mode == 0o644:
                published_manifest_text = cur_text
                if cur_text == expected_manifest:
                    manifest_needs_write = False
            manifest_entries, cur_logind_sha, cur_initramfs_sha = _parse_manifest(cur_text)

    if manifest_entries and not any((source_dir / "system").iterdir()):
        msg = f"system-files: {source_dir / 'system'} is empty while manifest has {len(manifest_entries)} entry(ies); refusing to prune"
        ctx.warn(msg)
        return DomainOutcome("system", status="error", summary=msg, reason="source_empty", issues=[msg])

    files_to_install: list[tuple[Path, str, int]] = []
    units: list[str] = []
    timers: list[str] = []
    disable_units: list[str] = []
    dropin_dirs: set[str] = set()
    sysctl_files: list[str] = []
    systemd_reload = cur_logind_sha == "pending"
    logind_conf = cur_logind_sha != expected_logind_sha
    udev = False
    modprobe = False
    initramfs = cur_initramfs_sha != expected_initramfs_sha
    keyd = False
    logid = False
    nm_conf = False
    sshd_activate = False
    sshd_retire = False
    oc_keepalive_build = False
    oc_keepalive_prune = False
    check_distro_openconnect = False

    has_desired_sshd = (
        "/etc/ssh/sshd_config.d/10-dotfiles-loopback.conf" in by_dst
        or "/etc/systemd/system/ssh.socket.d/zz-dotfiles-loopback.conf" in by_dst
    )

    def _probe(path: str) -> Path:
        if test_root_prefix and not path.startswith(test_root_prefix):
            return Path(f"{test_root_prefix}{path}")
        return Path(path)

    for dst in desired_paths:
        src, expected_mode = by_dst[dst]
        probe = _probe(dst)
        matches = False
        if probe.is_file():
            with contextlib.suppress(OSError):
                if (probe.stat().st_mode & 0o777) == expected_mode and probe.read_bytes() == src.read_bytes():
                    matches = True
        if not matches:
            files_to_install.append((src, dst, expected_mode))
            if dst.startswith("/etc/systemd/"):
                systemd_reload = True
            if dst.startswith("/etc/systemd/logind.conf.d/"):
                logind_conf = True
            if UNIT_NAME_RE.match(dst) and "@." not in Path(dst).name and "[Install]" in src.read_text(encoding="utf-8", errors="replace"):
                units.append(Path(dst).name)
                if dst.endswith(".timer"):
                    timers.append(Path(dst).name)
            if dst.startswith("/etc/sysctl.d/") and dst.endswith(".conf"):
                sysctl_files.append(dst)
            if dst.startswith("/etc/NetworkManager/conf.d/"):
                nm_conf = True
            if dst.startswith("/etc/udev/rules.d/"):
                udev = True
            if dst.startswith("/etc/modprobe.d/"):
                modprobe = True
            if dst.startswith(INITRAMFS_PREFIXES):
                initramfs = True
            if dst.startswith("/etc/keyd/"):
                keyd = True
            if dst in ("/etc/logid.cfg", "/etc/systemd/system/logid.service") or dst.startswith("/etc/systemd/system/logid.service.d/"):
                logid = True
            if dst.startswith(("/etc/ssh/sshd_config.d/", "/etc/systemd/system/ssh.socket.d/")):
                sshd_activate = True
            if dst == "/usr/share/dotfiles/openconnect-keepalive.c":
                oc_keepalive_build = True
            if dst == "/usr/bin/openconnect":
                check_distro_openconnect = True

    if "/usr/share/dotfiles/openconnect-keepalive.c" in by_dst:
        so_probe = _probe("/usr/lib/dotfiles/libopenconnect-keepalive.so")
        src_probe = _probe("/usr/share/dotfiles/openconnect-keepalive.c")
        if not so_probe.exists() or (src_probe.exists() and so_probe.stat().st_mtime < src_probe.stat().st_mtime):
            oc_keepalive_build = True

    prune_candidates: list[str] = [old for old in manifest_entries if old not in by_dst]
    for item in superseded:
        if not isinstance(item, dict):
            continue
        old = str(item.get("path") or "")
        rep = str(item.get("replaced_by") or "")
        if old and old not in by_dst and (not rep or rep in by_dst):
            prune_candidates.append(old)

    prune_set: set[str] = set()
    for old in prune_candidates:
        if not is_prune_path_allowed(old, allowed_prefixes):
            continue
        probe_old = _probe(old)
        if (probe_old.exists() or probe_old.is_symlink()) and not (probe_old.is_dir() and not probe_old.is_symlink()):
            prune_set.add(old)
    prune_files = sorted(prune_set)

    prune_polkit: list[str] = []
    prune_other: list[str] = []
    for old in prune_files:
        if old.startswith(("/usr/share/polkit-1/rules.d/", "/etc/polkit-1/rules.d/")):
            prune_polkit.append(old)
        else:
            prune_other.append(old)
        if old.startswith("/etc/systemd/"):
            systemd_reload = True
        if old.startswith("/etc/systemd/logind.conf.d/"):
            logind_conf = True
        if UNIT_NAME_RE.match(old):
            disable_units.append(Path(old).name)
        if DROPIN_FILE_RE.match(old):
            dropin_dirs.add(str(Path(old).parent))
        if old.startswith("/etc/NetworkManager/conf.d/"):
            nm_conf = True
        if old.startswith("/etc/udev/rules.d/"):
            udev = True
        if old.startswith("/etc/modprobe.d/"):
            modprobe = True
        if old.startswith(INITRAMFS_PREFIXES):
            initramfs = True
        if old.startswith("/etc/keyd/"):
            keyd = True
        if old in ("/etc/logid.cfg", "/etc/systemd/system/logid.service") or old.startswith("/etc/systemd/system/logid.service.d/"):
            logid = True
        logical_old = old.removeprefix(test_root_prefix) if test_root_prefix else old
        if logical_old.startswith(("/etc/ssh/sshd_config.d/", "/etc/systemd/system/ssh.socket.d/")):
            if has_desired_sshd:
                sshd_activate = True
            else:
                sshd_retire = True
        if logical_old == "/usr/share/dotfiles/openconnect-keepalive.c":
            oc_keepalive_prune = True

    if logind_conf or initramfs:
        manifest_needs_write = True

    selection = ctx.config.get("selection") or {}
    sys_pkgs_catalog = ctx.config.get("system_packages") or {}
    pkg_ids = selection.get("system_packages") or []
    # dpkg can leave files on disk after a failed unpack. Retry configuration
    # on the next sync rather than mistaking those files for a completed handoff.
    replacements = {
        pkg_id: spec["apt"][0] for pkg_id in pkg_ids
        if (spec := sys_pkgs_catalog.get(pkg_id)) and spec.get("replaces_download")
    }
    installed: set[str] = set()
    if replacements and (dpkg := resolve_tool("dpkg-query", ctx.env, ctx.home)):
        query = run_cmd([dpkg, "-W", "-f=${Package}\\t${db:Status-Status}\\n", *replacements.values()], env=ctx.env)
        # Unknown packages give exit 1, but stdout still lists installed peers.
        installed = {line.split("\t")[0] for line in query.stdout.splitlines() if line.endswith("\tinstalled")}

    missing_pkgs: list[tuple[str, dict[str, Any]]] = []
    for pkg_id in pkg_ids:
        spec = sys_pkgs_catalog.get(pkg_id) or {}
        probes = spec.get("probe") or []
        if (pkg_id in replacements and replacements[pkg_id] not in installed) or not any(_probe(p).exists() for p in probes):
            missing_pkgs.append((str(pkg_id), spec))
            if pkg_id == "openssh-server" and has_desired_sshd:
                sshd_activate = True

    if not (files_to_install or prune_files or missing_pkgs or manifest_needs_write or oc_keepalive_build or oc_keepalive_prune or initramfs):
        return DomainOutcome("system", status="ok", summary="up to date")

    skip_env = ctx.no_sudo or ctx.env.get("DOTFILES_SKIP_SYSTEM") == "1"
    sudo = resolve_tool("sudo", ctx.env, ctx.home)
    sudo_ok = bool(not skip_env and sudo and run_cmd([sudo, "-n", "true"], env=ctx.env, timeout=5).returncode == 0)

    if ctx.dry_run or not sudo_ok:
        pending_desc: list[str] = []
        for _, dst, _ in files_to_install:
            pending_desc.append(f"install {dst}")
        for old in prune_files:
            pending_desc.append(f"remove {old}")
        for pkg_id, _ in missing_pkgs:
            pending_desc.append(f"package {pkg_id}")
        if oc_keepalive_build:
            pending_desc.append("build /usr/lib/dotfiles/libopenconnect-keepalive.so")
        if oc_keepalive_prune:
            pending_desc.append("remove /usr/lib/dotfiles/libopenconnect-keepalive.so")
        if initramfs and not (ctx.no_initramfs or ctx.env.get("DOTFILES_SKIP_INITRAMFS") == "1"):
            pending_desc.append("rebuild initramfs")
        if manifest_needs_write:
            pending_desc.append(f"manifest {manifest_path}")
        if ctx.dry_run:
            return DomainOutcome("system", status="ok", summary=f"{len(pending_desc)} pending / change(s)", actions=pending_desc)
        reason = "skipped" if skip_env else "sudo_required"
        ctx.warn("system-files: pending / changes skipped (run `dotfiles sync` interactively):")
        for item in pending_desc:
            ctx.warn(f"system-files:   {item}")
        return DomainOutcome(
            "system",
            status="deferred",
            summary=f"{len(pending_desc)} / change(s) deferred ({reason})",
            reason=reason,
            retry_hint="Run `dotfiles sync` interactively to authenticate with sudo",
            actions=pending_desc,
        )

    assert sudo is not None
    actions: list[str] = []
    issues: list[str] = []

    if check_distro_openconnect:
        dpkg = resolve_tool("dpkg-query", ctx.env, ctx.home)
        if dpkg and run_cmd([dpkg, "-S", "/usr/bin/openconnect"], env=ctx.env).returncode == 0:
            msg = "system-files: refusing to overwrite distro-owned /usr/bin/openconnect"
            ctx.warn(msg)
            return DomainOutcome("system", status="error", summary=msg, issues=[msg])

    if initramfs:
        if cur_initramfs_sha and cur_initramfs_sha != expected_initramfs_sha:
            pre_initramfs_sha = cur_initramfs_sha
        else:
            pre_initramfs_sha = "pending"
    else:
        pre_initramfs_sha = expected_initramfs_sha

    pre_mutate_initramfs = initramfs and cur_initramfs_sha == expected_initramfs_sha
    if logind_conf or pre_mutate_initramfs:
        # Never pre-claim brand-new un-installed paths before `install` succeeds.
        pending_paths = sorted(set(manifest_entries))
        pending_logind = "pending" if logind_conf else (cur_logind_sha or None)
        pending_manifest = _build_manifest_text(
            pending_paths,
            pending_logind,
            pre_initramfs_sha or None,
        )
        if published_manifest_text != pending_manifest:
            if not _publish_manifest(ctx, sudo, manifest_path, pending_manifest):
                return DomainOutcome(
                    "system",
                    status="error",
                    summary="failed to write pre-mutation pending manifest",
                    issues=["manifest publish failed"],
                )
            published_manifest_text = pending_manifest

    installed_paths: set[str] = set()
    pruned_paths: set[str] = set()

    for src, dst, mode in files_to_install:
        r = run_cmd([sudo, "-n", "install", "-D", "-o", "root", "-g", "root", "-m", f"{mode:o}", str(src), dst], env=ctx.env)
        if r.returncode != 0:
            msg = f"system-files: failed to install {dst}: {cmd_err(r)}"
            ctx.warn(msg)
            if installed_paths:
                partial_paths = sorted((set(manifest_entries) - pruned_paths) | installed_paths)
                partial_logind = "pending" if logind_conf else (cur_logind_sha or None)
                partial_manifest = _build_manifest_text(
                    partial_paths,
                    partial_logind,
                    pre_initramfs_sha or None,
                )
                if published_manifest_text != partial_manifest:
                    _publish_manifest(ctx, sudo, manifest_path, partial_manifest)
            return DomainOutcome("system", status="error", summary=msg, actions=actions, issues=[msg])
        installed_paths.add(dst)
        actions.append(f"installed {dst}")
        ctx.log(f"system-files: installed {dst}")

    for old in prune_polkit:
        p_pol = _probe(old)
        if p_pol.exists() or p_pol.is_symlink():
            r = run_cmd([sudo, "-n", "rm", "-f", old], env=ctx.env)
            if r.returncode != 0:
                partial_paths = sorted((set(manifest_entries) - pruned_paths) | installed_paths)
                partial_logind = "pending" if logind_conf else (cur_logind_sha or None)
                partial_manifest = _build_manifest_text(
                    partial_paths,
                    partial_logind,
                    pre_initramfs_sha or None,
                )
                if published_manifest_text != partial_manifest:
                    _publish_manifest(ctx, sudo, manifest_path, partial_manifest)
                return DomainOutcome("system", status="error", summary=f"failed to remove {old}", actions=actions, issues=[cmd_err(r)])
            pruned_paths.add(old)
            actions.append(f"removed {old}")
            ctx.log(f"system-files: removed {old}")

    systemctl = resolve_tool("systemctl", ctx.env, ctx.home)
    failed_disable_units: set[str] = set()
    if disable_units:
        if systemctl:
            for unit in disable_units:
                if not _run_checked(
                    ctx,
                    [sudo, "-n", "systemctl", "disable", "--now", unit],
                    f"systemctl disable --now {unit}",
                    issues,
                ):
                    failed_disable_units.add(unit)
        else:
            for unit in disable_units:
                msg = f"systemctl not found; refusing to unlink {unit} without disabling it"
                ctx.warn(f"system-files: {msg}")
                issues.append(msg)
                failed_disable_units.add(unit)

    skipped_prune_paths: set[str] = set()
    for old in prune_other:
        p_old = _probe(old)
        if not (p_old.exists() or p_old.is_symlink()):
            continue
        if UNIT_NAME_RE.match(old) and Path(old).name in failed_disable_units:
            ctx.warn(f"system-files: skipping unlink of {old} because systemctl disable --now failed")
            skipped_prune_paths.add(old)
            continue
        if old == "/usr/bin/openconnect":
            dpkg = resolve_tool("dpkg-query", ctx.env, ctx.home)
            if dpkg and run_cmd([dpkg, "-S", "/usr/bin/openconnect"], env=ctx.env).returncode == 0:
                ctx.warn("system-files: skipping prune of distro-owned /usr/bin/openconnect")
                continue
            marker_ok = False
            with contextlib.suppress(OSError):
                marker_ok = "# Managed by dotfiles (system/laptop/usr/bin/openconnect)" in p_old.read_text(encoding="utf-8", errors="replace")
            if not marker_ok:
                ctx.warn("system-files: skipping prune of unmanaged /usr/bin/openconnect")
                continue
        r = run_cmd([sudo, "-n", "rm", "-f", old], env=ctx.env)
        if r.returncode != 0:
            partial_paths = sorted((set(manifest_entries) - pruned_paths) | installed_paths)
            partial_logind = "pending" if logind_conf else (cur_logind_sha or None)
            partial_manifest = _build_manifest_text(
                partial_paths,
                partial_logind,
                pre_initramfs_sha or None,
            )
            if published_manifest_text != partial_manifest:
                _publish_manifest(ctx, sudo, manifest_path, partial_manifest)
            return DomainOutcome("system", status="error", summary=f"failed to remove {old}", actions=actions, issues=[cmd_err(r)])
        pruned_paths.add(old)
        actions.append(f"removed {old}")
        ctx.log(f"system-files: removed {old}")

    for ddir in sorted(dropin_dirs):
        if _probe(ddir).is_dir():
            run_cmd([sudo, "-n", "rmdir", "--ignore-fail-on-non-empty", ddir], env=ctx.env)

    manifest_paths = sorted(set(desired_paths) | skipped_prune_paths)
    final_expected_manifest = _build_manifest_text(
        manifest_paths,
        expected_logind_sha or None,
        expected_initramfs_sha or None,
    )

    # All file installs & prunes have succeeded: record the actually-installed manifest
    # with pending logind/initramfs hashes before activations so any reload crash recovers cleanly.
    if logind_conf or installed_paths or pruned_paths or skipped_prune_paths:
        pre_act_logind = "pending" if logind_conf else (cur_logind_sha or None)
        pre_act_manifest = _build_manifest_text(
            manifest_paths,
            pre_act_logind,
            pre_initramfs_sha or None,
        )
        if published_manifest_text != pre_act_manifest:
            if not _publish_manifest(ctx, sudo, manifest_path, pre_act_manifest):
                return DomainOutcome("system", status="error", summary="failed to write pre-activation manifest", actions=actions, issues=["manifest publish failed"])
            published_manifest_text = pre_act_manifest

    if oc_keepalive_build:
        cc = resolve_tool("cc", ctx.env, ctx.home)
        if not cc:
            msg = "system-files: cc compiler not found; cannot build /usr/lib/dotfiles/libopenconnect-keepalive.so"
            ctx.warn(msg)
            return DomainOutcome("system", status="error", summary=msg, issues=[msg])
        fd, ka_tmp = tempfile.mkstemp(prefix="dotfiles-openconnect-keepalive.", suffix=".so")
        os.close(fd)
        try:
            r_cc = run_cmd(
                [cc, "-O2", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", str(_probe("/usr/share/dotfiles/openconnect-keepalive.c")), "-o", ka_tmp, "-ldl"],
                env=ctx.env,
            )
            if r_cc.returncode != 0:
                return DomainOutcome("system", status="error", summary="failed to compile openconnect-keepalive.so", issues=[r_cc.stderr.strip()])
            r_inst = run_cmd([sudo, "-n", "install", "-D", "-o", "root", "-g", "root", "-m", "0644", ka_tmp, "/usr/lib/dotfiles/libopenconnect-keepalive.so"], env=ctx.env)
            if r_inst.returncode != 0:
                return DomainOutcome("system", status="error", summary="failed to install openconnect-keepalive.so", issues=[r_inst.stderr.strip()])
            actions.append("built /usr/lib/dotfiles/libopenconnect-keepalive.so")
            ctx.log("system-files: built /usr/lib/dotfiles/libopenconnect-keepalive.so")
        finally:
            with contextlib.suppress(OSError):
                os.unlink(ka_tmp)

    if oc_keepalive_prune and _probe("/usr/lib/dotfiles/libopenconnect-keepalive.so").exists():
        run_cmd([sudo, "-n", "rm", "-f", "/usr/lib/dotfiles/libopenconnect-keepalive.so"], env=ctx.env)
        run_cmd([sudo, "-n", "rmdir", "--ignore-fail-on-non-empty", "/usr/lib/dotfiles"], env=ctx.env)
        actions.append("removed /usr/lib/dotfiles/libopenconnect-keepalive.so")

    if systemd_reload and systemctl:
        r = run_cmd([sudo, "-n", "systemctl", "daemon-reload"], env=ctx.env)
        if r.returncode != 0:
            return DomainOutcome("system", status="error", summary="systemctl daemon-reload failed", issues=[r.stderr.strip()])

    if logind_conf and systemctl:
        if run_cmd([systemctl, "is-active", "--quiet", "systemd-logind.service"], env=ctx.env).returncode == 0:
            r = run_cmd([sudo, "-n", "systemctl", "kill", "--kill-who=main", "-s", "HUP", "systemd-logind.service"], env=ctx.env)
            if r.returncode != 0:
                msg = "system-files: failed to reload systemd-logind configuration"
                ctx.warn(msg)
                return DomainOutcome("system", status="error", summary=msg, issues=[msg])
            actions.append("reloaded systemd-logind")
            ctx.log("system-files: reloaded systemd-logind configuration")

    # Publish logind-converged manifest while retaining pre_initramfs_sha until initramfs succeeds.
    pre_initramfs_manifest = _build_manifest_text(
        manifest_paths,
        expected_logind_sha or None,
        pre_initramfs_sha or None,
    )
    if published_manifest_text != pre_initramfs_manifest:
        if not _publish_manifest(ctx, sudo, manifest_path, pre_initramfs_manifest):
            return DomainOutcome("system", status="error", summary=f"failed to update {manifest_path}", actions=actions, issues=["manifest update failed"])
        published_manifest_text = pre_initramfs_manifest
        if not initramfs:
            actions.append(f"updated {manifest_path}")
            ctx.log(f"system-files: updated {manifest_path}")

    if systemctl:
        for unit in units:
            _run_checked(ctx, [sudo, "-n", "systemctl", "enable", unit], f"systemctl enable {unit}", issues)
        for timer in timers:
            _run_checked(ctx, [sudo, "-n", "systemctl", "start", timer], f"systemctl start {timer}", issues)

    for sf in sysctl_files:
        if _run_checked(ctx, [sudo, "-n", "sysctl", "-p", sf], f"sysctl -p {sf}", issues):
            actions.append(f"applied sysctl {sf}")

    if nm_conf and systemctl:
        nmcli = resolve_tool("nmcli", ctx.env, ctx.home)
        if nmcli and run_cmd([systemctl, "is-active", "--quiet", "NetworkManager.service"], env=ctx.env).returncode == 0:
            if _run_checked(ctx, [sudo, "-n", "nmcli", "general", "reload", "conf"], "nmcli general reload conf", issues):
                actions.append("reloaded NetworkManager")

    if udev:
        if _run_checked(ctx, [sudo, "-n", "udevadm", "control", "--reload"], "udevadm control --reload", issues):
            actions.append("reloaded udev rules")
    if modprobe:
        ctx.log("system-files: module options take effect when the module next loads")

    if missing_pkgs:
        pkg_mgr = ""
        if resolve_tool("apt-get", ctx.env, ctx.home):
            pkg_mgr = "apt"
            r_upd = run_cmd([sudo, "-n", "env", "DEBIAN_FRONTEND=noninteractive", "apt-get", "update"], env=ctx.env)
            if r_upd.returncode != 0:
                ctx.warn("system-files: warning: apt-get update failed; trying package installs anyway")
        elif resolve_tool("dnf", ctx.env, ctx.home):
            pkg_mgr = "dnf"
        elif resolve_tool("pacman", ctx.env, ctx.home):
            pkg_mgr = "pacman"
        elif resolve_tool("zypper", ctx.env, ctx.home):
            pkg_mgr = "zypper"
        else:
            ctx.warn("system-files: warning: unsupported package manager; install missing system_packages manually")

        if pkg_mgr:
            for pkg_id, spec in missing_pkgs:
                pkgs = [str(p) for p in (spec.get(pkg_mgr) or [])]
                unit_name = str(spec.get("enable_unit") or "")
                if not pkgs:
                    ctx.warn(f"system-files: warning: no {pkg_mgr} mapping for '{pkg_id}'")
                    continue
                if pkg_mgr == "apt":
                    cmd = [sudo, "-n", "env", "DEBIAN_FRONTEND=noninteractive", "apt-get", "install", "-y", "-o", "Dpkg::Options::=--force-confdef", "-o", "Dpkg::Options::=--force-confold", *pkgs]
                elif pkg_mgr == "dnf":
                    cmd = [sudo, "-n", "dnf", "install", "-y", *pkgs]
                elif pkg_mgr == "pacman":
                    cmd = [sudo, "-n", "pacman", "-S", "--noconfirm", "--needed", *pkgs]
                else:
                    cmd = [sudo, "-n", "zypper", "--non-interactive", "install", *pkgs]
                r_pkg = run_cmd(cmd, env=ctx.env)
                if r_pkg.returncode == 0:
                    actions.append(f"installed package {pkg_id}")
                    ctx.log(f"system-files: installed system package '{pkg_id}'")
                    if unit_name and systemctl:
                        if _run_checked(
                            ctx,
                            [sudo, "-n", "systemctl", "enable", "--now", unit_name],
                            f"systemctl enable --now {unit_name}",
                            issues,
                        ) and unit_name == "keyd.service":
                            keyd_bin = resolve_tool("keyd.rvaiya", ctx.env, ctx.home) or resolve_tool("keyd", ctx.env, ctx.home)
                            if keyd_bin and run_cmd([systemctl, "is-active", "--quiet", "keyd.service"], env=ctx.env).returncode == 0:
                                _run_checked(
                                    ctx,
                                    [sudo, "-n", Path(keyd_bin).name, "reload"],
                                    f"{Path(keyd_bin).name} reload",
                                    issues,
                                )
                else:
                    msg = f"failed to install system package '{pkg_id}'"
                    ctx.warn(f"system-files: warning: {msg}")
                    issues.append(msg)

    if keyd and systemctl:
        keyd_bin = resolve_tool("keyd.rvaiya", ctx.env, ctx.home) or resolve_tool("keyd", ctx.env, ctx.home)
        if keyd_bin:
            if run_cmd([systemctl, "is-active", "--quiet", "keyd.service"], env=ctx.env).returncode == 0:
                if _run_checked(
                    ctx,
                    [sudo, "-n", Path(keyd_bin).name, "reload"],
                    f"{Path(keyd_bin).name} reload",
                    issues,
                ):
                    actions.append("reloaded keyd")
            else:
                ctx.log("system-files: keyd is installed but inactive; run 'dotfiles hardware keymap on' to activate")

    if logid and systemctl:
        if run_cmd([systemctl, "is-active", "--quiet", "logid.service"], env=ctx.env).returncode == 0:
            if _run_checked(
                ctx,
                [sudo, "-n", "systemctl", "restart", "logid.service"],
                "systemctl restart logid.service",
                issues,
            ):
                actions.append("restarted logid")

    if sshd_retire and systemctl:
        if _run_checked(ctx, [sudo, "-n", "systemctl", "daemon-reload"], "systemctl daemon-reload", issues):
            retire_ok = True
            for u in ("ssh.socket", "sshd.socket", "ssh.service", "sshd.service"):
                if (
                    run_cmd([systemctl, "is-active", "--quiet", u], env=ctx.env).returncode == 0
                    or run_cmd([systemctl, "is-enabled", "--quiet", u], env=ctx.env).returncode == 0
                ):
                    if not _run_checked(
                        ctx,
                        [sudo, "-n", "systemctl", "disable", "--now", u],
                        f"systemctl disable --now {u}",
                        issues,
                    ):
                        retire_ok = False
            if retire_ok:
                actions.append("disabled retired ssh listener")

    if sshd_activate and systemctl:
        sshd_bin = _resolve_trusted_sshd(ctx, test_root_prefix)
        if sshd_bin:
            r_test = run_cmd([sudo, "-n", sshd_bin, "-t"], env=ctx.env)
            if r_test.returncode != 0:
                return DomainOutcome("system", status="error", summary="sshd -t validation failed", actions=actions, issues=[*issues, cmd_err(r_test) or "sshd -t failed"])
            if _run_checked(ctx, [sudo, "-n", "systemctl", "daemon-reload"], "systemctl daemon-reload", issues):
                for sock_u, svc_u in (("ssh.socket", "ssh.service"), ("sshd.socket", "sshd.service")):
                    lu = run_cmd([systemctl, "list-unit-files", sock_u], env=ctx.env)
                    if any(line.startswith(sock_u) for line in lu.stdout.splitlines()):
                        ok_sock = True
                        if run_cmd([systemctl, "is-active", "--quiet", svc_u], env=ctx.env).returncode == 0:
                            ok_sock = _run_checked(
                                ctx,
                                [sudo, "-n", "systemctl", "stop", svc_u],
                                f"systemctl stop {svc_u}",
                                issues,
                            )
                        if ok_sock:
                            ok_sock = _run_checked(
                                ctx,
                                [sudo, "-n", "systemctl", "enable", "--now", sock_u],
                                f"systemctl enable --now {sock_u}",
                                issues,
                            )
                        if ok_sock:
                            ok_sock = _run_checked(
                                ctx,
                                [sudo, "-n", "systemctl", "restart", sock_u],
                                f"systemctl restart {sock_u}",
                                issues,
                            )
                        if ok_sock:
                            actions.append(f"reloaded {sock_u}")
                        break
                else:
                    for svc_u in ("ssh.service", "sshd.service"):
                        lu = run_cmd([systemctl, "list-unit-files", svc_u], env=ctx.env)
                        if any(line.startswith(svc_u) for line in lu.stdout.splitlines()):
                            ok_svc = _run_checked(
                                ctx,
                                [sudo, "-n", "systemctl", "enable", "--now", svc_u],
                                f"systemctl enable --now {svc_u}",
                                issues,
                            )
                            if ok_svc:
                                ok_svc = _run_checked(
                                    ctx,
                                    [sudo, "-n", "systemctl", "reload-or-restart", svc_u],
                                    f"systemctl reload-or-restart {svc_u}",
                                    issues,
                                )
                            if ok_svc:
                                actions.append(f"reloaded {svc_u}")
                            break

    initramfs_deferred: tuple[str, str, str] | None = None
    if initramfs:
        if ctx.no_initramfs or ctx.env.get("DOTFILES_SKIP_INITRAMFS") == "1":
            ctx.warn("system-files: skipped initramfs rebuild (--no-initramfs); run 'sudo update-initramfs -u -k all' when ready")
            initramfs_deferred = (
                "initramfs_skipped",
                "initramfs rebuild skipped (--no-initramfs)",
                "Run `dotfiles sync` (without `--no-initramfs`) to rebuild initramfs",
            )
        elif resolve_tool("update-initramfs", ctx.env, ctx.home):
            ctx.log("system-files: rebuilding initramfs via update-initramfs -u -k all")
            r = run_cmd([sudo, "-n", "update-initramfs", "-u", "-k", "all"], env=ctx.env)
            if r.returncode != 0:
                return DomainOutcome(
                    "system",
                    status="error",
                    summary="initramfs rebuild failed",
                    actions=actions,
                    issues=[*issues, cmd_err(r) or f"update-initramfs failed (exit {r.returncode})"],
                )
            actions.append("rebuilt initramfs")
            if published_manifest_text != final_expected_manifest:
                if not _publish_manifest(ctx, sudo, manifest_path, final_expected_manifest):
                    return DomainOutcome(
                        "system",
                        status="error",
                        summary=f"failed to update {manifest_path}",
                        actions=actions,
                        issues=[*issues, "manifest update failed"],
                    )
                published_manifest_text = final_expected_manifest
                actions.append(f"updated {manifest_path}")
                ctx.log(f"system-files: updated {manifest_path}")
        elif resolve_tool("dracut", ctx.env, ctx.home):
            ctx.log("system-files: rebuilding initramfs via dracut --regenerate-all --force")
            r = run_cmd([sudo, "-n", "dracut", "--regenerate-all", "--force"], env=ctx.env)
            if r.returncode != 0:
                return DomainOutcome(
                    "system",
                    status="error",
                    summary="dracut initramfs rebuild failed",
                    actions=actions,
                    issues=[*issues, cmd_err(r) or f"dracut failed (exit {r.returncode})"],
                )
            actions.append("rebuilt initramfs")
            if published_manifest_text != final_expected_manifest:
                if not _publish_manifest(ctx, sudo, manifest_path, final_expected_manifest):
                    return DomainOutcome(
                        "system",
                        status="error",
                        summary=f"failed to update {manifest_path}",
                        actions=actions,
                        issues=[*issues, "manifest update failed"],
                    )
                published_manifest_text = final_expected_manifest
                actions.append(f"updated {manifest_path}")
                ctx.log(f"system-files: updated {manifest_path}")
        else:
            ctx.warn("system-files: warning: no initramfs tool (update-initramfs/dracut) found")
            initramfs_deferred = (
                "initramfs_tool_missing",
                "no initramfs tool (update-initramfs/dracut) found",
                "Rebuild initramfs manually or install update-initramfs/dracut and run `dotfiles sync`",
            )

    if issues:
        return DomainOutcome("system", status="error", summary=f"{len(issues)} system error(s)", actions=actions, issues=issues)
    if initramfs_deferred is not None:
        reason, summary, hint = initramfs_deferred
        return DomainOutcome(
            "system",
            status="deferred",
            summary=summary,
            reason=reason,
            retry_hint=hint,
            actions=actions,
        )
    return DomainOutcome("system", status="ok", summary=", ".join(actions) if actions else "up to date", actions=actions)
