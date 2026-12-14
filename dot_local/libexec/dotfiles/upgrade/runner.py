"""Process execution, XDG/toolchain env, node lock, crash breadcrumb, and sbc route check."""

from __future__ import annotations

import contextlib
import datetime
import fcntl
import json
import os
from pathlib import Path
import queue
import shutil
import subprocess
import tempfile
import threading
import time
from typing import Callable
import urllib.parse
import urllib.request


def xdg_config_home(env: dict[str, str] | None = None) -> Path:
    src = env if env is not None else os.environ
    raw = src.get("XDG_CONFIG_HOME")
    if raw:
        return Path(raw).expanduser()
    return Path(src.get("HOME", str(Path.home()))).expanduser() / ".config"


def xdg_data_home(env: dict[str, str] | None = None) -> Path:
    src = env if env is not None else os.environ
    raw = src.get("XDG_DATA_HOME")
    if raw:
        return Path(raw).expanduser()
    return Path(src.get("HOME", str(Path.home()))).expanduser() / ".local/share"


def xdg_state_home(env: dict[str, str] | None = None) -> Path:
    src = env if env is not None else os.environ
    raw = src.get("XDG_STATE_HOME")
    if raw:
        return Path(raw).expanduser()
    return Path(src.get("HOME", str(Path.home()))).expanduser() / ".local/state"


def xdg_cache_home(env: dict[str, str] | None = None) -> Path:
    src = env if env is not None else os.environ
    raw = src.get("XDG_CACHE_HOME")
    if raw:
        return Path(raw).expanduser()
    return Path(src.get("HOME", str(Path.home()))).expanduser() / ".cache"


def pixi_home(env: dict[str, str] | None = None) -> Path:
    src = env if env is not None else os.environ
    raw = src.get("PIXI_HOME")
    if raw:
        return Path(raw).expanduser()
    return Path(src.get("HOME", str(Path.home()))).expanduser() / ".pixi"


def build_env(base: dict[str, str] | None = None, batch_mode: bool = False) -> dict[str, str]:
    """Construct the toolchain execution environment while preserving caller proxy semantics.

    Unlike legacy `TrafficProxy`, this never binds a local proxy, never strips `NO_PROXY`,
    and never eagerly invokes `gh auth token` into unrelated child processes.
    """
    env = dict(os.environ if base is None else base)
    home = Path(env.get("HOME", str(Path.home()))).expanduser()
    pixi_bin = pixi_home(env) / "bin"
    pnpm_home = Path(env.get("PNPM_HOME") or (xdg_data_home(env) / "pnpm")).expanduser()
    mise_shims = xdg_data_home(env) / "mise/shims"

    extra = [
        str(home / ".local/bin"),
        str(mise_shims),
        str(pixi_bin),
        str(home / ".cargo/bin"),
        str(pnpm_home),
    ]
    current_parts = [p for p in env.get("PATH", "").split(os.pathsep) if p]
    merged: list[str] = []
    for entry in extra + current_parts:
        if entry not in merged:
            merged.append(entry)
    env["PATH"] = os.pathsep.join(merged)
    env["DOTFILES_INTERACTIVE_PROGRESS"] = "1"
    if batch_mode:
        env["DOTFILES_UPGRADE_BATCH"] = "1"
    else:
        env.pop("DOTFILES_UPGRADE_BATCH", None)
    return env


def which(name: str, env: dict[str, str]) -> str | None:
    return shutil.which(name, path=env.get("PATH", ""))


def resolve_helper(name: str, env: dict[str, str]) -> Path | None:
    home = Path(env.get("HOME", str(Path.home()))).expanduser()
    candidate = home / ".local/libexec/dotfiles" / name
    if candidate.is_file() and os.access(candidate, os.X_OK):
        return candidate
    found = which(name, env)
    return Path(found) if found else None


_gh_token_lock = threading.Lock()
_gh_token_cache: dict[str, str] = {}


def resolve_github_token(env: dict[str, str]) -> str:
    """Lazily resolve a GitHub API token only when needed (never sprayed into child envs)."""
    for var in ("GITHUB_TOKEN", "GH_TOKEN"):
        val = (env.get(var) or "").strip()
        if val:
            return val
    cache_key = env.get("HOME", "")
    with _gh_token_lock:
        if cache_key in _gh_token_cache:
            return _gh_token_cache[cache_key]
    token = ""
    gh_bin = which("gh", env)
    if gh_bin:
        try:
            proc = subprocess.run(
                [gh_bin, "auth", "token"],
                env=env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=3,
                check=False,
            )
            if proc.returncode == 0:
                token = proc.stdout.strip()
        except (OSError, subprocess.SubprocessError):
            token = ""
    with _gh_token_lock:
        _gh_token_cache[cache_key] = token
    return token


def github_release(
    repo: str, tag: str, env: dict[str, str], *, timeout: float, auto: bool = False,
) -> tuple[str, dict] | None:
    base = (env.get("DOTFILES_GITHUB_API") or "https://api.github.com").rstrip("/")
    official = base.lower() in ("https://api.github.com", "https://api.github.com:443")
    token = resolve_github_token(env) if official else ""
    if auto and official and not token:
        return None  # Do not spend the anonymous GitHub quota on metadata.
    headers = {"User-Agent": "dotfiles-upgrade", "Accept": "application/vnd.github+json"}
    for candidate in ([tag] if tag.startswith("v") else [f"v{tag}", tag]):
        url = f"{base}/repos/{repo}/releases/tags/{urllib.parse.quote(candidate, safe='')}"
        try:
            req = urllib.request.Request(url, headers=headers)
            if req.type not in ("https", "http"):
                return None
            if token:
                req.add_unredirected_header("Authorization", f"Bearer {token}")
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                data = json.loads(resp.read().decode("utf-8", errors="replace"))
        except (OSError, ValueError):
            continue
        if isinstance(data, dict):
            return candidate, data
    return None


def check_metered_proxy(env: dict[str, str]) -> str | None:
    """Check whether downloads would traverse a metered proxy (`sbc` rule).

    Never alters proxy variables or `sbc route` silently; returns a warning string if detected.
    """
    if env.get("DOTFILES_UPGRADE_SKIP_PROXY_CHECK") == "1":
        return None
    proxy_vars = [
        k
        for k in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy")
        if (env.get(k) or "").strip()
    ]
    sbc_bin = which("sbc", env)
    route_text = ""
    if sbc_bin:
        try:
            proc = subprocess.run(
                [sbc_bin, "route"],
                env=env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=2,
                check=False,
            )
            if proc.returncode == 0:
                route_text = (proc.stdout or proc.stderr or "").strip()
        except (OSError, subprocess.SubprocessError):
            route_text = ""

    low_route = route_text.lower()
    if route_text:
        if any(tok in low_route for tok in ("ai-only", "gfw-proxy", "direct", "off")):
            # Direct route confirmed by sbc; only warn if explicit shell proxy vars override it.
            if proxy_vars:
                return (
                    f"shell proxy env active ({', '.join(proxy_vars[:2])}); "
                    "unset proxy vars before large downloads if routed through a metered proxy"
                )
            return None
        return (
            f"metered proxy route detected (`sbc route`: {route_text.splitlines()[0]}); "
            "switch to `ai-only`/`gfw-proxy` or unset proxy vars before large downloads"
        )
    if proxy_vars:
        return (
            f"shell proxy env active ({', '.join(proxy_vars[:2])}); "
            "verify route is unmetered before large downloads"
        )
    return None


def _read_stream(stream, sink: list[str], progress_q: queue.Queue[str] | None) -> None:
    try:
        for line in iter(stream.readline, ""):
            sink.append(line)
            if progress_q is not None:
                progress_q.put(line)
    finally:
        with contextlib.suppress(OSError):
            stream.close()


def run_cmd(
    cmd: list[str],
    env: dict[str, str],
    *,
    cwd: Path | None = None,
    timeout: float | None = None,
    verbose: bool = False,
    on_progress: Callable[[str], None] | None = None,
) -> tuple[int, str, str]:
    """Run a child command with `stdin=DEVNULL`, optional timeout, and progress streaming."""
    if verbose and on_progress is None:
        try:
            proc = subprocess.run(
                cmd,
                env=env,
                cwd=str(cwd) if cwd else None,
                stdin=subprocess.DEVNULL,
                text=True,
                timeout=timeout,
                check=False,
            )
            return proc.returncode, "", ""
        except subprocess.TimeoutExpired:
            return 124, "", f"timed out after {timeout:.0f}s: {' '.join(cmd)}"
        except OSError as exc:
            return 127, "", str(exc)

    try:
        proc = subprocess.Popen(
            cmd,
            env=env,
            cwd=str(cwd) if cwd else None,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
            bufsize=1,
        )
    except OSError as exc:
        return 127, "", str(exc)

    out_chunks: list[str] = []
    err_chunks: list[str] = []
    progress_q: queue.Queue[str] | None = queue.Queue() if on_progress is not None else None
    t_out = threading.Thread(target=_read_stream, args=(proc.stdout, out_chunks, progress_q), daemon=True)
    t_err = threading.Thread(target=_read_stream, args=(proc.stderr, err_chunks, progress_q), daemon=True)
    t_out.start()
    t_err.start()

    deadline = (time.monotonic() + timeout) if timeout is not None else None
    timed_out = False
    while proc.poll() is None:
        if progress_q is not None and on_progress is not None:
            try:
                line = progress_q.get(timeout=0.05)
                stripped = line.strip()
                if stripped:
                    on_progress(stripped)
            except queue.Empty:
                pass
        else:
            time.sleep(0.05)
        if deadline is not None and time.monotonic() > deadline:
            timed_out = True
            with contextlib.suppress(OSError):
                proc.terminate()
            try:
                proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                with contextlib.suppress(OSError):
                    proc.kill()
                with contextlib.suppress(subprocess.SubprocessError):
                    proc.wait(timeout=2.0)
            break

    t_out.join(timeout=2.0)
    t_err.join(timeout=2.0)
    if progress_q is not None and on_progress is not None:
        while not progress_q.empty():
            with contextlib.suppress(queue.Empty):
                stripped = progress_q.get_nowait().strip()
                if stripped:
                    on_progress(stripped)

    stdout = "".join(out_chunks)
    stderr = "".join(err_chunks)
    if timed_out:
        msg = f"timed out after {timeout:.0f}s: {' '.join(cmd)}"
        stderr = f"{stderr}\n{msg}".strip() if stderr else msg
        return 124, stdout, stderr
    return proc.returncode if proc.returncode is not None else 1, stdout, stderr


def tail_output(stdout: str, stderr: str, max_lines: int = 12) -> str:
    combined = "\n".join(part for part in (stderr.strip(), stdout.strip()) if part)
    lines = [line for line in combined.splitlines() if line.strip()]
    return "\n".join(lines[-max_lines:])


@contextlib.contextmanager
def upgrade_lock(nonblocking: bool = False):
    """Acquire a per-UID node-local exclusive lock (safe on NFS $HOME and shared /tmp)."""
    import stat

    tmp_base = Path("/tmp")
    if not (tmp_base.is_dir() and os.access(tmp_base, os.W_OK)):
        tmp_base = Path(tempfile.gettempdir())
    uid = os.getuid()
    lock_root = tmp_base / f"dotfiles-{uid}"
    try:
        st = os.lstat(lock_root)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise OSError(f"refusing unsafe lock directory {lock_root}")
        if st.st_uid != uid:
            raise OSError(f"refusing foreign-owned lock directory {lock_root} (uid={st.st_uid})")
    except FileNotFoundError:
        os.mkdir(lock_root, 0o700)
        st = os.lstat(lock_root)
        if not stat.S_ISDIR(st.st_mode) or st.st_uid != uid:
            raise OSError(f"refusing unsafe lock directory {lock_root}")
    os.chmod(lock_root, 0o700)

    lock_path = lock_root / "upgrade.lock"
    flags = os.O_CREAT | os.O_RDWR
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    fd = os.open(str(lock_path), flags, 0o600)
    fh = os.fdopen(fd, "r+", encoding="utf-8")
    try:
        lflags = fcntl.LOCK_EX | (fcntl.LOCK_NB if nonblocking else 0)
        try:
            fcntl.lockf(fh, lflags)
            acquired = True
        except BlockingIOError:
            acquired = False
        yield acquired
    finally:
        with contextlib.suppress(OSError):
            fcntl.lockf(fh, fcntl.LOCK_UN)
        fh.close()


# --------------------------------------------------------------------------
# Crash-safe pending-reconcile breadcrumb (`upgrade-pending.json`)


def pending_marker_path(env: dict[str, str]) -> Path:
    return xdg_state_home(env) / "dotfiles" / "upgrade-pending.json"


def _atomic_write_json(path: Path, payload: dict) -> None:
    if path.parent.is_symlink():
        raise OSError(f"refusing symlinked parent directory {path.parent}")
    if path.is_symlink():
        raise OSError(f"refusing symlinked marker file {path}")
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=str(path.parent), prefix=f".{path.name}.tmp.")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(json.dumps(payload, indent=2, sort_keys=True) + "\n")
            fh.flush()
            os.fsync(fh.fileno())
            os.fchmod(fh.fileno(), 0o600)
        os.replace(tmp_name, path)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(tmp_name)
        raise


def read_pending_reconcile(env: dict[str, str]) -> list[str]:
    path = pending_marker_path(env)
    if path.is_symlink() or path.parent.is_symlink():
        raise OSError(f"unsafe recovery path: {path}")
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return []
    except ValueError as exc:
        raise OSError(f"invalid recovery record: {path}") from exc
    layers = raw.get("layers") if isinstance(raw, dict) else None
    if (
        not isinstance(layers, list) or not layers or raw.get("schema_version") != 1
        or not all(layer in ("mise", "fetch") for layer in layers)
    ):
        raise OSError(f"invalid recovery record: {path}")
    return sorted(set(layers))


def write_pending_reconcile(env: dict[str, str], layers: list[str]) -> None:
    """Persist crash-recovery pending-reconcile layers; raises OSError on failure (fail-closed)."""
    path = pending_marker_path(env)
    if not layers:
        clear_pending_reconcile(env)
        return
    existing = set(read_pending_reconcile(env))
    merged = sorted(existing | set(layers))
    payload = {
        "schema_version": 1,
        "updated_at": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "layers": merged,
    }
    _atomic_write_json(path, payload)


def set_pending_reconcile(env: dict[str, str], layers: list[str]) -> None:
    """Replace pending-reconcile layers with an exact list (or clear when empty)."""
    path = pending_marker_path(env)
    if not layers:
        clear_pending_reconcile(env)
        return
    payload = {
        "schema_version": 1,
        "updated_at": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "layers": sorted(set(layers)),
    }
    _atomic_write_json(path, payload)


def clear_pending_reconcile(env: dict[str, str]) -> None:
    path = pending_marker_path(env)
    if path.exists() or path.is_symlink():
        with contextlib.suppress(OSError):
            path.unlink()
