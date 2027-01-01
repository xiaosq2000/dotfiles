#!/usr/bin/env python3
"""Chezmoi-backed behavioral invariants for config, keyless ignore, masked dirs, and reconciler domains.

Enforces rules previously kept only in prose:
  - Age encryption is opt-in and configured at the top level.
  - Every profile in `.chezmoidata/profiles.toml` resolves `chezmoi managed` cleanly without an age key,
    never leaks non-dotfile repo infrastructure into `~`, and never tracks fetch/runtime-owned paths.
  - `run_onchange_before_00-masked-dirs.sh.tmpl` is 100% static/hermetic and pre-creates 0700 secret dirs.
  - `dotfiles-reconcile --domain secrets` respects `trust` (`public` / `shared` / `personal`) gating and fail-open behavior.
  - `dotfiles-reconcile --domain user-services` refreshes WG drop-ins
    without disrupting active `wg.service` on hub/responder.
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

from app_binary import find_app
from chezmoi_fixture import copy_source

if sys.version_info >= (3, 11):
    import tomllib
else:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]
RECONCILE = ROOT / "app/runtime/dotfiles-reconcile"

FORBIDDEN_MANAGED_PREFIXES = (
    ".terminfo",
    ".config/nvim/lazy-lock.json",
    ".config/nvim/nvim-pack-lock.json",
    ".local/state/nvim/nvim-pack-lock.json",
    ".config/mise/mise.lock",
    ".pixi/envs",
    ".local/opt/dotfiles",
    ".local/share/fonts/dotfiles",
    ".secrets",
    ".config/chezmoi/key.txt",
    ".config/chezmoi/personal.key",
    ".config/dotfiles/local.toml",
    ".local/share/dotfiles/personal",
    ".local/share/dotfiles-private",
    ".local/state/dotfiles/overlay",
    ".ssh/id_ed25519",
    ".ssh/id_rsa",
    ".ssh/config",
    ".ssh/config.d/10-dotfiles-wg.conf",
    ".agents/skills/machines",
    ".local/share/dotfiles/wg",
    ".local/share/dotfiles/alma",
    ".config/dotfiles/alma",
    ".config/dotfiles/mesh",
    ".config/dotfiles/mesh-relay",
    ".config/dotfiles/wireguard",
    ".local/bin/herdr",
)


def main() -> int:
    assert shutil.which("chezmoi"), "chezmoi is required"
    profiles = tomllib.loads((ROOT / ".chezmoidata/profiles.toml").read_text(encoding="utf-8"))["profiles"]
    secrets = tomllib.loads((ROOT / ".chezmoidata/secrets.toml").read_text(encoding="utf-8"))["secrets"]

    with tempfile.TemporaryDirectory(prefix="dotfiles-chezmoi-inv-") as tmp:
        home = Path(tmp) / "home"
        home.mkdir()
        config = Path(tmp) / "chezmoi.toml"
        state = Path(tmp) / "initial.boltdb"
        env = {"HOME": str(home), "PATH": os.environ["PATH"]}
        base_cmd = [
            "chezmoi",
            "--source",
            str(ROOT),
            "--destination",
            str(home),
            "--config",
            str(config),
            "--persistent-state", str(state),
            "--no-tty",
        ]

        # 1. The public source needs no key.
        subprocess.run(
            base_cmd + ["init", "--promptString", "profile=container", "--promptString", "theme=rose-pine"],
            env=env,
            check=True,
        )
        cfg = tomllib.loads(config.read_text(encoding="utf-8"))
        assert cfg.get("umask") == 0o022, f"expected umask=0o022, got {cfg.get('umask')!r}"
        assert not secrets["ageRecipient"] and "encryption" not in cfg and "age" not in cfg
        assert cfg["data"] == {"profile": "container", "theme": "rose-pine"}
        assert config.stat().st_mode & 0o777 == 0o600
        original = config.read_bytes()
        local = home / ".config/dotfiles/local.toml"
        local.parent.mkdir(parents=True, exist_ok=True)
        for invalid in (
            "hosts.demo.trust = 'personal'", "secrets.ageIdentity = 'other'",
            "system_policy.allowed_prune_prefixes = ['/']", "policy.jail.masked_dirs = []",
            "agents.overlays.personal.instructions = 'text'", "policy.overlays.personal.jail = {}",
            "agents.pi.enabledModels = []", "local.unknown = []", "local.apps.demo = ''",
            "local.apps.demo = 42", "local.pixi.cacheDir = 'relative'", "local.pixi.repodataDir = '/a/../b'",
            "local.pixi.cacheDir = '/'", "local.pixi.cacheDir = '/./'", r'local.pixi.cacheDir = "/tmp/\u0000cache"',
            "local.pixi.detachedEnvironments = false", "local.pixi.other = '/tmp'",
            "local.extra_packages = 'git'", "local.extra_packages = [123]", "local.exclude_mise = ['uv', '']",
            "local.agent_instructions = []",
        ):
            local.write_text(invalid)
            result = subprocess.run(base_cmd + ["init", "--promptDefaults"], env=env, capture_output=True)
            assert result.returncode and b"local" in result.stderr, (invalid, result.stderr)
            assert config.read_bytes() == original

        for key, value in (
            ("exclude_mise", "dotfiles"), ("exclude_mise", "chezmoi"), ("exclude_packages", "mise"),
            ("exclude_downloads", "easytier"), ("exclude_downloads", "alma-server"),
            ("extra_packages", "bad]"), ("exclude_packages", "bad name"),
            ("extra_mise", "missing"), ("exclude_mise", "missing"),
            ("extra_downloads", "missing"), ("exclude_downloads", "missing"),
        ):
            local.write_text(f'local.{key} = ["{value}"]')
            subprocess.run(base_cmd + ["init", "--promptDefaults"], env=env, check=True)
            result = subprocess.run(
                base_cmd + [
                    "--override-data",
                    json.dumps({"host": "demo", "hosts": {"demo": {
                        "profile": "desktop", "trust": "personal",
                        "extra_bundles": ["mesh-relay" if value == "easytier" else "alma"],
                    }}}),
                    "execute-template",
                    '{{ includeTemplate "software-selection" . }}',
                ],
                env=env, capture_output=True,
            )
            assert result.returncode and key.encode() in result.stderr, (key, value, result.stderr)
        local.unlink()
        subprocess.run(base_cmd + ["init", "--promptDefaults"], env=env, check=True)
        assert config.read_bytes() == original

        private = home / ".local/share/dotfiles-private"
        (private / "data").mkdir(parents=True)
        (private / "shared").mkdir()
        for invalid in (
            "machines.old.bundles = ['core']",
            'hosts.bad.hostnamePattern = ".*"\nhosts.bad.bundles = ["core"]\nhosts.bad.sudo = true',
            'hosts.bad.hostnamePattern = ".*"\nhosts.bad.bundles = ["core"]\nhosts.bad.alma = true',
            'hosts.bad.hostnamePattern = ".*"\nhosts.bad.bundles = ["core"]\nhosts.bad.hardware_providers = ["keymap"]',
            'hosts.bad.hostnamePattern = ".*"\nhosts.bad.profile = "minimal"\nhosts.bad.bundles = ["core"]',
            'hosts.bad.hostnamePattern = ".*"\nhosts.bad.bundles = ["core", "alma"]\nhosts.bad.trust = "shared"\nhosts.bad.manageSystem = true',
            'hosts.bad.hostnamePattern = ".*"\nhosts.bad.bundles = ["core"]\nhosts.bad.trust = "unknown"',
            'hosts.container.bundles = ["core"]',
            'secrets.personal.ageIdentity = ".config/chezmoi/key.txt"',
            "secrets.ageRecipient = 'same'\nsecrets.personal.ageRecipient = 'same'",
            'secrets.personal.ageRecipient = "other"\nsecrets.personal.ageIdentity = ".config/chezmoi/key.txt"',
        ):
            (private / "data/test.toml").write_text(invalid)
            assert subprocess.run(base_cmd + ["init", "--promptDefaults"], env=env, capture_output=True).returncode, invalid
            assert config.read_bytes() == original
        (private / "data/test.toml").unlink()
        subprocess.run(base_cmd + ["init", "--promptDefaults"], env=env, check=True)
        assert tomllib.loads(config.read_text())["data"]["overlay"] == {"attached": True, "shared": True}
        private.rename(home / "offline")
        subprocess.run(base_cmd + ["init", "--promptDefaults"], env=env, check=True)
        assert config.read_bytes() == original

        # 2. Verify keyless `chezmoi managed` across every public profile:
        unit = ROOT / "private_dot_config/systemd/user/alma-server.service"
        assert [line for line in unit.read_text().splitlines() if line.startswith("ExecStart=")] == [
            "ExecStart=%h/.local/bin/alma-server"
        ]
        for prof in sorted(profiles):
            managed_out = subprocess.check_output(
                base_cmd
                + [
                    "--override-data",
                    json.dumps({"profile": prof, "host": ""}),
                    "managed",
                    "--exclude",
                    "externals",
                ],
                env=env,
                text=True,
            )
            managed = [line.strip() for line in managed_out.splitlines() if line.strip()]
            assert managed, f"profile={prof} produced empty managed list"
            for target in managed:
                assert target.startswith("."), (
                    f"profile={prof}: non-dotfile root target {target!r} would deploy into ~ "
                    "(add repository infrastructure to .chezmoiignore)"
                )
                for bad in FORBIDDEN_MANAGED_PREFIXES:
                    assert target != bad and not target.startswith(bad + "/"), (
                        f"profile={prof}: forbidden target {target!r} is managed by chezmoi"
                    )
            assert ".config/systemd/user/wg.service" not in managed
            assert ".config/systemd/user/alma-server.service" not in managed
            assert ".config/systemd/user/dotfiles-mesh-relay.service" not in managed
            assert ".local/bin/alma-server" not in managed
            prefix = ".local/libexec/dotfiles/"
            helpers = {target.removeprefix(prefix) for target in managed if target.startswith(prefix)}
            assert not any("hardware.d" in path or "refresh-rate-on-power" in path for path in managed)
            if prof in {"minimal", "container"}:
                assert prefix.rstrip("/") not in managed and not helpers, prof
            for name in ("dotfiles-reconcile", "dotfiles-fetch", "agent-jail", "alma-server-sandbox",
                         "theme", "machine", "agent-reconcile.py", "reconcile"):
                assert name not in helpers and not any(p.startswith(name + "/") for p in helpers), (prof, name)
            for path in ("herdr-nav-plugin/nav.sh", "herdr-nav-plugin/scrollback.sh",
                         "herdr-nav-plugin/herdr-plugin.toml", "herdr-scrollback-pager"):
                assert (path in helpers) == ("agents" in profiles[prof]["bundles"]), (prof, path)

        # Add only synthetic hosts and a disposable shared recipient.
        data = private / "data"
        data.mkdir(parents=True)
        shutil.copyfile(ROOT / "tests/fixtures/fleet.toml", data / "fleet.toml")
        fleet = tomllib.loads((data / "fleet.toml").read_text())
        hosts = fleet["hosts"]
        key = Path(tmp) / "identity"
        subprocess.run(["chezmoi", "age-keygen", "-o", key], env=env, capture_output=True, check=True)
        secrets["ageRecipient"] = next(line.split()[-1] for line in key.read_text().splitlines()
                                       if line.startswith("# public key:"))
        (data / "keys.toml").write_text(f'secrets.ageRecipient = "{secrets["ageRecipient"]}"\n')
        subprocess.run(base_cmd + ["init", "--promptDefaults"], env=env, check=True)
        cfg = tomllib.loads(config.read_text())
        assert cfg["encryption"] == "age" and cfg["useBuiltinAge"]
        assert cfg["age"]["recipient"] == secrets["ageRecipient"]
        managed = set(subprocess.check_output(
            base_cmd + ["--override-data", json.dumps({"host": "host-b", "profile": ""}), "managed", "--exclude", "externals"],
            env=env, text=True,
        ).splitlines())
        expected = {
            *(f".local/libexec/dotfiles/hardware.d/{name}" for name in ("keymap", "dgpu", "battery", "refresh", "logid")),
            ".local/libexec/dotfiles/refresh-rate-on-power",
            ".config/systemd/user/refresh-rate-on-power.service",
            ".config/systemd/user/graphical-session.target.wants/refresh-rate-on-power.service",
        }
        assert expected <= managed, expected - managed
        private.rename(home / "detached")
        aliases = {"hosts": {"alpha": {"moshPixi": True}, "zulu": {"moshPixi": True}}}
        ssh = subprocess.check_output(
            base_cmd + ["--override-data", json.dumps(aliases), "execute-template", "--file",
                        str(ROOT / "private_dot_config/kitty/ssh.conf.tmpl")],
            env=env, text=True,
        )
        assert [line for line in ssh.splitlines() if line.startswith("hostname ")] == [
            "hostname alpha alpha-mesh alpha-campus",
            "hostname lab-node lab-node-mesh lab-node-campus",
            "hostname zulu zulu-mesh zulu-campus",
        ]
        assert ssh.count("login_shell $HOME/.pixi/bin/zsh") == ssh.count("env SHELL=$HOME/.pixi/bin/zsh") == 3

        # 3. Verify `dotfiles-reconcile --domain secrets` with rendered reconcile.json:
        rec_tmpl = ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl"

        def render_reconcile_cfg(host: str, dest: Path, target_home: Path | None = None) -> Path:
            h = target_home or home
            rendered = subprocess.check_output(
                [
                    "chezmoi",
                    "--source",
                    str(ROOT),
                    "--destination",
                    str(h),
                    "--config",
                    str(config),
                    "--no-tty",
                    "--override-data",
                    json.dumps({"host": host, "profile": ""}),
                    "execute-template",
                    "--file",
                    str(rec_tmpl),
                ],
                env={**env, "HOME": str(h)},
                text=True,
            )
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_text(rendered, encoding="utf-8")
            return dest

        edge_node_cfg = render_reconcile_cfg("edge-node", Path(tmp) / "reconcile-edge-node.json")
        res_edge_node = subprocess.run(
            [sys.executable, "-B", str(RECONCILE), "--domain", "secrets", "--config", str(edge_node_cfg)],
            env={"HOME": str(home), "PATH": "/usr/bin:/bin", "XDG_STATE_HOME": str(home / ".local/state")},
            text=True,
            capture_output=True,
            check=False,
        )
        assert res_edge_node.returncode == 0 and res_edge_node.stderr == "", res_edge_node

        mesh_hub_cfg = render_reconcile_cfg("mesh-hub", Path(tmp) / "reconcile-mesh-hub.json")
        res_mesh_hub = subprocess.run(
            [sys.executable, "-B", str(RECONCILE), "--domain", "secrets", "--config", str(mesh_hub_cfg)],
            env={"HOME": str(home), "PATH": "/usr/bin:/bin", "XDG_STATE_HOME": str(home / ".local/state")},
            text=True,
            capture_output=True,
            check=False,
        )
        assert res_mesh_hub.returncode == 0 and "trust = personal" in res_mesh_hub.stderr, res_mesh_hub
        assert 'rbw get "chezmoi age identity"' in res_mesh_hub.stderr and "mktemp" in res_mesh_hub.stderr, res_mesh_hub

        ws_cfg = render_reconcile_cfg("host-a", Path(tmp) / "reconcile-ws.json")
        res_missing = subprocess.run(
            [sys.executable, "-B", str(RECONCILE), "--domain", "secrets", "--config", str(ws_cfg)],
            env={"HOME": str(home), "PATH": "/usr/bin:/bin", "XDG_STATE_HOME": str(home / ".local/state")},
            text=True,
            capture_output=True,
            check=False,
        )
        assert res_missing.returncode == 0, f"secrets domain failed without rbw: {res_missing.stderr}"

        mise_shims = home / ".local/share/mise/shims"
        mise_shims.mkdir(parents=True)
        fake_rbw = mise_shims / "rbw"
        fake_rbw.write_text('#!/bin/sh\nif [ "$1" = unlocked ]; then exit 1; fi\nexit 1\n', encoding="utf-8")
        fake_rbw.chmod(0o755)

        res_locked = subprocess.run(
            [sys.executable, "-B", str(RECONCILE), "--domain", "secrets", "--config", str(ws_cfg)],
            env={
                "HOME": str(home),
                "PATH": f"{mise_shims}:/usr/bin:/bin",
                "XDG_STATE_HOME": str(home / ".local/state"),
            },
            text=True,
            capture_output=True,
            check=False,
        )
        assert res_locked.returncode == 0, f"secrets domain failed on locked vault: {res_locked.stderr}"
        assert not (home / secrets["ageIdentity"]).exists()

        fake_rbw.write_text(
            '#!/bin/sh\n'
            'if [ "$1" = unlocked ]; then exit 0; fi\n'
            'if [ "$1" = get ]; then printf "# synthetic\\nAGE-SECRET-KEY-1TESTKEY\\n"; exit 0; fi\n'
            'exit 1\n',
            encoding="utf-8",
        )
        fake_age_keygen = mise_shims / "age-keygen"
        fake_age_keygen.write_text(
            f'#!/bin/sh\nprintf "%s\\n" "{secrets["ageRecipient"]}"\nexit 0\n',
            encoding="utf-8",
        )
        fake_age_keygen.chmod(0o755)
        res_unlocked = subprocess.run(
            [sys.executable, "-B", str(RECONCILE), "--domain", "secrets", "--config", str(ws_cfg)],
            env={
                "HOME": str(home),
                "PATH": f"{mise_shims}:/usr/bin:/bin",
                "XDG_STATE_HOME": str(home / ".local/state"),
            },
            text=True,
            capture_output=True,
            check=False,
        )
        assert res_unlocked.returncode == 0, res_unlocked
        key_file = home / secrets["ageIdentity"]
        assert key_file.is_file() and (key_file.stat().st_mode & 0o777) == 0o600
        key_file.unlink()

        # 4. Verify run_onchange_before_00-masked-dirs.sh.tmpl is 100% static/hermetic:
        #    renders identically before and after creating 0700 ~/.local/share/dotfiles/wg.
        wg_before_tmpl = ROOT / ".chezmoiscripts/run_onchange_before_00-masked-dirs.sh.tmpl"
        render_wg = subprocess.check_output(
            base_cmd
            + ["--override-data", json.dumps({"host": "host-a", "profile": ""}), "execute-template", "--file", str(wg_before_tmpl)],
            env=env,
            text=True,
        )
        assert render_wg.strip(), "run_onchange_before_00-masked-dirs.sh.tmpl should render for host-a"
        subprocess.run(["sh", "-s"], input=render_wg, env=env, text=True, check=True, umask=0o002)
        wg_dir = home / ".local/share/dotfiles/wg"
        assert wg_dir.parent.stat().st_mode & 0o777 == 0o755
        assert wg_dir.is_dir() and (wg_dir.stat().st_mode & 0o777) == 0o700, oct(wg_dir.stat().st_mode)
        render_wg_after = subprocess.check_output(
            base_cmd
            + ["--override-data", json.dumps({"host": "host-a", "profile": ""}), "execute-template", "--file", str(wg_before_tmpl)],
            env=env,
            text=True,
        )
        assert render_wg_after == render_wg, "run_onchange_before_00-masked-dirs must be 100% hermetic/static"

        # 5. Verify `dotfiles-reconcile --domain user-services`
        #    refreshes existing 10-dotfiles-wg.conf on daemonless initiators (host-b) and on CLI/SSH-config
        #    updates without disrupting active wg.service on hub/responder.
        def run_user_units_case(
            case_name: str,
            host: str,
            wg_service_active: bool,
            has_dropin: bool,
            seed_digests: dict[str, str],
        ) -> tuple[list[str], list[str], dict]:
            case_home = Path(tmp) / f"uu-{case_name}"
            case_home.mkdir()
            # Reconcile creates wants links to units normally installed by chezmoi.
            units = case_home / ".config/systemd/user"
            units.mkdir(parents=True)
            spec = hosts[host]
            if "alma" in spec.get("extra_bundles", []) or "alma" in spec.get("bundles", []):
                shutil.copyfile(ROOT / "private_dot_config/systemd/user/alma-server.service", units / "alma-server.service")
            if fleet["network"]["tunnels"].get(host):
                shutil.copyfile(ROOT / "private_dot_config/systemd/user/ssh-tunnel@.service", units / "ssh-tunnel@.service")
            stub_bin = case_home / "stub-bin"
            stub_bin.mkdir()
            sc_log = case_home / "systemctl.log"
            df_log = case_home / "dotfiles.log"
            (stub_bin / "systemctl").write_text(
                "#!/bin/sh\n"
                f'printf "%s\\n" "$*" >> "{sc_log}"\n'
                'if [ "$1" = "--user" ] && [ "$2" = "show-environment" ]; then exit 0; fi\n'
                'if [ "$1" = "--user" ] && [ "$2" = "list-units" ]; then exit 0; fi\n'
                'if [ "$1" = "--user" ] && [ "$2" = "is-active" ] && [ "$3" = "--quiet" ] && [ "$4" = "wg.service" ]; then\n'
                f'    exit {0 if wg_service_active else 3}\n'
                "fi\n"
                'if [ "$1" = "--user" ] && [ "$2" = "is-active" ] && [ "$3" = "--quiet" ]; then exit 3; fi\n'
                "exit 0\n",
                encoding="utf-8",
            )
            (stub_bin / "systemctl").chmod(0o755)
            mise_shims = case_home / ".local/share/mise/shims"
            mise_shims.mkdir(parents=True)
            (mise_shims / "dotfiles").write_text(
                "#!/bin/sh\n"
                'if [ "$1" = "--version" ]; then echo "dotfiles 0.13.0"; exit 0; fi\n'
                'if [ "$1" = "__runtime-check" ]; then exit 0; fi\n'
                f'printf "%s\\n" "$*" >> "{df_log}"\n'
                "exit 0\n",
                encoding="utf-8",
            )
            (mise_shims / "dotfiles").chmod(0o755)
            (case_home / ".local/share/dotfiles/wg").mkdir(parents=True)
            (case_home / ".local/share/dotfiles/vpn").mkdir(parents=True)
            topo_path = case_home / ".config/dotfiles/wireguard/topology.toml"
            topo_path.parent.mkdir(parents=True, exist_ok=True)
            topo_path.write_text('hub = "mesh-hub"\n', encoding="utf-8")
            ssh_cfg_path = case_home / ".ssh/config"
            ssh_cfg_path.parent.mkdir(parents=True, exist_ok=True)
            ssh_cfg_path.write_text("Host demo\n  HostName 127.0.0.1\n", encoding="utf-8")
            if has_dropin:
                dropin_path = case_home / ".ssh/config.d/10-dotfiles-wg.conf"
                dropin_path.parent.mkdir(parents=True, exist_ok=True)
                dropin_path.write_text("# legacy dropin\n", encoding="utf-8")
            state_dir = case_home / ".local/state/dotfiles"
            state_dir.mkdir(parents=True)
            state = {"wg": True, "digests": seed_digests}
            seed = {"schema_version": 1, "domains": {"user-services": {"status": "ok", "state": state}}}
            (state_dir / "reconcile-state.json").write_text(json.dumps(seed), encoding="utf-8")

            rec_cfg = render_reconcile_cfg(host, case_home / ".config/dotfiles/reconcile.json", case_home)
            case_env = {
                "HOME": str(case_home),
                "XDG_CONFIG_HOME": str(case_home / ".config"),
                "XDG_STATE_HOME": str(case_home / ".local/state"),
                "XDG_DATA_HOME": str(case_home / ".local/share"),
                "PATH": f"{stub_bin}:{os.environ['PATH']}",
            }
            res1 = subprocess.run(
                [sys.executable, "-B", str(RECONCILE), "--domain", "user-services", "--config", str(rec_cfg)],
                env=case_env,
                text=True,
                capture_output=True,
                check=False,
            )
            assert res1.returncode == 0, (case_name, res1.stdout, res1.stderr)
            sc_lines = sc_log.read_text(encoding="utf-8").splitlines() if sc_log.exists() else []
            df_lines = df_log.read_text(encoding="utf-8").splitlines() if df_log.exists() else []

            # Immediate second run must be an idempotent no-op (zero extra restarts or wg on calls).
            sc_log.write_text("", encoding="utf-8")
            df_log.write_text("", encoding="utf-8")
            res2 = subprocess.run(
                [sys.executable, "-B", str(RECONCILE), "--domain", "user-services", "--config", str(rec_cfg)],
                env=case_env,
                text=True,
                capture_output=True,
                check=False,
            )
            assert res2.returncode == 0, (case_name, res2.stdout, res2.stderr)
            assert not any("restart" in line for line in sc_log.read_text(encoding="utf-8").splitlines()), case_name
            assert df_log.read_text(encoding="utf-8").strip() == "", case_name

            rec_state = json.loads((state_dir / "reconcile-state.json").read_text(encoding="utf-8"))
            return sc_lines, df_lines, rec_state["domains"]["user-services"]["state"]

        wg_unit_sha = hashlib.sha256((ROOT / "private_dot_config/systemd/user/wg.service").read_bytes()).hexdigest()
        deployed_topo_sha = hashlib.sha256(b'hub = "mesh-hub"\n').hexdigest()
        deployed_ssh_sha = hashlib.sha256(b"Host demo\n  HostName 127.0.0.1\n").hexdigest()

        wg_digests = {"wg-unit": wg_unit_sha, "wg-topology": deployed_topo_sha}

        # 5a. Daemonless initiator (host-b) with existing drop-in refreshes via `dotfiles network wg refresh-ssh`.
        sc_lap, df_lap, st_lap = run_user_units_case("lap-dropin", "host-b", False, True, wg_digests)
        assert not any("restart --no-block wg.service" in line for line in sc_lap), sc_lap
        assert "network wg refresh-ssh" in df_lap, df_lap
        assert st_lap["digests"].get("wg-topology") == deployed_topo_sha, st_lap
        assert st_lap["digests"].get("wg-ssh-config") == deployed_ssh_sha, st_lap
        assert "wg-cli" in st_lap["digests"], st_lap

        # 5b. Hub (mesh-hub) with active wg.service and no drop-in does NOT restart wg.service on dropin-only drift.
        sc_hub, df_hub, _ = run_user_units_case("hub-cli", "mesh-hub", True, False, wg_digests)
        assert not any("restart --no-block wg.service" in line for line in sc_hub), sc_hub
        assert "network wg refresh-ssh" not in df_hub, df_hub

        # 5c. Responder (host-a) with changed wg-unit restarts wg.service without redundantly refreshing drop-in.
        stale_unit_state = {**wg_digests, "wg-unit": "stale"}
        sc_ws_u, df_ws_u, _ = run_user_units_case("ws-unit", "host-a", True, True, stale_unit_state)
        assert any("restart --no-block wg.service" in line for line in sc_ws_u), sc_ws_u
        assert "network wg refresh-ssh" not in df_ws_u, df_ws_u

        # 5d. Responder (host-a) with dropin-only drift refreshes drop-in without restarting wg.service.
        sc_ws_d, df_ws_d, _ = run_user_units_case("ws-dropin", "host-a", True, True, wg_digests)
        assert not any("restart --no-block wg.service" in line for line in sc_ws_d), sc_ws_d
        assert "network wg refresh-ssh" in df_ws_d, df_ws_d

        # 6. Minimal source tree without app/, secrets.toml, network.toml, encrypted files, or pixi subtables
        #    renders core templates cleanly, enforces fail-closed guards, and supports `theme --no-externals`.
        min_root = Path(tmp) / "minimal-src"
        min_home = Path(tmp) / "minimal-home"
        min_home.mkdir()
        for rel in (
            ".chezmoi.toml.tmpl",
            ".chezmoiignore",
            ".chezmoitemplates/effective-host", ".chezmoitemplates/effective-network",
            ".chezmoitemplates/effective-pixi",
            ".chezmoitemplates/software-selection",
            ".chezmoitemplates/theme-targets",
            ".chezmoidata/themes-rose-pine.toml",
            "dot_pixi/manifests/pixi-global.toml.tmpl",
            "private_dot_config/dotfiles/context.json.tmpl",
            "private_dot_config/dotfiles/private_fleet.json.tmpl",
            "private_dot_config/dotfiles/downloads.json.tmpl",
            "private_dot_config/dotfiles/reconcile.json.tmpl",
            "private_dot_config/mise/config.toml.tmpl",
            "private_dot_config/pixi/config.toml.tmpl",
            "private_dot_config/starship/base.toml",
            "private_dot_config/dotfiles/themes/catalog.json.tmpl",
            ".chezmoitemplates/starship-theme",
            ".chezmoitemplates/fzf-theme-opts",
            ".chezmoitemplates/tmux-theme-conf",
        ):
            dst = min_root / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / rel, dst)
        for pack in (ROOT / "private_dot_config/dotfiles/themes/packs").glob("rose-pine*"):
            shutil.copytree(pack, min_root / pack.relative_to(ROOT))
        (min_root / ".chezmoidata/profiles.toml").write_text(
            '[profiles.lab-server]\ndescription = "Rootless lab server"\nbundles = ["core"]\nmanageSystem = false\n',
            encoding="utf-8",
        )
        (min_root / ".chezmoidata/tools.toml").write_text(
            '[bundles.core]\ndescription = "Core shell"\npackages = ["git"]\nmise = ["dotfiles", "ripgrep"]\n'
            '[packages.git]\nexposed = ["git"]\n',
            encoding="utf-8",
        )
        (min_root / ".chezmoidata/mise.toml").write_text(
            '[mise.dotfiles]\ntool = "github:xiaosq2000/dotfiles"\nversion = "0.18.0"\nversion_prefix = "v"\n'
            '[mise.ripgrep]\ntool = "aqua:BurntSushi/ripgrep"\nbin = "rg"\n',
            encoding="utf-8",
        )
        min_cfg = min_home / ".config/chezmoi/chezmoi.toml"
        real_cz = shutil.which("chezmoi")
        assert real_cz
        min_shims = min_home / "shims"
        min_shims.mkdir()
        (min_shims / "chezmoi").write_text(
            f'#!/bin/sh\nexec "{real_cz}" --source "{min_root}" --destination "{min_home}" '
            f'--persistent-state "{min_home / "state.boltdb"}" "$@"\n',
            encoding="utf-8",
        )
        (min_shims / "chezmoi").chmod(0o755)
        # Strict isolated environment so helpers never contact caller's live herdr/tmux/kitty services.
        min_env = {
            "HOME": str(min_home),
            "XDG_CONFIG_HOME": str(min_home / ".config"),
            "XDG_STATE_HOME": str(min_home / ".local/state"),
            "XDG_DATA_HOME": str(min_home / ".local/share"),
            "XDG_CACHE_HOME": str(min_home / ".cache"),
            "PATH": f"{min_shims}:/usr/bin:/bin",
        }
        min_cmd = [
            real_cz, "--source", str(min_root), "--destination", str(min_home),
            "--config", str(min_cfg), "--persistent-state", str(min_home / "state.boltdb"), "--no-tty",
        ]
        subprocess.run(
            min_cmd + ["init", "--apply", "--exclude", "externals", "--promptDefaults"],
            env=min_env, stdin=subprocess.DEVNULL, check=True,
        )
        min_cfg_data = tomllib.loads(min_cfg.read_text(encoding="utf-8"))
        assert "encryption" not in min_cfg_data and min_cfg_data["data"]["profile"] == "lab-server", min_cfg_data
        min_rec = json.loads((min_home / ".config/dotfiles/reconcile.json").read_text(encoding="utf-8"))
        assert min_rec["dotfiles_version"] == "0.18.0" and min_rec["digests"]["vpns_config"] == "", min_rec
        assert min_rec["digests"]["pre_commit_config"] == "" and min_rec["zotero_plugins"] == {}, min_rec
        df_target = next(t for t in min_rec["upgrade_catalog"]["targets"] if t["id"] == "dotfiles")
        assert (df_target["policy"], df_target["requested"]) == ("exact", "0.18.0"), df_target
        mise_rendered = tomllib.loads((min_home / ".config/mise/config.toml").read_text(encoding="utf-8"))
        assert mise_rendered["tools"]["github:xiaosq2000/dotfiles"]["version"] == "0.18.0", mise_rendered

        # Keyed ignore rendering on personal repo keeps .config/mise/locks/** separated from service ignores.
        key_home = Path(tmp) / "keyed-home"
        key_file_k = key_home / secrets["ageIdentity"]
        key_file_k.parent.mkdir(parents=True)
        key_file_k.write_text("AGE-SECRET-KEY-1DUMMY\n", encoding="utf-8")
        key_file_k.chmod(0o600)
        keyed_ignore = subprocess.check_output(
            [
                real_cz, "--source", str(ROOT), "--destination", str(key_home),
                "--config", str(config), "--no-tty",
                "--override-data", json.dumps({"host": "host-b", "profile": ""}),
                "execute-template", "--file", str(ROOT / ".chezmoiignore"),
            ],
            env={**env, "HOME": str(key_home)}, text=True,
        ).splitlines()
        assert ".config/mise/locks/**" in keyed_ignore, keyed_ignore
        assert ".config/systemd/user/ssh-tunnel@.service" in keyed_ignore, keyed_ignore
        assert ".ssh/config" not in keyed_ignore, keyed_ignore

        # Without secrets.toml / ageRecipient, a leftover identity file still keeps protected targets ignored.
        leftover_key = min_home / ".config/chezmoi/key.txt"
        leftover_key.write_text("AGE-SECRET-KEY-1LEFTOVER\n", encoding="utf-8")
        min_ignore = subprocess.check_output(
            min_cmd + ["execute-template", "--file", str(min_root / ".chezmoiignore")],
            env=min_env, text=True,
        ).splitlines()
        assert ".ssh/config" in min_ignore and ".config/mise/locks/**" in min_ignore, min_ignore
        for directory in (".config/starship", ".config/btop/themes", ".config/yazi"):
            assert directory in min_ignore and f"{directory}/**" in min_ignore, directory
        min_themes = min_home / ".config/dotfiles/themes"
        assert json.loads((min_themes / "catalog.json").read_text())["targets"] == {}
        for pack in (min_themes / "packs").iterdir():
            assert {path.name for path in pack.iterdir()} == {"appearance", "metadata.json"}, pack
        leftover_key.unlink()

        # Fail-closed checks: missing `bundles` key or missing `mise.dotfiles.version` without Cargo must fail.
        for bad_name, bad_file, bad_body in (
            ("missing-bundles", ".chezmoidata/profiles.toml", '[profiles.lab-server]\nmanageSystem = false\n'),
            (
                "missing-dotfiles-ver",
                ".chezmoidata/mise.toml",
                ('[mise.dotfiles]\ntool = "github:xiaosq2000/dotfiles"\n'
                 '[mise.ripgrep]\ntool = "aqua:BurntSushi/ripgrep"\nbin = "rg"\n'),
            ),
        ):
            orig = (min_root / bad_file).read_text(encoding="utf-8")
            (min_root / bad_file).write_text(bad_body, encoding="utf-8")
            bad_res = subprocess.run(
                min_cmd + ["execute-template", "--file", str(min_root / "private_dot_config/dotfiles/reconcile.json.tmpl")],
                env=min_env, text=True, capture_output=True, check=False,
            )
            (min_root / bad_file).write_text(orig, encoding="utf-8")
            assert bad_res.returncode != 0, f"{bad_name} should fail closed"

        machine_cmd = [ROOT / "app/runtime/machine"]
        mach_out = subprocess.check_output(machine_cmd, env=min_env, text=True)
        assert "lab-server" in mach_out and "rose-pine" in mach_out, mach_out
        current = min_home / ".config/dotfiles/themes/current"
        seed = min_cfg.read_bytes()
        if os.environ.get("SKIP_RUST_APP") == "1":
            # No Rust binary in the Chezmoi-only smoke image.
            current.symlink_to("packs/rose-pine-moon")
        else:
            engine = find_app()
            dry_theme = subprocess.check_output(
                [engine, "theme", "--dry-run", "--no-externals", "rose-pine-moon"], env=min_env, text=True,
            )
            assert "(missing) -> packs/rose-pine-moon" in dry_theme, dry_theme
            assert not current.is_symlink() and min_cfg.read_bytes() == seed
            subprocess.run([engine, "theme", "rose-pine-moon"], env=min_env, check=True, stdout=subprocess.DEVNULL)
            machine_cmd = [engine, "machine"]
        assert current.readlink() == Path("packs/rose-pine-moon") and min_cfg.read_bytes() == seed
        assert json.loads((current / "metadata.json").read_text())["slug"] == "rose-pine-moon"
        assert "rose-pine-moon" in subprocess.check_output(machine_cmd, env=min_env, text=True)

        # The Chezmoi hook seeds only on first use, never repairs or replaces.
        hook = [sys.executable, "-B", RECONCILE, "--from-chezmoi", "--domain", "integrations"]
        for link in ("packs/rose-pine-moon", "packs/dangling"):
            current.unlink()
            current.symlink_to(link)
            subprocess.run(hook, env=min_env, check=True)
            assert str(current.readlink()) == link
        current.unlink()
        catalog = current.parent / "catalog.json"
        original = catalog.read_bytes()
        catalog.write_text(json.dumps({**json.loads(original), "default_theme": "rose-pine-dawn"}))
        (current.parent / "packs/unknown").mkdir()
        current.symlink_to("packs/unknown")
        assert "rose-pine-dawn" in subprocess.check_output(machine_cmd, env=min_env, text=True)
        current.unlink()
        (current.parent / "packs/alias").symlink_to("rose-pine")
        for invalid in ("../packs/rose-pine", "alias", "missing"):
            catalog.write_text(json.dumps({"default_theme": invalid}))
            subprocess.run(hook, env=min_env, check=True)
            assert not current.is_symlink()
        catalog.write_bytes(original)
        subprocess.run([*hook, "--dry-run"], env=min_env, check=True)
        assert not current.is_symlink()
        subprocess.run(hook, env=min_env, check=True)
        assert current.readlink() == Path("packs/rose-pine")

        # Keep destination symlinks out of chezmoi's source walk even with a repo-local TMPDIR.
        source = Path(tmp) / "source"
        copy_source(source)

        # Each case starts with a separate copy of the initialized template state.
        for case in ("empty-key", "sym-key", "nonsec", "keyless-rm"):
            shutil.copyfile(state, Path(tmp) / f"{case}.boltdb")
        # Fail if a keyless apply tries to decrypt a protected target.
        encrypted = source / "private_dot_ssh/encrypted_private_config.age"
        encrypted.parent.mkdir(exist_ok=True)
        encrypted.write_text("invalid ciphertext")
        # 7. Negative .chezmoiignore tests:
        #    7a. Empty 0-byte key.txt (and directory at key.txt) keep encrypted targets ignored and apply cleanly.
        empty_key_home = Path(tmp) / "empty-key-home"
        empty_key = empty_key_home / secrets["ageIdentity"]
        empty_key.parent.mkdir(parents=True)
        empty_key.write_bytes(b"")
        empty_key.chmod(0o600)
        empty_ignore = subprocess.check_output(
            [
                real_cz, "--source", str(source), "--destination", str(empty_key_home),
                "--config", str(config), "--no-tty",
                "--override-data", json.dumps({"host": "host-b", "profile": ""}),
                "execute-template", "--file", str(ROOT / ".chezmoiignore"),
            ],
            env={**env, "HOME": str(empty_key_home)}, text=True,
        ).splitlines()
        for pat in (
            ".ssh/config",
            ".agents/skills/machines",
            ".agents/skills/machines/**",
            ".config/dotfiles/wireguard",
        ):
            assert pat in empty_ignore, (pat, empty_ignore)
        subprocess.run(
            [
                real_cz, "--source", str(source), "--destination", str(empty_key_home),
                "--config", str(config), "--persistent-state", str(Path(tmp) / "empty-key.boltdb"),
                "--no-tty", "--override-data", json.dumps({"host": "host-b", "profile": ""}),
                "apply", "--exclude", "externals,scripts",
            ],
            env={**env, "HOME": str(empty_key_home)}, check=True,
        )
        assert not (empty_key_home / ".ssh/config").exists()
        assert not (empty_key_home / ".agents/skills/machines").exists()
        assert not (empty_key_home / ".config/dotfiles/wireguard/topology.toml").exists()

        # Directory at key.txt must also stay ignored.
        empty_key.unlink()
        empty_key.mkdir(mode=0o700)
        dir_ignore = subprocess.check_output(
            [
                real_cz, "--source", str(source), "--destination", str(empty_key_home),
                "--config", str(config), "--no-tty",
                "--override-data", json.dumps({"host": "host-b", "profile": ""}),
                "execute-template", "--file", str(ROOT / ".chezmoiignore"),
            ],
            env={**env, "HOME": str(empty_key_home)}, text=True,
        ).splitlines()
        assert ".ssh/config" in dir_ignore and ".agents/skills/machines/**" in dir_ignore, dir_ignore

        # Symlinked key.txt pointing to a valid non-empty file must stay ignored via lstat.
        empty_key.rmdir()
        real_key_target = Path(tmp) / "outside-key.txt"
        real_key_target.write_text("AGE-SECRET-KEY-1SYMLINKTARGET\n", encoding="utf-8")
        real_key_target.chmod(0o600)
        empty_key.symlink_to(real_key_target)
        sym_ignore = subprocess.check_output(
            [
                real_cz, "--source", str(source), "--destination", str(empty_key_home),
                "--config", str(config), "--no-tty",
                "--override-data", json.dumps({"host": "host-b", "profile": ""}),
                "execute-template", "--file", str(ROOT / ".chezmoiignore"),
            ],
            env={**env, "HOME": str(empty_key_home)}, text=True,
        ).splitlines()
        for pat in (
            ".ssh/config",
            ".agents/skills/machines",
            ".agents/skills/machines/**",
            ".config/dotfiles/wireguard",
        ):
            assert pat in sym_ignore, (pat, sym_ignore)
        subprocess.run(
            [
                real_cz, "--source", str(source), "--destination", str(empty_key_home),
                "--config", str(config), "--persistent-state", str(Path(tmp) / "sym-key.boltdb"),
                "--no-tty", "--override-data", json.dumps({"host": "host-b", "profile": ""}),
                "apply", "--exclude", "externals,scripts",
            ],
            env={**env, "HOME": str(empty_key_home)}, check=True,
        )
        assert not (empty_key_home / ".ssh/config").exists()
        assert not (empty_key_home / ".agents/skills/machines").exists()
        assert not (empty_key_home / ".config/dotfiles/wireguard/topology.toml").exists()

        #    7b. Public-trust host (`edge-node`) with an existing valid key.txt keeps encrypted targets ignored.
        nonsec_home = Path(tmp) / "nonsec-home"
        nonsec_key = nonsec_home / secrets["ageIdentity"]
        nonsec_key.parent.mkdir(parents=True)
        nonsec_key.write_text("AGE-SECRET-KEY-1VALIDNONEMPTYDUMMY\n", encoding="utf-8")
        nonsec_key.chmod(0o600)
        nonsec_ignore = subprocess.check_output(
            [
                real_cz, "--source", str(source), "--destination", str(nonsec_home),
                "--config", str(config), "--no-tty",
                "--override-data", json.dumps({"host": "edge-node", "profile": ""}),
                "execute-template", "--file", str(ROOT / ".chezmoiignore"),
            ],
            env={**env, "HOME": str(nonsec_home)}, text=True,
        ).splitlines()
        for pat in (
            ".ssh/config",
            ".agents/skills/machines",
            ".agents/skills/machines/**",
            ".config/dotfiles/wireguard",
        ):
            assert pat in nonsec_ignore, (pat, nonsec_ignore)
        nonsec_managed = subprocess.check_output(
            [
                real_cz, "--source", str(source), "--destination", str(nonsec_home),
                "--config", str(config), "--no-tty",
                "--override-data", json.dumps({"host": "edge-node", "profile": ""}),
                "managed", "--exclude", "externals",
            ],
            env={**env, "HOME": str(nonsec_home)}, text=True,
        ).splitlines()
        assert ".ssh/config" not in nonsec_managed, nonsec_managed
        assert not any(t.startswith(".agents/skills/machines") for t in nonsec_managed), nonsec_managed
        assert not any(t.startswith(".config/dotfiles/wireguard") for t in nonsec_managed), nonsec_managed
        subprocess.run(
            [
                real_cz, "--source", str(source), "--destination", str(nonsec_home),
                "--config", str(config), "--persistent-state", str(Path(tmp) / "nonsec.boltdb"),
                "--no-tty", "--override-data", json.dumps({"host": "edge-node", "profile": ""}),
                "apply", "--exclude", "externals,scripts",
            ],
            env={**env, "HOME": str(nonsec_home)}, check=True,
        )
        assert not (nonsec_home / ".ssh/config").exists()
        assert not (nonsec_home / ".agents/skills/machines").exists()
        assert not (nonsec_home / ".config/dotfiles/wireguard/topology.toml").exists()

        #    7c. Keyless apply with a pre-existing file matching `.chezmoiremove` under
        #        `.agents/skills/machines/references/` must NOT delete it while keyless.
        (min_root / ".chezmoiremove").write_text(
            ".agents/skills/machines/references/edge-node-sg.md\n.removal-control\n", encoding="utf-8"
        )
        keyless_rm_home = Path(tmp) / "keyless-rm-home"
        retired_ref = keyless_rm_home / ".agents/skills/machines/references/edge-node-sg.md"
        retired_ref.parent.mkdir(parents=True)
        retired_ref.write_text("preserve-me-while-keyless\n", encoding="utf-8")
        control = keyless_rm_home / ".removal-control"
        control.touch()
        subprocess.run(
            [
                real_cz, "--source", str(min_root), "--destination", str(keyless_rm_home),
                "--config", str(config), "--persistent-state", str(Path(tmp) / "keyless-rm.boltdb"),
                "--no-tty", "--override-data", json.dumps({"profile": "lab-server", "host": ""}),
                "apply", "--exclude", "externals,scripts",
            ],
            env={**env, "HOME": str(keyless_rm_home)}, check=True,
        )
        assert not control.exists(), "fixture did not process .chezmoiremove"
        assert retired_ref.is_file() and retired_ref.read_text(encoding="utf-8") == "preserve-me-while-keyless\n", (
            "keyless chezmoi apply deleted retired machine reference despite .agents/skills/machines/** ignore"
        )

        # 8. Verify 00-masked-dirs.sh.tmpl creates 0700 mesh state dirs under Ubuntu umask 0002,
        #    tightens pre-existing 0775/setgid/sticky state dirs, and refuses symlinks/non-dirs.
        mesh_base = Path(tmp) / "masked-mesh"
        mesh_home = mesh_base / "home"
        mesh_home.mkdir(parents=True)
        mesh_override = {
            "host": "mesh-box",
            "profile": "",
            "hosts": {
                "mesh-box": {
                    "profile": "desktop",
                    "extra_bundles": ["mesh"],
                    "trust": "personal",
                    "manageSystem": True,
                }
            },
            "network": {"order": ["mesh-box"]},
            "vpns": {},
        }
        mesh_script_txt = subprocess.check_output(
            [
                real_cz, "execute-template",
                "--source", str(ROOT),
                "--destination", str(mesh_home),
                "--override-data", json.dumps(mesh_override),
                "--file", str(ROOT / ".chezmoiscripts/run_onchange_before_00-masked-dirs.sh.tmpl"),
            ],
            env={**env, "HOME": str(mesh_home), "XDG_CONFIG_HOME": str(mesh_home / ".config")},
            text=True,
        )
        assert ".local/state/dotfiles" in mesh_script_txt and ".local/state/dotfiles/mesh" in mesh_script_txt
        mesh_script = mesh_base / "masked-dirs.sh"
        mesh_script.write_text(mesh_script_txt, encoding="utf-8")
        mesh_env = {**env, "HOME": str(mesh_home), "XDG_STATE_HOME": str(mesh_base / "alt-state")}

        relay_override = {"host": "relay-b", "profile": "", "hosts": {"relay-b": {
            "bundles": ["mesh-relay"], "trust": "shared", "manageSystem": False,
        }}}
        relay_script = subprocess.check_output([
            real_cz, "execute-template", "--source", str(ROOT), "--destination", str(mesh_home),
            "--override-data", json.dumps(relay_override),
            "--file", str(ROOT / ".chezmoiscripts/run_onchange_before_00-masked-dirs.sh.tmpl"),
        ], env=mesh_env, text=True)
        subprocess.run(["sh"], input=relay_script, text=True, env=mesh_env, check=True)
        assert stat.S_IMODE((mesh_home / ".config/dotfiles/mesh-relay").stat().st_mode) == 0o700

        # 8a. Fresh layout under umask 0002 + relocated XDG_STATE_HOME
        r = subprocess.run(["sh", "-c", f"umask 002 && sh '{mesh_script}'"], env=mesh_env, capture_output=True, text=True, check=False)
        assert r.returncode == 0, r.stderr
        for rel in (".local", ".local/state"):
            assert stat.S_IMODE((mesh_home / rel).stat().st_mode) & 0o022 == 0
        for rel in (".local/state/dotfiles", ".local/state/dotfiles/mesh"):
            assert stat.S_IMODE((mesh_home / rel).stat().st_mode) == 0o700

        # 8b. Upgraded host with pre-existing 03775 (setgid+sticky+group-write) state dirs
        for rel in (".local/state/dotfiles", ".local/state/dotfiles/mesh"):
            (mesh_home / rel).chmod(0o3775)
        r = subprocess.run(["sh", str(mesh_script)], env=mesh_env, capture_output=True, text=True, check=False)
        assert r.returncode == 0, r.stderr
        for rel in (".local/state/dotfiles", ".local/state/dotfiles/mesh"):
            assert stat.S_IMODE((mesh_home / rel).stat().st_mode) == 0o700

        # 8c. Symlinked ancestor refuses without mutating decoy
        decoy = mesh_base / "decoy"
        decoy.mkdir()
        decoy.chmod(0o775)
        shutil.rmtree(mesh_home / ".local/state")
        (mesh_home / ".local/state").symlink_to(decoy)
        r = subprocess.run(["sh", str(mesh_script)], env=mesh_env, capture_output=True, text=True, check=False)
        assert r.returncode != 0 and "refusing symlink" in r.stderr, (r.returncode, r.stderr)
        assert stat.S_IMODE(decoy.stat().st_mode) == 0o775 and not (decoy / "dotfiles").exists()

    print("Chezmoi behavioral invariants (config encryption, keyless managed, hermetic masked-dirs, secrets & user-services reconcile) passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
