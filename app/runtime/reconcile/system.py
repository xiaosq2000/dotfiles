"""System domain: root-owned files under /, manifest-driven pruning, distro packages, and reloads."""

from __future__ import annotations

import contextlib
import os
import pwd
import re
import stat
import tempfile
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from .overlay import attachment
from .common import (
    DomainOutcome,
    ReconcileContext,
    cmd_err,
    resolve_tool,
    run_checked,
    run_cmd,
    sha256_bytes,
)

DEFAULT_MANIFEST_PATH = "/var/lib/dotfiles/managed-system-files"
MESH_CORE = "/usr/local/libexec/dotfiles/easytier-core"
MESH_TEMPLATE = "/etc/systemd/system/dotfiles-mesh@.service"
INITRAMFS_PREFIXES = (
    "/etc/udev/rules.d/",
    "/etc/modprobe.d/",
    "/etc/dracut.conf.d/",
    "/etc/initramfs-tools/",
)
UNIT_NAME_RE = re.compile(r"^/etc/systemd/system/[^/]+\.(service|socket|timer|path)$")
DROPIN_FILE_RE = re.compile(r"^/etc/systemd/(?:system/[^/]+\.d|logind\.conf\.d)/[^/]+$")
_INITRAMFS_BUILDERS = (
    ("update-initramfs", ("update-initramfs", "-u", "-k", "all"), "initramfs rebuild failed"),
    ("dracut", ("dracut", "--regenerate-all", "--force"), "dracut initramfs rebuild failed"),
)
_PKG_INSTALL_PREFIX: dict[str, tuple[str, ...]] = {
    "apt": (
        "env", "DEBIAN_FRONTEND=noninteractive", "apt-get", "install", "-y",
        "-o", "Dpkg::Options::=--force-confdef", "-o", "Dpkg::Options::=--force-confold",
    ),
    "dnf": ("dnf", "install", "-y"),
    "pacman": ("pacman", "-S", "--noconfirm", "--needed"),
    "zypper": ("zypper", "--non-interactive", "install"),
}


@dataclass
class _SystemTriggers:
    units: list[str] = field(default_factory=list)
    timers: list[str] = field(default_factory=list)
    disable_units: list[str] = field(default_factory=list)
    dropin_dirs: set[str] = field(default_factory=set)
    sysctl_files: list[str] = field(default_factory=list)
    prune_polkit: list[str] = field(default_factory=list)
    prune_other: list[str] = field(default_factory=list)
    systemd_reload: bool = False
    logind_conf: bool = False
    udev: bool = False
    modprobe: bool = False
    initramfs: bool = False
    keyd: bool = False
    logid: bool = False
    nm_conf: bool = False
    sshd_activate: bool = False
    sshd_retire: bool = False
    oc_keepalive_build: bool = False
    oc_keepalive_prune: bool = False
    check_distro_openconnect: bool = False


def _sys_checked(ctx: ReconcileContext, cmd: list[str], label: str, issues: list[str]) -> bool:
    return run_checked(ctx, cmd, f"{label} failed", issues, warn_prefix="system-files")


def _classify_system_path(
    tr: _SystemTriggers,
    dst: str,
    *,
    is_prune: bool,
    content: bytes = b"",
    has_desired_sshd: bool = False,
    test_root_prefix: str = "",
) -> None:
    logical = dst.removeprefix(test_root_prefix) if (is_prune and test_root_prefix) else dst
    if logical.startswith("/etc/systemd/"):
        tr.systemd_reload = True
    if dst.startswith("/etc/systemd/logind.conf.d/"):
        tr.logind_conf = True
    if logical.startswith("/etc/NetworkManager/conf.d/"):
        tr.nm_conf = True
    if dst.startswith("/etc/udev/rules.d/"):
        tr.udev = True
    if dst.startswith("/etc/modprobe.d/"):
        tr.modprobe = True
    if dst.startswith(INITRAMFS_PREFIXES):
        tr.initramfs = True
    if dst.startswith("/etc/keyd/"):
        tr.keyd = True
    if dst in ("/etc/logid.cfg", "/etc/systemd/system/logid.service") or dst.startswith("/etc/systemd/system/logid.service.d/"):
        tr.logid = True

    if logical.startswith(("/etc/ssh/sshd_config.d/", "/etc/systemd/system/ssh.socket.d/")):
        if not is_prune or has_desired_sshd:
            tr.sshd_activate = True
        else:
            tr.sshd_retire = True
    if logical == "/usr/share/dotfiles/openconnect-keepalive.c":
        if is_prune:
            tr.oc_keepalive_prune = True
        else:
            tr.oc_keepalive_build = True

    if is_prune:
        (tr.prune_polkit if logical.startswith(("/usr/share/polkit-1/rules.d/", "/etc/polkit-1/rules.d/")) else tr.prune_other).append(dst)
        if UNIT_NAME_RE.match(logical):
            tr.disable_units.append(Path(dst).name)
        if DROPIN_FILE_RE.match(dst):
            tr.dropin_dirs.add(str(Path(dst).parent))
        return

    if UNIT_NAME_RE.match(dst) and "@." not in Path(dst).name and b"[Install]" in content:
        tr.units.append(Path(dst).name)
        if dst.endswith(".timer"):
            tr.timers.append(Path(dst).name)
    if dst.startswith("/etc/sysctl.d/") and dst.endswith(".conf"):
        tr.sysctl_files.append(dst)
    if dst == "/usr/bin/openconnect":
        tr.check_distro_openconnect = True


def _template_instances(ctx: ReconcileContext, systemctl: str, template: str) -> dict[str, set[str]]:
    """Collect running instances and their independent persistent/runtime enablement scopes."""
    prefix, suffix = template.split("@", 1)
    instances: dict[str, set[str]] = {}

    def matches(unit: str) -> bool:
        return unit != template and unit.startswith(prefix + "@") and unit.endswith(suffix)

    # Pattern/state-filtered listings can return rc=1 for zero matches. Query
    # the full tables so an actual enumeration failure always blocks pruning.
    for command in ("list-units", "list-unit-files"):
        result = run_cmd([systemctl, command, "--no-legend", "--no-pager", "--plain", "--full"], env=ctx.env)
        if result.returncode:
            raise OSError(f"cannot enumerate {template} via {command}: {cmd_err(result)}")
        for line in result.stdout.splitlines():
            fields = line.split()
            if not fields or not matches(fields[0]):
                continue
            unit = fields[0]
            if command == "list-units":
                if len(fields) < 3:
                    raise OSError(f"missing active state for {unit}")
                if fields[2] in ("active", "activating", "reloading", "deactivating", "refreshing"):
                    instances.setdefault(unit, set())
            elif len(fields) < 2:
                raise OSError(f"missing enablement state for {unit}")
            elif fields[1] in ("enabled", "enabled-runtime"):
                instances.setdefault(unit, set()).add(fields[1])

    # list-unit-files can show only the indirect template, not inactive
    # instances enabled through target dependency links. Check both scopes.
    policy = ctx.config.get("system_policy") or {}
    root = Path(policy.get("test_root_prefix") or "/")
    for scope in ("etc", "run"):
        state = "enabled" if scope == "etc" else "enabled-runtime"
        base = root / scope / "systemd/system"
        try:
            entries = list(base.iterdir())
        except FileNotFoundError:
            continue
        for entry in entries:
            mode = entry.lstat().st_mode
            if stat.S_ISLNK(mode) and matches(entry.name) and entry.readlink() != Path("/dev/null"):
                instances.setdefault(entry.name, set()).add(state)
            elif stat.S_ISDIR(mode) and entry.name.endswith((".wants", ".requires", ".upholds")):
                for link in entry.iterdir():
                    if matches(link.name) and stat.S_ISLNK(link.lstat().st_mode) and link.readlink() != Path("/dev/null"):
                        instances.setdefault(link.name, set()).add(state)
    return instances


def _stopped_state(ctx: ReconcileContext, systemctl: str, unit: str) -> str:
    result = run_cmd([systemctl, "show", "-p", "ActiveState", "-p", "MainPID", unit], env=ctx.env)
    props = result.stdout.splitlines()
    states = [line.removeprefix("ActiveState=") for line in props if line.startswith("ActiveState=")]
    pids = [line for line in props if line.startswith("MainPID=")]
    if result.returncode or len(states) != 1 or ((unit.endswith(".service") or pids) and pids != ["MainPID=0"]):
        raise OSError(f"cannot verify exit of {unit}")
    return states[0]


def _retire_template(ctx: ReconcileContext, sudo: str, systemctl: str | None, template: str) -> None:
    if not systemctl:
        raise OSError(f"cannot retire {template} without systemctl")
    instances = _template_instances(ctx, systemctl, template)
    for unit in sorted(instances):
        result = run_cmd([sudo, "-n", "systemctl", "stop", unit], env=ctx.env)
        if result.returncode:
            raise OSError(f"systemctl stop {unit} failed: {cmd_err(result)}")
        state = _stopped_state(ctx, systemctl, unit)
        if state == "failed":
            # stop can leave a failed unit latched after EX_CONFIG. Reset only
            # this instance, and only after verifying that the process exited.
            result = run_cmd([sudo, "-n", "systemctl", "reset-failed", unit], env=ctx.env)
            if result.returncode:
                raise OSError(f"systemctl reset-failed {unit} failed: {cmd_err(result)}")
            state = _stopped_state(ctx, systemctl, unit)
        if state != "inactive":
            raise OSError(f"cannot verify exit of {unit}")
    for unit, scopes in sorted(instances.items()):
        for state, flags in (("enabled", []), ("enabled-runtime", ["--runtime"])):
            if state in scopes:
                result = run_cmd([sudo, "-n", "systemctl", "disable", *flags, unit], env=ctx.env)
                if result.returncode:
                    raise OSError(f"cannot disable {unit} ({state}): {cmd_err(result)}")
    # A successful disable alone does not prove that all enablement links disappeared.
    if _template_instances(ctx, systemctl, template):
        raise OSError(f"active or enabled instances remain for {template}")


def _persistently_enabled(ctx: ReconcileContext, systemctl: str, unit: str) -> bool:
    result = run_cmd([systemctl, "is-enabled", unit], env=ctx.env)
    return result.returncode == 0 and result.stdout.strip() == "enabled"


def _is_distro_openconnect(ctx: ReconcileContext) -> bool:
    dpkg = resolve_tool("dpkg-query", ctx.env, ctx.home)
    return bool(dpkg and run_cmd([dpkg, "-S", "/usr/bin/openconnect"], env=ctx.env).returncode == 0)


def _reload_keyd(ctx: ReconcileContext, sudo: str, systemctl: str, issues: list[str], *, log_inactive: bool = False) -> bool:
    keyd_bin = resolve_tool("keyd.rvaiya", ctx.env, ctx.home) or resolve_tool("keyd", ctx.env, ctx.home)
    if not keyd_bin:
        return False
    if run_cmd([systemctl, "is-active", "--quiet", "keyd.service"], env=ctx.env).returncode == 0:
        return _sys_checked(ctx, [sudo, "-n", Path(keyd_bin).name, "reload"], f"{Path(keyd_bin).name} reload", issues)
    if log_inactive:
        ctx.log("system-files: keyd is installed but inactive; run 'dotfiles hardware keymap on' to activate")
    return False


def _resolve_trusted_sshd(ctx: ReconcileContext, test_root_prefix: str) -> str | None:
    if test_root_prefix:
        return resolve_tool("sshd", ctx.env, ctx.home)
    return next((c for c in ("/usr/sbin/sshd", "/usr/bin/sshd", "/sbin/sshd") if Path(c).is_file() and os.access(c, os.X_OK)), None)


def _activate_sshd(
    ctx: ReconcileContext,
    sudo: str,
    systemctl: str,
    test_root_prefix: str,
    actions: list[str],
    issues: list[str],
) -> DomainOutcome | None:
    sshd_bin = _resolve_trusted_sshd(ctx, test_root_prefix)
    if not sshd_bin:
        return None
    r_test = run_cmd([sudo, "-n", sshd_bin, "-t"], env=ctx.env)
    if r_test.returncode != 0:
        return DomainOutcome("system", status="error", summary="sshd -t validation failed", actions=actions, issues=[*issues, cmd_err(r_test) or "sshd -t failed"])
    if not _sys_checked(ctx, [sudo, "-n", "systemctl", "daemon-reload"], "systemctl daemon-reload", issues):
        return None
    for sock_u, svc_u in (("ssh.socket", "ssh.service"), ("sshd.socket", "sshd.service")):
        if any(line.startswith(sock_u) for line in run_cmd([systemctl, "list-unit-files", sock_u], env=ctx.env).stdout.splitlines()):
            ok_sock = True
            if run_cmd([systemctl, "is-active", "--quiet", svc_u], env=ctx.env).returncode == 0:
                ok_sock = _sys_checked(ctx, [sudo, "-n", "systemctl", "stop", svc_u], f"systemctl stop {svc_u}", issues)
            if (
                ok_sock
                and _sys_checked(ctx, [sudo, "-n", "systemctl", "enable", "--now", sock_u], f"systemctl enable --now {sock_u}", issues)
                and _sys_checked(ctx, [sudo, "-n", "systemctl", "restart", sock_u], f"systemctl restart {sock_u}", issues)
            ):
                actions.append(f"reloaded {sock_u}")
            return None
    for svc_u in ("ssh.service", "sshd.service"):
        if any(line.startswith(svc_u) for line in run_cmd([systemctl, "list-unit-files", svc_u], env=ctx.env).stdout.splitlines()):
            if _sys_checked(ctx, [sudo, "-n", "systemctl", "enable", "--now", svc_u], f"systemctl enable --now {svc_u}", issues) and _sys_checked(
                ctx, [sudo, "-n", "systemctl", "reload-or-restart", svc_u], f"systemctl reload-or-restart {svc_u}", issues
            ):
                actions.append(f"reloaded {svc_u}")
            return None
    return None


def _reconcile_oc_keepalive(
    ctx: ReconcileContext,
    sudo: str,
    probe: Callable[[str], Path],
    build: bool,
    prune: bool,
    actions: list[str],
) -> DomainOutcome | None:
    if build:
        cc = resolve_tool("cc", ctx.env, ctx.home)
        if not cc:
            msg = "system-files: cc compiler not found; cannot build /usr/lib/dotfiles/libopenconnect-keepalive.so"
            ctx.warn(msg)
            return DomainOutcome("system", status="error", summary=msg, issues=[msg])
        fd, ka_tmp = tempfile.mkstemp(prefix="dotfiles-openconnect-keepalive.", suffix=".so")
        os.close(fd)
        try:
            r_cc = run_cmd([cc, "-O2", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", str(probe("/usr/share/dotfiles/openconnect-keepalive.c")), "-o", ka_tmp, "-ldl"], env=ctx.env)
            if r_cc.returncode != 0:
                return DomainOutcome("system", status="error", summary="failed to compile openconnect-keepalive.so", issues=[r_cc.stderr.strip()])
            r_inst = run_cmd([sudo, "-n", "install", "-D", "-T", "-o", "root", "-g", "root", "-m", "0644", ka_tmp, "/usr/lib/dotfiles/libopenconnect-keepalive.so"], env=ctx.env)
            if r_inst.returncode != 0:
                return DomainOutcome("system", status="error", summary="failed to install openconnect-keepalive.so", issues=[r_inst.stderr.strip()])
            actions.append("built /usr/lib/dotfiles/libopenconnect-keepalive.so")
            ctx.log("system-files: built /usr/lib/dotfiles/libopenconnect-keepalive.so")
        finally:
            with contextlib.suppress(OSError):
                os.unlink(ka_tmp)
    if prune and probe("/usr/lib/dotfiles/libopenconnect-keepalive.so").exists():
        run_cmd([sudo, "-n", "rm", "-f", "/usr/lib/dotfiles/libopenconnect-keepalive.so"], env=ctx.env)
        run_cmd([sudo, "-n", "rmdir", "--ignore-fail-on-non-empty", "/usr/lib/dotfiles"], env=ctx.env)
        actions.append("removed /usr/lib/dotfiles/libopenconnect-keepalive.so")
    return None


def _install_missing_packages(
    ctx: ReconcileContext,
    sudo: str,
    systemctl: str | None,
    missing_pkgs: list[tuple[str, dict[str, Any]]],
    actions: list[str],
    issues: list[str],
) -> None:
    pkg_mgr = next(
        (mgr for mgr, tool in (("apt", "apt-get"), ("dnf", "dnf"), ("pacman", "pacman"), ("zypper", "zypper")) if resolve_tool(tool, ctx.env, ctx.home)),
        "",
    )
    if pkg_mgr == "apt" and run_cmd([sudo, "-n", "env", "DEBIAN_FRONTEND=noninteractive", "apt-get", "update"], env=ctx.env).returncode != 0:
        ctx.warn("system-files: warning: apt-get update failed; trying package installs anyway")
    elif not pkg_mgr:
        ctx.warn("system-files: warning: unsupported package manager; install missing system_packages manually")
        return

    for pkg_id, spec in missing_pkgs:
        pkgs = [str(p) for p in (spec.get(pkg_mgr) or [])]
        unit_name = str(spec.get("enable_unit") or "")
        if not pkgs:
            ctx.warn(f"system-files: warning: no {pkg_mgr} mapping for '{pkg_id}'")
            continue
        if run_cmd([sudo, "-n", *_PKG_INSTALL_PREFIX[pkg_mgr], *pkgs], env=ctx.env).returncode == 0:
            actions.append(f"installed package {pkg_id}")
            ctx.log(f"system-files: installed system package '{pkg_id}'")
            if (
                unit_name
                and systemctl
                and _sys_checked(ctx, [sudo, "-n", "systemctl", "enable", "--now", unit_name], f"systemctl enable --now {unit_name}", issues)
                and unit_name == "keyd.service"
            ):
                _reload_keyd(ctx, sudo, systemctl, issues)
        else:
            msg = f"failed to install system package '{pkg_id}'"
            ctx.warn(f"system-files: warning: {msg}")
            issues.append(msg)


def is_prune_path_allowed(path: str, allowed_prefixes: list[str]) -> bool:
    if not path.startswith("/") or path == ".." or "/../" in path or path.endswith("/.."):
        return False
    return any(
        (path.startswith(prefix) and len(path) > len(prefix)) if prefix.endswith("/") else (path == prefix)
        for prefix in allowed_prefixes
    )


def _raise_walk_error(exc: OSError) -> None:
    raise exc


def _collect_desired_system_files(source_dir: Path, target: str, kind: str, bundles: list[str], private: Path | None):
    sys_root = source_dir / "system"
    roots = [sys_root / b for b in bundles]
    if private:
        for folder in ("bundles", "hosts"):
            if (private / folder).is_symlink():
                raise OSError("symlinked private system directory")
        roots.extend(private / "bundles" / b for b in bundles)
        if kind == "host":
            roots.append(private / "hosts" / target)
    by_dst = {}
    for root in roots:
        try:
            mode = root.lstat().st_mode
        except FileNotFoundError:
            continue
        if not stat.S_ISDIR(mode):
            raise OSError(f"expected directory at {root}")
        for dirpath, dirnames, filenames in os.walk(root, onerror=_raise_walk_error):
            dirnames[:] = sorted(d for d in dirnames if d != "__pycache__" and not (Path(dirpath) / d).is_symlink())
            for fname in sorted(filenames):
                if fname.endswith((".pyc", ".pyo")):
                    continue
                src = Path(dirpath) / fname
                mode = src.lstat().st_mode
                if stat.S_ISREG(mode):
                    by_dst[f"/{src.relative_to(root).as_posix()}"] = (src, 0o755 if mode & 0o100 else 0o644, src.read_bytes())
    return by_dst


def _parse_manifest(text: str) -> tuple[list[str], str, str, bool]:
    private = False
    entries: list[str] = []
    logind_sha = initramfs_sha = ""
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("# system-roots:"):
            private |= "private" in (part.strip() for part in line.partition(":")[2].split(","))
        elif line.startswith("# logind-sha256:"):
            logind_sha = line.removeprefix("# logind-sha256:").strip()
        elif line.startswith("# initramfs-sha256:"):
            initramfs_sha = line.removeprefix("# initramfs-sha256:").strip()
        elif line and not line.startswith("#"):
            entries.append(line)
    return entries, logind_sha, initramfs_sha, private


def _build_manifest_text(desired_paths: list[str], logind_sha: str | None, initramfs_sha: str | None, private: bool) -> str:
    lines = ["# Managed by dotfiles (chezmoi system/)", "# system-roots: public" + (",private" if private else "")]
    if logind_sha:
        lines.append(f"# logind-sha256: {logind_sha}")
    if initramfs_sha:
        lines.append(f"# initramfs-sha256: {initramfs_sha}")
    lines.extend(desired_paths)
    return "\n".join(lines) + "\n"


def _install_mesh_core(ctx: ReconcileContext, sudo: str, content: bytes) -> None:
    """Publish the validated snapshot without ever truncating the live binary."""
    def checked(*args: str) -> str:
        result = run_cmd([sudo, "-n", *args], env=ctx.env)
        if result.returncode:
            raise OSError(cmd_err(result) or f"{args[0]} failed")
        return result.stdout.strip()

    directory = str(Path(MESH_CORE).parent)
    checked("install", "-d", "-o", "root", "-g", "root", "-m", "0755", directory)
    stage = checked("mktemp", f"{directory}/.easytier-core.tmp.XXXXXX")
    if not re.fullmatch(re.escape(directory) + r"/\.easytier-core\.tmp\.[a-zA-Z0-9_]+", stage):
        raise OSError("invalid EasyTier staging path")
    try:
        # Never ask root to reopen the mutable Fetch symlink after validation,
        # and avoid /proc/<pid>/fd/<n> because uutils coreutils `install -T`
        # rejects unlinked fd symlinks when overwriting an existing mktemp target.
        with tempfile.TemporaryDirectory(prefix="dotfiles-mesh-stage-") as stage_dir:
            os.chmod(stage_dir, 0o700)
            source = os.path.join(stage_dir, "easytier-core")
            fd = os.open(source, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, "wb") as snapshot:
                snapshot.write(content)
            checked("install", "-o", "root", "-g", "root", "-m", "0755", "-T", source, stage)
        checked("mv", "-fT", stage, MESH_CORE)
    except BaseException:
        run_cmd([sudo, "-n", "rm", "-f", stage], env=ctx.env)
        raise


def _managed_file(path: Path, mode: int, test_root_prefix: str) -> bool:
    try:
        meta = path.lstat()
    except OSError:
        return False
    return (stat.S_ISREG(meta.st_mode) and stat.S_IMODE(meta.st_mode) == mode
            and (bool(test_root_prefix) or meta.st_uid == meta.st_gid == 0))


def _publish_manifest(ctx: ReconcileContext, sudo: str, manifest_path: str, content: str) -> bool:
    manifest_dir = str(Path(manifest_path).parent)
    fd, tmp_local = tempfile.mkstemp(prefix="dotfiles-manifest-")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(content)
        if run_cmd([sudo, "-n", "install", "-d", "-o", "root", "-g", "root", "-m", "0755", manifest_dir], env=ctx.env).returncode != 0:
            return False
        r_tmp = run_cmd([sudo, "-n", "mktemp", f"{manifest_dir}/.managed-system-files.tmp.XXXXXX"], env=ctx.env)
        if r_tmp.returncode != 0 or not r_tmp.stdout.strip():
            return False
        stage = r_tmp.stdout.strip()
        if (
            run_cmd([sudo, "-n", "install", "-o", "root", "-g", "root", "-m", "0644", tmp_local, stage], env=ctx.env).returncode == 0
            and run_cmd([sudo, "-n", "mv", "-fT", stage, manifest_path], env=ctx.env).returncode == 0
        ):
            return True
        run_cmd([sudo, "-n", "rm", "-f", stage], env=ctx.env)
        return False
    finally:
        with contextlib.suppress(OSError):
            os.unlink(tmp_local)


def reconcile_system(ctx: ReconcileContext) -> DomainOutcome:
    """Reconcile system/ files, manifest-driven pruning, system_packages, and reloads."""
    if ctx.config.get("manage_system") is not True:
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

    manifest_file = Path(manifest_path)
    try:
        try:
            cur_text = manifest_file.read_text(encoding="utf-8")
            published_manifest_text = cur_text if manifest_file.stat().st_mode & 0o777 == 0o644 else None
        except FileNotFoundError:
            cur_text, published_manifest_text = "", None
        manifest_entries, cur_logind_sha, cur_initramfs_sha, recorded = _parse_manifest(cur_text)
        state = attachment(ctx, recorded)
    except (OSError, ValueError) as exc:
        return DomainOutcome("system", status="error", summary=str(exc), issues=[str(exc)])
    private = state != "unattached"
    try:
        root = ctx.private / "system"
        if private and (state == "offline" or root.is_symlink() or not root.is_dir()):
            raise OSError("private system/ unavailable")
        if private:
            legacy_machines = root / "machines"
            if legacy_machines.exists() or legacy_machines.is_symlink():
                msg = (
                    "system-files: legacy private system/machines/ directory detected; "
                    "rename to system/hosts/ before syncing to prevent pruning"
                )
                ctx.warn(msg)
                return DomainOutcome(
                    "system",
                    status="error",
                    summary=msg,
                    reason="legacy_system_layout",
                    retry_hint="Run `git -C ~/.local/share/dotfiles-private mv system/machines system/hosts` and retry `dotfiles sync`",
                    issues=[msg],
                )
            list(root.iterdir())
        public = source_dir / "system"
        if public.is_symlink():
            raise OSError("symlinked system directory")
        empty = not list(public.iterdir())
        by_dst = _collect_desired_system_files(source_dir, ctx.target, ctx.kind, ctx.bundles, root if private else None)
    except OSError as exc:
        msg = f"system-files: source scan failed ({exc}); refusing to reconcile or prune"
        ctx.warn(msg)
        if private:
            return DomainOutcome("system", "deferred", msg, "private_system_unavailable", "Restore private system/ and run dotfiles sync")
        return DomainOutcome("system", status="error", summary=msg, reason="source_unavailable", issues=[msg])
    mesh_pending = False
    if ctx.has_bundle("mesh"):
        core = ctx.home / ".local/opt/dotfiles/easytier/current/easytier-core"
        try:
            fd = os.open(core, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as stream:
                mode = os.fstat(fd).st_mode
                if not stat.S_ISREG(mode) or not mode & 0o111 or not os.access(core, os.X_OK):
                    raise OSError("expected a regular executable")
                by_dst[MESH_CORE] = (core, 0o755, stream.read())
        except FileNotFoundError:
            mesh_pending = True
        except OSError as exc:
            msg = f"system-files: invalid EasyTier binary ({exc})"
            return DomainOutcome("system", status="error", summary=msg, issues=[msg])

    # A temporarily missing Fetch payload must not retire an already installed daemon.
    desired = set(by_dst)
    if mesh_pending and MESH_CORE in manifest_entries:
        desired.add(MESH_CORE)
    desired_paths = sorted(desired)

    def _prefix_digest(prefixes: str | tuple[str, ...]) -> str:
        parts = [f"{dst}={sha256_bytes(by_dst[dst][2])}" for dst in sorted(by_dst) if dst.startswith(prefixes)]
        return sha256_bytes(",".join(parts).encode("utf-8")) if parts else ""

    expected_logind_sha = _prefix_digest("/etc/systemd/logind.conf.d/")
    expected_initramfs_sha = _prefix_digest(INITRAMFS_PREFIXES)
    expected_manifest = _build_manifest_text(desired_paths, expected_logind_sha, expected_initramfs_sha, private)
    manifest_needs_write = published_manifest_text != expected_manifest

    if manifest_entries and empty:
        msg = f"system-files: {source_dir / 'system'} is empty while manifest has {len(manifest_entries)} entry(ies); refusing to prune"
        ctx.warn(msg)
        return DomainOutcome("system", status="error", summary=msg, reason="source_empty", issues=[msg])

    tr = _SystemTriggers(
        systemd_reload=cur_logind_sha == "pending",
        logind_conf=cur_logind_sha != expected_logind_sha,
        initramfs=cur_initramfs_sha != expected_initramfs_sha,
    )
    has_desired_sshd = (
        "/etc/ssh/sshd_config.d/10-dotfiles-loopback.conf" in by_dst
        or "/etc/systemd/system/ssh.socket.d/zz-dotfiles-loopback.conf" in by_dst
    )

    def _probe(path: str) -> Path:
        return Path(f"{test_root_prefix}{path}") if (test_root_prefix and not path.startswith(test_root_prefix)) else Path(path)

    files_to_install: list[tuple[Path, str, int]] = []
    for dst in sorted(by_dst):
        src, expected_mode, content = by_dst[dst]
        probe = _probe(dst)
        matches = False
        if _managed_file(probe, expected_mode, test_root_prefix):
            with contextlib.suppress(OSError):
                matches = probe.read_bytes() == content
        if not matches:
            files_to_install.append((src, dst, expected_mode))
            _classify_system_path(tr, dst, is_prune=False, content=content, has_desired_sshd=has_desired_sshd)

    if "/usr/share/dotfiles/openconnect-keepalive.c" in by_dst:
        so_probe, src_probe = _probe("/usr/lib/dotfiles/libopenconnect-keepalive.so"), _probe("/usr/share/dotfiles/openconnect-keepalive.c")
        if not _managed_file(so_probe, 0o644, test_root_prefix) or (src_probe.exists() and so_probe.stat().st_mtime < src_probe.stat().st_mtime):
            tr.oc_keepalive_build = True

    prune_candidates = [old for old in manifest_entries if old not in desired] + [
        str(item.get("path") or "")
        for item in superseded
        if isinstance(item, dict)
        and item.get("path")
        and str(item["path"]) not in desired
        and (not item.get("replaced_by") or str(item["replaced_by"]) in by_dst)
    ]
    prune_files = sorted(
        {
            old
            for old in prune_candidates
            if is_prune_path_allowed(old, allowed_prefixes)
            and ((p := _probe(old)).exists() or p.is_symlink())
            and not (p.is_dir() and not p.is_symlink())
        }
    )
    # A loaded template may outlive a manually deleted unit file.
    templates_to_retire = {
        Path(old).name for old in prune_candidates
        if is_prune_path_allowed(old, allowed_prefixes) and UNIT_NAME_RE.match(old.removeprefix(test_root_prefix))
        and "@." in Path(old).name
    }
    for old in prune_files:
        _classify_system_path(tr, old, is_prune=True, has_desired_sshd=has_desired_sshd, test_root_prefix=test_root_prefix)
    if tr.logind_conf or tr.initramfs:
        manifest_needs_write = True

    selection = ctx.config.get("selection") or {}
    sys_pkgs_catalog = ctx.config.get("system_packages") or {}
    pkg_ids = selection.get("system_packages") or []
    replacements = {pid: spec["apt"][0] for pid in pkg_ids if (spec := sys_pkgs_catalog.get(pid)) and spec.get("replaces_download")}
    installed: set[str] = set()
    if replacements and (dpkg := resolve_tool("dpkg-query", ctx.env, ctx.home)):
        query = run_cmd([dpkg, "-W", "-f=${Package}\\t${db:Status-Status}\\n", *replacements.values()], env=ctx.env)
        installed = {line.split("\t")[0] for line in query.stdout.splitlines() if line.endswith("\tinstalled")}

    missing_pkgs: list[tuple[str, dict[str, Any]]] = []
    for pkg_id in pkg_ids:
        spec = sys_pkgs_catalog.get(pkg_id) or {}
        if (pkg_id in replacements and replacements[pkg_id] not in installed) or not any(_probe(p).exists() for p in (spec.get("probe") or [])):
            missing_pkgs.append((str(pkg_id), spec))
            if pkg_id == "openssh-server" and has_desired_sshd:
                tr.sshd_activate = True

    systemctl = resolve_tool("systemctl", ctx.env, ctx.home)
    mesh_unit = ctx.has_bundle("mesh") and MESH_TEMPLATE in by_dst
    mesh_instance = None
    if mesh_unit and systemctl:
        mesh_instance = f"dotfiles-mesh@{pwd.getpwuid(os.getuid()).pw_name}.service"
        if any(dst == MESH_TEMPLATE for _, dst, _ in files_to_install) or not _persistently_enabled(ctx, systemctl, mesh_instance):
            tr.units.append(mesh_instance)

    def _completed(actions: list[str]) -> DomainOutcome:
        if mesh_pending:
            return DomainOutcome("system", status="deferred", summary="EasyTier binary pending", reason="mesh_binary_pending",
                                 retry_hint="Run dotfiles sync after fetch completes", actions=actions)
        if mesh_unit and not systemctl:
            return DomainOutcome("system", "deferred", "systemctl unavailable", "systemctl_missing",
                                 "Run dotfiles sync on a systemd host", actions=actions)
        return DomainOutcome("system", status="ok", summary=", ".join(actions) if actions else "up to date", actions=actions)

    if not (files_to_install or prune_files or missing_pkgs or manifest_needs_write or tr.oc_keepalive_build or tr.oc_keepalive_prune or tr.initramfs or tr.units):
        return _completed([])

    skip_env = ctx.no_sudo or ctx.env.get("DOTFILES_SKIP_SYSTEM") == "1"
    sudo = resolve_tool("sudo", ctx.env, ctx.home)
    sudo_ok = bool(not skip_env and sudo and run_cmd([sudo, "-n", "true"], env=ctx.env, timeout=5).returncode == 0)

    if ctx.dry_run or not sudo_ok:
        pending_desc = [
            *(f"install {dst}" for _, dst, _ in files_to_install),
            *(f"remove {old}" for old in prune_files),
            *(f"enable {unit}" for unit in tr.units if "@" in unit),
            *(["await EasyTier binary from Fetch"] if mesh_pending else []),
            *(f"package {pkg_id}" for pkg_id, _ in missing_pkgs),
            *(["build /usr/lib/dotfiles/libopenconnect-keepalive.so"] if tr.oc_keepalive_build else []),
            *(["remove /usr/lib/dotfiles/libopenconnect-keepalive.so"] if tr.oc_keepalive_prune else []),
            *(["rebuild initramfs"] if tr.initramfs and not (ctx.no_initramfs or ctx.env.get("DOTFILES_SKIP_INITRAMFS") == "1") else []),
            *([f"manifest {manifest_path}"] if manifest_needs_write else []),
        ]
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

    def _err(summary: str, err_issues: list[str], *, include_actions: bool = True) -> DomainOutcome:
        return DomainOutcome("system", status="error", summary=summary, actions=actions if include_actions else [], issues=err_issues)

    if tr.check_distro_openconnect and _is_distro_openconnect(ctx):
        msg = "system-files: refusing to overwrite distro-owned /usr/bin/openconnect"
        ctx.warn(msg)
        return _err(msg, [msg], include_actions=False)

    pre_initramfs_sha = (
        (cur_initramfs_sha if cur_initramfs_sha and cur_initramfs_sha != expected_initramfs_sha else "pending")
        if tr.initramfs
        else expected_initramfs_sha
    )
    pending_logind = "pending" if tr.logind_conf else (cur_logind_sha or None)

    def _sync_manifest(paths: list[str], logind_sha: str | None, initramfs_sha: str | None) -> tuple[bool, bool]:
        nonlocal published_manifest_text
        text = _build_manifest_text(paths, logind_sha, initramfs_sha, private)
        if published_manifest_text == text:
            return True, False
        if not _publish_manifest(ctx, sudo, manifest_path, text):
            return False, False
        published_manifest_text = text
        return True, True

    installed_paths: set[str] = set()
    pruned_paths: set[str] = set()

    def _flush_partial_manifest(*, only_if_installed: bool = False) -> None:
        if not only_if_installed or installed_paths:
            _sync_manifest(sorted((set(manifest_entries) - pruned_paths) | installed_paths), pending_logind, pre_initramfs_sha or None)

    # Pre-mutation manifest write: persist `pending` before modifying logind or initramfs files.
    if (tr.logind_conf or (tr.initramfs and cur_initramfs_sha == expected_initramfs_sha)) and not _sync_manifest(
        sorted(set(manifest_entries)), pending_logind, pre_initramfs_sha or None
    )[0]:
        return _err("failed to write pre-mutation pending manifest", ["manifest publish failed"], include_actions=False)

    for src, dst, mode in files_to_install:
        try:
            if dst == MESH_CORE:
                _install_mesh_core(ctx, sudo, by_dst[dst][2])
            else:
                r = run_cmd([sudo, "-n", "install", "-D", "-T", "-o", "root", "-g", "root", "-m", f"{mode:o}", str(src), dst], env=ctx.env)
                if r.returncode != 0:
                    raise OSError(cmd_err(r))
        except OSError as exc:
            msg = f"system-files: failed to install {dst}: {exc}"
            ctx.warn(msg)
            _flush_partial_manifest(only_if_installed=True)
            return _err(msg, [msg])
        installed_paths.add(dst)
        actions.append(f"installed {dst}")
        ctx.log(f"system-files: installed {dst}")

    # Keep the entire control plane and its ownership records on teardown failure.
    for template in sorted(templates_to_retire):
        try:
            _retire_template(ctx, sudo, systemctl, template)
        except OSError as exc:
            _flush_partial_manifest(only_if_installed=True)
            return _err(f"refusing to prune {template}", [str(exc)])
        tr.systemd_reload = True

    for old in tr.prune_polkit:
        if (p_pol := _probe(old)).exists() or p_pol.is_symlink():
            r = run_cmd([sudo, "-n", "rm", "-f", old], env=ctx.env)
            if r.returncode != 0:
                _flush_partial_manifest()
                return _err(f"failed to remove {old}", [cmd_err(r)])
            pruned_paths.add(old)
            actions.append(f"removed {old}")
            ctx.log(f"system-files: removed {old}")

    failed_disable_units: set[str] = set()
    for unit in tr.disable_units:
        if "@." in unit:
            continue
        if not systemctl:
            msg = f"systemctl not found; refusing to unlink {unit} without disabling it"
            ctx.warn(f"system-files: {msg}")
            issues.append(msg)
            failed_disable_units.add(unit)
        elif not _sys_checked(ctx, [sudo, "-n", "systemctl", "disable", "--now", unit], f"systemctl disable --now {unit}", issues):
            failed_disable_units.add(unit)

    skipped_prune_paths: set[str] = set()
    for old in tr.prune_other:
        p_old = _probe(old)
        if not (p_old.exists() or p_old.is_symlink()):
            continue
        if UNIT_NAME_RE.match(old.removeprefix(test_root_prefix)) and Path(old).name in failed_disable_units:
            ctx.warn(f"system-files: skipping unlink of {old} because systemctl disable --now failed")
            skipped_prune_paths.add(old)
            continue
        if old == "/usr/bin/openconnect":
            if _is_distro_openconnect(ctx):
                ctx.warn("system-files: skipping prune of distro-owned /usr/bin/openconnect")
                continue
            prune_markers = policy.get("prune_markers") or {}
            expected_marker = prune_markers.get(old) if isinstance(prune_markers, dict) else None
            marker_ok = False
            with contextlib.suppress(OSError):
                marker_ok = (
                    isinstance(expected_marker, str) and bool(expected_marker.strip())
                    and expected_marker in p_old.read_text(encoding="utf-8", errors="replace")
                )
            if not marker_ok:
                ctx.warn("system-files: skipping prune of unmanaged /usr/bin/openconnect")
                continue
        r = run_cmd([sudo, "-n", "rm", "-f", old], env=ctx.env)
        if r.returncode != 0:
            _flush_partial_manifest()
            return _err(f"failed to remove {old}", [cmd_err(r)])
        pruned_paths.add(old)
        actions.append(f"removed {old}")
        ctx.log(f"system-files: removed {old}")

    for ddir in sorted(tr.dropin_dirs):
        if _probe(ddir).is_dir():
            run_cmd([sudo, "-n", "rmdir", "--ignore-fail-on-non-empty", ddir], env=ctx.env)

    manifest_paths = sorted(set(desired_paths) | skipped_prune_paths)
    if (tr.logind_conf or installed_paths or pruned_paths or skipped_prune_paths) and not _sync_manifest(
        manifest_paths, pending_logind, pre_initramfs_sha or None
    )[0]:
        return _err("failed to write pre-activation manifest", ["manifest publish failed"])

    if oc_err := _reconcile_oc_keepalive(ctx, sudo, _probe, tr.oc_keepalive_build, tr.oc_keepalive_prune, actions):
        return oc_err

    if tr.systemd_reload and systemctl:
        r = run_cmd([sudo, "-n", "systemctl", "daemon-reload"], env=ctx.env)
        if r.returncode != 0:
            return _err("systemctl daemon-reload failed", [r.stderr.strip()], include_actions=False)

    if tr.logind_conf and systemctl and run_cmd([systemctl, "is-active", "--quiet", "systemd-logind.service"], env=ctx.env).returncode == 0:
        if run_cmd([sudo, "-n", "systemctl", "kill", "--kill-who=main", "-s", "HUP", "systemd-logind.service"], env=ctx.env).returncode != 0:
            msg = "system-files: failed to reload systemd-logind configuration"
            ctx.warn(msg)
            return _err(msg, [msg], include_actions=False)
        actions.append("reloaded systemd-logind")
        ctx.log("system-files: reloaded systemd-logind configuration")

    ok_pi, wrote_pi = _sync_manifest(manifest_paths, expected_logind_sha or None, pre_initramfs_sha or None)
    if not ok_pi:
        return _err(f"failed to update {manifest_path}", ["manifest update failed"])
    if wrote_pi and not tr.initramfs:
        actions.append(f"updated {manifest_path}")
        ctx.log(f"system-files: updated {manifest_path}")

    if systemctl:
        for unit in tr.units:
            enabled = _sys_checked(ctx, [sudo, "-n", "systemctl", "enable", unit], f"systemctl enable {unit}", issues)
            if enabled and unit == mesh_instance and not _persistently_enabled(ctx, systemctl, unit):
                issues.append(f"systemctl enable {unit} did not establish persistent enablement")
        for timer in tr.timers:
            _sys_checked(ctx, [sudo, "-n", "systemctl", "start", timer], f"systemctl start {timer}", issues)
    for sf in tr.sysctl_files:
        if _sys_checked(ctx, [sudo, "-n", "sysctl", "-p", sf], f"sysctl -p {sf}", issues):
            actions.append(f"applied sysctl {sf}")
    if (
        tr.nm_conf
        and systemctl
        and resolve_tool("nmcli", ctx.env, ctx.home)
        and run_cmd([systemctl, "is-active", "--quiet", "NetworkManager.service"], env=ctx.env).returncode == 0
        and _sys_checked(ctx, [sudo, "-n", "nmcli", "general", "reload", "conf"], "nmcli general reload conf", issues)
    ):
        actions.append("reloaded NetworkManager")
    if tr.udev and _sys_checked(ctx, [sudo, "-n", "udevadm", "control", "--reload"], "udevadm control --reload", issues):
        actions.append("reloaded udev rules")
    if tr.modprobe:
        ctx.log("system-files: module options take effect when the module next loads")
    if missing_pkgs:
        _install_missing_packages(ctx, sudo, systemctl, missing_pkgs, actions, issues)
    if tr.keyd and systemctl and _reload_keyd(ctx, sudo, systemctl, issues, log_inactive=True):
        actions.append("reloaded keyd")
    if (
        tr.logid
        and systemctl
        and run_cmd([systemctl, "is-active", "--quiet", "logid.service"], env=ctx.env).returncode == 0
        and _sys_checked(ctx, [sudo, "-n", "systemctl", "restart", "logid.service"], "systemctl restart logid.service", issues)
    ):
        actions.append("restarted logid")

    if tr.sshd_retire and systemctl and _sys_checked(ctx, [sudo, "-n", "systemctl", "daemon-reload"], "systemctl daemon-reload", issues):
        retire_ok = True
        for u in ("ssh.socket", "sshd.socket", "ssh.service", "sshd.service"):
            if (
                run_cmd([systemctl, "is-active", "--quiet", u], env=ctx.env).returncode == 0
                or run_cmd([systemctl, "is-enabled", "--quiet", u], env=ctx.env).returncode == 0
            ) and not _sys_checked(ctx, [sudo, "-n", "systemctl", "disable", "--now", u], f"systemctl disable --now {u}", issues):
                retire_ok = False
        if retire_ok:
            actions.append("disabled retired ssh listener")

    if tr.sshd_activate and systemctl and (sshd_err := _activate_sshd(ctx, sudo, systemctl, test_root_prefix, actions, issues)):
        return sshd_err

    initramfs_deferred: tuple[str, str, str] | None = None
    if tr.initramfs:
        if ctx.no_initramfs or ctx.env.get("DOTFILES_SKIP_INITRAMFS") == "1":
            ctx.warn("system-files: skipped initramfs rebuild (--no-initramfs); run 'sudo update-initramfs -u -k all' when ready")
            initramfs_deferred = ("initramfs_skipped", "initramfs rebuild skipped (--no-initramfs)", "Run `dotfiles sync` (without `--no-initramfs`) to rebuild initramfs")
        elif (builder := next((b for b in _INITRAMFS_BUILDERS if resolve_tool(b[0], ctx.env, ctx.home)), None)) is None:
            ctx.warn("system-files: warning: no initramfs tool (update-initramfs/dracut) found")
            initramfs_deferred = ("initramfs_tool_missing", "no initramfs tool (update-initramfs/dracut) found", "Rebuild initramfs manually or install update-initramfs/dracut and run `dotfiles sync`")
        else:
            tool_name, argv, err_summary = builder
            ctx.log(f"system-files: rebuilding initramfs via {' '.join(argv)}")
            r = run_cmd([sudo, "-n", *argv], env=ctx.env)
            if r.returncode != 0:
                return _err(err_summary, [*issues, cmd_err(r) or f"{tool_name} failed (exit {r.returncode})"])
            actions.append("rebuilt initramfs")
            ok_fin, wrote_fin = _sync_manifest(manifest_paths, expected_logind_sha or None, expected_initramfs_sha or None)
            if not ok_fin:
                return _err(f"failed to update {manifest_path}", [*issues, "manifest update failed"])
            if wrote_fin:
                actions.append(f"updated {manifest_path}")
                ctx.log(f"system-files: updated {manifest_path}")

    if issues:
        return _err(f"{len(issues)} system error(s)", issues)
    if initramfs_deferred is not None:
        reason, summary, hint = initramfs_deferred
        return DomainOutcome("system", status="deferred", summary=summary, reason=reason, retry_hint=hint, actions=actions)
    return _completed(actions)
