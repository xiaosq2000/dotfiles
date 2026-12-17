#!/usr/bin/env python3
"""Chezmoi-backed behavioral invariants for config, keyless ignore, masked dirs, and reconciler domains.

Enforces rules previously kept only in prose:
  - `.chezmoi.toml.tmpl` renders top-level `encryption = "age"` and `useBuiltinAge = true` above `[data]`.
  - Every machine in `.chezmoidata/machines.toml` resolves `chezmoi managed` cleanly without an age key,
    never leaks non-dotfile repo infrastructure into `~`, and never tracks fetch/runtime-owned paths.
  - `run_onchange_before_00-masked-dirs.sh.tmpl` is 100% static/hermetic and pre-creates 0700 secret dirs.
  - `dotfiles-reconcile --domain secrets` respects `secrets` vs `vault` bundle gating and fail-open behavior.
  - `dotfiles-reconcile --domain user-services` migrates legacy `user-units.state` and refreshes WG drop-ins
    without disrupting active `wg.service` on hub/responder.
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
RECONCILE = ROOT / "dot_local/libexec/dotfiles/executable_dotfiles-reconcile"

FORBIDDEN_MANAGED_PREFIXES = (
    ".terminfo",
    # lazy-lock.json is a removal target, not a deployed lockfile.
    ".config/nvim/nvim-pack-lock.json",
    ".local/state/nvim/nvim-pack-lock.json",
    ".config/mise/mise.lock",
    ".pixi/envs",
    ".local/opt/dotfiles",
    ".local/share/fonts/dotfiles",
    ".secrets",
    ".config/chezmoi/key.txt",
    ".ssh/id_ed25519",
    ".ssh/id_rsa",
    ".ssh/config",
    ".ssh/config.d/10-dotfiles-wg.conf",
    ".agents/skills/machines",
    ".local/share/dotfiles/wg",
    ".local/share/dotfiles/alma",
    ".config/dotfiles/alma",
    ".config/dotfiles/wireguard",
    ".local/bin/herdr",
)


def main() -> int:
    assert shutil.which("chezmoi"), "chezmoi is required"
    machines = tomllib.loads((ROOT / ".chezmoidata/machines.toml").read_text(encoding="utf-8"))["machines"]
    secrets = tomllib.loads((ROOT / ".chezmoidata/secrets.toml").read_text(encoding="utf-8"))["secrets"]

    with tempfile.TemporaryDirectory(prefix="dotfiles-chezmoi-inv-") as tmp:
        home = Path(tmp) / "home"
        home.mkdir()
        config = Path(tmp) / "chezmoi.toml"
        env = {"HOME": str(home), "PATH": os.environ["PATH"]}
        base_cmd = [
            "chezmoi",
            "--source",
            str(ROOT),
            "--destination",
            str(home),
            "--config",
            str(config),
            "--no-tty",
        ]

        # 1. Verify .chezmoi.toml.tmpl places encryption/useBuiltinAge at top level above [data].
        subprocess.run(
            base_cmd + ["init", "--promptString", "machine=container", "--promptString", "theme=rose-pine"],
            env=env,
            check=True,
        )
        cfg = tomllib.loads(config.read_text(encoding="utf-8"))
        assert cfg.get("umask") == 0o022, f"expected umask=0o022, got {cfg.get('umask')!r}"
        assert cfg.get("encryption") == "age", f"encryption must be top-level 'age', got {cfg.get('encryption')!r}"
        assert cfg.get("useBuiltinAge") is True, f"useBuiltinAge must be top-level true, got {cfg.get('useBuiltinAge')!r}"
        assert cfg.get("age", {}).get("recipient") == secrets["ageRecipient"]
        assert "encryption" not in cfg.get("data", {}), "encryption accidentally landed under [data]"
        assert "useBuiltinAge" not in cfg.get("data", {}), "useBuiltinAge accidentally landed under [data]"

        # 2. Verify keyless `chezmoi managed` across every machine:
        #    - succeeds without an age key (all encrypted_* targets ignored)
        #    - never leaks non-dotfile root repo infrastructure into ~
        #    - never tracks fetch-owned or runtime-rewritten paths
        for machine in sorted(machines):
            managed_out = subprocess.check_output(
                base_cmd
                + [
                    "--override-data",
                    json.dumps({"machine": machine}),
                    "managed",
                    "--exclude",
                    "externals",
                ],
                env=env,
                text=True,
            )
            managed = [line.strip() for line in managed_out.splitlines() if line.strip()]
            assert managed, f"machine={machine} produced empty managed list"
            for target in managed:
                assert target.startswith("."), (
                    f"machine={machine}: non-dotfile root target {target!r} would deploy into ~ "
                    "(add repository infrastructure to .chezmoiignore)"
                )
                for bad in FORBIDDEN_MANAGED_PREFIXES:
                    assert target != bad and not target.startswith(bad + "/"), (
                        f"machine={machine}: forbidden target {target!r} is managed by chezmoi"
                    )
            has_wg_unit = ".config/systemd/user/wg.service" in managed
            want_wg_unit = bool(machines[machine].get("wg", False))
            assert has_wg_unit == want_wg_unit, (
                f"machine={machine}: wg.service managed={has_wg_unit}, expected {want_wg_unit}"
            )
            has_alma_unit = ".config/systemd/user/alma-server.service" in managed
            has_alma_bin = ".local/bin/alma-server" in managed
            has_alma_sandbox = ".local/libexec/dotfiles/alma-server-sandbox" in managed
            want_alma = bool(machines[machine].get("alma", False))
            assert has_alma_unit == want_alma, (
                f"machine={machine}: alma-server.service managed={has_alma_unit}, expected {want_alma}"
            )
            assert has_alma_bin == want_alma, (
                f"machine={machine}: .local/bin/alma-server managed={has_alma_bin}, expected {want_alma}"
            )
            assert has_alma_sandbox == want_alma, (
                f"machine={machine}: alma-server-sandbox managed={has_alma_sandbox}, expected {want_alma}"
            )

        # 3. Verify `dotfiles-reconcile --domain secrets` with rendered reconcile.json:
        #    - on keyless hosts without `secrets` (`vps`), skips silently;
        #    - on non-vault shared hosts (`imrl`), skips rbw and prints atomic copy instructions;
        #    - on personal vault hosts (`workstation`), exits 0 (deferred) without rbw or when locked,
        #      and installs mode-0600 key.txt when rbw is unlocked.
        rec_tmpl = ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl"

        def render_reconcile_cfg(machine: str, dest: Path, target_home: Path | None = None) -> Path:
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
                    json.dumps({"machine": machine}),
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

        vps_cfg = render_reconcile_cfg("vps", Path(tmp) / "reconcile-vps.json")
        res_vps = subprocess.run(
            [sys.executable, "-B", str(RECONCILE), "--domain", "secrets", "--config", str(vps_cfg)],
            env={"HOME": str(home), "PATH": "/usr/bin:/bin", "XDG_STATE_HOME": str(home / ".local/state")},
            text=True,
            capture_output=True,
            check=False,
        )
        assert res_vps.returncode == 0 and res_vps.stderr == "", res_vps

        imrl_cfg = render_reconcile_cfg("imrl", Path(tmp) / "reconcile-imrl.json")
        res_imrl = subprocess.run(
            [sys.executable, "-B", str(RECONCILE), "--domain", "secrets", "--config", str(imrl_cfg)],
            env={"HOME": str(home), "PATH": "/usr/bin:/bin", "XDG_STATE_HOME": str(home / ".local/state")},
            text=True,
            capture_output=True,
            check=False,
        )
        assert res_imrl.returncode == 0 and "personal vault bundle" in res_imrl.stderr, res_imrl
        assert 'rbw get "chezmoi age identity"' in res_imrl.stderr and "mktemp" in res_imrl.stderr, res_imrl

        ws_cfg = render_reconcile_cfg("workstation", Path(tmp) / "reconcile-ws.json")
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
            + ["--override-data", json.dumps({"machine": "workstation"}), "execute-template", "--file", str(wg_before_tmpl)],
            env=env,
            text=True,
        )
        assert render_wg.strip(), "run_onchange_before_00-masked-dirs.sh.tmpl should render for workstation"
        subprocess.run(["sh", "-s"], input=render_wg, env=env, text=True, check=True)
        wg_dir = home / ".local/share/dotfiles/wg"
        assert wg_dir.is_dir() and (wg_dir.stat().st_mode & 0o777) == 0o700, oct(wg_dir.stat().st_mode)
        render_wg_after = subprocess.check_output(
            base_cmd
            + ["--override-data", json.dumps({"machine": "workstation"}), "execute-template", "--file", str(wg_before_tmpl)],
            env=env,
            text=True,
        )
        assert render_wg_after == render_wg, "run_onchange_before_00-masked-dirs must be 100% hermetic/static"

        # 5. Verify `dotfiles-reconcile --domain user-services` migrates legacy user-units.state,
        #    refreshes existing 10-dotfiles-wg.conf on daemonless initiators (laptop) and on CLI/SSH-config
        #    updates without disrupting active wg.service on hub/responder.
        def run_user_units_case(
            case_name: str,
            machine: str,
            wg_service_active: bool,
            has_dropin: bool,
            seed_state: str,
        ) -> tuple[list[str], list[str], dict]:
            case_home = Path(tmp) / f"uu-{case_name}"
            case_home.mkdir()
            # Reconcile creates wants links to units normally installed by chezmoi.
            units = case_home / ".config/systemd/user"
            units.mkdir(parents=True)
            for flag, unit in (("alma", "alma-server.service"), ("tunnels", "ssh-tunnel@.service")):
                if machines[machine].get(flag):
                    shutil.copyfile(ROOT / "private_dot_config/systemd/user" / unit, units / unit)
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
                f'printf "%s\\n" "$*" >> "{df_log}"\n'
                "exit 0\n",
                encoding="utf-8",
            )
            (mise_shims / "dotfiles").chmod(0o755)
            (case_home / ".local/share/dotfiles/wg").mkdir(parents=True)
            (case_home / ".local/share/dotfiles/vpn").mkdir(parents=True)
            if has_dropin:
                dropin_path = case_home / ".ssh/config.d/10-dotfiles-wg.conf"
                dropin_path.parent.mkdir(parents=True)
                dropin_path.write_text("# legacy dropin\n", encoding="utf-8")
            state_dir = case_home / ".local/state/dotfiles"
            state_dir.mkdir(parents=True)
            (state_dir / "user-units.state").write_text(seed_state, encoding="utf-8")

            rec_cfg = render_reconcile_cfg(machine, case_home / ".config/dotfiles/reconcile.json", case_home)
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

        def sha256_rel(rel: str) -> str:
            return hashlib.sha256((ROOT / rel).read_bytes()).hexdigest()

        wg_unit_sha = sha256_rel("private_dot_config/systemd/user/wg.service")
        wg_topo_rel = "private_dot_config/dotfiles/private_wireguard/encrypted_private_topology.toml.age"
        wg_topo_line = f"wg-topology={sha256_rel(wg_topo_rel)}\n" if (ROOT / wg_topo_rel).is_file() else ""
        legacy_wg_state = f"# Managed by dotfiles (user systemd units)\nwg-unit={wg_unit_sha}\n{wg_topo_line}wg=1\n"

        # 5a. Daemonless initiator (laptop) with existing drop-in refreshes via `dotfiles network wg on`.
        sc_lap, df_lap, st_lap = run_user_units_case("lap-dropin", "laptop", False, True, legacy_wg_state)
        assert not any("restart --no-block wg.service" in line for line in sc_lap), sc_lap
        assert "network wg on" in df_lap, df_lap
        assert "wg-cli" in st_lap["digests"] and "wg-ssh-config" in st_lap["digests"], st_lap

        # 5b. Hub (imrl) with active wg.service and no drop-in does NOT restart wg.service on dropin-only drift.
        sc_hub, df_hub, _ = run_user_units_case("hub-cli", "imrl", True, False, legacy_wg_state)
        assert not any("restart --no-block wg.service" in line for line in sc_hub), sc_hub
        assert "network wg on" not in df_hub, df_hub

        # 5c. Responder (workstation) with changed wg-unit restarts wg.service without redundantly calling wg on.
        stale_unit_state = "# Managed by dotfiles (user systemd units)\nwg-unit=stale\nwg=1\n"
        sc_ws_u, df_ws_u, _ = run_user_units_case("ws-unit", "workstation", True, True, stale_unit_state)
        assert any("restart --no-block wg.service" in line for line in sc_ws_u), sc_ws_u
        assert "network wg on" not in df_ws_u, df_ws_u

        # 5d. Responder (workstation) with dropin-only drift refreshes drop-in without restarting wg.service.
        sc_ws_d, df_ws_d, _ = run_user_units_case("ws-dropin", "workstation", True, True, legacy_wg_state)
        assert not any("restart --no-block wg.service" in line for line in sc_ws_d), sc_ws_d
        assert "network wg on" in df_ws_d, df_ws_d

    print("Chezmoi behavioral invariants (config encryption, keyless managed, hermetic masked-dirs, secrets & user-services reconcile) passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
