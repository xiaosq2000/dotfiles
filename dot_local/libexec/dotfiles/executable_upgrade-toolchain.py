#!/usr/bin/env python3
"""Upgrade managed toolchains locally (mise, pixi, fetch, sheldon, pi).

Inherits the caller's environment unconditionally (including any proxy variables
from the shell or `sbc`), upgrades each selected layer directly on this host
without modifying git-tracked dotfiles, highlights exact version transitions
(`old -> new`), and runs `dotfiles doctor` at the end.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import contextlib
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import threading
import time

try:
    import tomllib
except ImportError:
    try:
        import tomli as tomllib  # type: ignore[no-redef]
    except ImportError:
        tomllib = None

ALL_LAYERS = ("mise", "pixi", "fetch", "sheldon", "pi")
LAYER_DESCS = {
    "mise": "CLIs, runtimes, LSPs, and agents",
    "pixi": "Global environments",
    "fetch": "Managed apps, fonts, and plugins",
    "sheldon": "Zsh plugins",
    "pi": "Pi extensions",
    "doctor": "Verifying host state",
}
PROXY_KEYS = ("https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY")
ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
SHELDON_UPDATED_RE = re.compile(r"Updated\s+(\S+)\s+\(([0-9a-fA-F]+)\s+to\s+([0-9a-fA-F]+)\)")
LAYER_COL_WIDTH = 8


@dataclass(frozen=True)
class Change:
    """Single item version change or planned upgrade."""

    name: str
    old: str | None
    new: str | None
    kind: str = "updated"  # updated | installed | removed | available | pinned
    note: str | None = None


@dataclass
class LayerResult:
    """Outcome of one upgrade or dry-run layer."""

    layer: str
    status: str  # ok | warn | error | skipped | unsupported
    elapsed: float
    changes: list[Change] = field(default_factory=list)
    summary: str | None = None
    notes: list[str] = field(default_factory=list)
    issues: list[tuple[str, str]] = field(default_factory=list)  # (severity, text)
    error_output: str = ""


def _color_enabled(stream):
    return (
        stream.isatty()
        and not os.environ.get("NO_COLOR")
        and os.environ.get("TERM") not in ("", "dumb")
    )


def _can_encode(stream, sample):
    enc = getattr(stream, "encoding", None) or "ascii"
    try:
        sample.encode(enc)
        return True
    except (LookupError, UnicodeEncodeError):
        return False


def _nerd_font_enabled(stream):
    if not stream.isatty():
        return False
    nf = os.environ.get("NERD_FONT", "").strip().lower()
    if nf in ("0", "false", "no", "off"):
        return False
    if nf:
        return True
    use_nf = os.environ.get("USE_NERD_FONT", "").strip().lower()
    if use_nf in ("true", "1"):
        return True
    if use_nf in ("false", "0"):
        return False
    locale_str = "".join(os.environ.get(k, "") for k in ("LC_ALL", "LC_CTYPE", "LANG")).upper()
    if "UTF-8" not in locale_str and "UTF8" not in locale_str:
        return False
    if os.environ.get("HERDR_ENV") == "1":
        return True
    if os.environ.get("TERM_PROGRAM") in ("herdr", "WezTerm", "iTerm.app", "ghostty", "Rio"):
        return True
    if any(
        os.environ.get(k)
        for k in ("KITTY_WINDOW_ID", "ALACRITTY_SOCKET", "WEZTERM_EXECUTABLE", "GHOSTTY_RESOURCES_DIR")
    ):
        return True
    term = os.environ.get("TERM", "").lower()
    return any(tok in term for tok in ("kitty", "alacritty", "wezterm", "ghostty"))


def _paint(code, text, stream=sys.stdout):
    if _color_enabled(stream):
        return f"\033[{code}m{text}\033[0m"
    return text


def _glyphs(stream=sys.stdout):
    if _nerd_font_enabled(stream) and _can_encode(stream, "│·→"):
        return {
            "brand": "",
            "step": "",
            "ok": "",
            "warn": "",
            "err": "",
            "info": "",
            "bar": "│",
            "sep": " · ",
            "arrow": "→",
        }
    if _can_encode(stream, "◈▸✓▲✗●│·→"):
        return {
            "brand": "◈",
            "step": "▸",
            "ok": "✓",
            "warn": "▲",
            "err": "✗",
            "info": "●",
            "bar": "│",
            "sep": " · ",
            "arrow": "→",
        }
    return {
        "brand": "*",
        "step": ">",
        "ok": "ok",
        "warn": "!",
        "err": "x",
        "info": "i",
        "bar": "|",
        "sep": " / ",
        "arrow": "->",
    }


def _strip_ansi(text):
    return ANSI_RE.sub("", text)


def _format_duration(seconds):
    if seconds < 0.1:
        return f"{int(seconds * 1000)}ms"
    return f"{seconds:.1f}s"


class LayerSpinner:
    """Transient stderr spinner for a running upgrade layer."""

    FRAMES = ("⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏")
    ASCII_FRAMES = ("-", "\\", "|", "/")

    def __init__(self, layer, detail, enabled=True):
        self._layer = layer
        self._detail = detail
        self._started = time.monotonic()
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._thread = None
        self._active = False
        self._enabled = (
            enabled
            and sys.stderr.isatty()
            and not os.environ.get("CI")
            and not os.environ.get("NO_COLOR")
            and os.environ.get("TERM") not in ("", "dumb")
        )
        self._color = _color_enabled(sys.stderr)
        self._frames = self.FRAMES if _can_encode(sys.stderr, "".join(self.FRAMES)) else self.ASCII_FRAMES

    def set_detail(self, detail):
        with self._lock:
            self._detail = detail

    def _spin_loop(self):
        idx = 0
        while not self._stop.is_set():
            with self._lock:
                detail = self._detail
                elapsed = _format_duration(time.monotonic() - self._started)
                frame = self._frames[idx % len(self._frames)]
                label = f"{self._layer:<{LAYER_COL_WIDTH}}"
                if self._color:
                    line = (
                        f"\r\033[2K  \033[36m{frame}\033[0m \033[1m{label}\033[0m "
                        f"\033[2m{detail}  ({elapsed})\033[0m"
                    )
                else:
                    line = f"\r\033[2K  {frame} {label} {detail}  ({elapsed})"
                sys.stderr.write(line)
                sys.stderr.flush()
                self._active = True
            idx += 1
            self._stop.wait(0.08)

    def __enter__(self):
        if self._enabled:
            self._thread = threading.Thread(target=self._spin_loop, daemon=True)
            self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=1.0)
            self._thread = None
        if self._enabled and self._active:
            sys.stderr.write("\r\033[2K")
            sys.stderr.flush()
            self._active = False
        return False


def _print_step(layer, desc):
    g = _glyphs(sys.stdout)
    print(
        f"\n  {_paint('36', g['step'])} {_paint('1', layer)}  {_paint('2', desc)}",
        flush=True,
    )


def _print_detail(text):
    g = _glyphs(sys.stdout)
    print(f"     {_paint('2', g['bar'])} {_paint('2', text)}", flush=True)


def parse_only(raw_values):
    """Parse repeatable / comma-separated --only values into canonical layer order."""
    if not raw_values:
        return list(ALL_LAYERS)
    chosen = set()
    for item in raw_values:
        for part in item.split(","):
            name = part.strip().lower()
            if not name:
                continue
            if name not in ALL_LAYERS:
                valid = ", ".join(ALL_LAYERS)
                raise ValueError(f"unknown layer {name!r} (expected one of: {valid})")
            chosen.add(name)
    if not chosen:
        return list(ALL_LAYERS)
    return [layer for layer in ALL_LAYERS if layer in chosen]


def active_proxy_summary(env):
    """List active proxy variable names without logging full URLs or credentials."""
    found = []
    seen = set()
    for key in PROXY_KEYS:
        val = env.get(key)
        if val and key.lower() not in seen:
            seen.add(key.lower())
            found.append(key)
    return ", ".join(found) if found else None


def build_env(base_env=None):
    """Build subprocess env inheriting caller env (including proxy vars) verbatim."""
    env = dict(os.environ if base_env is None else base_env)
    home = Path(env.get("HOME") or Path.home())
    extra_bins = [
        str(home / ".local/opt/dotfiles/bin"),
        str(home / ".local/share/mise/shims"),
        str(home / ".pixi/bin"),
        str(home / ".local/bin"),
    ]
    current_path = env.get("PATH", "").split(os.pathsep) if env.get("PATH") else []
    prefix = [p for p in extra_bins if p not in current_path]
    if prefix:
        env["PATH"] = os.pathsep.join(prefix + current_path)

    if not env.get("GITHUB_TOKEN") and not env.get("GH_TOKEN"):
        gh = shutil.which("gh", path=env.get("PATH"))
        if gh:
            token = subprocess.run(
                [gh, "auth", "token"],
                env=env,
                text=True,
                capture_output=True,
                timeout=5,
                check=False,
            )
            if token.returncode == 0 and token.stdout.strip():
                env["GITHUB_TOKEN"] = token.stdout.strip()
    return env


def _diff_snapshots(before, after):
    """Compute sorted Change entries between two {name: version} snapshots."""
    changes = []
    for name in sorted(set(before) | set(after)):
        old = before.get(name)
        new = after.get(name)
        if old == new:
            continue
        if old is None:
            changes.append(Change(name=name, old=None, new=new, kind="installed"))
        elif new is None:
            changes.append(Change(name=name, old=old, new=None, kind="removed"))
        else:
            changes.append(Change(name=name, old=old, new=new, kind="updated"))
    return changes


def _summarize_changes(changes, dry_run=False):
    """Build a concise count phrase like '2 updated, 1 installed' or 'up to date'."""
    if not changes:
        return "up to date"
    if dry_run:
        avail = sum(1 for c in changes if c.kind == "available")
        pinned = sum(1 for c in changes if c.kind == "pinned")
        parts = []
        if avail:
            parts.append(f"{avail} available")
        if pinned:
            parts.append(f"{pinned} pinned")
        return ", ".join(parts) if parts else "up to date"
    counts = {}
    for change in changes:
        counts[change.kind] = counts.get(change.kind, 0) + 1
    parts = []
    for kind in ("updated", "installed", "removed"):
        if counts.get(kind):
            parts.append(f"{counts[kind]} {kind}")
    return ", ".join(parts) if parts else "up to date"


def _tail_error_lines(text, max_lines=30):
    """Keep concise non-empty trailing lines from captured failure output."""
    cleaned = [_strip_ansi(line).rstrip() for line in text.splitlines()]
    non_empty = [line for line in cleaned if line.strip()]
    if len(non_empty) <= max_lines:
        return non_empty, 0
    return non_empty[-max_lines:], len(non_empty) - max_lines


def _run_cmd(cmd, env, cwd=None, verbose=False, spinner=None, progress_fd_env=None):
    """Run a command either streaming directly (verbose) or capturing output cleanly."""
    if verbose:
        shown = " ".join([Path(cmd[0]).name, *cmd[1:]])
        _print_detail(f"$ {shown}")
        res = subprocess.run(cmd, env=env, cwd=cwd, check=False)
        return res.returncode, "", ""

    if progress_fd_env and spinner is not None:
        r_fd, w_fd = os.pipe()
        child_env = {**env, progress_fd_env: str(w_fd)}
        try:
            proc = subprocess.Popen(
                cmd,
                env=child_env,
                cwd=cwd,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                pass_fds=(w_fd,),
            )
        except BaseException:
            os.close(r_fd)
            os.close(w_fd)
            raise
        os.close(w_fd)

        def _pump_progress():
            try:
                with os.fdopen(r_fd, "r", encoding="utf-8", errors="replace") as stream:
                    for raw_line in stream:
                        raw_line = raw_line.strip()
                        if not raw_line:
                            continue
                        try:
                            payload = json.loads(raw_line)
                            msg = payload.get("message")
                            if isinstance(msg, str) and msg:
                                spinner.set_detail(msg)
                        except json.JSONDecodeError:
                            spinner.set_detail(raw_line)
            except OSError:
                pass

        reader = threading.Thread(target=_pump_progress, daemon=True)
        reader.start()
        try:
            stdout, stderr = proc.communicate()
        finally:
            reader.join(timeout=1.0)
        return proc.returncode, stdout, stderr

    res = subprocess.run(cmd, env=env, cwd=cwd, text=True, capture_output=True, check=False)
    return res.returncode, res.stdout, res.stderr


# --------------------------------------------------------------------------
# TOML loading (stdlib tomllib on 3.11+, tomli, or pure-Python fallback)

_TOML_ESCAPES = {
    "b": "\b",
    "t": "\t",
    "n": "\n",
    "f": "\f",
    "r": "\r",
    '"': '"',
    "\\": "\\",
}
_TOML_BARE_KEY_RE = re.compile(r"[A-Za-z0-9_-]+")


def _parse_toml_quoted(text, start):
    """Parse a single-line TOML basic (\"...\") or literal ('...') string."""
    quote = text[start]
    if quote == "'":
        end = text.find("'", start + 1)
        if end == -1:
            raise ValueError("unterminated TOML literal string")
        return text[start + 1 : end], end + 1
    if quote != '"':
        raise ValueError("expected TOML string quote")
    out = []
    i = start + 1
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == '"':
            return "".join(out), i + 1
        if ch == "\\":
            i += 1
            if i >= n:
                raise ValueError("unterminated TOML escape")
            esc = text[i]
            if esc in _TOML_ESCAPES:
                out.append(_TOML_ESCAPES[esc])
                i += 1
            elif esc in ("u", "U"):
                width = 4 if esc == "u" else 8
                hex_part = text[i + 1 : i + 1 + width]
                if len(hex_part) != width:
                    raise ValueError("short TOML unicode escape")
                out.append(chr(int(hex_part, 16)))
                i += 1 + width
            else:
                raise ValueError(f"invalid TOML escape \\{esc}")
            continue
        out.append(ch)
        i += 1
    raise ValueError("unterminated TOML basic string")


def _parse_toml_key_path(text, start=0, stop_chars=()):
    """Parse a TOML bare/quoted/dotted key path and return (parts, next_index)."""
    keys = []
    i = start
    n = len(text)
    while True:
        while i < n and text[i] in " \t":
            i += 1
        if i >= n:
            raise ValueError("empty TOML key segment")
        if text[i] in ('"', "'"):
            part, i = _parse_toml_quoted(text, i)
            keys.append(part)
        else:
            match = _TOML_BARE_KEY_RE.match(text, i)
            if not match:
                raise ValueError(f"invalid TOML key near {text[i:]!r}")
            keys.append(match.group(0))
            i = match.end()
        while i < n and text[i] in " \t":
            i += 1
        if i < n and text[i] == ".":
            i += 1
            continue
        if i >= n or text[i] in stop_chars:
            return keys, i
        raise ValueError(f"unexpected character {text[i]!r} in TOML key")


def _find_closing_multiline(text, start, delim):
    """Return index just after closing triple-quote delimiter, or -1 if unclosed."""
    q = delim[0]
    n = len(text)
    if q == "'":
        idx = text.find(delim, start)
        if idx == -1:
            return -1
        end = idx + 3
        while end < n and text[end] == "'" and end - (idx + 3) < 2:
            end += 1
        return end
    i = start
    while i < n:
        if text[i] == "\\":
            i += 2
            continue
        if text.startswith(delim, i):
            end = i + 3
            while end < n and text[end] == '"' and end - (i + 3) < 2:
                end += 1
            return end
        i += 1
    return -1


def _scan_array_fragment(text, start, depth):
    """Advance array nesting depth across one line, returning (depth, multiline_delim)."""
    i = start
    n = len(text)
    while i < n and depth > 0:
        ch = text[i]
        if ch == "#":
            break
        if text.startswith(('"""', "'''"), i):
            delim = text[i : i + 3]
            end = _find_closing_multiline(text, i + 3, delim)
            if end == -1:
                return depth, delim
            i = end
            continue
        if ch in ('"', "'"):
            _, i = _parse_toml_quoted(text, i)
            continue
        if ch == "[":
            depth += 1
        elif ch == "]":
            depth -= 1
        i += 1
    return depth, None


def _ensure_toml_table(root, keys, array=False):
    """Navigate/create nested TOML tables and arrays-of-tables under root."""
    node = root
    for key in keys[:-1]:
        child = node.get(key)
        if child is None:
            child = {}
            node[key] = child
        elif isinstance(child, list):
            if not child or not isinstance(child[-1], dict):
                raise ValueError(f"invalid TOML array-of-tables {key!r}")
            child = child[-1]
        elif not isinstance(child, dict):
            raise ValueError(f"TOML key {key!r} is not a table")
        node = child
    last = keys[-1]
    if array:
        arr = node.get(last)
        if arr is None:
            arr = []
            node[last] = arr
        elif not isinstance(arr, list):
            raise ValueError(f"TOML key {last!r} is not an array of tables")
        entry = {}
        arr.append(entry)
        return entry
    child = node.get(last)
    if child is None:
        child = {}
        node[last] = child
    elif isinstance(child, list):
        if not child or not isinstance(child[-1], dict):
            raise ValueError(f"invalid TOML array-of-tables {last!r}")
        child = child[-1]
    elif not isinstance(child, dict):
        raise ValueError(f"TOML key {last!r} is not a table")
    return child


def _parse_simple_toml(text):
    """Minimal TOML subset parser (tables, array-of-tables, string values) for Python < 3.11."""
    text = text.removeprefix("\ufeff")
    root = {}
    current = root
    multiline_delim = None
    array_depth = 0

    for raw_line in text.splitlines():
        if multiline_delim is not None:
            end = _find_closing_multiline(raw_line, 0, multiline_delim)
            if end == -1:
                continue
            multiline_delim = None
            if array_depth > 0:
                array_depth, multiline_delim = _scan_array_fragment(raw_line, end, array_depth)
            continue

        if array_depth > 0:
            array_depth, multiline_delim = _scan_array_fragment(raw_line, 0, array_depth)
            continue

        line = raw_line.lstrip(" \t")
        if not line or line.startswith("#"):
            continue

        if line.startswith("["):
            is_array = line.startswith("[[")
            close_tok = "]]" if is_array else "]"
            keys, idx = _parse_toml_key_path(line, 2 if is_array else 1, stop_chars=("]",))
            if not line.startswith(close_tok, idx):
                raise ValueError(f"unclosed TOML table header: {line!r}")
            rest = line[idx + len(close_tok) :].lstrip(" \t")
            if rest and not rest.startswith("#"):
                raise ValueError(f"unexpected trailing TOML header tokens: {rest!r}")
            current = _ensure_toml_table(root, keys, array=is_array)
            continue

        keys, eq_idx = _parse_toml_key_path(line, 0, stop_chars=("=",))
        if eq_idx >= len(line) or line[eq_idx] != "=":
            raise ValueError(f"expected '=' in TOML assignment: {line!r}")
        rhs = line[eq_idx + 1 :].lstrip(" \t")
        if not rhs or rhs.startswith("#"):
            raise ValueError(f"missing TOML value: {line!r}")
        if rhs.startswith(('"""', "'''")):
            delim = rhs[:3]
            if _find_closing_multiline(rhs, 3, delim) == -1:
                multiline_delim = delim
            continue
        if rhs.startswith("["):
            array_depth, multiline_delim = _scan_array_fragment(rhs, 1, 1)
            continue
        if rhs.startswith(('"', "'")):
            val, end = _parse_toml_quoted(rhs, 0)
            rest = rhs[end:].lstrip(" \t")
            if rest and not rest.startswith("#"):
                raise ValueError(f"unexpected trailing TOML tokens: {rest!r}")
            target = _ensure_toml_table(current, keys[:-1]) if len(keys) > 1 else current
            target[keys[-1]] = val

    if multiline_delim is not None or array_depth != 0:
        raise ValueError("unterminated TOML multiline value")
    return root


def _loads_toml(text):
    """Parse TOML via stdlib tomllib (3.11+), tomli, or minimal subset fallback."""
    if tomllib is not None:
        return tomllib.loads(text)
    return _parse_simple_toml(text)


# --------------------------------------------------------------------------
# Friendly names & layer snapshots


def load_mise_friendly_names(env):
    """Map mise backend tool specs (e.g. 'aqua:cli/cli') to friendly ids ('gh')."""
    home = Path(env.get("HOME") or Path.home())
    resolved = Path(__file__).resolve()
    candidates = []
    if len(resolved.parents) > 3:
        candidates.append(resolved.parents[3] / ".chezmoidata/mise.toml")
    candidates.append(home / ".local/share/chezmoi/.chezmoidata/mise.toml")
    for path in candidates:
        if not path.is_file():
            continue
        try:
            data = _loads_toml(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        mapping = {}
        for tool_id, spec in (data.get("mise") or {}).items():
            if isinstance(spec, dict) and isinstance(spec.get("tool"), str):
                mapping[spec["tool"]] = tool_id
        if mapping:
            return mapping
    return {}


def short_mise_name(tool_key, friendly_map=None):
    """Convert a mise tool key into a concise, readable display name."""
    if friendly_map and tool_key in friendly_map:
        return friendly_map[tool_key]
    name = tool_key
    if ":" in name:
        name = name.split(":", 1)[1]
    if "/" in name:
        name = name.rsplit("/", 1)[1]
    return name


def parse_mise_ls_json(raw_json, friendly_map=None):
    """Parse `mise ls --global --json` into {display_name: active_version}."""
    if not raw_json or not raw_json.strip():
        return {}
    try:
        data = json.loads(raw_json)
    except json.JSONDecodeError:
        return {}
    if not isinstance(data, dict):
        return {}
    raw_versions = {}
    for tool_key, entries in data.items():
        if not isinstance(entries, list) or not entries:
            continue
        chosen = None
        for item in entries:
            if not isinstance(item, dict):
                continue
            if item.get("installed") and item.get("active") and item.get("version"):
                chosen = str(item["version"])
                break
        if chosen is None:
            for item in reversed(entries):
                if isinstance(item, dict) and item.get("installed") and item.get("version"):
                    chosen = str(item["version"])
                    break
        if chosen is not None:
            raw_versions[tool_key] = chosen

    # Resolve friendly names, falling back to full key only if a collision occurs.
    proposed = {k: short_mise_name(k, friendly_map) for k in raw_versions}
    counts = {}
    for disp in proposed.values():
        counts[disp] = counts.get(disp, 0) + 1
    result = {}
    for tool_key, version in raw_versions.items():
        disp = proposed[tool_key]
        final_name = disp if counts[disp] == 1 else tool_key
        result[final_name] = version
    return result


def parse_mise_outdated_json(raw_json, friendly_map=None):
    """Parse `mise outdated --json` into sorted Change objects."""
    if not raw_json or not raw_json.strip():
        return []
    try:
        data = json.loads(raw_json)
    except json.JSONDecodeError:
        return []
    items = []
    if isinstance(data, dict):
        for key, val in data.items():
            if isinstance(val, dict):
                items.append((val.get("name") or key, val))
    elif isinstance(data, list):
        for val in data:
            if isinstance(val, dict) and val.get("name"):
                items.append((val["name"], val))
    proposed = [(key, short_mise_name(key, friendly_map), val) for key, val in items]
    counts = {}
    for _, disp, _ in proposed:
        counts[disp] = counts.get(disp, 0) + 1
    changes = []
    for key, disp, val in proposed:
        current = val.get("current") or "-"
        latest = val.get("latest") or "-"
        if current == latest:
            continue
        name = disp if counts[disp] == 1 else key
        changes.append(Change(name=name, old=str(current), new=str(latest), kind="available"))
    changes.sort(key=lambda c: c.name)
    return changes


def snapshot_mise(mise_bin, env, cwd, friendly_map):
    res = subprocess.run(
        [mise_bin, "ls", "--global", "--json"],
        env=env,
        cwd=cwd,
        text=True,
        capture_output=True,
        check=False,
    )
    if res.returncode != 0:
        return {}
    return parse_mise_ls_json(res.stdout, friendly_map)


def parse_pixi_global_list(output):
    """Parse `pixi global list` output into {env_or_pkg: version}."""
    versions = {}
    current_env = None
    for raw_line in output.splitlines():
        line = _strip_ansi(raw_line).rstrip()
        if not line.strip():
            current_env = None
            continue
        if not raw_line[0].isspace() and not line.startswith(("├", "└", "│", "─", "Global")):
            parts = line.split()
            if len(parts) >= 2:
                versions[parts[0].rstrip(":")] = parts[1]
                current_env = None
            elif len(parts) == 1:
                current_env = parts[0].rstrip(":")
            continue
        if current_env:
            stripped = line.lstrip(" ├─└│")
            parts = stripped.split()
            if len(parts) >= 2 and parts[0] not in ("exposed", "channels", "platform"):
                key = f"{current_env}/{parts[0]}" if parts[0] != current_env else current_env
                versions[key] = parts[1]
    return versions


def snapshot_pixi(pixi_bin, env):
    res = subprocess.run(
        [pixi_bin, "global", "list"],
        env=env,
        text=True,
        capture_output=True,
        check=False,
    )
    if res.returncode != 0:
        return {}
    return parse_pixi_global_list(res.stdout)


def snapshot_fetch(home):
    lock_path = home / ".local/state/dotfiles/downloads.lock.json"
    if not lock_path.is_file():
        return {}
    try:
        data = json.loads(lock_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return {}
    resources = data.get("resources")
    if not isinstance(resources, dict):
        return {}
    return {
        name: str(entry["version"])
        for name, entry in resources.items()
        if isinstance(entry, dict) and entry.get("version")
    }


def _load_sheldon_plugins(home):
    """Return [(plugin_name, source_dir_path), ...] from sheldon's plugins.lock."""
    lock_path = home / ".local/share/sheldon/plugins.lock"
    if not lock_path.is_file():
        return []
    try:
        data = _loads_toml(lock_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return []
    plugins = []
    for entry in data.get("plugins") or []:
        if not isinstance(entry, dict):
            continue
        name = entry.get("name")
        source_dir = entry.get("source_dir")
        if name and source_dir:
            plugins.append((str(name), Path(source_dir)))
    return plugins


def snapshot_sheldon(home, env):
    """Snapshot {plugin_name: short_git_sha} for all sheldon git plugins."""
    git_bin = shutil.which("git", path=env.get("PATH"))
    if not git_bin:
        return {}
    versions = {}
    for name, source_dir in _load_sheldon_plugins(home):
        if not (source_dir / ".git").exists():
            continue
        res = subprocess.run(
            [git_bin, "-C", str(source_dir), "rev-parse", "--short", "HEAD"],
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        if res.returncode == 0 and res.stdout.strip():
            versions[name] = res.stdout.strip()
    return versions


def parse_sheldon_output_changes(output):
    """Fallback parser for `sheldon lock --update` output when git snapshots aren't available."""
    changes = []
    for raw_line in output.splitlines():
        line = _strip_ansi(raw_line)
        match = SHELDON_UPDATED_RE.search(line)
        if not match:
            continue
        url, old_sha, new_sha = match.groups()
        name = url.rstrip("/").rsplit("/", 1)[-1].removesuffix(".git")
        changes.append(Change(name=name, old=old_sha, new=new_sha, kind="updated"))
    changes.sort(key=lambda c: c.name)
    return changes


def probe_sheldon_outdated(home, env):
    """Read-only git ls-remote probe for sheldon plugins."""
    git_bin = shutil.which("git", path=env.get("PATH"))
    if not git_bin:
        return [], ["git not found on PATH; cannot probe sheldon plugins"]
    plugins = [(name, path) for name, path in _load_sheldon_plugins(home) if (path / ".git").exists()]
    if not plugins:
        return [], []

    def _probe_one(name, repo_dir):
        local_full = subprocess.run(
            [git_bin, "-C", str(repo_dir), "rev-parse", "HEAD"],
            env=env,
            text=True,
            capture_output=True,
            timeout=10,
            check=False,
        )
        local_short = subprocess.run(
            [git_bin, "-C", str(repo_dir), "rev-parse", "--short", "HEAD"],
            env=env,
            text=True,
            capture_output=True,
            timeout=10,
            check=False,
        )
        if local_full.returncode != 0 or not local_full.stdout.strip():
            return None, None
        cur_full = local_full.stdout.strip()
        cur_short = local_short.stdout.strip() if local_short.returncode == 0 else cur_full[:7]

        branch = subprocess.run(
            [git_bin, "-C", str(repo_dir), "symbolic-ref", "-q", "--short", "HEAD"],
            env=env,
            text=True,
            capture_output=True,
            timeout=10,
            check=False,
        )
        ref = f"refs/heads/{branch.stdout.strip()}" if branch.returncode == 0 and branch.stdout.strip() else "HEAD"
        remote = subprocess.run(
            [git_bin, "-C", str(repo_dir), "ls-remote", "origin", ref],
            env=env,
            text=True,
            capture_output=True,
            timeout=20,
            check=False,
        )
        if remote.returncode != 0:
            err = remote.stderr.strip() or f"git ls-remote exited {remote.returncode}"
            return None, f"{name}: {err}"
        first = remote.stdout.strip().splitlines()
        if not first:
            return None, None
        remote_full = first[0].split()[0]
        if remote_full != cur_full:
            return Change(name=name, old=cur_short, new=remote_full[: len(cur_short)], kind="available"), None
        return None, None

    changes = []
    warnings = []
    with ThreadPoolExecutor(max_workers=min(6, len(plugins))) as pool:
        futures = {pool.submit(_probe_one, name, repo_dir): name for name, repo_dir in plugins}
        for future in as_completed(futures):
            try:
                change, err = future.result()
            except (OSError, subprocess.TimeoutExpired) as exc:
                warnings.append(f"{futures[future]}: {exc}")
                continue
            if err:
                warnings.append(err)
            elif change is not None:
                changes.append(change)
    changes.sort(key=lambda c: c.name)
    warnings.sort()
    return changes, warnings


def _normalize_npm_pkg_name(raw):
    """Normalize 'npm:@scope/pkg@1.2.3' or 'npm:pkg' into '@scope/pkg' or 'pkg'."""
    name = raw.removeprefix("npm:").strip()
    if not name:
        return ""
    if name.startswith("@"):
        parts = name.split("@")
        # ['@', 'scope/pkg'] or ['@', 'scope/pkg', '1.2.3']
        return f"@{parts[1]}" if len(parts) >= 2 else name
    return name.split("@", 1)[0]


def snapshot_pi(home):
    """Snapshot {extension_pkg: installed_version} for configured Pi npm extensions."""
    npm_dir = home / ".pi/agent/npm"
    pkg_names = set()

    pkg_json = npm_dir / "package.json"
    if pkg_json.is_file():
        try:
            data = json.loads(pkg_json.read_text(encoding="utf-8"))
            deps = data.get("dependencies")
            if isinstance(deps, dict):
                pkg_names.update(str(k) for k in deps)
        except (OSError, json.JSONDecodeError):
            pass

    settings_json = home / ".pi/agent/settings.json"
    if settings_json.is_file():
        try:
            settings = json.loads(settings_json.read_text(encoding="utf-8"))
            for item in settings.get("packages") or []:
                if isinstance(item, str) and item.startswith("npm:"):
                    norm = _normalize_npm_pkg_name(item)
                    if norm:
                        pkg_names.add(norm)
        except (OSError, json.JSONDecodeError):
            pass

    versions = {}
    node_modules = npm_dir / "node_modules"
    for pkg in sorted(pkg_names):
        meta_path = node_modules / pkg / "package.json"
        if not meta_path.is_file():
            continue
        try:
            meta = json.loads(meta_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        if meta.get("version"):
            versions[pkg] = str(meta["version"])
    return versions


# --------------------------------------------------------------------------
# Layer runners


def upgrade_mise(args, env, friendly_map):
    """Check or upgrade global mise tools (latest / configured tracks)."""
    started = time.monotonic()
    if args.verbose:
        _print_step("mise", LAYER_DESCS["mise"])
    mise_bin = shutil.which("mise", path=env.get("PATH"))
    if not mise_bin:
        if args.verbose:
            _print_detail("mise not found on PATH; skipping")
        return LayerResult("mise", "skipped", time.monotonic() - started, summary="not found on PATH")

    home = Path(env.get("HOME") or Path.home())
    mise_env = {**env, "MISE_MINIMUM_RELEASE_AGE": "0"} if args.now else env

    if args.dry_run:
        if args.verbose:
            rc, _, _ = _run_cmd([mise_bin, "outdated"], env=mise_env, cwd=home, verbose=True)
            return LayerResult(
                "mise",
                "ok" if rc == 0 else "warn",
                time.monotonic() - started,
            )
        with LayerSpinner("mise", "checking outdated tools...", enabled=not args.verbose):
            rc, out, err = _run_cmd([mise_bin, "outdated", "--json"], env=mise_env, cwd=home)
        elapsed = time.monotonic() - started
        if rc != 0:
            return LayerResult("mise", "warn", elapsed, error_output=err or out)
        changes = parse_mise_outdated_json(out, friendly_map)
        return LayerResult("mise", "ok", elapsed, changes=changes)

    upgrade_env = {**mise_env, "MISE_YES": "1"}
    before = snapshot_mise(mise_bin, upgrade_env, home, friendly_map)
    with LayerSpinner("mise", "upgrading tools...", enabled=not args.verbose) as spinner:
        rc, out, err = _run_cmd([mise_bin, "upgrade"], env=upgrade_env, cwd=home, verbose=args.verbose)
        if rc != 0:
            return LayerResult(
                "mise",
                "error",
                time.monotonic() - started,
                changes=_diff_snapshots(before, snapshot_mise(mise_bin, upgrade_env, home, friendly_map)),
                error_output=err or out,
            )
        spinner.set_detail("reshimming...")
        reshim_rc, r_out, r_err = _run_cmd([mise_bin, "reshim"], env=upgrade_env, cwd=home, verbose=args.verbose)
    after = snapshot_mise(mise_bin, upgrade_env, home, friendly_map)
    elapsed = time.monotonic() - started
    changes = _diff_snapshots(before, after)
    if reshim_rc != 0:
        return LayerResult("mise", "error", elapsed, changes=changes, error_output=r_err or r_out)
    return LayerResult("mise", "ok", elapsed, changes=changes)


def upgrade_pixi(args, env, _friendly_map=None):
    """Upgrade global pixi environments via `pixi global update`."""
    started = time.monotonic()
    if args.verbose:
        _print_step("pixi", LAYER_DESCS["pixi"])
    pixi_bin = shutil.which("pixi", path=env.get("PATH"))
    if not pixi_bin:
        if args.verbose:
            _print_detail("pixi not found on PATH; skipping")
        return LayerResult("pixi", "skipped", time.monotonic() - started, summary="not found on PATH")
    if args.dry_run:
        if args.verbose:
            _print_detail("dry-run: pixi global update")
        return LayerResult(
            "pixi",
            "unsupported",
            time.monotonic() - started,
            summary="no dry-run probe (would run pixi global update)",
        )

    before = snapshot_pixi(pixi_bin, env)
    with LayerSpinner("pixi", "updating global environments...", enabled=not args.verbose):
        rc, out, err = _run_cmd([pixi_bin, "global", "update"], env=env, verbose=args.verbose)
    after = snapshot_pixi(pixi_bin, env)
    elapsed = time.monotonic() - started
    changes = _diff_snapshots(before, after)
    if rc != 0:
        return LayerResult("pixi", "error", elapsed, changes=changes, error_output=err or out)
    return LayerResult("pixi", "ok", elapsed, changes=changes)


def upgrade_fetch(args, env, _friendly_map=None):
    """Upgrade dotfiles-fetch downloads (GUI apps, fonts, Zotero plugins, agy)."""
    started = time.monotonic()
    if args.verbose:
        _print_step("fetch", LAYER_DESCS["fetch"])
    home = Path(env.get("HOME") or Path.home())
    fetch_path = home / ".local/libexec/dotfiles/dotfiles-fetch"
    if not fetch_path.is_file():
        if args.verbose:
            _print_detail(f"{fetch_path} not found; skipping")
        return LayerResult("fetch", "skipped", time.monotonic() - started, summary="dotfiles-fetch not found")
    fetch_bin = str(fetch_path)

    if args.dry_run:
        if args.verbose:
            rc, _, _ = _run_cmd([fetch_bin, "outdated"], env=env, verbose=True)
            return LayerResult("fetch", "ok" if rc == 0 else "warn", time.monotonic() - started)
        with LayerSpinner("fetch", "checking downloads...", enabled=not args.verbose) as spinner:
            rc, out, err = _run_cmd(
                [fetch_bin, "outdated", "--json"],
                env=env,
                spinner=spinner,
                progress_fd_env="DOTFILES_FETCH_PROGRESS_FD",
            )
        elapsed = time.monotonic() - started
        changes = []
        notes = []
        parsed = None
        if out.strip():
            with contextlib.suppress(json.JSONDecodeError):
                parsed = json.loads(out)
        if isinstance(parsed, dict) and isinstance(parsed.get("items"), list):
            untracked = 0
            for item in parsed["items"]:
                if not isinstance(item, dict):
                    continue
                status = item.get("status")
                if status == "outdated":
                    changes.append(
                        Change(
                            name=str(item.get("id", "")),
                            old=str(item.get("current") or "-"),
                            new=str(item.get("latest") or "-"),
                            kind="available",
                        )
                    )
                elif status == "pinned":
                    tag = item.get("pinned")
                    changes.append(
                        Change(
                            name=str(item.get("id", "")),
                            old=str(item.get("current") or "-"),
                            new=str(item.get("latest") or "-"),
                            kind="pinned",
                            note=f"pinned: {tag}" if tag else "pinned",
                        )
                    )
                elif status == "untracked":
                    untracked += 1
            if untracked:
                noun = "URL download" if untracked == 1 else "URL downloads"
                notes.append(f"{untracked} {noun} checked by `dotfiles fetch update`")
        if rc != 0:
            return LayerResult("fetch", "warn", elapsed, changes=changes, notes=notes, error_output=err or out)
        return LayerResult("fetch", "ok", elapsed, changes=changes, notes=notes)

    before = snapshot_fetch(home)
    with LayerSpinner("fetch", "checking downloads...", enabled=not args.verbose) as spinner:
        rc, out, err = _run_cmd(
            [fetch_bin, "update"],
            env=env,
            verbose=args.verbose,
            spinner=spinner,
            progress_fd_env=None if args.verbose else "DOTFILES_FETCH_PROGRESS_FD",
        )
    after = snapshot_fetch(home)
    elapsed = time.monotonic() - started
    changes = _diff_snapshots(before, after)
    if rc != 0:
        return LayerResult("fetch", "error", elapsed, changes=changes, error_output=err or out)
    return LayerResult("fetch", "ok", elapsed, changes=changes)


def upgrade_sheldon(args, env, _friendly_map=None):
    """Upgrade Zsh plugins via `sheldon --non-interactive lock --update`."""
    started = time.monotonic()
    if args.verbose:
        _print_step("sheldon", LAYER_DESCS["sheldon"])
    sheldon_bin = shutil.which("sheldon", path=env.get("PATH"))
    if not sheldon_bin:
        if args.verbose:
            _print_detail("sheldon not found on PATH; skipping")
        return LayerResult("sheldon", "skipped", time.monotonic() - started, summary="not found on PATH")
    home = Path(env.get("HOME") or Path.home())

    if args.dry_run:
        with LayerSpinner("sheldon", "checking git remotes...", enabled=not args.verbose):
            changes, warnings = probe_sheldon_outdated(home, env)
        elapsed = time.monotonic() - started
        if args.verbose:
            for change in changes:
                _print_detail(f"{change.name}: {change.old} -> {change.new}")
            for w in warnings:
                _print_detail(f"warn: {w}")
        if warnings:
            return LayerResult(
                "sheldon",
                "warn",
                elapsed,
                changes=changes,
                issues=[("warn", w) for w in warnings],
            )
        return LayerResult("sheldon", "ok", elapsed, changes=changes)

    before = snapshot_sheldon(home, env)
    with LayerSpinner("sheldon", "updating zsh plugins...", enabled=not args.verbose):
        rc, out, err = _run_cmd(
            [sheldon_bin, "--non-interactive", "lock", "--update"],
            env=env,
            verbose=args.verbose,
        )
    after = snapshot_sheldon(home, env)
    elapsed = time.monotonic() - started
    changes = _diff_snapshots(before, after)
    if not before and not after and (out or err):
        changes = parse_sheldon_output_changes(out + "\n" + err)
    if rc != 0:
        return LayerResult("sheldon", "error", elapsed, changes=changes, error_output=err or out)
    return LayerResult("sheldon", "ok", elapsed, changes=changes)


def upgrade_pi(args, env, _friendly_map=None):
    """Upgrade Pi npm extensions via `pi update --extensions` (mise owns pi itself)."""
    started = time.monotonic()
    if args.verbose:
        _print_step("pi", LAYER_DESCS["pi"])
    pi_bin = shutil.which("pi", path=env.get("PATH"))
    if not pi_bin:
        if args.verbose:
            _print_detail("pi not found on PATH; skipping")
        return LayerResult("pi", "skipped", time.monotonic() - started, summary="not found on PATH")
    if args.dry_run:
        if args.verbose:
            _print_detail("dry-run: pi update --extensions")
        return LayerResult(
            "pi",
            "unsupported",
            time.monotonic() - started,
            summary="no dry-run probe (would run pi update --extensions)",
        )

    home = Path(env.get("HOME") or Path.home())
    pi_env = {
        **env,
        "PI_CODING_AGENT_DIR": str(home / ".pi/agent"),
        "PI_TELEMETRY": "0",
    }
    before = snapshot_pi(home)
    with LayerSpinner("pi", "updating extensions...", enabled=not args.verbose):
        rc, out, err = _run_cmd([pi_bin, "update", "--extensions"], env=pi_env, cwd=home, verbose=args.verbose)
    after = snapshot_pi(home)
    elapsed = time.monotonic() - started
    changes = _diff_snapshots(before, after)
    if rc != 0:
        return LayerResult("pi", "error", elapsed, changes=changes, error_output=err or out)
    return LayerResult("pi", "ok", elapsed, changes=changes)


def extract_doctor_issues(report):
    """Extract [(severity, message), ...] from `dotfiles doctor --json` payload."""
    issues = []
    checks = report.get("checks")
    if not isinstance(checks, dict):
        return issues
    for section, check in checks.items():
        if not isinstance(check, dict):
            continue
        sec_status = str(check.get("status", "ok")).lower()
        if sec_status == "ok":
            continue
        sev = "error" if sec_status == "error" else "warn"
        label = section.replace("_", " ")
        sec_issues = check.get("issues")
        if isinstance(sec_issues, list) and sec_issues:
            for msg in sec_issues:
                issues.append((sev, f"{label}: {msg}"))
            continue
        if section == "chezmoi":
            if check.get("detail"):
                issues.append((sev, f"{label}: {check['detail']}"))
            drifted_count = check.get("drifted_count") or 0
            if drifted_count:
                issues.append((sev, f"{label}: {drifted_count} drifted file(s)"))
            nested = check.get("nested_chezmoidata") or []
            if nested:
                issues.append((sev, f"{label}: nested .chezmoidata ({len(nested)})"))
        if not any(msg.startswith(f"{label}:") for _, msg in issues):
            issues.append((sev, f"{label}: {sec_status}"))
    return issues


def run_doctor(args, env):
    """Run post-upgrade host verification via `dotfiles doctor`."""
    started = time.monotonic()
    dotfiles_bin = shutil.which("dotfiles", path=env.get("PATH"))
    if not dotfiles_bin:
        return None
    if args.verbose:
        _print_step("doctor", LAYER_DESCS["doctor"])
        rc, _, _ = _run_cmd([dotfiles_bin, "doctor"], env=env, verbose=True)
        return LayerResult("doctor", "ok" if rc == 0 else "error", time.monotonic() - started)

    with LayerSpinner("doctor", "verifying host state...", enabled=True):
        rc, out, err = _run_cmd([dotfiles_bin, "doctor", "--json"], env=env)
    elapsed = time.monotonic() - started

    report = None
    if out.strip():
        with contextlib.suppress(json.JSONDecodeError):
            report = json.loads(out)
    if isinstance(report, dict) and isinstance(report.get("status"), str):
        status = report["status"].lower()
        issues = extract_doctor_issues(report)
        if status == "ok" and rc == 0:
            return LayerResult("doctor", "ok", elapsed, summary="healthy")
        if status == "warn" and rc == 0:
            count = len(issues)
            noun = "warning" if count == 1 else "warnings"
            return LayerResult(
                "doctor",
                "warn",
                elapsed,
                summary=f"{count} {noun}" if count else "warnings",
                issues=issues,
            )
        err_count = sum(1 for sev, _ in issues if sev == "error")
        noun = "error" if err_count == 1 else "errors"
        summary = f"{err_count} {noun}" if err_count else "failed"
        return LayerResult(
            "doctor",
            "error",
            elapsed,
            summary=summary,
            issues=issues,
            error_output="" if issues else (err or out),
        )

    if rc == 0:
        return LayerResult("doctor", "ok", elapsed, summary="healthy")
    return LayerResult("doctor", "error", elapsed, summary="failed", error_output=err or out)


# --------------------------------------------------------------------------
# Rendering


def _render_change_rows(changes, g):
    if not changes:
        return
    name_width = min(34, max(22, max(len(c.name) for c in changes) + 2))
    bar = _paint("2", g["bar"])
    arrow = _paint("2", g["arrow"])
    for c in changes:
        name_col = _paint("1", f"{c.name:<{name_width}}")
        if c.kind == "installed":
            ver_str = f"{_paint('2', '—')} {arrow} {_paint('32', c.new or '-')}"
        elif c.kind == "removed":
            ver_str = f"{_paint('2', c.old or '-')} {arrow} {_paint('31', 'removed')}"
        elif c.kind == "available":
            ver_str = f"{_paint('2', c.old or '-')} {arrow} {_paint('36', c.new or '-')}"
        elif c.kind == "pinned":
            suffix = f" {_paint('2', f'({c.note})')}" if c.note else ""
            ver_str = f"{_paint('2', c.old or '-')} {arrow} {_paint('2', c.new or '-')}{suffix}"
        else:
            ver_str = f"{_paint('2', c.old or '-')} {arrow} {_paint('32', c.new or '-')}"
        print(f"     {bar} {name_col} {ver_str}", flush=True)


def render_layer_result(result, dry_run=False, verbose=False):
    """Print one completed layer row plus its version diff / issues / error tail."""
    g = _glyphs(sys.stdout)
    if verbose:
        if result.changes:
            _render_change_rows(result.changes, g)
        return

    elapsed = _format_duration(result.elapsed)
    label = f"{result.layer:<{LAYER_COL_WIDTH}}"

    if result.status == "skipped":
        icon = _paint("2", g["info"])
        summary = _paint("2", f"skipped  ({result.summary or 'unavailable'})")
        print(f"  {icon} {_paint('2', label)} {summary}", flush=True)
        return

    if result.status == "unsupported":
        icon = _paint("2", g["info"])
        summary = _paint("2", result.summary or "no dry-run probe")
        print(f"  {icon} {_paint('2', label)} {summary}", flush=True)
        return

    if result.status == "error":
        icon = _paint("31", g["err"])
        summary = result.summary or "failed"
        print(
            f"  {icon} {_paint('1;31', label)} {_paint('31', summary)}  {_paint('2', f'({elapsed})')}",
            flush=True,
        )
    elif result.status == "warn":
        icon = _paint("33", g["warn"])
        summary = result.summary or (_summarize_changes(result.changes, dry_run=dry_run) if result.changes else "warnings")
        print(
            f"  {icon} {_paint('1;33', label)} {_paint('33', summary)}  {_paint('2', f'({elapsed})')}",
            flush=True,
        )
    else:
        summary = result.summary or _summarize_changes(result.changes, dry_run=dry_run)
        has_updates = any(c.kind in ("updated", "installed", "removed", "available") for c in result.changes)
        if dry_run and has_updates:
            icon = _paint("33", g["warn"])
            styled_summary = _paint("36", summary)
        elif has_updates:
            icon = _paint("32", g["ok"])
            styled_summary = _paint("32", summary)
        else:
            icon = _paint("32", g["ok"])
            styled_summary = _paint("2", summary)
        print(
            f"  {icon} {_paint('1', label)} {styled_summary}  {_paint('2', f'({elapsed})')}",
            flush=True,
        )

    _render_change_rows(result.changes, g)

    for note in result.notes:
        print(f"     {_paint('2', g['bar'])} {_paint('2', note)}", flush=True)

    for sev, text in result.issues:
        code = "31" if sev == "error" else "33"
        print(f"     {_paint(code, g['bar'])} {_paint(code, text)}", flush=True)

    if result.error_output:
        lines, omitted = _tail_error_lines(result.error_output)
        bar_code = "31" if result.status == "error" else "33"
        if omitted:
            print(
                f"     {_paint(bar_code, g['bar'])} {_paint('2', f'... ({omitted} earlier lines omitted)')}",
                flush=True,
            )
        for line in lines:
            print(f"     {_paint(bar_code, g['bar'])} {_paint(bar_code, line)}", flush=True)


def build_parser():
    parser = argparse.ArgumentParser(
        prog="dotfiles upgrade",
        description="Upgrade managed toolchains locally (mise, pixi, fetch, sheldon, pi) using the caller's environment.",
    )
    parser.add_argument(
        "-n",
        "--dry-run",
        action="store_true",
        help="Check upstream versions and print planned changes without modifying anything",
    )
    parser.add_argument(
        "--now",
        action="store_true",
        help="Bypass mise's 24h release-age cooldown to check/install same-day releases immediately",
    )
    parser.add_argument(
        "--only",
        action="append",
        metavar="LAYER",
        help="Limit to specific layer(s): mise, pixi, fetch, sheldon, pi (comma-separated or repeatable)",
    )
    parser.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="Stream raw output from each tool and print the full `dotfiles doctor` report",
    )
    parser.add_argument(
        "--no-doctor",
        action="store_true",
        help="Skip the trailing `dotfiles doctor` verification",
    )
    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        layers = parse_only(args.only)
    except ValueError as exc:
        parser.error(str(exc))

    started = time.monotonic()
    g = _glyphs(sys.stdout)
    env = build_env()
    friendly_map = load_mise_friendly_names(env)
    mode = "upgrade (dry-run)" if args.dry_run else "upgrade"
    print(
        f"  {_paint('36', g['brand'])} {_paint('1', f'dotfiles {mode}')}  "
        f"{_paint('2', g['sep'].join(layers))}",
        flush=True,
    )

    proxy_note = active_proxy_summary(env)
    if proxy_note:
        print(
            f"  {_paint('34', g['info'])} {_paint('2', f'inheriting shell proxy ({proxy_note}); unset proxy vars to run direct')}",
            flush=True,
        )
    if not args.verbose:
        print(flush=True)

    runners = {
        "mise": upgrade_mise,
        "pixi": upgrade_pixi,
        "fetch": upgrade_fetch,
        "sheldon": upgrade_sheldon,
        "pi": upgrade_pi,
    }
    had_error = False
    had_warn = False
    all_changes = []

    for layer in layers:
        result = runners[layer](args, env, friendly_map)
        render_layer_result(result, dry_run=args.dry_run, verbose=args.verbose)
        all_changes.extend(result.changes)
        if result.status == "error":
            had_error = True
        elif result.status == "warn":
            had_warn = True

    if not args.dry_run and not args.no_doctor:
        doc_result = run_doctor(args, env)
        if doc_result is not None:
            render_layer_result(doc_result, dry_run=False, verbose=args.verbose)
            if doc_result.status == "error":
                had_error = True

    elapsed = _format_duration(time.monotonic() - started)
    change_summary = _summarize_changes(all_changes, dry_run=args.dry_run)
    if change_summary == "up to date":
        change_summary = "all up to date"

    if had_error:
        print(
            f"\n  {_paint('31', g['err'])} {_paint('1;31', 'upgrade finished with errors')}  "
            f"{_paint('2', f'({elapsed})')}",
            flush=True,
        )
        return 1
    if had_warn:
        label = "dry-run completed with warnings" if args.dry_run else "upgrade completed with warnings"
        print(
            f"\n  {_paint('33', g['warn'])} {_paint('1;33', label)}  "
            f"{_paint('2', f'({elapsed})')}",
            flush=True,
        )
        return 1
    done_label = "dry-run complete" if args.dry_run else "upgrade complete"
    print(
        f"\n  {_paint('32', g['ok'])} {_paint('1;32', done_label)}  "
        f"{_paint('2', f'{change_summary} ({elapsed})')}",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    with contextlib.suppress(KeyboardInterrupt):
        sys.exit(main())
    sys.exit(130)
