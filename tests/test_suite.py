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
            if "reconcile_on_change" in spec:
                self.assertIsInstance(spec["reconcile_on_change"], bool, f"{tool_id}.reconcile_on_change must be bool")
        for bundle_name, bundle in bundles.items():
            for tool_id in bundle.get("mise", []):
                self.assertIn(tool_id, catalog, f"bundle {bundle_name} selects unknown mise tool {tool_id}")
        tools_data = tomllib.loads((ROOT / ".chezmoidata/tools.toml").read_text(encoding="utf-8"))
        downloads = tomllib.loads((ROOT / ".chezmoidata/downloads.toml").read_text(encoding="utf-8"))["downloads"]
        all_pixi_pkgs = {pkg for b in bundles.values() for pkg in b.get("packages", [])}
        for gname, gspec in tools_data.get("upgrade_groups", {}).items():
            self.assertIsInstance(gspec.get("description"), str, f"upgrade_groups.{gname} missing description")
            for tid in gspec.get("mise", []):
                self.assertIn(tid, catalog, f"upgrade_groups.{gname} references unknown mise tool {tid}")
            for did in gspec.get("downloads", []):
                self.assertIn(did, downloads, f"upgrade_groups.{gname} references unknown download {did}")
            for pid in gspec.get("packages", []):
                self.assertIn(pid, all_pixi_pkgs, f"upgrade_groups.{gname} references unknown pixi package {pid}")
        app_cargo = tomllib.loads((ROOT / "app/Cargo.toml").read_text(encoding="utf-8"))
        self.assertEqual(app_cargo["package"]["name"], "dotfiles")
        self.assertNotIn("version", catalog["dotfiles"], "only app/Cargo.toml owns the app version")

    def test_software_vocabulary(self):
        def data(name):
            return tomllib.loads((ROOT / f".chezmoidata/{name}.toml").read_text())

        metadata = data("vocabulary")
        vocab = metadata["vocabulary"]
        self.assertEqual(set(vocab), {"roles", "ecosystems", "features"})

        def validate(tags, context):
            for dimension, terms in tags.items():
                self.assertIn(dimension, vocab, context)
                self.assertIsInstance(terms, list, context)
                self.assertTrue(terms, context)
                self.assertEqual(len(set(terms)), len(terms), context)
                self.assertFalse(set(terms) - set(vocab[dimension]), context)

        validate(vocab, "vocabulary")
        tools = data("tools")
        for source in (data("mise")["mise"], data("downloads")["downloads"],
                       tools["packages"], tools["system_packages"], metadata["software_defaults"]):
            for name, spec in source.items():
                self.assertIn("roles", spec.get("tags", {}), name)
                validate(spec["tags"], name)
        for bundle in tools["bundles"].values():
            self.assertFalse(set(bundle.get("packages", [])) - tools["packages"].keys())

        def check_tree(nodes):
            seen = set()
            for node in nodes:
                name = node["name"]
                self.assertTrue(name.strip())
                self.assertNotIn(name, seen)
                seen.add(name)
                rules = {k: v for k, v in node.items() if k not in ("name", "children")}
                children = node.get("children", [])
                self.assertTrue(rules or children, name)
                validate(rules, name)
                check_tree(children)

        roots = data("collections")["collections"]
        self.assertLessEqual(len(roots), 5)
        check_tree(roots)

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

    def test_release(self):
        _run_script([sys.executable, "tests/check_release.py"])

    def test_fetch_offline(self):
        _run_script([sys.executable, str(TESTS / "check_fetch.py")])

    def test_reconcile_engine(self):
        _run_script([sys.executable, str(TESTS / "check_reconcile.py")])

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

    def test_hardware_providers_laptop(self):
        _run_script([sys.executable, str(TESTS / "check_hw_laptop.py")])

    def test_hardware_providers_desktop(self):
        _run_script([sys.executable, str(TESTS / "check_hw_desktop.py")])

    @unittest.skipUnless(shutil.which("nvim"), "requires Neovim")
    def test_nvim_native(self):
        with tempfile.TemporaryDirectory(prefix="dotfiles-nvim-") as tmp:
            env = {**os.environ, "DOTFILES_AGENT_JAIL": "0", "HERDR_SCROLLBACK_PAGER": "0",
                   "DOTFILES_SCROLLBACK_PAGER": "0", "NVIM_APPNAME": "nvim"}
            for key in ("CONFIG", "DATA", "STATE", "CACHE"):
                env[f"XDG_{key}_HOME"] = str(Path(tmp) / key.lower())
            result = subprocess.run(
                ["nvim", "--headless", "-u", "NONE", "-i", "NONE", "-c", "luafile tests/check_nvim.lua"],
                cwd=ROOT, env=env, capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stderr, "")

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
        reconcile_bin = ROOT / "dot_local/libexec/dotfiles/executable_dotfiles-reconcile"
        rec_tmpl = ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl"

        def render_sys_cfg(dest: Path, machine: str, system_policy: dict) -> Path:
            override = {"machine": machine, "system_policy": system_policy}
            raw = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--no-tty",
                    "--override-data", json.dumps(override),
                    "execute-template", "--file", str(rec_tmpl),
                ],
                text=True,
            )
            dest.write_text(raw, encoding="utf-8")
            return dest

        with tempfile.TemporaryDirectory(prefix="dotfiles-sysprune-") as tmp:
            root = Path(tmp)
            home = root / "home"
            home.mkdir()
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

            base_env = {
                **os.environ,
                "HOME": str(home),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "XDG_STATE_HOME": str(home / ".local/state"),
                "XDG_DATA_HOME": str(home / ".local/share"),
            }

            cfg_prune = render_sys_cfg(
                root / "rec-prune.json",
                "workstation",
                {
                    "manifest_path": str(manifest),
                    "allowed_prune_prefixes": [f"{allowed_dir}/"],
                    "superseded_files": [],
                },
            )
            dry_prune = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_prune), "--dry-run", "--json"],
                env=base_env,
                text=True,
                capture_output=True,
                check=True,
            )
            dry_actions = json.loads(dry_prune.stdout)["actions"]
            self.assertIn(f"remove {safe_stale}", dry_actions)
            self.assertFalse(any("keep.conf" in a for a in dry_actions), dry_actions)

            # DOTFILES_SKIP_SYSTEM=1 must exit 0 (deferred) without modifying files.
            skip_res = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_prune), "--json"],
                env={**base_env, "DOTFILES_SKIP_SYSTEM": "1"},
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(skip_res.returncode, 0, skip_res.stderr)
            self.assertEqual(json.loads(skip_res.stdout)["status"], "deferred")
            self.assertTrue(safe_stale.exists())

            # Reusable stub root + sudo harness for live system domain execution.
            crash_root = root / "crash-root"
            crash_stub = root / "crash-stub-bin"
            crash_root.mkdir()
            crash_stub.mkdir()
            sc_log = root / "sys-systemctl.log"
            sshd_log = root / "sys-sshd.log"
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
                f'    printf "%s\\n" "$*" >> {str(sshd_log)!r}\n'
                '    if [ "${2:-}" = "-t" ]; then exit 0; fi\n'
                '    echo "unexpected sudo sshd command: $*" >&2; exit 99 ;;\n'
                '  *)\n'
                '    echo "unexpected sudo command: $*" >&2; exit 99 ;;\n'
                'esac\n',
                encoding="utf-8",
            )
            (crash_stub / "sudo").chmod(0o755)
            for noop_cmd in ("apt-get", "dnf", "pacman", "zypper", "nmcli", "keyd", "keyd.rvaiya", "sysctl", "udevadm"):
                (crash_stub / noop_cmd).write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                (crash_stub / noop_cmd).chmod(0o755)
            (crash_stub / "dpkg-query").write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
            (crash_stub / "dpkg-query").chmod(0o755)
            (crash_stub / "sshd").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            (crash_stub / "sshd").chmod(0o755)
            (crash_stub / "cc").write_text(
                '#!/bin/sh\nout=""\nwhile [ $# -gt 0 ]; do\n'
                '  if [ "$1" = "-o" ]; then out="$2"; shift 2; else shift; fi\n'
                'done\n[ -n "$out" ] && : > "$out"\nexit 0\n',
                encoding="utf-8",
            )
            (crash_stub / "cc").chmod(0o755)
            crash_env = {**base_env, "PATH": f"{crash_stub}{os.pathsep}{os.environ.get('PATH', '')}"}

            # 1) Mid-run daemon-reload crash: 10-dotfiles-lid.conf is installed and recorded
            #    with `# logind-sha256: pending` BEFORE systemctl daemon-reload fails.
            (crash_stub / "systemctl").write_text(
                f"#!/bin/sh\nprintf '%s\\n' \"$*\" >> {str(sc_log)!r}\n"
                'if [ "$1" = "daemon-reload" ]; then exit 1; fi\nexit 0\n',
                encoding="utf-8",
            )
            (crash_stub / "systemctl").chmod(0o755)
            crash_manifest = root / "crash-laptop-manifest"
            cfg_crash = render_sys_cfg(
                root / "rec-crash.json",
                "laptop",
                {
                    "manifest_path": str(crash_manifest),
                    "allowed_prune_prefixes": [],
                    "superseded_files": [],
                    "test_root_prefix": str(crash_root),
                },
            )
            crash_run = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_crash), "--no-initramfs"],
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

            # 2) Succeeding laptop run completes HUP, runs sshd -t, enables ssh.socket, and writes final logind sha256.
            sc_log.write_text("", encoding="utf-8")
            sshd_log.write_text("", encoding="utf-8")
            (crash_stub / "systemctl").write_text(
                f"#!/bin/sh\nprintf '%s\\n' \"$*\" >> {str(sc_log)!r}\n"
                'if [ "$1" = "list-unit-files" ] && [ "$2" = "ssh.socket" ]; then echo "ssh.socket enabled"; exit 0; fi\n'
                'if [ "$1" = "is-active" ] && [ "$2" = "--quiet" ] && [ "$3" = "systemd-logind.service" ]; then exit 0; fi\n'
                'if [ "$1" = "is-active" ]; then exit 3; fi\n'
                "exit 0\n",
                encoding="utf-8",
            )
            (crash_stub / "systemctl").chmod(0o755)
            ok_laptop = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_crash), "--no-initramfs"],
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(ok_laptop.returncode, 0, ok_laptop.stderr)
            sc_laptop = sc_log.read_text(encoding="utf-8")
            self.assertIn("daemon-reload", sc_laptop)
            self.assertIn("kill --kill-who=main -s HUP systemd-logind.service", sc_laptop)
            self.assertLess(
                sc_laptop.index("daemon-reload"),
                sc_laptop.index("kill --kill-who=main -s HUP systemd-logind.service"),
            )
            lid_bytes = (ROOT / "system/laptop/etc/systemd/logind.conf.d/10-dotfiles-lid.conf").read_bytes()
            lid_part = f"/etc/systemd/logind.conf.d/10-dotfiles-lid.conf={hashlib.sha256(lid_bytes).hexdigest()}"
            expected_logind_sha = hashlib.sha256(lid_part.encode()).hexdigest()
            self.assertIn(f"# logind-sha256: {expected_logind_sha}\n", crash_manifest.read_text(encoding="utf-8"))

            # Verify sshd activation on fresh laptop root runs `sshd -t` and enables `ssh.socket`.
            sc_log.write_text("", encoding="utf-8")
            sshd_log.write_text("", encoding="utf-8")
            fresh_lap_root = root / "fresh-lap-root"
            fresh_lap_root.mkdir()
            # Point sudo root to fresh_lap_root by testing directly against crash_root after removing sshd drop-in.
            (crash_root / "etc/ssh/sshd_config.d/10-dotfiles-loopback.conf").unlink()
            act_run = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_crash), "--no-initramfs"],
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(act_run.returncode, 0, act_run.stderr)
            self.assertIn("-t", sshd_log.read_text(encoding="utf-8"))
            self.assertIn("enable --now ssh.socket", sc_log.read_text(encoding="utf-8"))

            # 3) Deselecting laptop (rendering workstation) prunes 10-dotfiles-lid.conf + retires ssh listener + sends HUP.
            sc_log.write_text("", encoding="utf-8")
            (crash_stub / "systemctl").write_text(
                f"#!/bin/sh\nprintf '%s\\n' \"$*\" >> {str(sc_log)!r}\n"
                'if [ "$1" = "is-active" ] && [ "$2" = "--quiet" ] && [ "$3" = "systemd-logind.service" ]; then exit 0; fi\n'
                'if [ "$1" = "is-enabled" ] && [ "$2" = "--quiet" ] && [ "$3" = "ssh.socket" ]; then exit 0; fi\n'
                'if [ "$1" = "is-active" ]; then exit 3; fi\n'
                'if [ "$1" = "is-enabled" ]; then exit 1; fi\n'
                "exit 0\n",
                encoding="utf-8",
            )
            (crash_stub / "systemctl").chmod(0o755)
            cfg_deselect = render_sys_cfg(
                root / "rec-deselect.json",
                "workstation",
                {
                    "manifest_path": str(crash_manifest),
                    "allowed_prune_prefixes": ["/etc/systemd/logind.conf.d/", "/etc/ssh/sshd_config.d/"],
                    "superseded_files": [],
                    "test_root_prefix": str(crash_root),
                },
            )
            deselect_run = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_deselect), "--no-initramfs"],
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(deselect_run.returncode, 0, deselect_run.stderr)
            self.assertFalse((crash_root / "etc/systemd/logind.conf.d/10-dotfiles-lid.conf").exists())
            sc_deselect = sc_log.read_text(encoding="utf-8")
            self.assertIn("kill --kill-who=main -s HUP systemd-logind.service", sc_deselect)
            self.assertIn("disable --now ssh.socket", sc_deselect)
            self.assertNotIn("enable --now ssh.socket", sc_deselect)
            final_deselect_manifest = crash_manifest.read_text(encoding="utf-8")
            self.assertNotIn("/etc/systemd/logind.conf.d/10-dotfiles-lid.conf", final_deselect_manifest)
            self.assertNotIn("# logind-sha256:", final_deselect_manifest)

    def test_alma_user_units_convergence(self):
        reconcile_bin = ROOT / "dot_local/libexec/dotfiles/executable_dotfiles-reconcile"
        rec_tmpl = ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl"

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
                "  *'show -p ControlGroup'*|*'show -p MainPID'*)\n"
                "    exit 0 ;;\n"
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
                "XDG_DATA_HOME": str(home / ".local/share"),
                "PATH": f"{stub_bin}{os.pathsep}{os.environ.get('PATH', '')}",
            }
            rec_cfg = home / ".config/dotfiles/reconcile.json"
            rec_cfg.parent.mkdir(parents=True, exist_ok=True)
            rec_cfg.write_text(
                subprocess.check_output(
                    [
                        "chezmoi", "--source", str(ROOT), "--destination", str(home), "--no-tty",
                        "--override-data", json.dumps({"machine": "workstation"}),
                        "execute-template", "--file", str(rec_tmpl),
                    ],
                    env=env,
                    text=True,
                ),
                encoding="utf-8",
            )

            def run_usvc(trigger="manual"):
                return subprocess.run(
                    [
                        sys.executable,
                        "-B",
                        str(reconcile_bin),
                        "--trigger",
                        trigger,
                        "--domain",
                        "user-services",
                        "--config",
                        str(rec_cfg),
                    ],
                    env=env,
                    text=True,
                    capture_output=True,
                    check=True,
                    timeout=5,
                )

            state_file = xdg_state / "dotfiles/reconcile-state.json"
            wants = home / ".config/systemd/user/default.target.wants"

            # The role, not the hostname, controls the default in both directions.
            cfg = json.loads(rec_cfg.read_text())
            self.assertTrue(cfg.pop("alma_always_on"))
            rec_cfg.write_text(json.dumps(cfg))
            run_usvc()
            self.assertFalse((wants / "alma-server.service").is_symlink())
            cfg.update(machine="dev-host", alma_always_on=True)
            rec_cfg.write_text(json.dumps(cfg))

            # 1) Run before payload exists: creates wants symlink, records alma-bin=absent, does NOT start.
            run_usvc()
            self.assertTrue((wants / "alma-server.service").is_symlink())
            st1 = json.loads(state_file.read_text(encoding="utf-8"))["domains"]["user-services"]["state"]
            self.assertEqual(st1["digests"]["alma-bin"], "absent")
            self.assertEqual(state_file.stat().st_mode & 0o777, 0o600)
            self.assertFalse(sc_active.exists())
            self.assertNotIn("start alma-server.service", sc_log.read_text(encoding="utf-8"))

            # 2) FIFO at payload path must never block and must be treated as absent.
            alma_dir = home / ".local/opt/dotfiles/alma-server"
            v1_dir = alma_dir / "v1"
            (v1_dir / "bin").mkdir(parents=True, exist_ok=True)
            (alma_dir / "current").symlink_to("v1")
            os.mkfifo(v1_dir / "bin/alma-server")
            sc_log.write_text("", encoding="utf-8")
            run_usvc()
            self.assertFalse(sc_active.exists())

            # 3) Install v1 launcher + .dotfiles-artifact.json -> starts alma-server.service.
            (v1_dir / "bin/alma-server").unlink()
            launcher_bytes = b"#!/bin/sh\nexec \"$(dirname \"$0\")/../node\" server.js\n"
            (v1_dir / "bin/alma-server").write_bytes(launcher_bytes)
            (v1_dir / "bin/alma-server").chmod(0o755)
            (v1_dir / ".dotfiles-artifact.json").write_text(
                json.dumps({"id": "alma-server", "version": "v1", "archive_sha256": "aaa111"}),
                encoding="utf-8",
            )
            sc_log.write_text("", encoding="utf-8")
            run_usvc("fetch")
            self.assertTrue(sc_active.exists())
            self.assertIn("--user start alma-server.service", sc_log.read_text(encoding="utf-8"))

            # Immediate second run must be a zero-restart no-op.
            sc_log.write_text("", encoding="utf-8")
            run_usvc()
            self.assertNotIn("restart alma-server.service", sc_log.read_text(encoding="utf-8"))
            self.assertNotIn("start alma-server.service", sc_log.read_text(encoding="utf-8"))

            # 4) Upgrade to v2 with IDENTICAL bin/alma-server launcher bytes (the exact root cause
            #    of the v0.4.2236 -> v0.4.2421 silent staleness bug!) MUST trigger synchronous restart
            #    via .dotfiles-artifact.json + current symlink target change!
            v2_dir = alma_dir / "v2"
            (v2_dir / "bin").mkdir(parents=True, exist_ok=True)
            (v2_dir / "bin/alma-server").write_bytes(launcher_bytes)
            (v2_dir / "bin/alma-server").chmod(0o755)
            (v2_dir / ".dotfiles-artifact.json").write_text(
                json.dumps({"id": "alma-server", "version": "v2", "archive_sha256": "bbb222"}),
                encoding="utf-8",
            )
            (alma_dir / "current").unlink()
            (alma_dir / "current").symlink_to("v2")
            sc_log.write_text("", encoding="utf-8")
            run_usvc("fetch")
            log_v2 = sc_log.read_text(encoding="utf-8")
            self.assertIn("--user restart alma-server.service", log_v2)
            self.assertNotIn("--no-block alma-server.service", log_v2)

            # 5) Explicit off under relocated XDG_STATE_HOME stops Alma and removes wants symlink.
            off_flag = xdg_state / "dotfiles/alma/enabled"
            off_flag.parent.mkdir(parents=True, exist_ok=True)
            off_flag.write_text("0\n", encoding="utf-8")
            sc_log.write_text("", encoding="utf-8")
            run_usvc()
            self.assertFalse(sc_active.exists())
            self.assertFalse((wants / "alma-server.service").exists())
            self.assertIn("--user stop alma-server.service", sc_log.read_text(encoding="utf-8"))

            # 6) A symlink to a directory at reconcile-state.json is atomically replaced without clobbering target dir.
            dir_target = root / "state-dir-target"
            dir_target.mkdir()
            state_file.unlink()
            state_file.symlink_to(dir_target)
            run_usvc()
            self.assertTrue(state_file.is_file() and not state_file.is_symlink())
            self.assertEqual(list(dir_target.iterdir()), [])

    def test_git_xdg_config(self):
        _run_script([sys.executable, str(TESTS / "check_git_difftastic.py")])

    def test_herdr_theme_preservation(self):
        _run_script([sys.executable, str(TESTS / "check_herdr_theme.py")])

    def test_zotero_profile_setup(self):
        _run_script([sys.executable, str(TESTS / "check_zotero_profile.py")])

    @unittest.skipIf(os.environ.get("SKIP_RUST_APP") == "1", "Rust app binary tested in CI app job")
    def test_app(self):
        _run_script([sys.executable, str(TESTS / "check_app.py")])

    @unittest.skipIf(os.environ.get("SKIP_RUST_APP") == "1", "Rust app binary tested in CI app job")
    def test_upgrade(self):
        _run_script([sys.executable, str(TESTS / "check_upgrade.py")])

    @unittest.skipIf(os.environ.get("SKIP_RUST_APP") == "1", "Rust app binary tested in CI app job")
    def test_dual_profile(self):
        _run_script([sys.executable, str(TESTS / "check_dual_profile.py")])

    @unittest.skipIf(os.environ.get("SKIP_RUST_APP") == "1", "Rust app binary tested in CI app job")
    def test_hardware_providers(self):
        _run_script([sys.executable, str(TESTS / "check_hardware_providers.py")])


class SecretHookChecks(unittest.TestCase):
    def test_secret_hooks_regression(self):
        _run_script([sys.executable, str(TESTS / "check_secrets_tests.py")])


if __name__ == "__main__":
    unittest.main(verbosity=2)
