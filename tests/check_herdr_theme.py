#!/usr/bin/env python3
"""Check Herdr config merge, theme switches, helper scripts, and Neovim pager."""

import importlib.util
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]
THEME = ROOT / "app/runtime/theme"
RECONCILE = ROOT / "app/runtime/dotfiles-reconcile"
MAPPING = {
    "rose-pine": "rose-pine",
    "rose-pine-moon": "rose-pine",
    "rose-pine-dawn": "rose-pine-dawn",
    "catppuccin-frappe": "catppuccin",
    "catppuccin-macchiato": "catppuccin",
    "catppuccin-mocha": "catppuccin",
    "catppuccin-latte": "catppuccin-latte",
}
EXPECTED_MANAGED_KEYS = {
    "copy_mode": ["prefix+[", "prefix+esc"],
    "clear_pane": "prefix+ctrl+l",
    "edit_scrollback": "",
    "detach": ["prefix+d", "prefix+q"],
    "previous_workspace": ["prefix+{", "prefix+("],
    "next_workspace": ["prefix+}", "prefix+)"],
    "last_pane": "prefix+;",
    "navigate_workspace_up": ["k", "up"],
    "navigate_workspace_down": ["j", "down"],
    "navigate_pane_left": "shift+h",
    "navigate_pane_down": "shift+j",
    "navigate_pane_up": "shift+k",
    "navigate_pane_right": "shift+l",
}
EXPECTED_MANAGED_DESCRIPTIONS = [
    "dotfiles: scrollback pager",
    "dotfiles: scrollback search",
    "dotfiles: focus pane or nvim left",
    "dotfiles: focus pane or nvim down",
    "dotfiles: focus pane or nvim up",
    "dotfiles: focus pane or nvim right",
]
FIXTURE = '''# Herdr settings must survive a theme switch and keybinding merge.
onboarding = false
[theme]
name = "dracula"
auto_switch = true
[theme.custom]
accent = "#ffffff"

# User comment directly above [keys] must survive theme replacement.
[keys]
prefix = "ctrl+a"
copy_mode = [
    "prefix+[",
]
[ui]
status_indicators = "symbols"
[ui.toast]
delivery = "system"
[[keys.command]]
key = "prefix+t"
type = "popup"
command = "pwd"
[[keys.command]]
key = "ctrl+shift+h"
type = "popup"
command = "stale-managed-command"
description = "dotfiles: scrollback pager"
'''
BEFORE = tomllib.loads(FIXTURE)
OTHER_TOP_LEVEL = {k: v for k, v in BEFORE.items() if k not in ("theme", "keys")}
USER_COMMAND = {"key": "prefix+t", "type": "popup", "command": "pwd"}

herdr_check_bin = os.environ.get("HERDR_TEST_BIN") or shutil.which("herdr")

with tempfile.TemporaryDirectory(prefix="herdr-theme-") as temporary:
    base = Path(temporary)
    home = base / "home"
    target = home / ".config/herdr/config.toml"
    target.parent.mkdir(parents=True)
    config = base / "chezmoi.toml"
    command = ["chezmoi", "--source", str(ROOT), "--destination", str(home),
               "--config", str(config), "--persistent-state", str(base / "state.boltdb")]

    for variant, palette in MAPPING.items():
        config.write_text(f'[data]\nmachine = "workstation"\ntheme = "{variant}"\n')
        target.write_text(FIXTURE)
        subprocess.run(command + ["apply", "--exclude", "scripts", "--force", str(target)], check=True)
        first = target.read_text()
        assert "# User comment directly above [keys] must survive theme replacement." in first, variant
        settings = tomllib.loads(first)
        assert settings["theme"] == {"name": palette, "auto_switch": False}, variant
        assert {k: v for k, v in settings.items() if k not in ("theme", "keys")} == OTHER_TOP_LEVEL, variant
        keys = settings["keys"]
        assert keys["prefix"] == "ctrl+a", variant
        for key_name, key_val in EXPECTED_MANAGED_KEYS.items():
            assert keys[key_name] == key_val, (variant, key_name, keys.get(key_name))
        commands = keys["command"]
        assert commands[0] == USER_COMMAND, commands
        managed_cmds = commands[1:]
        assert [c["description"] for c in managed_cmds] == EXPECTED_MANAGED_DESCRIPTIONS, managed_cmds
        assert all(c["type"] == "plugin_action" for c in managed_cmds), managed_cmds
        assert [c["command"] for c in managed_cmds] == [
            "dotfiles.herdr-nav.scrollback",
            "dotfiles.herdr-nav.scrollback-search",
            "dotfiles.herdr-nav.left",
            "dotfiles.herdr-nav.down",
            "dotfiles.herdr-nav.up",
            "dotfiles.herdr-nav.right",
        ], managed_cmds
        assert all("width" not in c and "height" not in c for c in managed_cmds), managed_cmds

        # Repeated apply must be byte-for-byte idempotent.
        subprocess.run(command + ["apply", "--exclude", "scripts", str(target)], check=True)
        assert target.read_text() == first, variant

        # Local validation uses the real binary without contacting any server.
        if herdr_check_bin:
            subprocess.run([herdr_check_bin, "config", "check"], check=True,
                           env={**os.environ, "HERDR_CONFIG_PATH": str(target)}, capture_output=True)

        theme = subprocess.check_output(
            command + ["execute-template", "--file", str(ROOT / "private_dot_config/nvim/lua/config/theme.lua.tmpl")],
            text=True,
        )
        plugin = "catppuccin" if variant.startswith("catppuccin-") else "rose-pine"
        scheme = "rose-pine-main" if variant == "rose-pine" else variant
        assert f'plugin = "{plugin}"' in theme and f'scheme = "{scheme}"' in theme, theme
        assert [line.strip() for line in theme.splitlines() if "src =" in line] == [
            '{ name = "catppuccin", src = "https://github.com/catppuccin/nvim" },',
            '{ name = "rose-pine", src = "https://github.com/rose-pine/neovim" },',
        ], theme

    script = subprocess.check_output(command + ["execute-template", "--file",
        str(ROOT / "private_dot_config/herdr/modify_config.toml.tmpl")], text=True)

    # Exotic valid TOML forms must merge cleanly rather than silently reverting.
    exotic_cases = [
        ("", None, False),
        ('[theme]\nname = "dracula"\n', None, False),
        ('["theme"]\nname = "dracula"\n', None, False),
        ('[[keys.command]]\nkey = "prefix+t"\ntype = "popup"\ncommand = "pwd"\n', None, True),
        ('keys.prefix = "ctrl+a"\n', "ctrl+a", False),
        ('keys = { prefix = "ctrl+a" }\n', "ctrl+a", False),
        ('[keys]\nprefix = "ctrl+a"\ncommand = [{ key = "prefix+t", type = "popup", command = "pwd" }]\n', "ctrl+a", True),
        ('[keys]\nprefix = "ctrl+a"\n"copy_mode" = "prefix+["\n', "ctrl+a", False),
        ('[keys]\nprefix = "ctrl+a"\n[[keys.command]]\nkey = "prefix+t"\ntype = "popup"\ncommand = """\n[keys]\necho hi\n"""\n', "ctrl+a", False),
    ]
    for raw, want_prefix, has_user_cmd in exotic_cases:
        result = subprocess.run(["sh", "-c", script], input=raw, text=True, capture_output=True, check=True)
        assert "unchanged" not in result.stderr, (raw, result.stderr)
        parsed = tomllib.loads(result.stdout)
        assert parsed["theme"] == {"name": "catppuccin-latte", "auto_switch": False}, raw
        if want_prefix:
            assert parsed["keys"]["prefix"] == want_prefix, (raw, parsed["keys"])
        for key_name, key_val in EXPECTED_MANAGED_KEYS.items():
            assert parsed["keys"][key_name] == key_val, (raw, key_name, parsed["keys"])
        if has_user_cmd:
            assert parsed["keys"]["command"][0] == USER_COMMAND, (raw, parsed["keys"]["command"])

    # User shortcut conflicts must preserve user bindings, skip conflicting managed chords,
    # isolate navigate-mode keys from global chords, report what was skipped, and still pass
    # real `herdr config check`.
    conflict_raw = '''[keys]
prefix = "ctrl+a"
close_pane = "prefix+d"
last_pane = "prefix+;"
[[keys.command]]
key = "ctrl+h"
type = "shell"
command = "echo custom-left"
[[keys.command]]
key = "prefix+e"
type = "popup"
command = "echo custom-edit"
[[keys.command]]
key = "prefix+;"
type = "shell"
command = "echo custom-semi"
[[keys.command]]
key = "up"
type = "shell"
command = "echo custom-global-up"
'''
    conflict_res = subprocess.run(["sh", "-c", script], input=conflict_raw, text=True, capture_output=True, check=True)
    assert "skipped managed shortcut" in conflict_res.stderr, conflict_res.stderr
    conflict_parsed = tomllib.loads(conflict_res.stdout)
    conflict_keys = conflict_parsed["keys"]
    assert conflict_keys["close_pane"] == "prefix+d", conflict_keys
    assert conflict_keys["detach"] == "prefix+q", conflict_keys
    assert conflict_keys["last_pane"] == "", conflict_keys
    assert conflict_keys["navigate_workspace_up"] == ["k", "up"], conflict_keys
    conflict_cmds = conflict_keys["command"]
    assert conflict_cmds[0]["command"] == "echo custom-left"
    assert conflict_cmds[1]["command"] == "echo custom-edit"
    assert conflict_cmds[2]["command"] == "echo custom-semi"
    assert conflict_cmds[3]["command"] == "echo custom-global-up"
    managed_conflict_cmds = {c["description"]: c for c in conflict_cmds[4:]}
    assert "dotfiles: focus pane or nvim left" not in managed_conflict_cmds
    assert managed_conflict_cmds["dotfiles: scrollback pager"]["key"] == "ctrl+alt+h"
    if herdr_check_bin:
        conflict_cfg = base / "conflict-herdr.toml"
        conflict_cfg.write_text(conflict_res.stdout)
        subprocess.run([herdr_check_bin, "config", "check"], check=True,
                       env={**os.environ, "HERDR_CONFIG_PATH": str(conflict_cfg)}, capture_output=True)

    # Invalid TOML must leave the file untouched with a diagnostic on stderr.
    raw = "invalid TOML\n"
    result = subprocess.run(["sh", "-c", script], input=raw, text=True, capture_output=True, check=True)
    assert result.stdout == raw and "unchanged" in result.stderr

    machines = tomllib.loads((ROOT / ".chezmoidata/machines.toml").read_text())["machines"]
    for machine, entry in machines.items():
        config.write_text(f'[data]\nmachine = "{machine}"\ntheme = "rose-pine"\n')
        managed = subprocess.check_output(command + ["managed"], text=True).splitlines()
        in_dev = "dev" in entry["bundles"]
        in_desktop = "desktop" in entry["bundles"]
        assert (".config/herdr/config.toml" in managed) == in_dev, machine
        assert ".local/bin/herdr" not in managed, machine
        assert (".local/libexec/dotfiles/herdr-nav-plugin/herdr-plugin.toml" in managed) == in_dev, machine
        assert (".local/libexec/dotfiles/herdr-nav-plugin/nav.sh" in managed) == in_dev, machine
        assert (".local/libexec/dotfiles/herdr-nav-plugin/scrollback.sh" in managed) == in_dev, machine
        assert (".local/libexec/dotfiles/herdr-scrollback-pager" in managed) == in_dev, machine
        assert (".config/kitty/dotfiles_bridge.py" in managed) == in_desktop, machine

    # ~/.local/bin/herdr symlink and plugin link are dynamically managed by dotfiles-reconcile
    # via `mise which herdr` (so non-interactive SSH discovers herdr without static template assumptions).
    herdr_install_bin = home / ".local/share/mise/installs/github-herdrdev-herdr/0.9.9/herdr"
    herdr_install_bin.parent.mkdir(parents=True, exist_ok=True)
    herdr_plugin_log = base / "herdr-plugin.log"
    herdr_install_bin.write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{herdr_plugin_log}"\n', encoding="utf-8")
    herdr_install_bin.chmod(0o755)
    mise_stub_dir = base / "mise-herdr-stub"
    mise_stub_dir.mkdir()
    (mise_stub_dir / "mise").write_text(
        f'#!/bin/sh\nif [ "$1" = "which" ] && [ "$2" = "herdr" ]; then echo "{herdr_install_bin}"; exit 0; fi\nexit 1\n',
        encoding="utf-8",
    )
    (mise_stub_dir / "mise").chmod(0o755)
    plugin_src_dir = home / ".local/libexec/dotfiles/herdr-nav-plugin"
    plugin_src_dir.mkdir(parents=True, exist_ok=True)
    (plugin_src_dir / "herdr-plugin.toml").write_text('name = "herdr-nav"\n', encoding="utf-8")
    herdr_rec_cfg = base / "reconcile-herdr.json"
    herdr_rec_cfg.write_text(
        json.dumps({"schema_version": 1, "machine": "workstation", "bundles": ["dev"]}),
        encoding="utf-8",
    )
    subprocess.run(
        [
            sys.executable,
            "-B",
            str(RECONCILE),
            "--trigger",
            "mise",
            "--tool",
            "herdr",
            "--config",
            str(herdr_rec_cfg),
        ],
        env={
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{mise_stub_dir}:/usr/bin:/bin",
        },
        check=True,
    )
    herdr_link = home / ".local/bin/herdr"
    assert herdr_link.is_symlink(), herdr_link
    assert herdr_link.resolve() == herdr_install_bin.resolve(), os.readlink(herdr_link)
    assert f"plugin link {plugin_src_dir}" in herdr_plugin_log.read_text(encoding="utf-8")
    herdr_link.unlink()

    # Exercise theme reload without contacting a user's running Herdr server.
    stubs = base / "bin"
    stubs.mkdir()
    (stubs / "chezmoi").write_text('''#!/bin/sh
while [ "$1" = "--config" ] || [ "$1" = "--config-format" ]; do
    shift 2
done
case "$1" in
execute-template) echo 'rose-pine catppuccin-mocha' ;;
apply)
    echo apply >> "$THEME_TEST_LOG"
    if [ -n "${THEME_TEST_ENV_LOG:-}" ]; then
        printf 'DOTFILES_NO_EXTERNALS=%s ARGS=%s\n' "${DOTFILES_NO_EXTERNALS:-}" "$*" >> "$THEME_TEST_ENV_LOG"
    fi
    ;;
diff) echo diff >> "$THEME_TEST_LOG" ;;
*) exit 1 ;;
esac
''')
    (stubs / "herdr").write_text('''#!/bin/sh
test "$*" = "server reload-config" || exit 2
echo reload >> "$THEME_TEST_LOG"
exit "${THEME_TEST_RELOAD_STATUS:-0}"
''')
    (stubs / "kitten").write_text('''#!/bin/sh
printf 'kitten:%s\\n' "$*" >> "$THEME_TEST_LOG"
exit 0
''')
    for stub in stubs.iterdir():
        stub.chmod(0o755)
    log = base / "theme.log"
    environment = {**os.environ, "HOME": str(home), "CHEZMOI_CONFIG_FILE": str(config),
                   "PATH": str(stubs) + os.pathsep + os.environ["PATH"], "THEME_TEST_LOG": str(log)}
    environment.pop("KITTY_WINDOW_ID", None)
    environment.pop("KITTY_LISTEN_ON", None)
    environment.pop("SSH_CONNECTION", None)
    environment.pop("SSH_TTY", None)
    for status in ("0", "1"):
        config.write_text('[data]\ntheme = "rose-pine"\n')
        log.write_text("")
        result = subprocess.run(["bash", str(THEME), "catppuccin-mocha"],
                                env={**environment, "THEME_TEST_RELOAD_STATUS": status},
                                text=True, capture_output=True, check=True)
        assert log.read_text().splitlines() == ["apply", "reload"]
        assert ("reloaded herdr" in result.stdout) == (status == "0")

    # Running `dotfiles theme` inside Herdr (KITTY_WINDOW_ID unset) must still
    # live-reload Kitty via the local socket pointer file, but never over SSH.
    kitty_theme_file = home / ".config/kitty/current-theme.conf"
    kitty_theme_file.parent.mkdir(parents=True, exist_ok=True)
    kitty_theme_file.write_text("background #1e1e2e\n", encoding="utf-8")
    fake_runtime = base / "xdg-runtime"
    fake_runtime.mkdir()
    live_kitty_sock_path = fake_runtime / "kitty-live.sock"
    live_kitty_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    live_kitty_srv.bind(str(live_kitty_sock_path))
    live_kitty_srv.listen(1)
    try:
        (fake_runtime / "dotfiles-kitty-socket").write_text(f"unix:{live_kitty_sock_path}\n", encoding="utf-8")
        config.write_text('[data]\ntheme = "rose-pine"\n')
        log.write_text("")
        res_kitty = subprocess.run(
            ["bash", str(THEME), "catppuccin-mocha"],
            env={**environment, "XDG_RUNTIME_DIR": str(fake_runtime), "THEME_TEST_RELOAD_STATUS": "0"},
            text=True, capture_output=True, check=True,
        )
        lines_kitty = log.read_text().splitlines()
        assert f"kitten:@ --to unix:{live_kitty_sock_path} set-colors --all --configured {kitty_theme_file}" in lines_kitty, lines_kitty
        assert "reloaded kitty" in res_kitty.stdout, res_kitty.stdout

        # Over SSH without KITTY_WINDOW_ID, never probe local Kitty sockets.
        config.write_text('[data]\ntheme = "rose-pine"\n')
        log.write_text("")
        res_ssh = subprocess.run(
            ["bash", str(THEME), "catppuccin-mocha"],
            env={
                **environment,
                "XDG_RUNTIME_DIR": str(fake_runtime),
                "SSH_CONNECTION": "127.0.0.1 1 127.0.0.1 22",
                "THEME_TEST_RELOAD_STATUS": "0",
            },
            text=True, capture_output=True, check=True,
        )
        assert not any(line.startswith("kitten:") for line in log.read_text().splitlines()), log.read_text()
        assert "reloaded kitty" not in res_ssh.stdout, res_ssh.stdout
    finally:
        live_kitty_srv.close()
        live_kitty_sock_path.unlink(missing_ok=True)
    kitty_theme_file.unlink()

    config.write_text('[data]\ntheme = "rose-pine"\n')
    log.write_text("")
    subprocess.run(["bash", str(THEME), "--dry-run", "catppuccin-mocha"],
                   env=environment, text=True, capture_output=True, check=True)
    assert log.read_text().splitlines() == ["diff"]
    assert tomllib.loads(config.read_text())["data"]["theme"] == "rose-pine"

    # Verify `theme --no-externals` exports DOTFILES_NO_EXTERNALS=1 for `chezmoi apply`,
    # whereas normal `theme` leaves DOTFILES_NO_EXTERNALS unset.
    env_log = base / "theme-env.log"
    theme_env_check = {**environment, "THEME_TEST_ENV_LOG": str(env_log)}
    theme_env_check.pop("DOTFILES_NO_EXTERNALS", None)
    config.write_text('[data]\ntheme = "rose-pine"\n')
    subprocess.run(
        ["bash", str(THEME), "catppuccin-mocha"],
        env=theme_env_check, text=True, capture_output=True, check=True,
    )
    config.write_text('[data]\ntheme = "rose-pine"\n')
    subprocess.run(
        ["bash", str(THEME), "--no-externals", "catppuccin-mocha"],
        env=theme_env_check, text=True, capture_output=True, check=True,
    )
    assert env_log.read_text(encoding="utf-8").splitlines() == [
        "DOTFILES_NO_EXTERNALS= ARGS=apply",
        "DOTFILES_NO_EXTERNALS=1 ARGS=apply --exclude externals",
    ], env_log.read_text(encoding="utf-8")

    # Exercise herdr-nav-plugin/executable_nav.sh and herdr-scrollback-pager offline.
    helper_stubs = base / "helper-bin"
    helper_stubs.mkdir()
    helper_log = base / "helper.log"
    (helper_stubs / "herdr").write_text('''#!/bin/sh
if [ "$1" = "pane" ] && [ "$2" = "process-info" ]; then
    printf '%s\\n' "$STUB_PROCESS_INFO"
    exit 0
fi
if [ "$1" = "pane" ] && [ "$2" = "read" ]; then
    printf 'READ:%s\\n' "$*" >> "$HELPER_LOG"
    case " $* " in
        *" --ansi "*)
            if [ "${STUB_READ_ANSI_STATUS:-0}" != "0" ]; then
                printf 'ansi read unsupported\\n' >&2
                exit "$STUB_READ_ANSI_STATUS"
            fi
            ;;
    esac
    printf '\\033[32mhello\\033[0m\\n'
    exit 0
fi
if [ "$1" = "plugin" ] && [ "$2" = "pane" ] && [ "$3" = "open" ]; then
    printf 'OPEN:%s\\n' "$*" >> "$HELPER_LOG"
    exit "${STUB_OPEN_STATUS:-0}"
fi
printf 'HERDR:%s\\n' "$*" >> "$HELPER_LOG"
''')
    (helper_stubs / "nvim").write_text('''#!/bin/sh
printf 'NVIM:pager=%s:search=%s:plain=%s:pane=%s:exists=%s:unwrapped=%s:args=%s\\n' \
    "$HERDR_SCROLLBACK_PAGER" "$HERDR_SCROLLBACK_SEARCH" "${HERDR_SCROLLBACK_PLAIN:-0}" "$HERDR_SCROLLBACK_PANE_ID" \
    "$(test -f "$HERDR_SCROLLBACK_FILE" && echo 1 || echo 0)" \
    "$(test -n "${HERDR_SCROLLBACK_UNWRAPPED_FILE:-}" && test -f "$HERDR_SCROLLBACK_UNWRAPPED_FILE" && echo 1 || echo 0)" \
    "$*" >> "$HELPER_LOG"
printf 'TMPFILE:%s\\n' "$HERDR_SCROLLBACK_FILE" >> "$HELPER_LOG"
printf 'UNWRAPPED:%s\\n' "${HERDR_SCROLLBACK_UNWRAPPED_FILE:-}" >> "$HELPER_LOG"
''')
    for stub in helper_stubs.iterdir():
        stub.chmod(0o755)

    helper_env = {
        **os.environ,
        "HOME": str(home),
        "PATH": str(helper_stubs) + os.pathsep + os.environ["PATH"],
        "HERDR_BIN_PATH": str(helper_stubs / "herdr"),
        "HERDR_ACTIVE_PANE_ID": "w1:p2",
        "HELPER_LOG": str(helper_log),
    }

    nav_script = str(ROOT / "dot_local/libexec/dotfiles/herdr-nav-plugin/executable_nav.sh")
    plugin_env = {k: v for k, v in helper_env.items() if k != "HERDR_ACTIVE_PANE_ID"}
    plugin_env["HERDR_PANE_ID"] = "w1:p2"

    # Foreground nvim (including inside bwrap) and nested tmux receive ctrl+h.
    for fg_json in (
        '{"result":{"process_info":{"foreground_processes":[{"name":"bwrap"},{"name":"nvim"}]}}}',
        '{"result":{"process_info":{"foreground_processes":[{"name":"tmux"}]}}}',
    ):
        helper_log.write_text("")
        subprocess.run([nav_script, "left"], env={**plugin_env, "STUB_PROCESS_INFO": fg_json}, check=True)
        assert helper_log.read_text().splitlines() == ["HERDR:pane send-keys w1:p2 ctrl+h"], fg_json

    # Classic vim (without core.herdr_nav) and plain shells move Herdr pane focus directly.
    for fg_json in (
        '{"result":{"process_info":{"foreground_processes":[{"name":"vim"}]}}}',
        '{"result":{"process_info":{"foreground_processes":[{"name":"zsh"}]}}}',
    ):
        helper_log.write_text("")
        subprocess.run([nav_script, "right"], env={**plugin_env, "STUB_PROCESS_INFO": fg_json}, check=True)
        assert helper_log.read_text().splitlines() == ["HERDR:pane focus --pane w1:p2 --direction right"], fg_json

    # Poisoned HERDR_BIN_PATH (e.g. long-lived server whose binary was deleted after
    # migration/upgrade) must fall back to ~/.local/bin/herdr even on a bare PATH,
    # and then to `herdr` on PATH when ~/.local/bin/herdr is absent.
    dead_herdr_path = "/nonexistent/herdr/v0.9.5/herdr (deleted)"
    fallback_home = base / "fallback-home"
    (fallback_home / ".local/bin").mkdir(parents=True)
    (fallback_home / ".local/bin/herdr").symlink_to(helper_stubs / "herdr")
    bare_path = "/usr/bin:/bin"
    poisoned_local_bin_env = {
        **plugin_env,
        "HOME": str(fallback_home),
        "PATH": bare_path,
        "HERDR_BIN_PATH": dead_herdr_path,
    }
    helper_log.write_text("")
    subprocess.run(
        [nav_script, "left"],
        env={**poisoned_local_bin_env, "STUB_PROCESS_INFO": '{"result":{"process_info":{"foreground_processes":[{"name":"nvim"}]}}}'},
        check=True,
    )
    assert helper_log.read_text().splitlines() == ["HERDR:pane send-keys w1:p2 ctrl+h"]
    helper_log.write_text("")
    subprocess.run(
        [nav_script, "right"],
        env={**poisoned_local_bin_env, "STUB_PROCESS_INFO": '{"result":{"process_info":{"foreground_processes":[{"name":"zsh"}]}}}'},
        check=True,
    )
    assert helper_log.read_text().splitlines() == ["HERDR:pane focus --pane w1:p2 --direction right"]

    empty_home = base / "empty-home"
    empty_home.mkdir()
    poisoned_path_fallback_env = {
        **plugin_env,
        "HOME": str(empty_home),
        "HERDR_BIN_PATH": dead_herdr_path,
    }
    helper_log.write_text("")
    subprocess.run(
        [nav_script, "up"],
        env={**poisoned_path_fallback_env, "STUB_PROCESS_INFO": '{"result":{"process_info":{"foreground_processes":[{"name":"zsh"}]}}}'},
        check=True,
    )
    assert helper_log.read_text().splitlines() == ["HERDR:pane focus --pane w1:p2 --direction up"]

    # Validate the real herdr-plugin.toml manifest via `dotfiles-reconcile` + `herdr plugin link`
    # in an isolated HOME, confirming idempotent convergence and self-healing on drifted plugins.json.
    if herdr_check_bin:
        plug_home = base / "plug-home"
        plug_dir = plug_home / ".local/libexec/dotfiles/herdr-nav-plugin"
        plug_dir.mkdir(parents=True)
        shutil.copyfile(ROOT / "dot_local/libexec/dotfiles/herdr-nav-plugin/herdr-plugin.toml", plug_dir / "herdr-plugin.toml")
        shutil.copyfile(ROOT / "dot_local/libexec/dotfiles/herdr-nav-plugin/executable_nav.sh", plug_dir / "nav.sh")
        shutil.copyfile(ROOT / "dot_local/libexec/dotfiles/herdr-nav-plugin/executable_scrollback.sh", plug_dir / "scrollback.sh")
        (plug_dir / "nav.sh").chmod(0o755)
        (plug_dir / "scrollback.sh").chmod(0o755)
        iso_env = {
            "HOME": str(plug_home),
            "XDG_CONFIG_HOME": str(plug_home / ".config"),
            "XDG_STATE_HOME": str(plug_home / ".local/state"),
            "XDG_DATA_HOME": str(plug_home / ".local/share"),
            "PATH": os.environ["PATH"],
        }
        plug_cfg = base / "plug-chezmoi.toml"
        plug_cfg.write_text('[data]\nmachine = "workstation"\ntheme = "rose-pine"\n')
        plug_cz = ["chezmoi", "--source", str(ROOT), "--destination", str(plug_home),
                   "--config", str(plug_cfg), "--persistent-state", str(base / "plug-state.boltdb")]
        plug_rec_cfg = plug_home / ".config/dotfiles/reconcile.json"
        plug_rec_cfg.parent.mkdir(parents=True, exist_ok=True)
        plug_rec_cfg.write_text(
            subprocess.check_output(
                plug_cz + ["execute-template", "--file", str(ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl")],
                env=iso_env,
                text=True,
            ),
            encoding="utf-8",
        )
        reconcile_script = str(RECONCILE)

        def run_herdr_rec(*extra_args):
            res = subprocess.run(
                [sys.executable, "-B", reconcile_script, "--trigger", "mise", "--tool", "herdr", "--config", str(plug_rec_cfg), "--json", *extra_args],
                env=iso_env,
                text=True,
                capture_output=True,
                check=True,
            )
            return json.loads(res.stdout)

        # Before linking: dry-run plans plugin link.
        before_plan = run_herdr_rec("--dry-run")
        assert any("herdr plugin link" in a for a in before_plan["actions"]), before_plan

        # Real run links the plugin cleanly and converges to zero actions on second run.
        linked_out = run_herdr_rec()
        assert any("linked herdr navigation plugin" in a for a in linked_out["actions"]), linked_out
        noop_out = run_herdr_rec()
        assert not any("herdr" in a and "plugin" in a for a in noop_out["actions"]), noop_out
        status_out = subprocess.check_output(
            plug_cz + ["status", "--include", "scripts"], env=iso_env, text=True
        )
        assert "93-herdr-plugins.sh" not in status_out, status_out

        # Stale registry (disabled or drifted panes) triggers self-healing re-link.
        reg_path = plug_home / ".config/herdr/plugins.json"
        reg_orig = reg_path.read_text()
        reg_data = json.loads(reg_orig)
        reg_data[0]["enabled"] = False
        reg_path.write_text(json.dumps(reg_data))
        stale_plan = run_herdr_rec("--dry-run")
        assert any("herdr plugin link" in a for a in stale_plan["actions"]), stale_plan

        reg_data = json.loads(reg_orig)
        reg_data[0]["panes"][0]["placement"] = "popup"
        reg_path.write_text(json.dumps(reg_data))
        stale_pane_plan = run_herdr_rec("--dry-run")
        assert any("herdr plugin link" in a for a in stale_pane_plan["actions"]), stale_pane_plan

    # Scrollback action captures scrollback, opens a native overlay plugin pane,
    # cleans up on open failure, and guards against nested scrollback overlays.
    deployed_libexec = base / "deployed-libexec"
    deployed_plug = deployed_libexec / "herdr-nav-plugin"
    deployed_plug.mkdir(parents=True)
    shutil.copyfile(
        ROOT / "dot_local/libexec/dotfiles/herdr-nav-plugin/executable_scrollback.sh",
        deployed_plug / "scrollback.sh",
    )
    shutil.copyfile(
        ROOT / "dot_local/libexec/dotfiles/executable_herdr-scrollback-pager",
        deployed_libexec / "herdr-scrollback-pager",
    )
    (deployed_plug / "scrollback.sh").chmod(0o755)
    (deployed_libexec / "herdr-scrollback-pager").chmod(0o755)
    scrollback_action = str(deployed_plug / "scrollback.sh")
    sb_state_dir = base / "sb-state"
    sb_state_dir.mkdir()
    sb_action_env = {**plugin_env, "HERDR_PLUGIN_STATE_DIR": str(sb_state_dir), "HERDR_PLUGIN_ID": "dotfiles.herdr-nav"}
    helper_log.write_text("")
    subprocess.run([scrollback_action, "--search", "--lines", "4321"], env=sb_action_env, check=True)
    action_lines = helper_log.read_text().splitlines()
    assert action_lines[0] == "READ:pane read w1:p2 --source recent --ansi --lines 4321", action_lines
    assert action_lines[1] == "READ:pane read w1:p2 --source recent-unwrapped --ansi --lines 4321", action_lines
    assert action_lines[2].startswith(
        "OPEN:plugin pane open --plugin dotfiles.herdr-nav --entrypoint scrollback --placement overlay --focus "
    ), action_lines
    assert "--env HERDR_SCROLLBACK_PANE_ID=w1:p2" in action_lines[2], action_lines
    assert "--env HERDR_SCROLLBACK_SEARCH=1" in action_lines[2], action_lines
    assert "--env HERDR_SCROLLBACK_DELETE_FILE=1" in action_lines[2], action_lines
    captured_file = Path(
        next(tok.split("=", 1)[1] for tok in action_lines[2].split() if tok.startswith("HERDR_SCROLLBACK_FILE="))
    )
    captured_unwrapped = Path(
        next(tok.split("=", 1)[1] for tok in action_lines[2].split() if tok.startswith("HERDR_SCROLLBACK_UNWRAPPED_FILE="))
    )
    assert captured_file.exists(), captured_file
    assert captured_unwrapped.exists(), captured_unwrapped

    # Hand off pre-captured files into --pager mode (no duplicate pane read; cleans up both files + PID marker).
    helper_log.write_text("")
    pager_from_action_env = {
        **helper_env,
        "HERDR_PANE_ID": "w1:p9",
        "HERDR_PLUGIN_STATE_DIR": str(sb_state_dir),
        "HERDR_SCROLLBACK_PANE_ID": "w1:p2",
        "HERDR_SCROLLBACK_FILE": str(captured_file),
        "HERDR_SCROLLBACK_UNWRAPPED_FILE": str(captured_unwrapped),
        "HERDR_SCROLLBACK_DELETE_FILE": "1",
        "HERDR_SCROLLBACK_SEARCH": "1",
        "HERDR_SCROLLBACK_LINES": "4321",
    }
    subprocess.run([scrollback_action, "--pager"], env=pager_from_action_env, check=True)
    pager_handoff_lines = helper_log.read_text().splitlines()
    assert pager_handoff_lines[0] == "NVIM:pager=1:search=1:plain=0:pane=w1:p2:exists=1:unwrapped=1:args=-n -i NONE", pager_handoff_lines
    assert not captured_file.exists(), f"pre-captured file leaked: {captured_file}"
    assert not captured_unwrapped.exists(), f"pre-captured unwrapped file leaked: {captured_unwrapped}"
    assert not (sb_state_dir / "pager-w1_p9.pid").exists(), "pager PID marker leaked"

    # Failed `plugin pane open` must delete both pre-captured temp files immediately.
    helper_log.write_text("")
    fail_res = subprocess.run(
        [scrollback_action],
        env={**sb_action_env, "STUB_OPEN_STATUS": "1"},
        capture_output=True,
        text=True,
        check=False,
    )
    assert fail_res.returncode != 0
    fail_lines = helper_log.read_text().splitlines()
    failed_file = Path(
        next(tok.split("=", 1)[1] for tok in fail_lines[2].split() if tok.startswith("HERDR_SCROLLBACK_FILE="))
    )
    failed_unwrapped = Path(
        next(tok.split("=", 1)[1] for tok in fail_lines[2].split() if tok.startswith("HERDR_SCROLLBACK_UNWRAPPED_FILE="))
    )
    assert not failed_file.exists(), f"failed open leaked temp file: {failed_file}"
    assert not failed_unwrapped.exists(), f"failed open leaked unwrapped temp file: {failed_unwrapped}"

    # Nesting guard: live PID marker skips opening a second overlay; stale PID is purged.
    live_marker = sb_state_dir / "pager-w1_p2.pid"
    live_marker.write_text(f"{os.getpid()}\n", encoding="utf-8")
    helper_log.write_text("")
    subprocess.run([scrollback_action], env=sb_action_env, check=True)
    assert helper_log.read_text() == "", f"nested overlay should be skipped, got: {helper_log.read_text()}"
    live_marker.write_text("99999999\n", encoding="utf-8")
    helper_log.write_text("")
    subprocess.run([scrollback_action], env=sb_action_env, check=True)
    stale_lines = helper_log.read_text().splitlines()
    assert len(stale_lines) == 3 and not live_marker.exists(), stale_lines
    stale_file = Path(
        next(tok.split("=", 1)[1] for tok in stale_lines[2].split() if tok.startswith("HERDR_SCROLLBACK_FILE="))
    )
    stale_unwrapped = Path(
        next(tok.split("=", 1)[1] for tok in stale_lines[2].split() if tok.startswith("HERDR_SCROLLBACK_UNWRAPPED_FILE="))
    )
    stale_file.unlink(missing_ok=True)
    stale_unwrapped.unlink(missing_ok=True)

    # Standalone scrollback pager still captures both visual + unwrapped files and cleans up both.
    helper_log.write_text("")
    subprocess.run(
        [str(ROOT / "dot_local/libexec/dotfiles/executable_herdr-scrollback-pager"), "--search", "--lines", "1234"],
        env=helper_env,
        check=True,
    )
    pager_lines = helper_log.read_text().splitlines()
    assert pager_lines[0] == "READ:pane read w1:p2 --source recent --ansi --lines 1234", pager_lines
    assert pager_lines[1] == "READ:pane read w1:p2 --source recent-unwrapped --ansi --lines 1234", pager_lines
    assert pager_lines[2] == "NVIM:pager=1:search=1:plain=0:pane=w1:p2:exists=1:unwrapped=1:args=-n -i NONE", pager_lines
    tmp_path = Path(pager_lines[3].removeprefix("TMPFILE:"))
    unwrapped_path = Path(pager_lines[4].removeprefix("UNWRAPPED:"))
    assert not tmp_path.exists(), f"scrollback temp file leaked: {tmp_path}"
    assert not unwrapped_path.exists(), f"scrollback unwrapped temp file leaked: {unwrapped_path}"

    # Standalone `--plain` must remain passive (still `--ansi` reads; plain stripping happens in Neovim).
    helper_log.write_text("")
    subprocess.run(
        [str(ROOT / "dot_local/libexec/dotfiles/executable_herdr-scrollback-pager"), "--plain", "--lines", "456"],
        env=helper_env,
        check=True,
    )
    plain_lines = helper_log.read_text().splitlines()
    assert plain_lines[0] == "READ:pane read w1:p2 --source recent --ansi --lines 456", plain_lines
    assert plain_lines[1] == "READ:pane read w1:p2 --source recent-unwrapped --ansi --lines 456", plain_lines
    assert plain_lines[2] == "NVIM:pager=1:search=0:plain=1:pane=w1:p2:exists=1:unwrapped=1:args=-n -i NONE", plain_lines

    # Failure injection: if `--source recent --ansi` fails, NEVER fall back to non-`--ansi`
    # `pane read` (which would trigger Herdr's active alt-screen scroll harvester).
    for label, cmd, env_use in (
        ("scrollback.sh", [scrollback_action, "--lines", "111"], sb_action_env),
        ("pager", [str(ROOT / "dot_local/libexec/dotfiles/executable_herdr-scrollback-pager"), "--lines", "111"], helper_env),
    ):
        helper_log.write_text("")
        ansi_fail = subprocess.run(
            cmd,
            env={**env_use, "STUB_READ_ANSI_STATUS": "1"},
            capture_output=True,
            text=True,
            check=False,
        )
        assert ansi_fail.returncode != 0, (label, ansi_fail)
        fail_log = helper_log.read_text().splitlines()
        assert fail_log == ["READ:pane read w1:p2 --source recent --ansi --lines 111"], (label, fail_log)

    # Poisoned HERDR_BIN_PATH must also fall back cleanly in scrollback.sh and standalone pager.
    helper_log.write_text("")
    subprocess.run(
        [scrollback_action, "--lines", "321"],
        env={**sb_action_env, "HOME": str(fallback_home), "PATH": bare_path, "HERDR_BIN_PATH": dead_herdr_path},
        check=True,
    )
    poisoned_sb_lines = helper_log.read_text().splitlines()
    assert poisoned_sb_lines[0] == "READ:pane read w1:p2 --source recent --ansi --lines 321", poisoned_sb_lines
    for tok in poisoned_sb_lines[2].split():
        if tok.startswith(("HERDR_SCROLLBACK_FILE=", "HERDR_SCROLLBACK_UNWRAPPED_FILE=")):
            Path(tok.split("=", 1)[1]).unlink(missing_ok=True)

    helper_log.write_text("")
    subprocess.run(
        [str(ROOT / "dot_local/libexec/dotfiles/executable_herdr-scrollback-pager"), "--lines", "321"],
        env={**helper_env, "HOME": str(fallback_home), "HERDR_BIN_PATH": dead_herdr_path},
        check=True,
    )
    poisoned_pager_lines = helper_log.read_text().splitlines()
    assert poisoned_pager_lines[0] == "READ:pane read w1:p2 --source recent --ansi --lines 321", poisoned_pager_lines
    assert poisoned_pager_lines[2] == "NVIM:pager=1:search=0:plain=0:pane=w1:p2:exists=1:unwrapped=1:args=-n -i NONE", poisoned_pager_lines

    # Verify Neovim Lua scrollback engine via `nvim -l` (nonzero exit on any assertion failure)
    # with stubbed clipboards and a live Unix-socket mock server.
    if shutil.which("nvim"):
        nvim_rtp = ROOT / "private_dot_config/nvim"
        sock_path = base / "mock-herdr.sock"
        received_requests = []
        stop_server = threading.Event()
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(str(sock_path))
        srv.listen(8)
        srv.settimeout(0.1)

        def serve_mock_herdr():
            while not stop_server.is_set():
                try:
                    conn, _ = srv.accept()
                except TimeoutError:
                    continue
                except OSError:
                    break
                with conn:
                    data = b""
                    while not data.endswith(b"\n"):
                        chunk = conn.recv(4096)
                        if not chunk:
                            break
                        data += chunk
                    if data:
                        req = json.loads(data.decode("utf-8"))
                        received_requests.append(req)
                        method = req.get("method")
                        if method == "pane.edges":
                            result = {"type": "pane_edges", "edges": dict(mock_edges)}
                        elif method == "pane.process_info":
                            result = {
                                "type": "pane_process_info",
                                "process_info": {
                                    "pane_id": mock_edges["pane_id"],
                                    "foreground_processes": list(mock_fg_procs),
                                },
                            }
                        else:
                            result = {}
                        resp = json.dumps({"id": req.get("id", ""), "result": result}) + "\n"
                        conn.sendall(resp.encode("utf-8"))

        mock_edges = {"pane_id": "w1:p1", "left": True, "right": False, "up": True, "down": True}
        mock_fg_procs = [{"name": "zsh"}]
        thread = threading.Thread(target=serve_mock_herdr, daemon=True)
        thread.start()
        try:
            # Verify Kitty bridge kitten (dotfiles_bridge.py) routing logic offline.
            bridge_spec = importlib.util.spec_from_file_location(
                "dotfiles_bridge", str(ROOT / "private_dot_config/kitty/dotfiles_bridge.py")
            )
            assert bridge_spec and bridge_spec.loader
            bridge = importlib.util.module_from_spec(bridge_spec)
            bridge_spec.loader.exec_module(bridge)

            assert bridge.classify_window([{"cmdline": ["-zsh"]}])[0] == "shell"
            assert bridge.classify_window([{"cmdline": ["/usr/bin/nvim", "a.lua"]}])[0] == "nvim"
            assert bridge.classify_window([{"cmdline": ["tmux", "attach"]}])[0] == "tmux"
            assert bridge.classify_window([{"cmdline": ["mosh-client", "100.64.0.2"]}])[0] == "ssh"
            assert bridge.classify_window([{"cmdline": ["/bin/zsh"]}, {"cmdline": ["/opt/herdr"]}])[0] == "herdr"

            fake_state = base / "herdr-state"
            assert not bridge.herdr_uses_non_default_target(["herdr"], state_home=fake_state)
            assert bridge.herdr_uses_non_default_target(["herdr", "--remote", "workstation"], state_home=fake_state)
            assert bridge.herdr_uses_non_default_target(["herdr", "--session=dev"], state_home=fake_state)
            assert bridge.herdr_uses_non_default_target(["herdr", "session", "attach", "dev"], state_home=fake_state)

            # Local Herdr edge + plain shell -> jump out to Kitty neighbor.
            assert bridge.should_exit_herdr_to_kitty("left", ["herdr"], True, sock_path=sock_path, state_home=fake_state)
            # Non-edge direction -> stay inside Herdr.
            assert not bridge.should_exit_herdr_to_kitty("right", ["herdr"], True, sock_path=sock_path, state_home=fake_state)
            # No Kitty neighbor -> stay inside Herdr.
            assert not bridge.should_exit_herdr_to_kitty("left", ["herdr"], False, sock_path=sock_path, state_home=fake_state)
            # Edge pane running nvim -> forward into Herdr/Neovim first.
            mock_fg_procs[:] = [{"name": "nvim"}]
            assert not bridge.should_exit_herdr_to_kitty("left", ["herdr"], True, sock_path=sock_path, state_home=fake_state)
            mock_fg_procs[:] = [{"name": "zsh"}]
            # Federated remote machine selected -> never false-exit via local Herdr socket.
            sel_path = fake_state / "herdr/client/endpoint-selection.json"
            sel_path.parent.mkdir(parents=True, exist_ok=True)
            sel_path.write_text('{"version": 1, "ssh": "workstation"}\n', encoding="utf-8")
            assert not bridge.should_exit_herdr_to_kitty("left", ["herdr"], True, sock_path=sock_path, state_home=fake_state)
            sel_path.write_text('{"version": 1, "ssh": null}\n', encoding="utf-8")
            assert bridge.should_exit_herdr_to_kitty("left", ["herdr"], True, sock_path=sock_path, state_home=fake_state)

            # Live Kitty socket pointer file (0600, refreshed mtime).
            kitty_sock_ptr = base / "dotfiles-kitty-socket"
            fake_kitty_sock = base / "kitty-1234"
            fake_kitty_sock.write_text("", encoding="utf-8")
            bridge.record_live_kitty_socket(f"unix:{fake_kitty_sock}", pointer_path=kitty_sock_ptr)
            assert kitty_sock_ptr.read_text(encoding="utf-8").strip() == f"unix:{fake_kitty_sock}"
            assert (kitty_sock_ptr.stat().st_mode & 0o777) == 0o600

            # Live Kitty ColorProfile + viewport extraction for transparent scrollback.
            class _SharpColor:
                def __init__(self, sharp):
                    self.as_sharp = sharp

            class _FakeProfile:
                default_bg = _SharpColor("#eff1f5")
                default_fg = _SharpColor("#4c4f69")
                highlight_bg = _SharpColor("#acb0be")
                highlight_fg = _SharpColor("#4c4f69")

                def as_dict(self):
                    return {f"color{i}": (0x101010 + i * 0x050505) for i in range(16)}

            class _FakeCursor:
                x = 7
                y = 4

            class _FakeScreen:
                color_profile = _FakeProfile()
                cursor = _FakeCursor()
                lines = 40
                columns = 120
                scrolled_by = 3

            class _FakeWindow:
                screen = _FakeScreen()

            extracted_colors = bridge.extract_kitty_colors(_FakeWindow())
            assert extracted_colors["bg"] == "#eff1f5"
            assert extracted_colors["fg"] == "#4c4f69"
            assert extracted_colors["sel_bg"] == "#acb0be"
            assert extracted_colors["c0"] == "#101010"
            assert extracted_colors["c15"] == "#5b5b5b"
            extracted_vp = bridge.extract_kitty_viewport(_FakeWindow())
            assert extracted_vp == {"lines": 40, "columns": 120, "scrolled_by": 3, "cursor_x": 7, "cursor_y": 4}
            received_requests.clear()

            # Stub `kitten` for testing Kitty scrollback paste-back (--stdin).
            kitten_log = base / "kitten-paste.log"
            kitten_stub_dir = base / "kitten-stubs"
            kitten_stub_dir.mkdir()
            (kitten_stub_dir / "kitten").write_text(
                f'''#!/bin/sh
printf 'ARGS:%s\\n' "$*" >> {json.dumps(str(kitten_log))}
printf 'STDIN:' >> {json.dumps(str(kitten_log))}
cat >> {json.dumps(str(kitten_log))}
printf '\\n' >> {json.dumps(str(kitten_log))}
''',
                encoding="utf-8",
            )
            (kitten_stub_dir / "kitten").chmod(0o755)

            lua_test = base / "test_scrollback.lua"
            lua_test.write_text(f"""
vim.opt.rtp:prepend({json.dumps(str(nvim_rtp))})

-- Stub both OSC 52 and + clipboard transports so tests never touch the host clipboard.
local osc52_calls = {{}}
local local_calls = {{}}
local osc52_should_fail = false
package.loaded["vim.ui.clipboard.osc52"] = {{
  copy = function()
    return function(lines)
      if osc52_should_fail then
        error("osc52 fail")
      end
      table.insert(osc52_calls, table.concat(lines, "\\n"))
    end
  end,
  paste = function()
    return function() return {{ "" }}, "v" end
  end,
}}
vim.g.clipboard = {{
  name = "test-stub",
  copy = {{
    ["+"] = function(lines) table.insert(local_calls, table.concat(lines, "\\n")) end,
    ["*"] = function(lines) table.insert(local_calls, table.concat(lines, "\\n")) end,
  }},
  paste = {{
    ["+"] = function() return {{ "" }}, "v" end,
    ["*"] = function() return {{ "" }}, "v" end,
  }},
}}

local env = require("core.env")
assert(env.herdr_scrollback == true, "expected herdr_scrollback=true")
assert(env.kitty_scrollback == false, "expected kitty_scrollback=false")
assert(env.scrollback_pager == true, "expected scrollback_pager=true")
assert(env.in_herdr == true, "expected in_herdr=true")
assert(env.in_kitty == false, "in_kitty must stay false inside Herdr")

local sb = require("core.scrollback")
local hc = require("core.herdr_clipboard")
local nav = require("core.nav")
local lines, spans = sb.parse_ansi_lines({{
  "\\27[1;38;2;255;128;0mHello\\27[0m 世界 \\27[38;5;196mred\\27[0m",
  "\\27]8;;https://herdr.dev\\7link\\27]8;;\\7 \\27[38:2::10:20:30mcolon\\27[m",
  "   ",
  "",
}})
assert(#lines == 2 and lines[1] == "Hello 世界 red" and lines[2] == "link colon")
assert(#spans[1] == 2 and spans[1][1][1] == 0 and spans[1][1][2] == 5)
assert(spans[1][2][1] == 13 and spans[1][2][2] == 16)
assert(#spans[2] == 1 and spans[2][1][1] == 5 and spans[2][1][2] == 10)

-- Dense truecolor stress fixture (> 2000 distinct styles) must stay within MAX_HL_GROUPS without E849.
local stress_lines = {{}}
for i = 0, 2200 do
  local r = i % 256
  local g = math.floor(i / 256) % 256
  local b = (i * 7) % 256
  table.insert(stress_lines, string.format("\\27[38;2;%d;%d;%dmX\\27[0m", r, g, b))
end
local stress_plain = sb.parse_ansi_lines(stress_lines)
assert(#stress_plain == 2201 and stress_plain[1] == "X" and stress_plain[2201] == "X")

-- Hints regex + clean_hint_text: Unicode paths, balanced parens in URLs, prose punctuation trimmed.
local sample = "See (https://herdr.dev/docs). Also https://en.wikipedia.org/wiki/Vim_(editor). Path /tmp/你好.txt， ~/文档/报告.md:12: sha deadbeef1234 ip 100.64.0.2:8080."
local found, pos = {{}}, 0
while true do
  local m = vim.fn.matchstrpos(sample, sb.HINTS_PATTERN, pos)
  if m[2] == -1 then break end
  table.insert(found, sb.clean_hint_text(m[1]))
  pos = m[3]
end
assert(#found == 6, vim.inspect(found))
assert(found[1] == "https://herdr.dev/docs", found[1])
assert(found[2] == "https://en.wikipedia.org/wiki/Vim_(editor)", found[2])
assert(found[3] == "/tmp/你好.txt", found[3])
assert(found[4] == "~/文档/报告.md:12", found[4])
assert(found[5] == "deadbeef1234", found[5])
assert(found[6] == "100.64.0.2:8080", found[6])

-- OSC 52 is always used inside Herdr even when DISPLAY/WAYLAND_DISPLAY are set
-- and SSH_CONNECTION is nil (e.g. desktop workstation server viewed from laptop
-- via Herdr multi-machine federation).
vim.env.SSH_CONNECTION = nil
vim.env.SSH_TTY = nil
vim.env.DISPLAY = ":0"
vim.env.WAYLAND_DISPLAY = "wayland-0"
local ok_c, used_osc = sb.copy_text("clip-payload")
assert(ok_c == true and used_osc == true)
assert(#osc52_calls == 1 and osc52_calls[1] == "clip-payload")
assert(#local_calls == 0)

-- Explicit opt-out (HERDR_SCROLLBACK_OSC52=0) routes to local + provider only.
vim.env.HERDR_SCROLLBACK_OSC52 = "0"
local ok_loc, used_osc_loc = sb.copy_text("local-payload")
assert(ok_loc == true and used_osc_loc == false)
assert(#local_calls == 1 and local_calls[1] == "local-payload")
assert(#osc52_calls == 1)
vim.env.HERDR_SCROLLBACK_OSC52 = nil

-- Clipboard failure must return ok=false so the popup stays open.
osc52_should_fail = true
local ok_fail = sb.copy_text("fail-payload")
assert(ok_fail == false)
osc52_should_fail = false

-- Shared Herdr clipboard setup configures OSC 52 copy and non-blocking unnamed paste.
assert(hc.setup() == true)
assert(vim.g.clipboard.name == "OSC 52 (Herdr)")
vim.fn.setreg('"', "unnamed-val", "v")
local pasted_lines, pasted_type = unpack(vim.g.clipboard.paste["+"]())
assert(pasted_lines[1] == "unnamed-val" and pasted_type == "v")
vim.g.clipboard.copy["+"]({{ "normal-nvim-yank" }})
assert(osc52_calls[#osc52_calls] == "normal-nvim-yank")

-- Outside Herdr (neither in_herdr nor herdr_scrollback), setup() is a no-op.
local prev_in_herdr, prev_sb = env.in_herdr, env.herdr_scrollback
env.in_herdr, env.herdr_scrollback = false, false
vim.g.clipboard = nil
assert(hc.setup() == false and vim.g.clipboard == nil)
-- Normal Neovim inside Herdr (in_herdr=true, herdr_scrollback=false) still enables OSC 52.
env.in_herdr = true
assert(hc.setup() == true and vim.g.clipboard.name == "OSC 52 (Herdr)")
env.in_herdr, env.herdr_scrollback = prev_in_herdr, prev_sb

-- Socket-based paste-back: exact text for "hello" and "--help" (no "-- " prefix!),
-- and refusal of multiline / control-byte selections (routed to clipboard instead).
assert(sb.send_to_active_pane("hello") == true)
assert(sb.send_to_active_pane("--help") == true)
local before_clip_count = #osc52_calls
assert(sb.send_to_active_pane("echo a\\necho b") == false)
assert(#osc52_calls == before_clip_count + 1 and osc52_calls[#osc52_calls] == "echo a\\necho b")
assert(sb.send_to_active_pane("bad\\3ctrl") == false)
assert(#osc52_calls == before_clip_count + 2 and osc52_calls[#osc52_calls] == "bad\\3ctrl")

-- Verify Kitty overlay scrollback backend: local + clipboard and stdin-safe kitten @ send-text.
vim.g.clipboard = {{
  name = "test-stub",
  copy = {{
    ["+"] = function(l) table.insert(local_calls, table.concat(l, "\\n")) end,
    ["*"] = function(l) table.insert(local_calls, table.concat(l, "\\n")) end,
  }},
  paste = {{
    ["+"] = function() return {{ "" }}, "v" end,
    ["*"] = function() return {{ "" }}, "v" end,
  }},
}}
vim.env.DOTFILES_SCROLLBACK_BACKEND = "kitty"
vim.env.DOTFILES_SCROLLBACK_KITTY_WINDOW_ID = "42"
vim.env.KITTY_LISTEN_ON = {json.dumps(f"unix:{fake_kitty_sock}")}
local ok_kc, used_osc_kc = sb.copy_text("kitty-local-copy")
assert(ok_kc == true and used_osc_kc == false)
assert(local_calls[#local_calls] == "kitty-local-copy")
assert(sb.send_to_active_pane("--literal \\\\n text") == true)
assert(sb.send_to_active_pane("line1\\nline2") == false)
assert(local_calls[#local_calls] == "line1\\nline2")
vim.env.DOTFILES_SCROLLBACK_BACKEND = nil

-- Verify core.nav live Kitty socket freshness check (fresh vs stale/missing).
local ptr = {json.dumps(str(kitty_sock_ptr))}
assert(nav.read_fresh_kitty_socket(2, ptr) == {json.dumps(f"unix:{fake_kitty_sock}")})
assert(nav.read_fresh_kitty_socket(-1, ptr) == nil)
assert(nav.read_fresh_kitty_socket(2, ptr .. ".missing") == nil)

-- Verify core.nav.resolve_herdr_bin rejects stale/deleted HERDR_BIN_PATH and falls back cleanly.
local prev_home, prev_hbin = vim.env.HOME, vim.env.HERDR_BIN_PATH
local valid_herdr = {json.dumps(str(helper_stubs / "herdr"))}
local fb_home = {json.dumps(str(fallback_home))}
local empty_h = {json.dumps(str(empty_home))}
local dead_h = {json.dumps(dead_herdr_path)}
vim.env.HOME = fb_home
vim.env.HERDR_BIN_PATH = valid_herdr
assert(nav.resolve_herdr_bin() == valid_herdr)
vim.env.HERDR_BIN_PATH = dead_h
assert(nav.resolve_herdr_bin() == fb_home .. "/.local/bin/herdr")
assert(nav.resolve_herdr_bin(dead_h) == fb_home .. "/.local/bin/herdr")
assert(nav.resolve_herdr_bin(valid_herdr) == valid_herdr)
vim.env.HOME = empty_h
assert(nav.resolve_herdr_bin() == "herdr")
vim.env.HOME, vim.env.HERDR_BIN_PATH = prev_home, prev_hbin

-- Verify Visual-Block (<C-v>) + $ preserves full trailing characters on longer lines,
-- and Shift+V preserves full lines without a stray trailing newline.
local sb_tmp = vim.fn.tempname()
vim.fn.writefile({{
  "\\27[32mabcdef\\27[0m",
  "\\27[33m1234567890\\27[0m",
  "\\27[34mxyz\\27[0m",
  "\\27[35m你好世界!\\27[0m",
}}, sb_tmp)
vim.env.HERDR_SCROLLBACK_FILE = sb_tmp
vim.env.HERDR_SCROLLBACK_PANE_ID = "w1:p1"
vim.defer_fn = function() end
sb.open()
local function assert_yank(row, col, seq, want)
  vim.fn.setreg('"', "")
  vim.api.nvim_win_set_cursor(0, {{ row, col }})
  vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes(seq .. "y", true, false, true), "tx", false)
  local got = vim.fn.getreg('"')
  assert(got == want, string.format("%s: want %q, got %q", seq, want, got))
  assert(osc52_calls[#osc52_calls] == want, "clipboard mismatch for " .. seq)
end
assert_yank(1, 0, "<C-v>2j$", "abcdef\\n1234567890\\nxyz")
assert_yank(1, 2, "<C-v>2j$", "cdef\\n34567890\\nz")
assert_yank(3, 0, "<C-v>2k$", "abcdef\\n1234567890\\nxyz")
assert_yank(1, 0, "<C-v>3j$", "abcdef\\n1234567890\\nxyz\\n你好世界!")
assert_yank(1, 0, "Vj$", "abcdef\\n1234567890")
vim.fn.delete(sb_tmp)

-- Verify 1:1 frozen-screen options, transparent Normal bg, and corner badge float.
assert(vim.wo.wrap == false, "expected nowrap in visual scrollback mode")
assert(vim.bo.tabstop == 8, "expected terminal 8-col tabstop")
assert(vim.wo.scrolloff == 0, "expected scrolloff=0")
assert(vim.wo.winbar == "", "expected empty winbar")
assert(vim.o.laststatus == 0, "expected laststatus=0")
local norm_hl = vim.api.nvim_get_hl(0, {{ name = "Normal", link = false }})
assert(norm_hl.bg == nil, "expected transparent Normal bg, got: " .. vim.inspect(norm_hl))
assert(sb._active_pager and sb._active_pager.badge_win and vim.api.nvim_win_is_valid(sb._active_pager.badge_win))
local badge_text = vim.api.nvim_buf_get_lines(sb._active_pager.badge_buf, 0, -1, false)[1] or ""
assert(badge_text:find("g%? help") ~= nil, "expected g? help hint in badge, got: " .. badge_text)
assert(badge_text:find("ALL") == nil, "single-screen badge should omit ALL, got: " .. badge_text)

-- Verify Kitty wrap-marker parsing (\\r soft-wrap vs \\r\\n hard break, trailing blank rows).
local kw_lines, kw_wraps = sb.split_kitty_wrapped("\\27[mAAA\\r\\27[mBBB\\r\\n\\27[mCCC\\r\\n\\r\\n\\r")
assert(#kw_lines == 5, vim.inspect(kw_lines))
assert(kw_wraps[1] == true and kw_wraps[2] == false and kw_wraps[3] == false and kw_wraps[4] == false and kw_wraps[5] == false, vim.inspect(kw_wraps))

-- Verify Herdr bottom-up soft-wrap alignment (wrapped URL, CJK trailing-space wrap,
-- top truncation extra history, and 1-line tail output race).
local vis_sample = {{
  "https://example.com/very/",
  "long/path/page",
  "123456789 ",
  "中文结尾",
  "hard-line",
  "race-extra-tail",
}}
local unwrap_sample = {{
  "older-truncated-top-line",
  "https://example.com/very/long/path/page",
  "123456789中文结尾",
  "hard-line",
}}
local det = sb.detect_soft_wraps(vis_sample, unwrap_sample)
assert(det[1] == true and det[2] == false, vim.inspect(det))
assert(det[3] == true and det[4] == false, vim.inspect(det))
assert(det[5] == false and det[6] == false, vim.inspect(det))

-- Verify `strip_ansi_lines` strips SGR, OSC, CSI, DCS, CR, and C0 controls without touching highlights.
local stripped = sb.strip_ansi_lines({{
  "\\27[34msee https://herdr.dev/very/\\27[0m\\27]8;;https://herdr.dev\\7link\\27]8;;\\27\\\\\\r",
  "\\27Pignored\\27\\\\\\27[?2026hplain\\x07text",
}})
assert(stripped[1] == "see https://herdr.dev/very/link", vim.inspect(stripped))
assert(stripped[2] == "plaintext", vim.inspect(stripped))

-- Verify soft-wrapped visual yank (v/V joins soft wraps, <C-v> keeps block, yy copies full logical line),
-- wrapped URL hint extraction, `gw` view toggle, and `g?` help popup — using an ANSI-colored
-- `recent-unwrapped --ansi` companion file (matching Herdr's passive alt-screen-safe read).
local wrap_tmp = vim.fn.tempname()
local unwrap_tmp = vim.fn.tempname()
vim.fn.writefile({{
  "\\27[34msee https://herdr.dev/very/\\27[0m",
  "\\27[34mlong/wrapped/url\\27[0m end",
  "second-hard-line",
}}, wrap_tmp)
vim.fn.writefile({{
  "\\27[34msee https://herdr.dev/very/long/wrapped/url\\27[0m end",
  "\\27[32msecond-hard-line\\27[0m",
}}, unwrap_tmp)
vim.env.HERDR_SCROLLBACK_FILE = wrap_tmp
vim.env.HERDR_SCROLLBACK_UNWRAPPED_FILE = unwrap_tmp
vim.env.DOTFILES_SCROLLBACK_COLORS = vim.json.encode({{
  bg = "#eff1f5",
  fg = "#4c4f69",
  sel_bg = "#acb0be",
  sel_fg = "#4c4f69",
  c4 = "#1e66f5",
}})
sb.open()
local pal = sb.resolve_palette()
assert(pal.is_light == true and pal.ansi[4] == "#1e66f5" and pal.sel_bg == "#acb0be", vim.inspect(pal))
local vis_hl = vim.api.nvim_get_hl(0, {{ name = "DotfilesScrollbackVisual", link = false }})
assert(vis_hl.bg == 0xacb0be, vim.inspect(vis_hl))

-- Linewise visual across wrapped rows joins row 1 + row 2 without newline, keeps hard newline before row 3.
assert_yank(1, 0, "Vj", "see https://herdr.dev/very/long/wrapped/url end")
assert_yank(1, 0, "V2j", "see https://herdr.dev/very/long/wrapped/url end\\nsecond-hard-line")
-- Visual-Block across wrapped rows stays rectangular (keeps newline).
assert_yank(1, 0, "<C-v>j3l", "see \\nlong")
-- Normal `yy` on row 2 copies the entire logical unwrapped line (row 1 + row 2).
vim.fn.setreg('"', "")
vim.api.nvim_win_set_cursor(0, {{ 2, 0 }})
vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("yy", true, false, true), "tx", false)
assert(vim.fn.getreg('"') == "see https://herdr.dev/very/long/wrapped/url end", vim.fn.getreg('"'))

-- Hints extraction on wrapped URL returns the complete unwrapped URL.
local wrapped_hint = sb.extract_flash_match(
  vim.api.nvim_get_current_buf(),
  {{ pos = {{ 1, 4 }}, end_pos = {{ 1, 26 }} }},
  sb._active_pager
)
assert(wrapped_hint == "https://herdr.dev/very/long/wrapped/url", wrapped_hint)

-- `gw` toggles to unwrapped logical view (2 lines, wrap=true) and back (3 lines, wrap=false).
vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("gw", true, false, true), "tx", false)
assert(sb._active_pager.view_mode == "unwrapped" and vim.wo.wrap == true and vim.api.nvim_buf_line_count(0) == 2)
vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("gw", true, false, true), "tx", false)
assert(sb._active_pager.view_mode == "visual" and vim.wo.wrap == false and vim.api.nvim_buf_line_count(0) == 3)

-- `g?` opens and closes the keymap cheatsheet popup without closing the pager.
vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("g?", true, false, true), "tx", false)
assert(sb._active_pager.help_win and vim.api.nvim_win_is_valid(sb._active_pager.help_win))
vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("g?", true, false, true), "tx", false)
assert(sb._active_pager.help_win == nil)

-- Light background fallback without Kitty colors or terminal_color_N must NOT fall back to dark Rose Pine.
vim.env.DOTFILES_SCROLLBACK_COLORS = nil
for i = 0, 15 do vim.g["terminal_color_" .. i] = nil end
vim.o.background = "light"
local light_pal = sb.resolve_palette()
assert(light_pal.is_light == true and light_pal.ansi[0] ~= "#1f1d2e", vim.inspect(light_pal))

-- Tall scrollable buffer shows BOTTOM at bottom and TOP at top (never BOT/ALL).
local tall_tmp = vim.fn.tempname()
local tall_lines = {{}}
for i = 1, 80 do
  table.insert(tall_lines, "line-" .. i)
end
vim.fn.writefile(tall_lines, tall_tmp)
vim.env.HERDR_SCROLLBACK_FILE = tall_tmp
vim.env.HERDR_SCROLLBACK_UNWRAPPED_FILE = nil
sb.open()
local bot_badge = vim.api.nvim_buf_get_lines(sb._active_pager.badge_buf, 0, -1, false)[1] or ""
assert(bot_badge:find("BOTTOM") ~= nil and bot_badge:find("ALL") == nil, "expected BOTTOM badge, got: " .. bot_badge)
vim.fn.winrestview({{ topline = 1, lnum = 1, col = 0 }})
vim.api.nvim_exec_autocmds("WinScrolled", {{}})
vim.wait(20, function() return false end)
local top_badge = vim.api.nvim_buf_get_lines(sb._active_pager.badge_buf, 0, -1, false)[1] or ""
assert(top_badge:find("TOP") ~= nil, "expected TOP badge, got: " .. top_badge)
vim.fn.delete(tall_tmp)

-- Verify CJK wide-glyph padding space is stripped on soft-wrap rejoin while
-- genuine trailing ASCII spaces are preserved.
local cjk_sw, cjk_trim = sb.detect_soft_wraps(
  {{ "你好世界 ", "继续输入", "hello ", "world" }},
  {{ "你好世界继续输入", "hello world" }}
)
assert(cjk_sw[1] == true and cjk_sw[2] == false and cjk_sw[3] == true and cjk_sw[4] == false, vim.inspect(cjk_sw))
assert(cjk_trim[1] == true and cjk_trim[3] == nil, vim.inspect(cjk_trim))
local cjk_idx = sb.build_logical_index(
  {{ "你好世界 ", "继续输入", "hello ", "world" }},
  {{ {{ {{ 0, #"你好世界 ", "HlA" }} }}, {{}}, {{}}, {{}} }},
  cjk_sw,
  cjk_trim
)
assert(cjk_idx.unwrapped_lines[1] == "你好世界继续输入", vim.inspect(cjk_idx.unwrapped_lines))
assert(cjk_idx.unwrapped_lines[2] == "hello world", vim.inspect(cjk_idx.unwrapped_lines))
assert(cjk_idx.unwrapped_spans[1][1][2] == #"你好世界", vim.inspect(cjk_idx.unwrapped_spans))
assert(
  sb.join_soft_wrapped_selection("你好世界 \\n继续输入", 1, 2, cjk_sw, "v", cjk_trim) == "你好世界继续输入"
)
assert(
  sb.join_soft_wrapped_selection("hello \\nworld", 3, 4, cjk_sw, "v", cjk_trim) == "hello world"
)

-- Verify `HERDR_SCROLLBACK_PLAIN=1` strips ANSI colors without highlight spans.
local plain_tmp = vim.fn.tempname()
vim.fn.writefile({{ "\\27[32msee https://herdr.dev/very/\\27[0m" }}, plain_tmp)
vim.env.HERDR_SCROLLBACK_FILE = plain_tmp
vim.env.HERDR_SCROLLBACK_UNWRAPPED_FILE = nil
vim.env.HERDR_SCROLLBACK_PLAIN = "1"
sb.open()
assert(sb._active_pager.visual_lines[1] == "see https://herdr.dev/very/", vim.inspect(sb._active_pager.visual_lines))
assert(#(sb._active_pager.visual_spans[1] or {{}}) == 0, vim.inspect(sb._active_pager.visual_spans))
vim.env.HERDR_SCROLLBACK_PLAIN = nil
vim.fn.delete(plain_tmp)

-- Deep reload (`R`) performs a single plain-text `recent` harvest plus a passive
-- `--source recent-unwrapped --ansi` companion read (never harvesting alt-screen twice).
local reload_log = {json.dumps(str(helper_log))}
vim.fn.writefile({{}}, reload_log)
vim.env.HERDR_SCROLLBACK_BIN = {json.dumps(str(helper_stubs / "herdr"))}
vim.env.HERDR_SCROLLBACK_LINES = "50000"
vim.env.HELPER_LOG = reload_log
vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("R", true, false, true), "tx", false)
local reload_calls = vim.fn.readfile(reload_log)
assert(#reload_calls == 2, vim.inspect(reload_calls))
assert(reload_calls[1] == "READ:pane read w1:p1 --source recent --lines 50000", vim.inspect(reload_calls))
assert(reload_calls[2] == "READ:pane read w1:p1 --source recent-unwrapped --ansi --lines 50000", vim.inspect(reload_calls))

vim.fn.delete(wrap_tmp)
vim.fn.delete(unwrap_tmp)
vim.env.HERDR_SCROLLBACK_UNWRAPPED_FILE = nil
assert(type(nav.setup) == "function")
""", encoding="utf-8")

            nvim_env = {
                **os.environ,
                "PATH": f"{kitten_stub_dir}:{os.environ.get('PATH', '')}",
                "HERDR_ENV": "1",
                "HERDR_SCROLLBACK_PAGER": "1",
                "HERDR_SCROLLBACK_PANE_ID": "w1:p1",
                "HERDR_SOCKET_PATH": str(sock_path),
                "KITTY_WINDOW_ID": "99",
                "SSH_CONNECTION": "127.0.0.1 1 127.0.0.1 22",
            }
            nvim_res = subprocess.run(
                ["nvim", "-i", "NONE", "-l", str(lua_test)],
                env=nvim_env,
                capture_output=True,
                text=True,
                check=False,
            )
            assert nvim_res.returncode == 0, f"nvim -l failed ({nvim_res.returncode}):\n{nvim_res.stdout}\n{nvim_res.stderr}"
            assert len(received_requests) == 2, f"expected exactly 2 safe socket pastes, got: {received_requests}"
            assert received_requests[0]["method"] == "pane.send_text"
            assert received_requests[0]["params"] == {"pane_id": "w1:p1", "text": "hello"}
            assert received_requests[1]["params"] == {"pane_id": "w1:p1", "text": "--help"}
            kitten_out = kitten_log.read_text(encoding="utf-8").splitlines()
            assert kitten_out == [
                f"ARGS:@ --to unix:{fake_kitty_sock} send-text --match id:42 --stdin --bracketed-paste=auto",
                "STDIN:--literal \\n text",
            ], kitten_out
        finally:
            stop_server.set()
            srv.close()
            thread.join(timeout=2)

    # A theme switch must not rewrite Kitty's base config or reset window font sizes.
    kitty_conf = (ROOT / "private_dot_config/kitty/kitty.conf.tmpl").read_text(encoding="utf-8")
    assert ".theme" not in kitty_conf
    kitty_lines = [" ".join(line.split()) for line in kitty_conf.splitlines() if line.strip()]
    for setting in (
        "auto_reload_config -1",
        "draw_minimal_borders yes",
        "window_border_width 0.5pt",
        "window_padding_width 4",
        "inactive_text_alpha 1.0",
    ):
        assert setting in kitty_lines, f"kitty.conf missing {setting!r}"
    assert kitty_lines[-1] == "globinclude kitty.local.conf"

    # Verify Kitty orthogonal keymap + dotfiles_bridge.py integration.
    for required in (
        "map ctrl+h kitten dotfiles_bridge.py nav left",
        "map ctrl+j kitten dotfiles_bridge.py nav down",
        "map ctrl+k kitten dotfiles_bridge.py nav up",
        "map ctrl+l kitten dotfiles_bridge.py nav right",
        "map kitty_mod+h neighboring_window left",
        "map kitty_mod+j neighboring_window down",
        "map kitty_mod+k neighboring_window up",
        "map kitty_mod+l neighboring_window right",
        "map kitty_mod+a launch --location=vsplit --cwd=current",
        "map kitty_mod+d launch --location=hsplit --cwd=current",
        "map kitty_mod+y layout_action rotate",
        "map kitty_mod+z toggle_layout stack",
        "map ctrl+alt+h kitten dotfiles_bridge.py scrollback",
        "map ctrl+alt+/ kitten dotfiles_bridge.py scrollback --search",
    ):
        assert required in kitty_conf, f"kitty.conf missing {required!r}"
    for forbidden in ("kitty_scrollback_nvim", "IN_HERDR", "IS_VIM", "map ctrl+a ", "ctrl+f2", "ctrl+f3"):
        assert forbidden not in kitty_conf, f"kitty.conf must not retain {forbidden!r}"

    # Sourcing a new tmux theme must not override the status bar layout.
    tmux_dir = ROOT / "private_dot_config/tmux"
    tmux_conf = (tmux_dir / "tmux.conf.tmpl").read_text(encoding="utf-8").strip().splitlines()
    tmux_theme = (tmux_dir / "current-theme.conf.tmpl").read_text(encoding="utf-8")
    theme_options = {line.split()[2] for line in tmux_theme.splitlines() if line.startswith("set ")}
    for setting in (
        "set -g status on",
        "set -g status-position bottom",
        "set -g status-interval 5",
        "set -g status-justify left",
        "set -g status-left-length 40",
        "set -g status-right-length 40",
        'set -g window-status-separator " "',
        'set -gw window-status-format " #I:#W "',
        'set -gw window-status-current-format " #I:#W "',
    ):
        assert setting in tmux_conf, f"tmux.conf missing {setting!r}"
        assert setting.split()[2] not in theme_options, f"tmux theme must not own {setting!r}"
    assert tmux_conf[-1] == 'source-file -q "{{ .chezmoi.homeDir }}/.config/tmux/tmux.local.conf"'

    # Both plugin setups must run before applying the selected colorscheme.
    pack = (ROOT / "private_dot_config/nvim/lua/config/pack.lua").read_text(encoding="utf-8")
    setup = pack[:pack.index("vim.cmd.colorscheme(")]
    catppuccin = setup.split('require("catppuccin").setup({', 1)[1].split("})", 1)[0]
    assert "term_colors = true" in catppuccin and "auto_integrations = false" in catppuccin
    integrations = catppuccin.split("integrations = {", 1)[1]
    for plugin in ("blink_cmp", "flash", "fzf", "markview", "which_key", "treesitter"):
        assert f"{plugin} = true" in integrations, f"missing Catppuccin integration: {plugin}"
    lsp = integrations.split("native_lsp = {", 1)[1]
    assert "enabled = true" in lsp
    for diagnostic in ("errors", "hints", "warnings", "information"):
        assert f'{diagnostic} = {{ "undercurl" }}' in lsp, diagnostic
    assert 'if present["rose-pine"] then' in setup and 'require("rose-pine").setup({' in setup

    # fcitx5 Hint Trigger must not intercept Ctrl+Alt+h (scrollback pager shortcut).
    fcitx_kb = (ROOT / "private_dot_config/private_fcitx5/private_conf/keyboard.conf").read_text(encoding="utf-8")
    assert "0=Control+Alt+H" not in fcitx_kb, fcitx_kb
    assert "0=Control+Alt+Shift+H" in fcitx_kb, fcitx_kb

print("Herdr theme, keybinding merge, conflict handling, helper scripts, Kitty bridge, Neovim nav/pager, and reload checks passed.")
