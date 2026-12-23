#!/usr/bin/env python3
"""Offline unit tests for portable hardware providers (battery, dgpu, refresh)."""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
HARDWARE_D = ROOT / "dot_local/libexec/dotfiles/hardware.d"
BATTERY_BIN = HARDWARE_D / "executable_battery"
DGPU_BIN = HARDWARE_D / "executable_dgpu"
REFRESH_BIN = HARDWARE_D / "executable_refresh"

ID_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")
VALID_STATES = {"on", "off", "warn", "error", "info", "muted"}
VALID_ACTION_KEYS = {"toggle", "restart", "edit", "sync"}
VALID_ACTION_MODES = {"background", "foreground", "refresh", "sync", "edit"}
VALID_PAUSE_MODES = {"never", "on_error", "always"}
MAX_STATUS_BYTES = 262_144

PERSONAL_NAME_RE = re.compile(
    r"\b(workstation|laptop|imrl|sicc|vps|university of macau|um-vpn|shuqixiao|huikong|capios)\b",
    re.IGNORECASE,
)


def _write_exec(path: Path, content: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(0o755)
    return path


def _make_stub_sudo(
    bin_dir: Path, log_path: Path, *, allow_noninteractive: bool = True
) -> Path:
    """Stub `sudo` executing commands locally without root privileges."""
    return _write_exec(
        bin_dir / "sudo",
        f"""#!/usr/bin/env python3
import subprocess, sys
args = sys.argv[1:]
with open({str(log_path)!r}, "a", encoding="utf-8") as fh:
    fh.write(" ".join(args) + "\\n")
if not args:
    sys.exit(1)
noninteractive = False
idx = 0
while idx < len(args):
    if args[idx] == "-n":
        noninteractive = True
        idx += 1
    elif args[idx] == "--":
        idx += 1
        break
    else:
        break
if noninteractive and not {allow_noninteractive!r}:
    print("sudo: a password is required", file=sys.stderr)
    sys.exit(1)
cmd = args[idx:]
if not cmd:
    sys.exit(1)
if cmd == ["true"]:
    sys.exit(0)
sys.exit(subprocess.call(cmd))
""",
    )


def _make_stub_systemctl(
    bin_dir: Path,
    *,
    is_enabled_out: str = "enabled",
    is_enabled_rc: int = 0,
    state_file: Path | None = None,
    log_path: Path | None = None,
    fail_verbs: set[str] | None = None,
) -> Path:
    fail_list = sorted(fail_verbs or set())
    return _write_exec(
        bin_dir / "systemctl",
        f"""#!/usr/bin/env python3
from pathlib import Path
import sys

args = sys.argv[1:]
log_file = {str(log_path) if log_path else ""!r}
if log_file:
    with open(log_file, "a", encoding="utf-8") as fh:
        fh.write(" ".join(args) + "\\n")

state_path = Path({str(state_file) if state_file else ""!r}) if {bool(state_file)!r} else None
fail_verbs = set({fail_list!r})

if args and args[0] == "is-enabled":
    print({is_enabled_out!r})
    sys.exit({is_enabled_rc!r})

if len(args) >= 3 and args[0] == "--user":
    verb = args[1]
    if verb in fail_verbs:
        print(f"simulated failure on {{verb}}", file=sys.stderr)
        sys.exit(1)
    if verb == "is-active":
        st = state_path.read_text(encoding="utf-8").strip() if state_path and state_path.exists() else "inactive"
        print(st)
        sys.exit(0 if st == "active" else 3)
    if verb == "start":
        if state_path:
            state_path.write_text("active\\n", encoding="utf-8")
        sys.exit(0)
    if verb == "stop":
        if state_path:
            state_path.write_text("inactive\\n", encoding="utf-8")
        sys.exit(0)
    if verb == "restart":
        if state_path:
            state_path.write_text("active\\n", encoding="utf-8")
        sys.exit(0)

print(f"unexpected systemctl args: {{args}}", file=sys.stderr)
sys.exit(2)
""",
    )


def _base_env(bin_dir: Path, home_dir: Path) -> dict[str, str]:
    py_dir = str(Path(sys.executable).parent)
    return {
        "PATH": f"{bin_dir}:{py_dir}:/usr/bin:/bin",
        "HOME": str(home_dir),
        "XDG_CONFIG_HOME": str(home_dir / ".config"),
        "LC_ALL": "C.UTF-8",
        "PYTHONDONTWRITEBYTECODE": "1",
    }


def _run_provider(
    script: Path, args: list[str], env: dict[str, str]
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(script), *args],
        env=env,
        text=True,
        capture_output=True,
        timeout=5,
        check=False,
    )


def validate_v1_status(
    tc: unittest.TestCase, raw_stdout: str, expected_id: str
) -> dict[str, object]:
    raw_bytes = raw_stdout.encode("utf-8")
    tc.assertLessEqual(len(raw_bytes), MAX_STATUS_BYTES)
    payload = json.loads(raw_stdout)
    tc.assertIsInstance(payload, dict)
    tc.assertEqual(payload.get("schema_version"), 1)
    tc.assertEqual(payload.get("id"), expected_id)
    tc.assertRegex(payload["id"], ID_RE)

    for key in ("title", "heading"):
        tc.assertIsInstance(payload.get(key), str)
        tc.assertTrue(payload[key].strip(), f"{key} must be non-empty")

    tc.assertIn(payload.get("state"), VALID_STATES)
    tc.assertIsInstance(payload.get("state_label"), str)
    tc.assertIsInstance(payload.get("subtitle"), str)
    if "cli_summary" in payload and payload["cli_summary"] is not None:
        tc.assertIsInstance(payload["cli_summary"], str)

    edit_path = payload.get("edit_path")
    if edit_path is not None:
        tc.assertIsInstance(edit_path, str)
        tc.assertTrue(edit_path)
        tc.assertFalse(edit_path.startswith("/"))
        tc.assertNotIn("\0", edit_path)
        tc.assertNotIn("..", Path(edit_path).parts)

    rows = payload.get("rows")
    tc.assertIsInstance(rows, list)
    for row in rows:
        tc.assertIsInstance(row, dict)
        rtype = row.get("type")
        if rtype == "kv":
            tc.assertIsInstance(row.get("key"), str)
            tc.assertIsInstance(row.get("value"), str)
        elif rtype == "section":
            tc.assertIsInstance(row.get("title"), str)
        elif rtype in {"text", "dim", "warn", "error"}:
            tc.assertIsInstance(row.get("text"), str)
        elif rtype == "device":
            for f in ("id", "name", "status", "hint"):
                tc.assertIsInstance(row.get(f), str)
            tc.assertIn(row.get("state"), VALID_STATES)
        else:
            tc.fail(f"invalid row type: {rtype!r}")

    actions = payload.get("actions")
    tc.assertIsInstance(actions, list)
    for act in actions:
        tc.assertIsInstance(act, dict)
        tc.assertIsInstance(act.get("id"), str)
        tc.assertRegex(act["id"], ID_RE)
        tc.assertIn(act.get("key"), VALID_ACTION_KEYS)
        tc.assertIsInstance(act.get("label"), str)
        tc.assertTrue(act["label"].strip())
        tc.assertIn(act.get("mode"), VALID_ACTION_MODES)
        if "pause" in act and act["pause"] is not None:
            tc.assertIn(act["pause"], VALID_PAUSE_MODES)
        if act["mode"] == "edit":
            tc.assertIsNotNone(edit_path, "edit action requires valid edit_path")

    tc.assertIsInstance(payload.get("data"), dict)
    return payload


class ProviderHygieneTests(unittest.TestCase):
    def test_permissions_and_personal_name_invariants(self) -> None:
        for script in (BATTERY_BIN, DGPU_BIN, REFRESH_BIN):
            self.assertTrue(script.is_file(), f"missing {script}")
            mode = stat.S_IMODE(script.stat().st_mode)
            self.assertNotEqual(
                mode & 0o100,
                0,
                f"{script.name} must be owner-executable (mode {oct(mode)})",
            )
            self.assertEqual(
                mode & 0o002,
                0,
                f"{script.name} must not be world-writable (mode {oct(mode)})",
            )
            rel = script.relative_to(ROOT).as_posix()
            ls_res = subprocess.run(
                ["git", "ls-files", "-s", "--", rel],
                cwd=ROOT,
                text=True,
                capture_output=True,
                check=False,
            )
            if ls_res.returncode == 0 and ls_res.stdout.strip():
                self.assertTrue(
                    ls_res.stdout.startswith("100755 "),
                    f"{rel} must have git index mode 100755, got {ls_res.stdout.strip()!r}",
                )
            text = script.read_text(encoding="utf-8")
            self.assertTrue(text.startswith("#!/usr/bin/env python3\n"))
            match = PERSONAL_NAME_RE.search(text)
            self.assertIsNone(
                match,
                f"{script.name} contains forbidden personal name: {match.group(0) if match else ''!r}",
            )

    def test_help_and_invalid_actions(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-cli-") as tmp:
            tdir = Path(tmp)
            env = _base_env(tdir / "bin", tdir / "home")
            for script in (BATTERY_BIN, DGPU_BIN, REFRESH_BIN):
                res_help = _run_provider(script, ["--help"], env)
                self.assertEqual(res_help.returncode, 0, res_help.stderr)
                self.assertIn("usage:", res_help.stdout)

                res_bad = _run_provider(script, ["run", "bogus-action"], env)
                self.assertEqual(res_bad.returncode, 2)
                self.assertIn("unsupported action", res_bad.stderr)


class BatteryProviderTests(unittest.TestCase):
    def test_charge_types_backend_status_and_transitions(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-bat-ct-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            home_dir = tdir / "home"
            sysfs_dir = tdir / "power_supply"
            bat0 = sysfs_dir / "BAT0"
            bat0.mkdir(parents=True)
            ct = bat0 / "charge_types"
            ct.write_text("Fast Standard [Long_Life]\n", encoding="utf-8")
            marker = tdir / "state/battery-full"
            sudo_log = tdir / "sudo.log"

            _make_stub_sudo(bin_dir, sudo_log)
            _make_stub_systemctl(bin_dir, is_enabled_out="enabled", is_enabled_rc=0)

            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_BATTERY_SYSFS_DIR"] = str(sysfs_dir)
            env["DOTFILES_BATTERY_MARKER"] = str(marker)

            # Initial status: limit / 80%
            res = _run_provider(BATTERY_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(res.stderr, "")
            payload = validate_v1_status(self, res.stdout, "battery")
            self.assertEqual(payload["state"], "on")
            self.assertEqual(payload["state_label"], "80%")
            self.assertEqual(payload["subtitle"], "live Long_Life · mode limit")
            self.assertEqual(payload["cli_summary"], "mode limit · live Long_Life")
            self.assertEqual(
                payload["data"],
                {
                    "available": True,
                    "backend": "charge_types",
                    "battery_name": "BAT0",
                    "persistent_mode": "limit",
                    "live_mode": "Long_Life",
                    "available_modes": ["Fast", "Standard", "Long_Life"],
                    "service_enabled": True,
                },
            )

            kv_map = {r["key"]: r["value"] for r in payload["rows"] if r["type"] == "kv"}
            self.assertIn("enforced at boot/resume", kv_map["Persistent Mode"])

            # toggle -> full
            res = _run_provider(BATTERY_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("battery full", res.stdout)
            self.assertTrue(marker.exists())
            self.assertEqual(ct.read_text(encoding="utf-8").strip(), "Standard")
            if os.geteuid() != 0:
                self.assertTrue(sudo_log.exists())

            # Simulate kernel formatting after writing Standard
            ct.write_text("Fast [Standard] Long_Life\n", encoding="utf-8")
            res = _run_provider(BATTERY_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "battery")
            self.assertEqual(payload["state"], "warn")
            self.assertEqual(payload["state_label"], "full")
            self.assertEqual(payload["subtitle"], "live Standard · mode full")
            self.assertEqual(payload["data"]["persistent_mode"], "full")
            self.assertEqual(payload["data"]["live_mode"], "Standard")

            # toggle -> limit
            res = _run_provider(BATTERY_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("battery limit", res.stdout)
            self.assertIn("enforced at boot/resume", res.stdout)
            self.assertFalse(marker.exists())
            self.assertEqual(ct.read_text(encoding="utf-8").strip(), "Long_Life")

            # Simulate kernel formatting after writing Long_Life, then explicit full -> limit
            ct.write_text("Fast Standard [Long_Life]\n", encoding="utf-8")
            res = _run_provider(BATTERY_BIN, ["run", "full"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertTrue(marker.exists())
            self.assertEqual(ct.read_text(encoding="utf-8").strip(), "Standard")

            ct.write_text("Fast [Standard] Long_Life\n", encoding="utf-8")
            res = _run_provider(BATTERY_BIN, ["run", "limit"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertFalse(marker.exists())
            self.assertEqual(ct.read_text(encoding="utf-8").strip(), "Long_Life")

    def test_threshold_backend_and_dynamic_bat1_discovery(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-bat-th-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            home_dir = tdir / "home"
            sysfs_dir = tdir / "power_supply"
            # BAT0 has charge_types without Long_Life; BAT1 is a symlink (like real sysfs)
            # exposing charge_control_end_threshold.
            (sysfs_dir / "BAT0").mkdir(parents=True)
            (sysfs_dir / "BAT0/charge_types").write_text("[Standard] Fast\n", encoding="utf-8")
            bat1_real = tdir / "devices/BAT1"
            bat1_real.mkdir(parents=True)
            (sysfs_dir / "BAT1").symlink_to(bat1_real)
            th = bat1_real / "charge_control_end_threshold"
            th.write_text("80\n", encoding="utf-8")
            marker = tdir / "state/battery-full"
            sudo_log = tdir / "sudo.log"

            _make_stub_sudo(bin_dir, sudo_log)
            _make_stub_systemctl(bin_dir, is_enabled_out="disabled", is_enabled_rc=1)

            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_BATTERY_SYSFS_DIR"] = str(sysfs_dir)
            env["DOTFILES_BATTERY_MARKER"] = str(marker)

            res = _run_provider(BATTERY_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "battery")
            self.assertEqual(payload["state"], "on")
            self.assertEqual(payload["state_label"], "80%")
            self.assertEqual(payload["data"]["backend"], "charge_control_end_threshold")
            self.assertEqual(payload["data"]["battery_name"], "BAT1")
            self.assertEqual(payload["data"]["live_mode"], "80%")
            self.assertEqual(payload["data"]["service_enabled"], False)
            kv_map = {r["key"]: r["value"] for r in payload["rows"] if r["type"] == "kv"}
            self.assertIn(
                "applied immediately (boot unit targets BAT0/charge_types)",
                kv_map["Persistent Mode"],
            )
            self.assertNotIn("enforced at boot/resume", kv_map["Persistent Mode"])
            self.assertIn("targets BAT0/charge_types only", kv_map["Boot Unit"])

            # full -> writes 100 and creates marker
            res = _run_provider(BATTERY_BIN, ["run", "full"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn(
                "applied immediately (boot unit targets BAT0/charge_types)", res.stdout
            )
            self.assertEqual(th.read_text(encoding="utf-8").strip(), "100")
            self.assertTrue(marker.exists())

            # custom limit pct -> writes 75 and removes marker
            env["DOTFILES_BATTERY_LIMIT_PCT"] = "75"
            res = _run_provider(BATTERY_BIN, ["run", "limit"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn(
                "applied immediately (boot unit targets BAT0/charge_types)", res.stdout
            )
            self.assertNotIn("enforced at boot/resume", res.stdout)
            self.assertEqual(th.read_text(encoding="utf-8").strip(), "75")
            self.assertFalse(marker.exists())

            res = _run_provider(BATTERY_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "battery")
            self.assertEqual(payload["state"], "on")
            self.assertEqual(payload["state_label"], "75%")
            self.assertEqual(payload["data"]["live_mode"], "75%")

    def test_unavailable_battery(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-bat-none-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            home_dir = tdir / "home"
            sysfs_dir = tdir / "empty_power_supply"
            sysfs_dir.mkdir(parents=True)
            marker = tdir / "state/battery-full"

            bin_dir.mkdir(parents=True)
            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_BATTERY_SYSFS_DIR"] = str(sysfs_dir)
            env["DOTFILES_BATTERY_MARKER"] = str(marker)

            res = _run_provider(BATTERY_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "battery")
            self.assertEqual(payload["state"], "muted")
            self.assertEqual(payload["state_label"], "n/a")
            self.assertEqual(payload["data"]["available"], False)
            self.assertEqual(payload["data"]["backend"], "none")
            self.assertIsNone(payload["data"]["battery_name"])

            res = _run_provider(BATTERY_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 1)
            self.assertIn("no supported", res.stderr)

    def test_unsupported_charge_types_only_is_unavailable(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-bat-unsup-ct-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            bin_dir.mkdir(parents=True)
            home_dir = tdir / "home"
            sysfs_dir = tdir / "power_supply"
            bat0 = sysfs_dir / "BAT0"
            bat0.mkdir(parents=True)
            (bat0 / "charge_types").write_text("[Standard] Fast\n", encoding="utf-8")
            marker = tdir / "state/battery-full"

            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_BATTERY_SYSFS_DIR"] = str(sysfs_dir)
            env["DOTFILES_BATTERY_MARKER"] = str(marker)

            res = _run_provider(BATTERY_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "battery")
            self.assertEqual(payload["state"], "muted")
            self.assertEqual(payload["state_label"], "n/a")
            self.assertEqual(payload["data"]["available"], False)
            self.assertEqual(payload["data"]["backend"], "none")
            self.assertIsNone(payload["data"]["battery_name"])

            for action in ("toggle", "limit", "full"):
                run_res = _run_provider(BATTERY_BIN, ["run", action], env)
                self.assertEqual(run_res.returncode, 1)
                self.assertIn("no supported", run_res.stderr)

            # Adding charge_control_end_threshold on the same BAT0 falls back cleanly.
            (bat0 / "charge_control_end_threshold").write_text("80\n", encoding="utf-8")
            res = _run_provider(BATTERY_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "battery")
            self.assertEqual(payload["state"], "on")
            self.assertEqual(payload["state_label"], "80%")
            self.assertEqual(payload["data"]["backend"], "charge_control_end_threshold")
            self.assertEqual(payload["data"]["battery_name"], "BAT0")
            kv_map = {r["key"]: r["value"] for r in payload["rows"] if r["type"] == "kv"}
            self.assertIn(
                "applied immediately (boot unit targets BAT0/charge_types)",
                kv_map["Persistent Mode"],
            )
            self.assertNotIn("enforced at boot/resume", kv_map["Persistent Mode"])

    def test_bat1_charge_types_reports_honest_persistence(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-bat1-ct-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            home_dir = tdir / "home"
            sysfs_dir = tdir / "power_supply"
            bat1 = sysfs_dir / "BAT1"
            bat1.mkdir(parents=True)
            ct = bat1 / "charge_types"
            ct.write_text("Standard [Long_Life]\n", encoding="utf-8")
            marker = tdir / "state/battery-full"
            sudo_log = tdir / "sudo.log"

            _make_stub_sudo(bin_dir, sudo_log)
            _make_stub_systemctl(bin_dir, is_enabled_out="enabled", is_enabled_rc=0)

            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_BATTERY_SYSFS_DIR"] = str(sysfs_dir)
            env["DOTFILES_BATTERY_MARKER"] = str(marker)

            res = _run_provider(BATTERY_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "battery")
            self.assertEqual(payload["state"], "on")
            self.assertEqual(payload["state_label"], "80%")
            self.assertEqual(payload["data"]["backend"], "charge_types")
            self.assertEqual(payload["data"]["battery_name"], "BAT1")
            kv_map = {r["key"]: r["value"] for r in payload["rows"] if r["type"] == "kv"}
            self.assertIn(
                "applied immediately (boot unit targets BAT0/charge_types)",
                kv_map["Persistent Mode"],
            )
            self.assertNotIn("enforced at boot/resume", kv_map["Persistent Mode"])
            self.assertIn("targets BAT0/charge_types only", kv_map["Boot Unit"])

            res = _run_provider(BATTERY_BIN, ["run", "full"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn(
                "applied immediately (boot unit targets BAT0/charge_types)", res.stdout
            )
            self.assertEqual(ct.read_text(encoding="utf-8").strip(), "Standard")
            ct.write_text("[Standard] Long_Life\n", encoding="utf-8")
            res = _run_provider(BATTERY_BIN, ["run", "limit"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn(
                "applied immediately (boot unit targets BAT0/charge_types)", res.stdout
            )
            self.assertNotIn("enforced at boot/resume", res.stdout)
            self.assertEqual(ct.read_text(encoding="utf-8").strip(), "Long_Life")

    @unittest.skipIf(os.geteuid() == 0, "runs directly without sudo as root")
    def test_sudo_failure_leaves_marker_untouched(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-bat-sudo-fail-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            home_dir = tdir / "home"
            sysfs_dir = tdir / "power_supply"
            bat0 = sysfs_dir / "BAT0"
            bat0.mkdir(parents=True)
            (bat0 / "charge_types").write_text("Standard [Long_Life]\n", encoding="utf-8")
            marker = tdir / "state/battery-full"

            _write_exec(
                bin_dir / "sudo",
                "#!/usr/bin/env python3\nimport sys\nprint('sudo denied', file=sys.stderr)\nsys.exit(1)\n",
            )
            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_BATTERY_SYSFS_DIR"] = str(sysfs_dir)
            env["DOTFILES_BATTERY_MARKER"] = str(marker)

            res = _run_provider(BATTERY_BIN, ["run", "full"], env)
            self.assertEqual(res.returncode, 1)
            self.assertEqual(res.stdout, "")
            self.assertFalse(marker.exists())

    @unittest.skipIf(os.geteuid() == 0, "noninteractive sudo check applies only to non-root")
    def test_noninteractive_exits_77_without_cached_sudo_and_uses_sudo_n_when_cached(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-bat-nonint-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            home_dir = tdir / "home"
            sysfs_dir = tdir / "power_supply"
            bat0 = sysfs_dir / "BAT0"
            bat0.mkdir(parents=True)
            ct = bat0 / "charge_types"
            ct.write_text("Standard [Long_Life]\n", encoding="utf-8")
            marker = tdir / "state/battery-full"
            sudo_log = tdir / "sudo.log"

            _make_stub_sudo(bin_dir, sudo_log, allow_noninteractive=False)
            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_BATTERY_SYSFS_DIR"] = str(sysfs_dir)
            env["DOTFILES_BATTERY_MARKER"] = str(marker)
            env["DOTFILES_NONINTERACTIVE"] = "1"

            for action in ("limit", "full", "toggle"):
                res = _run_provider(BATTERY_BIN, ["run", action], env)
                self.assertEqual(res.returncode, 77, (action, res.stdout, res.stderr))
            self.assertFalse(marker.exists())
            self.assertEqual(ct.read_text(encoding="utf-8"), "Standard [Long_Life]\n")
            self.assertEqual(
                sudo_log.read_text(encoding="utf-8").splitlines(),
                ["-n true", "-n true", "-n true"],
            )

            # With cached passwordless sudo (`sudo -n true` succeeds), runs `sudo -n sh -c ...`.
            sudo_log.write_text("", encoding="utf-8")
            _make_stub_sudo(bin_dir, sudo_log, allow_noninteractive=True)
            res = _run_provider(BATTERY_BIN, ["run", "full"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertTrue(marker.exists())
            self.assertEqual(ct.read_text(encoding="utf-8").strip(), "Standard")
            logged = sudo_log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(logged), 2, logged)
            self.assertEqual(logged[0], "-n true")
            self.assertTrue(logged[1].startswith("-n sh -c "), logged[1])


class DgpuProviderTests(unittest.TestCase):
    def test_missing_helper(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-dgpu-miss-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            bin_dir.mkdir()
            home_dir = tdir / "home"
            missing = tdir / "no-such-dgpu-display"

            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_DGPU_HELPER"] = str(missing)

            res = _run_provider(DGPU_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "dgpu")
            self.assertEqual(payload["state"], "warn")
            self.assertEqual(payload["state_label"], "warn")
            self.assertEqual(payload["data"]["helper_present"], False)
            self.assertEqual(payload["data"]["setting"], "not-installed")
            self.assertTrue(payload["data"]["advice"])

            res = _run_provider(DGPU_BIN, ["run", "on"], env)
            self.assertEqual(res.returncode, 1)
            self.assertIn("helper missing", res.stderr)

    def test_status_parsing_and_run_delegation(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-dgpu-ok-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            bin_dir.mkdir()
            home_dir = tdir / "home"
            state_file = tdir / "setting"
            state_file.write_text("off\n", encoding="utf-8")
            log_file = tdir / "helper.log"

            helper = _write_exec(
                tdir / "dgpu-display",
                f"""#!/usr/bin/env python3
from pathlib import Path
import sys

arg = sys.argv[1] if len(sys.argv) > 1 else "status"
with open({str(log_file)!r}, "a", encoding="utf-8") as fh:
    fh.write(arg + "\\n")

sf = Path({str(state_file)!r})
if arg == "status":
    setting = sf.read_text(encoding="utf-8").strip()
    print("dGPU      0000:01:00.0, /dev/dri/card1")
    print(f"setting   {{setting}}")
    print("GNOME     ignores it" if setting == "off" else "GNOME     uses it")
    print("power     D3cold, suspended; awake 12% since boot")
    print("open by   nothing (your processes only)")
    if setting == "off":
        print("Log out and back in to apply.")
    sys.exit(0)
if arg in ("on", "off"):
    sf.write_text(arg + "\\n", encoding="utf-8")
    print(f"{{arg}}: in effect")
    sys.exit(0)
sys.exit(2)
""",
            )

            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_DGPU_HELPER"] = str(helper)

            # status when off + advice
            res = _run_provider(DGPU_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "dgpu")
            self.assertEqual(payload["state"], "off")
            self.assertEqual(payload["state_label"], "off")
            self.assertEqual(payload["heading"], "NVIDIA dGPU")
            self.assertEqual(payload["subtitle"], "GNOME: ignores it")
            self.assertEqual(
                payload["data"],
                {
                    "helper_present": True,
                    "pci": "0000:01:00.0, /dev/dri/card1",
                    "setting": "off",
                    "gnome": "ignores it",
                    "power": "D3cold, suspended; awake 12% since boot",
                    "open_by": "nothing (your processes only)",
                    "advice": ["Log out and back in to apply."],
                },
            )
            warn_rows = [r for r in payload["rows"] if r["type"] == "warn"]
            self.assertEqual(
                warn_rows, [{"type": "warn", "text": "Log out and back in to apply."}]
            )
            toggle_act = next(a for a in payload["actions"] if a["id"] == "toggle")
            self.assertEqual(toggle_act["mode"], "foreground")
            self.assertEqual(toggle_act["pause"], "always")

            # toggle off -> on
            res = _run_provider(DGPU_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("on: in effect", res.stdout)
            self.assertEqual(state_file.read_text(encoding="utf-8").strip(), "on")

            # status when on (no advice)
            res = _run_provider(DGPU_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "dgpu")
            self.assertEqual(payload["state"], "on")
            self.assertEqual(payload["state_label"], "on")
            self.assertEqual(payload["data"]["advice"], [])

            # toggle on -> off, explicit on, explicit off
            res = _run_provider(DGPU_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(state_file.read_text(encoding="utf-8").strip(), "off")

            res = _run_provider(DGPU_BIN, ["run", "on"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(state_file.read_text(encoding="utf-8").strip(), "on")

            res = _run_provider(DGPU_BIN, ["run", "off"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(state_file.read_text(encoding="utf-8").strip(), "off")

    def test_helper_failure_is_reported_and_toggle_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-dgpu-fail-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            bin_dir.mkdir()
            home_dir = tdir / "home"
            log_file = tdir / "helper.log"
            helper = _write_exec(
                tdir / "dgpu-display",
                f"""#!/usr/bin/env python3
import sys
with open({str(log_file)!r}, "a", encoding="utf-8") as fh:
    fh.write(" ".join(sys.argv[1:]) + "\\n")
print("dgpu-display: no NVIDIA display controller on the PCI bus", file=sys.stderr)
sys.exit(1)
""",
            )
            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_DGPU_HELPER"] = str(helper)

            res = _run_provider(DGPU_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "dgpu")
            self.assertEqual(payload["state"], "warn")
            self.assertEqual(payload["data"]["setting"], "error")
            self.assertIn("no NVIDIA display controller", payload["data"]["gnome"])

            log_file.write_text("", encoding="utf-8")
            res = _run_provider(DGPU_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 1)
            self.assertEqual(log_file.read_text(encoding="utf-8").splitlines(), ["status"])

    def test_malformed_helper_output_toggle_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-dgpu-malformed-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            bin_dir.mkdir()
            home_dir = tdir / "home"
            log_file = tdir / "helper.log"
            out_file = tdir / "status.out"
            out_file.write_text("unexpected malformed line without setting\n", encoding="utf-8")

            helper = _write_exec(
                tdir / "dgpu-display",
                f"""#!/usr/bin/env python3
from pathlib import Path
import sys
with open({str(log_file)!r}, "a", encoding="utf-8") as fh:
    fh.write(" ".join(sys.argv[1:]) + "\\n")
if sys.argv[1:2] == ["status"]:
    sys.stdout.write(Path({str(out_file)!r}).read_text(encoding="utf-8"))
    sys.exit(0)
sys.exit(0)
""",
            )
            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_DGPU_HELPER"] = str(helper)

            # Missing setting -> parsed as "unknown" -> toggle MUST exit 1 without turning dGPU off.
            res = _run_provider(DGPU_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "dgpu")
            self.assertEqual(payload["data"]["setting"], "unknown")

            log_file.write_text("", encoding="utf-8")
            res = _run_provider(DGPU_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 1)
            self.assertIn("unknown", res.stderr)
            self.assertEqual(log_file.read_text(encoding="utf-8").splitlines(), ["status"])

            # Any other non-(on|off) setting -> also rejected without invoking helper.
            out_file.write_text("setting   maybe\n", encoding="utf-8")
            log_file.write_text("", encoding="utf-8")
            res = _run_provider(DGPU_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 1)
            self.assertIn("maybe", res.stderr)
            self.assertEqual(log_file.read_text(encoding="utf-8").splitlines(), ["status"])

    @unittest.skipIf(os.geteuid() == 0, "noninteractive sudo check applies only to non-root")
    def test_noninteractive_exits_77_without_cached_sudo_and_uses_sudo_n_when_cached(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-dgpu-nonint-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            home_dir = tdir / "home"
            state_file = tdir / "setting"
            state_file.write_text("off\n", encoding="utf-8")
            helper_log = tdir / "helper.log"
            sudo_log = tdir / "sudo.log"

            helper = _write_exec(
                tdir / "dgpu-display",
                f"""#!/usr/bin/env python3
from pathlib import Path
import sys
arg = sys.argv[1] if len(sys.argv) > 1 else "status"
with open({str(helper_log)!r}, "a", encoding="utf-8") as fh:
    fh.write(arg + "\\n")
sf = Path({str(state_file)!r})
if arg == "status":
    print(f"setting   {{sf.read_text(encoding='utf-8').strip()}}")
    sys.exit(0)
if arg in ("on", "off"):
    sf.write_text(arg + "\\n", encoding="utf-8")
    print(f"{{arg}}: in effect")
    sys.exit(0)
sys.exit(2)
""",
            )
            _make_stub_sudo(bin_dir, sudo_log, allow_noninteractive=False)
            env = _base_env(bin_dir, home_dir)
            env["DOTFILES_DGPU_HELPER"] = str(helper)
            env["DOTFILES_NONINTERACTIVE"] = "1"

            for action in ("on", "off", "toggle"):
                res = _run_provider(DGPU_BIN, ["run", action], env)
                self.assertEqual(res.returncode, 77, (action, res.stdout, res.stderr))
            self.assertEqual(state_file.read_text(encoding="utf-8").strip(), "off")
            self.assertEqual(
                sudo_log.read_text(encoding="utf-8").splitlines(),
                ["-n true", "-n true", "-n true"],
            )
            self.assertEqual(helper_log.read_text(encoding="utf-8").splitlines(), ["status"])

            # With cached passwordless sudo, invokes `sudo -n -- <helper> <target>`.
            sudo_log.write_text("", encoding="utf-8")
            helper_log.write_text("", encoding="utf-8")
            _make_stub_sudo(bin_dir, sudo_log, allow_noninteractive=True)
            res = _run_provider(DGPU_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(state_file.read_text(encoding="utf-8").strip(), "on")
            self.assertEqual(
                sudo_log.read_text(encoding="utf-8").splitlines(),
                ["-n true", f"-n -- {helper} on"],
            )
            self.assertEqual(
                helper_log.read_text(encoding="utf-8").splitlines(), ["status", "on"]
            )


class RefreshProviderTests(unittest.TestCase):
    def test_status_and_actions(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-refresh-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            home_dir = tdir / "home"
            unit_file = home_dir / ".config/systemd/user/refresh-rate-on-power.service"
            unit_file.parent.mkdir(parents=True)
            unit_file.write_text("[Unit]\nDescription=test\n", encoding="utf-8")

            state_file = tdir / "unit.state"
            state_file.write_text("inactive\n", encoding="utf-8")
            log_file = tdir / "systemctl.log"

            _make_stub_systemctl(bin_dir, state_file=state_file, log_path=log_file)
            env = _base_env(bin_dir, home_dir)

            # Inactive status
            res = _run_provider(REFRESH_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "refresh")
            self.assertEqual(payload["state"], "off")
            self.assertEqual(payload["state_label"], "off")
            self.assertEqual(payload["heading"], "Display Refresh Rate")
            self.assertEqual(payload["subtitle"], "60 Hz on battery (inactive)")
            self.assertEqual(
                payload["data"],
                {
                    "unit_present": True,
                    "active": False,
                    "service_state": "inactive",
                },
            )
            act_map = {a["id"]: a for a in payload["actions"]}
            self.assertEqual(act_map["toggle"]["mode"], "background")
            self.assertEqual(act_map["restart"]["key"], "restart")
            self.assertEqual(act_map["restart"]["label"], "reload")
            self.assertEqual(act_map["restart"]["mode"], "background")
            self.assertEqual(act_map["sync"]["mode"], "sync")

            # toggle inactive -> active
            res = _run_provider(REFRESH_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("ON", res.stdout)

            # Active status
            res = _run_provider(REFRESH_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "refresh")
            self.assertEqual(payload["state"], "on")
            self.assertEqual(payload["state_label"], "on")
            self.assertEqual(payload["subtitle"], "60 Hz on battery (active)")
            self.assertEqual(payload["data"]["active"], True)

            # toggle active -> inactive
            res = _run_provider(REFRESH_BIN, ["run", "toggle"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("OFF", res.stdout)
            self.assertEqual(state_file.read_text(encoding="utf-8").strip(), "inactive")

            # on / restart / off
            res = _run_provider(REFRESH_BIN, ["run", "on"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(state_file.read_text(encoding="utf-8").strip(), "active")

            res = _run_provider(REFRESH_BIN, ["run", "restart"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("Restarted", res.stdout)

            res = _run_provider(REFRESH_BIN, ["run", "off"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(state_file.read_text(encoding="utf-8").strip(), "inactive")

            # Missing unit file reflected in status
            unit_file.unlink()
            res = _run_provider(REFRESH_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "refresh")
            self.assertEqual(payload["data"]["unit_present"], False)

    def test_systemctl_failure_propagates_nonzero(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-refresh-fail-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "bin"
            home_dir = tdir / "home"
            state_file = tdir / "unit.state"
            state_file.write_text("inactive\n", encoding="utf-8")

            _make_stub_systemctl(
                bin_dir, state_file=state_file, fail_verbs={"start"}
            )
            env = _base_env(bin_dir, home_dir)

            res = _run_provider(REFRESH_BIN, ["run", "on"], env)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("simulated failure", res.stderr)

    def test_missing_systemctl_and_home_fallback(self) -> None:
        with tempfile.TemporaryDirectory(prefix="hw-refresh-no-sc-") as tmp:
            tdir = Path(tmp)
            bin_dir = tdir / "empty-bin"
            bin_dir.mkdir()
            home_dir = tdir / "home"
            unit_file = home_dir / ".config/systemd/user/refresh-rate-on-power.service"
            unit_file.parent.mkdir(parents=True)
            unit_file.write_text("[Unit]\nDescription=test\n", encoding="utf-8")

            # Use a PATH containing only a dir with python3 symlink and no systemctl.
            (bin_dir / "python3").symlink_to(sys.executable)
            env = {
                "PATH": str(bin_dir),
                "HOME": str(home_dir),
                "LC_ALL": "C.UTF-8",
                "PYTHONDONTWRITEBYTECODE": "1",
            }
            res = _run_provider(REFRESH_BIN, ["status"], env)
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = validate_v1_status(self, res.stdout, "refresh")
            self.assertEqual(payload["state"], "off")
            self.assertEqual(payload["data"]["unit_present"], True)
            self.assertEqual(payload["data"]["service_state"], "unavailable")

            res = _run_provider(REFRESH_BIN, ["run", "on"], env)
            self.assertEqual(res.returncode, 1)
            self.assertIn("systemctl not found", res.stderr)


if __name__ == "__main__":
    unittest.main()
