#!/usr/bin/env python3
"""End-to-end integration tests for external `hardware.d/` providers.

Exercises the real compiled `dotfiles` binary in isolated temporary `HOME` and
`context.json` environments against the M2 hardware provider v1 contract:
  a) Custom provider happy path, CLI `hardware run`, `--help` safety, and
     bundle-vs-machine trust allowlist precedence.
  b) Chaos & fail-closed security matrix (untrusted scripts, missing providers,
     malformed JSON, incompatible schema_version, spoofed IDs, unsafe edit_path
     or action IDs, group/world-writable permissions, symlink escape outside
     `hardware.d/`, oversized stdout >256 KiB, 2 s timeout isolation, and
     secret environment variable isolation).
  c) Built-in vs external parity and strict mutual exclusion using deployed
     `executable_keymap` and `executable_battery` with stubbed system tools and
     `DOTFILES_HARDWARE_BUILTIN=1`.
"""

from __future__ import annotations

import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from app_binary import find_app

ROOT = Path(__file__).resolve().parents[1]
PY = sys.executable

SECRET_ENV_PROBE = {
    "GH_TOKEN": "secret-1",
    "OPENAI_API_KEY": "secret-2",
    "AWS_SECRET_ACCESS_KEY": "secret-3",
    "GITHUB_TOKEN": "secret-4",
    "ANTHROPIC_API_KEY": "secret-5",
    "SSH_AUTH_SOCK": "/tmp/dotfiles-fake-ssh-agent.sock",
}

KEYMAP_REQUIRED_KEYS = {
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

BATTERY_REQUIRED_KEYS = {
    "available",
    "backend",
    "battery_name",
    "persistent_mode",
    "live_mode",
    "available_modes",
    "service_enabled",
}

REFRESH_REQUIRED_KEYS = {
    "unit_present",
    "active",
    "service_state",
}

LOGID_REQUIRED_KEYS = {
    "binary",
    "active",
    "service_state",
    "config_present",
}


def _mkdir_safe(path: Path, mode: int = 0o755) -> None:
    """Create directory tree and explicitly enforce non-group/world-writable mode."""
    parts_to_fix: list[Path] = []
    cur = path
    while not cur.exists() and cur != cur.parent:
        parts_to_fix.append(cur)
        cur = cur.parent
    path.mkdir(parents=True, exist_ok=True)
    for created in reversed(parts_to_fix):
        os.chmod(created, mode)
    os.chmod(path, mode)


def _write_exec(path: Path, content: str, mode: int = 0o755) -> None:
    _mkdir_safe(path.parent, 0o755)
    path.write_text(content, encoding="utf-8")
    os.chmod(path, mode)


def _card_payload(provider_id: str, **overrides: object) -> dict[str, object]:
    payload: dict[str, object] = {
        "schema_version": 1,
        "id": provider_id,
        "title": f"Provider {provider_id}",
        "state": "on",
        "state_label": "ok",
        "heading": f"Provider {provider_id}",
        "subtitle": f"{provider_id} ready",
        "cli_summary": f"{provider_id} ok",
        "rows": [{"type": "kv", "key": "Status", "value": "ok"}],
        "actions": [
            {
                "id": "toggle",
                "key": "toggle",
                "label": "toggle",
                "mode": "background",
                "pause": "never",
            }
        ],
        "data": {"ok": True},
    }
    payload.update(overrides)
    return payload


def _static_provider_script(payload: dict[str, object], marker: Path | None = None) -> str:
    lines = [f"#!{PY}", "import json, sys"]
    if marker is not None:
        lines.append("from pathlib import Path")
        lines.append(f"Path({str(marker)!r}).write_text('executed\\n', encoding='utf-8')")
    lines.extend(
        [
            "if sys.argv[1:2] == ['status']:",
            f"    print(json.dumps({payload!r}))",
            "    raise SystemExit(0)",
            "if sys.argv[1:2] == ['run']:",
            "    print('ran ' + ' '.join(sys.argv[2:]))",
            "    raise SystemExit(0)",
            "raise SystemExit(2)",
        ]
    )
    return "\n".join(lines) + "\n"


def _write_context(
    home: Path,
    source: Path,
    *,
    providers: list[str] | None = None,
    bundles: list[str] | None = None,
    bundle_defs: dict[str, dict[str, object]] | None = None,
) -> None:
    machine_spec: dict[str, object] = {"bundles": list(bundles if bundles is not None else ["core"])}
    if providers is not None:
        machine_spec["hardware_providers"] = list(providers)
    ctx = {
        "schema_version": 1,
        "source_dir": str(source),
        "working_tree": str(source),
        "machine": "test-host",
        "theme": "rose-pine",
        "machines": {"test-host": machine_spec},
        "bundles": bundle_defs if bundle_defs is not None else {"core": {"description": "core"}},
    }
    ctx_path = home / ".config/dotfiles/context.json"
    _mkdir_safe(ctx_path.parent, 0o755)
    ctx_path.write_text(json.dumps(ctx, indent=2) + "\n", encoding="utf-8")


def _setup_isolated(
    root: Path,
    *,
    providers: list[str] | None = None,
    bundles: list[str] | None = None,
    bundle_defs: dict[str, dict[str, object]] | None = None,
) -> tuple[dict[str, str], Path, Path, Path, Path]:
    home = root / "home"
    source = root / "source"
    stub_bin = root / "stub-bin"
    hw_dir = home / ".local/libexec/dotfiles/hardware.d"
    for d in (
        home,
        source,
        stub_bin,
        home / ".local",
        home / ".local/libexec",
        home / ".local/libexec/dotfiles",
        hw_dir,
    ):
        _mkdir_safe(d, 0o755)

    _write_context(home, source, providers=providers, bundles=bundles, bundle_defs=bundle_defs)

    path_parts = [str(stub_bin)]
    py_dir = str(Path(PY).parent)
    if py_dir not in ("/usr/bin", "/bin"):
        path_parts.append(py_dir)
    path_parts.extend(["/usr/bin", "/bin"])

    env = {
        "HOME": str(home),
        "USER": "tester",
        "LOGNAME": "tester",
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "PATH": os.pathsep.join(path_parts),
        "TERM": "xterm-256color",
        "NO_COLOR": "1",
    }
    return env, home, source, stub_bin, hw_dir


def _run(
    argv: list[str],
    *,
    env: dict[str, str],
    cwd: Path,
    timeout: float = 15.0,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        argv,
        cwd=cwd,
        env=env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        check=False,
        timeout=timeout,
    )


def _cards_by_id(report: dict[str, object]) -> dict[str, dict[str, object]]:
    cards = report.get("cards")
    assert isinstance(cards, list), f"expected list 'cards' in hardware report: {report}"
    by_id: dict[str, dict[str, object]] = {}
    for card in cards:
        assert isinstance(card, dict) and isinstance(card.get("id"), str), card
        cid = card["id"]
        assert cid not in by_id, f"duplicate card id {cid!r} in hardware report: {cards}"
        by_id[cid] = card
    return by_id


def _card_state(card: dict[str, object]) -> str:
    return str(card.get("state", "")).lower()


def _status_row_labels(output: str) -> list[str]:
    labels: list[str] = []
    for line in output.splitlines():
        m = re.match(r"^\s+[✓▲✗●○]\s+(\S+)", line)
        if m:
            labels.append(m.group(1).lower())
    return labels


def test_happy_path_and_precedence(app_bin: str) -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-happy-") as tmp:
        root = Path(tmp)
        env, home, source, _stub_bin, hw_dir = _setup_isolated(root, providers=["demo-fan"])
        inv_log = root / "demo-fan.jsonl"

        _write_exec(
            hw_dir / "demo-fan",
            f"#!{PY}\n"
            "import json, sys\n"
            "from pathlib import Path\n"
            f"LOG = Path({str(inv_log)!r})\n"
            "args = sys.argv[1:]\n"
            "LOG.open('a', encoding='utf-8').write(json.dumps(args) + '\\n')\n"
            "if args == ['status']:\n"
            "    print(json.dumps({\n"
            "        'schema_version': 1,\n"
            "        'id': 'demo-fan',\n"
            "        'title': 'Demo Fan',\n"
            "        'state': 'on',\n"
            "        'state_label': '2400 RPM',\n"
            "        'heading': 'Demo Fan Controller',\n"
            "        'subtitle': '2400 RPM · balanced',\n"
            "        'cli_summary': '2400 RPM (balanced)',\n"
            "        'rows': [\n"
            "            {'type': 'kv', 'key': 'Speed', 'value': '2400 RPM'},\n"
            "            {'type': 'section', 'title': 'Profile'},\n"
            "            {'type': 'text', 'text': 'Balanced thermal curve'},\n"
            "        ],\n"
            "        'actions': [\n"
            "            {'id': 'boost', 'key': 'toggle', 'label': 'boost', 'mode': 'background', 'pause': 'never'},\n"
            "        ],\n"
            "        'data': {'rpm': 2400, 'mode': 'balanced'},\n"
            "    }))\n"
            "    raise SystemExit(0)\n"
            "if args == ['run', 'boost']:\n"
            "    print('demo-fan boosted to 4800 RPM')\n"
            "    raise SystemExit(0)\n"
            "if args == ['run', 'fail']:\n"
            "    print('demo-fan boost rejected', file=sys.stderr)\n"
            "    raise SystemExit(5)\n"
            "raise SystemExit(2)\n",
        )

        # `--help` must never execute providers.
        for help_argv in (
            [app_bin, "hardware", "--help"],
            [app_bin, "hardware", "run", "--help"],
        ):
            help_res = _run(help_argv, env=env, cwd=home)
            assert help_res.returncode == 0, help_res.stdout + help_res.stderr
        assert not inv_log.exists(), f"--help executed demo-fan: {inv_log.read_text()}"

        # `hardware status --json` returns card + data.
        st_res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert st_res.returncode == 0, st_res.stdout + st_res.stderr
        st_report = json.loads(st_res.stdout)
        cards = _cards_by_id(st_report)
        assert list(cards) == ["demo-fan"], cards
        fan_card = cards["demo-fan"]
        assert fan_card["title"] == "Demo Fan", fan_card
        assert _card_state(fan_card) == "on", fan_card
        assert fan_card["state_label"] == "2400 RPM", fan_card
        assert fan_card.get("data") == {"rpm": 2400, "mode": "balanced"}, fan_card

        # Human `hardware status` renders custom provider cleanly.
        human_res = _run([app_bin, "hardware", "status"], env=env, cwd=home)
        assert human_res.returncode == 0, human_res.stdout + human_res.stderr
        assert "demo-fan" in human_res.stdout.lower() or "2400 rpm" in human_res.stdout.lower(), human_res.stdout

        # `hardware run demo-fan status --json` (and default action `run demo-fan --json`) prints data.
        for run_status_argv in (
            [app_bin, "hardware", "run", "demo-fan", "status", "--json"],
            [app_bin, "hardware", "run", "demo-fan", "--json"],
        ):
            rs = _run(run_status_argv, env=env, cwd=home)
            assert rs.returncode == 0, rs.stdout + rs.stderr
            assert json.loads(rs.stdout) == {"rpm": 2400, "mode": "balanced"}, rs.stdout

        # `hardware run demo-fan boost` executes `run boost` and succeeds.
        boost_res = _run([app_bin, "hardware", "run", "demo-fan", "boost"], env=env, cwd=home)
        assert boost_res.returncode == 0, boost_res.stdout + boost_res.stderr
        assert "demo-fan boosted to 4800 RPM" in boost_res.stdout, boost_res.stdout

        # `hardware run demo-fan fail` executes `run fail` and propagates exact exit code 5.
        fail_res = _run([app_bin, "hardware", "run", "demo-fan", "fail"], env=env, cwd=home)
        assert fail_res.returncode == 5, (fail_res.returncode, fail_res.stdout + fail_res.stderr)

        calls = [json.loads(line) for line in inv_log.read_text(encoding="utf-8").splitlines() if line.strip()]
        assert ["run", "boost"] in calls, calls
        assert ["run", "fail"] in calls, calls

        # Precedence: bundle order (deduplicated) when machine omits `hardware_providers`,
        # then machine override wins in exact declared order.
        second_marker = root / "second.ran"
        _write_exec(hw_dir / "first", _static_provider_script(_card_payload("first")))
        _write_exec(hw_dir / "second", _static_provider_script(_card_payload("second"), marker=second_marker))
        _write_exec(hw_dir / "third", _static_provider_script(_card_payload("third")))

        bundle_defs = {
            "core": {"description": "core"},
            "b1": {"description": "b1", "hardware_providers": ["first", "second"]},
            "b2": {"description": "b2", "hardware_providers": ["second", "third"]},
        }
        _write_context(home, source, providers=None, bundles=["core", "b1", "b2"], bundle_defs=bundle_defs)
        b_res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert b_res.returncode == 0, b_res.stdout + b_res.stderr
        assert [c["id"] for c in json.loads(b_res.stdout)["cards"]] == ["first", "second", "third"]

        second_marker.unlink(missing_ok=True)
        _write_context(
            home,
            source,
            providers=["third", "first"],
            bundles=["core", "b1", "b2"],
            bundle_defs=bundle_defs,
        )
        m_res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert m_res.returncode == 0, m_res.stdout + m_res.stderr
        assert [c["id"] for c in json.loads(m_res.stdout)["cards"]] == ["third", "first"]
        assert not second_marker.exists(), "provider excluded by machine override must not execute"

    print("ok       happy path, CLI run, --help safety, and allowlist precedence")


def test_untrusted_and_missing(app_bin: str) -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-trust-") as tmp:
        root = Path(tmp)
        env, home, _source, _stub_bin, hw_dir = _setup_isolated(root, providers=["ghost", "good-card"])

        untrusted_marker = root / "untrusted.ran"
        _write_exec(
            hw_dir / "untrusted",
            _static_provider_script(_card_payload("untrusted"), marker=untrusted_marker),
        )
        _write_exec(hw_dir / "good-card", _static_provider_script(_card_payload("good-card")))

        help_res = _run([app_bin, "hardware", "--help"], env=env, cwd=home)
        assert help_res.returncode == 0, help_res.stdout + help_res.stderr

        st_res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert st_res.returncode == 0, st_res.stdout + st_res.stderr
        cards = _cards_by_id(json.loads(st_res.stdout))
        assert list(cards) == ["ghost", "good-card"], cards
        assert "untrusted" not in cards, cards
        assert _card_state(cards["ghost"]) == "error", cards["ghost"]
        assert _card_state(cards["good-card"]) == "on", cards["good-card"]

        run_untrusted = _run([app_bin, "hardware", "run", "untrusted", "toggle"], env=env, cwd=home)
        assert run_untrusted.returncode != 0, run_untrusted.stdout + run_untrusted.stderr
        assert not untrusted_marker.exists(), "untrusted provider must never execute"

        run_missing = _run([app_bin, "hardware", "run", "ghost", "toggle"], env=env, cwd=home)
        assert run_missing.returncode != 0, run_missing.stdout + run_missing.stderr

    print("ok       untrusted provider never executed; missing provider emits error card & non-zero run")


def test_malformed_and_validation_chaos(app_bin: str) -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-chaos-") as tmp:
        root = Path(tmp)
        providers = [
            "bad-json",
            "bad-schema",
            "alpha",
            "bad-edit",
            "bad-action",
            "huge-out",
            "good-card",
        ]
        env, home, _source, _stub_bin, hw_dir = _setup_isolated(root, providers=providers)

        _write_exec(hw_dir / "bad-json", f"#!{PY}\nprint('not valid json {{{{')\n")
        _write_exec(
            hw_dir / "bad-schema",
            _static_provider_script(_card_payload("bad-schema", schema_version=2)),
        )
        _write_exec(
            hw_dir / "alpha",
            _static_provider_script(_card_payload("beta")),
        )
        _write_exec(
            hw_dir / "bad-edit",
            _static_provider_script(_card_payload("bad-edit", edit_path="../../etc/passwd")),
        )
        _write_exec(
            hw_dir / "bad-action",
            _static_provider_script(
                _card_payload(
                    "bad-action",
                    actions=[
                        {
                            "id": "bad;cmd",
                            "key": "toggle",
                            "label": "bad",
                            "mode": "background",
                            "pause": "never",
                        }
                    ],
                )
            ),
        )
        _write_exec(
            hw_dir / "huge-out",
            f"#!{PY}\n"
            "import json\n"
            "payload = {\n"
            "    'schema_version': 1,\n"
            "    'id': 'huge-out',\n"
            "    'title': 'Huge',\n"
            "    'state': 'on',\n"
            "    'state_label': 'ok',\n"
            "    'heading': 'Huge',\n"
            "    'subtitle': 'oversized',\n"
            "    'rows': [],\n"
            "    'actions': [],\n"
            "    'data': {'pad': 'x' * 300000},\n"
            "}\n"
            "try:\n"
            "    print(json.dumps(payload), flush=True)\n"
            "except BrokenPipeError:\n"
            "    pass\n",
        )
        _write_exec(hw_dir / "good-card", _static_provider_script(_card_payload("good-card")))

        res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert res.returncode == 0, res.stdout + res.stderr
        cards = _cards_by_id(json.loads(res.stdout))

        assert "beta" not in cards, f"spoofed id 'beta' leaked into cards: {cards}"
        for bad_id in ("bad-json", "bad-schema", "alpha", "bad-edit", "bad-action", "huge-out"):
            assert bad_id in cards, f"missing error card for {bad_id}: {cards}"
            assert _card_state(cards[bad_id]) == "error", f"{bad_id} was not rejected: {cards[bad_id]}"

        assert _card_state(cards["good-card"]) == "on", cards["good-card"]
        assert cards["good-card"].get("data") == {"ok": True}, cards["good-card"]

    print("ok       invalid JSON, schema v2, spoofed ID, bad edit_path/action, and >256 KiB rejected")


def test_filesystem_security_boundaries(app_bin: str) -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-fssec-") as tmp:
        root = Path(tmp)
        env, home, _source, _stub_bin, hw_dir = _setup_isolated(
            root,
            providers=["perm-775", "perm-777", "escape", "good-card"],
        )

        m775 = root / "perm-775.ran"
        m777 = root / "perm-777.ran"
        m_esc = root / "escape.ran"

        _write_exec(
            hw_dir / "perm-775",
            _static_provider_script(_card_payload("perm-775"), marker=m775),
            mode=0o775,
        )
        _write_exec(
            hw_dir / "perm-777",
            _static_provider_script(_card_payload("perm-777"), marker=m777),
            mode=0o777,
        )
        outside = root / "outside-provider"
        _write_exec(
            outside,
            _static_provider_script(_card_payload("escape"), marker=m_esc),
            mode=0o755,
        )
        (hw_dir / "escape").symlink_to(outside)
        _write_exec(hw_dir / "good-card", _static_provider_script(_card_payload("good-card")))

        res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert res.returncode == 0, res.stdout + res.stderr
        cards = _cards_by_id(json.loads(res.stdout))

        for bad_id in ("perm-775", "perm-777", "escape"):
            assert _card_state(cards[bad_id]) == "error", cards[bad_id]
        assert _card_state(cards["good-card"]) == "on", cards["good-card"]

        for bad_id in ("perm-775", "perm-777", "escape"):
            run_res = _run([app_bin, "hardware", "run", bad_id, "toggle"], env=env, cwd=home)
            assert run_res.returncode != 0, f"run {bad_id} must fail: {run_res.stdout + run_res.stderr}"

        for marker in (m775, m777, m_esc):
            assert not marker.exists(), f"insecure provider executed: {marker}"

    # Group/world-writable `hardware.d/` directory itself must also fail closed.
    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-dirmode-") as tmp:
        root = Path(tmp)
        env, home, _source, _stub_bin, hw_dir = _setup_isolated(root, providers=["inside"])
        marker = root / "inside.ran"
        _write_exec(hw_dir / "inside", _static_provider_script(_card_payload("inside"), marker=marker))
        os.chmod(hw_dir, 0o777)

        res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert res.returncode == 0, res.stdout + res.stderr
        cards = _cards_by_id(json.loads(res.stdout))
        assert _card_state(cards["inside"]) == "error", cards["inside"]
        assert not marker.exists(), "provider inside world-writable hardware.d/ must never execute"

    # Symlinked `hardware.d/` directory itself must also fail closed.
    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-dirlink-") as tmp:
        root = Path(tmp)
        env, home, _source, _stub_bin, hw_dir = _setup_isolated(root, providers=["linked"])
        marker = root / "linked.ran"
        real_dir = root / "real-hw-dir"
        _mkdir_safe(real_dir, 0o755)
        _write_exec(real_dir / "linked", _static_provider_script(_card_payload("linked"), marker=marker))
        hw_dir.rmdir()
        hw_dir.symlink_to(real_dir)

        res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert res.returncode == 0, res.stdout + res.stderr
        cards = _cards_by_id(json.loads(res.stdout))
        assert _card_state(cards["linked"]) == "error", cards["linked"]
        assert not marker.exists(), "provider inside symlinked hardware.d/ must never execute"

    # Group-writable ancestor directory (`.local/libexec` mode 0o775) must fail closed.
    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-ancmode-") as tmp:
        root = Path(tmp)
        env, home, _source, _stub_bin, hw_dir = _setup_isolated(root, providers=["inside"])
        marker = root / "inside.ran"
        _write_exec(hw_dir / "inside", _static_provider_script(_card_payload("inside"), marker=marker))
        os.chmod(home / ".local/libexec", 0o775)

        res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert res.returncode == 0, res.stdout + res.stderr
        cards = _cards_by_id(json.loads(res.stdout))
        assert _card_state(cards["inside"]) == "error", cards["inside"]
        run_res = _run([app_bin, "hardware", "run", "inside", "toggle"], env=env, cwd=home)
        assert run_res.returncode != 0, run_res.stdout + run_res.stderr
        assert not marker.exists(), "provider under group-writable ancestor must never execute"

    # Symlinked ancestor directory (`.local/libexec` symlink) must fail closed.
    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-anclink-") as tmp:
        root = Path(tmp)
        env, home, _source, _stub_bin, hw_dir = _setup_isolated(root, providers=["inside"])
        marker = root / "inside.ran"
        real_libexec = root / "real-libexec"
        real_hw_dir = real_libexec / "dotfiles/hardware.d"
        for d in (real_libexec, real_libexec / "dotfiles", real_hw_dir):
            _mkdir_safe(d, 0o755)
        _write_exec(
            real_hw_dir / "inside",
            _static_provider_script(_card_payload("inside"), marker=marker),
        )
        shutil.rmtree(home / ".local/libexec")
        (home / ".local/libexec").symlink_to(real_libexec)

        res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert res.returncode == 0, res.stdout + res.stderr
        cards = _cards_by_id(json.loads(res.stdout))
        assert _card_state(cards["inside"]) == "error", cards["inside"]
        run_res = _run([app_bin, "hardware", "run", "inside", "toggle"], env=env, cwd=home)
        assert run_res.returncode != 0, run_res.stdout + run_res.stderr
        assert not marker.exists(), "provider under symlinked ancestor must never execute"

    print("ok       0o775/0o777 providers, escaping symlink, and insecure hardware.d/ancestors fail closed")


def test_timeout_isolation(app_bin: str) -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-timeout-") as tmp:
        root = Path(tmp)
        env, home, _source, _stub_bin, hw_dir = _setup_isolated(
            root,
            providers=["slow-stuck", "fast-ok"],
        )

        _write_exec(hw_dir / "slow-stuck", f"#!{PY}\nimport time\ntime.sleep(10)\n")
        _write_exec(
            hw_dir / "fast-ok",
            _static_provider_script(_card_payload("fast-ok", data={"fast": True})),
        )

        t0 = time.monotonic()
        res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home, timeout=8.0)
        elapsed = time.monotonic() - t0

        assert res.returncode == 0, res.stdout + res.stderr
        assert elapsed < 5.0, f"hardware status stalled for {elapsed:.2f}s (expected ~2s timeout)"
        cards = _cards_by_id(json.loads(res.stdout))
        stuck = cards["slow-stuck"]
        assert _card_state(stuck) == "error", stuck
        stuck_blob = json.dumps(stuck).lower()
        assert any(tok in stuck_blob for tok in ("timeout", "timed out", "deadline", "2000")), stuck

        fast = cards["fast-ok"]
        assert _card_state(fast) == "on", fast
        assert fast.get("data") == {"fast": True}, fast

    print(f"ok       2s timeout isolation passed ({elapsed:.2f}s total; fast sibling ok)")


def test_secret_env_isolation(app_bin: str) -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-env-") as tmp:
        root = Path(tmp)
        env, home, _source, _stub_bin, hw_dir = _setup_isolated(root, providers=["env-audit"])
        status_dump = root / "env-status.json"
        run_dump = root / "env-run.json"
        secret_keys = sorted(SECRET_ENV_PROBE)

        _write_exec(
            hw_dir / "env-audit",
            f"#!{PY}\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            f"STATUS_DUMP = Path({str(status_dump)!r})\n"
            f"RUN_DUMP = Path({str(run_dump)!r})\n"
            f"SECRETS = {secret_keys!r}\n"
            "snap = dict(os.environ)\n"
            "leaked = [k for k in SECRETS if k in snap]\n"
            "if sys.argv[1:2] == ['status']:\n"
            "    STATUS_DUMP.write_text(json.dumps(snap), encoding='utf-8')\n"
            "    print(json.dumps({\n"
            "        'schema_version': 1,\n"
            "        'id': 'env-audit',\n"
            "        'title': 'Env Audit',\n"
            "        'state': 'on' if not leaked else 'error',\n"
            "        'state_label': 'clean' if not leaked else 'leaked',\n"
            "        'heading': 'Env Audit',\n"
            "        'subtitle': 'clean' if not leaked else ','.join(leaked),\n"
            "        'rows': [],\n"
            "        'actions': [\n"
            "            {'id': 'check', 'key': 'toggle', 'label': 'check', 'mode': 'foreground', 'pause': 'never'},\n"
            "        ],\n"
            "        'data': {'leaked': leaked, 'noninteractive': snap.get('DOTFILES_NONINTERACTIVE')},\n"
            "    }))\n"
            "    raise SystemExit(0)\n"
            "if sys.argv[1:3] == ['run', 'check']:\n"
            "    RUN_DUMP.write_text(json.dumps(snap), encoding='utf-8')\n"
            "    if leaked:\n"
            "        print('leaked: ' + ','.join(leaked), file=sys.stderr)\n"
            "        raise SystemExit(1)\n"
            "    print('env clean')\n"
            "    raise SystemExit(0)\n"
            "raise SystemExit(2)\n",
        )

        dirty_env = {**env, **SECRET_ENV_PROBE}

        st_res = _run([app_bin, "hardware", "status", "--json"], env=dirty_env, cwd=home)
        assert st_res.returncode == 0, st_res.stdout + st_res.stderr
        card = _cards_by_id(json.loads(st_res.stdout))["env-audit"]
        assert _card_state(card) == "on", card
        assert card.get("data", {}).get("leaked") == [], card

        st_env = json.loads(status_dump.read_text(encoding="utf-8"))
        for key in SECRET_ENV_PROBE:
            assert key not in st_env, f"secret env var {key} leaked to provider status"
        assert st_env.get("DOTFILES_NONINTERACTIVE") == "1", st_env
        assert st_env.get("HOME") == str(home) and st_env.get("PATH"), st_env

        run_res = _run([app_bin, "hardware", "run", "env-audit", "check"], env=dirty_env, cwd=home)
        assert run_res.returncode == 0, run_res.stdout + run_res.stderr
        r_env = json.loads(run_dump.read_text(encoding="utf-8"))
        for key in SECRET_ENV_PROBE:
            assert key not in r_env, f"secret env var {key} leaked to provider run"

    print("ok       secret env isolation verified for both status and run")


def _probe_host_battery_support() -> tuple[bool, bool]:
    """Return (external_provider_available, builtin_bat0_charge_types_exists).

    Resilient to missing or unreadable `/sys/class/power_supply`.
    """
    ps_dir = Path("/sys/class/power_supply")
    builtin_exists = False
    try:
        builtin_exists = (ps_dir / "BAT0/charge_types").exists()
    except OSError:
        builtin_exists = False

    try:
        if not ps_dir.is_dir():
            return False, builtin_exists
        bat_dirs = sorted(
            (p for p in ps_dir.iterdir() if p.name.startswith("BAT") and p.is_dir()),
            key=lambda p: p.name,
        )
    except OSError:
        return False, builtin_exists

    has_threshold = False
    for bat in bat_dirs:
        ct_path = bat / "charge_types"
        try:
            if ct_path.is_file():
                tokens = [tok.strip("[]") for tok in ct_path.read_text(encoding="utf-8").split()]
                if "Long_Life" in tokens and "Standard" in tokens:
                    return True, builtin_exists
        except OSError:
            pass
        if not has_threshold:
            th_path = bat / "charge_control_end_threshold"
            try:
                if th_path.is_file():
                    th_path.read_text(encoding="utf-8")
                    has_threshold = True
            except OSError:
                pass

    return has_threshold, builtin_exists


def _host_input_devices_readable() -> bool:
    try:
        Path("/proc/bus/input/devices").read_text(encoding="utf-8", errors="replace")
        return True
    except OSError:
        return False


def test_builtin_external_parity_and_mutual_exclusion(app_bin: str) -> None:
    provider_sources = {
        "keymap": ROOT / "dot_local/libexec/dotfiles/hardware.d/executable_keymap",
        "battery": ROOT / "dot_local/libexec/dotfiles/hardware.d/executable_battery",
        "refresh": ROOT / "dot_local/libexec/dotfiles/hardware.d/executable_refresh",
        "logid": ROOT / "dot_local/libexec/dotfiles/hardware.d/executable_logid",
    }
    for cid, src in provider_sources.items():
        assert src.is_file(), f"missing provider script for {cid}: {src}"

    with tempfile.TemporaryDirectory(prefix="dotfiles-hw-parity-") as tmp:
        root = Path(tmp)
        env, home, _source, stub_bin, hw_dir = _setup_isolated(
            root,
            providers=["keymap", "battery", "refresh", "logid"],
            bundles=["core"],
        )

        # Deploy real provider scripts into isolated $HOME/.local/libexec/dotfiles/hardware.d/.
        for cid, src in provider_sources.items():
            shutil.copyfile(src, hw_dir / cid)
            os.chmod(hw_dir / cid, 0o755)

        # Deploy temporary refresh user unit in isolated $HOME so built-in refresh activates too.
        refresh_unit = home / ".config/systemd/user/refresh-rate-on-power.service"
        _mkdir_safe(refresh_unit.parent, 0o755)
        refresh_unit.write_text("[Unit]\nDescription=test refresh unit\n", encoding="utf-8")

        sudo_log = root / "sudo.log"
        _write_exec(
            stub_bin / "sudo",
            "#!/bin/sh\n"
            f"printf '%s\\n' \"$*\" >> {shlex.quote(str(sudo_log))}\n"
            "echo 'unexpected sudo in parity test' >&2\n"
            "exit 99\n",
        )
        _write_exec(stub_bin / "keyd", "#!/bin/sh\nexit 0\n")
        _write_exec(stub_bin / "logid", "#!/bin/sh\nexit 0\n")
        _write_exec(
            stub_bin / "systemctl",
            f"#!{PY}\n"
            "import sys\n"
            "raw = sys.argv[1:]\n"
            "quiet = '--quiet' in raw or '-q' in raw\n"
            "user_scope = '--user' in raw\n"
            "args = [a for a in raw if not a.startswith('-')]\n"
            "verb = args[0] if len(args) > 0 else ''\n"
            "unit = args[1] if len(args) > 1 else ''\n"
            "if verb == 'is-active':\n"
            "    if (not user_scope and unit == 'keyd.service') or (\n"
            "        user_scope and unit == 'refresh-rate-on-power.service'\n"
            "    ):\n"
            "        if not quiet:\n"
            "            print('active')\n"
            "        raise SystemExit(0)\n"
            "    if not quiet:\n"
            "        print('inactive')\n"
            "    raise SystemExit(3)\n"
            "if verb == 'is-enabled':\n"
            "    if unit in ('keyd.service', 'battery-charge-limit.service'):\n"
            "        if not quiet:\n"
            "            print('enabled')\n"
            "        raise SystemExit(0)\n"
            "    if not quiet:\n"
            "        print('disabled')\n"
            "    raise SystemExit(1)\n"
            "raise SystemExit(0)\n",
        )

        builtin_env = {**env, "DOTFILES_HARDWARE_BUILTIN": "1"}

        # 1) External `hardware status --json` shows external cards in declared order without error.
        hw_res = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert hw_res.returncode == 0, hw_res.stdout + hw_res.stderr
        hw_report = json.loads(hw_res.stdout)
        cards = _cards_by_id(hw_report)
        assert list(cards) == ["keymap", "battery", "refresh", "logid"], cards
        for cid, card in cards.items():
            assert _card_state(card) != "error", f"real provider {cid} errored: {card}"

        # Mutual exclusion in human output: no duplicate built-in rows alongside external cards.
        human_res = _run([app_bin, "hardware", "status"], env=env, cwd=home)
        assert human_res.returncode == 0, human_res.stdout + human_res.stderr
        labels = _status_row_labels(human_res.stdout)
        for cid in ("keymap", "battery", "refresh", "logid"):
            assert sum(1 for lbl in labels if lbl.startswith(cid)) == 1, (cid, labels, human_res.stdout)

        # 2) `hardware keymap status --json` parity against `DOTFILES_HARDWARE_BUILTIN=1`.
        ext_km_res = _run([app_bin, "hardware", "keymap", "status", "--json"], env=env, cwd=home)
        bi_km_res = _run([app_bin, "hardware", "keymap", "status", "--json"], env=builtin_env, cwd=home)
        assert ext_km_res.returncode == 0, ext_km_res.stdout + ext_km_res.stderr
        assert bi_km_res.returncode == 0, bi_km_res.stdout + bi_km_res.stderr
        ext_km = json.loads(ext_km_res.stdout)
        bi_km = json.loads(bi_km_res.stdout)

        assert KEYMAP_REQUIRED_KEYS <= set(ext_km), ext_km
        assert KEYMAP_REQUIRED_KEYS <= set(bi_km), bi_km
        for field in (
            "installed",
            "active",
            "enabled",
            "service_state",
            "config_path",
            "config_present",
            "polkit_rule_path",
            "polkit_rule_present",
        ):
            assert ext_km[field] == bi_km[field], f"keymap.{field} mismatch: ext={ext_km[field]!r} bi={bi_km[field]!r}"
        assert ext_km["installed"] is True and ext_km["service_state"] == "active", ext_km
        assert sorted(ext_km["excluded_ids"]) == sorted(bi_km["excluded_ids"]), (ext_km, bi_km)

        def _norm_kbs(items: list[dict[str, object]]) -> list[tuple[object, ...]]:
            return [(k["id"], k["name"], k["internal"], k["excluded"], k["state"]) for k in items]

        if _host_input_devices_readable():
            assert _norm_kbs(ext_km["keyboards"]) == _norm_kbs(bi_km["keyboards"]), (
                ext_km["keyboards"],
                bi_km["keyboards"],
            )
        else:
            assert ext_km["keyboards"] == [] and bi_km["keyboards"] == [], (
                ext_km["keyboards"],
                bi_km["keyboards"],
            )

        run_km_res = _run([app_bin, "hardware", "run", "keymap", "status", "--json"], env=env, cwd=home)
        assert run_km_res.returncode == 0, run_km_res.stdout + run_km_res.stderr
        assert json.loads(run_km_res.stdout) == ext_km

        # 3) `hardware battery status` parity and clean failure when no BAT control exists.
        ext_bat = _run([app_bin, "hardware", "battery", "status"], env=env, cwd=home)
        bi_bat = _run([app_bin, "hardware", "battery", "status"], env=builtin_env, cwd=home)
        assert ext_bat.returncode == bi_bat.returncode, (ext_bat, bi_bat)
        assert "battery" in (ext_bat.stdout + ext_bat.stderr).lower(), ext_bat.stdout + ext_bat.stderr

        bat_json_res = _run([app_bin, "hardware", "run", "battery", "status", "--json"], env=env, cwd=home)
        assert bat_json_res.returncode == 0, bat_json_res.stdout + bat_json_res.stderr
        bat_data = json.loads(bat_json_res.stdout)
        assert BATTERY_REQUIRED_KEYS <= set(bat_data), bat_data

        has_bat_ctrl, builtin_bat0_exists = _probe_host_battery_support()
        assert bat_data["available"] is has_bat_ctrl, (bat_data, has_bat_ctrl)
        if not has_bat_ctrl:
            ext_limit = _run([app_bin, "hardware", "battery", "limit"], env=env, cwd=home)
            assert ext_limit.returncode != 0, ext_limit
            if not builtin_bat0_exists:
                bi_limit = _run([app_bin, "hardware", "battery", "limit"], env=builtin_env, cwd=home)
                assert bi_limit.returncode != 0, bi_limit

        # 4) `DOTFILES_HARDWARE_BUILTIN=1` bypasses external providers (`cards` absent/empty),
        #    and provides built-in `refresh` and `logid` parity targets.
        bi_hw_res = _run([app_bin, "hardware", "status", "--json"], env=builtin_env, cwd=home)
        assert bi_hw_res.returncode == 0, bi_hw_res.stdout + bi_hw_res.stderr
        bi_hw = json.loads(bi_hw_res.stdout)
        assert not bi_hw.get("cards"), f"DOTFILES_HARDWARE_BUILTIN=1 must bypass external cards: {bi_hw}"
        assert "keymap" in bi_hw and "system" in bi_hw, bi_hw

        # 4b) `refresh` built-in vs external parity (status JSON & human output).
        ext_ref_json = _run([app_bin, "hardware", "run", "refresh", "status", "--json"], env=env, cwd=home)
        assert ext_ref_json.returncode == 0, ext_ref_json.stdout + ext_ref_json.stderr
        ext_ref = json.loads(ext_ref_json.stdout)
        assert REFRESH_REQUIRED_KEYS <= set(ext_ref), ext_ref
        assert bi_hw.get("refresh") == ext_ref, (ext_ref, bi_hw.get("refresh"))
        assert ext_ref == {
            "unit_present": True,
            "active": True,
            "service_state": "active",
        }, ext_ref
        ext_ref_human = _run([app_bin, "hardware", "refresh", "status"], env=env, cwd=home)
        bi_ref_human = _run([app_bin, "hardware", "refresh", "status"], env=builtin_env, cwd=home)
        assert ext_ref_human.returncode == 0 and bi_ref_human.returncode == 0, (ext_ref_human, bi_ref_human)
        assert "active" in ext_ref_human.stdout.lower() and "active" in bi_ref_human.stdout.lower()

        # 4c) `logid` built-in vs external parity (status JSON & human output).
        ext_log_json = _run([app_bin, "hardware", "run", "logid", "status", "--json"], env=env, cwd=home)
        assert ext_log_json.returncode == 0, ext_log_json.stdout + ext_log_json.stderr
        ext_log = json.loads(ext_log_json.stdout)
        assert LOGID_REQUIRED_KEYS <= set(ext_log), ext_log
        assert bi_hw.get("logid") == ext_log, (ext_log, bi_hw.get("logid"))
        assert ext_log["binary"] is not None and ext_log["active"] is False and ext_log["service_state"] == "inactive", ext_log
        ext_log_human = _run([app_bin, "hardware", "logid", "status"], env=env, cwd=home)
        bi_log_human = _run([app_bin, "hardware", "logid", "status"], env=builtin_env, cwd=home)
        assert ext_log_human.returncode == 0 and bi_log_human.returncode == 0, (ext_log_human, bi_log_human)
        assert "inactive" in ext_log_human.stdout.lower() and "inactive" in bi_log_human.stdout.lower()

        # 5) Strict mutual exclusion when an owned provider is missing: no built-in fallback
        #    unless `DOTFILES_HARDWARE_BUILTIN=1` is explicitly set.
        (hw_dir / "keymap").unlink()
        miss_hw = _run([app_bin, "hardware", "status", "--json"], env=env, cwd=home)
        assert miss_hw.returncode == 0, miss_hw.stdout + miss_hw.stderr
        miss_cards = _cards_by_id(json.loads(miss_hw.stdout))
        assert _card_state(miss_cards["keymap"]) == "error", miss_cards["keymap"]

        miss_human = _run([app_bin, "hardware", "status"], env=env, cwd=home)
        assert miss_human.returncode == 0, miss_human.stdout + miss_human.stderr
        miss_labels = _status_row_labels(miss_human.stdout)
        assert sum(1 for lbl in miss_labels if lbl.startswith("keymap")) == 1, (miss_labels, miss_human.stdout)

        miss_km = _run([app_bin, "hardware", "keymap", "status", "--json"], env=env, cwd=home)
        assert miss_km.returncode != 0, "missing owned keymap provider must not fall back to built-in"
        recover_km = _run([app_bin, "hardware", "keymap", "status", "--json"], env=builtin_env, cwd=home)
        assert recover_km.returncode == 0, recover_km.stdout + recover_km.stderr

        assert not sudo_log.exists(), f"unexpected sudo invocation(s): {sudo_log.read_text()}"

    print("ok       built-in vs external parity and mutual exclusion verified")


def main() -> int:
    app_bin = str(Path(find_app()).resolve())
    test_happy_path_and_precedence(app_bin)
    test_untrusted_and_missing(app_bin)
    test_malformed_and_validation_chaos(app_bin)
    test_filesystem_security_boundaries(app_bin)
    test_timeout_isolation(app_bin)
    test_secret_env_isolation(app_bin)
    test_builtin_external_parity_and_mutual_exclusion(app_bin)
    print("Hardware providers integration check passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
