#!/usr/bin/env python3
"""Offline tests for the Plane-3 dotfiles-reconcile engine (scoping, skills, pnpm, shadow cleanup, convergence)."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
RECONCILE = ROOT / "dot_local/libexec/dotfiles/executable_dotfiles-reconcile"


def run_rec(args: list[str], env: dict[str, str], check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-B", str(RECONCILE), *args],
        env=env,
        text=True,
        capture_output=True,
        check=check,
    )


def test_trigger_scoping_and_reentrancy() -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-scope-") as tmp:
        home = Path(tmp)
        cfg = home / "reconcile.json"
        cfg.write_text(json.dumps({"machine": "workstation", "bundles": ["core", "dev", "desktop"]}), encoding="utf-8")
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

        # fetch hook scoping only runs integrations + user-services.
        res_fetch = run_rec(
            ["--trigger", "fetch", "--config", str(cfg), "--dry-run", "--json"],
            env=env,
        )
        payload_fetch = json.loads(res_fetch.stdout)
        assert list(payload_fetch["domains"]) == ["integrations", "user-services"], payload_fetch

        # upgrade trigger scopes strictly by --layers.
        res_up_fetch = run_rec(
            ["--trigger", "upgrade", "--layers", "fetch", "--config", str(cfg), "--dry-run", "--json"],
            env=env,
        )
        assert list(json.loads(res_up_fetch.stdout)["domains"]) == ["integrations", "user-services"]

        res_up_pi = run_rec(
            ["--trigger", "upgrade", "--layers", "pi", "--config", str(cfg), "--dry-run", "--json"],
            env=env,
        )
        assert res_up_pi.stdout == ""


def test_skills_zotero_cli_sync_and_cli_subcommand() -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-skills-") as tmp:
        home = Path(tmp)
        skills_root = home / ".agents/skills"
        (skills_root / "alpha").mkdir(parents=True)
        (skills_root / "alpha/SKILL.md").write_text("---\nname: alpha\ndescription: alpha\n---\n")

        # Fake zotero-mcp venv with packaged zotero_mcp/skills/zotero-cli/SKILL.md.
        venv = home / ".local/share/mise/installs/pypi-zotero-mcp-server/0.18.0/zotero-mcp-server"
        pkg_skill = venv / "site/zotero_mcp/skills/zotero-cli"
        pkg_skill.mkdir(parents=True)
        (venv / "site/zotero_mcp/__init__.py").write_text("")
        (pkg_skill / "SKILL.md").write_text("---\nname: zotero-cli\ndescription: v0.18.0\n---\n")
        fake_bin = venv / "bin"
        fake_bin.mkdir(parents=True)
        fake_py = fake_bin / "python"
        fake_py.write_text(
            f'#!/bin/sh\nPYTHONPATH="{venv / "site"}" exec "{sys.executable}" -B "$@"\n',
            encoding="utf-8",
        )
        fake_py.chmod(0o755)
        fake_zot = fake_bin / "zotero-mcp"
        fake_zot.write_text(f"#!{fake_py}\n", encoding="utf-8")
        fake_zot.chmod(0o755)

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
        cfg.write_text(json.dumps({"machine": "workstation", "bundles": ["core", "dev", "desktop"]}), encoding="utf-8")
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "PATH": f"{stub_bin}:/usr/bin:/bin",
        }

        # Dry-run via `skills --dry-run --prune` reports conflict (exit 1) without modifying disk.
        dry = run_rec(["skills", "--dry-run", "--prune"], env=env, check=False)
        assert dry.returncode == 1 and "1 conflict" in dry.stderr, dry
        assert not (skills_root / "zotero-cli").exists()
        assert codex_dangling.is_symlink()

        # Real run syncs zotero-cli, links across agents, preserves conflict (exit 1), and prunes dangling link.
        res = run_rec(["skills", "--prune", "--verbose"], env=env, check=False)
        assert res.returncode == 1 and "1 conflict" in res.stderr, res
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
        for legacy in ("mise-pending", "zotero-pending", "user-units.state"):
            (state_dir / legacy).write_text("legacy\n")

        cfg = home / ".config/dotfiles/reconcile.json"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(
            json.dumps(
                {
                    "machine": "imrl",
                    "bundles": ["core", "dev"],
                    "selection": {"packages": [], "mise": [], "downloads": []},
                    "mise_bins": {"agy": "agy", "dotfiles-cli": "dotfiles"},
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

        # Full manual reconcile cleans stale shadow symlink + legacy markers, keeps manual regular file.
        (home / ".agents/skills").mkdir(parents=True, exist_ok=True)
        res_full = run_rec(["--trigger", "manual", "--config", str(cfg), "--no-sudo"], env=env)
        assert res_full.returncode == 0, res_full.stderr
        assert not agy_shadow.is_symlink() and not agy_shadow.exists()
        assert manual_dotfiles.is_file()
        for legacy in ("mise-pending", "zotero-pending", "user-units.state"):
            assert not (state_dir / legacy).exists(), legacy
        assert (state_dir / "reconcile-state.json").is_file()


def test_single_pass_chezmoi_apply_and_verify_without_exclude_scripts() -> None:
    if not shutil.which("chezmoi"):
        return
    with tempfile.TemporaryDirectory(prefix="dotfiles-rec-verify-") as tmp:
        home = Path(tmp)
        cfg = home / ".config/chezmoi/chezmoi.toml"
        state = home / "state.boltdb"
        env = {
            **os.environ,
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "XDG_CACHE_HOME": str(home / ".cache"),
        }
        base = [
            "chezmoi",
            "--source",
            str(ROOT),
            "--destination",
            str(home),
            "--config",
            str(cfg),
            "--persistent-state",
            str(state),
            "--no-tty",
        ]
        subprocess.run(
            base + ["init", "--apply", "--exclude", "externals", "--promptString", "machine=container", "--promptString", "theme=rose-pine"],
            env=env,
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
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
        assert (home / ".local/state/dotfiles/reconcile-state.json").is_file()


def main() -> int:
    test_trigger_scoping_and_reentrancy()
    test_skills_zotero_cli_sync_and_cli_subcommand()
    test_pnpm_store_shadow_cleanup_and_legacy_markers()
    test_single_pass_chezmoi_apply_and_verify_without_exclude_scripts()
    print("ok       dotfiles-reconcile: trigger scoping, re-entrancy, skills, pnpm, shadow cleanup, and single-pass verify pass")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
