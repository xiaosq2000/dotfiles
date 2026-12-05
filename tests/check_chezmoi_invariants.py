#!/usr/bin/env python3
"""Chezmoi-backed behavioral invariants for config, keyless ignore, and age-identity bootstrap.

Enforces rules previously kept only in prose:
  - `.chezmoi.toml.tmpl` renders top-level `encryption = "age"` and `useBuiltinAge = true` above `[data]`.
  - Every machine in `.chezmoidata/machines.toml` resolves `chezmoi managed` cleanly without an age key,
    never leaks non-dotfile repo infrastructure into `~`, and never tracks fetch/runtime-owned paths.
  - `.chezmoiscripts/run_onchange_before_00-age-identity.sh.tmpl` changes rendered output when `rbw`
    arrives and exits 0 both when `rbw` is missing and when the vault is locked.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]

FORBIDDEN_MANAGED_PREFIXES = (
    ".terminfo",
    ".config/nvim/lazy-lock.json",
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
    ".config/dotfiles/wireguard",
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

        # 3. Verify run_onchange_before_00-age-identity.sh.tmpl re-renders when rbw arrives
        #    and exits 0 both without rbw and with a locked Bitwarden vault.
        tmpl = ROOT / ".chezmoiscripts/run_onchange_before_00-age-identity.sh.tmpl"
        render_absent = subprocess.check_output(
            base_cmd + ["execute-template", "--file", str(tmpl)],
            env=env,
            text=True,
        )
        assert "rbw at apply time: absent" in render_absent

        # Run with missing rbw -> must warn and exit 0.
        res_missing = subprocess.run(
            ["bash", "-s"],
            input=render_absent,
            env={"HOME": str(home), "PATH": "/usr/bin:/bin"},
            text=True,
            capture_output=True,
            check=False,
        )
        assert res_missing.returncode == 0, f"age-identity before-script failed without rbw: {res_missing.stderr}"

        # Create fake ~/.pixi/bin/rbw that simulates a locked vault -> script must re-render AND exit 0.
        pixi_bin = home / ".pixi/bin"
        pixi_bin.mkdir(parents=True)
        fake_rbw = pixi_bin / "rbw"
        fake_rbw.write_text("#!/bin/sh\nif [ \"$1\" = unlocked ]; then exit 1; fi\nexit 1\n", encoding="utf-8")
        fake_rbw.chmod(0o755)

        render_present = subprocess.check_output(
            base_cmd + ["execute-template", "--file", str(tmpl)],
            env=env,
            text=True,
        )
        assert "rbw at apply time: present" in render_present
        assert render_present != render_absent, "age-identity script must change rendered output when rbw arrives"

        res_locked = subprocess.run(
            ["bash", "-s"],
            input=render_present,
            env={"HOME": str(home), "PATH": f"{pixi_bin}:/usr/bin:/bin"},
            text=True,
            capture_output=True,
            check=False,
        )
        assert res_locked.returncode == 0, f"age-identity before-script failed on locked vault: {res_locked.stderr}"
        assert not (home / secrets["ageIdentity"]).exists()

        # 4. Verify run_before_05-masked-dirs.sh.tmpl pre-creates 0700 ~/.local/share/dotfiles/wg
        #    on wg-enabled hosts and then renders to empty string once converged.
        wg_before_tmpl = ROOT / ".chezmoiscripts/run_before_05-masked-dirs.sh.tmpl"
        render_wg = subprocess.check_output(
            base_cmd
            + ["--override-data", json.dumps({"machine": "workstation"}), "execute-template", "--file", str(wg_before_tmpl)],
            env=env,
            text=True,
        )
        assert render_wg.strip(), "run_before_05-masked-dirs.sh.tmpl should render when wg dir is absent"
        subprocess.run(["sh", "-s"], input=render_wg, env=env, text=True, check=True)
        wg_dir = home / ".local/share/dotfiles/wg"
        assert wg_dir.is_dir() and (wg_dir.stat().st_mode & 0o777) == 0o700, oct(wg_dir.stat().st_mode)
        render_wg_after = subprocess.check_output(
            base_cmd
            + ["--override-data", json.dumps({"machine": "workstation"}), "execute-template", "--file", str(wg_before_tmpl)],
            env=env,
            text=True,
        )
        assert render_wg_after.strip() == "", f"run_before_05 should converge to empty: {render_wg_after!r}"

    print("Chezmoi behavioral invariants (config encryption placement, keyless managed, age-identity fail-open) passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
