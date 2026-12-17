#!/usr/bin/env python3
"""Offline tests for the Plane-3 dotfiles-reconcile engine (scoping, skills, pnpm, shadow cleanup, convergence)."""

from __future__ import annotations

import hashlib
import json
import re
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
        assert res_up_sheldon.stdout == ""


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
                    "selection": {"packages": [], "mise": [], "downloads": []},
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


def test_nvim_reconcile() -> None:
    with tempfile.TemporaryDirectory(prefix="dotfiles-nvim-reconcile-") as tmp:
        home = Path(tmp)
        env = toolchain_fixture(home, {"neovim": "nvim"})
        env.update(GIT_ALLOW_PROTOCOL="file", GIT_CONFIG_NOSYSTEM="1", GIT_TERMINAL_PROMPT="0")
        bin_dir = home / ".pixi/bin"
        (bin_dir / "mise").symlink_to("/bin/true")
        shim = home / ".local/share/mise/shims/nvim"
        cfg = home / ".config/dotfiles/reconcile.json"
        manifest = json.loads(cfg.read_text())
        manifest["nvim_plugins"] = ["demo"]

        def digest(value: str) -> None:
            manifest["digests"]["nvim_plugins"] = value
            cfg.write_text(json.dumps(manifest))

        def reconcile(*flags: str, error: str = "") -> dict:
            res = run_rec(["--domain", "toolchain", "--json", *flags], env, check=False)
            assert res.returncode == (1 if error else 0), res
            payload = json.loads(res.stdout)
            outcome = payload["domains"]["toolchain"]
            outcome["actions"] = payload["actions"]
            if error:
                assert error in "\n".join(outcome["issues"]), outcome
            return outcome

        digest("first")
        plan = reconcile("--dry-run")
        assert "nvim pack reconcile (1 missing, 0 stale)" in plan["actions"], plan
        missing = reconcile(error="nvim not found; retry after mise installs neovim")
        assert "nvim_plugins" not in missing["state"]["digests"]
        # Only Neovim's Git subprocesses need system utilities, not the resolver.
        shim.write_text('#!/bin/sh\necho run >> "$HOME/nvim-calls"\nPATH="$PATH:/usr/bin:/bin" exec "$TEST_NVIM" "$@"\n')
        shim.chmod(0o755)
        reconcile(error="pack_specs.lua")
        assert not (home / "nvim-calls").exists()

        nvim = shutil.which("nvim")
        if not nvim:
            return
        env["TEST_NVIM"] = nvim
        git = shutil.which("git")
        assert git
        (bin_dir / "git").symlink_to(git)
        # Borrow one existing revision as a disposable local plugin, without
        # committing anything or allowing Git to contact an external remote.
        origin = home / "origin.git"
        subprocess.run(
            [git, "clone", "--quiet", "--bare", "--depth=1", "--no-tags", ROOT.as_uri(), str(origin)],
            env=env, check=True,
        )
        # CI may check out a detached HEAD. Give vim.pack a default branch.
        subprocess.run([git, "-C", str(origin), "branch", "fixture", "HEAD"], env=env, check=True)
        subprocess.run([git, "-C", str(origin), "symbolic-ref", "HEAD", "refs/heads/fixture"], env=env, check=True)
        for name, script in {
            "gh": 'test "$*" = "auth token" && echo fixture',
            "make": (
                'test "$DOTFILES_RECONCILE_ACTIVE" = 1 && test "$GITHUB_TOKEN" = fixture && '
                'test "$*" = install_jsregexp && echo built > built'
            ),
        }.items():
            stub = bin_dir / name
            stub.write_text("#!/bin/sh\n" + script + "\n")
            stub.chmod(0o755)

        lua = home / ".config/nvim/lua"
        (lua / "config").mkdir(parents=True)
        (lua / "core").mkdir()
        source = ROOT / "private_dot_config/nvim/lua"
        for module in ("config/pack.lua", "core/env.lua"):
            shutil.copyfile(source / module, lua / module)
        specs = lua / "config/pack_specs.lua"
        specs.write_text(
            'return { plugins = { { name = "demo", build = "luasnip", src = "'
            + origin.as_uri() + '" } } }\n'
        )
        opt = home / ".local/share/nvim/site/pack/core/opt"
        lock = home / ".local/state/nvim/nvim-pack-lock.json"
        calls = home / "nvim-calls"
        first = reconcile()
        assert first["state"]["digests"]["nvim_plugins"] == "first", first
        assert (opt / "demo/built").is_file()
        assert list(json.loads(lock.read_text())["plugins"]) == ["demo"]
        assert not reconcile()["actions"]
        assert calls.read_text().splitlines() == ["run"]

        # Missing alone can wait. Drift plus an orphan needs an offline pass
        # but must not consume the new digest or install the missing plugin.
        (opt / "demo").rename(home / "aside")
        assert not reconcile("--no-externals")["actions"]
        assert calls.read_text().splitlines() == ["run"]
        (home / "aside").rename(opt / "orphan")
        digest("second")
        offline = reconcile("--no-externals")
        assert offline["state"]["digests"]["nvim_plugins"] == "first", offline
        assert not (opt / "orphan").exists() and not (opt / "demo").exists()
        assert not json.loads(lock.read_text())["plugins"]
        assert reconcile()["state"]["digests"]["nvim_plugins"] == "second"
        assert (opt / "demo/built").is_file()
        digest("third")
        assert reconcile("--no-externals")["state"]["digests"]["nvim_plugins"] == "third"
        assert calls.read_text().splitlines() == ["run"] * 4

        digest("failed")
        shim.chmod(0o644)
        assert reconcile(error="nvim not found")["state"]["digests"]["nvim_plugins"] == "third"
        shim.chmod(0o755)
        for body in (
            'error("fixture failure")',
            'vim.api.nvim_create_autocmd("PackChanged", {callback=function() error("fixture failure") end}); '
            'vim.api.nvim_exec_autocmds("PackChanged", {})',
        ):
            (lua / "config/pack.lua").write_text("return {reconcile = function() " + body + " end}\n")
            failed = reconcile(error="fixture failure")
            assert "exit 1" in failed["issues"][0], failed
            assert failed["state"]["digests"]["nvim_plugins"] == "third", failed

        # Older Neovim (< 0.13) must fail before loading pack.lua with a clean upgrade hint.
        shim.write_text(
            '#!/bin/sh\n'
            'PATH="$PATH:/usr/bin:/bin" exec "$TEST_NVIM" '
            '--cmd "lua local o=vim.fn; vim.fn=setmetatable({has=function() return 0 end},{__index=o}); '
            'vim.version=function() return {major=0,minor=12,patch=1} end" "$@"\n'
        )
        shim.chmod(0o755)
        old = reconcile(error="Neovim >= 0.13 required (found 0.12.1); run `dotfiles upgrade neovim` then `dotfiles sync`")
        assert "stack traceback" not in old["issues"][0], old
        assert old["state"]["digests"]["nvim_plugins"] == "third", old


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
            run_rec(["--domain", "toolchain", "--json"], env)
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
        assert "network wg on" in wg_log.read_text(encoding="utf-8")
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
        config_dir = ROOT / "private_dot_config/nvim/lua/config"
        rendered = subprocess.check_output([
            "chezmoi", "--source", str(ROOT), "--no-tty", "--override-data", json.dumps({"machine": machine}),
            "execute-template", "--file", str(config_dir / "pack_specs.lua.tmpl"),
        ])
        names = re.findall(r'^\t\t\tname = "([^"]+)",', rendered.decode(), re.MULTILINE)
        assert len(names) == 21 and names == sorted(set(names)), names
        selected = "neovim" in parsed["selection"]["mise"]
        assert parsed["nvim_plugins"] == (names if selected else []), machine
        catalog = parsed["upgrade_catalog"]
        plugins = {t["id"]: t for t in catalog["targets"] if t["layer"] == "nvim"}
        assert list(plugins) == parsed["nvim_plugins"], machine
        keys = [f"nvim:{name}" for name in plugins]
        assert catalog["groups"]["nvim"]["members"] == keys
        assert catalog["groups"]["editor"]["members"] == (["mise:neovim", *keys] if selected else [])
        if selected:
            assert plugins["catppuccin"]["backend_id"] == "catppuccin/nvim"
            assert plugins["rose-pine"]["requested"] == "HEAD"
            assert plugins["nvim-treesitter"]["version_kind"] == "branch"
            assert plugins["blink.cmp"]["version_kind"] == "semver"
            assert all(t["kind"] == "nvim" and not t["aliases"] and t["description"] for t in plugins.values())
            assert all(t["policy"] == ("track" if t["version_kind"] else "latest") for t in plugins.values())
        assert parsed["digests"]["nvim_plugins"] == hashlib.sha256(rendered + (config_dir / "pack.lua").read_bytes()).hexdigest()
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


def test_retired_rtk_cleanup_on_dev_apply() -> None:
    chezmoi = shutil.which("chezmoi")
    if not chezmoi:
        return
    with tempfile.TemporaryDirectory(prefix="dotfiles-retire-rtk-") as tmp:
        home = Path(tmp)
        retired_files = [
            home / ".pi/agent/extensions/rtk.ts",
            home / ".pi/agent/extensions/.rtk-agents",
            home / ".gemini/config/plugins/rtk/hooks.json",
            home / ".gemini/config/plugins/rtk/rules/AGENTS.md",
            home / ".gemini/antigravity-cli/plugin_data/rtk/state.json",
            home / ".claude/hooks/rtk-rewrite.sh",
            home / ".claude/RTK.md",
            home / ".codex/RTK.md",
            home / ".local/share/rtk/history.db",
            home / ".config/rtk/config.toml",
        ]
        for path in retired_files:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("stale\n", encoding="utf-8")

        keep_files = [
            home / ".pi/agent/extensions/custom.ts",
            home / ".gemini/config/plugins/other/plugin.json",
            home / ".claude/hooks/custom.sh",
        ]
        for path in keep_files:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("keep\n", encoding="utf-8")

        (home / ".claude/settings.json").write_text(
            json.dumps({
                "hooks": {
                    "PreToolUse": [
                        {"matcher": "Bash", "hooks": [{"type": "command", "command": "rtk hook claude"}]},
                        {"matcher": "Bash", "hooks": [{"type": "command", "command": "keep-claude-hook"}]},
                    ]
                }
            }),
            encoding="utf-8",
        )
        (home / ".codex/hooks.json").write_text(
            json.dumps({
                "hooks": {
                    "PreToolUse": [
                        {"matcher": "Bash", "hooks": [{"type": "command", "command": "rtk hook codex"}]},
                        {"matcher": "Bash", "hooks": [{"type": "command", "command": "keep-codex-hook"}]},
                    ]
                }
            }),
            encoding="utf-8",
        )

        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "PATH": f"{Path(sys.executable).parent}:{Path(chezmoi).parent}:/usr/bin:/bin",
        }
        base = [
            chezmoi,
            "--source",
            str(ROOT),
            "--destination",
            str(home),
            "--no-tty",
            "--config",
            str(home / ".config/chezmoi/chezmoi.toml"),
            "--persistent-state",
            str(home / "state.boltdb"),
        ]
        subprocess.run(
            base + [
                "init",
                "--apply",
                "--exclude",
                "externals,scripts",
                "--promptString",
                "machine=imrl",
                "--promptString",
                "theme=rose-pine",
            ],
            env=env,
            check=True,
            capture_output=True,
            text=True,
        )

        for rel in (
            ".pi/agent/extensions/rtk.ts",
            ".pi/agent/extensions/.rtk-agents",
            ".gemini/config/plugins/rtk",
            ".gemini/antigravity-cli/plugin_data/rtk",
            ".claude/hooks/rtk-rewrite.sh",
            ".claude/RTK.md",
            ".codex/RTK.md",
            ".local/share/rtk",
            ".config/rtk",
        ):
            assert not (home / rel).exists(), f"retired RTK artifact still exists: {rel}"

        for path in keep_files:
            assert path.read_text(encoding="utf-8") == "keep\n", path

        claude_out = json.loads((home / ".claude/settings.json").read_text(encoding="utf-8"))
        assert [h["command"] for g in claude_out["hooks"]["PreToolUse"] for h in g["hooks"]] == ["keep-claude-hook"]
        codex_out = json.loads((home / ".codex/hooks.json").read_text(encoding="utf-8"))
        assert [h["command"] for g in codex_out["hooks"]["PreToolUse"] for h in g["hooks"]] == ["keep-codex-hook"]

        ver = subprocess.run(
            base + ["verify", "--exclude", "externals,scripts"],
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        assert ver.returncode == 0, f"chezmoi verify failed after RTK retirement: {ver.stdout}\n{ver.stderr}"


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


def main() -> int:
    test_trigger_scoping_and_reentrancy()
    test_skills_zotero_cli_sync_and_cli_subcommand()
    test_pnpm_store_shadow_cleanup_and_legacy_markers()
    test_nvim_reconcile()
    test_pixi_mise_order_and_chezmoi_handoff()
    test_failed_mise_defers_pixi_migrations()
    test_pixi_requires_independent_chezmoi()
    test_fail_closed_config_and_system_source()
    test_user_services_narrow_hook_digests_and_daemonless_wg()
    test_secrets_temp_key_cleanup_on_validation_failure()
    test_system_tree_digest_in_reconcile_json()
    test_apt_handoff()
    test_single_pass_chezmoi_apply_and_verify_without_exclude_scripts()
    test_retired_rtk_cleanup_on_dev_apply()
    test_integrations_age_textconv_uses_live_chezmoi()
    print("ok       dotfiles-reconcile: trigger scoping, fail-closed guards, skills -I, pnpm, shadow cleanup, WG/secrets, and single-pass verify pass")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
