"""Shared paths, config loading, single-writer state ledger, and utilities."""

from __future__ import annotations

import contextlib
import errno
import fcntl
import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

STATE_SCHEMA_VERSION = 1
ALL_DOMAINS = (
    "secrets",
    "overlay",
    "system",  # Install replacements before toolchain prunes retired Fetch entries.
    "toolchain",
    "skills",
    "integrations",
    "user-services",
)


@dataclass
class DomainOutcome:
    """Normalized execution result for one reconcile domain."""

    domain: str
    status: str = "ok"  # ok | deferred | error | skipped
    summary: str = ""
    reason: str | None = None
    retry_hint: str | None = None
    actions: list[str] = field(default_factory=list)
    issues: list[str] = field(default_factory=list)
    state: dict[str, Any] | None = None

    def to_state_entry(self) -> dict[str, Any]:
        entry: dict[str, Any] = {"status": self.status, "summary": self.summary, "issues": list(self.issues)}
        if self.reason:
            entry["reason"] = self.reason
        if self.retry_hint:
            entry["retry_hint"] = self.retry_hint
        if self.state is not None:
            entry["state"] = self.state
        return entry


@dataclass
class ReconcileContext:
    """Immutable runtime context shared across all reconcile domains."""

    home: Path
    xdg_config: Path
    xdg_state: Path
    xdg_data: Path
    xdg_cache: Path
    env: dict[str, str]
    config: dict[str, Any]
    trigger: str
    dry_run: bool = False
    quiet: bool = False
    verbose: bool = False
    no_sudo: bool = False
    no_initramfs: bool = False
    no_externals: bool = False
    prune: bool = True
    tool: str | None = None
    tools: tuple[str, ...] = ()
    layers: set[str] = field(default_factory=set)

    @property
    def target(self) -> str:
        return str(self.config.get("target") or self.config.get("host") or self.config.get("profile") or "")

    @property
    def kind(self) -> str:
        raw = str(self.config.get("kind") or "")
        if raw in ("host", "profile"):
            return raw
        return "host" if self.config.get("host") else "profile"

    @property
    def bundles(self) -> list[str]:
        raw = self.config.get("bundles")
        return [str(b) for b in raw] if isinstance(raw, list) else []

    @property
    def trust(self) -> str:
        return effective_trust(self.config)

    @property
    def private(self) -> Path:
        return self.xdg_data / "dotfiles-private"

    def has_bundle(self, name: str) -> bool:
        return name in self.bundles

    @property
    def pixi_home(self) -> Path:
        return Path(self.env.get("PIXI_HOME") or (self.home / ".pixi"))

    @property
    def state_dir(self) -> Path:
        return self.xdg_state / "dotfiles"

    @property
    def state_path(self) -> Path:
        return self.state_dir / "reconcile-state.json"

    def log(self, msg: str) -> None:
        if not self.quiet:
            print(msg, flush=True)

    def warn(self, msg: str) -> None:
        if not self.quiet:
            print(msg, file=sys.stderr, flush=True)


def xdg_dir(env: dict[str, str], var: str, default_rel: str, home: Path) -> Path:
    val = (env.get(var) or "").strip()
    return Path(val) if val else home / default_rel


def build_env(base_env: dict[str, str] | None = None) -> dict[str, str]:
    """Build subprocess env with managed toolchain directories on PATH."""
    env = dict(os.environ if base_env is None else base_env)
    home = Path(env.get("HOME") or Path.home())
    pixi_home = Path(env.get("PIXI_HOME") or (home / ".pixi"))
    pnpm_home = Path(env.get("PNPM_HOME") or (xdg_dir(env, "XDG_DATA_HOME", ".local/share", home) / "pnpm"))
    extra = [
        str(home / ".local/opt/dotfiles/bin"),
        str(home / ".local/share/mise/shims"),
        str(pixi_home / "bin"),
        str(pnpm_home / "bin"),
        str(home / ".local/bin"),
    ]
    current = [p for p in env.get("PATH", "").split(os.pathsep) if p]
    prefix = [p for p in extra if p not in current]
    if prefix:
        env["PATH"] = os.pathsep.join(prefix + current)
    return env


def resolve_tool(name: str, env: dict[str, str], home: Path) -> str | None:
    """Resolve an executable from managed dirs first, then PATH."""
    pixi_home = Path(env.get("PIXI_HOME") or (home / ".pixi"))
    for cand in (
        home / ".local/opt/dotfiles/bin" / name,
        home / ".local/share/mise/shims" / name,
        pixi_home / "bin" / name,
        home / ".local/bin" / name,
    ):
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    return shutil.which(name, path=env.get("PATH"))


def resolve_engine(env: dict[str, str], home: Path) -> str | None:
    """Resolve the invoking dotfiles binary, honoring DOTFILES_ENGINE_BIN first."""
    cand = (env.get("DOTFILES_ENGINE_BIN") or "").strip()
    if cand and Path(cand).is_file() and os.access(cand, os.X_OK):
        return cand
    return resolve_tool("dotfiles", env, home)


class ConfigError(ValueError):
    """Raised when reconcile.json is missing, unreadable, or malformed."""


def effective_trust(data: dict[str, Any]) -> str:
    trust = data.get("trust", "public")
    if trust in ("public", "shared", "personal"):
        return trust
    raise ConfigError(f"invalid host trust {trust!r}")


def age_key(data: dict[str, Any], tier: str) -> dict[str, str]:
    keys = data.get("secrets") or {}
    personal = tier == "personal"
    if not isinstance(keys, dict):
        raise ConfigError("invalid secrets")
    key = (keys.get("personal") or {}) if personal else keys
    fields = ("ageIdentity", "bitwardenItem", "ageRecipient", "bitwardenField")
    if not isinstance(key, dict) or any(not isinstance(key.get(k, ""), str) for k in fields):
        raise ConfigError(f"invalid {tier} age key configuration")
    return {
        "ageIdentity": key.get("ageIdentity") or (".config/chezmoi/personal.key" if personal else ".config/chezmoi/key.txt"),
        "bitwardenItem": key.get("bitwardenItem") or ("chezmoi personal age identity" if personal else "chezmoi age identity"),
        "ageRecipient": (key.get("ageRecipient") or "").strip(),
        "bitwardenField": key.get("bitwardenField") or "",
    }


def validate_config(data: Any, path: Path) -> dict[str, Any]:
    if not isinstance(data, dict):
        raise ConfigError(f"{path}: expected JSON object")
    if type(data.get("schema_version")) is not int or data["schema_version"] != 3:
        raise ConfigError(f"{path}: unsupported or missing schema_version (expected 3)")
    target = data.get("target")
    if not isinstance(target, str) or not target.strip():
        raise ConfigError(f"{path}: missing non-empty 'target' field")
    kind = data.get("kind")
    if kind not in ("host", "profile"):
        raise ConfigError(f"{path}: invalid or missing kind {kind!r} (expected 'host' or 'profile')")
    host_val = data.get("host")
    profile_val = data.get("profile")
    if kind == "host":
        if not isinstance(host_val, str) or host_val != target:
            raise ConfigError(f"{path}: host target requires host == target ({target!r}), got {host_val!r}")
        if profile_val is not None and not isinstance(profile_val, str):
            raise ConfigError(f"{path}: invalid profile field {profile_val!r}")
    else:
        if host_val not in (None, ""):
            raise ConfigError(f"{path}: profile target must have empty host, got {host_val!r}")
        if profile_val is not None and (not isinstance(profile_val, str) or profile_val != target):
            raise ConfigError(f"{path}: profile target requires profile == target ({target!r}), got {profile_val!r}")
    for retired in ("sudo", "virtual", "hardware_providers"):
        if retired in data:
            raise ConfigError(f"{path}: retired field {retired!r} is not allowed in schema v3")
    for bf in ("manage_system", "mesh", "alma", "alma_always_on", "refresh_service", "overlay_attached"):
        if bf in data and type(data[bf]) is not bool:
            raise ConfigError(f"{path}: field {bf!r} must be a boolean, got {data[bf]!r}")
    if not isinstance(data.get("bundles"), list):
        raise ConfigError(f"{path}: missing list 'bundles' field")
    if any(not isinstance(name, str) or not name or "/" in name or name in (".", "..") for name in [target, *data["bundles"]]):
        raise ConfigError(f"{path}: invalid target or bundle name")
    trust = effective_trust(data)
    if kind == "profile" and trust != "public":
        raise ConfigError(f"{path}: profiles must use public trust")
    if "mesh-relay" in data["bundles"]:
        if kind != "host":
            raise ConfigError(f"{path}: mesh-relay requires a concrete host")
        if "mesh" in data["bundles"]:
            raise ConfigError(f"{path}: mesh and mesh-relay are mutually exclusive")
    selection = data.get("selection")
    if (
        ("mesh" in data["bundles"] or "mesh-relay" in data["bundles"])
        and isinstance(selection, dict)
        and isinstance(selection.get("downloads"), list)
        and "easytier" not in selection["downloads"]
    ):
        raise ConfigError(f"{path}: mesh and mesh-relay require easytier in selection.downloads")
    for bundle in ("alma", "mesh"):
        selected = bundle in data["bundles"]
        if bundle in data and data[bundle] is not selected:
            raise ConfigError(f"{path}: {bundle} flag ({data[bundle]!r}) disagrees with bundles ({selected!r})")
        if selected and (kind != "host" or trust != "personal" or data.get("manage_system") is not True):
            raise ConfigError(f"{path}: {bundle} requires a personal concrete host with manage_system=true")
    if data.get("alma_always_on") is True and "alma" not in data["bundles"]:
        raise ConfigError(f"{path}: alma_always_on requires the 'alma' bundle")
    shared, personal = (age_key(data, tier) for tier in ("shared", "personal"))
    if (data.get("secrets") or {}).get("personal") is not None and (
        Path(shared["ageIdentity"]) == Path(personal["ageIdentity"])
        or (shared["ageRecipient"] and shared["ageRecipient"] == personal["ageRecipient"])
    ):
        raise ConfigError("shared and personal require distinct age recipients and identities")
    return data


def load_config(xdg_config: Path, config_override: Path | None = None, *, required: bool = True) -> dict[str, Any]:
    path = config_override or (xdg_config / "dotfiles/reconcile.json")
    if not path.is_file():
        if required:
            raise ConfigError(f"reconcile manifest not found: {path}")
        return {}
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise ConfigError(f"cannot load {path}: {exc}") from exc
    return validate_config(data, path)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


_DIR_FSYNC_IGNORED_ERRNOS = frozenset(
    code
    for code in (errno.EINVAL, errno.EBADF, errno.EROFS, getattr(errno, "ENOTSUP", None), getattr(errno, "EOPNOTSUPP", None))
    if code is not None
)


def _fsync_dir(directory: Path) -> None:
    """Flush directory entry metadata after atomic rename when supported by the filesystem."""
    try:
        dir_fd = os.open(str(directory), os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
    except OSError as exc:
        if exc.errno in _DIR_FSYNC_IGNORED_ERRNOS:
            return
        raise
    try:
        os.fsync(dir_fd)
    except OSError as exc:
        if exc.errno not in _DIR_FSYNC_IGNORED_ERRNOS:
            raise
    finally:
        os.close(dir_fd)


def ensure_private_dir(directory: Path) -> None:
    """Create each missing directory privately; mkdir(parents=True) only sets the leaf mode."""
    for parent in reversed(directory.parents):
        if not parent.exists():
            parent.mkdir(mode=0o700, exist_ok=True)
    directory.mkdir(mode=0o700, exist_ok=True)


def atomic_write_text(path: Path, text: str, mode: int = 0o600) -> None:
    """Atomically write text to path, refusing symlinked parent dirs or directories."""
    if path.parent.is_symlink():
        raise OSError(f"refusing symlinked parent directory {path.parent}")
    if path.is_dir() and not path.is_symlink():
        raise OSError(f"refusing directory at {path}")
    if mode & 0o077 == 0:
        ensure_private_dir(path.parent)
    else:
        path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=str(path.parent), prefix=f".{path.name}.tmp.")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(text)
            fh.flush()
            os.fsync(fh.fileno())
            os.fchmod(fh.fileno(), mode)
        os.replace(tmp_name, path)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(tmp_name)
        raise
    _fsync_dir(path.parent)


def load_state(state_path: Path) -> dict[str, Any]:
    """Load reconcile-state.json or return an empty schema v1 skeleton."""
    if state_path.is_file() and not state_path.is_symlink():
        with contextlib.suppress(OSError, json.JSONDecodeError):
            raw = json.loads(state_path.read_text(encoding="utf-8"))
            if isinstance(raw, dict) and raw.get("schema_version") == STATE_SCHEMA_VERSION and isinstance(raw.get("domains"), dict):
                return raw
    return {"schema_version": STATE_SCHEMA_VERSION, "domains": {}}


def save_state(state_path: Path, state: dict[str, Any]) -> None:
    payload = {
        "schema_version": STATE_SCHEMA_VERSION,
        "updated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "domains": state.get("domains") or {},
    }
    atomic_write_text(state_path, json.dumps(payload, indent=2, sort_keys=True) + "\n", mode=0o600)


def error_item_record(
    item_issues: list[str],
    *,
    reason: str = "domain_failed",
    retry_hint: str = "Resolve the issue and run `dotfiles sync`",
    plural_noun: str = "",
) -> dict[str, Any]:
    suffix = f"{plural_noun} error(s)" if plural_noun else "error(s)"
    return {
        "status": "error",
        "summary": item_issues[0] if len(item_issues) == 1 else f"{len(item_issues)} {suffix}",
        "reason": reason,
        "retry_hint": retry_hint,
        "issues": list(item_issues),
    }


def merge_itemized_domain_entry(
    domain: str,
    previous_entry: dict[str, Any] | None,
    outcome: DomainOutcome,
    *,
    selected_items: set[str] | None = None,
    all_items: tuple[str, ...] = (),
    error_noun: str = "item",
    default_error_reason: str = "domain_failed",
    default_deferred_summary: str | None = None,
) -> dict[str, Any]:
    """Derive a persisted reconcile-state.json entry from merged per-item sub-states."""
    state = outcome.state if isinstance(outcome.state, dict) else {}
    items = state.get("items")
    if not isinstance(items, dict):
        return outcome.to_state_entry()

    ordered = [items[k] for k in all_items if isinstance(items.get(k), dict)] + [
        v for k, v in items.items() if k not in all_items and isinstance(v, dict)
    ]
    errors = [it for it in ordered if it.get("status") == "error"]
    deferred = [it for it in ordered if it.get("status") == "deferred"]
    if outcome.status == "error" and not errors:
        return outcome.to_state_entry()

    def _dedup_issues(recs: list[dict[str, Any]]) -> list[str]:
        return list(dict.fromkeys(iss for r in recs for iss in (r.get("issues") or []) if isinstance(iss, str)))

    if errors:
        first = errors[0]
        summary = str(first.get("summary") or f"{error_noun} failed") if len(errors) == 1 else f"{len(errors)} {error_noun} error(s)"
        return {
            "status": "error",
            "summary": summary,
            "reason": str(first.get("reason") or default_error_reason),
            "retry_hint": str(first.get("retry_hint") or "Resolve the issue and run `dotfiles sync`"),
            "issues": _dedup_issues([*errors, *deferred]),
            "state": state,
        }
    prev_status = str(previous_entry.get("status") or "") if isinstance(previous_entry, dict) else ""
    prev_items = (previous_entry.get("state") or {}).get("items") if isinstance(previous_entry, dict) else None
    prev_has_matching_item = isinstance(prev_items, dict) and any(
        isinstance(v, dict) and v.get("status") == prev_status for v in prev_items.values()
    )
    if selected_items is not None and isinstance(previous_entry, dict) and prev_status == "error" and not prev_has_matching_item:
        return {**previous_entry, "state": state}
    if deferred:
        first = deferred[0]
        entry: dict[str, Any] = {
            "status": "deferred",
            "summary": str(first.get("summary") or default_deferred_summary or f"{domain} deferred"),
            "issues": _dedup_issues(deferred),
            "state": state,
        }
        for key in ("reason", "retry_hint"):
            if first.get(key):
                entry[key] = str(first[key])
        return entry
    if selected_items is not None and isinstance(previous_entry, dict) and prev_status == "deferred" and not prev_has_matching_item:
        return {**previous_entry, "state": state}
    if ordered:
        return {"status": "ok", "summary": outcome.summary or "up to date", "issues": [], "state": state}
    return outcome.to_state_entry()


@contextlib.contextmanager
def node_lock(env: dict[str, str], nonblocking: bool = False, *, _tmp_base: Path | None = None):
    """Acquire a deterministic per-UID node-local mutex (safe on shared NFS $HOME)."""
    if _tmp_base is not None:
        tmp_base = _tmp_base
    elif override := (env.get("DOTFILES_RECONCILE_LOCK_BASE") or "").strip():
        tmp_base = Path(override)
        if not tmp_base.is_absolute():
            raise OSError(f"unsafe relative lock base {override!r}")
    else:
        tmp_base = Path("/tmp")
        if not (tmp_base.is_dir() and os.access(tmp_base, os.W_OK)):
            tmp_base = Path(tempfile.gettempdir())
    uid = os.getuid()
    lock_root = tmp_base / f"dotfiles-{uid}"
    if lock_root.is_symlink():
        raise OSError(f"refusing symlinked lock directory {lock_root}")
    with contextlib.suppress(FileExistsError):
        os.mkdir(lock_root, 0o700)
    dir_st = os.lstat(lock_root)
    if not stat.S_ISDIR(dir_st.st_mode) or dir_st.st_uid != uid:
        raise OSError(f"unsafe lock directory {lock_root}")
    dir_fd = os.open(str(lock_root), os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0))
    lock_fd = -1
    try:
        fd_st = os.fstat(dir_fd)
        if not stat.S_ISDIR(fd_st.st_mode) or fd_st.st_uid != uid:
            raise OSError(f"unsafe lock directory {lock_root}")
        os.fchmod(dir_fd, 0o700)
        open_flags = os.O_CREAT | os.O_RDWR | os.O_NONBLOCK | getattr(os, "O_NOFOLLOW", 0)
        lock_fd = os.open("reconcile.lock", open_flags, 0o600, dir_fd=dir_fd)
    finally:
        os.close(dir_fd)

    try:
        file_st = os.fstat(lock_fd)
        if not stat.S_ISREG(file_st.st_mode) or file_st.st_uid != uid or file_st.st_nlink != 1:
            raise OSError(f"unsafe lock file: {lock_root / 'reconcile.lock'}")
        os.fchmod(lock_fd, 0o600)
    except BaseException:
        os.close(lock_fd)
        raise

    fh = os.fdopen(lock_fd, "r+", encoding="utf-8")
    acquired = False
    try:
        try:
            fcntl.lockf(fh, fcntl.LOCK_EX | (fcntl.LOCK_NB if nonblocking else 0))
            acquired = True
        except BlockingIOError:
            acquired = False
        yield acquired
    finally:
        if acquired:
            with contextlib.suppress(OSError):
                fcntl.lockf(fh, fcntl.LOCK_UN)
        fh.close()


def run_cmd(
    cmd: list[str],
    env: dict[str, str],
    cwd: Path | None = None,
    capture: bool = True,
    timeout: float | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd,
        env=env,
        cwd=str(cwd) if cwd else None,
        stdin=subprocess.DEVNULL,
        text=True,
        capture_output=capture,
        timeout=timeout,
        check=False,
    )


def cmd_err(res: subprocess.CompletedProcess[str]) -> str:
    """Safely extract stripped stderr/stdout text even when capture=False (fields are None)."""
    return ((res.stderr or "") or (res.stdout or "")).strip()


def format_cmd_failure(prefix: str, res: subprocess.CompletedProcess[str]) -> str:
    """Format a subprocess failure consistently, handling capture=False safely."""
    detail = cmd_err(res)
    return f"{prefix}: {detail}" if detail else f"{prefix} (exit {res.returncode})"


def run_checked(
    ctx: ReconcileContext,
    cmd: list[str],
    label: str,
    issues: list[str],
    *,
    warn_prefix: str | None = "",
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    capture: bool = True,
    timeout: float | None = None,
) -> bool:
    """Run cmd; on failure append formatted error to issues (and warn unless warn_prefix is None)."""
    res = run_cmd(cmd, env=ctx.env if env is None else env, cwd=cwd, capture=capture, timeout=timeout)
    if res.returncode != 0:
        msg = format_cmd_failure(label, res)
        if warn_prefix is not None:
            ctx.warn(f"{warn_prefix}: {msg}" if warn_prefix else msg)
        issues.append(msg)
        return False
    return True
