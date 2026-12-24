#!/usr/bin/env python3
"""Offline tests for the Plane-3 dotfiles-reconcile engine (scoping, skills, pnpm, shadow cleanup, convergence)."""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from chezmoi_fixture import apply_container

ROOT = Path(__file__).resolve().parents[1]
RECONCILE = ROOT / "dot_local/libexec/dotfiles/executable_dotfiles-reconcile"


def run_rec(
    args: list[str],
    env: dict[str, str],
    check: bool = True,
    cwd: Path | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-B", str(RECONCILE), *args],
        env=env,
        cwd=str(cwd) if cwd else None,
        text=True,
        capture_output=True,
        check=check,
    )


def test_trigger_scoping_and_reentrancy() -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-scope-") as tmp:
        home = Path(tmp)
        cfg = home / "reconcile.json"
        cfg.write_text(
            json.dumps({"schema_version": 1, "machine": "workstation", "bundles": ["core", "dev", "desktop"]}),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": "/usr/bin:/bin",
        }

        # Re-entrancy & upgrade batch short-circuit (<1ms no-op, writes no state).
        for trigger in ("mise", "fetch"):
            for guard in ("DOTFILES_RECONCILE_ACTIVE", "DOTFILES_UPGRADE_BATCH"):
                res = run_rec(
                    ["--trigger", trigger, "--tool", "herdr", "--config", str(cfg)],
                    env={**env, guard: "1"},
                )
                assert res.returncode == 0 and res.stdout == "", (trigger, guard, res)
        assert not (home / ".local/state/dotfiles/reconcile-state.json").exists()

        # mise hook scoping: zotero-mcp-server only runs skills domain.
        (home / ".agents/skills/demo").mkdir(parents=True)
        (home / ".agents/skills/demo/SKILL.md").write_text("---\nname: demo\ndescription: demo\n---\n")
        res_zot = run_rec(
            ["--trigger", "mise", "--tool", "zotero-mcp-server", "--config", str(cfg), "--json"],
            env=env,
        )
        payload_zot = json.loads(res_zot.stdout)
        assert list(payload_zot["domains"]) == ["skills"], payload_zot

        # Fetch hooks only refresh the Alma service.
        res_fetch = run_rec(
            ["--trigger", "fetch", "--config", str(cfg), "--dry-run", "--json"],
            env=env,
        )
        payload_fetch = json.loads(res_fetch.stdout)
        assert list(payload_fetch["domains"]) == ["user-services"], payload_fetch

        # upgrade trigger scopes strictly by --layers.
        res_up_fetch = run_rec(
            ["--trigger", "upgrade", "--layers", "fetch", "--config", str(cfg), "--dry-run", "--json"],
            env=env,
        )
        assert list(json.loads(res_up_fetch.stdout)["domains"]) == ["user-services"]

        res_up_sheldon = run_rec(
            ["--trigger", "upgrade", "--layers", "sheldon", "--config", str(cfg), "--dry-run", "--json"],
            env=env,
        )
        assert json.loads(res_up_sheldon.stdout) == {
            "status": "ok",
            "trigger": "upgrade",
            "domains": {},
            "actions": [],
        }, res_up_sheldon.stdout

        # Effective scope = trigger_allowed ∩ requested: --domain cannot widen hook triggers,
        # and unknown --tool becomes a strict no-op (still emitting valid JSON on --json).
        for argv, want_trigger in (
            (["--trigger", "fetch", "--domain", "toolchain", "--config", str(cfg), "--json"], "fetch"),
            (["--trigger", "mise", "--tool", "unknown", "--domain", "system", "--config", str(cfg), "--json"], "mise"),
            (["--trigger", "mise", "--tool", "unknown", "--config", str(cfg), "--json"], "mise"),
            (["--trigger", "fetch", "--tool", "unknown-app", "--config", str(cfg), "--json"], "fetch"),
            (["--trigger", "mise", "--tool", "herdr", "--domain", "skills", "--config", str(cfg), "--json"], "mise"),
        ):
            res_noop = run_rec(argv, env=env)
            assert json.loads(res_noop.stdout) == {
                "status": "ok",
                "trigger": want_trigger,
                "domains": {},
                "actions": [],
            }, (argv, res_noop.stdout)

        # Multi-value --tool (comma-separated and repeatable) unions known routes cleanly.
        res_multi = run_rec(
            [
                "--trigger",
                "mise",
                "--tool",
                "herdr,unknown",
                "--tool",
                "dotfiles",
                "--config",
                str(cfg),
                "--dry-run",
                "--json",
            ],
            env=env,
        )
        assert list(json.loads(res_multi.stdout)["domains"]) == ["integrations", "user-services"], res_multi.stdout


def test_skills_zotero_cli_sync_and_cli_subcommand() -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-skills-") as tmp:
        home = Path(tmp)
        skills_root = home / ".agents/skills"
        (skills_root / "alpha").mkdir(parents=True)
        (skills_root / "alpha/SKILL.md").write_text("---\nname: alpha\ndescription: alpha\n---\n")

        # Minimal real venv with pyvenv.cfg so `python -I` resolves packaged zotero_mcp cleanly
        # while blocking untrusted caller-CWD imports.
        venv = home / ".local/share/mise/installs/pypi-zotero-mcp-server/0.18.0/zotero-mcp-server"
        py_ver = f"python{sys.version_info.major}.{sys.version_info.minor}"
        site_pkg = venv / "lib" / py_ver / "site-packages"
        pkg_skill = site_pkg / "zotero_mcp/skills/zotero-cli"
        pkg_skill.mkdir(parents=True)
        (site_pkg / "zotero_mcp/__init__.py").write_text("")
        (pkg_skill / "SKILL.md").write_text("---\nname: zotero-cli\ndescription: v0.18.0\n---\n")
        (venv / "pyvenv.cfg").write_text(
            f"home = {Path(sys.executable).parent}\ninclude-system-site-packages = false\n",
            encoding="utf-8",
        )
        fake_bin = venv / "bin"
        fake_bin.mkdir(parents=True)
        fake_py = fake_bin / "python"
        fake_py.symlink_to(sys.executable)
        fake_zot = fake_bin / "zotero-mcp"
        fake_zot.write_text(f"#!{fake_py}\n", encoding="utf-8")
        fake_zot.chmod(0o755)

        # Plant a malicious zotero_mcp.py in an untrusted project directory; `-I` + trusted cwd must ignore it.
        untrusted_cwd = home / "untrusted-project"
        untrusted_cwd.mkdir()
        pwn_marker = home / "pwned.txt"
        (untrusted_cwd / "zotero_mcp.py").write_text(
            f"from pathlib import Path\nPath({str(pwn_marker)!r}).write_text('pwned')\n",
            encoding="utf-8",
        )

        stub_bin = home / "stubs"
        stub_bin.mkdir()
        (stub_bin / "mise").write_text(
            f'#!/bin/sh\nif [ "$1" = "which" ] && [ "$2" = "zotero-mcp" ]; then echo "{fake_zot}"; exit 0; fi\nexit 1\n',
            encoding="utf-8",
        )
        (stub_bin / "mise").chmod(0o755)

        # Plant a conflict in ~/.claude/skills/alpha and a dangling link in ~/.codex/skills/stale.
        claude_conflict = home / ".claude/skills/alpha"
        claude_conflict.mkdir(parents=True)
        (claude_conflict / "LOCAL.txt").write_text("keep me\n")
        codex_dangling = home / ".codex/skills/stale"
        codex_dangling.parent.mkdir(parents=True)
        codex_dangling.symlink_to("../../.agents/skills/removed-skill")

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps({"schema_version": 1, "machine": "workstation", "bundles": ["core", "dev", "desktop"]}),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # Dry-run via `skills --dry-run --prune` from untrusted CWD reports conflict (exit 1) without executing CWD code.
        dry = run_rec(["skills", "--dry-run", "--prune"], env=env, check=False, cwd=untrusted_cwd)
        assert dry.returncode == 1 and "1 conflict" in dry.stderr, dry
        assert not pwn_marker.exists(), "untrusted CWD zotero_mcp.py was executed!"
        assert not (skills_root / "zotero-cli").exists()
        assert codex_dangling.is_symlink()

        # Real run from untrusted CWD syncs packaged zotero-cli, links across agents, preserves conflict, prunes dangling.
        res = run_rec(["skills", "--prune", "--verbose"], env=env, check=False, cwd=untrusted_cwd)
        assert res.returncode == 1 and "1 conflict" in res.stderr, res
        assert not pwn_marker.exists(), "untrusted CWD zotero_mcp.py was executed!"
        assert (skills_root / "zotero-cli/SKILL.md").read_text() == "---\nname: zotero-cli\ndescription: v0.18.0\n---\n"
        assert (home / ".codex/skills/zotero-cli").is_symlink()
        assert (home / ".gemini/config/skills/zotero-cli").is_symlink()
        assert not (home / ".pi/agent/skills").exists(), "pi reads ~/.agents/skills natively"
        assert (claude_conflict / "LOCAL.txt").read_text() == "keep me\n"
        assert not codex_dangling.is_symlink()

        # Removing conflict makes subsequent skills reconcile exit 0 cleanly.
        shutil.rmtree(claude_conflict)
        res_ok = run_rec(["skills", "--prune"], env=env)
        assert res_ok.returncode == 0
        assert (home / ".claude/skills/alpha").is_symlink()

        # Updating packaged skill in-place is picked up cleanly on next skills reconcile.
        (pkg_skill / "SKILL.md").write_text("---\nname: zotero-cli\ndescription: v0.19.0\n---\n")
        res2 = run_rec(["--trigger", "mise", "--tool", "zotero-mcp-server", "--config", str(cfg), "--json"], env=env)
        p2 = json.loads(res2.stdout)
        assert p2["status"] == "ok" and p2["actions"], p2
        assert "v0.19.0" in (skills_root / "zotero-cli/SKILL.md").read_text()


def test_pnpm_store_shadow_cleanup_and_legacy_markers() -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-misc-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        pnpm_log = home / "pnpm.log"
        pnpm_global_root = home / ".local/share/pnpm/global/5"
        (stub_bin / "pnpm").write_text(
            "#!/bin/sh\n"
            f'printf "%s\\n" "$*" >> "{pnpm_log}"\n'
            f'if [ "$1" = "root" ] && [ "$2" = "--global" ]; then echo "{pnpm_global_root}"; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "pnpm").chmod(0o755)

        # Shadow symlink (should be removed) vs manual regular file (must be preserved).
        fetch_bin = home / ".local/opt/dotfiles/bin"
        fetch_bin.mkdir(parents=True)
        agy_shadow = fetch_bin / "agy"
        agy_shadow.symlink_to("../agy/current/antigravity")
        manual_dotfiles = fetch_bin / "dotfiles"
        manual_dotfiles.write_text("#!/bin/sh\n")
        manual_dotfiles.chmod(0o755)

        # Legacy marker files should be cleaned up on full manual reconcile.
        state_dir = home / ".local/state/dotfiles"
        state_dir.mkdir(parents=True)
        for legacy in ("mise-pending", "zotero-pending", "zotero-deferred", "user-units.state"):
            (state_dir / legacy).write_text("legacy\n")

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "imrl",
                    "bundles": ["core", "dev"],
                    "selection": {"packages": [], "mise": ["pnpm"], "downloads": []},
                    "mise_bins": {"agy": "agy", "dotfiles": "dotfiles"},
                    "pixi": {},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # pnpm integration hook
        res_pnpm = run_rec(["--trigger", "mise", "--tool", "pnpm", "--config", str(cfg)], env=env)
        assert res_pnpm.returncode == 0, res_pnpm.stderr
        pnpm_calls = pnpm_log.read_text(encoding="utf-8").splitlines()
        assert any("global-bin-dir" in c for c in pnpm_calls), pnpm_calls
        assert (pnpm_global_root / "pnpm-workspace.yaml").read_text(encoding="utf-8") == "nodeLinker: hoisted\n"

        # Before replacement mise shim exists, stale shadow symlink must be preserved.
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "imrl",
                    "bundles": ["core", "dev"],
                    "selection": {"packages": [], "mise": [], "downloads": []},
                    "mise_bins": {"agy": "agy", "dotfiles": "dotfiles"},
                    "pixi": {},
                }
            ),
            encoding="utf-8",
        )
        (home / ".agents/skills").mkdir(parents=True, exist_ok=True)
        res_before = run_rec(["--trigger", "manual", "--config", str(cfg), "--no-sudo"], env=env)
        assert res_before.returncode == 0, res_before.stderr
        assert agy_shadow.is_symlink(), "shadow symlink must not be removed before mise shim exists"

        # Once shim exists WITHOUT mise binary, fail-closed verification keeps shadow symlink.
        mise_shims = home / ".local/share/mise/shims"
        mise_shims.mkdir(parents=True, exist_ok=True)
        (mise_shims / "agy").write_text("#!/bin/sh\n")
        (mise_shims / "agy").chmod(0o755)
        res_no_mise = run_rec(["--trigger", "manual", "--config", str(cfg), "--no-sudo"], env=env)
        assert res_no_mise.returncode == 0, res_no_mise.stderr
        assert agy_shadow.is_symlink(), "shadow symlink must stay when mise binary is absent (fail-closed)"

        # Once live mise + `mise which agy` resolves an independent binary, full reconcile removes stale shadow symlink.
        real_agy = home / ".local/share/mise/installs/agy/bin/agy"
        real_agy.parent.mkdir(parents=True, exist_ok=True)
        real_agy.write_text("#!/bin/sh\nexit 0\n")
        real_agy.chmod(0o755)
        (stub_bin / "mise").write_text(
            "#!/bin/sh\n"
            f'if [ "$1" = "which" ] && [ "$2" = "agy" ]; then echo "{real_agy}"; exit 0; fi\n'
            "exit 1\n",
            encoding="utf-8",
        )
        (stub_bin / "mise").chmod(0o755)
        res_full = run_rec(["--trigger", "manual", "--config", str(cfg), "--no-sudo"], env=env)
        assert res_full.returncode == 0, res_full.stderr
        assert not agy_shadow.is_symlink() and not agy_shadow.exists()
        assert manual_dotfiles.is_file()
        for legacy in ("mise-pending", "zotero-pending", "zotero-deferred", "user-units.state"):
            assert not (state_dir / legacy).exists(), legacy
        assert (state_dir / "reconcile-state.json").is_file()

        # When mise install fails and downloads.lock.json still tracks a migrated tool (`agy`)
        # without a mise shim, fetch sync is deferred rather than dropping the working binary.
        (mise_shims / "agy").unlink()
        (state_dir / "downloads.lock.json").write_text(
            json.dumps({"resources": {"agy": {"version": "1.5.28"}}}),
            encoding="utf-8",
        )
        fetch_marker = home / "fetch-ran"
        fake_fetch = home / ".local/libexec/dotfiles/dotfiles-fetch"
        fake_fetch.parent.mkdir(parents=True, exist_ok=True)
        fake_fetch.write_text(f'#!/bin/sh\ntouch "{fetch_marker}"\nexit 0\n', encoding="utf-8")
        fake_fetch.chmod(0o755)
        (stub_bin / "mise").write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
        (stub_bin / "mise").chmod(0o755)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "imrl",
                    "bundles": ["core", "dev"],
                    "selection": {"packages": [], "mise": ["agy"], "downloads": []},
                    "mise_bins": {"agy": "agy"},
                    "digests": {"mise_config": "m1", "downloads": "d1"},
                    "pixi": {},
                }
            ),
            encoding="utf-8",
        )
        res_mig = run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_mig.returncode == 1
        assert not fetch_marker.exists(), "fetch sync must not drop migrated tool while mise install fails"
        assert "deferred fetch sync" in res_mig.stdout, res_mig.stdout


def toolchain_fixture(home: Path, mise_bins: dict[str, str]) -> dict[str, str]:
    pixi = home / ".pixi"
    (pixi / "bin").mkdir(parents=True)
    (pixi / "manifests").mkdir()
    (pixi / "manifests/pixi-global.toml").write_text("[envs.mise]\n")
    (home / ".local/share/mise/shims").mkdir(parents=True)
    cfg = home / ".config/dotfiles/reconcile.json"
    cfg.parent.mkdir(parents=True)
    cfg.write_text(json.dumps({
        "schema_version": 1,
        "machine": "generic",
        "bundles": ["core"],
        "selection": {"packages": ["mise"], "mise": list(mise_bins)},
        "mise_bins": mise_bins,
        "digests": {"mise_config": "new", "pixi_global": "new"},
    }))
    stub = pixi / "bin/pixi"
    stub.write_text(
        '#!/bin/sh\n'
        'echo "pixi $*" >> "$HOME/calls"\n'
        'if [ -f "$HOME/bootstrap" ]; then /bin/ln -s "$HOME/bootstrap" "$HOME/.pixi/bin/mise"; fi\n'
    )
    stub.chmod(0o755)
    # No system chezmoi, mise, or gh on PATH.
    return {"HOME": str(home), "PATH": f"{pixi}/bin:{home}/other"}


def test_pixi_mise_order_and_chezmoi_handoff() -> None:
    for fresh in (False, True):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            env = toolchain_fixture(home, {"chezmoi": "chezmoi"})
            pixi = home / ".pixi"
            mise = home / "bootstrap" if fresh else pixi / "envs/mise/bin/mise"
            mise.parent.mkdir(parents=True, exist_ok=True)
            mise.write_text(
                '#!/bin/sh\n'
                'if [ "$1" = which ] && [ "$2" = chezmoi ]; then\n'
                '  if [ -x "$HOME/.local/share/mise/installs/chezmoi/bin/chezmoi" ]; then\n'
                '    echo "$HOME/.local/share/mise/installs/chezmoi/bin/chezmoi"\n'
                '    exit 0\n'
                '  fi\n'
                '  exit 1\n'
                'fi\n'
                'echo "mise $*" >> "$HOME/calls"\n'
                'if [ "$1" = reshim ]; then\n'
                '  /bin/mkdir -p "$HOME/.local/share/mise/installs/chezmoi/bin"\n'
                '  /bin/cp "$0" "$HOME/.local/share/mise/installs/chezmoi/bin/chezmoi"\n'
                '  /bin/chmod +x "$HOME/.local/share/mise/installs/chezmoi/bin/chezmoi"\n'
                '  /bin/ln -s "$0" "$HOME/.local/share/mise/shims/chezmoi"\n'
                'fi\n'
            )
            mise.chmod(0o755)
            if not fresh:
                (pixi / "bin/mise").symlink_to(mise)
                (pixi / "bin/chezmoi").symlink_to(pixi / "bin/pixi")
            res = run_rec(["--domain", "toolchain", "--json"], env)
            calls = (home / "calls").read_text().splitlines()
            assert (home / ".local/share/mise/shims/chezmoi").is_file(), res
            assert calls.count("pixi global sync") == 1, calls
            if fresh:
                assert calls[0:2] == ["pixi global sync", "mise install"], calls
            else:
                assert calls[0] == "mise install" and calls[-2:] == ["mise reshim", "pixi global sync"], calls
            state_file = home / ".local/state/dotfiles/reconcile-state.json"
            state = json.loads(state_file.read_text())
            digests = state["domains"]["toolchain"]["state"]["digests"]
            expected = dict(digests)
            digests["nvim_plugins"] = "retired"
            state_file.write_text(json.dumps(state))
            run_rec(["--domain", "toolchain", "--json"], env)
            saved = json.loads(state_file.read_text())["domains"]["toolchain"]
            assert saved["state"]["digests"] == expected, saved
            assert (home / "calls").read_text().splitlines() == calls, "second pass should be a no-op"


def test_failed_mise_defers_pixi_migrations() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        env = toolchain_fixture(home, {"codespell": "codespell", "huggingface-hub": "hf"})
        pixi = home / ".pixi"
        (pixi / "bin/mise").write_text("#!/bin/sh\nexit 1\n")
        (pixi / "bin/mise").chmod(0o755)
        (pixi / "bin/codespell").symlink_to(pixi / "bin/pixi")
        (pixi / "envs/huggingface_hub").mkdir(parents=True)
        args = ["--domain", "toolchain", "--json"]
        res = run_rec(args, env, check=False)
        assert res.returncode == 1 and "deferred pixi global sync" in res.stdout, res
        assert "codespell, huggingface-hub" in res.stdout and not (home / "calls").exists(), res
        state = json.loads(res.stdout)["domains"]["toolchain"]["state"]
        assert "pixi_global" not in state["digests"], state

        # Failed reshim (mise_ok=True without emitted shims) must also defer pixi sync.
        (pixi / "bin/mise").write_text('#!/bin/sh\nif [ "$1" = reshim ]; then exit 1; fi\nexit 0\n')
        dry = json.loads(run_rec(args + ["--dry-run"], env).stdout)
        assert "pixi global sync" in dry["actions"], dry
        res_reshim = run_rec(args, env, check=False)
        assert res_reshim.returncode == 1 and "deferred pixi global sync" in res_reshim.stdout, res_reshim
        assert not (home / "calls").exists()

        # P0-1: A stale shim whose `mise which` fails MUST still block pixi global sync!
        (pixi / "bin/mise").write_text("#!/bin/sh\nexit 1\n")
        for name in ("codespell", "hf"):
            (home / ".local/share/mise/shims" / name).symlink_to(pixi / "bin/mise")
        res_stale = run_rec(args, env, check=False)
        assert res_stale.returncode == 1 and "deferred pixi global sync" in res_stale.stdout, res_stale
        assert not (home / "calls").exists(), "stale mise shim without live `mise which` must block pixi sync"

        # An unrelated mise install failure should not block a completed handoff once `mise which` resolves real binaries.
        install_bin = home / ".local/share/mise/installs/bin"
        install_bin.mkdir(parents=True)
        for name in ("codespell", "hf"):
            (install_bin / name).write_text("#!/bin/sh\nexit 0\n")
            (install_bin / name).chmod(0o755)
        (pixi / "bin/mise").write_text(
            '#!/bin/sh\n'
            'if [ "$1" = which ] && [ -x "$HOME/.local/share/mise/installs/bin/$2" ]; then\n'
            '  echo "$HOME/.local/share/mise/installs/bin/$2"\n'
            '  exit 0\n'
            'fi\n'
            'exit 1\n'
        )
        res = run_rec(args, env, check=False)
        assert res.returncode == 1 and (home / "calls").read_text() == "pixi global sync\n", res


def test_pixi_requires_independent_chezmoi() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        env = toolchain_fixture(home, {})
        pixi = home / ".pixi/bin"
        (pixi / "chezmoi").symlink_to(pixi / "pixi")
        (home / ".local/bin").mkdir()
        (home / ".local/bin/chezmoi").symlink_to(pixi / "chezmoi")
        other = home / "other/chezmoi"
        other.parent.mkdir()
        other.write_text("#!/bin/sh\n")
        args = ["--domain", "toolchain", "--json"]
        res = run_rec(args, env, check=False)
        assert res.returncode == 1 and "refusing pixi global sync" in res.stdout, res
        assert not (home / "calls").exists()

        # A mise shim pointing into pixi's mise env cannot stand in if [envs.mise] is also dropped.
        mise_real = home / ".pixi/envs/mise/bin/mise"
        mise_real.parent.mkdir(parents=True)
        mise_real.write_text("#!/bin/sh\nexit 0\n")
        mise_real.chmod(0o755)
        shim = home / ".local/share/mise/shims/chezmoi"
        shim.symlink_to(mise_real)
        manifest = home / ".pixi/manifests/pixi-global.toml"
        manifest.write_text("[envs.git]\n")
        res_nomise = run_rec(args, env, check=False)
        assert res_nomise.returncode == 1 and "refusing pixi global sync" in res_nomise.stdout, res_nomise
        assert not (home / "calls").exists()

        manifest.write_text("[envs.mise]\n")
        shim.unlink()
        other.chmod(0o755)
        run_rec(args, env)
        assert (home / "calls").read_text() == "pixi global sync\n"


def test_fail_closed_config_and_system_source() -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-failclosed-") as tmp:
        home = Path(tmp)
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": "/usr/bin:/bin",
        }
        wants = home / ".config/systemd/user/default.target.wants"
        wants.mkdir(parents=True)
        tunnel_link = wants / "ssh-tunnel@demo.service"
        tunnel_link.symlink_to("../ssh-tunnel@.service")

        # 1. Missing or corrupt reconcile.json fails closed and never deletes existing user-service wants links.
        missing = run_rec(["--domain", "user-services"], env=env, check=False)
        assert missing.returncode == 1, missing
        assert tunnel_link.is_symlink(), "missing reconcile.json must not prune user-service enablement"

        bad_cfg = home / ".config/dotfiles/reconcile.json"
        bad_cfg.parent.mkdir(parents=True, exist_ok=True)
        bad_cfg.write_text("{not valid json", encoding="utf-8")
        corrupt = run_rec(["--domain", "user-services", "--json"], env=env, check=False)
        assert corrupt.returncode == 1 and json.loads(corrupt.stdout)["status"] == "error", corrupt
        assert tunnel_link.is_symlink()

        # Hook trigger still fails closed (no deletions) while exiting 0 fail-open.
        corrupt_hook = run_rec(["--trigger", "fetch"], env=env, check=False)
        assert corrupt_hook.returncode == 0
        assert tunnel_link.is_symlink()

        # 2. Missing source_dir/system fails closed and never plans pruning of managed root files.
        fake_root = home / "fake-root"
        (fake_root / "etc/sysctl.d").mkdir(parents=True)
        (fake_root / "etc/sysctl.d/90-dotfiles-network.conf").write_text("net.core.rmem_max=1\n")
        manifest = home / "managed-system-files"
        manifest.write_text("# Managed\n/etc/sysctl.d/90-dotfiles-network.conf\n", encoding="utf-8")
        sys_cfg = home / "sys-missing.json"
        sys_cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "workstation",
                    "bundles": ["core", "desktop"],
                    "sudo": True,
                    "manage_system": True,
                    "source_dir": str(home / "nonexistent-checkout"),
                    "system_policy": {
                        "manifest_path": str(manifest),
                        "allowed_prune_prefixes": ["/etc/sysctl.d/"],
                        "test_root_prefix": str(fake_root),
                    },
                }
            ),
            encoding="utf-8",
        )
        res_sys = run_rec(["--domain", "system", "--config", str(sys_cfg), "--dry-run", "--json"], env=env, check=False)
        assert res_sys.returncode == 1, res_sys
        payload = json.loads(res_sys.stdout)
        assert payload["status"] == "error" and payload["actions"] == [], payload


def test_user_services_narrow_hook_digests_and_daemonless_wg() -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-usvc-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        wg_log = home / "wg-cli.log"
        (stub_bin / "dotfiles").write_text(
            f'#!/bin/sh\nif [ "$1" = "--version" ]; then echo "dotfiles 0.13.0"; exit 0; fi\n'
            f'printf "%s\\n" "$*" >> "{wg_log}"\nexit 0\n',
            encoding="utf-8",
        )
        (stub_bin / "dotfiles").chmod(0o755)
        sc_mode = home / "sc.mode"
        sc_mode.write_text("ok", encoding="utf-8")
        (stub_bin / "systemctl").write_text(
            f'#!/bin/sh\nmode=$(cat "{sc_mode}")\n'
            'if [ "$2" = "show-environment" ]; then [ "$mode" = "nobus" ] && exit 1 || exit 0; fi\n'
            'if [ "$2" = "is-active" ]; then [ "$mode" = "fail-wg" ] && exit 0 || exit 3; fi\n'
            'if [ "$2" = "restart" ] && [ "$mode" = "fail-wg" ]; then echo "boom" >&2; exit 1; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)

        topo_path = home / ".config/dotfiles/wireguard/topology.toml"
        topo_path.parent.mkdir(parents=True)
        topo_path.write_text('hub = "hub"\n', encoding="utf-8")
        topo_sha = hashlib.sha256(topo_path.read_bytes()).hexdigest()
        ssh_cfg_path = home / ".ssh/config"
        ssh_cfg_path.parent.mkdir(parents=True)
        ssh_cfg_path.write_text("Host demo-v1\n", encoding="utf-8")
        ssh_sha_v1 = hashlib.sha256(ssh_cfg_path.read_bytes()).hexdigest()

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "laptop",
                    "bundles": ["core", "laptop"],
                    "refresh_service": True,
                    "wg": True,
                    "alma": True,
                    "tunnels": [],
                    "vpns": [],
                    "digests": {
                        "refresh_unit": "ref-v2",
                        "refresh_helper": "refh-v1",
                        "wg_unit": "wgu-v1",
                        "wg_topology": "wgt-ciphertext-ignored",
                        "ssh_config": "ssh-ciphertext-ignored",
                        "alma_unit": "au-v1",
                        "alma_sandbox": "as-v1",
                        "alma_policy": "ap-v2",
                    },
                }
            ),
            encoding="utf-8",
        )
        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True)
        state_file.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "domains": {
                        "user-services": {
                            "status": "ok",
                            "summary": "up to date",
                            "state": {
                                "tunnels": [],
                                "vpns": [],
                                "wg": True,
                                "alma": True,
                                "digests": {
                                    "refresh-unit": "ref-v1",
                                    "refresh-helper": "refh-v1",
                                    "wg-unit": "wgu-v1",
                                    "wg-topology": topo_sha,
                                    "wg-cli": "0.13.0",
                                    "wg-ssh-config": ssh_sha_v1,
                                    "alma-unit": "au-v1",
                                    "alma-sandbox": "as-v1",
                                    "alma-policy": "ap-v1",
                                    "alma-bin": "absent",
                                    "alma-enabled": "0",
                                },
                            },
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # 1. Narrow WG-only hook no-work early return must preserve unrelated pending digests (refresh-unit, alma-policy).
        res_narrow = run_rec(["--trigger", "mise", "--tool", "dotfiles", "--config", str(cfg), "--json"], env=env)
        assert res_narrow.returncode == 0, res_narrow
        saved = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["state"]["digests"]
        assert saved["refresh-unit"] == "ref-v1", saved
        assert saved["alma-policy"] == "ap-v1", saved

        # 2. Daemonless WG drop-in refresh runs even when user systemd bus is unavailable and needs_systemd=True.
        dropin = home / ".ssh/config.d/10-dotfiles-wg.conf"
        dropin.parent.mkdir(parents=True, exist_ok=True)
        dropin.write_text("# wg dropin\n")
        cfg_data = json.loads(cfg.read_text(encoding="utf-8"))
        cfg_data["digests"]["wg_unit"] = "wgu-v2"
        cfg.write_text(json.dumps(cfg_data), encoding="utf-8")
        ssh_cfg_path.write_text("Host demo-v2\n", encoding="utf-8")
        ssh_sha_v2 = hashlib.sha256(ssh_cfg_path.read_bytes()).hexdigest()
        sc_mode.write_text("nobus", encoding="utf-8")
        res_nobus = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env)
        p_nobus = json.loads(res_nobus.stdout)
        assert p_nobus["status"] == "deferred", p_nobus
        assert p_nobus["domains"]["user-services"]["retry_hint"] == "Run `dotfiles sync` from an active user session", p_nobus
        assert "network wg refresh-ssh" in wg_log.read_text(encoding="utf-8")
        assert "network wg on" not in wg_log.read_text(encoding="utf-8")
        saved_nobus = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["state"]["digests"]
        assert saved_nobus["wg-ssh-config"] == ssh_sha_v2, saved_nobus
        assert saved_nobus["wg-unit"] == "wgu-v1", saved_nobus

        # 3. Failed `systemctl --user restart wg.service` returns error and does NOT advance digests.
        sc_mode.write_text("fail-wg", encoding="utf-8")
        res_fail = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_fail.returncode == 1, res_fail
        p_fail = json.loads(res_fail.stdout)
        assert p_fail["status"] == "error", p_fail
        saved_fail = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["state"]["digests"]
        assert saved_fail["wg-unit"] == "wgu-v1", saved_fail


def test_secrets_temp_key_cleanup_on_validation_failure() -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-secrets-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        (stub_bin / "rbw").write_text(
            '#!/bin/sh\nif [ "$1" = "unlocked" ]; then exit 0; fi\n'
            'if [ "$1" = "get" ]; then printf "AGE-SECRET-KEY-1TESTDUMMYVALUE\\n"; exit 0; fi\nexit 1\n',
            encoding="utf-8",
        )
        (stub_bin / "rbw").chmod(0o755)
        (stub_bin / "age-keygen").write_text("#!/bin/sh\necho age1wrongrecipient\nexit 0\n", encoding="utf-8")
        (stub_bin / "age-keygen").chmod(0o755)

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "workstation",
                    "bundles": ["core", "secrets", "vault"],
                    "secrets": {
                        "ageRecipient": "age1expectedrecipient",
                        "ageIdentity": ".config/chezmoi/key.txt",
                        "bitwardenItem": "chezmoi age identity",
                    },
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }
        res = run_rec(["--domain", "secrets", "--config", str(cfg), "--json"], env=env, check=False)
        assert res.returncode == 1, res
        chez_dir = home / ".config/chezmoi"
        leftovers = list(chez_dir.glob(".key.txt.*")) if chez_dir.is_dir() else []
        assert leftovers == [], f"plaintext temp age key leaked: {leftovers}"


def test_system_tree_digest_in_reconcile_json() -> None:
    if not shutil.which("chezmoi"):
        return
    tmpl = ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl"
    for machine, expect_nonempty in (("laptop", True), ("workstation", True), ("container", False)):
        raw = subprocess.check_output(
            [
                "chezmoi",
                "--source",
                str(ROOT),
                "--no-tty",
                "--override-data",
                json.dumps({"machine": machine}),
                "execute-template",
                "--file",
                str(tmpl),
            ],
            text=True,
        )
        parsed = json.loads(raw)
        assert parsed["refresh_service"] is (machine == "laptop"), (machine, parsed.get("refresh_service"))
        assert parsed["companions"] == [], (machine, parsed.get("companions"))
        catalog = parsed["upgrade_catalog"]
        layers = {"mise", "pixi", "fetch", "sheldon"}
        assert layers <= catalog["groups"].keys()
        assert {t["layer"] for t in catalog["targets"]} <= layers
        sys_digest = parsed["digests"]["system_tree"]
        if expect_nonempty:
            assert len(sys_digest) == 64, (machine, sys_digest)
        else:
            assert sys_digest == "", (machine, sys_digest)


def test_apt_handoff() -> None:
    """Use the real Fetch cleanup path, but never touch the host's APT or fonts."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-apt-handoff-") as tmp:
        home = Path(tmp)
        stubs = home / "stubs"
        stubs.mkdir()
        env = {"HOME": tmp, "PATH": f"{stubs}:/usr/bin:/bin"}
        (home / "system").mkdir()
        manifest = home / "managed-system-files"
        manifest.write_text("# Managed by dotfiles (chezmoi system/)\n")
        manifest.chmod(0o644)
        config = home / ".config/dotfiles"
        state = home / ".local/state/dotfiles"
        store = home / ".local/opt/dotfiles"
        fonts = home / ".local/share/fonts/dotfiles"
        fetch = home / ".local/libexec/dotfiles/dotfiles-fetch"
        for path in (config, state, store / "zotero/current", store / "bin", fonts / "inter", fetch.parent):
            path.mkdir(parents=True)
        fetch.symlink_to(RECONCILE.with_name("executable_dotfiles-fetch"))
        old = store / "zotero/current/zotero"
        old.write_text("old")
        (store / "bin/zotero").symlink_to("../zotero/current/zotero")
        (fonts / "inter/Inter.otf").write_text("old")
        other = fonts / "unmanaged.ttf"
        other.write_text("manual")
        lock = state / "downloads.lock.json"
        lock.write_text(json.dumps({"resources": {"inter": {"version": "1"}, "zotero": {"version": "1", "bin": ["zotero"]}}}))
        replacements = {
            "inter": {"package": "fonts-inter", "path": str(home / "Inter.otf")},
            "zotero": {"package": "zotero", "path": str(home / "zotero")},
        }
        (config / "downloads.json").write_text(json.dumps({
            "platform": "linux-amd64", "resources": {}, "system_replacements": replacements,
        }))
        packages = {
            spec["package"]: {"probe": [spec["path"]], "apt": [spec["package"]], "replaces_download": old_id}
            for old_id, spec in replacements.items()
        }
        (config / "reconcile.json").write_text(json.dumps({
            "schema_version": 1, "machine": "test", "bundles": [], "source_dir": tmp,
            "sudo": True, "manage_system": True, "system_policy": {"manifest_path": str(manifest)},
            "selection": {"system_packages": list(packages)}, "system_packages": packages,
            "digests": {"downloads": "unchanged"},
        }))

        def stub(name: str, body: str) -> None:
            path = stubs / name
            path.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
            path.chmod(0o755)

        stub("fc-cache", "exit 0")
        stub("sudo", """
case "$*" in
    "-n true") exit 0;;
    "-n env DEBIAN_FRONTEND=noninteractive apt-get "*) shift 4; exec "$HOME/stubs/apt-get" "$@";;
    *) exit 99;;
esac""")
        stub("dpkg-query", r"""
format=$2; shift 2
for pkg do
    [ -f "$HOME/$pkg.status" ] || continue
    case "$format" in *Package*) printf '%s\t' "$pkg";; esac
    cat "$HOME/$pkg.status"
done""")
        stub("apt-get", r"""
[ "$1" = update ] && exit 0
for pkg do :; done
case "$pkg" in
    fonts-inter) touch "$HOME/Inter.otf";;
    zotero)
        touch "$HOME/zotero"; chmod +x "$HOME/zotero"
        if [ ! -e "$HOME/retry" ]; then echo unpacked > "$HOME/zotero.status"; exit 1; fi;;
    *) exit 99;;
esac
echo installed > "$HOME/$pkg.status"
""")

        args = ["--domain", "system", "--domain", "toolchain", "--json"]
        skipped = json.loads(run_rec(args + ["--no-sudo"], env).stdout)
        assert skipped["status"] == "deferred" and old.exists() and (fonts / "inter").exists()
        failed = run_rec(args, env, check=False)
        assert failed.returncode == 1 and "zotero" in failed.stdout, failed
        assert old.exists() and (store / "bin/zotero").exists() and not (fonts / "inter").exists()
        assert set(json.loads(lock.read_text())["resources"]) == {"zotero"}
        status = subprocess.check_output([sys.executable, str(fetch), "status"], text=True, env=env)
        assert "waiting for system package" in status
        # The unchanged downloads digest must not suppress the deferred cleanup.
        (home / "retry").touch()
        done = json.loads(run_rec(args, env).stdout)
        assert done["status"] == "ok" and (home / "zotero").is_file()
        assert not (store / "zotero").exists() and not (store / "bin/zotero").is_symlink()
        assert not json.loads(lock.read_text())["resources"] and other.read_text() == "manual"
        assert not json.loads(run_rec(args, env).stdout)["actions"]


def test_single_pass_chezmoi_apply_and_verify_without_exclude_scripts() -> None:
    if not shutil.which("chezmoi"):
        return
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-verify-") as tmp:
        home = Path(tmp)
        mason = home / ".local/share/nvim/mason"
        (mason / "bin").mkdir(parents=True)
        (mason / "bin/clangd").touch()
        lazy = home / ".local/share/nvim/lazy"
        (lazy / "mason.nvim").mkdir(parents=True)
        lock = home / ".config/nvim/lazy-lock.json"
        lock.parent.mkdir(parents=True)
        lock.write_text("{}")
        base, env = apply_container(home)
        assert not mason.exists() and not lazy.exists() and not lock.exists()
        # Key architectural proof: `chezmoi verify` succeeds WITHOUT `--exclude scripts`!
        ver = subprocess.run(
            base + ["verify", "--exclude", "externals"],
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        assert ver.returncode == 0, f"chezmoi verify failed: {ver.stdout}\n{ver.stderr}"
        # Status must report 0 pending scripts or files.
        st = subprocess.check_output(base + ["status", "--exclude", "externals"], env=env, text=True)
        assert st.strip() == "", f"unexpected drift after single-pass apply:\n{st}"


def test_integrations_age_textconv_uses_live_chezmoi() -> None:
    git_bin = shutil.which("git")
    if not git_bin:
        return
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-textconv-") as tmp:
        home = Path(tmp)
        repo = home / "repo"
        subprocess.run([git_bin, "init", "-q", str(repo)], check=True)
        subprocess.run(
            [git_bin, "-C", str(repo), "config", "diff.age.textconv", "/deleted/.pixi/envs/chezmoi/bin/chezmoi decrypt"],
            check=True,
        )
        key = home / ".config/chezmoi/key.txt"
        key.parent.mkdir(parents=True)
        key.write_text("AGE-SECRET-KEY-1TEST\n", encoding="utf-8")
        shim = home / ".local/share/mise/shims/chezmoi"
        shim.parent.mkdir(parents=True)
        shim.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        shim.chmod(0o755)
        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps({
                "schema_version": 1,
                "machine": "workstation",
                "bundles": ["core"],
                "working_tree": str(repo),
                "chezmoi_executable": "/deleted/.pixi/envs/chezmoi/bin/chezmoi",
                "secrets": {"ageIdentity": ".config/chezmoi/key.txt"},
            }),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{Path(git_bin).parent}:/usr/bin:/bin",
        }
        run_rec(["--domain", "integrations", "--config", str(cfg)], env=env)
        got = subprocess.check_output([git_bin, "-C", str(repo), "config", "--get", "diff.age.textconv"], text=True).strip()
        assert got == f"{shim} decrypt", got


def test_missing_skills_dir_and_optional_pre_commit() -> None:
    git_bin = shutil.which("git")
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-clean-") as tmp:
        home = Path(tmp)
        repo = home / "clean-repo"
        repo.mkdir()
        if git_bin:
            subprocess.run([git_bin, "init", "-q", str(repo)], check=True)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        pc_log = home / "pre-commit.log"
        (stub_bin / "pre-commit").write_text(
            f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{pc_log}"\nexit 1\n',
            encoding="utf-8",
        )
        (stub_bin / "pre-commit").chmod(0o755)
        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps({
                "schema_version": 1,
                "machine": "lab-server",
                "bundles": ["core", "dev"],
                "working_tree": str(repo),
                "herdr_plugin_manifest": {},
            }),
            encoding="utf-8",
        )
        path_parts = [str(stub_bin)]
        if git_bin:
            path_parts.append(str(Path(git_bin).parent))
        path_parts.extend(["/usr/bin", "/bin"])
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": ":".join(path_parts),
        }

        # Absent ~/.agents/skills on a dev host succeeds cleanly.
        res_skills = run_rec(["--domain", "skills", "--config", str(cfg), "--json"], env=env)
        sk = json.loads(res_skills.stdout)
        assert sk["status"] == "ok" and sk["domains"]["skills"]["status"] == "ok", sk

        # A dangling symlink or regular file at ~/.agents/skills still fails closed.
        bad_skills = home / ".agents/skills"
        bad_skills.parent.mkdir(parents=True)
        bad_skills.symlink_to(home / "does-not-exist")
        res_dangling = run_rec(["--domain", "skills", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_dangling.returncode == 1, res_dangling
        bad_skills.unlink()
        bad_skills.write_text("not a directory\n", encoding="utf-8")
        res_bad = run_rec(["--domain", "skills", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_bad.returncode == 1, res_bad

        # Stale deployed herdr-plugin.toml with empty manifest in reconcile.json does not invoke herdr plugin link.
        herdr_log = home / "herdr.log"
        (stub_bin / "herdr").write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{herdr_log}"\nexit 0\n', encoding="utf-8")
        (stub_bin / "herdr").chmod(0o755)
        stale_plug = home / ".local/libexec/dotfiles/herdr-nav-plugin/herdr-plugin.toml"
        stale_plug.parent.mkdir(parents=True)
        stale_plug.write_text('id = "stale"\n', encoding="utf-8")

        # Source repo without .pre-commit-config.yaml does not invoke pre-commit install.
        res_int = run_rec(["--domain", "integrations", "--config", str(cfg), "--json"], env=env)
        assert json.loads(res_int.stdout)["status"] == "ok"
        assert not pc_log.exists(), pc_log.read_text(encoding="utf-8")
        assert not herdr_log.exists(), herdr_log.read_text(encoding="utf-8")

        # Positive control: when .pre-commit-config.yaml is present, pre-commit install runs.
        if git_bin:
            (stub_bin / "pre-commit").write_text(
                f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{pc_log}"\nexit 0\n',
                encoding="utf-8",
            )
            (repo / ".pre-commit-config.yaml").write_text("repos: []\n", encoding="utf-8")
            res_int2 = run_rec(["--domain", "integrations", "--config", str(cfg), "--json"], env=env)
            assert json.loads(res_int2.stdout)["status"] == "ok"
            assert pc_log.read_text(encoding="utf-8").strip() == "install"


def test_fetch_trigger_never_touches_wg_service() -> None:
    """P0 regression: --trigger fetch (only={'alma'}) with alma=True, wg=False never stops or removes wg.service."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-fetch-wg-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        sc_log = home / "systemctl.log"
        df_log = home / "dotfiles.log"
        (stub_bin / "systemctl").write_text(
            "#!/bin/sh\n"
            f'printf "%s\\n" "$*" >> "{sc_log}"\n'
            'if [ "$2" = "show-environment" ]; then exit 0; fi\n'
            'if [ "$2" = "list-units" ]; then echo "wg.service loaded active running WG"; exit 0; fi\n'
            'if [ "$2" = "is-active" ]; then exit 3; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)
        (stub_bin / "dotfiles").write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "--version" ]; then echo "dotfiles 0.18.0"; exit 0; fi\n'
            f'printf "%s\\n" "$*" >> "{df_log}"\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "dotfiles").chmod(0o755)

        unit_dir = home / ".config/systemd/user"
        wants_dir = unit_dir / "default.target.wants"
        wants_dir.mkdir(parents=True)
        wg_unit = unit_dir / "wg.service"
        wg_unit.write_text("[Unit]\nDescription=WG\n", encoding="utf-8")
        wg_want = wants_dir / "wg.service"
        wg_want.symlink_to("../wg.service")
        wg_dropin = home / ".ssh/config.d/10-dotfiles-wg.conf"
        wg_dropin.parent.mkdir(parents=True)
        wg_dropin.write_text("# existing wg dropin\n", encoding="utf-8")

        alma_bin = home / ".local/opt/dotfiles/alma-server/v1/bin/alma-server"
        alma_bin.parent.mkdir(parents=True)
        alma_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        alma_bin.chmod(0o755)
        (home / ".local/opt/dotfiles/alma-server/current").symlink_to("v1")

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "wg": False,
                    "alma": True,
                    "alma_always_on": True,
                    "tunnels": [],
                    "vpns": [],
                    "digests": {"alma_unit": "a1", "alma_sandbox": "s1", "alma_policy": "p1"},
                }
            ),
            encoding="utf-8",
        )
        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True)
        state_file.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "domains": {
                        "user-services": {
                            "status": "ok",
                            "summary": "up to date",
                            "state": {
                                "tunnels": [],
                                "vpns": [],
                                "wg": True,
                                "alma": False,
                                "digests": {"wg-unit": "keep-me"},
                            },
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        res = run_rec(["--trigger", "fetch", "--tool", "alma-server", "--config", str(cfg), "--json"], env=env)
        payload = json.loads(res.stdout)
        assert payload["status"] == "ok", payload
        assert wg_unit.is_file(), "fetch trigger must never delete wg.service"
        assert wg_want.is_symlink(), "fetch trigger must never unlink wants/wg.service"
        assert wg_dropin.is_file(), "fetch trigger must never remove 10-dotfiles-wg.conf"
        sc_lines = sc_log.read_text(encoding="utf-8").splitlines()
        assert any("start alma-server.service" in line for line in sc_lines), sc_lines
        assert not any("wg.service" in line for line in sc_lines), sc_lines
        assert not df_log.exists(), df_log.read_text(encoding="utf-8")
        saved_state = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["state"]
        assert saved_state["wg"] is True and saved_state["digests"]["wg-unit"] == "keep-me", saved_state


def test_user_services_no_bus_preserves_wants_and_uses_refresh_ssh() -> None:
    """P0 regression: bus_ok=False leaves wants/ symlinks untouched while refreshing daemonless WG drop-in."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-nobus-wants-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        df_log = home / "dotfiles.log"
        (stub_bin / "systemctl").write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
        (stub_bin / "systemctl").chmod(0o755)
        (stub_bin / "dotfiles").write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "--version" ]; then echo "dotfiles 0.18.0"; exit 0; fi\n'
            f'printf "%s\\n" "$*" >> "{df_log}"\n'
            'if [ "$1" = "network" ] && [ "$2" = "wg" ] && [ "$3" = "refresh-ssh" ]; then exit 0; fi\n'
            "exit 99\n",
            encoding="utf-8",
        )
        (stub_bin / "dotfiles").chmod(0o755)

        wants = home / ".config/systemd/user/default.target.wants"
        wants.mkdir(parents=True)
        old_link = wants / "ssh-tunnel@old.service"
        old_link.symlink_to("../ssh-tunnel@.service")
        topo = home / ".config/dotfiles/wireguard/topology.toml"
        topo.parent.mkdir(parents=True)
        topo.write_text('hub = "hub"\n', encoding="utf-8")
        ssh_cfg = home / ".ssh/config"
        ssh_cfg.parent.mkdir(parents=True)
        ssh_cfg.write_text("Host demo\n", encoding="utf-8")
        dropin = home / ".ssh/config.d/10-dotfiles-wg.conf"
        dropin.parent.mkdir(parents=True, exist_ok=True)
        dropin.write_text("# wg dropin\n", encoding="utf-8")
        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True)
        state_file.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "domains": {
                        "user-services": {
                            "status": "ok",
                            "summary": "up to date",
                            "state": {"tunnels": ["old"], "vpns": [], "wg": False, "alma": False, "digests": {}},
                        }
                    },
                }
            ),
            encoding="utf-8",
        )

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "tunnels": ["new"],
                    "vpns": [],
                    "wg": True,
                    "alma": True,
                    "alma_always_on": True,
                    "digests": {
                        "tunnel_unit": "t1",
                        "ssh_config": "ssh-v2",
                        "wg_unit": "wg-v2",
                        "wg_topology": "wgt-v1",
                        "alma_unit": "a1",
                    },
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }
        res = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env)
        payload = json.loads(res.stdout)
        assert payload["status"] == "deferred", payload
        dom = payload["domains"]["user-services"]
        assert dom["reason"] == "no_systemd_bus", dom
        assert dom["retry_hint"] == "Run `dotfiles sync` from an active user session", dom
        assert old_link.is_symlink(), "bus_ok=False must not remove wants/ links"
        assert not os.path.lexists(wants / "ssh-tunnel@new.service"), "bus_ok=False must not create wants/ links"
        assert not os.path.lexists(wants / "alma-server.service"), "bus_ok=False must not create alma wants/ link"
        assert df_log.read_text(encoding="utf-8").splitlines() == ["network wg refresh-ssh"]


def test_toolchain_reshim_failure_and_unconditional_fetch_handoff() -> None:
    """P0 regression: mise reshim failure marks mise_ok=False and Fetch never drops unshimmed migrated tools."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-reshim-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        state_dir = home / ".local/state/dotfiles"
        state_dir.mkdir(parents=True)
        (state_dir / "downloads.lock.json").write_text(
            json.dumps({"resources": {"agy": {"version": "1.5.28"}}}),
            encoding="utf-8",
        )
        shadow = home / ".local/opt/dotfiles/bin/agy"
        shadow.parent.mkdir(parents=True)
        shadow.symlink_to("../agy/current/antigravity")
        fetch_marker = home / "fetch-ran"
        fake_fetch = home / ".local/libexec/dotfiles/dotfiles-fetch"
        fake_fetch.parent.mkdir(parents=True)
        fake_fetch.write_text(
            "#!/usr/bin/env python3\n"
            f'from pathlib import Path\nPath({str(fetch_marker)!r}).touch()\n',
            encoding="utf-8",
        )
        fake_fetch.chmod(0o755)
        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core", "dev"],
                    "selection": {"packages": [], "mise": ["agy"], "downloads": []},
                    "mise_bins": {"agy": "agy"},
                    "digests": {"mise_config": "m1", "downloads": "d1"},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # 1. mise install succeeds + mise reshim fails -> mise_ok=False, Fetch blocked, shadow kept.
        (stub_bin / "mise").write_text(
            '#!/bin/sh\nif [ "$1" = "reshim" ]; then echo "reshim boom" >&2; exit 1; fi\nexit 0\n',
            encoding="utf-8",
        )
        (stub_bin / "mise").chmod(0o755)
        res = run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env, check=False)
        assert res.returncode == 1, res
        payload = json.loads(res.stdout)
        tc = payload["domains"]["toolchain"]
        assert tc["status"] == "error", tc
        assert any("mise reshim failed" in i for i in tc["issues"]), tc["issues"]
        assert any("deferred fetch sync" in i for i in tc["issues"]), tc["issues"]
        assert tc["retry_hint"] == "Run `dotfiles sync`", tc
        assert tc["state"]["items"]["mise"]["ok"] is False, tc["state"]
        assert not fetch_marker.exists(), "fetch must not run when reshim failed"
        assert shadow.is_symlink(), "shadow symlink must remain when replacement shim is missing"

        # 2. Even if mise exits 0 without producing the shim, unconditional handoff guard blocks Fetch.
        (stub_bin / "mise").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        res2 = run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env, check=False)
        assert res2.returncode == 1, res2
        payload2 = json.loads(res2.stdout)
        assert any("deferred fetch sync" in i for i in payload2["domains"]["toolchain"]["issues"]), payload2
        assert not fetch_marker.exists(), "fetch must not drop migrated tool without a replacement shim"

        # 2b. P0-1: Even if a stale shim file exists, failing `mise which` MUST block Fetch!
        shims = home / ".local/share/mise/shims"
        shims.mkdir(parents=True)
        (shims / "agy").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        (shims / "agy").chmod(0o755)
        (stub_bin / "mise").write_text(
            '#!/bin/sh\nif [ "$1" = "which" ]; then exit 1; fi\nexit 0\n',
            encoding="utf-8",
        )
        res_stale = run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_stale.returncode == 1, res_stale
        assert any("deferred fetch sync" in i for i in json.loads(res_stale.stdout)["domains"]["toolchain"]["issues"])
        assert not fetch_marker.exists(), "fetch must not run when shim is stale and `mise which` fails"
        assert shadow.is_symlink(), "shadow symlink must remain when `mise which` fails"

        # 3. Once shim + live `mise which` exist, if dotfiles-fetch sync itself fails, shadow cleanup must NOT run.
        real_agy = home / ".local/share/mise/installs/agy/bin/agy"
        real_agy.parent.mkdir(parents=True)
        real_agy.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        real_agy.chmod(0o755)
        (stub_bin / "mise").write_text(
            f'#!/bin/sh\nif [ "$1" = "which" ] && [ "$2" = "agy" ]; then echo "{real_agy}"; exit 0; fi\nexit 0\n',
            encoding="utf-8",
        )
        fake_fetch.write_text(
            '#!/usr/bin/env python3\nimport sys\nprint("fetch boom", file=sys.stderr)\nsys.exit(1)\n',
            encoding="utf-8",
        )
        res3 = run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env, check=False)
        assert res3.returncode == 1, res3
        assert shadow.is_symlink(), "shadow symlink must not be cleaned up when fetch sync fails"


def test_toolchain_no_externals_per_item_receipts() -> None:
    """P0 regression: two consecutive --no-externals runs do not re-run converged pixi/mise/sheldon."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-noext-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        calls_log = home / "calls.log"
        pixi_home = home / ".pixi"
        (pixi_home / "manifests").mkdir(parents=True)
        (pixi_home / "manifests/pixi-global.toml").write_text("[envs.git]\n", encoding="utf-8")

        (stub_bin / "pixi").write_text(
            f'#!/bin/sh\necho "pixi $*" >> "{calls_log}"\n'
            'mkdir -p "$HOME/.pixi/envs/git"\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "pixi").chmod(0o755)
        (stub_bin / "mise").write_text(
            f'#!/bin/sh\necho "mise $*" >> "{calls_log}"\n'
            'if [ "$1" = "install" ]; then\n'
            '  mkdir -p "$HOME/.local/share/mise/shims"\n'
            f'  printf "#!/bin/sh\\nexec \\"{stub_bin}/sheldon\\" \\"\\$@\\"\\n" > "$HOME/.local/share/mise/shims/sheldon"\n'
            '  printf "#!/bin/sh\\nexit 0\\n" > "$HOME/.local/share/mise/shims/rg"\n'
            '  chmod +x "$HOME/.local/share/mise/shims/sheldon" "$HOME/.local/share/mise/shims/rg"\n'
            "fi\nexit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "mise").chmod(0o755)
        (stub_bin / "sheldon").write_text(
            f'#!/bin/sh\necho "sheldon $*" >> "{calls_log}"\n'
            'mkdir -p "$XDG_DATA_HOME/sheldon"\n'
            'printf "plugins = []\\n" > "$XDG_DATA_HOME/sheldon/plugins.lock"\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "sheldon").chmod(0o755)
        fake_fetch = home / ".local/libexec/dotfiles/dotfiles-fetch"
        fake_fetch.parent.mkdir(parents=True)
        fake_fetch.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            f'with open({str(calls_log)!r}, "a", encoding="utf-8") as fh:\n'
            '    fh.write("fetch " + " ".join(sys.argv[1:]) + "\\n")\n',
            encoding="utf-8",
        )
        fake_fetch.chmod(0o755)

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "selection": {
                        "packages": ["git"],
                        "mise": ["sheldon", "ripgrep"],
                        "downloads": ["kitty"],
                    },
                    "mise_bins": {"sheldon": "sheldon", "ripgrep": "rg"},
                    "digests": {
                        "pixi_global": "p1",
                        "mise_config": "m1",
                        "sheldon_plugins": "s1",
                        "downloads": "d1",
                    },
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # Run 1 with --no-externals: pixi/mise/sheldon converge, fetch defers cleanly.
        r1 = json.loads(run_rec(["--domain", "toolchain", "--no-externals", "--config", str(cfg), "--json"], env=env).stdout)
        assert r1["status"] == "deferred", r1
        tc1 = r1["domains"]["toolchain"]
        assert tc1["reason"] == "externals_disabled", tc1
        assert tc1["retry_hint"] == "Run `dotfiles sync` without `--no-externals`", tc1
        items1 = tc1["state"]["items"]
        assert items1["pixi"]["ok"] is True and items1["mise"]["ok"] is True and items1["sheldon"]["ok"] is True, items1
        assert items1["fetch"]["ok"] is False and items1["fetch"]["status"] == "deferred", items1
        calls1 = calls_log.read_text(encoding="utf-8").splitlines()
        assert any(c.startswith("pixi ") for c in calls1) and any(c.startswith("mise ") for c in calls1)
        assert not any(c.startswith("fetch ") for c in calls1), calls1

        # Run 2 with --no-externals: ZERO re-runs of converged pixi/mise/sheldon.
        calls_log.write_text("", encoding="utf-8")
        r2 = json.loads(run_rec(["--domain", "toolchain", "--no-externals", "--config", str(cfg), "--json"], env=env).stdout)
        assert r2["status"] == "deferred" and r2["domains"]["toolchain"]["reason"] == "externals_disabled", r2
        assert r2["actions"] == [], r2
        assert calls_log.read_text(encoding="utf-8").strip() == "", calls_log.read_text(encoding="utf-8")

        # Run 3 without --no-externals: runs ONLY fetch, leaving pixi/mise/sheldon untouched.
        r3 = json.loads(run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env).stdout)
        assert r3["status"] == "ok", r3
        assert calls_log.read_text(encoding="utf-8").splitlines() == ["fetch sync"]
        assert r3["domains"]["toolchain"]["state"]["items"]["fetch"]["ok"] is True

        # Run 4 with --no-externals after full convergence: clean ok no-op.
        calls_log.write_text("", encoding="utf-8")
        r4 = json.loads(run_rec(["--domain", "toolchain", "--no-externals", "--config", str(cfg), "--json"], env=env).stdout)
        assert r4["status"] == "ok" and calls_log.read_text(encoding="utf-8").strip() == "", r4


def test_integrations_fatal_error_and_scoped_zotero_isolation() -> None:
    """P0 regression: fatal pnpm/herdr failures return error; scoped upgrade ack isolates Zotero deferral."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-int-iso-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        active_log = home / "active-env.log"
        pnpm_mode = home / "pnpm.mode"
        herdr_mode = home / "herdr.mode"
        pnpm_mode.write_text("ok", encoding="utf-8")
        herdr_mode.write_text("ok", encoding="utf-8")
        pnpm_root = home / ".local/share/pnpm/global/5"
        (stub_bin / "pnpm").write_text(
            "#!/bin/sh\n"
            f'echo "$DOTFILES_RECONCILE_ACTIVE" >> "{active_log}"\n'
            f'if [ "$(cat "{pnpm_mode}")" = "fail" ]; then echo "pnpm broken" >&2; exit 1; fi\n'
            f'if [ "$1" = "root" ]; then echo "{pnpm_root}"; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "pnpm").chmod(0o755)
        (stub_bin / "herdr").write_text(
            "#!/bin/sh\n"
            f'if [ "$(cat "{herdr_mode}")" = "fail" ]; then echo "herdr broken" >&2; exit 1; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "herdr").chmod(0o755)

        plugin_dir = home / ".local/libexec/dotfiles/herdr-nav-plugin"
        plugin_dir.mkdir(parents=True)
        (plugin_dir / "herdr-plugin.toml").write_text('id = "nav"\nversion = "1"\n', encoding="utf-8")

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core", "dev", "desktop"],
                    "selection": {"mise": ["pnpm", "herdr"]},
                    "herdr_plugin_manifest": {"id": "nav", "version": "1", "actions": [], "panes": []},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }
        state_file = home / ".local/state/dotfiles/reconcile-state.json"

        # 1. Full integrations run with missing Zotero profile defers with explicit reason,
        #    and propagates DOTFILES_RECONCILE_ACTIVE=1 to child processes.
        r_full = json.loads(run_rec(["--domain", "integrations", "--config", str(cfg), "--json"], env=env).stdout)
        assert r_full["status"] == "deferred", r_full
        assert r_full["domains"]["integrations"]["reason"] == "zotero_profile_missing", r_full
        assert "dotfiles sync" in r_full["domains"]["integrations"]["retry_hint"], r_full
        assert "dotfiles reconcile" not in r_full["domains"]["integrations"]["retry_hint"], r_full
        assert set(active_log.read_text(encoding="utf-8").splitlines()) == {"1"}

        # 2. Scoped `--trigger upgrade --layers mise` returns status="ok" in --json stdout
        #    while preserving Zotero's deferred status in reconcile-state.json!
        r_up = json.loads(
            run_rec(["--trigger", "upgrade", "--layers", "mise", "--config", str(cfg), "--json"], env=env).stdout
        )
        assert r_up["status"] == "ok", r_up
        assert r_up["domains"]["integrations"]["status"] == "ok", r_up
        persisted = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["integrations"]
        assert persisted["status"] == "deferred" and persisted["reason"] == "zotero_profile_missing", persisted

        # 3. Fatal pnpm failure returns status="error" (never ok/deferred) on both scoped and full runs.
        pnpm_mode.write_text("fail", encoding="utf-8")
        r_pnpm_fail = run_rec(["--domain", "integrations", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_pnpm_fail.returncode == 1, r_pnpm_fail
        p_pnpm = json.loads(r_pnpm_fail.stdout)
        assert p_pnpm["status"] == "error", p_pnpm
        assert p_pnpm["domains"]["integrations"]["reason"] == "integration_failed", p_pnpm
        assert p_pnpm["domains"]["integrations"]["retry_hint"] == "Resolve the issue and run `dotfiles sync`", p_pnpm

        # 4. Fatal herdr failure returns status="error" on scoped upgrade postflight (blocks false ack).
        pnpm_mode.write_text("ok", encoding="utf-8")
        herdr_mode.write_text("fail", encoding="utf-8")
        r_herdr_fail = run_rec(
            ["--trigger", "upgrade", "--layers", "mise", "--config", str(cfg), "--json"],
            env=env,
            check=False,
        )
        assert r_herdr_fail.returncode == 1, r_herdr_fail
        p_herdr = json.loads(r_herdr_fail.stdout)
        assert p_herdr["status"] == "error" and p_herdr["domains"]["integrations"]["status"] == "error", p_herdr


        # 5. P1-1: Zotero deferred -> scoped pnpm error -> scoped pnpm fixed:
        #    stdout returns ok AND persisted reconcile-state.json restores Zotero's deferred status + reason + hint.
        herdr_mode.write_text("ok", encoding="utf-8")
        pnpm_mode.write_text("fail", encoding="utf-8")
        r_sc_err = run_rec(["--trigger", "upgrade", "--layers", "mise", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_sc_err.returncode == 1, r_sc_err
        assert json.loads(state_file.read_text(encoding="utf-8"))["domains"]["integrations"]["status"] == "error"

        pnpm_mode.write_text("ok", encoding="utf-8")
        r_sc_rec = json.loads(
            run_rec(["--trigger", "upgrade", "--layers", "mise", "--config", str(cfg), "--json"], env=env).stdout
        )
        assert r_sc_rec["status"] == "ok" and r_sc_rec["domains"]["integrations"]["status"] == "ok", r_sc_rec
        restored = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["integrations"]
        assert restored["status"] == "deferred", restored
        assert restored["reason"] == "zotero_profile_missing", restored
        assert restored["summary"] == "Zotero profile unavailable", restored
        assert restored["retry_hint"] == "Open Zotero once, close it, then run `dotfiles sync`", restored
        assert restored["state"]["items"]["pnpm"]["status"] == "ok", restored


def test_p0_unmanaged_units_preserved_and_scoped_validation() -> None:
    """P0-1 & P0-4: unmanaged wg.service is never deleted; Alma-only fetch ignores invalid vpns and keeps WG state."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-unmanaged-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        sc_log = home / "systemctl.log"
        (stub_bin / "systemctl").write_text(
            "#!/bin/sh\n"
            f'printf "%s\\n" "$*" >> "{sc_log}"\n'
            'if [ "$2" = "show-environment" ]; then exit 0; fi\n'
            'if [ "$2" = "list-units" ]; then echo "wg.service loaded active running WG"; exit 0; fi\n'
            'if [ "$2" = "is-active" ]; then exit 3; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)

        unit_dir = home / ".config/systemd/user"
        wants_dir = unit_dir / "default.target.wants"
        wants_dir.mkdir(parents=True)
        unmanaged_wg = unit_dir / "wg.service"
        unmanaged_wg.write_text("[Unit]\nDescription=User Custom WG\n", encoding="utf-8")
        unmanaged_want = wants_dir / "wg.service"
        unmanaged_want.symlink_to("../wg.service")
        unmanaged_dropin = home / ".ssh/config.d/10-dotfiles-wg.conf"
        unmanaged_dropin.parent.mkdir(parents=True)
        unmanaged_dropin.write_text("# user managed\n", encoding="utf-8")

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "wg": False,
                    "alma": False,
                    "tunnels": [],
                    "vpns": [],
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # 1. With wg=False and prev_wg=False, --trigger mise --tool dotfiles must NOT stop or delete unmanaged wg.service.
        res_dot = json.loads(
            run_rec(["--trigger", "mise", "--tool", "dotfiles", "--config", str(cfg), "--json"], env=env).stdout
        )
        assert res_dot["status"] == "ok", res_dot
        assert unmanaged_wg.is_file() and unmanaged_want.is_symlink() and unmanaged_dropin.is_file()
        assert not sc_log.exists(), sc_log.read_text(encoding="utf-8")

        # 2. P0-4: Alma-only --trigger fetch ignores invalid vpns=["bad/vpn"] and preserves prior WG digests.
        alma_bin = home / ".local/opt/dotfiles/alma-server/v1/bin/alma-server"
        alma_bin.parent.mkdir(parents=True)
        alma_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        alma_bin.chmod(0o755)
        (home / ".local/opt/dotfiles/alma-server/current").symlink_to("v1")
        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True, exist_ok=True)
        state_file.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "domains": {
                        "user-services": {
                            "status": "ok",
                            "summary": "up to date",
                            "state": {
                                "tunnels": [],
                                "vpns": [],
                                "wg": True,
                                "alma": False,
                                "digests": {"wg-unit": "keep-wg-digest"},
                            },
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "wg": True,
                    "alma": True,
                    "alma_always_on": True,
                    "tunnels": [],
                    "vpns": ["bad/vpn"],
                    "digests": {"alma_unit": "a1", "alma_sandbox": "s1", "alma_policy": "p1"},
                }
            ),
            encoding="utf-8",
        )
        res_fetch = json.loads(
            run_rec(["--trigger", "fetch", "--tool", "alma-server", "--config", str(cfg), "--json"], env=env).stdout
        )
        assert res_fetch["status"] == "ok", res_fetch
        saved_after_fetch = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["state"]
        assert saved_after_fetch["digests"]["wg-unit"] == "keep-wg-digest", saved_after_fetch

        # Full user-services run rejects invalid vpns=["bad/vpn"] AND preserves prior WG digests in state!
        res_full_err = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_full_err.returncode == 1, res_full_err
        saved_after_err = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["state"]
        assert saved_after_err["digests"]["wg-unit"] == "keep-wg-digest", saved_after_err


def test_p0_user_services_list_stop_errors_and_alma_missing_binary() -> None:
    """P0-3: list-units and stop failures return error without unlinking; absent Alma binary returns deferred."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-usvc-err-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        sc_mode = home / "sc.mode"
        (stub_bin / "systemctl").write_text(
            "#!/bin/sh\n"
            f'mode=$(cat "{sc_mode}")\n'
            'if [ "$2" = "show-environment" ]; then exit 0; fi\n'
            'if [ "$2" = "list-units" ]; then\n'
            '  if [ "$mode" = "list-fail" ]; then echo "dbus error" >&2; exit 1; fi\n'
            '  echo "alma-server.service loaded active running Alma"\n'
            "  exit 0\n"
            "fi\n"
            'if [ "$2" = "stop" ] && [ "$mode" = "stop-fail" ]; then echo "stop denied" >&2; exit 1; fi\n'
            'if [ "$2" = "is-active" ]; then exit 3; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)

        unit_dir = home / ".config/systemd/user"
        wants_dir = unit_dir / "default.target.wants"
        wants_dir.mkdir(parents=True)
        alma_unit = unit_dir / "alma-server.service"
        alma_unit.write_text("[Unit]\nDescription=Alma\n", encoding="utf-8")
        alma_want = wants_dir / "alma-server.service"
        alma_want.symlink_to("../alma-server.service")

        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True)
        seed_state = {
            "schema_version": 1,
            "domains": {
                "user-services": {
                    "status": "ok",
                    "summary": "up to date",
                    "state": {"tunnels": [], "vpns": [], "wg": False, "alma": True, "digests": {"alma-unit": "a1"}},
                }
            },
        }
        state_file.write_text(json.dumps(seed_state), encoding="utf-8")

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "wg": False,
                    "alma": False,
                    "tunnels": [],
                    "vpns": [],
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # 1. list-units failure -> error, preserves unit file, wants link, and prev_state.
        sc_mode.write_text("list-fail", encoding="utf-8")
        r_lu = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_lu.returncode == 1, r_lu
        assert json.loads(r_lu.stdout)["status"] == "error"
        assert alma_unit.is_file() and alma_want.is_symlink()

        # 2. stop alma-server.service failure -> error, preserves unit file and wants link.
        sc_mode.write_text("stop-fail", encoding="utf-8")
        r_st = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_st.returncode == 1, r_st
        p_st = json.loads(r_st.stdout)
        assert p_st["status"] == "error" and any("failed to stop alma-server.service" in i for i in p_st["domains"]["user-services"]["issues"]), p_st
        assert alma_unit.is_file() and alma_want.is_symlink()

        # 3. alma_enabled=True with absent binary -> deferred with reason="alma_binary_missing".
        sc_mode.write_text("ok", encoding="utf-8")
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "wg": False,
                    "alma": True,
                    "alma_always_on": True,
                    "tunnels": [],
                    "vpns": [],
                    "digests": {"alma_unit": "a1", "alma_sandbox": "s1", "alma_policy": "p1"},
                }
            ),
            encoding="utf-8",
        )
        r_miss = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r_miss["status"] == "deferred", r_miss
        dom_miss = r_miss["domains"]["user-services"]
        assert dom_miss["reason"] == "alma_binary_missing", dom_miss
        assert dom_miss["retry_hint"] == "Run `dotfiles sync` without `--no-externals`", dom_miss


def test_p0_integrations_pnpm_root_and_selected_herdr_missing() -> None:
    """P0-2 & P1-5: pnpm root --global exit 17, selected missing herdr, and git --unset failure all return error."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-int-p02-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        (stub_bin / "pnpm").write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "root" ] && [ "$2" = "--global" ]; then echo "root failed" >&2; exit 17; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "pnpm").chmod(0o755)
        (stub_bin / "mise").write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
        (stub_bin / "mise").chmod(0o755)

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core", "dev"],
                    "selection": {"mise": ["pnpm", "herdr"]},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # 1. pnpm root --global returning 17 fails with status="error".
        r_pnpm = run_rec(["--trigger", "upgrade", "--layers", "mise", "--domain", "integrations", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_pnpm.returncode == 1, r_pnpm
        p_pnpm = json.loads(r_pnpm.stdout)
        assert p_pnpm["status"] == "error", p_pnpm
        issues_txt = "\n".join(p_pnpm["domains"]["integrations"]["issues"])
        assert "pnpm root --global" in issues_txt and "17" in issues_txt, issues_txt
        assert "herdr:" in issues_txt, issues_txt

        # 2. Selected herdr alone with missing binary returns error (never ok/not_selected).
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core", "dev"],
                    "selection": {"mise": ["herdr"]},
                }
            ),
            encoding="utf-8",
        )
        r_herdr = run_rec(["--domain", "integrations", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_herdr.returncode == 1, r_herdr
        assert json.loads(r_herdr.stdout)["status"] == "error", r_herdr.stdout

        # 3. P1-5: git config --unset diff.age.textconv failure returns status="error".
        repo = home / "repo"
        repo.mkdir()
        (stub_bin / "git").write_text(
            "#!/bin/sh\n"
            'for a in "$@"; do\n'
            '  if [ "$a" = "rev-parse" ]; then echo ".git"; exit 0; fi\n'
            '  if [ "$a" = "--get" ]; then echo "chezmoi decrypt"; exit 0; fi\n'
            '  if [ "$a" = "--unset" ]; then echo "cannot lock config" >&2; exit 2; fi\n'
            "done\nexit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "git").chmod(0o755)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "working_tree": str(repo),
                    "secrets": {"ageIdentity": ".config/chezmoi/key.txt"},
                }
            ),
            encoding="utf-8",
        )
        r_git = run_rec(["--domain", "integrations", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_git.returncode == 1, r_git
        p_git = json.loads(r_git.stdout)
        assert p_git["status"] == "error" and any("unset diff.age.textconv" in i for i in p_git["domains"]["integrations"]["issues"]), p_git


def test_p0_pixi_self_heal_verbose_and_mise_ls_error() -> None:
    """P0-5, P0-6 & P1-5: Pixi self-heals missing mise; --verbose reshim fail has no AttributeError; mise ls fail errors."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-tc-p05-") as tmp:
        home = Path(tmp)
        pixi = home / ".pixi"
        (pixi / "bin").mkdir(parents=True)
        (pixi / "manifests").mkdir()
        (pixi / "manifests/pixi-global.toml").write_text("[envs.mise]\n", encoding="utf-8")
        (home / ".local/share/mise/shims").mkdir(parents=True)

        calls_log = home / "calls.log"
        mise_mode = home / "mise.mode"
        mise_mode.write_text("ok", encoding="utf-8")
        mise_payload = home / "mise-payload"
        mise_payload.write_text(
            "#!/bin/sh\n"
            f'echo "mise $*" >> "{calls_log}"\n'
            f'mode=$(cat "{mise_mode}")\n'
            'if [ "$1" = "ls" ] && [ "$mode" = "ls-fail" ]; then echo "ls broken" >&2; exit 2; fi\n'
            'if [ "$1" = "reshim" ] && [ "$mode" = "reshim-fail" ]; then echo "reshim broken" >&2; exit 1; fi\n'
            'if [ "$1" = "reshim" ]; then printf "#!/bin/sh\\nexit 0\\n" > "$HOME/.local/share/mise/shims/rg"; chmod +x "$HOME/.local/share/mise/shims/rg"; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        mise_payload.chmod(0o755)

        (pixi / "bin/pixi").write_text(
            "#!/bin/sh\n"
            f'echo "pixi $*" >> "{calls_log}"\n'
            f'cp "{mise_payload}" "$HOME/.pixi/bin/mise"\n'
            'chmod +x "$HOME/.pixi/bin/mise"\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (pixi / "bin/pixi").chmod(0o755)

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "selection": {"packages": ["mise"], "mise": ["ripgrep"], "downloads": []},
                    "mise_bins": {"ripgrep": "rg"},
                    "digests": {"pixi_global": "p1", "mise_config": "m1"},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{pixi}/bin:/usr/bin:/bin",
        }
        state_file = home / ".local/state/dotfiles/reconcile-state.json"

        # 1. Converge once so pixi receipt has ok=True and digest="p1".
        r1 = json.loads(run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env).stdout)
        assert r1["status"] == "ok" and (pixi / "bin/mise").is_file(), r1

        # 2. P0-5: Delete ~/.pixi/bin/mise while receipt stays ok=True and digest unchanged -> Pixi MUST self-heal!
        (pixi / "bin/mise").unlink()
        calls_log.write_text("", encoding="utf-8")
        r2 = json.loads(run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env).stdout)
        assert r2["status"] == "ok", r2
        assert (pixi / "bin/mise").is_file(), "pixi must self-heal deleted mise binary"
        assert "pixi global sync" in calls_log.read_text(encoding="utf-8").splitlines()

        # 3. P0-6: --verbose with failing mise reshim must NOT crash with AttributeError and must write mise.ok=False.
        cfg_data = json.loads(cfg.read_text(encoding="utf-8"))
        cfg_data["digests"]["mise_config"] = "m2"
        cfg.write_text(json.dumps(cfg_data), encoding="utf-8")
        mise_mode.write_text("reshim-fail", encoding="utf-8")
        r_verb = run_rec(["--domain", "toolchain", "--verbose", "--config", str(cfg)], env=env, check=False)
        assert r_verb.returncode == 1, r_verb
        assert "AttributeError" not in r_verb.stderr and "Traceback" not in r_verb.stderr, r_verb.stderr
        saved_tc = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["toolchain"]
        assert saved_tc["state"]["items"]["mise"]["ok"] is False, saved_tc

        # Subsequent run retries mise because mise.ok was persisted as False!
        mise_mode.write_text("ok", encoding="utf-8")
        calls_log.write_text("", encoding="utf-8")
        r_retry = json.loads(run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env).stdout)
        assert r_retry["status"] == "ok", r_retry
        assert "mise install" in calls_log.read_text(encoding="utf-8").splitlines()

        # 4. P1-5: mise ls --missing returning non-zero marks toolchain as error.
        cfg_data["digests"]["mise_config"] = "m3"
        cfg.write_text(json.dumps(cfg_data), encoding="utf-8")
        mise_mode.write_text("ls-fail", encoding="utf-8")
        r_ls = run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_ls.returncode == 1, r_ls
        p_ls = json.loads(r_ls.stdout)
        assert p_ls["status"] == "error" and any("mise ls --missing failed" in i for i in p_ls["domains"]["toolchain"]["issues"]), p_ls


def test_p1_trigger_and_from_chezmoi_mutually_exclusive() -> None:
    """P1-2: combining --trigger and --from-chezmoi or repeating --trigger is rejected (exit 2)."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-cli-mutex-") as tmp:
        env = {"HOME": tmp, "PATH": "/usr/bin:/bin"}
        res = run_rec(["--trigger", "fetch", "--from-chezmoi", "--domain", "system"], env=env, check=False)
        assert res.returncode == 2, res
        assert "not allowed with argument" in res.stderr, res.stderr

        res_dup = run_rec(["--trigger", "fetch", "--trigger", "chezmoi", "--domain", "system"], env=env, check=False)
        assert res_dup.returncode == 2, res_dup
        assert "may only be specified once" in res_dup.stderr, res_dup.stderr


def test_r2_integrations_selection_gating_local_git_and_crash_error() -> None:
    """R2 fixes: strict selection.mise gating, --local git config scope, and uncaught exception persistence."""
    git_bin = shutil.which("git")
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-r2-int-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        # Broken pnpm on PATH must NOT affect a Herdr-only host (selection.mise=["herdr"]).
        (stub_bin / "pnpm").write_text("#!/bin/sh\necho broken >&2\nexit 17\n", encoding="utf-8")
        (stub_bin / "pnpm").chmod(0o755)
        (stub_bin / "herdr").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        (stub_bin / "herdr").chmod(0o755)

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core", "dev"],
                    "selection": {"mise": ["herdr"]},
                    "herdr_plugin_manifest": {},
                }
            ),
            encoding="utf-8",
        )
        path_parts = [str(stub_bin)]
        if git_bin:
            path_parts.append(str(Path(git_bin).parent))
        path_parts.extend(["/usr/bin", "/bin"])
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": ":".join(path_parts),
        }

        # 1. Unselected broken pnpm on PATH does not fail a Herdr-only run.
        r_herdr_only = json.loads(
            run_rec(["--domain", "integrations", "--config", str(cfg), "--json"], env=env).stdout
        )
        assert r_herdr_only["status"] == "ok", r_herdr_only

        # 2. herdr selected in a non-dev bundle with missing binary returns error.
        (stub_bin / "herdr").unlink()
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "selection": {"mise": ["herdr"]},
                }
            ),
            encoding="utf-8",
        )
        r_nondev = run_rec(["--domain", "integrations", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_nondev.returncode == 1 and json.loads(r_nondev.stdout)["status"] == "error", r_nondev

        # 3. Global git diff.age.textconv does NOT cause local --unset exit 5 failure.
        if git_bin:
            repo = home / "repo"
            subprocess.run([git_bin, "init", "-q", str(repo)], check=True)
            global_git = home / "global.gitconfig"
            global_git.write_text("[diff \"age\"]\n\ttextconv = chezmoi decrypt\n", encoding="utf-8")
            cfg.write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "machine": "host",
                        "bundles": ["core"],
                        "selection": {"mise": []},
                        "working_tree": str(repo),
                        "secrets": {"ageIdentity": ".config/chezmoi/key.txt"},
                    }
                ),
                encoding="utf-8",
            )
            r_glob = json.loads(
                run_rec(
                    ["--domain", "integrations", "--config", str(cfg), "--json"],
                    env={**env, "GIT_CONFIG_GLOBAL": str(global_git), "GIT_CONFIG_NOSYSTEM": "1"},
                ).stdout
            )
            assert r_glob["status"] == "ok", r_glob

        # 4. Scoped integrations uncaught exception persists error (never downgraded to prior Zotero deferred).
        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True, exist_ok=True)
        state_file.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "domains": {
                        "integrations": {
                            "status": "deferred",
                            "summary": "Zotero profile unavailable",
                            "reason": "zotero_profile_missing",
                            "retry_hint": "Open Zotero once, close it, then run `dotfiles sync`",
                            "issues": ["Zotero profile unavailable: missing"],
                            "state": {
                                "items": {
                                    "zotero": {
                                        "status": "deferred",
                                        "summary": "Zotero profile unavailable",
                                        "reason": "zotero_profile_missing",
                                        "retry_hint": "Open Zotero once, close it, then run `dotfiles sync`",
                                        "issues": ["Zotero profile unavailable: missing"],
                                    }
                                }
                            },
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core", "dev", "desktop"],
                    "selection": {"mise": ["pnpm"]},
                }
            ),
            encoding="utf-8",
        )
        crash_script = (
            "import subprocess, sys\n"
            "from unittest.mock import patch\n"
            f"sys.path.insert(0, {str(ROOT / 'dot_local/libexec/dotfiles')!r})\n"
            "from reconcile import cli\n"
            "def boom(*a, **kw): raise subprocess.TimeoutExpired(cmd=['pnpm'], timeout=10)\n"
            "with patch.object(cli, 'reconcile_integrations', side_effect=boom):\n"
            f"    raise SystemExit(cli.main(['--trigger', 'upgrade', '--layers', 'mise', '--domain', 'integrations', '--config', {str(cfg)!r}, '--json']))\n"
        )
        r_crash = subprocess.run([sys.executable, "-B", "-c", crash_script], env=env, text=True, capture_output=True, check=False)
        assert r_crash.returncode == 1, r_crash
        assert json.loads(r_crash.stdout)["status"] == "error", r_crash.stdout
        persisted_crash = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["integrations"]
        assert persisted_crash["status"] == "error" and persisted_crash["reason"] == "unhandled_exception", persisted_crash
        assert persisted_crash["state"]["items"]["zotero"]["reason"] == "zotero_profile_missing", persisted_crash


def test_r2_user_services_recovery_unmanaged_instances_and_rc_checks() -> None:
    """R2 fixes: scoped Alma recovery clears disk state; unmanaged tunnel/vpn kept; wg/vpn off & is-active checked; non-target malformed config ignored."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-r2-usvc-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        sc_mode = home / "sc.mode"
        sc_mode.write_text("ok", encoding="utf-8")
        sc_log = home / "sc.log"
        df_mode = home / "df.mode"
        df_mode.write_text("ok", encoding="utf-8")
        (stub_bin / "systemctl").write_text(
            "#!/bin/sh\n"
            f'mode=$(cat "{sc_mode}")\n'
            f'printf "%s\\n" "$*" >> "{sc_log}"\n'
            'if [ "$2" = "show-environment" ]; then exit 0; fi\n'
            'if [ "$2" = "list-units" ]; then\n'
            '  echo "ssh-tunnel@custom.service loaded active running Custom"\n'
            '  echo "vpn@custom.service loaded active running CustomVPN"\n'
            '  echo "vpn@managed.service loaded active running ManagedVPN"\n'
            '  echo "wg.service loaded active running WG"\n'
            "  exit 0\n"
            "fi\n"
            'if [ "$2" = "is-active" ]; then\n'
            '  if [ "$mode" = "is-active-err" ]; then echo "dbus error" >&2; exit 1; fi\n'
            "  exit 3\n"
            "fi\n"
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)
        (stub_bin / "dotfiles").write_text(
            "#!/bin/sh\n"
            f'mode=$(cat "{df_mode}")\n'
            'if [ "$1" = "--version" ]; then echo "dotfiles 0.18.0"; exit 0; fi\n'
            'if [ "$mode" = "off-fail" ] && [ "$3" = "off" ]; then echo "teardown failed" >&2; exit 1; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "dotfiles").chmod(0o755)

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True)
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # 1. Alma starts deferred (alma_binary_missing), then scoped `--trigger fetch` with binary installed
        #    clears Alma deferred -> ok on disk even while config has malformed non-target vpns=1!
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "wg": False,
                    "alma": True,
                    "alma_always_on": True,
                    "tunnels": [],
                    "vpns": [],
                    "digests": {"alma_unit": "a1", "alma_sandbox": "s1", "alma_policy": "p1"},
                }
            ),
            encoding="utf-8",
        )
        r_def = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r_def["status"] == "deferred" and r_def["domains"]["user-services"]["reason"] == "alma_binary_missing", r_def

        # Install alma binary AND inject malformed non-target vpns=1 + tunnels=1.
        alma_bin = home / ".local/opt/dotfiles/alma-server/v1/bin/alma-server"
        alma_bin.parent.mkdir(parents=True)
        alma_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        alma_bin.chmod(0o755)
        (home / ".local/opt/dotfiles/alma-server/current").symlink_to("v1")
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "wg": False,
                    "alma": True,
                    "alma_always_on": True,
                    "tunnels": 1,
                    "vpns": 1,
                    "digests": {"alma_unit": "a1", "alma_sandbox": "s1", "alma_policy": "p1"},
                }
            ),
            encoding="utf-8",
        )
        r_rec = json.loads(
            run_rec(["--trigger", "fetch", "--tool", "alma-server", "--config", str(cfg), "--json"], env=env).stdout
        )
        assert r_rec["status"] == "ok", r_rec
        persisted = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]
        assert persisted["status"] == "ok", persisted

        # 2. systemctl is-active returning 1 (bus error) fails closed with error instead of assuming inactive.
        sc_mode.write_text("is-active-err", encoding="utf-8")
        r_ia = run_rec(["--trigger", "fetch", "--tool", "alma-server", "--config", str(cfg), "--json"], env=env, check=False)
        assert json.loads(r_ia.stdout)["status"] == "error", r_ia.stdout
        assert json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["status"] == "error"

        # Recovering Alma again via scoped fetch clears that Alma error back to ok on disk!
        sc_mode.write_text("ok", encoding="utf-8")
        r_rec2 = json.loads(
            run_rec(["--trigger", "fetch", "--tool", "alma-server", "--config", str(cfg), "--json"], env=env).stdout
        )
        assert r_rec2["status"] == "ok", r_rec2
        assert json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["status"] == "ok"

        # 3. Unmanaged ssh-tunnel@custom.service and vpn@custom.service are NEVER stopped or unlinked;
        #    and failing `wg off` / `vpn off` preserves unit files and returns error.
        unit_dir = home / ".config/systemd/user"
        wants_dir = unit_dir / "default.target.wants"
        wants_dir.mkdir(parents=True, exist_ok=True)
        custom_t_want = wants_dir / "ssh-tunnel@custom.service"
        custom_t_want.symlink_to("../ssh-tunnel@.service")
        custom_v_want = wants_dir / "vpn@custom.service"
        custom_v_want.symlink_to("../vpn@.service")
        wg_unit = unit_dir / "wg.service"
        wg_unit.write_text("[Unit]\nDescription=WG\n", encoding="utf-8")
        vpn_unit = unit_dir / "vpn@.service"
        vpn_unit.write_text("[Unit]\nDescription=VPN\n", encoding="utf-8")

        state_file.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "domains": {
                        "user-services": {
                            "status": "ok",
                            "summary": "up to date",
                            "state": {
                                "tunnels": ["managed_t"],
                                "vpns": ["managed"],
                                "wg": True,
                                "alma": False,
                                "digests": {},
                                "items": {},
                            },
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "tunnels": [],
                    "vpns": [],
                    "wg": False,
                    "alma": False,
                }
            ),
            encoding="utf-8",
        )
        df_mode.write_text("off-fail", encoding="utf-8")
        sc_log.write_text("", encoding="utf-8")
        r_off_fail = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_off_fail.returncode == 1, r_off_fail
        p_off = json.loads(r_off_fail.stdout)
        assert p_off["status"] == "error", p_off
        assert wg_unit.is_file(), "wg off failure must preserve wg.service"
        assert vpn_unit.is_file(), "vpn off failure must preserve vpn@.service"
        assert custom_t_want.is_symlink(), "unmanaged ssh-tunnel@custom.service must never be unlinked"
        assert custom_v_want.is_symlink(), "unmanaged vpn@custom.service must never be unlinked"
        sc_lines = sc_log.read_text(encoding="utf-8")
        assert "stop ssh-tunnel@custom.service" not in sc_lines, sc_lines
        assert "stop vpn@custom.service" not in sc_lines, sc_lines


def test_r2_pixi_self_heals_despite_broken_path_mise() -> None:
    """R2 P0-5: a broken `mise` on PATH does not prevent Pixi from self-healing missing pixi_home/bin/mise."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-r2-pixi-") as tmp:
        home = Path(tmp)
        pixi = home / ".pixi"
        (pixi / "bin").mkdir(parents=True)
        (pixi / "manifests").mkdir()
        (pixi / "manifests/pixi-global.toml").write_text("[envs.mise]\n", encoding="utf-8")
        (home / ".local/share/mise/shims").mkdir(parents=True)

        bad_path = home / "bad-path"
        bad_path.mkdir()
        (bad_path / "mise").write_text("#!/bin/sh\necho broken-path-mise >&2\nexit 1\n", encoding="utf-8")
        (bad_path / "mise").chmod(0o755)

        calls_log = home / "calls.log"
        good_mise = home / "good-mise"
        good_mise.write_text(
            "#!/bin/sh\n"
            f'echo "good-mise $*" >> "{calls_log}"\n'
            'if [ "$1" = "reshim" ]; then printf "#!/bin/sh\\nexit 0\\n" > "$HOME/.local/share/mise/shims/rg"; chmod +x "$HOME/.local/share/mise/shims/rg"; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        good_mise.chmod(0o755)

        (pixi / "bin/pixi").write_text(
            "#!/bin/sh\n"
            f'echo "pixi $*" >> "{calls_log}"\n'
            f'cp "{good_mise}" "$HOME/.pixi/bin/mise"\n'
            'chmod +x "$HOME/.pixi/bin/mise"\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (pixi / "bin/pixi").chmod(0o755)

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "selection": {"packages": ["mise"], "mise": ["ripgrep"], "downloads": []},
                    "mise_bins": {"ripgrep": "rg"},
                    "digests": {"pixi_global": "p1", "mise_config": "m1"},
                }
            ),
            encoding="utf-8",
        )
        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True)
        state_file.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "domains": {
                        "toolchain": {
                            "status": "ok",
                            "summary": "up to date",
                            "state": {
                                "digests": {"pixi_global": "p1", "mise_config": "m1"},
                                "items": {
                                    "pixi": {"ok": True, "digest": "p1"},
                                    "mise": {"ok": True, "digest": "m1"},
                                },
                            },
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{pixi}/bin:{bad_path}:/usr/bin:/bin",
        }
        r = json.loads(run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env).stdout)
        assert r["status"] == "ok", r
        assert (pixi / "bin/mise").is_file(), "pixi must self-heal pixi_home/bin/mise despite broken PATH mise"
        calls = calls_log.read_text(encoding="utf-8").splitlines()
        assert calls[0] == "pixi global sync", calls
        assert any(c.startswith("good-mise ") for c in calls), calls


def test_r3_pixi_migration_guard_and_partial_user_service_state() -> None:
    """R3 regressions: bootstrap pixi never drops migrated tools; partial service errors preserve succeeded ownership and prior unrelated errors."""
    # 1. Missing pixi/bin/mise must still block `pixi global sync` if a migrated tool (codespell) has no mise shim.
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-r3-pixi-") as tmp:
        home = Path(tmp)
        pixi = home / ".pixi"
        (pixi / "bin").mkdir(parents=True)
        (pixi / "envs/codespell").mkdir(parents=True)
        (pixi / "manifests").mkdir()
        (pixi / "manifests/pixi-global.toml").write_text("[envs.mise]\n", encoding="utf-8")
        (home / ".local/share/mise/shims").mkdir(parents=True)

        pixi_called = home / "pixi-called"
        (pixi / "bin/pixi").write_text(
            f'#!/bin/sh\ntouch "{pixi_called}"\nrm -rf "$HOME/.pixi/envs/codespell"\nexit 0\n',
            encoding="utf-8",
        )
        (pixi / "bin/pixi").chmod(0o755)
        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "selection": {"packages": ["mise"], "mise": ["codespell"], "downloads": []},
                    "mise_bins": {"codespell": "codespell"},
                    "digests": {"pixi_global": "p1", "mise_config": "m1"},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{pixi}/bin:/usr/bin:/bin",
        }
        r = run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env, check=False)
        assert r.returncode == 1, r
        assert not pixi_called.exists(), "pixi global sync must not run while migrated codespell lacks a mise shim"
        assert (pixi / "envs/codespell").is_dir()

    # 2. Partial user-services failure preserves succeeded tunnel ownership AND early Alma probe error preserves prior WG error.
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-r3-svc-") as tmp:
        home = Path(tmp)
        unit_dir = home / ".config/systemd/user"
        wants_dir = unit_dir / "default.target.wants"
        wants_dir.mkdir(parents=True)
        (unit_dir / "ssh-tunnel@.service").write_text("[Unit]\n", encoding="utf-8")
        (unit_dir / "wg.service").write_text("[Unit]\n", encoding="utf-8")
        (unit_dir / "alma-server.service").write_text("[Unit]\n", encoding="utf-8")
        wg_topo = home / ".config/dotfiles/wireguard/topology.toml"
        wg_topo.parent.mkdir(parents=True)
        wg_topo.write_text('hub = "hub"\n', encoding="utf-8")
        ssh_cfg_r3 = home / ".ssh/config"
        ssh_cfg_r3.parent.mkdir(parents=True)
        ssh_cfg_r3.write_text("Host tunnel-dev\n  HostName 127.0.0.1\n", encoding="utf-8")
        alma_dir = home / ".local/opt/dotfiles/alma-server/v1/bin"
        alma_dir.mkdir(parents=True)
        (alma_dir / "alma-server").write_text("#!/bin/sh\n", encoding="utf-8")
        (alma_dir / "alma-server").chmod(0o755)
        (home / ".local/opt/dotfiles/alma-server/current").symlink_to("v1")

        sc_mode = home / "sc.mode"
        sc_mode.write_text("wg-restart-fail", encoding="utf-8")
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        (stub_bin / "systemctl").write_text(
            "#!/bin/sh\n"
            f'mode=$(cat "{sc_mode}")\n'
            'if [ "$2" = "show-environment" ]; then exit 0; fi\n'
            'if [ "$2" = "list-units" ]; then\n'
            '  echo "ssh-tunnel@dev.service loaded active running"\n'
            '  echo "wg.service loaded active running"\n'
            '  exit 0\n'
            'fi\n'
            'if [ "$2" = "is-active" ]; then\n'
            '  if [ "$mode" = "alma-probe-fail" ] && [ "$4" = "alma-server.service" ]; then echo "bus err" >&2; exit 1; fi\n'
            '  if [ "$4" = "wg.service" ]; then exit 0; fi\n'
            '  exit 3\n'
            'fi\n'
            'if [ "$2" = "restart" ] && [ "$mode" = "wg-restart-fail" ]; then\n'
            '  for a in "$@"; do if [ "$a" = "wg.service" ]; then echo "wg fail" >&2; exit 1; fi; done\n'
            'fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "tunnels": ["dev"],
                    "vpns": [],
                    "wg": True,
                    "alma": False,
                    "digests": {"tunnel_unit": "t1", "wg_unit": "w1"},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }
        # Step A: tunnel dev succeeds while wg restart fails -> tunnel ownership must be persisted.
        r_a = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_a.returncode == 1, r_a
        state_a = json.loads((home / ".local/state/dotfiles/reconcile-state.json").read_text(encoding="utf-8"))
        usvc_a = state_a["domains"]["user-services"]
        assert usvc_a["state"]["tunnels"] == ["dev"], usvc_a
        assert usvc_a["state"]["items"]["wg"]["status"] == "error", usvc_a

        # Step B: full sync with Alma enabled where Alma is-active probe fails early must NOT erase prior WG error!
        sc_mode.write_text("alma-probe-fail", encoding="utf-8")
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "tunnels": [],
                    "vpns": [],
                    "wg": True,
                    "alma": True,
                    "alma_always_on": True,
                    "digests": {"wg_unit": "w1", "alma_unit": "a1"},
                }
            ),
            encoding="utf-8",
        )
        r_b = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env, check=False)
        assert r_b.returncode == 1, r_b
        state_b = json.loads((home / ".local/state/dotfiles/reconcile-state.json").read_text(encoding="utf-8"))
        assert state_b["domains"]["user-services"]["state"]["items"]["wg"]["status"] == "error", state_b

        # Step C: Alma-only recovery succeeds, but persisted user-services must STILL reflect unresolved WG error!
        sc_mode.write_text("ok", encoding="utf-8")
        r_c = json.loads(run_rec(["--trigger", "fetch", "--config", str(cfg), "--json"], env=env).stdout)
        assert r_c["status"] == "ok", r_c
        state_c = json.loads((home / ".local/state/dotfiles/reconcile-state.json").read_text(encoding="utf-8"))
        assert state_c["domains"]["user-services"]["status"] == "error", state_c
        assert state_c["domains"]["user-services"]["state"]["items"]["wg"]["status"] == "error", state_c


def test_user_services_wg_deployed_target_digests() -> None:
    """Keyless Pass 1 records absent WG topology as deferred and converges cleanly once deployed."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-wg-digest-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        sc_log = home / "systemctl.log"
        df_log = home / "dotfiles.log"
        (stub_bin / "systemctl").write_text(
            "#!/bin/sh\n"
            f'printf "%s\\n" "$*" >> "{sc_log}"\n'
            'if [ "$2" = "show-environment" ]; then exit 0; fi\n'
            'if [ "$2" = "list-units" ]; then echo "wg.service loaded active running WG"; exit 0; fi\n'
            'if [ "$2" = "is-active" ] && [ "$4" = "wg.service" ]; then exit 0; fi\n'
            'if [ "$2" = "is-active" ]; then exit 3; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)
        (stub_bin / "dotfiles").write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "--version" ]; then echo "dotfiles 0.18.0"; exit 0; fi\n'
            f'printf "%s\\n" "$*" >> "{df_log}"\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "dotfiles").chmod(0o755)

        dropin = home / ".ssh/config.d/10-dotfiles-wg.conf"
        dropin.parent.mkdir(parents=True)
        dropin.write_text("# dropin\n", encoding="utf-8")

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core", "secrets"],
                    "wg": True,
                    "alma": False,
                    "tunnels": [],
                    "vpns": [],
                    "digests": {
                        "wg_unit": "wgu-1",
                        "wg_topology": "ciphertext-digest-constant",
                        "ssh_config": "ssh-ciphertext-constant",
                    },
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }
        state_file = home / ".local/state/dotfiles/reconcile-state.json"

        # Pass 1: keyless (topology.toml & .ssh/config absent) -> deferred/wg_topology_missing, no restart/refresh.
        r1 = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r1["status"] == "deferred", r1
        dom1 = r1["domains"]["user-services"]
        assert dom1["reason"] == "wg_topology_missing", dom1
        assert dom1["retry_hint"] == "Unlock secrets and run `dotfiles sync`", dom1
        assert not (sc_log.exists() and "restart" in sc_log.read_text(encoding="utf-8")), sc_log.read_text(encoding="utf-8") if sc_log.exists() else ""
        assert not df_log.exists(), df_log.read_text(encoding="utf-8")
        st1 = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["state"]
        assert st1["digests"]["wg-topology"] == "absent", st1
        assert st1["digests"]["wg-ssh-config"] == "absent", st1
        assert st1["items"]["wg"]["reason"] == "wg_topology_missing", st1

        # Pass 1b: symlinked topology.toml is ignored as "absent" (fail-closed).
        outside_topo = home / "outside.toml"
        outside_topo.write_text('hub = "outside"\n', encoding="utf-8")
        topo_path = home / ".config/dotfiles/wireguard/topology.toml"
        topo_path.parent.mkdir(parents=True)
        topo_path.symlink_to(outside_topo)
        r1b = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r1b["status"] == "deferred" and r1b["domains"]["user-services"]["reason"] == "wg_topology_missing", r1b
        assert r1b["domains"]["user-services"]["state"]["digests"]["wg-topology"] == "absent", r1b
        topo_path.unlink()

        # Pass 2: unlock deploys plaintext topology.toml & .ssh/config (reconcile.json unchanged!) -> converges!
        topo_path.write_text('hub = "peer-a"\n', encoding="utf-8")
        ssh_cfg = home / ".ssh/config"
        ssh_cfg.write_text("Host peer-a\n  HostName 10.0.0.1\n", encoding="utf-8")
        topo_sha = hashlib.sha256(topo_path.read_bytes()).hexdigest()
        ssh_sha1 = hashlib.sha256(ssh_cfg.read_bytes()).hexdigest()
        sc_log.write_text("", encoding="utf-8")
        r2 = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r2["status"] == "ok", r2
        assert any("restart --no-block wg.service" in line for line in sc_log.read_text(encoding="utf-8").splitlines()), sc_log.read_text(encoding="utf-8")
        st2 = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]
        assert st2["status"] == "ok", st2
        assert st2["state"]["digests"]["wg-topology"] == topo_sha, st2
        assert st2["state"]["digests"]["wg-ssh-config"] == ssh_sha1, st2
        assert st2["state"]["items"]["wg"]["status"] == "ok", st2

        # Pass 3: plaintext .ssh/config changes while topology.toml stays unchanged -> refreshes drop-in only.
        ssh_cfg.write_text("Host peer-a\n  HostName 10.0.0.2\n", encoding="utf-8")
        ssh_sha2 = hashlib.sha256(ssh_cfg.read_bytes()).hexdigest()
        sc_log.write_text("", encoding="utf-8")
        df_log.write_text("", encoding="utf-8")
        r3 = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r3["status"] == "ok", r3
        assert not any("restart" in line for line in sc_log.read_text(encoding="utf-8").splitlines()), sc_log.read_text(encoding="utf-8")
        assert df_log.read_text(encoding="utf-8").splitlines() == ["network wg refresh-ssh"]
        st3 = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["state"]
        assert st3["digests"]["wg-ssh-config"] == ssh_sha2, st3

        # Pass 4: unchanged files -> clean idempotent no-op.
        sc_log.write_text("", encoding="utf-8")
        df_log.write_text("", encoding="utf-8")
        r4 = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r4["status"] == "ok" and r4["actions"] == [], r4
        assert not any("restart" in line for line in sc_log.read_text(encoding="utf-8").splitlines())
        assert df_log.read_text(encoding="utf-8").strip() == ""


def test_first_boot_scenarios() -> None:
    """Acceptance matrix: fresh vault without rbw, locked->unlock convergence, shared host, rootless host."""
    # Scenario 1: Fresh vault host without rbw -> secrets deferred/rbw_missing with unlock hint, mise installs rbw & ordinary domains succeed.
    with tempfile.TemporaryDirectory(prefix="dotfiles-fb-norbw-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        (stub_bin / "mise").write_text(
            '#!/bin/sh\n'
            'if [ "$1" = "install" ]; then\n'
            '  mkdir -p "$HOME/.local/share/mise/shims"\n'
            '  printf "#!/bin/sh\\nexit 0\\n" > "$HOME/.local/share/mise/shims/rg"\n'
            '  printf "#!/bin/sh\\nexit 1\\n" > "$HOME/.local/share/mise/shims/rbw"\n'
            '  chmod +x "$HOME/.local/share/mise/shims/rg" "$HOME/.local/share/mise/shims/rbw"\n'
            "fi\nexit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "mise").chmod(0o755)
        (home / ".agents/skills/demo").mkdir(parents=True)
        (home / ".agents/skills/demo/SKILL.md").write_text("---\nname: demo\ndescription: demo\n---\n", encoding="utf-8")
        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "vault-fresh",
                    "bundles": ["core", "secrets", "vault", "dev"],
                    "sudo": False,
                    "manage_system": False,
                    "secrets": {
                        "ageRecipient": "age1testrecipient",
                        "ageIdentity": ".config/chezmoi/key.txt",
                        "bitwardenItem": "chezmoi age identity",
                    },
                    "selection": {"packages": [], "mise": ["ripgrep", "rbw"], "downloads": []},
                    "mise_bins": {"ripgrep": "rg", "rbw": "rbw"},
                    "digests": {"mise_config": "m1"},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }
        r1 = run_rec(["--trigger", "sync", "--config", str(cfg), "--json"], env=env)
        assert r1.returncode == 0, r1
        p1 = json.loads(r1.stdout)
        assert p1["status"] == "deferred", p1
        assert p1["domains"]["secrets"]["status"] == "deferred", p1
        assert p1["domains"]["secrets"]["reason"] == "rbw_missing", p1
        assert "rbw unlock && dotfiles sync" in p1["domains"]["secrets"]["retry_hint"], p1
        assert (home / ".local/share/mise/shims/rbw").is_file(), "toolchain must install rbw on fresh vault host"
        assert p1["domains"]["toolchain"]["status"] == "ok", p1
        assert p1["domains"]["skills"]["status"] == "ok", p1
        assert p1["domains"]["integrations"]["status"] == "ok", p1

    # Scenario 2: Locked vault host -> unlock -> second run converges without re-running unchanged toolchain/system.
    with tempfile.TemporaryDirectory(prefix="dotfiles-fb-unlock-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        tc_log = home / "tc.log"
        sudo_log = home / "sudo.log"
        rbw_state = home / "rbw.state"
        rbw_state.write_text("locked", encoding="utf-8")

        src_root = home / "source"
        sys_file = src_root / "system/core/etc/sysctl.d/90-test.conf"
        sys_file.parent.mkdir(parents=True)
        sys_file.write_text("net.ipv4.ip_forward=0\n", encoding="utf-8")
        fake_root = home / "fake-root"
        fake_root.mkdir()
        manifest = home / "managed-system-files"

        (stub_bin / "rbw").write_text(
            "#!/bin/sh\n"
            f'state=$(cat "{rbw_state}")\n'
            'if [ "$1" = "unlocked" ]; then [ "$state" = "unlocked" ] && exit 0 || exit 1; fi\n'
            'if [ "$1" = "get" ] && [ "$state" = "unlocked" ]; then printf "AGE-SECRET-KEY-1UNLOCKED\\n"; exit 0; fi\n'
            "exit 1\n",
            encoding="utf-8",
        )
        (stub_bin / "rbw").chmod(0o755)
        (stub_bin / "age-keygen").write_text("#!/bin/sh\necho age1matchedrecipient\nexit 0\n", encoding="utf-8")
        (stub_bin / "age-keygen").chmod(0o755)
        (stub_bin / "mise").write_text(
            "#!/bin/sh\n"
            f'echo "mise $*" >> "{tc_log}"\n'
            'if [ "$1" = "install" ]; then\n'
            '  mkdir -p "$HOME/.local/share/mise/shims"\n'
            '  printf "#!/bin/sh\\nexit 0\\n" > "$HOME/.local/share/mise/shims/rg"\n'
            '  chmod +x "$HOME/.local/share/mise/shims/rg"\n'
            "fi\nexit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "mise").chmod(0o755)
        (stub_bin / "systemctl").write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "--user" ] && [ "$2" = "show-environment" ]; then exit 0; fi\n'
            'if [ "$1" = "--user" ] && [ "$2" = "list-units" ]; then exit 0; fi\n'
            'if [ "$1" = "--user" ] && [ "$2" = "is-active" ]; then exit 3; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)
        (stub_bin / "sudo").write_text(
            "#!/usr/bin/env python3\n"
            "import os, shutil, sys, tempfile\n"
            "from pathlib import Path\n"
            f"root = Path({str(fake_root)!r})\n"
            f"log = Path({str(sudo_log)!r})\n"
            "args = sys.argv[1:]\n"
            "if args and args[0] == '-n': args = args[1:]\n"
            "if args == ['true']: sys.exit(0)\n"
            "with log.open('a', encoding='utf-8') as fh: fh.write(' '.join(args) + '\\n')\n"
            "def map_p(p):\n"
            "    if p.startswith('/etc/'): return root / p.lstrip('/')\n"
            "    return Path(p)\n"
            "if args[0] == 'install':\n"
            "    if '-d' in args:\n"
            "        map_p(args[-1]).mkdir(parents=True, exist_ok=True)\n"
            "        sys.exit(0)\n"
            "    mode = int(args[args.index('-m') + 1], 8)\n"
            "    src, dst = Path(args[-2]), map_p(args[-1])\n"
            "    dst.parent.mkdir(parents=True, exist_ok=True)\n"
            "    shutil.copyfile(src, dst)\n"
            "    os.chmod(dst, mode)\n"
            "    sys.exit(0)\n"
            "if args[0] == 'mktemp':\n"
            "    p = Path(args[1]).parent\n"
            "    p.mkdir(parents=True, exist_ok=True)\n"
            "    fd, name = tempfile.mkstemp(dir=str(p), prefix='.manifest.')\n"
            "    os.close(fd)\n"
            "    print(name)\n"
            "    sys.exit(0)\n"
            "if args[0] == 'mv':\n"
            "    os.replace(args[-2], args[-1])\n"
            "    sys.exit(0)\n"
            "sys.exit(0)\n",
            encoding="utf-8",
        )
        (stub_bin / "sudo").chmod(0o755)

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "vault-host",
                    "bundles": ["core", "secrets", "vault"],
                    "sudo": True,
                    "manage_system": True,
                    "wg": True,
                    "source_dir": str(src_root),
                    "system_policy": {
                        "manifest_path": str(manifest),
                        "allowed_prune_prefixes": ["/etc/sysctl.d/"],
                        "test_root_prefix": str(fake_root),
                    },
                    "secrets": {
                        "ageRecipient": "age1matchedrecipient",
                        "ageIdentity": ".config/chezmoi/key.txt",
                        "bitwardenItem": "chezmoi age identity",
                    },
                    "selection": {"packages": [], "mise": ["ripgrep"], "downloads": []},
                    "mise_bins": {"ripgrep": "rg"},
                    "digests": {"mise_config": "m1", "wg_unit": "w1"},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # Pass 1 (locked vault): secrets & WG defer; system & toolchain converge cleanly.
        r_lock = json.loads(run_rec(["--trigger", "sync", "--config", str(cfg), "--json"], env=env).stdout)
        assert r_lock["status"] == "deferred", r_lock
        assert r_lock["domains"]["secrets"]["reason"] == "vault_locked", r_lock
        assert r_lock["domains"]["user-services"]["reason"] == "wg_topology_missing", r_lock
        assert r_lock["domains"]["system"]["status"] == "ok", r_lock
        assert r_lock["domains"]["toolchain"]["status"] == "ok", r_lock
        assert (fake_root / "etc/sysctl.d/90-test.conf").is_file()
        assert tc_log.read_text(encoding="utf-8").strip() != ""
        assert sudo_log.read_text(encoding="utf-8").strip() != ""

        # Unlock vault and deploy encrypted topology.toml; clear call logs.
        rbw_state.write_text("unlocked", encoding="utf-8")
        topo = home / ".config/dotfiles/wireguard/topology.toml"
        topo.parent.mkdir(parents=True)
        topo.write_text('hub = "peer"\n', encoding="utf-8")
        tc_log.write_text("", encoding="utf-8")
        sudo_log.write_text("", encoding="utf-8")

        # Pass 2 (unlocked): secrets & WG converge; unchanged toolchain & system do ZERO work.
        r_unlock = json.loads(run_rec(["--trigger", "sync", "--config", str(cfg), "--json"], env=env).stdout)
        assert r_unlock["status"] == "ok", r_unlock
        assert r_unlock["domains"]["secrets"]["status"] == "ok", r_unlock
        assert (home / ".config/chezmoi/key.txt").is_file()
        assert (home / ".config/chezmoi/key.txt").stat().st_mode & 0o777 == 0o600
        assert r_unlock["domains"]["user-services"]["status"] == "ok", r_unlock
        assert r_unlock["domains"]["system"]["status"] == "ok", r_unlock
        assert r_unlock["domains"]["toolchain"]["status"] == "ok", r_unlock
        assert tc_log.read_text(encoding="utf-8").strip() == "", tc_log.read_text(encoding="utf-8")
        assert sudo_log.read_text(encoding="utf-8").strip() == "", sudo_log.read_text(encoding="utf-8")

    # Scenario 3: Shared host (secrets without vault) -> deferred/no_vault_bundle, NEVER invokes rbw.
    with tempfile.TemporaryDirectory(prefix="dotfiles-fb-shared-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        rbw_called = home / "rbw-called"
        (stub_bin / "rbw").write_text(f'#!/bin/sh\ntouch "{rbw_called}"\nexit 1\n', encoding="utf-8")
        (stub_bin / "rbw").chmod(0o755)
        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "shared-node",
                    "bundles": ["core", "secrets", "dev"],
                    "sudo": False,
                    "manage_system": False,
                    "secrets": {
                        "ageRecipient": "age1testrecipient",
                        "ageIdentity": ".config/chezmoi/key.txt",
                        "bitwardenItem": "chezmoi age identity",
                    },
                    "selection": {"packages": [], "mise": [], "downloads": []},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }
        r_shared = run_rec(["--trigger", "sync", "--config", str(cfg), "--json"], env=env)
        assert r_shared.returncode == 0, r_shared
        p_shared = json.loads(r_shared.stdout)
        assert p_shared["domains"]["secrets"]["status"] == "deferred", p_shared
        assert p_shared["domains"]["secrets"]["reason"] == "no_vault_bundle", p_shared
        assert not rbw_called.exists(), "shared host without vault bundle must never invoke rbw"
        assert p_shared["domains"]["toolchain"]["status"] == "ok", p_shared
        assert p_shared["domains"]["skills"]["status"] == "ok", p_shared
        assert p_shared["domains"]["integrations"]["status"] == "ok", p_shared

    # Scenario 4: Rootless host (sudo=false, no desktop, no systemd bus) -> system skipped/rootless_host, no sudo.
    with tempfile.TemporaryDirectory(prefix="dotfiles-fb-rootless-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        sudo_called = home / "sudo-called"
        (stub_bin / "sudo").write_text(f'#!/bin/sh\ntouch "{sudo_called}"\nexit 1\n', encoding="utf-8")
        (stub_bin / "sudo").chmod(0o755)
        (stub_bin / "systemctl").write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
        (stub_bin / "systemctl").chmod(0o755)
        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "rootless-node",
                    "bundles": ["core"],
                    "sudo": False,
                    "manage_system": False,
                    "wg": False,
                    "alma": False,
                    "tunnels": [],
                    "vpns": [],
                    "selection": {"packages": [], "mise": [], "downloads": []},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }
        r_rl = run_rec(["--trigger", "sync", "--config", str(cfg), "--json"], env=env)
        assert r_rl.returncode == 0, r_rl
        p_rl = json.loads(r_rl.stdout)
        assert p_rl["status"] == "ok", p_rl
        assert p_rl["domains"]["system"]["status"] == "skipped", p_rl
        assert p_rl["domains"]["system"]["reason"] == "rootless_host", p_rl
        assert not sudo_called.exists(), "rootless host must never invoke sudo"
        assert p_rl["domains"]["toolchain"]["status"] == "ok", p_rl
        assert p_rl["domains"]["skills"]["status"] == "ok", p_rl
        assert p_rl["domains"]["integrations"]["status"] == "ok", p_rl
        assert p_rl["domains"]["user-services"]["status"] == "ok", p_rl


def test_node_lock_hardening() -> None:
    """Verify node_lock enforces 0700 dir, 0600 regular file, and refuses symlinks/non-regular nodes."""
    libexec = str(ROOT / "dot_local/libexec/dotfiles")
    sys.path.insert(0, libexec)
    try:
        from reconcile.common import node_lock
    finally:
        if libexec in sys.path:
            sys.path.remove(libexec)

    uid = os.getuid()
    with tempfile.TemporaryDirectory(prefix="dotfiles-lock-hard-") as tmp:
        base = Path(tmp)

        # 1. Normal acquire creates 0700 dir + 0600 file and blocks concurrent non-blocking contender.
        b_ok = base / "ok"
        b_ok.mkdir()
        with node_lock({}, nonblocking=False, _tmp_base=b_ok) as acquired:
            assert acquired is True
            lock_root = b_ok / f"dotfiles-{uid}"
            lock_file = lock_root / "reconcile.lock"
            assert (lock_root.stat().st_mode & 0o777) == 0o700
            assert (lock_file.stat().st_mode & 0o777) == 0o600
            probe = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    "-c",
                    (
                        f"import sys; from pathlib import Path; sys.path.insert(0, {libexec!r}); "
                        "from reconcile.common import node_lock\n"
                        f"with node_lock({{}}, nonblocking=True, _tmp_base=Path({str(b_ok)!r})) as acq:\n"
                        "    raise SystemExit(0 if acq is False else 2)\n"
                    ),
                ],
                check=False,
            )
            assert probe.returncode == 0, "concurrent nonblocking contender should see acquired=False"

        # 2. Loose 0755 lock_root is tightened back to 0700.
        os.chmod(b_ok / f"dotfiles-{uid}", 0o755)
        with node_lock({}, nonblocking=True, _tmp_base=b_ok) as acquired2:
            assert acquired2 is True
            assert ((b_ok / f"dotfiles-{uid}").stat().st_mode & 0o777) == 0o700

        # 3. Symlinked lock_root is refused.
        b_symdir = base / "symdir"
        b_symdir.mkdir()
        real_dir = b_symdir / "real"
        real_dir.mkdir()
        (b_symdir / f"dotfiles-{uid}").symlink_to(real_dir)
        try:
            with node_lock({}, nonblocking=True, _tmp_base=b_symdir):
                raise AssertionError("symlinked lock_root should have raised OSError")
        except OSError:
            pass
        assert not (real_dir / "reconcile.lock").exists()

        # 4. Regular file at lock_root is refused.
        b_filedir = base / "filedir"
        b_filedir.mkdir()
        (b_filedir / f"dotfiles-{uid}").write_text("not a dir\n", encoding="utf-8")
        try:
            with node_lock({}, nonblocking=True, _tmp_base=b_filedir):
                raise AssertionError("non-directory lock_root should have raised OSError")
        except OSError:
            pass

        # 5. Symlinked reconcile.lock is refused without modifying sentinel target.
        b_symfile = base / "symfile"
        (b_symfile / f"dotfiles-{uid}").mkdir(parents=True, mode=0o700)
        sentinel = b_symfile / "sentinel.txt"
        sentinel.write_text("KEEP-ME\n", encoding="utf-8")
        (b_symfile / f"dotfiles-{uid}/reconcile.lock").symlink_to(sentinel)
        try:
            with node_lock({}, nonblocking=True, _tmp_base=b_symfile):
                raise AssertionError("symlinked reconcile.lock should have raised OSError")
        except OSError:
            pass
        assert sentinel.read_text(encoding="utf-8") == "KEEP-ME\n"

        # 6. Non-regular FIFO at reconcile.lock is refused immediately.
        b_fifo = base / "fifo"
        (b_fifo / f"dotfiles-{uid}").mkdir(parents=True, mode=0o700)
        os.mkfifo(b_fifo / f"dotfiles-{uid}/reconcile.lock")
        try:
            with node_lock({}, nonblocking=True, _tmp_base=b_fifo):
                raise AssertionError("FIFO reconcile.lock should have raised OSError")
        except OSError:
            pass

        # 7. Hardlinked reconcile.lock (st_nlink > 1) is refused WITHOUT modifying original file permissions.
        b_hard = base / "hardlink"
        (b_hard / f"dotfiles-{uid}").mkdir(parents=True, mode=0o700)
        orig_file = b_hard / "original.txt"
        orig_file.write_text("do-not-chmod\n", encoding="utf-8")
        os.chmod(orig_file, 0o644)
        os.link(orig_file, b_hard / f"dotfiles-{uid}/reconcile.lock")
        try:
            with node_lock({}, nonblocking=True, _tmp_base=b_hard):
                raise AssertionError("hardlinked reconcile.lock should have raised OSError")
        except OSError:
            pass
        assert (orig_file.stat().st_mode & 0o777) == 0o644, oct(orig_file.stat().st_mode)


def test_chezmoi_after_reconcile_hook_guards() -> None:
    """Verify run_onchange_after_10-reconcile.sh.tmpl short-circuit guards and flag forwarding."""
    if not shutil.which("chezmoi"):
        return
    tmpl = ROOT / ".chezmoiscripts/run_onchange_after_10-reconcile.sh.tmpl"
    rendered = subprocess.check_output(
        [
            "chezmoi",
            "--source",
            str(ROOT),
            "--no-tty",
            "--override-data",
            json.dumps({"machine": "container"}),
            "execute-template",
            "--file",
            str(tmpl),
        ],
        text=True,
    )
    with tempfile.TemporaryDirectory(prefix="dotfiles-hook-after-") as tmp:
        home = Path(tmp)
        script = home / "10-reconcile.sh"
        script.write_text(rendered, encoding="utf-8")
        script.chmod(0o755)

        subprocess.run(["bash", "-n", str(script)], check=True)
        if sc := shutil.which("shellcheck"):
            subprocess.run([sc, "--severity=warning", str(script)], check=True)

        argv_log = home / "reconcile-argv.log"
        fake_rec = home / ".local/libexec/dotfiles/dotfiles-reconcile"
        fake_rec.parent.mkdir(parents=True)
        fake_rec.write_text(
            "#!/usr/bin/env python3\n"
            "import json, sys\n"
            f"with open({str(argv_log)!r}, 'a', encoding='utf-8') as fh:\n"
            "    fh.write(json.dumps(sys.argv[1:]) + '\\n')\n",
            encoding="utf-8",
        )
        fake_rec.chmod(0o755)
        base_env = {"HOME": str(home), "PATH": os.environ["PATH"]}

        # Short-circuit on all 3 guard vars (never invokes dotfiles-reconcile).
        for guard in ("DOTFILES_SYNC_MANAGED", "DOTFILES_RECONCILE_ACTIVE", "DOTFILES_UPGRADE_BATCH"):
            res = subprocess.run(["bash", str(script)], env={**base_env, guard: "1"}, check=True)
            assert res.returncode == 0
        assert not argv_log.exists(), argv_log.read_text(encoding="utf-8")

        # Default invocation and flag forwarding.
        cases = [
            ({}, ["--from-chezmoi"]),
            ({"DOTFILES_NO_EXTERNALS": "1"}, ["--from-chezmoi", "--no-externals"]),
            ({"DOTFILES_SKIP_SYSTEM": "1"}, ["--from-chezmoi", "--no-sudo"]),
            ({"DOTFILES_SKIP_INITRAMFS": "1"}, ["--from-chezmoi", "--no-initramfs"]),
            (
                {
                    "DOTFILES_NO_EXTERNALS": "1",
                    "DOTFILES_SKIP_SYSTEM": "1",
                    "DOTFILES_SKIP_INITRAMFS": "1",
                },
                ["--from-chezmoi", "--no-externals", "--no-sudo", "--no-initramfs"],
            ),
        ]
        for extra_env, want_argv in cases:
            argv_log.unlink(missing_ok=True)
            subprocess.run(["bash", str(script)], env={**base_env, **extra_env}, check=True)
            got = json.loads(argv_log.read_text(encoding="utf-8").strip())
            assert got == want_argv, (extra_env, got, want_argv)


def test_secrets_hardening_and_sync_keyless() -> None:
    """Verify secrets.py symlink/ancestor rejection, mandatory age-keygen, sync keyless deferral, and no-clobber install."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-sec-hard-") as tmp:
        base = Path(tmp)

        def make_cfg(home: Path) -> Path:
            cfg = home / ".config/dotfiles/reconcile.json"
            cfg.parent.mkdir(parents=True, exist_ok=True)
            cfg.write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "machine": "vault-host",
                        "bundles": ["core", "secrets", "vault"],
                        "secrets": {
                            "ageRecipient": "age1expectedrecipient",
                            "ageIdentity": ".config/chezmoi/key.txt",
                            "bitwardenItem": "chezmoi age identity",
                        },
                    }
                ),
                encoding="utf-8",
            )
            return cfg

        # 1. rbw_missing hint directs user to `rbw unlock && dotfiles sync`.
        h1 = base / "no-rbw"
        h1.mkdir()
        cfg1 = make_cfg(h1)
        empty_bin = base / "empty-bin"
        empty_bin.mkdir()
        r_norbw = json.loads(
            run_rec(
                ["--domain", "secrets", "--config", str(cfg1), "--json"],
                env={"HOME": str(h1), "XDG_STATE_HOME": str(h1 / ".local/state"), "PATH": str(empty_bin)},
            ).stdout
        )
        assert r_norbw["domains"]["secrets"]["reason"] == "rbw_missing", r_norbw
        assert r_norbw["domains"]["secrets"]["retry_hint"] == "Run `rbw unlock && dotfiles sync` after mise installs rbw", r_norbw

        # 2. Symlinked parent directory (.config/chezmoi -> outside_dir) rejected fail-closed without writing outside $HOME.
        h2 = base / "sym-parent"
        h2.mkdir()
        cfg2 = make_cfg(h2)
        outside_dir = base / "outside-dir"
        outside_dir.mkdir()
        (h2 / ".config/chezmoi").symlink_to(outside_dir)
        stub2 = base / "stubs2"
        stub2.mkdir()
        (stub2 / "rbw").write_text(
            '#!/bin/sh\nif [ "$1" = unlocked ]; then exit 0; fi\n'
            'if [ "$1" = get ]; then printf "AGE-SECRET-KEY-1TEST\\n"; exit 0; fi\nexit 1\n',
            encoding="utf-8",
        )
        (stub2 / "rbw").chmod(0o755)
        (stub2 / "age-keygen").write_text("#!/bin/sh\nprintf 'age1expectedrecipient\\n'\nexit 0\n", encoding="utf-8")
        (stub2 / "age-keygen").chmod(0o755)
        r_sym_parent = run_rec(
            ["--domain", "secrets", "--config", str(cfg2), "--json"],
            env={"HOME": str(h2), "XDG_STATE_HOME": str(h2 / ".local/state"), "PATH": str(stub2)},
            check=False,
        )
        assert r_sym_parent.returncode == 1, r_sym_parent
        p_sym_parent = json.loads(r_sym_parent.stdout)
        assert p_sym_parent["domains"]["secrets"]["reason"] == "unsafe_identity_path", p_sym_parent
        assert list(outside_dir.iterdir()) == [], "must never write through symlinked parent directory"

        # 3. Symlinked key.txt target rejected fail-closed.
        h3 = base / "sym-file"
        h3.mkdir()
        cfg3 = make_cfg(h3)
        (h3 / ".config/chezmoi").mkdir(parents=True, exist_ok=True)
        outside_key = base / "outside-key.txt"
        outside_key.write_text("AGE-SECRET-KEY-1OUTSIDE\n", encoding="utf-8")
        (h3 / ".config/chezmoi/key.txt").symlink_to(outside_key)
        r_sym_file = run_rec(
            ["--domain", "secrets", "--config", str(cfg3), "--json"],
            env={"HOME": str(h3), "XDG_STATE_HOME": str(h3 / ".local/state"), "PATH": str(stub2)},
            check=False,
        )
        assert r_sym_file.returncode == 1, r_sym_file
        assert json.loads(r_sym_file.stdout)["domains"]["secrets"]["reason"] == "unsafe_identity_path"

        # 4. Missing age-keygen defers fail-closed (never installs unverified key).
        h4 = base / "no-keygen"
        h4.mkdir()
        cfg4 = make_cfg(h4)
        stub_rbw_only = base / "stubs-rbw-only"
        stub_rbw_only.mkdir()
        (stub_rbw_only / "rbw").write_text(
            '#!/bin/sh\nif [ "$1" = unlocked ]; then exit 0; fi\n'
            'if [ "$1" = get ]; then printf "AGE-SECRET-KEY-1UNVERIFIED\\n"; exit 0; fi\nexit 1\n',
            encoding="utf-8",
        )
        (stub_rbw_only / "rbw").chmod(0o755)
        r_nokg = run_rec(
            ["--domain", "secrets", "--config", str(cfg4), "--json"],
            env={"HOME": str(h4), "XDG_STATE_HOME": str(h4 / ".local/state"), "PATH": str(stub_rbw_only)},
        )
        assert r_nokg.returncode == 0, r_nokg
        p_nokg = json.loads(r_nokg.stdout)
        assert p_nokg["status"] == "deferred", p_nokg
        assert p_nokg["domains"]["secrets"]["reason"] == "age_keygen_missing", p_nokg
        assert p_nokg["domains"]["secrets"]["retry_hint"] == "Install age and run `dotfiles sync`", p_nokg
        assert not (h4 / ".config/chezmoi/key.txt").exists()

        # 5. DOTFILES_SYNC_KEYLESS=1 under --trigger sync installs key.txt (replacing 0-byte file)
        #    AND returns deferred/key_installed_apply_pending so cmd_sync never prints converged.
        h5 = base / "sync-keyless"
        h5.mkdir()
        cfg5 = make_cfg(h5)
        (h5 / ".config/chezmoi").mkdir(parents=True, exist_ok=True)
        (h5 / ".config/chezmoi/key.txt").write_bytes(b"")
        r_keyless = run_rec(
            ["--trigger", "sync", "--domain", "secrets", "--config", str(cfg5), "--json"],
            env={
                "HOME": str(h5),
                "XDG_STATE_HOME": str(h5 / ".local/state"),
                "PATH": str(stub2),
                "DOTFILES_SYNC_KEYLESS": "1",
            },
        )
        assert r_keyless.returncode == 0, r_keyless
        p_keyless = json.loads(r_keyless.stdout)
        assert p_keyless["status"] == "deferred", p_keyless
        sec5 = p_keyless["domains"]["secrets"]
        assert sec5["reason"] == "key_installed_apply_pending", sec5
        assert sec5["retry_hint"] == "Age identity installed; run `dotfiles sync` to deploy encrypted files", sec5
        k5 = h5 / ".config/chezmoi/key.txt"
        assert k5.is_file() and (k5.stat().st_mode & 0o777) == 0o600
        assert "AGE-SECRET-KEY-1TEST" in k5.read_text(encoding="utf-8")

        # 6. Concurrent key installation during verification must NOT clobber the winner's key.
        h6 = base / "noclobber"
        h6.mkdir()
        cfg6 = make_cfg(h6)
        stub_race = base / "stubs-race"
        stub_race.mkdir()
        (stub_race / "rbw").write_text(
            '#!/bin/sh\nif [ "$1" = unlocked ]; then exit 0; fi\n'
            'if [ "$1" = get ]; then printf "AGE-SECRET-KEY-1LOSER\\n"; exit 0; fi\nexit 1\n',
            encoding="utf-8",
        )
        (stub_race / "rbw").chmod(0o755)
        k6 = h6 / ".config/chezmoi/key.txt"
        (stub_race / "age-keygen").write_text(
            "#!/bin/sh\n"
            f'printf "AGE-SECRET-KEY-1CONCURRENT-WINNER\\n" > "{k6}"\n'
            f'chmod 600 "{k6}"\n'
            "printf 'age1expectedrecipient\\n'\n"
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_race / "age-keygen").chmod(0o755)
        r_race = run_rec(
            ["--domain", "secrets", "--config", str(cfg6), "--json"],
            env={"HOME": str(h6), "XDG_STATE_HOME": str(h6 / ".local/state"), "PATH": f"{stub_race}:/usr/bin:/bin"},
        )
        assert r_race.returncode == 0, r_race
        assert k6.read_text(encoding="utf-8") == "AGE-SECRET-KEY-1CONCURRENT-WINNER\n"
        leftovers6 = list((h6 / ".config/chezmoi").glob(".key.txt.*"))
        assert leftovers6 == [], f"temp key leaked after concurrent no-clobber: {leftovers6}"


def test_user_services_ssh_config_zero_byte_and_xdg_override() -> None:
    """Verify missing/0-byte .ssh/config defers tunnels without restarting, 0-byte topology defers WG, and WG ignores XDG_CONFIG_HOME."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-usvc-p06-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        sc_log = home / "systemctl.log"
        (stub_bin / "systemctl").write_text(
            "#!/bin/sh\n"
            f'printf "%s\\n" "$*" >> "{sc_log}"\n'
            'if [ "$2" = "show-environment" ]; then exit 0; fi\n'
            'if [ "$2" = "list-units" ]; then echo "ssh-tunnel@demo.service loaded active running Demo"; exit 0; fi\n'
            'if [ "$2" = "is-active" ] && [ "$4" = "wg.service" ]; then exit 0; fi\n'
            'if [ "$2" = "is-active" ]; then exit 3; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)

        custom_xdg = home / "custom-xdg"
        custom_xdg.mkdir()
        wants = custom_xdg / "systemd/user/default.target.wants"
        wants.mkdir(parents=True)
        (wants / "ssh-tunnel@demo.service").symlink_to("../ssh-tunnel@.service")

        cfg = custom_xdg / "dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core", "secrets"],
                    "tunnels": ["demo"],
                    "vpns": [],
                    "wg": True,
                    "alma": False,
                    "digests": {"tunnel_unit": "tu-1", "wg_unit": "wgu-1"},
                }
            ),
            encoding="utf-8",
        )
        # Seed running tunnel in previous state with an earlier ssh-config hash.
        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True)
        state_file.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "domains": {
                        "user-services": {
                            "status": "ok",
                            "summary": "up to date",
                            "state": {
                                "tunnels": ["demo"],
                                "vpns": [],
                                "wg": True,
                                "alma": False,
                                "digests": {"tunnel-unit": "tu-1", "ssh-config": "old-sha", "wg-unit": "wgu-1"},
                            },
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(custom_xdg),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # 1. Missing .ssh/config & missing topology.toml: defers tunnels (ssh_config_missing) and WG (wg_topology_missing)
        #    WITHOUT restarting already-running ssh-tunnel@demo.service!
        r1 = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r1["status"] == "deferred", r1
        dom1 = r1["domains"]["user-services"]
        assert dom1["reason"] == "ssh_config_missing", dom1
        assert dom1["retry_hint"] == "Unlock secrets and run `dotfiles sync`", dom1
        assert dom1["state"]["items"]["tunnels"]["reason"] == "ssh_config_missing", dom1
        assert dom1["state"]["items"]["wg"]["reason"] == "wg_topology_missing", dom1
        assert not (sc_log.exists() and "restart" in sc_log.read_text(encoding="utf-8")), sc_log.read_text(encoding="utf-8") if sc_log.exists() else ""

        # 2. 0-byte topology.toml and 0-byte .ssh/config are BOTH treated as "absent" (never converged).
        home_topo = home / ".config/dotfiles/wireguard/topology.toml"
        home_topo.parent.mkdir(parents=True)
        home_topo.write_bytes(b"")
        ssh_cfg = home / ".ssh/config"
        ssh_cfg.parent.mkdir(parents=True)
        ssh_cfg.write_bytes(b"")
        r2 = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r2["status"] == "deferred", r2
        st2 = r2["domains"]["user-services"]["state"]
        assert st2["digests"]["ssh-config"] == "absent", st2
        assert st2["digests"]["wg-topology"] == "absent", st2
        assert st2["items"]["tunnels"]["reason"] == "ssh_config_missing", st2
        assert st2["items"]["wg"]["reason"] == "wg_topology_missing", st2

        # 3. Non-empty .ssh/config + non-empty $HOME/.config/dotfiles/wireguard/topology.toml (despite XDG_CONFIG_HOME=custom_xdg)
        #    both transition from "absent" to real SHA-256 and converge cleanly!
        ssh_cfg.write_text("Host tunnel-demo\n  HostName 10.0.0.1\n", encoding="utf-8")
        home_topo.write_text('hub = "peer-hub"\n', encoding="utf-8")
        # Plant a DIFFERENT file under custom_xdg to prove XDG_CONFIG_HOME is NOT used for WG topology.
        xdg_topo = custom_xdg / "dotfiles/wireguard/topology.toml"
        xdg_topo.parent.mkdir(parents=True, exist_ok=True)
        xdg_topo.write_text('hub = "wrong-xdg"\n', encoding="utf-8")
        want_ssh_sha = hashlib.sha256(ssh_cfg.read_bytes()).hexdigest()
        want_topo_sha = hashlib.sha256(home_topo.read_bytes()).hexdigest()
        sc_log.write_text("", encoding="utf-8")
        r3 = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r3["status"] == "ok", r3
        sc_lines = sc_log.read_text(encoding="utf-8").splitlines()
        assert any("restart --no-block ssh-tunnel@demo.service" in line for line in sc_lines), sc_lines
        assert any("restart --no-block wg.service" in line for line in sc_lines), sc_lines
        st3 = r3["domains"]["user-services"]["state"]
        assert st3["digests"]["ssh-config"] == want_ssh_sha, st3
        assert st3["digests"]["wg-topology"] == want_topo_sha, st3
        assert st3["items"]["tunnels"]["status"] == "ok" and st3["items"]["wg"]["status"] == "ok", st3

        # 4. Deferred tunnels when prev_tunnels=[] must NOT claim ownership in reconcile-state.json.
        ssh_cfg.unlink()
        (home / ".local/state/dotfiles/reconcile-state.json").unlink()
        r4 = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert r4["status"] == "deferred", r4
        assert r4["domains"]["user-services"]["state"]["tunnels"] == [], r4["domains"]["user-services"]["state"]


def _make_safe_reconcile_d(home: Path) -> Path:
    cur = home
    for comp in (".local", "libexec", "dotfiles", "reconcile.d"):
        cur = cur / comp
        cur.mkdir(exist_ok=True)
        cur.chmod(0o755)
    return cur


def test_companion_boundary_and_service_transfer() -> None:
    """Cover undeclared ignore, missing deferral, same-name Transfer, unsafe paths, and config validation."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-companions-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        sc_log = home / "systemctl.log"
        df_log = home / "dotfiles.log"
        (stub_bin / "systemctl").write_text(
            f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{sc_log}"\n'
            'if [ "$1" = "--user" ] && [ "$2" = "show-environment" ]; then exit 0; fi\n'
            'if [ "$1" = "--user" ] && [ "$2" = "list-units" ]; then\n'
            '  echo "wg.service loaded active running WG"\n'
            '  echo "alma-server.service loaded active running Alma"\n'
            '  echo "ssh-tunnel@foo.service loaded active running Tunnel"\n'
            '  echo "vpn@corp.service loaded active running VPN"\n'
            '  exit 0\n'
            'fi\n'
            'if [ "$1" = "--user" ] && [ "$2" = "is-active" ]; then exit 0; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)
        (stub_bin / "dotfiles").write_text(
            f'#!/bin/sh\nif [ "$1" = "--version" ]; then echo "dotfiles 0.18.0"; exit 0; fi\n'
            f'printf "%s\\n" "$*" >> "{df_log}"\nexit 0\n',
            encoding="utf-8",
        )
        (stub_bin / "dotfiles").chmod(0o755)

        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        reconcile_d = _make_safe_reconcile_d(home)
        # 1. Undeclared executable in reconcile.d/ is strictly ignored and never executed.
        rogue_ran = home / "rogue-ran"
        rogue = reconcile_d / "rogue-companion"
        rogue.write_text(f'#!/bin/sh\ntouch "{rogue_ran}"\nexit 0\n', encoding="utf-8")
        rogue.chmod(0o755)

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "companions": [],
                }
            ),
            encoding="utf-8",
        )
        res_empty = json.loads(run_rec(["--domain", "companions", "--config", str(cfg), "--json"], env=env).stdout)
        assert res_empty == {"status": "ok", "trigger": "manual", "domains": {}, "actions": []}, res_empty
        assert not rogue_ran.exists(), "undeclared companion executable was invoked!"

        # Seed existing built-in managed services (wg, alma, tunnel foo, vpn corp) in state and on disk.
        unit_dir = home / ".config/systemd/user"
        wants_dir = unit_dir / "default.target.wants"
        wants_dir.mkdir(parents=True)
        wg_unit = unit_dir / "wg.service"
        wg_unit.write_text("[Unit]\nDescription=WG\n", encoding="utf-8")
        wg_want = wants_dir / "wg.service"
        wg_want.symlink_to("../wg.service")
        wg_dropin = home / ".ssh/config.d/10-dotfiles-wg.conf"
        wg_dropin.parent.mkdir(parents=True)
        wg_dropin.write_text("# active wg dropin\n", encoding="utf-8")
        alma_unit = unit_dir / "alma-server.service"
        alma_unit.write_text("[Unit]\nDescription=Alma\n", encoding="utf-8")
        alma_want = wants_dir / "alma-server.service"
        alma_want.symlink_to("../alma-server.service")
        tun_tmpl = unit_dir / "ssh-tunnel@.service"
        tun_tmpl.write_text("[Unit]\nDescription=Tunnel\n", encoding="utf-8")
        tun_want = wants_dir / "ssh-tunnel@foo.service"
        tun_want.symlink_to("../ssh-tunnel@.service")
        vpn_tmpl = unit_dir / "vpn@.service"
        vpn_tmpl.write_text("[Unit]\nDescription=VPN\n", encoding="utf-8")
        vpn_want = wants_dir / "vpn@corp.service"
        vpn_want.symlink_to("../vpn@.service")

        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True, exist_ok=True)
        prev_user_services_state = {
            "status": "ok",
            "summary": "up to date",
            "state": {
                "tunnels": ["foo"],
                "vpns": ["corp"],
                "wg": True,
                "alma": True,
                "digests": {},
            },
        }
        state_file.write_text(
            json.dumps({"schema_version": 1, "domains": {"user-services": prev_user_services_state}}),
            encoding="utf-8",
        )

        # 2. Declared-but-missing companion reports companion:<id> as deferred,
        #    --domain companions runs zero unrelated domains, and user-services preserves all owned units untouched.
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "wg": False,
                    "alma": False,
                    "tunnels": [],
                    "vpns": [],
                    "companions": [
                        {
                            "id": "example-net",
                            "owns": [
                                "service:wg.service",
                                "service:alma-server.service",
                                "service:ssh-tunnel@foo.service",
                                "service:vpn@corp.service",
                            ],
                            "required": False,
                        }
                    ],
                }
            ),
            encoding="utf-8",
        )
        res_comp_only = run_rec(["--domain", "companions", "--config", str(cfg), "--json"], env=env)
        assert res_comp_only.returncode == 0, res_comp_only
        p_comp = json.loads(res_comp_only.stdout)
        assert list(p_comp["domains"]) == ["companion:example-net"], p_comp
        c_entry = p_comp["domains"]["companion:example-net"]
        assert c_entry["status"] == "deferred" and c_entry["reason"] == "companion_not_installed", c_entry
        assert "example-net" in c_entry["summary"] and "example-net" in c_entry["retry_hint"], c_entry
        assert not sc_log.exists(), f"--domain companions ran systemctl: {sc_log.read_text()}"

        # Scoped package-manager triggers must never run or touch companions.
        res_fetch_scope = json.loads(
            run_rec(["--trigger", "fetch", "--domain", "companions", "--config", str(cfg), "--json"], env=env).stdout
        )
        assert res_fetch_scope["domains"] == {}, res_fetch_scope

        # Run built-in user-services while companion is still missing: ALL owned units stay untouched!
        res_usvc_missing = json.loads(
            run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout
        )
        assert res_usvc_missing["status"] == "ok", res_usvc_missing
        assert not sc_log.exists(), f"user-services touched systemd for companion-owned units: {sc_log.read_text()}"
        assert not df_log.exists(), f"user-services ran dotfiles teardown: {df_log.read_text()}"
        for p in (wg_unit, wg_want, wg_dropin, alma_unit, alma_want, tun_tmpl, tun_want, vpn_tmpl, vpn_want):
            assert p.exists() or p.is_symlink(), f"companion-owned artifact removed: {p}"

        # 3. Same-name service Transfer: install executable companion in reconcile.d/, reset prev_wg=True,
        #    and verify full manual run reports companion:example-net ok (companion_present) WITHOUT executing it
        #    and WITHOUT stopping or deleting wg.service!
        state_file.write_text(
            json.dumps({"schema_version": 1, "domains": {"user-services": prev_user_services_state}}),
            encoding="utf-8",
        )
        comp_ran = home / "companion-ran"
        comp_bin = reconcile_d / "example-net"
        comp_bin.write_text(f'#!/bin/sh\ntouch "{comp_ran}"\nexit 0\n', encoding="utf-8")
        comp_bin.chmod(0o755)
        res_transfer = run_rec(["--trigger", "manual", "--config", str(cfg), "--no-sudo", "--json"], env=env)
        assert res_transfer.returncode == 0, res_transfer
        p_tr = json.loads(res_transfer.stdout)
        assert p_tr["domains"]["companion:example-net"]["status"] == "ok", p_tr
        assert p_tr["domains"]["companion:example-net"]["reason"] == "companion_present", p_tr
        assert not comp_ran.exists(), "M3 must inspect reconcile.d/<id> without executing it"
        assert not rogue_ran.exists(), "undeclared companion must never be executed"
        assert "companion:rogue-companion" not in p_tr["domains"], p_tr
        assert not sc_log.exists(), f"Transfer stopped/restarted unit: {sc_log.read_text()}"
        assert not df_log.exists(), f"Transfer invoked wg/vpn off: {df_log.read_text()}"
        for p in (wg_unit, wg_want, wg_dropin, alma_unit, alma_want, tun_tmpl, tun_want, vpn_tmpl, vpn_want):
            assert p.exists() or p.is_symlink(), f"Transfer deleted artifact: {p}"

        # Even if built-in wg=True is still set while companion owns service:wg.service, built-in does not restart it.
        cfg_still_true = json.loads(cfg.read_text(encoding="utf-8"))
        cfg_still_true["wg"] = True
        cfg.write_text(json.dumps(cfg_still_true), encoding="utf-8")
        res_still = json.loads(run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env).stdout)
        assert res_still["status"] == "ok" and not sc_log.exists(), (res_still, sc_log.read_text() if sc_log.exists() else "")
        cfg_still_true["wg"] = False
        cfg.write_text(json.dumps(cfg_still_true), encoding="utf-8")

        # 4. Unsafe companion directory/file permissions fail closed as status=error (unsafe_companion_path)
        #    AND still preserve built-in resources!
        state_file.write_text(
            json.dumps({"schema_version": 1, "domains": {"user-services": prev_user_services_state}}),
            encoding="utf-8",
        )
        reconcile_d.chmod(0o775)
        res_gwrite = run_rec(["--domain", "companions", "--domain", "user-services", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_gwrite.returncode == 1, res_gwrite
        p_gw = json.loads(res_gwrite.stdout)
        assert p_gw["domains"]["companion:example-net"]["status"] == "error", p_gw
        assert p_gw["domains"]["companion:example-net"]["reason"] == "unsafe_companion_path", p_gw
        assert wg_unit.is_file() and wg_want.is_symlink() and not sc_log.exists()
        reconcile_d.chmod(0o755)

        # Symlinked companion binary fails closed as unsafe_companion_path and preserves resources.
        real_target = home / "real-companion"
        real_target.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        real_target.chmod(0o755)
        comp_bin.unlink()
        comp_bin.symlink_to(real_target)
        res_sym = run_rec(["--domain", "companions", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_sym.returncode == 1, res_sym
        p_sym = json.loads(res_sym.stdout)
        assert p_sym["domains"]["companion:example-net"]["reason"] == "unsafe_companion_path", p_sym
        assert wg_unit.is_file() and wg_want.is_symlink()

        # Non-executable companion binary fails closed as unsafe_companion_path.
        comp_bin.unlink()
        comp_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        comp_bin.chmod(0o644)
        res_noexec = run_rec(["--domain", "companions", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_noexec.returncode == 1, res_noexec
        assert json.loads(res_noexec.stdout)["domains"]["companion:example-net"]["reason"] == "unsafe_companion_path"
        comp_bin.chmod(0o755)

        # 5. Invalid companion config (duplicate IDs or duplicate ownership) fails closed as invalid_companion_config.
        cfg_dup = json.loads(cfg.read_text(encoding="utf-8"))
        cfg_dup["companions"] = [
            {"id": "comp-a", "owns": ["service:wg.service"]},
            {"id": "comp-b", "owns": ["service:wg.service"]},
        ]
        cfg.write_text(json.dumps(cfg_dup), encoding="utf-8")
        res_dup = run_rec(["--domain", "companions", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_dup.returncode == 1, res_dup
        p_dup = json.loads(res_dup.stdout)
        assert p_dup["domains"]["companion:comp-a"]["reason"] == "invalid_companion_config", p_dup
        assert p_dup["domains"]["companion:comp-b"]["reason"] == "invalid_companion_config", p_dup

        cfg_dup_id = json.loads(cfg.read_text(encoding="utf-8"))
        cfg_dup_id["companions"] = [
            {"id": "comp-a", "owns": ["service:wg.service"]},
            {"id": "comp-a", "owns": ["service:alma-server.service"]},
        ]
        cfg.write_text(json.dumps(cfg_dup_id), encoding="utf-8")
        res_dup_id = run_rec(["--domain", "companions", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_dup_id.returncode == 1, res_dup_id
        assert json.loads(res_dup_id.stdout)["domains"]["companion:comp-a"]["reason"] == "invalid_companion_config"

        # 6. Clearing companions prunes stale companion:* entries from reconcile-state.json.
        cfg_clear = json.loads(cfg.read_text(encoding="utf-8"))
        cfg_clear["companions"] = []
        cfg.write_text(json.dumps(cfg_clear), encoding="utf-8")
        res_clear = run_rec(["--domain", "companions", "--config", str(cfg), "--json"], env=env)
        assert res_clear.returncode == 0, res_clear
        saved_domains = json.loads(state_file.read_text(encoding="utf-8"))["domains"]
        assert not any(k.startswith("companion:") or k == "companions" for k in saved_domains), saved_domains


def test_handoff_apt_consumer_continuity_and_independent_shims() -> None:
    """Verify APT extra_paths continuity (Zotero desktop) and independent shim proof for Fetch/Pixi."""
    with tempfile.TemporaryDirectory(prefix="dotfiles-handoff-proof-") as tmp:
        home = Path(tmp)
        stubs = home / "stubs"
        stubs.mkdir()
        env = {"HOME": str(home), "PATH": f"{stubs}:/usr/bin:/bin"}
        (home / "system").mkdir()
        manifest = home / "managed-system-files"
        manifest.write_text("# Managed by dotfiles (chezmoi system/)\n", encoding="utf-8")
        manifest.chmod(0o644)

        config = home / ".config/dotfiles"
        state = home / ".local/state/dotfiles"
        store = home / ".local/opt/dotfiles"
        fonts = home / ".local/share/fonts/dotfiles"
        fetch = home / ".local/libexec/dotfiles/dotfiles-fetch"
        for path in (config, state, store / "zotero/current", store / "bin", fonts / "inter", fetch.parent):
            path.mkdir(parents=True)
        fetch.symlink_to(RECONCILE.with_name("executable_dotfiles-fetch"))
        old_zot = store / "zotero/current/zotero"
        old_zot.write_text("old-fetch-zotero", encoding="utf-8")
        (store / "bin/zotero").symlink_to("../zotero/current/zotero")
        (fonts / "inter/Inter.otf").write_text("old-font", encoding="utf-8")
        lock = state / "downloads.lock.json"
        lock.write_text(
            json.dumps(
                {
                    "resources": {
                        "inter": {"version": "1"},
                        "zotero": {"version": "1", "bin": ["zotero"]},
                    }
                }
            ),
            encoding="utf-8",
        )
        zot_bin = home / "usr/bin/zotero"
        zot_desktop = home / "usr/share/applications/zotero.desktop"
        inter_font = home / "usr/share/fonts/Inter.otf"
        replacements = {
            "inter": {"package": "fonts-inter", "path": str(inter_font)},
            "zotero": {
                "package": "zotero",
                "path": str(zot_bin),
                "extra_paths": [str(zot_desktop)],
            },
        }
        (config / "downloads.json").write_text(
            json.dumps({"platform": "linux-amd64", "resources": {}, "system_replacements": replacements}),
            encoding="utf-8",
        )
        packages = {
            "fonts-inter": {"probe": [str(inter_font)], "apt": ["fonts-inter"], "replaces_download": "inter"},
            "zotero": {"probe": [str(zot_bin)], "apt": ["zotero"], "replaces_download": "zotero"},
        }
        (config / "reconcile.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "test",
                    "bundles": [],
                    "source_dir": str(home),
                    "sudo": True,
                    "manage_system": True,
                    "system_policy": {"manifest_path": str(manifest)},
                    "selection": {"system_packages": ["fonts-inter", "zotero"]},
                    "system_packages": packages,
                    "digests": {"downloads": "unchanged"},
                }
            ),
            encoding="utf-8",
        )

        def stub(name: str, body: str) -> None:
            p = stubs / name
            p.write_text("#!/bin/sh\nset -eu\n" + body + "\n", encoding="utf-8")
            p.chmod(0o755)

        stub("fc-cache", "exit 0")
        stub(
            "sudo",
            """
case "$*" in
    "-n true") exit 0;;
    "-n env DEBIAN_FRONTEND=noninteractive apt-get "*) shift 4; exec "$HOME/stubs/apt-get" "$@";;
    *) exit 99;;
esac""",
        )
        stub(
            "dpkg-query",
            r"""
format=$2; shift 2
for pkg do
    [ -f "$HOME/$pkg.status" ] || continue
    case "$format" in *Package*) printf '%s\t' "$pkg";; esac
    cat "$HOME/$pkg.status"
done""",
        )
        stub(
            "apt-get",
            r"""
[ "$1" = update ] && exit 0
for pkg do :; done
case "$pkg" in
    fonts-inter)
        mkdir -p "$HOME/usr/share/fonts"
        touch "$HOME/usr/share/fonts/Inter.otf"
        echo installed > "$HOME/fonts-inter.status"
        ;;
    zotero)
        mkdir -p "$HOME/usr/bin"
        touch "$HOME/usr/bin/zotero"; chmod +x "$HOME/usr/bin/zotero"
        echo installed > "$HOME/zotero.status"
        ;;
    *) exit 99;;
esac
""",
        )

        # 1. Inter succeeds and is cleaned up; Zotero binary + dpkg are installed,
        #    but zotero.desktop (extra_paths) is still missing -> Fetch MUST keep Zotero!
        args = ["--domain", "system", "--domain", "toolchain", "--json"]
        r1 = json.loads(run_rec(args, env).stdout)
        assert r1["status"] == "ok", r1
        assert not (fonts / "inter").exists(), "Inter should be cleaned once fonts-inter APT succeeds"
        assert old_zot.is_file() and (store / "bin/zotero").is_symlink(), "Zotero must be kept while zotero.desktop is missing"
        assert set(json.loads(lock.read_text(encoding="utf-8"))["resources"]) == {"zotero"}

        # 2. Once zotero.desktop appears, next sync verifies full consumer continuity and retires Fetch copy.
        zot_desktop.parent.mkdir(parents=True, exist_ok=True)
        zot_desktop.write_text("[Desktop Entry]\nExec=/usr/bin/zotero\n", encoding="utf-8")
        r2 = json.loads(run_rec(args, env).stdout)
        assert r2["status"] == "ok", r2
        assert not (store / "zotero").exists() and not (store / "bin/zotero").is_symlink()
        assert json.loads(lock.read_text(encoding="utf-8"))["resources"] == {}

        # 3. Verify Fetch->Mise replacement check requires an independent executable shim
        #    (non-executable shim or shim pointing back into ~/.local/opt/dotfiles must block Fetch prune!).
        shims = home / ".local/share/mise/shims"
        shims.mkdir(parents=True)
        (store / "demo/current").mkdir(parents=True)
        demo_old = store / "demo/current/demo"
        demo_old.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        demo_old.chmod(0o755)
        (store / "bin/demo").symlink_to("../demo/current/demo")
        lock.write_text(json.dumps({"resources": {"demo": {"version": "1", "bin": ["demo"]}}}), encoding="utf-8")
        (config / "reconcile.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "test",
                    "bundles": [],
                    "selection": {"packages": [], "mise": [], "downloads": []},
                    "mise_bins": {"demo": "demo"},
                    "digests": {"downloads": "d2"},
                }
            ),
            encoding="utf-8",
        )
        # 3a. Shim symlinked back into ~/.local/opt/dotfiles is NOT independent -> blocks Fetch sync!
        (shims / "demo").symlink_to(demo_old)
        r_dep = run_rec(["--domain", "toolchain", "--json"], env, check=False)
        assert r_dep.returncode == 1 and "deferred fetch sync" in r_dep.stdout, r_dep
        assert demo_old.is_file() and (store / "bin/demo").is_symlink()

        # 3b. Non-executable regular shim is NOT a live executable replacement -> blocks Fetch sync!
        (shims / "demo").unlink()
        (shims / "demo").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        (shims / "demo").chmod(0o644)
        r_noexec = run_rec(["--domain", "toolchain", "--json"], env, check=False)
        assert r_noexec.returncode == 1 and "deferred fetch sync" in r_noexec.stdout, r_noexec
        assert demo_old.is_file() and (store / "bin/demo").is_symlink()

        # 3c. Executable shim WITHOUT `mise` binary still fails closed (blocks Fetch prune!).
        (shims / "demo").chmod(0o755)
        r_no_mise = run_rec(["--domain", "toolchain", "--json"], env, check=False)
        assert r_no_mise.returncode == 1 and "deferred fetch sync" in r_no_mise.stdout, r_no_mise
        assert demo_old.is_file() and (store / "bin/demo").is_symlink()

        # 3d. Independent executable shim + live `mise which demo` lets Fetch retire old copy cleanly!
        real_demo = home / ".local/share/mise/installs/demo/bin/demo"
        real_demo.parent.mkdir(parents=True, exist_ok=True)
        real_demo.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        real_demo.chmod(0o755)
        (stubs / "mise").write_text(
            "#!/bin/sh\n"
            f'if [ "$1" = "which" ] && [ "$2" = "demo" ]; then echo "{real_demo}"; exit 0; fi\n'
            "exit 1\n",
            encoding="utf-8",
        )
        (stubs / "mise").chmod(0o755)
        r_ok = run_rec(["--domain", "toolchain", "--json"], env)
        assert r_ok.returncode == 0, r_ok
        assert not (store / "demo").exists() and not (store / "bin/demo").is_symlink()

        # 4. Also verify rendered downloads.json.tmpl emits extra_paths for Zotero AND mise_replacements for migrated mise tools!
        if shutil.which("chezmoi"):
            rendered_dl = subprocess.check_output(
                [
                    "chezmoi",
                    "--source",
                    str(ROOT),
                    "--no-tty",
                    "--override-data",
                    json.dumps({"machine": "workstation"}),
                    "execute-template",
                    "--file",
                    str(ROOT / "private_dot_config/dotfiles/downloads.json.tmpl"),
                ],
                text=True,
            )
            dl_obj = json.loads(rendered_dl)
            assert dl_obj["system_replacements"]["zotero"]["extra_paths"] == [
                "/usr/share/applications/zotero.desktop"
            ], dl_obj["system_replacements"]["zotero"]
            assert dl_obj["mise_replacements"].get("agy") == "agy", dl_obj["mise_replacements"]
            assert dl_obj["mise_replacements"].get("ripgrep") == "rg", dl_obj["mise_replacements"]


def test_pr3_review_regressions() -> None:
    """P0/P1 regressions: APT fetch-store symlink, nat-traversal transfer, malformed companion fail-closed, unsafe $HOME, and shadow symlink traversal."""
    # 1. P0-3: APT probe symlink resolving back into ~/.local/opt/dotfiles is rejected.
    with tempfile.TemporaryDirectory(prefix="dotfiles-p03-apt-") as tmp:
        home = Path(tmp)
        stubs = home / "stubs"
        stubs.mkdir()
        dpkg = stubs / "dpkg-query"
        dpkg.write_text("#!/bin/sh\necho installed\n", encoding="utf-8")
        dpkg.chmod(0o755)
        env = {"HOME": str(home), "PATH": f"{stubs}:/usr/bin:/bin"}
        fetch_zot = home / ".local/opt/dotfiles/zotero/current/zotero"
        fetch_zot.parent.mkdir(parents=True)
        fetch_zot.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        fetch_zot.chmod(0o755)
        fake_apt_bin = home / "usr/bin/zotero"
        fake_apt_bin.parent.mkdir(parents=True)
        fake_apt_bin.symlink_to(fetch_zot)
        libexec = str(ROOT / "dot_local/libexec/dotfiles")
        if libexec not in sys.path:
            sys.path.insert(0, libexec)
        from reconcile.handoff import verify_apt_replacement

        ok_sym, reason_sym = verify_apt_replacement("zotero", fake_apt_bin, executable=True, env=env)
        assert not ok_sym and "forbidden" in reason_sym, (ok_sym, reason_sym)

        # Also reject extra_paths symlink pointing back into ~/.local/opt/dotfiles.
        real_apt_bin = home / "usr/bin/zotero-real"
        real_apt_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        real_apt_bin.chmod(0o755)
        fetch_desktop = home / ".local/opt/dotfiles/zotero/current/zotero.desktop"
        fetch_desktop.write_text("[Desktop Entry]\n", encoding="utf-8")
        bad_desktop = home / "usr/share/applications/zotero.desktop"
        bad_desktop.parent.mkdir(parents=True)
        bad_desktop.symlink_to(fetch_desktop)
        ok_extra, reason_extra = verify_apt_replacement(
            "zotero", real_apt_bin, executable=True, extra_paths=(bad_desktop,), env=env
        )
        assert not ok_extra and "forbidden" in reason_extra, (ok_extra, reason_extra)

        # Also reject APT font probe symlink resolving back into ~/.local/share/fonts/dotfiles.
        old_font = home / ".local/share/fonts/dotfiles/inter/Inter.ttf"
        old_font.parent.mkdir(parents=True)
        old_font.write_bytes(b"TTF")
        bad_font_probe = home / "usr/share/fonts/Inter.ttf"
        bad_font_probe.parent.mkdir(parents=True)
        bad_font_probe.symlink_to(old_font)
        ok_font, reason_font = verify_apt_replacement("fonts-inter", bad_font_probe, executable=False, env=env)
        assert not ok_font and "forbidden" in reason_font, (ok_font, reason_font)

    # 2. P0-5 & P0-6: Companion owning service:nat-traversal@abc.service is never wildcard-stopped/deleted,
    #    and malformed companion ID (`Bad-ID`) fails closed in user-services BEFORE deleting wg.service!
    with tempfile.TemporaryDirectory(prefix="dotfiles-p05-p06-") as tmp:
        home = Path(tmp)
        stub_bin = home / "stubs"
        stub_bin.mkdir()
        sc_log = home / "systemctl.log"
        (stub_bin / "systemctl").write_text(
            f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{sc_log}"\n'
            'if [ "$1" = "--user" ] && [ "$2" = "show-environment" ]; then exit 0; fi\n'
            'if [ "$1" = "--user" ] && [ "$2" = "list-units" ]; then\n'
            '  echo "nat-traversal@abc.service loaded active running CompanionNAT"\n'
            '  echo "nat-traversal@old.service loaded active running LegacyNAT"\n'
            '  echo "wg.service loaded active running WG"\n'
            '  exit 0\n'
            'fi\n'
            'if [ "$1" = "--user" ] && [ "$2" = "is-active" ]; then exit 0; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        (stub_bin / "systemctl").chmod(0o755)
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }
        unit_dir = home / ".config/systemd/user"
        wants_dir = unit_dir / "default.target.wants"
        wants_dir.mkdir(parents=True)
        nat_tmpl = unit_dir / "nat-traversal@.service"
        nat_notify = unit_dir / "nat-traversal-notify@.service"
        nat_tmpl.write_text("[Unit]\n", encoding="utf-8")
        nat_notify.write_text("[Unit]\n", encoding="utf-8")
        nat_abc = wants_dir / "nat-traversal@abc.service"
        nat_abc.symlink_to("../nat-traversal@.service")
        nat_old = wants_dir / "nat-traversal@old.service"
        nat_old.symlink_to("../nat-traversal@.service")
        wg_unit = unit_dir / "wg.service"
        wg_unit.write_text("[Unit]\n", encoding="utf-8")
        wg_want = wants_dir / "wg.service"
        wg_want.symlink_to("../wg.service")

        state_file = home / ".local/state/dotfiles/reconcile-state.json"
        state_file.parent.mkdir(parents=True)
        seed_state = {
            "schema_version": 1,
            "domains": {
                "user-services": {
                    "status": "ok",
                    "summary": "up to date",
                    "state": {
                        "tunnels": [],
                        "vpns": [],
                        "wg": True,
                        "alma": False,
                        "digests": {},
                        "items": {"wg": {"status": "ok"}},
                    },
                }
            },
        }
        state_file.write_text(json.dumps(seed_state), encoding="utf-8")

        # P0-6: Malformed companion ID (`Bad-ID`) fails closed in user-services BEFORE stopping/deleting wg.service!
        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "wg": False,
                    "companions": [{"id": "Bad-ID", "owns": ["service:wg.service"]}],
                }
            ),
            encoding="utf-8",
        )
        res_bad = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env, check=False)
        assert res_bad.returncode == 1, res_bad
        p_bad = json.loads(res_bad.stdout)
        assert p_bad["domains"]["user-services"]["reason"] == "invalid_companion_config", p_bad
        saved_bad = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]
        assert saved_bad["status"] == "error" and saved_bad["reason"] == "invalid_companion_config", saved_bad
        assert saved_bad["state"]["wg"] is True, saved_bad
        assert not sc_log.exists(), f"malformed companion must fail closed before systemctl: {sc_log.read_text()}"
        assert wg_unit.is_file() and wg_want.is_symlink()

        # P0-5: Companion owning service:nat-traversal@abc.service + service:wg.service stops ONLY
        #       unowned nat-traversal@old.service (never wildcard nat-traversal@*) and preserves templates + abc!
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "wg": False,
                    "companions": [
                        {
                            "id": "nat-comp",
                            "owns": ["service:nat-traversal@abc.service", "service:wg.service"],
                        }
                    ],
                }
            ),
            encoding="utf-8",
        )
        res_nat = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env)
        assert res_nat.returncode == 0, res_nat
        sc_lines = sc_log.read_text(encoding="utf-8").splitlines()
        assert not any(
            ("stop " in line or "reset-failed " in line) and "nat-traversal@*" in line for line in sc_lines
        ), sc_lines
        assert not any("nat-traversal@abc.service" in line for line in sc_lines), sc_lines
        assert any("stop nat-traversal@old.service" in line for line in sc_lines), sc_lines
        assert not nat_old.exists() and not nat_old.is_symlink()
        assert nat_abc.is_symlink() and nat_tmpl.is_file() and nat_notify.is_file()
        assert wg_unit.is_file() and wg_want.is_symlink()

    # 3. P1-2: 0777 or symlinked $HOME fails closed as unsafe_companion_path.
    with tempfile.TemporaryDirectory(prefix="dotfiles-p12-home-") as tmp:
        base = Path(tmp)
        real_home = base / "real-home"
        real_home.mkdir(mode=0o755)
        real_home.chmod(0o755)
        reconcile_d = _make_safe_reconcile_d(real_home)
        comp = reconcile_d / "demo-comp"
        comp.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        comp.chmod(0o755)

        cfg = base / "reconcile.json"
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "companions": [{"id": "demo-comp", "owns": []}],
                }
            ),
            encoding="utf-8",
        )
        # 3a. World-writable $HOME (0o777) -> unsafe_companion_path
        real_home.chmod(0o777)
        env_777 = {
            "HOME": str(real_home),
            "XDG_CONFIG_HOME": str(base / "cfg"),
            "XDG_STATE_HOME": str(base / "state"),
            "XDG_DATA_HOME": str(base / "data"),
            "PATH": "/usr/bin:/bin",
        }
        r_777 = run_rec(["--domain", "companions", "--config", str(cfg), "--json"], env=env_777, check=False)
        assert r_777.returncode == 1, r_777
        p_777 = json.loads(r_777.stdout)
        assert p_777["domains"]["companion:demo-comp"]["reason"] == "unsafe_companion_path", p_777
        real_home.chmod(0o755)

        # 3b. Symlinked $HOME -> unsafe_companion_path
        sym_home = base / "sym-home"
        sym_home.symlink_to(real_home)
        env_sym = {**env_777, "HOME": str(sym_home)}
        r_sym = run_rec(["--domain", "companions", "--config", str(cfg), "--json"], env=env_sym, check=False)
        assert r_sym.returncode == 1, r_sym
        p_sym = json.loads(r_sym.stdout)
        assert p_sym["domains"]["companion:demo-comp"]["reason"] == "unsafe_companion_path", p_sym

    # 4. P1-5: `../../manual/agy` shadow symlink is preserved (not deleted by _cleanup_shadow_fetch_bins).
    with tempfile.TemporaryDirectory(prefix="dotfiles-p15-shadow-") as tmp:
        home = Path(tmp)
        manual_dir = home / ".local/opt/manual"
        manual_dir.mkdir(parents=True)
        (manual_dir / "agy").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        (manual_dir / "agy").chmod(0o755)
        fetch_bin = home / ".local/opt/dotfiles/bin"
        fetch_bin.mkdir(parents=True)
        traversal_link = fetch_bin / "agy"
        traversal_link.symlink_to("../../manual/agy")
        shims = home / ".local/share/mise/shims"
        shims.mkdir(parents=True)
        (shims / "agy").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        (shims / "agy").chmod(0o755)
        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "machine": "host",
                    "bundles": ["core"],
                    "selection": {"packages": [], "mise": [], "downloads": []},
                    "mise_bins": {"agy": "agy"},
                }
            ),
            encoding="utf-8",
        )
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": "/usr/bin:/bin",
        }
        # Also verify `../manual/agy` and `../old/../selected/current/agy` are preserved (even with live mise).
        (home / ".local/opt/dotfiles/manual").mkdir(parents=True)
        (home / ".local/opt/dotfiles/manual/agy").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        (home / ".local/opt/dotfiles/selected/current").mkdir(parents=True)
        (home / ".local/opt/dotfiles/selected/current/agy").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        real_agy = home / ".local/share/mise/installs/agy/bin/agy"
        real_agy.parent.mkdir(parents=True)
        real_agy.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        real_agy.chmod(0o755)
        mise_stub_dir = home / "mise-stubs"
        mise_stub_dir.mkdir()
        (mise_stub_dir / "mise").write_text(
            f'#!/bin/sh\nif [ "$1" = "which" ] && [ "$2" = "agy" ]; then echo "{real_agy}"; exit 0; fi\nexit 1\n',
            encoding="utf-8",
        )
        (mise_stub_dir / "mise").chmod(0o755)
        env_mise = {**env, "PATH": f"{mise_stub_dir}:/usr/bin:/bin"}
        for bad_target in ("../../manual/agy", "../manual/agy", "../old/../selected/current/agy"):
            traversal_link.unlink()
            traversal_link.symlink_to(bad_target)
            r_p15 = run_rec(["--domain", "toolchain", "--config", str(cfg), "--json"], env=env_mise)
            assert r_p15.returncode == 0, r_p15
            assert traversal_link.is_symlink() and os.readlink(traversal_link) == bad_target, (
                f"shadow cleanup must never unlink non-fetch/escaping symlink {bad_target}"
            )

        # P0-6: Leading whitespace in companion `owns` entry fails closed!
        from reconcile.handoff import parse_companion_ownership

        _ow, ws_errs = parse_companion_ownership([{"id": "net", "owns": [" service:wg.service"]}])
        assert ws_errs, "leading whitespace in companion owns must fail validation"


def test_handoff_module_direct_contracts() -> None:
    """Directly verify handoff.py dataclasses, intent enum, and helper edge cases."""
    libexec = str(ROOT / "dot_local/libexec/dotfiles")
    if libexec not in sys.path:
        sys.path.insert(0, libexec)
    from reconcile.handoff import (
        HandoffDecision,
        RemovalIntent,
        evaluate_service_handoff,
        verify_apt_replacement,
        verify_independent_replacement,
    )
    from reconcile.system import INITRAMFS_PREFIXES

    assert INITRAMFS_PREFIXES == (
        "/etc/udev/rules.d/",
        "/etc/modprobe.d/",
        "/etc/dracut.conf.d/",
        "/etc/initramfs-tools/",
    )

    # evaluate_service_handoff covers Transfer, Deselect, and Not-Retirable explicitly.
    d_transfer = evaluate_service_handoff(
        "wg.service", selected=False, previously_managed=True, companion_owner="example-net"
    )
    assert d_transfer == HandoffDecision(
        allowed=False,
        intent=RemovalIntent.TRANSFER,
        reason="companion_owned",
        detail="example-net",
    )
    d_deselect = evaluate_service_handoff(
        "wg.service", selected=False, previously_managed=True, companion_owner=None
    )
    assert d_deselect == HandoffDecision(
        allowed=True,
        intent=RemovalIntent.DESELECT,
        reason="deselected",
    )
    d_keep = evaluate_service_handoff(
        "wg.service", selected=False, previously_managed=False, companion_owner=None
    )
    assert d_keep == HandoffDecision(
        allowed=False,
        intent=RemovalIntent.DESELECT,
        reason="not_retirable",
    )
    d_active = evaluate_service_handoff(
        "wg.service", selected=True, previously_managed=True, companion_owner=None
    )
    assert d_active == HandoffDecision(
        allowed=False,
        intent=RemovalIntent.DESELECT,
        reason="not_retirable",
    )

    with tempfile.TemporaryDirectory(prefix="dotfiles-handoff-unit-") as tmp:
        root = Path(tmp)
        forbidden = root / "old-root"
        allowed = forbidden / "envs/mise"
        shims = root / "shims"
        other = root / "other"
        for d in (forbidden / "bin", allowed / "bin", shims, other):
            d.mkdir(parents=True)
        old_bin = forbidden / "bin/tool"
        old_bin.write_text("#!/bin/sh\n", encoding="utf-8")
        old_bin.chmod(0o755)
        mise_bin = allowed / "bin/mise"
        mise_bin.write_text("#!/bin/sh\n", encoding="utf-8")
        mise_bin.chmod(0o755)
        ext_bin = other / "tool"
        ext_bin.write_text("#!/bin/sh\n", encoding="utf-8")
        ext_bin.chmod(0o755)

        # Link inside forbidden root pointing to external bin is rejected (parent under forbidden).
        link_in_old = forbidden / "bin/link-out"
        link_in_old.symlink_to(ext_bin)
        assert not verify_independent_replacement(link_in_old, (forbidden,))

        # Shim pointing into forbidden/envs/mise is rejected without allowed_roots, accepted with allowed_roots.
        shim = shims / "tool"
        shim.symlink_to(mise_bin)
        assert not verify_independent_replacement(shim, (forbidden,))
        assert verify_independent_replacement(shim, (forbidden,), allowed_roots=(allowed,))

        # verify_apt_replacement checks probe, executable bit, extra_paths, and dpkg-query status.
        stubs = root / "stubs"
        stubs.mkdir()
        dpkg = stubs / "dpkg-query"
        dpkg.write_text("#!/bin/sh\necho installed\n", encoding="utf-8")
        dpkg.chmod(0o755)
        env = {"PATH": f"{stubs}:/usr/bin:/bin"}
        extra = root / "app.desktop"
        ok_missing_extra, _ = verify_apt_replacement("zotero", ext_bin, executable=True, extra_paths=(extra,), env=env)
        assert not ok_missing_extra
        extra.write_text("[Desktop Entry]\n", encoding="utf-8")
        ok_all, reason = verify_apt_replacement("zotero", ext_bin, executable=True, extra_paths=(extra,), env=env)
        assert ok_all and reason == "installed"
        ext_bin.chmod(0o644)
        ok_noexec, _ = verify_apt_replacement("zotero", ext_bin, executable=True, extra_paths=(extra,), env=env)
        assert not ok_noexec


def main() -> int:
    test_trigger_scoping_and_reentrancy()
    test_skills_zotero_cli_sync_and_cli_subcommand()
    test_pnpm_store_shadow_cleanup_and_legacy_markers()
    test_pixi_mise_order_and_chezmoi_handoff()
    test_failed_mise_defers_pixi_migrations()
    test_pixi_requires_independent_chezmoi()
    test_fail_closed_config_and_system_source()
    test_user_services_narrow_hook_digests_and_daemonless_wg()
    test_secrets_temp_key_cleanup_on_validation_failure()
    test_system_tree_digest_in_reconcile_json()
    test_apt_handoff()
    test_single_pass_chezmoi_apply_and_verify_without_exclude_scripts()
    test_integrations_age_textconv_uses_live_chezmoi()
    test_missing_skills_dir_and_optional_pre_commit()
    test_fetch_trigger_never_touches_wg_service()
    test_user_services_no_bus_preserves_wants_and_uses_refresh_ssh()
    test_toolchain_reshim_failure_and_unconditional_fetch_handoff()
    test_toolchain_no_externals_per_item_receipts()
    test_integrations_fatal_error_and_scoped_zotero_isolation()
    test_p0_unmanaged_units_preserved_and_scoped_validation()
    test_p0_user_services_list_stop_errors_and_alma_missing_binary()
    test_p0_integrations_pnpm_root_and_selected_herdr_missing()
    test_p0_pixi_self_heal_verbose_and_mise_ls_error()
    test_p1_trigger_and_from_chezmoi_mutually_exclusive()
    test_r2_integrations_selection_gating_local_git_and_crash_error()
    test_r2_user_services_recovery_unmanaged_instances_and_rc_checks()
    test_r2_pixi_self_heals_despite_broken_path_mise()
    test_r3_pixi_migration_guard_and_partial_user_service_state()
    test_user_services_wg_deployed_target_digests()
    test_first_boot_scenarios()
    test_node_lock_hardening()
    test_chezmoi_after_reconcile_hook_guards()
    test_secrets_hardening_and_sync_keyless()
    test_user_services_ssh_config_zero_byte_and_xdg_override()
    test_companion_boundary_and_service_transfer()
    test_handoff_apt_consumer_continuity_and_independent_shims()
    test_handoff_module_direct_contracts()
    test_pr3_review_regressions()
    print("ok       dotfiles-reconcile: trigger scoping, fail-closed guards, skills -I, pnpm, shadow cleanup, WG/secrets, R1-R3 regressions, first-boot matrix, lock hardening, companions/handoff, and single-pass verify pass")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
