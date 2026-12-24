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

CONFIG_SCHEMA_VERSION = 1
STATE_SCHEMA_VERSION = 1
ALL_DOMAINS = (
    "secrets",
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
    def machine(self) -> str:
        return str(self.config.get("machine") or "")

    @property
    def bundles(self) -> list[str]:
        raw = self.config.get("bundles")
        return [str(b) for b in raw] if isinstance(raw, list) else []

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


class ConfigError(ValueError):
    """Raised when reconcile.json is missing, unreadable, or malformed."""


def validate_config(data: Any, path: Path) -> dict[str, Any]:
    if not isinstance(data, dict):
        raise ConfigError(f"{path}: expected JSON object")
    if data.get("schema_version") != CONFIG_SCHEMA_VERSION:
        raise ConfigError(f"{path}: unsupported or missing schema_version (expected {CONFIG_SCHEMA_VERSION})")
    machine = data.get("machine")
    if not isinstance(machine, str) or not machine.strip():
        raise ConfigError(f"{path}: missing non-empty 'machine' field")
    if not isinstance(data.get("bundles"), list):
        raise ConfigError(f"{path}: missing list 'bundles' field")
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


def atomic_write_text(path: Path, text: str, mode: int = 0o600) -> None:
    """Atomically write text to path, refusing symlinked parent dirs or directories."""
    if path.parent.is_symlink():
        raise OSError(f"refusing symlinked parent directory {path.parent}")
    if path.is_dir() and not path.is_symlink():
        raise OSError(f"refusing directory at {path}")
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


def parse_legacy_user_units_state(path: Path) -> dict[str, Any] | None:
    """Migrate legacy ~/.local/state/dotfiles/user-units.state once."""
    if not path.is_file() or path.is_symlink():
        return None
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return None
    tunnels: list[str] = []
    vpns: list[str] = []
    digests: dict[str, str] = {}
    wg = alma = False
    for raw in lines:
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        if k == "tunnel" and v:
            tunnels.append(v)
        elif k == "vpn" and v:
            vpns.append(v)
        elif k == "wg" and v == "1":
            wg = True
        elif k == "alma" and v == "1":
            alma = True
        else:
            digests[k] = v
    return {"tunnels": tunnels, "vpns": vpns, "wg": wg, "alma": alma, "digests": digests}


def cleanup_legacy_markers(state_dir: Path) -> None:
    """Remove superseded legacy state files once reconcile-state.json takes over."""
    for name in ("user-units.state", "mise-pending", "zotero-pending", "zotero-deferred"):
        p = state_dir / name
        if (p.exists() or p.is_symlink()) and not (p.is_dir() and not p.is_symlink()):
            with contextlib.suppress(OSError):
                p.unlink()


@contextlib.contextmanager
def node_lock(env: dict[str, str], nonblocking: bool = False, *, _tmp_base: Path | None = None):
    """Acquire a deterministic per-UID node-local mutex (safe on shared NFS $HOME)."""
    del env
    if _tmp_base is not None:
        tmp_base = _tmp_base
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
