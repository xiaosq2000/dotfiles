"""Unified test suite runnable via `python3 -m unittest discover -s tests -v` or `pytest`.

Split into three test classes so CI jobs can run the matching subset cleanly:
  - UnitChecks:       pure offline checks (no chezmoi or gitleaks required)
  - ChezmoiChecks:    template rendering and chezmoi-backed behavioral checks
  - SecretHookChecks: local Gitleaks pre-commit/pre-push hook tests
"""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
TESTS = ROOT / "tests"


def _run_script(argv):
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    result = subprocess.run(argv, cwd=ROOT, env=env, text=True, capture_output=True, check=False)
    if result.returncode != 0:
        detail = "\n".join(part for part in (result.stdout.strip(), result.stderr.strip()) if part)
        raise AssertionError(f"Command {' '.join(argv)} failed (exit {result.returncode}):\n{detail}")


class UnitChecks(unittest.TestCase):
    def test_mise_catalog_schema(self):
        catalog = tomllib.loads((ROOT / ".chezmoidata/mise.toml").read_text(encoding="utf-8"))["mise"]
        bundles = tomllib.loads((ROOT / ".chezmoidata/tools.toml").read_text(encoding="utf-8"))["bundles"]
        self.assertTrue(catalog)
        for tool_id, spec in catalog.items():
            self.assertIsInstance(spec.get("tool"), str, f"{tool_id} missing tool string")
            self.assertTrue(spec["tool"].strip(), f"{tool_id} has empty tool string")
        for bundle_name, bundle in bundles.items():
            for tool_id in bundle.get("mise", []):
                self.assertIn(tool_id, catalog, f"bundle {bundle_name} selects unknown mise tool {tool_id}")
        cli_cargo = tomllib.loads((ROOT / "cli/Cargo.toml").read_text(encoding="utf-8"))
        self.assertEqual(
            catalog["dotfiles-cli"].get("version"),
            cli_cargo["package"]["version"],
            ".chezmoidata/mise.toml [mise.dotfiles-cli].version must match cli/Cargo.toml",
        )

    def test_system_packages_schema(self):
        tools = tomllib.loads((ROOT / ".chezmoidata/tools.toml").read_text(encoding="utf-8"))
        sys_pkgs = tools.get("system_packages", {})
        bundles = tools["bundles"]
        self.assertTrue(sys_pkgs)
        for pkg_id, spec in sys_pkgs.items():
            probes = spec.get("probe")
            self.assertIsInstance(probes, list, f"{pkg_id} missing probe list")
            self.assertTrue(probes, f"{pkg_id} probe list is empty")
            for p in probes:
                self.assertTrue(isinstance(p, str) and p.startswith("/"), f"{pkg_id} invalid probe {p!r}")
            has_distro = any(isinstance(spec.get(k), list) and spec[k] for k in ("apt", "dnf", "pacman", "zypper"))
            self.assertTrue(has_distro, f"{pkg_id} must declare at least one distro package list")
        for bundle_name, bundle in bundles.items():
            for pkg_id in bundle.get("system_packages", []):
                self.assertIn(pkg_id, sys_pkgs, f"bundle {bundle_name} selects unknown system_package {pkg_id}")

    def test_system_policy_schema_and_coverage(self):
        policy = tomllib.loads((ROOT / ".chezmoidata/system.toml").read_text(encoding="utf-8"))["system_policy"]
        manifest_path = policy.get("manifest_path", "")
        self.assertTrue(isinstance(manifest_path, str) and manifest_path.startswith("/"))
        prefixes = policy.get("allowed_prune_prefixes", [])
        self.assertTrue(prefixes, "allowed_prune_prefixes must not be empty")
        for prefix in prefixes:
            self.assertTrue(isinstance(prefix, str) and prefix.startswith("/"), f"invalid prefix {prefix!r}")
            self.assertNotIn("..", prefix, f"prefix must not contain ..: {prefix!r}")

        def is_allowed(path: str) -> bool:
            return any(
                (path.startswith(p) and len(path) > len(p)) if p.endswith("/") else (path == p)
                for p in prefixes
            )

        sys_dir = ROOT / "system"
        for root_dir in sorted(p for p in sys_dir.iterdir() if p.is_dir()):
            for src in sorted(root_dir.rglob("*")):
                if not src.is_file():
                    continue
                rel = src.relative_to(root_dir).as_posix()
                if "__pycache__/" in f"/{rel}" or rel.endswith((".pyc", ".pyo")):
                    continue
                dst = f"/{rel}"
                self.assertTrue(
                    is_allowed(dst),
                    f"tracked system file {dst} is not covered by system_policy.allowed_prune_prefixes",
                )

        for entry in policy.get("superseded_files", []):
            old_path = entry.get("path", "")
            self.assertTrue(is_allowed(old_path), f"superseded_files entry {old_path!r} outside allowlist")

    def test_repo_invariants(self):
        _run_script([sys.executable, str(TESTS / "check_repo_invariants.py")])

    def test_shell_invariants(self):
        _run_script([sys.executable, str(TESTS / "check_shell_invariants.py")])

    def test_fetch_offline(self):
        _run_script([sys.executable, str(TESTS / "check_fetch.py")])

    def test_upgrade_toolchain(self):
        _run_script([sys.executable, str(TESTS / "check_upgrade.py")])

    def test_zotero_pmlr(self):
        _run_script([sys.executable, str(TESTS / "check_zotero_pmlr.py")])

    def test_ui_library(self):
        _run_script([sys.executable, str(TESTS / "check_ui.py")])

    def test_zsh_worktree_picker(self):
        _run_script([sys.executable, str(TESTS / "check_wt.py")])

    def test_texlive_path_selection(self):
        _run_script([sys.executable, str(TESTS / "check_texlive_path.py")])

    def test_agent_reconcile_and_notify(self):
        _run_script([sys.executable, str(TESTS / "check_agent_reconcile.py")])

    def test_agent_jail_and_policy(self):
        _run_script([sys.executable, str(TESTS / "check_agent_jail.py")])

    def test_key_guard_cases(self):
        _run_script(["bash", str(ROOT / ".github/scripts/check-key-guard.sh")])

    def test_ste_lint_selftest(self):
        _run_script([
            sys.executable,
            str(ROOT / "private_dot_agents/skills/asd-ste100/scripts/executable_ste-lint.py"),
            "--selftest",
        ])

    def test_academic_research_skill_assets(self):
        skill_root = ROOT / "private_dot_agents/skills/academic-research"
        _run_script([
            sys.executable,
            str(skill_root / "scripts/executable_audit-overleaf.py"),
            "--selftest",
        ])
        _run_script([
            sys.executable,
            str(skill_root / "scripts/executable_lint-manuscript.py"),
            "--selftest",
        ])
        theme = tomllib.loads(
            (skill_root / "resources/paper_theme.toml").read_text(encoding="utf-8")
        )
        self.assertTrue(theme.get("palettes"), "paper_theme.toml missing palettes")
        self.assertTrue(theme.get("font_presets"), "paper_theme.toml missing font_presets")
        self.assertTrue(theme.get("venues"), "paper_theme.toml missing venues")


class ChezmoiChecks(unittest.TestCase):
    def test_chezmoi_invariants(self):
        _run_script([sys.executable, str(TESTS / "check_chezmoi_invariants.py")])

    def test_render_all_machines_and_themes(self):
        _run_script([sys.executable, str(TESTS / "check_render.py")])

    def test_system_files_manifest_prune_guardrails(self):
        with tempfile.TemporaryDirectory(prefix="dotfiles-sysprune-") as tmp:
            root = Path(tmp)
            allowed_dir = root / "allowed"
            blocked_dir = root / "blocked"
            allowed_dir.mkdir()
            blocked_dir.mkdir()
            safe_stale = allowed_dir / "obsolete.conf"
            unsafe_file = blocked_dir / "keep.conf"
            safe_stale.write_text("old\n", encoding="utf-8")
            unsafe_file.write_text("keep\n", encoding="utf-8")

            manifest = root / "managed-system-files"
            manifest.write_text(
                "\n".join([
                    "# Managed by dotfiles (chezmoi system/)",
                    str(safe_stale),
                    str(unsafe_file),
                    f"{allowed_dir}/../blocked/keep.conf",
                ]) + "\n",
                encoding="utf-8",
            )

            override = {
                "machine": "workstation",
                "system_policy": {
                    "manifest_path": str(manifest),
                    "allowed_prune_prefixes": [f"{allowed_dir}/"],
                    "superseded_files": [],
                },
            }
            rendered = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--no-tty",
                    "--override-data", json.dumps(override),
                    "execute-template", "--file",
                    str(ROOT / ".chezmoiscripts/run_after_80-system-files.sh.tmpl"),
                ],
                text=True,
            )
            subprocess.run(["sh", "-n"], input=rendered, text=True, check=True)
            subprocess.run(["shellcheck", "--severity=warning", "-"], input=rendered, text=True, check=True)
            self.assertIn(f"sudo -n rm -f '{safe_stale}'", rendered)
            self.assertNotIn(str(unsafe_file), rendered)
            self.assertNotIn("keep.conf", rendered)

            # DOTFILES_SKIP_SYSTEM=1 must exit 0 without modifying files.
            skip_res = subprocess.run(
                ["sh", "-s"],
                input=rendered,
                env={**os.environ, "DOTFILES_SKIP_SYSTEM": "1"},
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(skip_res.returncode, 0, skip_res.stderr)
            self.assertTrue(safe_stale.exists())

            # Retiring a loopback sshd policy drop-in when no desired sshd policy remains must
            # disable the listener rather than enabling an unrestricted default sshd/ssh.socket.
            retired_sshd_dir = root / "etc/ssh/sshd_config.d"
            retired_sshd_dir.mkdir(parents=True)
            retired_sshd = retired_sshd_dir / "10-dotfiles-loopback.conf"
            retired_sshd.write_text("ListenAddress 127.0.0.1:22\n", encoding="utf-8")
            retire_manifest = root / "managed-system-files-retire"
            retire_manifest.write_text(
                f"# Managed by dotfiles (chezmoi system/)\n{retired_sshd}\n",
                encoding="utf-8",
            )
            retire_override = {
                "machine": "workstation",
                "system_policy": {
                    "manifest_path": str(retire_manifest),
                    "allowed_prune_prefixes": [f"{retired_sshd_dir}/"],
                    "superseded_files": [],
                    "test_root_prefix": str(root),
                },
            }
            retire_rendered = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--no-tty",
                    "--override-data", json.dumps(retire_override),
                    "execute-template", "--file",
                    str(ROOT / ".chezmoiscripts/run_after_80-system-files.sh.tmpl"),
                ],
                text=True,
            )
            subprocess.run(["sh", "-n"], input=retire_rendered, text=True, check=True)
            subprocess.run(["shellcheck", "--severity=warning", "-"], input=retire_rendered, text=True, check=True)
            self.assertIn("disabled retired dotfiles ssh listener", retire_rendered)
            self.assertIn("systemctl disable --now", retire_rendered)
            for ssh_enable in (
                "systemctl enable --now ssh.socket",
                "systemctl enable --now sshd.socket",
                "systemctl enable --now ssh.service",
                "systemctl enable --now sshd.service",
            ):
                self.assertNotIn(ssh_enable, retire_rendered)

            # Activating laptop loopback sshd policy must run `sshd -t` preflight and reload
            # socket/service without triggering the retire branch.
            laptop_override = {
                "machine": "laptop",
                "system_policy": {
                    "manifest_path": str(root / "empty-laptop-manifest"),
                    "allowed_prune_prefixes": [],
                    "superseded_files": [],
                    "test_root_prefix": str(root),
                },
            }
            laptop_rendered = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--no-tty",
                    "--override-data", json.dumps(laptop_override),
                    "execute-template", "--file",
                    str(ROOT / ".chezmoiscripts/run_after_80-system-files.sh.tmpl"),
                ],
                text=True,
            )
            subprocess.run(["sh", "-n"], input=laptop_rendered, text=True, check=True)
            subprocess.run(["shellcheck", "--severity=warning", "-"], input=laptop_rendered, text=True, check=True)
            self.assertIn('sudo -n "$SSHD_BIN" -t', laptop_rendered)
            self.assertIn("systemctl enable --now ssh.socket", laptop_rendered)
            self.assertNotIn("disabled retired dotfiles ssh listener", laptop_rendered)

            # Verify laptop manifest includes deterministic `# logind-sha256:` matching doctor.rs
            # and that retiring a logind drop-in still retries SIGHUP when the old manifest carries
            # `# logind-sha256:` even after the file itself was removed on a prior failed HUP.
            m_man = re.search(
                r"cat <<'DOTFILES_MANIFEST_EOF' >\"\$manifest_tmp\"\n(.*?)\nDOTFILES_MANIFEST_EOF",
                laptop_rendered,
                re.DOTALL,
            )
            self.assertIsNotNone(m_man, "laptop manifest heredoc missing")
            lid_bytes = (ROOT / "system/laptop/etc/systemd/logind.conf.d/10-dotfiles-lid.conf").read_bytes()
            lid_part = f"/etc/systemd/logind.conf.d/10-dotfiles-lid.conf={hashlib.sha256(lid_bytes).hexdigest()}"
            expected_logind_sha = hashlib.sha256(lid_part.encode()).hexdigest()
            self.assertIn(f"# logind-sha256: {expected_logind_sha}\n", m_man.group(1) + "\n")

            logind_retry_manifest = root / "logind-retry-manifest"
            logind_retry_manifest.write_text(
                f"# Managed by dotfiles (chezmoi system/)\n# logind-sha256: {expected_logind_sha}\n",
                encoding="utf-8",
            )
            logind_retry_override = {
                "machine": "workstation",
                "system_policy": {
                    "manifest_path": str(logind_retry_manifest),
                    "allowed_prune_prefixes": [],
                    "superseded_files": [],
                    "test_root_prefix": str(root),
                },
            }
            logind_retry_rendered = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--no-tty",
                    "--override-data", json.dumps(logind_retry_override),
                    "execute-template", "--file",
                    str(ROOT / ".chezmoiscripts/run_after_80-system-files.sh.tmpl"),
                ],
                text=True,
            )
            self.assertIn(
                "sudo -n systemctl kill --kill-who=main -s HUP systemd-logind.service",
                logind_retry_rendered,
            )

    def test_alma_user_units_convergence(self):
        with tempfile.TemporaryDirectory(prefix="dotfiles-alma-units-") as tmp:
            home = Path(tmp) / "home"
            xdg_state = Path(tmp) / "custom-state"
            home.mkdir()
            xdg_state.mkdir()
            env = {
                **os.environ,
                "HOME": str(home),
                "XDG_STATE_HOME": str(xdg_state),
                "XDG_CONFIG_HOME": str(home / ".config"),
            }
            override = {"machine": "workstation"}

            def render_units():
                return subprocess.check_output(
                    [
                        "chezmoi", "--source", str(ROOT), "--destination", str(home), "--no-tty",
                        "--override-data", json.dumps(override),
                        "execute-template", "--file",
                        str(ROOT / ".chezmoiscripts/run_after_85-user-units.sh.tmpl"),
                    ],
                    env=env,
                    text=True,
                )

            # 1) Fresh install before payload exists: must not start missing binary, records alma-bin=absent.
            r1 = render_units()
            subprocess.run(["sh", "-n"], input=r1, text=True, check=True)
            subprocess.run(["shellcheck", "--severity=warning", "-"], input=r1, text=True, check=True)
            self.assertIn("alma-bin=absent", r1)
            self.assertNotIn("systemctl --user start alma-server.service", r1)
            self.assertNotIn("systemctl --user restart --no-block alma-server.service", r1)

            # Simulate converged on-disk links + state written by hook 85, then hook 90 installing
            # the payload and updating alma-bin=<size>:<mtime> in user-units.state.
            m_state = re.search(
                r"cat <<'DOTFILES_USER_UNITS_EOF' >\"\$state_file\"\n(.*?)\nDOTFILES_USER_UNITS_EOF",
                r1,
                re.DOTALL,
            )
            self.assertIsNotNone(m_state)
            wants = home / ".config/systemd/user/default.target.wants"
            wants.mkdir(parents=True)
            (wants / "ssh-tunnel@imrl.service").symlink_to("../ssh-tunnel@.service")
            (wants / "alma-server.service").symlink_to("../alma-server.service")
            (home / ".local/share/dotfiles/wg").mkdir(parents=True)
            (home / ".local/share/dotfiles/alma").mkdir(parents=True)
            alma_bin = home / ".local/opt/dotfiles/alma-server/current/bin/alma-server"
            alma_bin.parent.mkdir(parents=True)
            alma_bin.write_text("#!/bin/sh\necho v1\n", encoding="utf-8")
            alma_bin.chmod(0o755)
            st1 = alma_bin.stat()
            bin_id1 = f"{st1.st_size}:{int(st1.st_mtime)}"
            state_file = home / ".local/state/dotfiles/user-units.state"
            state_file.parent.mkdir(parents=True)
            state_file.write_text(
                m_state.group(1).replace("alma-bin=absent", f"alma-bin={bin_id1}") + "\n",
                encoding="utf-8",
            )

            # 2) Immediate second apply after fetch sync must render empty (zero second restart).
            r2 = render_units()
            self.assertEqual(r2.strip(), "", f"expected empty second render, got:\n{r2}")

            # 3) Replacing payload version changes size:mtime and triggers synchronous restart.
            alma_bin.write_text("#!/bin/sh\necho v2-upgraded\n", encoding="utf-8")
            r3 = render_units()
            self.assertIn("systemctl --user restart alma-server.service", r3)
            self.assertNotIn("--no-block alma-server.service", r3)

            # 4) Explicit off under relocated XDG_STATE_HOME stops Alma and converges on second pass.
            off_flag = xdg_state / "dotfiles/alma/enabled"
            off_flag.parent.mkdir(parents=True)
            off_flag.write_text("0\n", encoding="utf-8")
            r4 = render_units()
            self.assertIn("systemctl --user stop alma-server.service", r4)
            m_off = re.search(
                r"cat <<'DOTFILES_USER_UNITS_EOF' >\"\$state_file\"\n(.*?)\nDOTFILES_USER_UNITS_EOF",
                r4,
                re.DOTALL,
            )
            self.assertIsNotNone(m_off)
            (wants / "alma-server.service").unlink()
            state_file.write_text(m_off.group(1) + "\n", encoding="utf-8")
            r5 = render_units()
            self.assertEqual(r5.strip(), "", f"expected empty converged off render, got:\n{r5}")

    def test_git_xdg_config(self):
        _run_script([sys.executable, str(TESTS / "check_git_difftastic.py")])

    def test_herdr_theme_preservation(self):
        _run_script([sys.executable, str(TESTS / "check_herdr_theme.py")])

    def test_pi_settings_and_packages(self):
        _run_script([sys.executable, str(TESTS / "check_pi.py")])

    def test_zotero_profile_setup(self):
        _run_script([sys.executable, str(TESTS / "check_zotero_profile.py")])

    @unittest.skipIf(os.environ.get("SKIP_RUST_CLI") == "1", "Rust CLI binary tested in CI cli job")
    def test_dotfiles_cli(self):
        _run_script([sys.executable, str(TESTS / "check_dotfiles_cli.py")])


class SecretHookChecks(unittest.TestCase):
    @unittest.skipIf(os.environ.get("SKIP_GITLEAKS") == "1", "Gitleaks binary skipped in CI checks job")
    def test_secret_hooks(self):
        _run_script([sys.executable, str(TESTS / "check_secrets_tests.py")])


if __name__ == "__main__":
    unittest.main(verbosity=2)
