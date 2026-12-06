#!/usr/bin/env python3
"""Check Herdr config merge, theme switches, helper scripts, and Neovim pager."""

import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import threading
import tomllib

ROOT = Path(__file__).resolve().parents[1]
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
        nav_cmds = managed_cmds[2:]
        assert all(c["type"] == "plugin_action" for c in nav_cmds), nav_cmds
        assert [c["command"] for c in nav_cmds] == [
            "dotfiles.herdr-nav.left",
            "dotfiles.herdr-nav.down",
            "dotfiles.herdr-nav.up",
            "dotfiles.herdr-nav.right",
        ], nav_cmds

        # Repeated apply must be byte-for-byte idempotent.
        subprocess.run(command + ["apply", "--exclude", "scripts", str(target)], check=True)
        assert target.read_text() == first, variant

        # Local validation uses the real binary without contacting any server.
        if herdr_check_bin:
            subprocess.run([herdr_check_bin, "config", "check"], check=True,
                           env={**os.environ, "HERDR_CONFIG_PATH": str(target)}, capture_output=True)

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
    # report what was skipped, and still pass real `herdr config check`.
    conflict_raw = '''[keys]
prefix = "ctrl+a"
[[keys.command]]
key = "ctrl+h"
type = "shell"
command = "echo custom-left"
[[keys.command]]
key = "prefix+e"
type = "popup"
command = "echo custom-edit"
'''
    conflict_res = subprocess.run(["sh", "-c", script], input=conflict_raw, text=True, capture_output=True, check=True)
    assert "skipped managed shortcut" in conflict_res.stderr, conflict_res.stderr
    conflict_parsed = tomllib.loads(conflict_res.stdout)
    conflict_cmds = conflict_parsed["keys"]["command"]
    assert conflict_cmds[0]["command"] == "echo custom-left"
    assert conflict_cmds[1]["command"] == "echo custom-edit"
    managed_conflict_cmds = {c["description"]: c for c in conflict_cmds[2:]}
    assert "dotfiles: focus pane or nvim left" not in managed_conflict_cmds
    assert managed_conflict_cmds["dotfiles: scrollback pager"]["key"] == "ctrl+shift+h"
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
        assert (".config/herdr/config.toml" in managed) == in_dev, machine
        assert (".local/libexec/dotfiles/herdr-nav-plugin/herdr-plugin.toml" in managed) == in_dev, machine
        assert (".local/libexec/dotfiles/herdr-nav-plugin/nav.sh" in managed) == in_dev, machine
        assert (".local/libexec/dotfiles/herdr-scrollback-pager" in managed) == in_dev, machine

    # Exercise theme reload without contacting a user's running Herdr server.
    stubs = base / "bin"
    stubs.mkdir()
    (stubs / "chezmoi").write_text('''#!/bin/sh
while [ "$1" = "--config" ] || [ "$1" = "--config-format" ]; do
    shift 2
done
case "$1" in
execute-template) echo 'rose-pine catppuccin-mocha' ;;
apply) echo apply >> "$THEME_TEST_LOG" ;;
diff) echo diff >> "$THEME_TEST_LOG" ;;
*) exit 1 ;;
esac
''')
    (stubs / "herdr").write_text('''#!/bin/sh
test "$*" = "server reload-config" || exit 2
echo reload >> "$THEME_TEST_LOG"
exit "${THEME_TEST_RELOAD_STATUS:-0}"
''')
    for stub in stubs.iterdir():
        stub.chmod(0o755)
    log = base / "theme.log"
    environment = {**os.environ, "HOME": str(home), "CHEZMOI_CONFIG_FILE": str(config),
                   "PATH": str(stubs) + os.pathsep + os.environ["PATH"], "THEME_TEST_LOG": str(log)}
    environment.pop("KITTY_WINDOW_ID", None)
    for status in ("0", "1"):
        config.write_text('[data]\ntheme = "rose-pine"\n')
        log.write_text("")
        result = subprocess.run(["bash", str(ROOT / "dot_local/libexec/dotfiles/executable_theme"), "catppuccin-mocha"],
                                env={**environment, "THEME_TEST_RELOAD_STATUS": status},
                                text=True, capture_output=True, check=True)
        assert log.read_text().splitlines() == ["apply", "reload"]
        assert ("reloaded herdr" in result.stdout) == (status == "0")
    config.write_text('[data]\ntheme = "rose-pine"\n')
    log.write_text("")
    subprocess.run(["bash", str(ROOT / "dot_local/libexec/dotfiles/executable_theme"), "--dry-run", "catppuccin-mocha"],
                   env=environment, text=True, capture_output=True, check=True)
    assert log.read_text().splitlines() == ["diff"]
    assert tomllib.loads(config.read_text())["data"]["theme"] == "rose-pine"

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
    printf '\\033[32mhello\\033[0m\\n'
    exit 0
fi
printf 'HERDR:%s\\n' "$*" >> "$HELPER_LOG"
''')
    (helper_stubs / "nvim").write_text('''#!/bin/sh
printf 'NVIM:pager=%s:search=%s:pane=%s:exists=%s:args=%s\\n' \
    "$HERDR_SCROLLBACK_PAGER" "$HERDR_SCROLLBACK_SEARCH" "$HERDR_SCROLLBACK_PANE_ID" \
    "$(test -f "$HERDR_SCROLLBACK_FILE" && echo 1 || echo 0)" "$*" >> "$HELPER_LOG"
printf 'TMPFILE:%s\\n' "$HERDR_SCROLLBACK_FILE" >> "$HELPER_LOG"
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

    # Validate the real herdr-plugin.toml manifest via `herdr plugin link` in an isolated HOME,
    # and confirm run_after_93-herdr-plugins.sh.tmpl renders empty once linked so `chezmoi verify`
    # and `dotfiles doctor` report zero drift.
    if herdr_check_bin:
        plug_home = base / "plug-home"
        plug_dir = plug_home / ".local/libexec/dotfiles/herdr-nav-plugin"
        plug_dir.mkdir(parents=True)
        shutil.copyfile(ROOT / "dot_local/libexec/dotfiles/herdr-nav-plugin/herdr-plugin.toml", plug_dir / "herdr-plugin.toml")
        shutil.copyfile(ROOT / "dot_local/libexec/dotfiles/herdr-nav-plugin/executable_nav.sh", plug_dir / "nav.sh")
        (plug_dir / "nav.sh").chmod(0o755)
        iso_env = {"HOME": str(plug_home), "XDG_CONFIG_HOME": str(plug_home / ".config"), "PATH": os.environ["PATH"]}
        plug_cfg = base / "plug-chezmoi.toml"
        plug_cfg.write_text('[data]\nmachine = "workstation"\ntheme = "rose-pine"\n')
        plug_cz = ["chezmoi", "--source", str(ROOT), "--destination", str(plug_home),
                   "--config", str(plug_cfg), "--persistent-state", str(base / "plug-state.boltdb")]
        hook_tmpl = str(ROOT / ".chezmoiscripts/run_after_93-herdr-plugins.sh.tmpl")

        # Before linking: template renders the link script.
        before_render = subprocess.check_output(
            plug_cz + ["execute-template", "--file", hook_tmpl], env=iso_env, text=True
        )
        assert "herdr plugin link" in before_render, before_render

        subprocess.run([herdr_check_bin, "plugin", "link", str(plug_dir)], env=iso_env, check=True, capture_output=True)
        subprocess.run([herdr_check_bin, "plugin", "link", str(plug_dir)], env=iso_env, check=True, capture_output=True)

        # After linking: template renders empty, and chezmoi status reports no pending 93-herdr-plugins.sh.
        after_render = subprocess.check_output(
            plug_cz + ["execute-template", "--file", hook_tmpl], env=iso_env, text=True
        )
        assert after_render.strip() == "", f"expected empty script once linked, got:\n{after_render}"
        status_out = subprocess.check_output(
            plug_cz + ["status", "--include", "scripts"], env=iso_env, text=True
        )
        assert "93-herdr-plugins.sh" not in status_out, status_out

        # Stale registry (e.g. disabled or outdated contexts) re-arms self-healing.
        reg_path = plug_home / ".config/herdr/plugins.json"
        reg_data = json.loads(reg_path.read_text())
        reg_data[0]["enabled"] = False
        reg_path.write_text(json.dumps(reg_data))
        stale_render = subprocess.check_output(
            plug_cz + ["execute-template", "--file", hook_tmpl], env=iso_env, text=True
        )
        assert "herdr plugin link" in stale_render, stale_render

    # Scrollback pager passes unwrapped ANSI output to `nvim -n -i NONE` and cleans up its temp file.
    helper_log.write_text("")
    subprocess.run(
        [str(ROOT / "dot_local/libexec/dotfiles/executable_herdr-scrollback-pager"), "--search", "--lines", "1234"],
        env=helper_env,
        check=True,
    )
    pager_lines = helper_log.read_text().splitlines()
    assert pager_lines[0] == "READ:pane read w1:p2 --source recent-unwrapped --ansi --lines 1234", pager_lines
    assert pager_lines[1] == "NVIM:pager=1:search=1:pane=w1:p2:exists=1:args=-n -i NONE", pager_lines
    tmp_path = Path(pager_lines[2].removeprefix("TMPFILE:"))
    assert not tmp_path.exists(), f"scrollback temp file leaked: {tmp_path}"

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
                except socket.timeout:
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
                        resp = json.dumps({"id": req.get("id", ""), "result": {}}) + "\n"
                        conn.sendall(resp.encode("utf-8"))

        thread = threading.Thread(target=serve_mock_herdr, daemon=True)
        thread.start()
        try:
            lua_test = base / "test_herdr_scrollback.lua"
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
assert(env.scrollback_pager == true, "expected scrollback_pager=true")
assert(env.in_herdr == true, "expected in_herdr=true")
assert(env.in_kitty == false, "in_kitty must stay false inside Herdr")

local sb = require("core.herdr_scrollback")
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

-- Single-transport remote clipboard (SSH_CONNECTION set -> OSC 52 only, never double-sent).
local ok_c, used_osc = sb.copy_text("clip-payload")
assert(ok_c == true and used_osc == true)
assert(#osc52_calls == 1 and osc52_calls[1] == "clip-payload")
assert(#local_calls == 0)

-- Single-transport local clipboard (DISPLAY set, no SSH -> + provider only, no duplicate OSC 52).
vim.env.SSH_CONNECTION = nil
vim.env.SSH_TTY = nil
vim.env.DISPLAY = ":0"
local ok_loc, used_osc_loc = sb.copy_text("local-payload")
assert(ok_loc == true and used_osc_loc == false)
assert(#local_calls == 1 and local_calls[1] == "local-payload")
assert(#osc52_calls == 1)
vim.env.SSH_CONNECTION = "127.0.0.1 1 127.0.0.1 22"

-- Clipboard failure must return ok=false so the popup stays open.
osc52_should_fail = true
local ok_fail = sb.copy_text("fail-payload")
assert(ok_fail == false)
osc52_should_fail = false

-- Socket-based paste-back: exact text for "hello" and "--help" (no "-- " prefix!),
-- and refusal of multiline / control-byte selections (routed to clipboard instead).
assert(sb.send_to_active_pane("hello") == true)
assert(sb.send_to_active_pane("--help") == true)
local before_clip_count = #osc52_calls
assert(sb.send_to_active_pane("echo a\\necho b") == false)
assert(#osc52_calls == before_clip_count + 1 and osc52_calls[#osc52_calls] == "echo a\\necho b")
assert(sb.send_to_active_pane("bad\\3ctrl") == false)
assert(#osc52_calls == before_clip_count + 2 and osc52_calls[#osc52_calls] == "bad\\3ctrl")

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
assert(type(require("core.herdr_nav").setup) == "function")
""", encoding="utf-8")

            nvim_env = {
                **os.environ,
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
        finally:
            stop_server.set()
            srv.close()
            thread.join(timeout=2)

print("Herdr theme, keybinding merge, conflict handling, helper scripts, Neovim pager, and reload checks passed.")
