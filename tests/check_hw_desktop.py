"""Offline unit tests for desktop hardware.d providers (keymap and logid)."""

from __future__ import annotations

import ast
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PROVIDERS_DIR = ROOT / "dot_local/libexec/dotfiles/hardware.d"
KEYMAP_PROVIDER = PROVIDERS_DIR / "executable_keymap"
LOGID_PROVIDER = PROVIDERS_DIR / "executable_logid"

sys.path.insert(0, str(ROOT / "tests"))
from check_repo_invariants import PERSONAL_NAME_RE

VALID_ID_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")
VALID_STATES = {"on", "off", "warn", "error", "info", "muted"}
VALID_ACTION_KEYS = {"toggle", "restart", "edit", "sync"}
VALID_ACTION_MODES = {"background", "foreground", "refresh", "sync", "edit"}
VALID_PAUSE_MODES = {"never", "on_error", "always"}
MAX_STATUS_BYTES = 262_144

SAMPLE_KEYD_CONFIG = """\
[ids]
*
-046d:b023   # MX Master 3
-k:0853:0100 # Hardware HHKB
-m:1234:5678:abcd1234
-ABCD:EF01   # Uppercase hex normalized
-invalid:123
-123g:5678
# -aaaa:bbbb

[main]
-9999:9999
capslock = layer(control)
rightcontrol = layer(hhkb_fn)
"""

SAMPLE_INPUT_DEVICES = """\
I: Bus=0019 Vendor=0000 Product=0001 Version=0000
N: Name="Power Button"
H: Handlers=kbd event1
B: KEY=8000 10000000000000 0

I: Bus=0011 Vendor=0001 Product=0001 Version=ab83
N: Name="AT Translated Set 2 keyboard"
H: Handlers=sysrq kbd event3 leds
B: KEY=402000007 ff803078f800d001 feffffdfffcfffff fffffffffffffffe

I: Bus=0003 Vendor=1a81 Product=2038 Version=0111
N: Name="USB Keyboard USB Keyboard"
H: Handlers=sysrq kbd event8 leds
B: KEY=1000000000007 ff9f207ac14057ff febeffdfffefffff fffffffffffffffe

I: Bus=0003 Vendor=1a81 Product=2038 Version=0111
N: Name="USB Keyboard USB Keyboard"
H: Handlers=kbd event9
B: KEY=3f00733fff 0 0 483ffff17aff32d bfd4444600000000 1 130ff38b17d000 7fe77bfad9415fed 81beffcd01cfffff febffbffdffffffe

I: Bus=0003 Vendor=0853 Product=0100 Version=0111
N: Name="PFU Limited HHKB"
H: Handlers=sysrq kbd event10 leds
B: KEY=1000000000007 ff9f207ac14057ff febeffdfffefffff fffffffffffffffe

I: Bus=0005 Vendor=046d Product=b023 Version=0015
N: Name="Logitech Wireless Mouse MX Master 3"
H: Handlers=sysrq kbd mouse2 event24
B: KEY=ffff0000 1000000000007 ff800000000007ff febeffdfffefffff fffffffffffffffe

I: Bus=0003 Vendor=2222 Product=3333 Version=0001
N: Name="Wireless Radio Switch"
H: Handlers=kbd rfkill event26
B: KEY=ffffffffffffffff fffffffffffffffe

I: Bus=0003 Vendor=4444 Product=5555 Version=0001
N: Name="Partial Keypad"
H: Handlers=kbd event27
B: KEY=0000007f83ff0000

I: Bus=0000 Vendor=0000 Product=0000 Version=0000
N: Name="keyd virtual keyboard"
H: Handlers=sysrq kbd event25 leds
B: KEY=ffffffffffffffff fffffffffffffffe
"""


def write_stub(path: Path, body: str) -> None:
    path.write_text("#!/bin/sh\n" + body, encoding="utf-8")
    path.chmod(0o755)


def base_env(stub_dir: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        "PATH": f"{stub_dir}:/usr/bin:/bin",
        "HOME": str(stub_dir),
        "LANG": "C.UTF-8",
    }
    if extra:
        env.update(extra)
    return env


def run_provider(
    script: Path,
    args: list[str],
    env: dict[str, str],
) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        [sys.executable, str(script), *args],
        env=env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        timeout=5,
        check=False,
    )


def validate_v1_status(raw_stdout: bytes, expected_id: str) -> dict:
    assert len(raw_stdout) <= MAX_STATUS_BYTES, f"stdout exceeded 256 KiB: {len(raw_stdout)}"
    payload = json.loads(raw_stdout.decode("utf-8"))
    assert isinstance(payload, dict)
    assert payload.get("schema_version") == 1
    assert payload.get("id") == expected_id
    assert VALID_ID_RE.match(payload["id"])
    for key in ("title", "state_label", "heading", "subtitle", "cli_summary"):
        assert isinstance(payload.get(key), str), f"missing/non-str {key}: {payload!r}"
    assert payload.get("state") in VALID_STATES, payload.get("state")

    edit_path = payload.get("edit_path")
    if edit_path is not None:
        assert isinstance(edit_path, str) and edit_path
        assert not edit_path.startswith("/")
        assert "\0" not in edit_path
        assert ".." not in Path(edit_path).parts
        assert (ROOT / edit_path).is_file(), f"edit_path does not exist in repo: {edit_path}"

    rows = payload.get("rows")
    assert isinstance(rows, list)
    for row in rows:
        assert isinstance(row, dict)
        rtype = row.get("type")
        if rtype == "kv":
            assert isinstance(row.get("key"), str) and isinstance(row.get("value"), str)
        elif rtype == "section":
            assert isinstance(row.get("title"), str)
        elif rtype in {"text", "dim", "warn", "error"}:
            assert isinstance(row.get("text"), str)
        elif rtype == "device":
            for dk in ("id", "name", "status", "hint"):
                assert isinstance(row.get(dk), str)
            assert row.get("state") in VALID_STATES
        else:
            raise AssertionError(f"invalid row type: {row!r}")

    actions = payload.get("actions")
    assert isinstance(actions, list)
    for act in actions:
        assert isinstance(act, dict)
        assert isinstance(act.get("id"), str) and VALID_ID_RE.match(act["id"])
        assert act.get("key") in VALID_ACTION_KEYS
        assert isinstance(act.get("label"), str) and act["label"]
        assert act.get("mode") in VALID_ACTION_MODES
        if "pause" in act:
            assert act["pause"] in VALID_PAUSE_MODES
        if act["mode"] == "edit":
            assert edit_path is not None

    assert isinstance(payload.get("data"), dict)
    return payload


def test_static_security_and_invariants() -> None:
    stdlib_names = set(sys.stdlib_module_names)
    for script in (KEYMAP_PROVIDER, LOGID_PROVIDER):
        assert script.is_file(), f"missing {script}"
        st = script.stat()
        assert stat.S_ISREG(st.st_mode), f"{script} must be a regular file"
        assert (st.st_mode & 0o100) != 0, f"{script} must be owner-executable"
        assert (st.st_mode & 0o002) == 0, (
            f"{script} must not be world-writable (mode {oct(st.st_mode & 0o777)})"
        )
        rel = script.relative_to(ROOT).as_posix()
        ls = subprocess.run(
            ["git", "ls-files", "-s", "--", rel],
            cwd=ROOT,
            capture_output=True,
            text=True,
            check=False,
        )
        if ls.returncode == 0 and ls.stdout.strip():
            assert ls.stdout.startswith("100755 "), (
                f"{rel} must have git index mode 100755, got {ls.stdout.strip()!r}"
            )

        text = script.read_text(encoding="utf-8")
        first_line = text.splitlines()[0]
        assert first_line == "#!/usr/bin/env python3", f"{script}: bad shebang {first_line!r}"

        match = PERSONAL_NAME_RE.search(text)
        assert match is None, f"{script}: forbidden personal name {match.group()!r}"

        tree = ast.parse(text, filename=str(script))
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for alias in node.names:
                    top = alias.name.split(".", 1)[0]
                    assert top in stdlib_names, f"{script}: non-stdlib import {alias.name!r}"
            elif isinstance(node, ast.ImportFrom):
                assert node.level == 0, f"{script}: relative import forbidden"
                assert node.module is not None
                top = node.module.split(".", 1)[0]
                assert top in stdlib_names, f"{script}: non-stdlib import {node.module!r}"


def test_keymap_status_and_parsing() -> None:
    with tempfile.TemporaryDirectory(prefix="check-hw-keymap-") as tmp:
        tdir = Path(tmp)
        stub_dir = tdir / "bin"
        stub_dir.mkdir()
        cfg = tdir / "default.conf"
        cfg.write_text(SAMPLE_KEYD_CONFIG, encoding="utf-8")
        polkit = tdir / "60-dotfiles-keyd.rules"
        polkit.write_text("// polkit rule\n", encoding="utf-8")
        devices = tdir / "devices"
        devices.write_text(SAMPLE_INPUT_DEVICES, encoding="utf-8")

        # 1. Not installed: use an isolated PATH containing no keyd/keyd.rvaiya.
        empty_bin = tdir / "empty-bin"
        empty_bin.mkdir()
        env_missing = {
            "PATH": str(empty_bin),
            "HOME": str(tdir),
            "DOTFILES_KEYD_CONFIG": str(tdir / "missing.conf"),
            "DOTFILES_KEYD_POLKIT_RULE": str(tdir / "missing.rules"),
            "DOTFILES_INPUT_DEVICES": str(devices),
        }
        res = run_provider(KEYMAP_PROVIDER, ["status"], env_missing)
        assert res.returncode == 0, res.stderr
        card = validate_v1_status(res.stdout, "keymap")
        assert card["state"] == "warn"
        assert card["state_label"] == "missing"
        assert card["subtitle"] == "press 'a' to sync"
        assert card["cli_summary"] == "not installed"
        assert card["edit_path"] == "system/desktop/etc/keyd/default.conf"
        assert card["data"]["installed"] is False
        assert card["data"]["active"] is False
        assert card["data"]["enabled"] is None
        assert card["data"]["service_state"] == "not-installed"
        assert card["data"]["config_present"] is False
        assert card["data"]["polkit_rule_present"] is False
        assert card["data"]["excluded_ids"] == []
        assert len(card["data"]["keyboards"]) == 3
        assert all(kb["state"] == "standard" for kb in card["data"]["keyboards"])
        assert card["actions"][0] == {
            "id": "on",
            "key": "toggle",
            "label": "toggle",
            "mode": "background",
        }
        kv_map = {r["key"]: r["value"] for r in card["rows"] if r["type"] == "kv"}
        assert kv_map["Polkit Rule"] == "missing (press 'a' to sync)"

        # 2. Installed (keyd.rvaiya), active, enabled, config + polkit present.
        write_stub(stub_dir / "keyd.rvaiya", "exit 0\n")
        write_stub(
            stub_dir / "systemctl",
            'case "$1" in\n'
            '  is-active) printf "active\\n"; exit 0 ;;\n'
            '  is-enabled) printf "enabled\\n"; exit 0 ;;\n'
            '  *) exit 1 ;;\n'
            'esac\n',
        )
        env_active = base_env(
            stub_dir,
            {
                "DOTFILES_KEYD_CONFIG": str(cfg),
                "DOTFILES_KEYD_POLKIT_RULE": str(polkit),
                "DOTFILES_INPUT_DEVICES": str(devices),
            },
        )
        res = run_provider(KEYMAP_PROVIDER, ["status"], env_active)
        assert res.returncode == 0, res.stderr
        card = validate_v1_status(res.stdout, "keymap")
        assert card["title"] == "Keymap (keyd)"
        assert card["heading"] == "Keymap · keyd"
        assert card["state"] == "on"
        assert card["state_label"] == "on"
        assert card["subtitle"] == "HHKB · 3 keyboard(s)"
        assert card["cli_summary"] == "on · HHKB remap"
        assert card["actions"] == [
            {"id": "off", "key": "toggle", "label": "toggle", "mode": "background"},
            {"id": "reload", "key": "restart", "label": "reload", "mode": "background"},
            {"id": "edit", "key": "edit", "label": "edit", "mode": "edit"},
            {"id": "sync", "key": "sync", "label": "sync", "mode": "sync"},
        ]

        data = card["data"]
        assert set(data.keys()) == {
            "installed",
            "active",
            "enabled",
            "service_state",
            "config_path",
            "config_present",
            "polkit_rule_path",
            "polkit_rule_present",
            "excluded_ids",
            "keyboards",
        }
        assert data["installed"] is True
        assert data["active"] is True
        assert data["enabled"] is True
        assert data["service_state"] == "active"
        assert data["config_path"] == str(cfg)
        assert data["config_present"] is True
        assert data["polkit_rule_path"] == str(polkit)
        assert data["polkit_rule_present"] is True
        assert data["excluded_ids"] == ["046d:b023", "0853:0100", "1234:5678", "abcd:ef01"]

        kbs = data["keyboards"]
        assert kbs == [
            {
                "id": "0001:0001",
                "name": "AT Translated Set 2 keyboard",
                "internal": True,
                "excluded": False,
                "state": "remapped",
            },
            {
                "id": "1a81:2038",
                "name": "USB Keyboard USB Keyboard",
                "internal": False,
                "excluded": False,
                "state": "remapped",
            },
            {
                "id": "0853:0100",
                "name": "PFU Limited HHKB",
                "internal": False,
                "excluded": True,
                "state": "excluded",
            },
        ]

        dev_rows = [r for r in card["rows"] if r["type"] == "device"]
        assert dev_rows == [
            {
                "type": "device",
                "id": "0001:0001",
                "name": "AT Translated Set 2 keyboard (internal)",
                "status": "remapped",
                "state": "on",
                "hint": "",
            },
            {
                "type": "device",
                "id": "1a81:2038",
                "name": "USB Keyboard USB Keyboard",
                "status": "remapped",
                "state": "on",
                "hint": "  (exclude: -1a81:2038)",
            },
            {
                "type": "device",
                "id": "0853:0100",
                "name": "PFU Limited HHKB",
                "status": "excluded",
                "state": "info",
                "hint": "",
            },
        ]

        kv_map = {r["key"]: r["value"] for r in card["rows"] if r["type"] == "kv"}
        assert kv_map["Service"] == "keyd.service (active)"
        assert kv_map["Boot"] == "enabled (starts at boot)"
        assert kv_map["Polkit Rule"] == "passwordless toggle ready"
        assert kv_map["Base Layer"] == "CapsLock → Left Ctrl · Right Ctrl → Fn (hold)"
        assert kv_map["Diamond Arrows"] == "[ = Up · ; = Left · ' = Right · / = Down"
        assert kv_map["Navigation"] == "k = Home · , = End · l = PgUp · . = PgDn"
        assert kv_map["Audio"] == "a = Vol- · s = Vol+ · d = Mute"
        assert kv_map["Edit / Lock"] == "Bksp = Del · Tab = CapsLock · \\ = Ins · i = PrtSc"
        assert kv_map["Function Row"] == "1..0, -, =  →  F1..F12"
        assert kv_map["Excluded [ids]"] == "046d:b023 · 0853:0100 · 1234:5678 · abcd:ef01"

        # 3. Installed via `keyd`, inactive, disabled, C locale safety.
        (stub_dir / "keyd.rvaiya").unlink()
        write_stub(stub_dir / "keyd", "exit 0\n")
        write_stub(
            stub_dir / "systemctl",
            'case "$1" in\n'
            '  is-active) printf "inactive\\n"; exit 3 ;;\n'
            '  is-enabled) printf "disabled\\n"; exit 1 ;;\n'
            '  *) exit 1 ;;\n'
            'esac\n',
        )
        env_inactive = base_env(
            stub_dir,
            {
                "LANG": "C",
                "LC_ALL": "C",
                "DOTFILES_KEYD_CONFIG": str(cfg),
                "DOTFILES_KEYD_POLKIT_RULE": str(polkit),
                "DOTFILES_INPUT_DEVICES": str(devices),
            },
        )
        res = run_provider(KEYMAP_PROVIDER, ["status"], env_inactive)
        assert res.returncode == 0, res.stderr
        card = validate_v1_status(res.stdout, "keymap")
        assert card["state"] == "off"
        assert card["state_label"] == "off"
        assert card["subtitle"] == "standard passthrough"
        assert card["cli_summary"] == "off · standard keyboard"
        assert card["data"]["active"] is False
        assert card["data"]["enabled"] is False
        assert card["data"]["service_state"] == "inactive"
        assert card["actions"][0] == {
            "id": "on",
            "key": "toggle",
            "label": "toggle",
            "mode": "background",
        }
        dev_rows = [r for r in card["rows"] if r["type"] == "device"]
        assert dev_rows[0]["status"] == "standard" and dev_rows[0]["state"] == "off"
        assert dev_rows[2]["status"] == "excluded" and dev_rows[2]["state"] == "info"


def test_keymap_run_actions_and_auth() -> None:
    with tempfile.TemporaryDirectory(prefix="check-hw-keymap-run-") as tmp:
        tdir = Path(tmp)
        stub_dir = tdir / "bin"
        stub_dir.mkdir()
        cfg = tdir / "default.conf"
        cfg.write_text(SAMPLE_KEYD_CONFIG, encoding="utf-8")
        log_file = tdir / "calls.log"
        state_file = tdir / "active_state"
        polkit_allow = tdir / "polkit_allow"
        sc_err_file = tdir / "sc_err"
        sc_rc_file = tdir / "sc_rc"

        write_stub(stub_dir / "keyd", "exit 0\n")
        write_stub(
            stub_dir / "systemctl",
            f'printf "systemctl %s\\n" "$*" >> "{log_file}"\n'
            'if [ "$1" = "is-active" ]; then\n'
            f'  st="$(cat "{state_file}")"\n'
            '  printf "%s\\n" "$st"\n'
            '  [ "$st" = "active" ] && exit 0 || exit 3\n'
            'fi\n'
            'if [ "$1" = "--no-ask-password" ]; then\n'
            f'  if [ -f "{polkit_allow}" ]; then\n'
            '    exit 0\n'
            '  fi\n'
            f'  cat "{sc_err_file}" >&2\n'
            f'  exit "$(cat "{sc_rc_file}")"\n'
            'fi\n'
            'exit 0\n',
        )
        write_stub(
            stub_dir / "sudo",
            f'printf "sudo %s\\n" "$*" >> "{log_file}"\n'
            'if [ "${STUB_SUDO_FAIL:-0}" = "1" ]; then exit 2; fi\n'
            'exit 0\n',
        )
        write_stub(
            stub_dir / "notify-send",
            f'printf "notify-send %s\\n" "$*" >> "{log_file}"\n'
            'exit 0\n',
        )

        def reset_log(
            active_val: str,
            allow_polkit: bool,
            *,
            err_msg: str = "Interactive authentication required.\n",
            err_rc: int = 1,
        ) -> None:
            log_file.write_text("", encoding="utf-8")
            state_file.write_text(active_val, encoding="utf-8")
            sc_err_file.write_text(err_msg, encoding="utf-8")
            sc_rc_file.write_text(f"{err_rc}\n", encoding="utf-8")
            if allow_polkit:
                polkit_allow.write_text("1", encoding="utf-8")
            elif polkit_allow.exists():
                polkit_allow.unlink()

        def read_log() -> list[str]:
            return [ln for ln in log_file.read_text(encoding="utf-8").splitlines() if ln]

        # 1. Passwordless polkit toggle (off -> on) with WAYLAND_DISPLAY -> notify-send called, no sudo.
        reset_log("inactive", allow_polkit=True)
        env = base_env(
            stub_dir,
            {
                "DOTFILES_KEYD_CONFIG": str(cfg),
                "DOTFILES_NONINTERACTIVE": "1",
                "WAYLAND_DISPLAY": "wayland-0",
            },
        )
        res = run_provider(KEYMAP_PROVIDER, ["run", "toggle"], env)
        assert res.returncode == 0, res.stderr
        assert "ON" in res.stdout.decode("utf-8")
        calls = read_log()
        assert "systemctl --no-ask-password start keyd.service" in calls
        assert not any(c.startswith("sudo ") for c in calls)
        assert any(c.startswith("notify-send -a dotfiles -t 2500 Keymap: HHKB") for c in calls), calls

        # 2. Passwordless polkit toggle (on -> off) without DISPLAY/WAYLAND_DISPLAY -> no notify-send.
        reset_log("active", allow_polkit=True)
        env_headless = base_env(
            stub_dir,
            {
                "DOTFILES_KEYD_CONFIG": str(cfg),
                "DOTFILES_NONINTERACTIVE": "1",
            },
        )
        res = run_provider(KEYMAP_PROVIDER, ["run", "toggle"], env_headless)
        assert res.returncode == 0, res.stderr
        assert "OFF" in res.stdout.decode("utf-8")
        calls = read_log()
        assert "systemctl --no-ask-password stop keyd.service" in calls
        assert not any(c.startswith("notify-send ") for c in calls)

        # 3. Polkit denied + DOTFILES_NONINTERACTIVE=1 -> exit 77, no sudo, no notify-send.
        reset_log("inactive", allow_polkit=False)
        res = run_provider(KEYMAP_PROVIDER, ["run", "toggle"], env)
        assert res.returncode == 77, (res.returncode, res.stdout, res.stderr)
        calls = read_log()
        assert "systemctl --no-ask-password start keyd.service" in calls
        assert not any(c.startswith("sudo ") for c in calls)
        assert not any(c.startswith("notify-send ") for c in calls)

        # 3b. Alternative auth error (Access denied) -> also exit 77 in noninteractive mode.
        reset_log(
            "inactive",
            allow_polkit=False,
            err_msg="Failed to start keyd.service: Access denied\n",
            err_rc=1,
        )
        res = run_provider(KEYMAP_PROVIDER, ["run", "on"], env)
        assert res.returncode == 77, (res.returncode, res.stdout, res.stderr)
        assert not any(c.startswith("sudo ") for c in read_log())

        # 3c. Non-auth failures (missing unit / job failed) -> return systemctl exit code directly,
        # NEVER exit 77 and NEVER invoke sudo (even in interactive mode).
        env_interactive = base_env(
            stub_dir,
            {
                "DOTFILES_KEYD_CONFIG": str(cfg),
                "DISPLAY": ":0",
            },
        )
        for err_msg, err_rc in (
            ("Failed to start keyd.service: Unit keyd.service not found.\n", 5),
            ("Job for keyd.service failed because the control process exited with error code.\n", 1),
        ):
            for test_env in (env, env_interactive):
                reset_log("inactive", allow_polkit=False, err_msg=err_msg, err_rc=err_rc)
                res = run_provider(KEYMAP_PROVIDER, ["run", "on"], test_env)
                assert res.returncode == err_rc, (err_rc, res.returncode, res.stderr)
                assert res.returncode != 77
                assert err_msg.strip() in res.stderr.decode("utf-8")
                calls = read_log()
                assert "systemctl --no-ask-password start keyd.service" in calls
                assert not any(c.startswith("sudo ") for c in calls), calls
                assert not any(c.startswith("notify-send ") for c in calls), calls

        # 4. Polkit denied + interactive -> falls back to sudo systemctl start + notify-send.
        reset_log("inactive", allow_polkit=False)
        res = run_provider(KEYMAP_PROVIDER, ["run", "toggle"], env_interactive)
        assert res.returncode == 0, res.stderr
        calls = read_log()
        assert "systemctl --no-ask-password start keyd.service" in calls
        assert "sudo systemctl start keyd.service" in calls
        assert any(c.startswith("notify-send -a dotfiles -t 2500 Keymap: HHKB") for c in calls)

        # 5. Interactive fallback failure propagates exit code and skips notify-send.
        reset_log("inactive", allow_polkit=False)
        res = run_provider(
            KEYMAP_PROVIDER,
            ["run", "on"],
            env_interactive | {"STUB_SUDO_FAIL": "1"},
        )
        assert res.returncode == 2
        assert not any(c.startswith("notify-send ") for c in read_log())

        # 6. Idempotent on when active / off when inactive.
        reset_log("active", allow_polkit=False)
        res = run_provider(KEYMAP_PROVIDER, ["run", "on"], env)
        assert res.returncode == 0
        assert not any("--no-ask-password" in c or c.startswith("sudo ") for c in read_log())

        reset_log("inactive", allow_polkit=False)
        res = run_provider(KEYMAP_PROVIDER, ["run", "off"], env)
        assert res.returncode == 0
        assert not any("--no-ask-password" in c or c.startswith("sudo ") for c in read_log())

        # 7. Reload when inactive -> informative message, exit 0, no restart or notify-send.
        reset_log("inactive", allow_polkit=True)
        res = run_provider(KEYMAP_PROVIDER, ["run", "reload"], env)
        assert res.returncode == 0, res.stderr
        assert "keyd is off" in res.stdout.decode("utf-8")
        calls = read_log()
        assert not any("restart" in c for c in calls)
        assert not any(c.startswith("notify-send ") for c in calls)

        # 8. Reload when active -> passwordless restart, no notify-send; noninteractive denied -> 77; interactive -> sudo.
        reset_log("active", allow_polkit=True)
        res = run_provider(KEYMAP_PROVIDER, ["run", "reload"], env)
        assert res.returncode == 0, res.stderr
        assert "Reloaded" in res.stdout.decode("utf-8")
        calls = read_log()
        assert "systemctl --no-ask-password restart keyd.service" in calls
        assert not any(c.startswith("notify-send ") for c in calls)

        reset_log("active", allow_polkit=False)
        res = run_provider(KEYMAP_PROVIDER, ["run", "reload"], env)
        assert res.returncode == 77

        reset_log("active", allow_polkit=False)
        res = run_provider(KEYMAP_PROVIDER, ["run", "reload"], env_interactive)
        assert res.returncode == 0, res.stderr
        calls = read_log()
        assert "sudo systemctl restart keyd.service" in calls
        assert not any(c.startswith("notify-send ") for c in calls)

        # 9. Missing config blocks enabling/reload, allows disabling.
        reset_log("inactive", allow_polkit=True)
        env_no_cfg = base_env(stub_dir, {"DOTFILES_KEYD_CONFIG": str(tdir / "missing.conf")})
        assert run_provider(KEYMAP_PROVIDER, ["run", "on"], env_no_cfg).returncode == 1
        assert run_provider(KEYMAP_PROVIDER, ["run", "toggle"], env_no_cfg).returncode == 1
        assert run_provider(KEYMAP_PROVIDER, ["run", "reload"], env_no_cfg).returncode == 1

        reset_log("active", allow_polkit=True)
        assert run_provider(KEYMAP_PROVIDER, ["run", "off"], env_no_cfg).returncode == 0

        # 10. Missing keyd binary fails exit 1; unknown action fails exit 1.
        empty_bin = tdir / "empty"
        empty_bin.mkdir()
        env_no_keyd = {"PATH": str(empty_bin), "DOTFILES_KEYD_CONFIG": str(cfg)}
        for act in ("on", "off", "toggle", "reload"):
            res = run_provider(KEYMAP_PROVIDER, ["run", act], env_no_keyd)
            assert res.returncode == 1, (act, res.returncode)
            assert "not installed" in res.stderr.decode("utf-8")

        assert run_provider(KEYMAP_PROVIDER, ["run", "bogus"], env).returncode == 1


def test_logid_status_and_run() -> None:
    with tempfile.TemporaryDirectory(prefix="check-hw-logid-") as tmp:
        tdir = Path(tmp)
        stub_dir = tdir / "bin"
        stub_dir.mkdir()
        cfg = tdir / "logid.cfg"
        log_file = tdir / "calls.log"
        state_file = tdir / "active_state"

        fake_logid = stub_dir / "logid"
        write_stub(fake_logid, "exit 0\n")
        write_stub(
            stub_dir / "systemctl",
            'if [ "$1" = "is-active" ]; then\n'
            f'  st="$(cat "{state_file}")"\n'
            '  printf "%s\\n" "$st"\n'
            '  [ "$st" = "active" ] && exit 0 || exit 3\n'
            'fi\n'
            'if [ "$1" = "restart" ]; then\n'
            f'  printf "systemctl %s\\n" "$*" >> "{log_file}"\n'
            '  exit 0\n'
            'fi\n'
            'exit 1\n',
        )
        write_stub(
            stub_dir / "sudo",
            f'printf "sudo %s\\n" "$*" >> "{log_file}"\n'
            'if [ "$1" = "-n" ]; then\n'
            '  if [ "${STUB_SUDO_N_FAIL:-0}" = "1" ]; then\n'
            '    printf "sudo: a password is required\\n" >&2\n'
            '    exit 1\n'
            '  fi\n'
            '  if [ "$2" = "true" ]; then exit 0; fi\n'
            'fi\n'
            'if [ "${STUB_SUDO_FAIL:-0}" = "1" ]; then exit 3; fi\n'
            'exit 0\n',
        )

        # 1. Missing binary + missing config.
        env_missing = base_env(
            stub_dir,
            {
                "DOTFILES_LOGID_BIN": "",
                "DOTFILES_LOGID_CONFIG": str(cfg),
            },
        )
        res = run_provider(LOGID_PROVIDER, ["status"], env_missing)
        assert res.returncode == 0, res.stderr
        card = validate_v1_status(res.stdout, "logid")
        assert card["title"] == "LogiOps (logid)"
        assert card["heading"] == "LogiOps · logid"
        assert card["state"] == "warn"
        assert card["state_label"] == "missing"
        assert card["subtitle"] == "MX mice (not-installed)"
        assert card["cli_summary"] == "not-installed (not installed)"
        assert card["edit_path"] == "system/desktop/etc/logid.cfg"
        assert card["data"] == {
            "binary": None,
            "active": False,
            "service_state": "not-installed",
            "config_present": False,
        }
        assert card["actions"] == [
            {
                "id": "restart",
                "key": "toggle",
                "label": "toggle",
                "mode": "foreground",
                "pause": "never",
            },
            {
                "id": "restart",
                "key": "restart",
                "label": "reload",
                "mode": "foreground",
                "pause": "never",
            },
            {"id": "edit", "key": "edit", "label": "edit", "mode": "edit"},
            {"id": "sync", "key": "sync", "label": "sync", "mode": "sync"},
        ]
        assert any(r["type"] == "dim" and "dotfiles sync" in r["text"] for r in card["rows"])

        # Restart/toggle fail exit 1 when logid binary is missing, without invoking sudo.
        log_file.write_text("", encoding="utf-8")
        for act in ("restart", "toggle"):
            res = run_provider(LOGID_PROVIDER, ["run", act], env_missing)
            assert res.returncode == 1
            assert "not installed" in res.stderr.decode("utf-8")
        assert log_file.read_text(encoding="utf-8").strip() == ""

        # 2. Installed but inactive, config present.
        cfg.write_text("devices: ();\n", encoding="utf-8")
        state_file.write_text("inactive", encoding="utf-8")
        env_inactive = base_env(
            stub_dir,
            {
                "DOTFILES_LOGID_BIN": str(fake_logid),
                "DOTFILES_LOGID_CONFIG": str(cfg),
            },
        )
        res = run_provider(LOGID_PROVIDER, ["status"], env_inactive)
        assert res.returncode == 0, res.stderr
        card = validate_v1_status(res.stdout, "logid")
        assert card["state"] == "off"
        assert card["state_label"] == "off"
        assert card["subtitle"] == "MX mice (inactive)"
        assert card["cli_summary"] == f"inactive ({fake_logid})"
        assert card["data"] == {
            "binary": str(fake_logid),
            "active": False,
            "service_state": "inactive",
            "config_present": True,
        }
        assert not any(r["type"] == "dim" for r in card["rows"])

        # 3. Installed via PATH lookup (`DOTFILES_LOGID_BIN=logid`), active.
        state_file.write_text("active", encoding="utf-8")
        env_active = base_env(
            stub_dir,
            {
                "DOTFILES_LOGID_BIN": "logid",
                "DOTFILES_LOGID_CONFIG": str(cfg),
            },
        )
        res = run_provider(LOGID_PROVIDER, ["status"], env_active)
        assert res.returncode == 0, res.stderr
        card = validate_v1_status(res.stdout, "logid")
        assert card["state"] == "on"
        assert card["state_label"] == "on"
        assert card["subtitle"] == "MX mice (active)"
        assert card["cli_summary"] == f"active ({fake_logid})"
        assert card["data"] == {
            "binary": str(fake_logid),
            "active": True,
            "service_state": "active",
            "config_present": True,
        }

        # 4. `run restart` and `run toggle` invoke `sudo systemctl restart logid.service` (non-root).
        for act in ("restart", "toggle"):
            log_file.write_text("", encoding="utf-8")
            res = run_provider(LOGID_PROVIDER, ["run", act], env_active)
            assert res.returncode == 0, res.stderr
            assert "Restarted logid.service" in res.stdout.decode("utf-8")
            if os.geteuid() != 0:
                assert (
                    log_file.read_text(encoding="utf-8").strip()
                    == "sudo systemctl restart logid.service"
                )

        # 4b. Noninteractive mode: exits 77 when `sudo -n true` fails, uses `sudo -n` when cached.
        if os.geteuid() != 0:
            env_nonint_fail = env_active | {
                "DOTFILES_NONINTERACTIVE": "1",
                "STUB_SUDO_N_FAIL": "1",
            }
            for act in ("restart", "toggle"):
                log_file.write_text("", encoding="utf-8")
                res = run_provider(LOGID_PROVIDER, ["run", act], env_nonint_fail)
                assert res.returncode == 77, (act, res.returncode, res.stderr)
                assert log_file.read_text(encoding="utf-8").splitlines() == ["sudo -n true"]

            log_file.write_text("", encoding="utf-8")
            env_nonint_ok = env_active | {"DOTFILES_NONINTERACTIVE": "1"}
            res = run_provider(LOGID_PROVIDER, ["run", "restart"], env_nonint_ok)
            assert res.returncode == 0, res.stderr
            assert "Restarted logid.service" in res.stdout.decode("utf-8")
            assert log_file.read_text(encoding="utf-8").splitlines() == [
                "sudo -n true",
                "sudo -n systemctl restart logid.service",
            ]

            # 5. Propagates sudo failure exit code.
            res = run_provider(LOGID_PROVIDER, ["run", "restart"], env_active | {"STUB_SUDO_FAIL": "1"})
            assert res.returncode == 3

        assert run_provider(LOGID_PROVIDER, ["run", "bogus"], env_active).returncode == 1


def test_direct_shebang_execution() -> None:
    with tempfile.TemporaryDirectory(prefix="check-hw-exec-") as tmp:
        tdir = Path(tmp)
        stub_dir = tdir / "bin"
        stub_dir.mkdir()
        write_stub(stub_dir / "systemctl", 'printf "inactive\\n"; exit 3\n')
        env = base_env(
            stub_dir,
            {
                "DOTFILES_KEYD_CONFIG": str(tdir / "missing.conf"),
                "DOTFILES_KEYD_POLKIT_RULE": str(tdir / "missing.rules"),
                "DOTFILES_INPUT_DEVICES": str(tdir / "missing.devices"),
                "DOTFILES_LOGID_BIN": "",
                "DOTFILES_LOGID_CONFIG": str(tdir / "missing.cfg"),
            },
        )
        for script, expected_id in ((KEYMAP_PROVIDER, "keymap"), (LOGID_PROVIDER, "logid")):
            res = subprocess.run(
                [str(script), "status"],
                env=env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                timeout=5,
                check=False,
            )
            assert res.returncode == 0, (script, res.stderr)
            validate_v1_status(res.stdout, expected_id)


def main() -> int:
    test_static_security_and_invariants()
    test_direct_shebang_execution()
    test_keymap_status_and_parsing()
    test_keymap_run_actions_and_auth()
    test_logid_status_and_run()
    print("Desktop hardware providers (keymap, logid) tests passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
