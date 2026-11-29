#!/usr/bin/env python3
"""Upgrade managed toolchains locally (mise, pixi, fetch, sheldon, pi).

Inherits the caller's environment unconditionally (including any proxy variables
from the shell or `sbc`), upgrades each selected layer directly on this host
without modifying git-tracked dotfiles, and runs `dotfiles doctor` at the end.
"""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

ALL_LAYERS = ("mise", "pixi", "fetch", "sheldon", "pi")
PROXY_KEYS = ("https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY")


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
    if _nerd_font_enabled(stream) and _can_encode(stream, "│·"):
        return {
            "brand": "",
            "step": "",
            "ok": "",
            "warn": "",
            "err": "",
            "info": "",
            "bar": "│",
            "sep": " · ",
        }
    if _can_encode(stream, "◈▸✓▲✗●│·"):
        return {
            "brand": "◈",
            "step": "▸",
            "ok": "✓",
            "warn": "▲",
            "err": "✗",
            "info": "●",
            "bar": "│",
            "sep": " · ",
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
    }


def _print_step(layer, desc):
    g = _glyphs(sys.stdout)
    print(
        f"\n  {_paint('36', g['step'])} {_paint('1', layer)}  {_paint('2', desc)}",
        flush=True,
    )


def _print_detail(text):
    g = _glyphs(sys.stdout)
    print(f"     {_paint('2', g['bar'])} {_paint('2', text)}", flush=True)


def _format_duration(seconds):
    if seconds < 0.1:
        return f"{int(seconds * 1000)}ms"
    return f"{seconds:.1f}s"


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


def _run_step(cmd, env, cwd=None):
    shown = " ".join([Path(cmd[0]).name, *cmd[1:]])
    _print_detail(f"$ {shown}")
    res = subprocess.run(cmd, env=env, cwd=cwd, check=False)
    return res.returncode


def upgrade_mise(args, env):
    """Check or upgrade global mise tools (latest / configured tracks)."""
    _print_step("mise", "CLIs, runtimes, LSPs, and agents")
    mise_bin = shutil.which("mise", path=env.get("PATH"))
    if not mise_bin:
        _print_detail("mise not found on PATH; skipping")
        return "skipped"
    home = Path(env.get("HOME") or Path.home())
    mise_env = {**env, "MISE_MINIMUM_RELEASE_AGE": "0"} if args.now else env
    if args.dry_run:
        rc = _run_step([mise_bin, "outdated"], env=mise_env, cwd=home)
        return "dry-run" if rc == 0 else "warn"
    upgrade_env = {**mise_env, "MISE_YES": "1"}
    rc = _run_step([mise_bin, "upgrade"], env=upgrade_env, cwd=home)
    if rc != 0:
        return "error"
    reshim_rc = _run_step([mise_bin, "reshim"], env=upgrade_env, cwd=home)
    return "ok" if reshim_rc == 0 else "error"


def upgrade_pixi(args, env):
    """Upgrade global pixi environments via `pixi global update`."""
    _print_step("pixi", "Global environments")
    pixi_bin = shutil.which("pixi", path=env.get("PATH"))
    if not pixi_bin:
        _print_detail("pixi not found on PATH; skipping")
        return "skipped"
    if args.dry_run:
        _print_detail("dry-run: pixi global update")
        return "dry-run"
    rc = _run_step([pixi_bin, "global", "update"], env=env)
    return "ok" if rc == 0 else "error"


def upgrade_fetch(args, env):
    """Upgrade dotfiles-fetch downloads (GUI apps, fonts, Zotero plugins, agy)."""
    _print_step("fetch", "Managed apps, fonts, and plugins")
    home = Path(env.get("HOME") or Path.home())
    fetch_path = home / ".local/libexec/dotfiles/dotfiles-fetch"
    if not fetch_path.is_file():
        _print_detail(f"{fetch_path} not found; skipping")
        return "skipped"
    fetch_bin = str(fetch_path)
    if args.dry_run:
        rc = _run_step([fetch_bin, "outdated"], env=env)
        return "dry-run" if rc == 0 else "warn"
    rc = _run_step([fetch_bin, "update"], env=env)
    return "ok" if rc == 0 else "error"


def upgrade_sheldon(args, env):
    """Upgrade Zsh plugins via `sheldon --non-interactive lock --update`."""
    _print_step("sheldon", "Zsh plugins")
    sheldon_bin = shutil.which("sheldon", path=env.get("PATH"))
    if not sheldon_bin:
        _print_detail("sheldon not found on PATH; skipping")
        return "skipped"
    if args.dry_run:
        _print_detail("dry-run: sheldon --non-interactive lock --update")
        return "dry-run"
    rc = _run_step([sheldon_bin, "--non-interactive", "lock", "--update"], env=env)
    return "ok" if rc == 0 else "error"


def upgrade_pi(args, env):
    """Upgrade Pi npm extensions via `pi update --extensions` (mise owns pi itself)."""
    _print_step("pi", "Pi extensions")
    pi_bin = shutil.which("pi", path=env.get("PATH"))
    if not pi_bin:
        _print_detail("pi not found on PATH; skipping")
        return "skipped"
    if args.dry_run:
        _print_detail("dry-run: pi update --extensions")
        return "dry-run"
    home = Path(env.get("HOME") or Path.home())
    pi_env = {
        **env,
        "PI_CODING_AGENT_DIR": str(home / ".pi/agent"),
        "PI_TELEMETRY": "0",
    }
    rc = _run_step([pi_bin, "update", "--extensions"], env=pi_env, cwd=home)
    return "ok" if rc == 0 else "error"


def build_parser():
    parser = argparse.ArgumentParser(
        prog="dotfiles upgrade",
        description="Upgrade managed toolchains locally (mise, pixi, fetch, sheldon, pi) using the caller's environment.",
    )
    parser.add_argument(
        "-n",
        "--dry-run",
        action="store_true",
        help="Check upstream versions and print planned actions without modifying anything",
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

    runners = {
        "mise": upgrade_mise,
        "pixi": upgrade_pixi,
        "fetch": upgrade_fetch,
        "sheldon": upgrade_sheldon,
        "pi": upgrade_pi,
    }
    had_error = False
    had_warn = False
    for layer in layers:
        outcome = runners[layer](args, env)
        if outcome == "error":
            had_error = True
        elif outcome == "warn":
            had_warn = True

    if not args.dry_run:
        dotfiles_bin = shutil.which("dotfiles", path=env.get("PATH"))
        if dotfiles_bin:
            _print_step("doctor", "Verifying host state")
            if _run_step([dotfiles_bin, "doctor"], env=env) != 0:
                had_error = True

    elapsed = _format_duration(time.monotonic() - started)
    if had_error:
        print(
            f"\n  {_paint('31', g['err'])} {_paint('1;31', 'upgrade finished with errors')}  "
            f"{_paint('2', f'({elapsed})')}",
            flush=True,
        )
        return 1
    if had_warn:
        print(
            f"\n  {_paint('33', g['warn'])} {_paint('1;33', 'dry-run completed with warnings')}  "
            f"{_paint('2', f'({elapsed})')}",
            flush=True,
        )
        return 1
    done_label = "dry-run complete" if args.dry_run else "upgrade complete"
    print(
        f"\n  {_paint('32', g['ok'])} {_paint('1;32', done_label)}  "
        f"{_paint('2', f'({elapsed})')}",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
