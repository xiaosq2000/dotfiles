"""In-process Kitty kitten for 3-layer Ctrl-hjkl nav and unified Neovim scrollback.

Runs inside Kitty's boss process (no_ui=True, zero subprocess fork on the hot
path) and inspects window.child.foreground_processes directly:
- Ctrl-h/j/k/l: seamless Neovim split <-> Herdr pane <-> Kitty window nav
  (including live Herdr edge queries over ~/.config/herdr/herdr.sock and fresh
  Kitty socket handoff for local Neovim edge fallthrough).
- Ctrl-Alt-h / Ctrl-Alt-/: pane-scoped Herdr scrollback inside Herdr, or the
  same lightweight Neovim scrollback engine in a Kitty overlay outside Herdr.
"""

from __future__ import annotations

import json
import os
import socket
import tempfile
from collections.abc import Sequence
from pathlib import Path
from typing import Any

try:
    from kittens.tui.handler import result_handler
except ImportError:  # pragma: no cover - allows offline unit testing outside Kitty

    def result_handler(**_kwargs: Any):  # type: ignore[misc]
        def decorator(fn: Any) -> Any:
            return fn

        return decorator


DIRECTIONS = frozenset({"left", "down", "up", "right"})
KITTY_DIRECTIONS = {"left": "left", "down": "bottom", "up": "top", "right": "right"}
NAV_KEY_CODES = {"left": ord("h"), "down": ord("j"), "up": ord("k"), "right": ord("l")}
HERDR_INNER_NAV_APPS = frozenset({"nvim", "tmux"})
FORWARD_TO_CHILD_APPS = frozenset({"nvim", "tmux", "ssh"})
HERDR_SOCKET_TIMEOUT_S = 0.05


def main(_args: list[str]) -> str:
    return ""


def _proc_basename(cmdline: Sequence[str] | None) -> str:
    if not cmdline:
        return ""
    first = cmdline[0]
    if not first:
        return ""
    return os.path.basename(first).lstrip("-")


def classify_window(fg_processes: Sequence[dict[str, Any]] | None) -> tuple[str, list[str]]:
    """Classify the active Kitty window from its live foreground process list."""
    if not fg_processes:
        return "shell", []

    best_rank = 0
    best_kind = "shell"
    best_cmd: list[str] = []
    # Priority: herdr > nvim > tmux > ssh/mosh > shell.
    ranks = {
        "herdr": (4, "herdr"),
        "nvim": (3, "nvim"),
        "tmux": (2, "tmux"),
        "ssh": (1, "ssh"),
        "mosh-client": (1, "ssh"),
    }
    for proc in fg_processes:
        raw_cmd = proc.get("cmdline")
        if not raw_cmd:
            continue
        cmd = [str(part) for part in raw_cmd]
        base = _proc_basename(cmd)
        entry = ranks.get(base)
        if entry and entry[0] > best_rank:
            best_rank, best_kind = entry
            best_cmd = cmd
    return best_kind, best_cmd


def herdr_uses_non_default_target(
    herdr_argv: Sequence[str],
    state_home: Path | None = None,
) -> bool:
    """Return True when the attached Herdr client targets a remote or named session."""
    for i, arg in enumerate(herdr_argv[1:], start=1):
        if arg in ("--remote", "--session", "--machine"):
            return True
        if arg.startswith(("--remote=", "--session=", "--machine=")):
            return True
        if arg == "session" and i + 1 < len(herdr_argv) and herdr_argv[i + 1] == "attach":
            return True

    state_root = state_home or Path(
        os.environ.get("XDG_STATE_HOME", str(Path.home() / ".local/state"))
    )
    selection_file = state_root / "herdr/client/endpoint-selection.json"
    try:
        data = json.loads(selection_file.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return False
    if isinstance(data, dict):
        ssh_target = data.get("ssh")
        if isinstance(ssh_target, str) and ssh_target.strip():
            return True
    return False


def herdr_socket_path(config_home: Path | None = None) -> Path:
    env_sock = os.environ.get("HERDR_SOCKET_PATH")
    if env_sock:
        return Path(env_sock)
    cfg_root = config_home or Path(
        os.environ.get("XDG_CONFIG_HOME", str(Path.home() / ".config"))
    )
    return cfg_root / "herdr/herdr.sock"


def herdr_rpc(
    sock_path: Path,
    method: str,
    params: dict[str, Any] | None = None,
    timeout: float = HERDR_SOCKET_TIMEOUT_S,
) -> dict[str, Any] | None:
    """Send one newline-delimited JSON-RPC call to the local Herdr Unix socket."""
    if not sock_path.exists():
        return None
    payload: dict[str, Any] = {"id": "kitty:nav", "method": method}
    if params is not None:
        payload["params"] = params
    encoded = (json.dumps(payload) + "\n").encode("utf-8")
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(timeout)
    try:
        sock.connect(str(sock_path))
        sock.sendall(encoded)
        chunks: list[bytes] = []
        while True:
            chunk = sock.recv(4096)
            if not chunk:
                break
            chunks.append(chunk)
            if b"\n" in chunk:
                break
    except OSError:
        return None
    finally:
        sock.close()

    raw = b"".join(chunks).split(b"\n", 1)[0]
    if not raw:
        return None
    try:
        parsed = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        return None
    return parsed if isinstance(parsed, dict) else None


def should_exit_herdr_to_kitty(
    direction: str,
    herdr_argv: Sequence[str],
    has_kitty_neighbor: bool,
    sock_path: Path | None = None,
    state_home: Path | None = None,
) -> bool:
    """Return True when Ctrl-hjkl at a local Herdr edge should focus the Kitty neighbor."""
    if not has_kitty_neighbor or direction not in DIRECTIONS:
        return False
    if herdr_uses_non_default_target(herdr_argv, state_home=state_home):
        return False

    socket_file = sock_path or herdr_socket_path()
    edges_resp = herdr_rpc(socket_file, "pane.edges", {})
    if not edges_resp or "error" in edges_resp:
        return False
    edges = (edges_resp.get("result") or {}).get("edges")
    if not isinstance(edges, dict) or not edges.get(direction):
        return False

    pane_id = edges.get("pane_id")
    proc_params = {"pane_id": pane_id} if isinstance(pane_id, str) and pane_id else {}
    proc_resp = herdr_rpc(socket_file, "pane.process_info", proc_params)
    if not proc_resp or "error" in proc_resp:
        return False
    proc_info = (proc_resp.get("result") or {}).get("process_info")
    if not isinstance(proc_info, dict):
        return False
    for proc in proc_info.get("foreground_processes") or ():
        if isinstance(proc, dict) and proc.get("name") in HERDR_INNER_NAV_APPS:
            return False
    return True


def active_kitty_socket_pointer_path() -> Path:
    runtime_dir = os.environ.get("XDG_RUNTIME_DIR")
    if runtime_dir:
        return Path(runtime_dir) / "dotfiles-kitty-socket"
    state_root = Path(os.environ.get("XDG_STATE_HOME", str(Path.home() / ".local/state")))
    return state_root / "dotfiles/kitty-socket"


def record_live_kitty_socket(listen_on: str | None, pointer_path: Path | None = None) -> None:
    """Publish this Kitty process's live listen_on address with fresh mtime.

    Local Neovim inside a long-lived Herdr server checks both the stored socket
    and its recency (<2s) so edge fallthrough reaches a restarted local Kitty
    without ever moving focus inside an unattended desk Kitty during remote
    federated sessions.
    """
    if not listen_on:
        return
    target = pointer_path or active_kitty_socket_pointer_path()
    try:
        target.parent.mkdir(parents=True, exist_ok=True)
        existing = target.read_text(encoding="utf-8").strip() if target.exists() else None
        if existing == listen_on:
            os.utime(target, None)
            return
        fd, tmp_name = tempfile.mkstemp(prefix=".kitty-sock-", dir=str(target.parent))
        try:
            os.fchmod(fd, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                fh.write(listen_on + "\n")
            os.replace(tmp_name, target)
        except OSError:
            try:
                os.unlink(tmp_name)
            except OSError:
                pass
    except OSError:
        pass


def _forward_key(window: Any, key_code: int, mods: int) -> None:
    from kitty.fast_data_types import GLFW_PRESS, encode_key_for_tty

    seq = encode_key_for_tty(
        key=key_code,
        mods=mods,
        action=GLFW_PRESS,
        key_encoding_flags=window.screen.current_key_encoding_flags(),
        cursor_key_mode=window.screen.cursor_key_mode,
    )
    if seq:
        window.write_to_child(seq.encode("ascii"))


def _color_to_hex(value: Any) -> str | None:
    if value is None:
        return None
    sharp = getattr(value, "as_sharp", None)
    if isinstance(sharp, str) and sharp.startswith("#"):
        return sharp.lower()
    if isinstance(value, int) and 0 <= value <= 0xFFFFFF:
        return f"#{value:06x}"
    if isinstance(value, str) and value.startswith("#"):
        return value.lower()
    return None


def extract_kitty_colors(window: Any) -> dict[str, str]:
    """Read the active Kitty window's live ColorProfile (bg/fg/selection/0..15)."""
    screen = getattr(window, "screen", None)
    profile = getattr(screen, "color_profile", None)
    if profile is None:
        return {}
    colors: dict[str, str] = {}
    for attr, key in (
        ("default_bg", "bg"),
        ("default_fg", "fg"),
        ("highlight_bg", "sel_bg"),
        ("highlight_fg", "sel_fg"),
    ):
        hex_val = _color_to_hex(getattr(profile, attr, None))
        if hex_val:
            colors[key] = hex_val
    as_dict = getattr(profile, "as_dict", None)
    table = as_dict() if callable(as_dict) else {}
    if isinstance(table, dict):
        for idx in range(16):
            hex_val = _color_to_hex(table.get(f"color{idx}"))
            if hex_val:
                colors[f"c{idx}"] = hex_val
    return colors


def extract_kitty_viewport(window: Any) -> dict[str, int]:
    """Read the active Kitty screen geometry, scroll offset, and cursor position."""
    screen = getattr(window, "screen", None)
    if screen is None:
        return {}
    cursor = getattr(screen, "cursor", None)
    viewport: dict[str, int] = {}
    for src, attr, key in (
        (screen, "lines", "lines"),
        (screen, "columns", "columns"),
        (screen, "scrolled_by", "scrolled_by"),
        (cursor, "x", "cursor_x"),
        (cursor, "y", "cursor_y"),
    ):
        val = getattr(src, attr, None)
        if isinstance(val, int) and not isinstance(val, bool):
            viewport[key] = val
    return viewport


def _launch_kitty_scrollback(boss: Any, window: Any, search: bool) -> None:
    text = window.as_text(as_ansi=True, add_history=True, add_wrap_markers=True)
    fd, tmp_path = tempfile.mkstemp(prefix="kitty-scrollback-", suffix=".ansi")
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8", errors="replace", newline="") as fh:
            fh.write(text)
    except OSError:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
        return

    listen_on = getattr(boss, "listening_on", "") or ""
    colors = extract_kitty_colors(window)
    viewport = extract_kitty_viewport(window)
    launch_args = [
        "--type=overlay",
        "--cwd=current",
        "--env=DOTFILES_SCROLLBACK_PAGER=1",
        "--env=DOTFILES_SCROLLBACK_BACKEND=kitty",
        f"--env=DOTFILES_SCROLLBACK_FILE={tmp_path}",
        "--env=DOTFILES_SCROLLBACK_WRAP_MARKERS=1",
        f"--env=DOTFILES_SCROLLBACK_SEARCH={'1' if search else '0'}",
        f"--env=DOTFILES_SCROLLBACK_KITTY_WINDOW_ID={window.id}",
    ]
    if colors:
        launch_args.append(
            f"--env=DOTFILES_SCROLLBACK_COLORS={json.dumps(colors, separators=(',', ':'))}"
        )
    if viewport:
        launch_args.append(
            f"--env=DOTFILES_SCROLLBACK_VIEWPORT={json.dumps(viewport, separators=(',', ':'))}"
        )
    if listen_on:
        launch_args.append(f"--env=KITTY_LISTEN_ON={listen_on}")
    overlay_cmd = (
        'tmp="$1"; trap \'rm -f -- "$tmp"\' EXIT INT TERM HUP; '
        '[ -r "$HOME/.config/dotfiles/env.sh" ] && . "$HOME/.config/dotfiles/env.sh"; '
        "nvim -n -i NONE"
    )
    launch_args.extend(["/bin/sh", "-c", overlay_cmd, "_", tmp_path])
    try:
        boss.launch(*launch_args)
    except BaseException:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
        raise


@result_handler(no_ui=True)
def handle_result(args: list[str], _answer: str, target_window_id: int, boss: Any) -> None:
    window = boss.window_id_map.get(target_window_id)
    if window is None or len(args) < 2:
        return

    action = args[1]
    fg_processes = getattr(window.child, "foreground_processes", None)
    kind, cmd = classify_window(fg_processes)
    listen_on = getattr(boss, "listening_on", None)

    if action == "nav":
        if len(args) < 3 or args[2] not in DIRECTIONS:
            return
        direction = args[2]
        kitty_dir = KITTY_DIRECTIONS[direction]
        from kitty.fast_data_types import GLFW_MOD_CONTROL

        if kind == "herdr":
            record_live_kitty_socket(listen_on)
            tab = boss.active_tab
            has_neighbor = tab is not None and tab.neighboring_group_id(kitty_dir) is not None
            if should_exit_herdr_to_kitty(direction, cmd, has_neighbor):
                tab.neighboring_window(kitty_dir)
            else:
                _forward_key(window, NAV_KEY_CODES[direction], GLFW_MOD_CONTROL)
            return

        if kind in FORWARD_TO_CHILD_APPS:
            if kind == "nvim":
                record_live_kitty_socket(listen_on)
            _forward_key(window, NAV_KEY_CODES[direction], GLFW_MOD_CONTROL)
            return

        if boss.active_tab is not None:
            boss.active_tab.neighboring_window(kitty_dir)
        return

    if action == "scrollback":
        search = "--search" in args[2:]
        if kind == "herdr":
            record_live_kitty_socket(listen_on)
            from kitty.fast_data_types import GLFW_MOD_ALT, GLFW_MOD_CONTROL

            key_code = ord("/") if search else ord("h")
            _forward_key(window, key_code, GLFW_MOD_CONTROL | GLFW_MOD_ALT)
            return
        _launch_kitty_scrollback(boss, window, search=search)
