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
import shutil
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

            # Verify laptop manifest includes deterministic `# logind-sha256:` matching doctor.rs,
            # Verify the pending manifest is written after file installation and BEFORE
            # `systemctl daemon-reload` / `SIGHUP` so a daemon-reload or HUP failure still
            # preserves ownership and triggers HUP retry on the next run.
            self.assertIn("DOTFILES_PENDING_MANIFEST_EOF", laptop_rendered)
            self.assertIn("# logind-sha256: pending\n", laptop_rendered)
            self.assertLess(
                laptop_rendered.index("DOTFILES_PENDING_MANIFEST_EOF"),
                laptop_rendered.index("sudo -n systemctl daemon-reload"),
            )

            # Live mid-run crash test: execute laptop_rendered up to a failing `systemctl daemon-reload`,
            # confirm 10-dotfiles-lid.conf was recorded immediately in the manifest with pending HUP,
            # then deselect laptop (render workstation) and verify 10-dotfiles-lid.conf is pruned + HUPed.
            crash_root = root / "crash-root"
            crash_stub = root / "crash-stub-bin"
            crash_root.mkdir()
            crash_stub.mkdir()
            crash_manifest = root / "crash-laptop-manifest"
            crash_laptop_override = {
                "machine": "laptop",
                "system_policy": {
                    "manifest_path": str(crash_manifest),
                    "allowed_prune_prefixes": [],
                    "superseded_files": [],
                    "test_root_prefix": str(crash_root),
                },
            }
            crash_rendered = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--no-tty",
                    "--override-data", json.dumps(crash_laptop_override),
                    "execute-template", "--file",
                    str(ROOT / ".chezmoiscripts/run_after_80-system-files.sh.tmpl"),
                ],
                text=True,
            )
            real_install = shutil.which("install") or "/usr/bin/install"
            real_rm = shutil.which("rm") or "/bin/rm"
            real_rmdir = shutil.which("rmdir") or "/bin/rmdir"
            real_mktemp = shutil.which("mktemp") or "/usr/bin/mktemp"
            real_mv = shutil.which("mv") or "/bin/mv"
            (crash_stub / "sudo").write_text(
                "#!/bin/sh\n"
                'if [ "$1" = "-n" ]; then shift; fi\n'
                'if [ "$1" = "true" ]; then exit 0; fi\n'
                'if [ "$1" = "install" ]; then\n'
                "  shift\n"
                "  dir_mode=0; mode=0644; src=''; dst=''\n"
                "  while [ $# -gt 0 ]; do\n"
                '    case "$1" in\n'
                '      -d) dir_mode=1; shift ;;\n'
                '      -D) shift ;;\n'
                '      -o|-g) shift 2 ;;\n'
                '      -m) mode="$2"; shift 2 ;;\n'
                '      *) if [ "$dir_mode" -eq 1 ]; then dst="$1"; elif [ -z "$src" ]; then src="$1"; else dst="$1"; fi; shift ;;\n'
                "    esac\n"
                "  done\n"
                f'  case "$dst" in\n'
                f'    {str(root)}/*|{str(root)}) target="$dst" ;;\n'
                f'    *) target={str(crash_root)!r}"$dst" ;;\n'
                "  esac\n"
                '  if [ "$dir_mode" -eq 1 ]; then\n'
                f'    exec {real_install!r} -d -m "$mode" "$target"\n'
                "  fi\n"
                f'  exec {real_install!r} -D -m "$mode" "$src" "$target"\n'
                "fi\n"
                'if [ "$1" = "rm" ] || [ "$1" = "rmdir" ]; then\n'
                '  op="$1"; shift\n'
                '  if [ "$op" = "rm" ]; then bin=' + repr(real_rm) + '; else bin=' + repr(real_rmdir) + '; fi\n'
                '  last=""; flags=""\n'
                '  for a in "$@"; do\n'
                '    case "$a" in\n'
                '      -*) flags="$flags $a" ;;\n'
                f'      {str(root)}/*) last="$a" ;;\n'
                f'      /*) last={str(crash_root)!r}"$a" ;;\n'
                '      *) last="$a" ;;\n'
                '    esac\n'
                '  done\n'
                '  # shellcheck disable=SC2086\n'
                '  exec "$bin" $flags "$last"\n'
                "fi\n"
                'if [ "$1" = "mktemp" ]; then\n'
                '  shift\n'
                f'  case "$1" in\n'
                f'    {str(root)}/*|{str(crash_root)}/*) exec {real_mktemp!r} "$1" ;;\n'
                '    *) echo "unexpected sudo mktemp path: $1" >&2; exit 99 ;;\n'
                '  esac\n'
                'fi\n'
                'if [ "$1" = "mv" ]; then\n'
                '  shift\n'
                '  for a in "$@"; do\n'
                '    case "$a" in\n'
                f'      -*|{str(root)}/*|{str(crash_root)}/*) ;;\n'
                '      *) echo "unexpected sudo mv path: $a" >&2; exit 99 ;;\n'
                '    esac\n'
                '  done\n'
                f'  exec {real_mv!r} "$@"\n'
                'fi\n'
                'case "$1" in\n'
                f'  systemctl|sysctl|udevadm|dpkg-query|nmcli|keyd|keyd.rvaiya|apt-get|dnf|pacman|zypper)\n'
                f'    cmd="$1"; shift; exec {str(crash_stub)!r}/"$cmd" "$@" ;;\n'
                '  env)\n'
                '    shift\n'
                '    while [ $# -gt 0 ]; do\n'
                '      case "$1" in\n'
                '        *=*) shift ;;\n'
                '        *) break ;;\n'
                '      esac\n'
                '    done\n'
                '    case "$1" in\n'
                '      apt-get|dnf|pacman|zypper) exit 0 ;;\n'
                '      *) echo "unexpected sudo env command: $*" >&2; exit 99 ;;\n'
                '    esac\n'
                '    ;;\n'
                '  */sshd|sshd)\n'
                '    if [ "${2:-}" = "-t" ]; then exit 0; fi\n'
                '    echo "unexpected sudo sshd command: $*" >&2; exit 99 ;;\n'
                '  *)\n'
                '    echo "unexpected sudo command: $*" >&2; exit 99 ;;\n'
                'esac\n',
                encoding="utf-8",
            )
            (crash_stub / "sudo").chmod(0o755)
            for noop_cmd in ("apt-get", "dnf", "pacman", "zypper", "nmcli", "keyd", "keyd.rvaiya"):
                (crash_stub / noop_cmd).write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                (crash_stub / noop_cmd).chmod(0o755)
            (crash_stub / "dpkg-query").write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
            (crash_stub / "dpkg-query").chmod(0o755)
            (crash_stub / "sysctl").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            (crash_stub / "sysctl").chmod(0o755)
            (crash_stub / "udevadm").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            (crash_stub / "udevadm").chmod(0o755)
            (crash_stub / "cc").write_text(
                '#!/bin/sh\nout=""\nwhile [ $# -gt 0 ]; do\n'
                '  if [ "$1" = "-o" ]; then out="$2"; shift 2; else shift; fi\n'
                'done\n[ -n "$out" ] && : > "$out"\nexit 0\n',
                encoding="utf-8",
            )
            (crash_stub / "cc").chmod(0o755)
            (crash_stub / "systemctl").write_text(
                '#!/bin/sh\nif [ "$1" = "daemon-reload" ]; then exit 1; fi\nexit 0\n',
                encoding="utf-8",
            )
            (crash_stub / "systemctl").chmod(0o755)
            crash_env = {**os.environ, "PATH": f"{crash_stub}{os.pathsep}{os.environ.get('PATH', '')}"}
            crash_run = subprocess.run(
                ["sh", "-s"],
                input=crash_rendered,
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertNotEqual(crash_run.returncode, 0, "expected daemon-reload failure")
            self.assertTrue((crash_root / "etc/systemd/logind.conf.d/10-dotfiles-lid.conf").is_file())
            crash_manifest_txt = crash_manifest.read_text(encoding="utf-8")
            self.assertIn("# logind-sha256: pending\n", crash_manifest_txt)
            self.assertIn("/etc/systemd/logind.conf.d/10-dotfiles-lid.conf\n", crash_manifest_txt)

            deselect_override = {
                "machine": "workstation",
                "system_policy": {
                    "manifest_path": str(crash_manifest),
                    "allowed_prune_prefixes": ["/etc/systemd/logind.conf.d/"],
                    "superseded_files": [],
                    "test_root_prefix": str(crash_root),
                },
            }
            deselect_rendered = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--no-tty",
                    "--override-data", json.dumps(deselect_override),
                    "execute-template", "--file",
                    str(ROOT / ".chezmoiscripts/run_after_80-system-files.sh.tmpl"),
                ],
                text=True,
            )
            subprocess.run(["sh", "-n"], input=deselect_rendered, text=True, check=True)
            subprocess.run(["shellcheck", "--severity=warning", "-"], input=deselect_rendered, text=True, check=True)
            self.assertIn("sudo -n mv -fT", deselect_rendered)
            self.assertIn("sudo -n rm -f '/etc/systemd/logind.conf.d/10-dotfiles-lid.conf'", deselect_rendered)
            self.assertIn("DOTFILES_PENDING_MANIFEST_EOF", deselect_rendered)
            self.assertIn("sudo -n systemctl kill --kill-who=main -s HUP systemd-logind.service", deselect_rendered)

            # Execute deselection live against crash_root and verify removal, HUP, and converged manifest.
            deselect_sc_log = root / "deselect-systemctl.log"
            (crash_stub / "systemctl").write_text(
                "#!/bin/sh\n"
                f"printf '%s\\n' \"$*\" >> {str(deselect_sc_log)!r}\n"
                'if [ "$1" = "is-active" ] && [ "$2" = "--quiet" ] && [ "$3" = "systemd-logind.service" ]; then exit 0; fi\n'
                'if [ "$1" = "is-active" ]; then exit 3; fi\n'
                "exit 0\n",
                encoding="utf-8",
            )
            (crash_stub / "systemctl").chmod(0o755)
            deselect_exec_script = (
                deselect_rendered
                .replace(
                    "[ -f '/etc/systemd/logind.conf.d/10-dotfiles-lid.conf' ] || [ -L '/etc/systemd/logind.conf.d/10-dotfiles-lid.conf' ]",
                    f"[ -f '{crash_root}/etc/systemd/logind.conf.d/10-dotfiles-lid.conf' ] || [ -L '{crash_root}/etc/systemd/logind.conf.d/10-dotfiles-lid.conf' ]",
                )
                .replace(
                    "[ -d '/etc/systemd/logind.conf.d' ]",
                    f"[ -d '{crash_root}/etc/systemd/logind.conf.d' ]",
                )
            )
            deselect_run = subprocess.run(
                ["sh", "-s"],
                input=deselect_exec_script,
                env={**crash_env, "DOTFILES_SKIP_INITRAMFS": "1"},
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(deselect_run.returncode, 0, deselect_run.stderr)
            self.assertFalse((crash_root / "etc/systemd/logind.conf.d/10-dotfiles-lid.conf").exists())
            self.assertIn("kill --kill-who=main -s HUP systemd-logind.service", deselect_sc_log.read_text(encoding="utf-8"))
            final_deselect_manifest = crash_manifest.read_text(encoding="utf-8")
            self.assertNotIn("/etc/systemd/logind.conf.d/10-dotfiles-lid.conf", final_deselect_manifest)
            self.assertNotIn("# logind-sha256:", final_deselect_manifest)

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

            # Repairing on-disk drift of an already-converged logind drop-in must install the
            # file, then write `# logind-sha256: pending` BEFORE HUP so a failed HUP retries.
            converged_manifest = root / "laptop-converged-manifest"
            converged_manifest.write_text(m_man.group(1) + "\n", encoding="utf-8")
            converged_manifest.chmod(0o644)
            drifted_lid = root / "etc/systemd/logind.conf.d/10-dotfiles-lid.conf"
            drifted_lid.parent.mkdir(parents=True, exist_ok=True)
            drifted_lid.write_text("# drifted\n", encoding="utf-8")
            drifted_lid.chmod(0o644)
            drift_override = {
                "machine": "laptop",
                "system_policy": {
                    "manifest_path": str(converged_manifest),
                    "allowed_prune_prefixes": [],
                    "superseded_files": [],
                    "test_root_prefix": str(root),
                },
            }
            drift_rendered = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--no-tty",
                    "--override-data", json.dumps(drift_override),
                    "execute-template", "--file",
                    str(ROOT / ".chezmoiscripts/run_after_80-system-files.sh.tmpl"),
                ],
                text=True,
            )
            subprocess.run(["sh", "-n"], input=drift_rendered, text=True, check=True)
            subprocess.run(["shellcheck", "--severity=warning", "-"], input=drift_rendered, text=True, check=True)
            idx_pending = drift_rendered.index("# logind-sha256: pending")
            idx_install_lid = drift_rendered.index("'/etc/systemd/logind.conf.d/10-dotfiles-lid.conf'")
            idx_hup = drift_rendered.index("sudo -n systemctl kill --kill-who=main -s HUP systemd-logind.service")
            idx_final = drift_rendered.index(f"# logind-sha256: {expected_logind_sha}")
            self.assertTrue(
                idx_install_lid < idx_pending < idx_hup < idx_final,
                (idx_install_lid, idx_pending, idx_hup, idx_final),
            )

            # Re-rendering after the file was repaired on disk while manifest still says
            # `# logind-sha256: pending` (prior HUP failed) must still emit SIGHUP.
            drifted_lid.write_bytes(lid_bytes)
            drifted_lid.chmod(0o644)
            converged_manifest.write_text(
                m_man.group(1).replace(f"# logind-sha256: {expected_logind_sha}", "# logind-sha256: pending") + "\n",
                encoding="utf-8",
            )
            pending_retry_rendered = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--no-tty",
                    "--override-data", json.dumps(drift_override),
                    "execute-template", "--file",
                    str(ROOT / ".chezmoiscripts/run_after_80-system-files.sh.tmpl"),
                ],
                text=True,
            )
            self.assertIn(
                "sudo -n systemctl kill --kill-who=main -s HUP systemd-logind.service",
                pending_retry_rendered,
            )
            self.assertIn(f"# logind-sha256: {expected_logind_sha}", pending_retry_rendered)

    def test_alma_user_units_convergence(self):
        with tempfile.TemporaryDirectory(prefix="dotfiles-alma-units-") as tmp:
            root = Path(tmp)
            home = root / "home"
            xdg_state = root / "custom-state"
            stub_bin = root / "stub-bin"
            home.mkdir()
            xdg_state.mkdir()
            stub_bin.mkdir()

            sc_log = root / "systemctl.log"
            sc_active = root / "alma.active"
            stub_sc = stub_bin / "systemctl"
            stub_sc.write_text(
                "#!/bin/sh\n"
                f"LOG={str(sc_log)!r}\n"
                f"ACTIVE={str(sc_active)!r}\n"
                "printf '%s\\n' \"$*\" >> \"$LOG\"\n"
                "case \"$*\" in\n"
                "  *'show-environment'*) exit 0 ;;\n"
                "  *'list-units'*)\n"
                "    if [ -f \"$ACTIVE\" ]; then echo 'alma-server.service loaded active running Alma'; fi\n"
                "    exit 0 ;;\n"
                "  *'is-active --quiet alma-server.service'*)\n"
                "    [ -f \"$ACTIVE\" ] && exit 0 || exit 3 ;;\n"
                "  *'is-active --quiet'*)\n"
                "    exit 3 ;;\n"
                "  *'start alma-server.service'*|*'restart alma-server.service'*)\n"
                "    : > \"$ACTIVE\"; exit 0 ;;\n"
                "  *'stop alma-server.service'*)\n"
                "    rm -f \"$ACTIVE\"; exit 0 ;;\n"
                "  *) exit 0 ;;\n"
                "esac\n",
                encoding="utf-8",
            )
            stub_sc.chmod(0o755)

            env = {
                **os.environ,
                "HOME": str(home),
                "XDG_STATE_HOME": str(xdg_state),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "PATH": f"{stub_bin}{os.pathsep}{os.environ.get('PATH', '')}",
            }
            override = {"machine": "workstation"}

            def render_script(rel_path):
                return subprocess.check_output(
                    [
                        "chezmoi", "--source", str(ROOT), "--destination", str(home), "--no-tty",
                        "--override-data", json.dumps(override),
                        "execute-template", "--file",
                        str(ROOT / rel_path),
                    ],
                    env=env,
                    text=True,
                )

            # 1) Execute rendered hook 85 before payload exists: must not start missing binary,
            #    must record alma-bin=absent and create default.target.wants symlink.
            r1 = render_script(".chezmoiscripts/run_after_85-user-units.sh.tmpl")
            subprocess.run(["sh", "-n"], input=r1, text=True, check=True)
            subprocess.run(["shellcheck", "--severity=warning", "-"], input=r1, text=True, check=True)
            self.assertIn("alma-bin=absent", r1)
            self.assertNotIn("systemctl --user start alma-server.service", r1)
            self.assertNotIn("systemctl --user restart --no-block alma-server.service", r1)
            subprocess.run(["sh", "-s"], input=r1, env=env, text=True, check=True)

            state_file = home / ".local/state/dotfiles/user-units.state"
            wants = home / ".config/systemd/user/default.target.wants"
            self.assertTrue((wants / "alma-server.service").is_symlink())
            self.assertIn("alma-bin=absent\n", state_file.read_text(encoding="utf-8"))
            self.assertFalse(sc_active.exists())

            # 2) Execute rendered hook 90 with stub dotfiles-fetch installing v1 payload (fixed mtime),
            #    first verifying a damaged FIFO at the payload path never blocks hook 85 or hook 90.
            fake_fetch = home / ".local/libexec/dotfiles/dotfiles-fetch"
            fake_fetch.parent.mkdir(parents=True, exist_ok=True)
            alma_bin = home / ".local/opt/dotfiles/alma-server/current/bin/alma-server"
            alma_bin.parent.mkdir(parents=True, exist_ok=True)
            os.mkfifo(alma_bin)
            r_fifo = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--destination", str(home), "--no-tty",
                    "--override-data", json.dumps(override),
                    "execute-template", "--file",
                    str(ROOT / ".chezmoiscripts/run_after_85-user-units.sh.tmpl"),
                ],
                env=env,
                text=True,
                timeout=5,
            )
            self.assertEqual(r_fifo.strip(), "", f"FIFO payload must be treated as absent: {r_fifo}")

            fake_fetch.write_text(
                "import os, shutil, sys\n"
                "from pathlib import Path\n"
                "dst = Path(os.environ['HOME']) / '.local/opt/dotfiles/alma-server/current/bin/alma-server'\n"
                "dst.parent.mkdir(parents=True, exist_ok=True)\n"
                "if dst.exists() or dst.is_symlink():\n"
                "    dst.unlink()\n"
                "shutil.copyfile(os.environ['FAKE_ALMA_SRC'], dst)\n"
                "dst.chmod(0o755)\n"
                "os.utime(dst, (1700000000, 1700000000))\n",
                encoding="utf-8",
            )
            r90 = render_script(".chezmoiscripts/run_onchange_after_90-downloads.sh.tmpl")
            subprocess.run(["bash", "-n"], input=r90, text=True, check=True)
            subprocess.run(["shellcheck", "--severity=warning", "-"], input=r90, text=True, check=True)

            v1_src = root / "alma-v1"
            v2_src = root / "alma-v2"
            v3_src = root / "alma-v3"
            v1_src.write_text("#!/bin/sh\necho ver1\n", encoding="utf-8")
            v2_src.write_text("#!/bin/sh\necho ver2\n", encoding="utf-8")
            v3_src.write_text("#!/bin/sh\necho ver3\n", encoding="utf-8")
            self.assertEqual(v1_src.stat().st_size, v2_src.stat().st_size)
            self.assertEqual(v1_src.stat().st_size, v3_src.stat().st_size)

            # Pre-plant a victim file + symlink with a predictable temp name to confirm mkstemp never clobbers it.
            victim = root / "symlink-victim"
            victim.write_text("SAFE\n", encoding="utf-8")
            bait = state_file.with_name(".user-units.state.tmp.bait")
            bait.symlink_to(victim)

            sc_log.write_text("", encoding="utf-8")
            subprocess.run(
                ["bash", "-s"],
                input=r90,
                env={**env, "FAKE_ALMA_SRC": str(v1_src)},
                text=True,
                check=True,
                timeout=5,
            )
            self.assertTrue(sc_active.exists())
            self.assertIn("--user start alma-server.service", sc_log.read_text(encoding="utf-8"))
            v1_sha = hashlib.sha256(v1_src.read_bytes()).hexdigest()
            self.assertIn(f"alma-bin=sha256:{v1_sha}\n", state_file.read_text(encoding="utf-8"))
            self.assertEqual(state_file.stat().st_mode & 0o777, 0o600)
            self.assertEqual(victim.read_text(encoding="utf-8"), "SAFE\n")

            # Immediate second hook-85 render after hook 90 must be empty (zero duplicate restart).
            r2 = render_script(".chezmoiscripts/run_after_85-user-units.sh.tmpl")
            self.assertEqual(r2.strip(), "", f"expected empty second render, got:\n{r2}")

            # 3) Replacing payload via hook 90 with SAME byte length and SAME whole-second mtime
            #    must still trigger synchronous restart and sync sha256 state cleanly.
            sc_log.write_text("", encoding="utf-8")
            subprocess.run(["bash", "-s"], input=r90, env={**env, "FAKE_ALMA_SRC": str(v2_src)}, text=True, check=True)
            log_v2 = sc_log.read_text(encoding="utf-8")
            self.assertIn("--user restart alma-server.service", log_v2)
            self.assertNotIn("--no-block alma-server.service", log_v2)
            v2_sha = hashlib.sha256(v2_src.read_bytes()).hexdigest()
            self.assertIn(f"alma-bin=sha256:{v2_sha}\n", state_file.read_text(encoding="utf-8"))
            r3 = render_script(".chezmoiscripts/run_after_85-user-units.sh.tmpl")
            self.assertEqual(r3.strip(), "", f"expected empty render after v2 sync, got:\n{r3}")

            # 4) Out-of-band replacement with SAME byte length and SAME mtime also triggers hook 85 restart.
            alma_bin.write_bytes(v3_src.read_bytes())
            alma_bin.chmod(0o755)
            os.utime(alma_bin, (1700000000, 1700000000))
            sc_log.write_text("", encoding="utf-8")
            r4 = render_script(".chezmoiscripts/run_after_85-user-units.sh.tmpl")
            self.assertIn("systemctl --user restart alma-server.service", r4)
            self.assertNotIn("--no-block alma-server.service", r4)
            subprocess.run(["sh", "-s"], input=r4, env=env, text=True, check=True)
            self.assertIn("--user restart alma-server.service", sc_log.read_text(encoding="utf-8"))
            r5 = render_script(".chezmoiscripts/run_after_85-user-units.sh.tmpl")
            self.assertEqual(r5.strip(), "", f"expected empty render after hook 85 v3 restart, got:\n{r5}")

            # 5) Explicit off under relocated XDG_STATE_HOME stops Alma and converges on second pass.
            off_flag = xdg_state / "dotfiles/alma/enabled"
            off_flag.parent.mkdir(parents=True)
            off_flag.write_text("0\n", encoding="utf-8")
            sc_log.write_text("", encoding="utf-8")
            r6 = render_script(".chezmoiscripts/run_after_85-user-units.sh.tmpl")
            self.assertIn("systemctl --user stop alma-server.service", r6)
            subprocess.run(["sh", "-s"], input=r6, env=env, text=True, check=True)
            self.assertFalse(sc_active.exists())
            self.assertFalse((wants / "alma-server.service").exists())
            self.assertIn("--user stop alma-server.service", sc_log.read_text(encoding="utf-8"))
            r7 = render_script(".chezmoiscripts/run_after_85-user-units.sh.tmpl")
            self.assertEqual(r7.strip(), "", f"expected empty converged off render, got:\n{r7}")

            # 6) A symlink to a directory at user-units.state must be atomically replaced (mv -fT)
            #    rather than moving the temp file inside the target directory.
            dir_target = root / "state-dir-target"
            dir_target.mkdir()
            state_file.unlink()
            state_file.symlink_to(dir_target)
            r8 = render_script(".chezmoiscripts/run_after_85-user-units.sh.tmpl")
            self.assertNotEqual(r8.strip(), "", "symlinked state_file must trigger reconciliation")
            subprocess.run(["sh", "-s"], input=r8, env=env, text=True, check=True)
            self.assertTrue(state_file.is_file() and not state_file.is_symlink())
            self.assertEqual(list(dir_target.iterdir()), [], "mv must not drop temp files into symlink target dir")
            r9 = render_script(".chezmoiscripts/run_after_85-user-units.sh.tmpl")
            self.assertEqual(r9.strip(), "", f"expected empty render after replacing dir symlink, got:\n{r9}")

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
