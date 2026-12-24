#!/usr/bin/env python3
"""Offline tests for the Plane-3 dotfiles-reconcile engine (scoping, skills, pnpm, shadow cleanup, convergence)."""

from __future__ import annotations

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

        # Once mise shim exists, full manual reconcile removes stale shadow symlink and keeps manual regular file.
        mise_shims = home / ".local/share/mise/shims"
        mise_shims.mkdir(parents=True, exist_ok=True)
        (mise_shims / "agy").write_text("#!/bin/sh\n")
        (mise_shims / "agy").chmod(0o755)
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
                'echo "mise $*" >> "$HOME/calls"\n'
                'if [ "$1" = reshim ]; then /bin/ln -s "$0" "$HOME/.local/share/mise/shims/chezmoi"; fi\n'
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

        # An unrelated mise failure should not block a completed handoff.
        (pixi / "bin/mise").write_text("#!/bin/sh\nexit 1\n")
        for name in ("codespell", "hf"):
            (home / ".local/share/mise/shims" / name).symlink_to(pixi / "bin/mise")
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

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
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
                        "wg_topology": "wgt-v1",
                        "ssh_config": "ssh-v1",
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
                                    "wg-topology": "wgt-v1",
                                    "wg-cli": "0.13.0",
                                    "wg-ssh-config": "ssh-v1",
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
        dropin.parent.mkdir(parents=True)
        dropin.write_text("# wg dropin\n")
        cfg_data = json.loads(cfg.read_text(encoding="utf-8"))
        cfg_data["digests"]["wg_unit"] = "wgu-v2"
        cfg_data["digests"]["ssh_config"] = "ssh-v2"
        cfg.write_text(json.dumps(cfg_data), encoding="utf-8")
        sc_mode.write_text("nobus", encoding="utf-8")
        res_nobus = run_rec(["--domain", "user-services", "--config", str(cfg), "--json"], env=env)
        p_nobus = json.loads(res_nobus.stdout)
        assert p_nobus["status"] == "deferred", p_nobus
        assert p_nobus["domains"]["user-services"]["retry_hint"] == "Run `dotfiles sync` from an active user session", p_nobus
        assert "network wg refresh-ssh" in wg_log.read_text(encoding="utf-8")
        assert "network wg on" not in wg_log.read_text(encoding="utf-8")
        saved_nobus = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["state"]["digests"]
        assert saved_nobus["wg-ssh-config"] == "ssh-v2", saved_nobus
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
        dropin = home / ".ssh/config.d/10-dotfiles-wg.conf"
        dropin.parent.mkdir(parents=True)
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
        cfg.parent.mkdir(parents=True)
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

        # 3. Once shim exists, if dotfiles-fetch sync itself fails, shadow cleanup must NOT run.
        shims = home / ".local/share/mise/shims"
        shims.mkdir(parents=True)
        (shims / "agy").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        (shims / "agy").chmod(0o755)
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
        cfg.parent.mkdir(parents=True)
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
    print("ok       dotfiles-reconcile: trigger scoping, fail-closed guards, skills -I, pnpm, shadow cleanup, WG/secrets, R1-R3 regressions, and single-pass verify pass")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
