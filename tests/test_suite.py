"""Unified test suite runnable via `python3 -m unittest discover -s tests -v` or `pytest`.

Split into three test classes so CI jobs can run the matching subset cleanly:
  - UnitChecks:       pure offline checks (no chezmoi or gitleaks required)
  - ChezmoiChecks:    template rendering and chezmoi-backed behavioral checks
  - SecretHookChecks: local Gitleaks pre-commit/pre-push hook tests
"""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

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

        markers = policy["prune_markers"]
        self.assertIsInstance(markers, dict)
        self.assertIn("/usr/bin/openconnect", markers)
        for path, marker in markers.items():
            self.assertTrue(is_allowed(path) and ".." not in Path(path).parts, path)
            self.assertTrue(isinstance(marker, str) and marker.strip(), path)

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

    def test_mesh_offline(self):
        _run_script([sys.executable, "-m", "unittest", "tests.test_mesh"])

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

    def test_hardware_providers_power(self):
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
                cwd=ROOT, env=env, capture_output=True, text=True, timeout=10, check=False,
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

    def test_herdr_and_shipyard_skill_scripts(self):
        _run_script([
            sys.executable,
            str(ROOT / "private_dot_agents/skills/herdr/scripts/executable_run-job.py"),
            "--selftest",
        ])
        _run_script([
            sys.executable,
            str(ROOT / "private_dot_agents/skills/shipyard/scripts/executable_export-pi-report.py"),
            "--selftest",
        ])


class ChezmoiChecks(unittest.TestCase):
    def test_chezmoi_invariants(self):
        _run_script([sys.executable, str(TESTS / "check_chezmoi_invariants.py")])

    def test_render_all_machines_and_themes(self):
        _run_script([sys.executable, str(TESTS / "check_render.py")])

    def test_theme_packs(self):
        _run_script([sys.executable, str(TESTS / "check_theme_packs.py")])

    def test_system_files_manifest_prune_guardrails(self):
        reconcile_bin = ROOT / "app/runtime/dotfiles-reconcile"
        rec_tmpl = ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl"

        def render_sys_cfg(dest: Path, machine: str, system_policy: dict) -> Path:
            if machine == "demo":
                override = {"host": "demo", "profile": "", "hosts": {"demo": {"profile": "desktop"}}, "system_policy": system_policy}
            else:
                override = {"profile": machine, "host": "", "system_policy": system_policy}
            raw = subprocess.check_output(
                [
                    "chezmoi", "--source", str(ROOT), "--no-tty", "--config", str(empty_config),
                    "--override-data", json.dumps(override),
                    "execute-template", "--file", str(rec_tmpl),
                ],
                env=base_env, text=True,
            )
            cfg = json.loads(raw)
            if machine == "demo":
                cfg["source_dir"] = str(root)
                cfg["bundles"] = ["demo"]
                cfg["system_packages"] = {}
            dest.write_text(json.dumps(cfg), encoding="utf-8")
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

            empty_config = root / "chezmoi.toml"
            empty_config.touch()
            cfg_prune = render_sys_cfg(
                root / "rec-prune.json",
                "desktop",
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
            real_tee = shutil.which("tee") or "/usr/bin/tee"
            real_chmod = shutil.which("chmod") or "/bin/chmod"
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
                '      -D|-T) shift ;;\n'
                '      -o|-g) shift 2 ;;\n'
                '      -m) mode="$2"; shift 2 ;;\n'
                '      *) if [ "$dir_mode" -eq 1 ]; then dst="$1"; elif [ -z "$src" ]; then src="$1"; else dst="$1"; fi; shift ;;\n'
                "    esac\n"
                "  done\n"
                f'  case "$dst" in\n'
                f'    {root!s}/*|{root!s}) target="$dst" ;;\n'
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
                f'      {root!s}/*) last="$a" ;;\n'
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
                f'    {root!s}/*|{crash_root!s}/*) exec {real_mktemp!r} "$1" ;;\n'
                '    *) echo "unexpected sudo mktemp path: $1" >&2; exit 99 ;;\n'
                '  esac\n'
                'fi\n'
                'if [ "$1" = "tee" ]; then\n'
                '  shift\n'
                f'  case "$1" in\n'
                f'    {root!s}/*|{crash_root!s}/*) exec {real_tee!r} "$1" ;;\n'
                '    *) echo "unexpected sudo tee path: $1" >&2; exit 99 ;;\n'
                '  esac\n'
                'fi\n'
                'if [ "$1" = "chown" ]; then exit 0; fi\n'
                'if [ "$1" = "chmod" ]; then\n'
                '  shift\n'
                f'  case "$2" in\n'
                f'    {root!s}/*|{crash_root!s}/*) exec {real_chmod!r} "$1" "$2" ;;\n'
                '    *) echo "unexpected sudo chmod path: $2" >&2; exit 99 ;;\n'
                '  esac\n'
                'fi\n'
                'if [ "$1" = "mv" ]; then\n'
                '  shift\n'
                '  for a in "$@"; do\n'
                '    case "$a" in\n'
                f'      -*|{root!s}/*|{crash_root!s}/*) ;;\n'
                '      *) echo "unexpected sudo mv path: $a" >&2; exit 99 ;;\n'
                '    esac\n'
                '  done\n'
                f'  exec {real_mv!r} "$@"\n'
                'fi\n'
                'case "$1" in\n'
                f'  systemctl|sysctl|udevadm|dpkg-query|nmcli|keyd|keyd.rvaiya|apt-get|dnf|pacman|zypper|update-initramfs|dracut)\n'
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
            initramfs_log = root / "sys-initramfs.log"
            initramfs_mode = root / "sys-initramfs.mode"
            initramfs_mode.write_text("ok", encoding="utf-8")
            (crash_stub / "update-initramfs").write_text(
                f'#!/bin/sh\nprintf "%s\\n" "$*" >> {str(initramfs_log)!r}\n'
                f'if [ "$(cat {str(initramfs_mode)!r})" = "fail" ]; then echo "initramfs boom" >&2; exit 1; fi\n'
                "exit 0\n",
                encoding="utf-8",
            )
            (crash_stub / "update-initramfs").chmod(0o755)
            crash_env = {**base_env, "PATH": f"{crash_stub}{os.pathsep}{os.environ.get('PATH', '')}"}

            # 1) Mid-run daemon-reload crash: 10-dotfiles-lid.conf is installed and recorded
            #    with `# logind-sha256: pending` BEFORE systemctl daemon-reload fails.
            (crash_stub / "systemctl").write_text(
                f"#!/bin/sh\nprintf '%s\\n' \"$*\" >> {str(sc_log)!r}\n"
                'if [ "$1" = "daemon-reload" ]; then exit 1; fi\nexit 0\n',
                encoding="utf-8",
            )
            (crash_stub / "systemctl").chmod(0o755)
            for rel, content in {
                "etc/systemd/logind.conf.d/10-dotfiles-lid.conf": "[Login]\nHandleLidSwitch=ignore\n",
                "etc/modprobe.d/nvidia-pm.conf": "options demo power=1\n",
                "etc/ssh/sshd_config.d/10-dotfiles-loopback.conf": "ListenAddress 127.0.0.1\n",
            }.items():
                target = root / "system/demo" / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(content)
            crash_manifest = root / "crash-demo-manifest"
            cfg_crash = render_sys_cfg(
                root / "rec-crash.json",
                "demo",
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
            self.assertEqual(crash_manifest_txt.splitlines()[1], "# system-roots: public")
            self.assertIn("# logind-sha256: pending\n", crash_manifest_txt)
            self.assertIn("/etc/systemd/logind.conf.d/10-dotfiles-lid.conf\n", crash_manifest_txt)

            # 2) Demo run with --no-initramfs completes logind HUP, writes final logind sha256,
            #    retains `# initramfs-sha256: pending`, and returns deferred (initramfs_skipped).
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
            ok_demo = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_crash), "--no-initramfs", "--json"],
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(ok_demo.returncode, 0, ok_demo.stderr)
            ok_demo_json = json.loads(ok_demo.stdout)
            self.assertEqual(ok_demo_json["status"], "deferred", ok_demo_json)
            self.assertEqual(ok_demo_json["domains"]["system"]["reason"], "initramfs_skipped", ok_demo_json)
            self.assertIn("--no-initramfs", ok_demo_json["domains"]["system"]["retry_hint"])
            sc_demo = sc_log.read_text(encoding="utf-8")
            self.assertIn("daemon-reload", sc_demo)
            self.assertIn("kill --kill-who=main -s HUP systemd-logind.service", sc_demo)
            self.assertLess(
                sc_demo.index("daemon-reload"),
                sc_demo.index("kill --kill-who=main -s HUP systemd-logind.service"),
            )
            lid_bytes = (root / "system/demo/etc/systemd/logind.conf.d/10-dotfiles-lid.conf").read_bytes()
            lid_part = f"/etc/systemd/logind.conf.d/10-dotfiles-lid.conf={hashlib.sha256(lid_bytes).hexdigest()}"
            expected_logind_sha = hashlib.sha256(lid_part.encode()).hexdigest()
            nvidia_bytes = (root / "system/demo/etc/modprobe.d/nvidia-pm.conf").read_bytes()
            nvidia_part = f"/etc/modprobe.d/nvidia-pm.conf={hashlib.sha256(nvidia_bytes).hexdigest()}"
            expected_initramfs_sha = hashlib.sha256(nvidia_part.encode()).hexdigest()
            lap_manifest_txt = crash_manifest.read_text(encoding="utf-8")
            self.assertIn(f"# logind-sha256: {expected_logind_sha}\n", lap_manifest_txt)
            self.assertIn("# initramfs-sha256: pending\n", lap_manifest_txt)
            self.assertFalse(initramfs_log.exists(), "update-initramfs must not run under --no-initramfs")

            # 2b) Failed update-initramfs keeps `# initramfs-sha256: pending` so next sync retries even
            #     when /etc/modprobe.d/nvidia-pm.conf already matches on disk.
            initramfs_mode.write_text("fail", encoding="utf-8")
            fail_initrd = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_crash), "--json"],
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(fail_initrd.returncode, 1, fail_initrd.stdout)
            self.assertIn("# initramfs-sha256: pending\n", crash_manifest.read_text(encoding="utf-8"))
            self.assertEqual(len(initramfs_log.read_text(encoding="utf-8").splitlines()), 1)

            # 2c) Succeeding update-initramfs writes `# initramfs-sha256: <expected>` and subsequent sync is a no-op.
            initramfs_mode.write_text("ok", encoding="utf-8")
            ok_initrd = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_crash), "--json"],
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(ok_initrd.returncode, 0, ok_initrd.stdout + ok_initrd.stderr)
            ok_initrd_json = json.loads(ok_initrd.stdout)
            self.assertEqual(ok_initrd_json["status"], "ok", ok_initrd_json)
            self.assertIn("rebuilt initramfs", ok_initrd_json["actions"])
            self.assertIn(f"# initramfs-sha256: {expected_initramfs_sha}\n", crash_manifest.read_text(encoding="utf-8"))
            self.assertEqual(len(initramfs_log.read_text(encoding="utf-8").splitlines()), 2)

            noop_initrd = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_crash), "--json"],
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(noop_initrd.returncode, 0, noop_initrd.stderr)
            noop_actions = json.loads(noop_initrd.stdout)["actions"]
            self.assertNotIn("rebuilt initramfs", noop_actions)
            self.assertNotIn(f"updated {crash_manifest}", noop_actions)
            self.assertEqual(len(initramfs_log.read_text(encoding="utf-8").splitlines()), 2)

            # Compile a disposable provider, then rebuild only if its library is stale.
            if not shutil.which("cc"):
                stub_cc = crash_stub / "cc"
                stub_cc.write_text(
                    "#!/bin/sh\n"
                    'out=""\n'
                    'while [ "$#" -gt 0 ]; do\n'
                    '  if [ "$1" = "-o" ]; then out="$2"; shift 2; continue; fi\n'
                    '  shift\n'
                    'done\n'
                    '[ -n "$out" ] || exit 2\n'
                    "printf '\\177ELFstub' > \"$out\"\n",
                    encoding="utf-8",
                )
                stub_cc.chmod(0o755)
            source = "/usr/share/dotfiles/openconnect-keepalive.c"
            library = "/usr/lib/dotfiles/libopenconnect-keepalive.so"
            demo_c = root / "system/demo" / source.lstrip("/")
            demo_c.parent.mkdir(parents=True)
            demo_c.write_text("int demo(void) { return 1; }\n")
            installed_c = crash_root / source.lstrip("/")
            installed_so = crash_root / library.lstrip("/")

            def sync_demo():
                output = subprocess.check_output(
                    [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_crash), "--json"],
                    env=crash_env, text=True,
                )
                return json.loads(output)["actions"]

            self.assertIn(f"built {library}", sync_demo())
            self.assertEqual(installed_c.read_bytes(), demo_c.read_bytes())
            self.assertTrue(installed_so.read_bytes().startswith(b"\x7fELF"))
            self.assertNotIn(f"built {library}", sync_demo())
            os.utime(installed_so, (1, 1))
            self.assertIn(f"built {library}", sync_demo())
            self.assertGreaterEqual(installed_so.stat().st_mtime_ns, installed_c.stat().st_mtime_ns)

            # Verify sshd activation on fresh demo root runs `sshd -t` and enables `ssh.socket`.
            sc_log.write_text("", encoding="utf-8")
            sshd_log.write_text("", encoding="utf-8")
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

            # 3) Deselecting demo (rendering desktop) prunes 10-dotfiles-lid.conf + retires ssh listener + sends HUP.
            #    With --no-initramfs, old `# initramfs-sha256:` is retained and returns deferred until normal sync runs.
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
                "desktop",
                {
                    "manifest_path": str(crash_manifest),
                    "allowed_prune_prefixes": ["/etc/systemd/logind.conf.d/", "/etc/ssh/sshd_config.d/", "/etc/modprobe.d/", source],
                    "superseded_files": [],
                    "test_root_prefix": str(crash_root),
                },
            )
            deselect_run = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_deselect), "--no-initramfs", "--json"],
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(deselect_run.returncode, 0, deselect_run.stderr)
            self.assertEqual(json.loads(deselect_run.stdout)["domains"]["system"]["reason"], "initramfs_skipped")
            self.assertFalse((crash_root / "etc/systemd/logind.conf.d/10-dotfiles-lid.conf").exists())
            self.assertFalse(installed_c.exists())
            self.assertFalse(installed_so.exists())
            sc_deselect = sc_log.read_text(encoding="utf-8")
            self.assertIn("kill --kill-who=main -s HUP systemd-logind.service", sc_deselect)
            self.assertIn("disable --now ssh.socket", sc_deselect)
            self.assertNotIn("enable --now ssh.socket", sc_deselect)
            deselect_manifest_deferred = crash_manifest.read_text(encoding="utf-8")
            self.assertNotIn("/etc/systemd/logind.conf.d/10-dotfiles-lid.conf", deselect_manifest_deferred)
            self.assertNotIn("# logind-sha256:", deselect_manifest_deferred)
            self.assertIn(f"# initramfs-sha256: {expected_initramfs_sha}\n", deselect_manifest_deferred)

            # Normal sync after deselect rebuilds initramfs and clears `# initramfs-sha256:`.
            deselect_finish = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_deselect), "--json"],
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(deselect_finish.returncode, 0, deselect_finish.stdout + deselect_finish.stderr)
            self.assertEqual(json.loads(deselect_finish.stdout)["status"], "ok")
            self.assertNotIn("# initramfs-sha256:", crash_manifest.read_text(encoding="utf-8"))

            wrapper = "/usr/bin/openconnect"
            probe = crash_root / wrapper.lstrip("/")
            probe.parent.mkdir(parents=True, exist_ok=True)
            cfg = json.loads(cfg_deselect.read_text())
            cfg["system_policy"].update(manifest_path=str(manifest), allowed_prune_prefixes=[wrapper])
            for marker in (None, "# wrong", " ", 1, "# owned"):
                with self.subTest(marker=marker):
                    probe.write_text("# owned wrapper\n")
                    manifest.write_text(f"# Managed by dotfiles (chezmoi system/)\n{wrapper}\n")
                    cfg["system_policy"].pop("prune_markers", None)
                    if marker is not None:
                        cfg["system_policy"]["prune_markers"] = {wrapper: marker}
                    cfg_prune.write_text(json.dumps(cfg))
                    subprocess.run(
                        [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_prune)],
                        env=crash_env, capture_output=True, check=True,
                    )
                    self.assertEqual(probe.exists(), marker != "# owned")

            # 4) Mid-install failure MUST NOT pre-claim un-installed paths in the manifest.
            partial_src = root / "partial-src"
            (partial_src / "system/demo/etc/sysctl.d").mkdir(parents=True)
            (partial_src / "system/demo/etc/systemd/logind.conf.d").mkdir(parents=True)
            (partial_src / "system/demo/etc/sysctl.d/10-first.conf").write_text("vm.swappiness=10\n", encoding="utf-8")
            (partial_src / "system/demo/etc/sysctl.d/20-second-fail.conf").write_text("vm.swappiness=20\n", encoding="utf-8")
            (partial_src / "system/demo/etc/systemd/logind.conf.d/10-third.conf").write_text("[Login]\n", encoding="utf-8")
            partial_root = root / "partial-root"
            partial_root.mkdir()
            partial_manifest = root / "partial-manifest"
            partial_cfg = root / "partial-reconcile.json"
            partial_cfg.write_text(
                json.dumps(
                    {
                        "schema_version": 3,
                        "target": "demo",
                        "kind": "host",
                        "host": "demo",
                        "bundles": ["core", "demo"],
                        "manage_system": True,
                        "source_dir": str(partial_src),
                        "system_policy": {
                            "manifest_path": str(partial_manifest),
                            "allowed_prune_prefixes": ["/etc/sysctl.d/", "/etc/systemd/logind.conf.d/"],
                            "test_root_prefix": str(partial_root),
                        },
                    }
                ),
                encoding="utf-8",
            )
            partial_stub = root / "partial-stub"
            partial_stub.mkdir()
            (partial_stub / "sudo").write_text(
                "#!/bin/sh\n"
                'if [ "$1" = "-n" ]; then shift; fi\n'
                'if [ "$1" = "true" ]; then exit 0; fi\n'
                'if [ "$1" = "install" ]; then\n'
                "  shift\n"
                "  dir_mode=0; mode=0644; src=''; dst=''\n"
                "  while [ $# -gt 0 ]; do\n"
                '    case "$1" in\n'
                '      -d) dir_mode=1; shift ;;\n'
                '      -D|-T) shift ;;\n'
                '      -o|-g) shift 2 ;;\n'
                '      -m) mode="$2"; shift 2 ;;\n'
                '      *) if [ "$dir_mode" -eq 1 ]; then dst="$1"; elif [ -z "$src" ]; then src="$1"; else dst="$1"; fi; shift ;;\n'
                "    esac\n"
                "  done\n"
                '  if [ "$dst" = "/etc/sysctl.d/20-second-fail.conf" ]; then echo "disk full" >&2; exit 1; fi\n'
                f'  case "$dst" in\n'
                f'    {root!s}/*|{root!s}) target="$dst" ;;\n'
                f'    *) target={str(partial_root)!r}"$dst" ;;\n'
                "  esac\n"
                '  if [ "$dir_mode" -eq 1 ]; then exec ' + repr(real_install) + ' -d -m "$mode" "$target"; fi\n'
                f'  exec {real_install!r} -D -m "$mode" "$src" "$target"\n'
                "fi\n"
                f'if [ "$1" = "mktemp" ]; then shift; exec {real_mktemp!r} "$1"; fi\n'
                f'if [ "$1" = "tee" ]; then shift; exec {real_tee!r} "$1"; fi\n'
                'if [ "$1" = "chown" ]; then exit 0; fi\n'
                f'if [ "$1" = "chmod" ]; then shift; exec {real_chmod!r} "$@"; fi\n'
                f'if [ "$1" = "mv" ]; then shift; exec {real_mv!r} "$@"; fi\n'
                f'if [ "$1" = "rm" ]; then shift; exec {real_rm!r} "$@"; fi\n'
                "exit 0\n",
                encoding="utf-8",
            )
            (partial_stub / "sudo").chmod(0o755)
            (root / "data/dotfiles-private/system").mkdir(parents=True)
            partial_env = {**base_env, "XDG_DATA_HOME": str(root / "data"), "PATH": f"{partial_stub}{os.pathsep}{os.environ.get('PATH', '')}"}
            partial_res = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(partial_cfg), "--json"],
                env=partial_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(partial_res.returncode, 1, partial_res.stdout)
            partial_txt = partial_manifest.read_text(encoding="utf-8")
            self.assertEqual(partial_txt.splitlines()[1], "# system-roots: public,private")
            self.assertIn("/etc/sysctl.d/10-first.conf\n", partial_txt)
            self.assertNotIn("/etc/sysctl.d/20-second-fail.conf", partial_txt)
            self.assertNotIn("/etc/systemd/logind.conf.d/10-third.conf", partial_txt)

            # 5) Silent activation failures (e.g. sysctl -p non-zero) MUST report status=error rather than ok.
            (crash_stub / "sysctl").write_text("#!/bin/sh\necho 'invalid sysctl key' >&2\nexit 1\n", encoding="utf-8")
            (crash_stub / "sysctl").chmod(0o755)
            (crash_root / "etc/sysctl.d/90-dotfiles-network.conf").unlink(missing_ok=True)
            sysctl_fail = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(cfg_deselect), "--json"],
                env=crash_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(sysctl_fail.returncode, 1, sysctl_fail.stdout)
            sf_json = json.loads(sysctl_fail.stdout)
            self.assertEqual(sf_json["status"], "error", sf_json)
            self.assertTrue(any("sysctl -p" in iss for iss in sf_json["domains"]["system"]["issues"]), sf_json)

            # 6) P0-8: Drifted modprobe file persists `# initramfs-sha256: pending` BEFORE mutating the file
            #    so even a post-install manifest publish failure still triggers initramfs rebuild on next sync!
            p08_src = root / "p08-src"
            (p08_src / "system/demo/etc/modprobe.d").mkdir(parents=True)
            (p08_src / "system/demo/etc/sysctl.d").mkdir(parents=True)
            mod_src = p08_src / "system/demo/etc/modprobe.d/10-gpu.conf"
            mod_src.write_text("options nvidia NVreg_DynamicPowerManagement=0x02\n", encoding="utf-8")
            (p08_src / "system/demo/etc/sysctl.d/20-extra.conf").write_text("vm.swappiness=10\n", encoding="utf-8")
            # P1-3: Symlink inside system/ must be skipped (matching Rust doctor.rs walk_system_root).
            (p08_src / "system/demo/etc/modprobe.d/99-symlink-ignored.conf").symlink_to(mod_src)
            p08_root = root / "p08-root"
            (p08_root / "etc/modprobe.d").mkdir(parents=True)
            mod_dst = p08_root / "etc/modprobe.d/10-gpu.conf"
            mod_dst.write_text("# drifted content on disk\n", encoding="utf-8")
            mod_part = f"/etc/modprobe.d/10-gpu.conf={hashlib.sha256(mod_src.read_bytes()).hexdigest()}"
            p08_sha = hashlib.sha256(mod_part.encode()).hexdigest()
            p08_manifest = root / "p08-manifest"
            p08_manifest.write_text(
                f"# Managed by dotfiles (chezmoi system/)\n# initramfs-sha256: {p08_sha}\n/etc/modprobe.d/10-gpu.conf\n",
                encoding="utf-8",
            )
            p08_manifest.chmod(0o644)
            p08_cfg = root / "p08-reconcile.json"
            p08_cfg.write_text(
                json.dumps(
                    {
                        "schema_version": 3,
                        "target": "demo",
                        "kind": "host",
                        "host": "demo",
                        "bundles": ["core", "demo"],
                        "manage_system": True,
                        "source_dir": str(p08_src),
                        "system_policy": {
                            "manifest_path": str(p08_manifest),
                            "allowed_prune_prefixes": ["/etc/modprobe.d/", "/etc/systemd/system/"],
                            "test_root_prefix": str(p08_root),
                        },
                    }
                ),
                encoding="utf-8",
            )
            p08_stub = root / "p08-stub"
            p08_stub.mkdir()
            p08_mv_count = root / "p08-mv-count"
            p08_mv_count.write_text("0", encoding="utf-8")
            (p08_stub / "sudo").write_text(
                "#!/bin/sh\n"
                'if [ "$1" = "-n" ]; then shift; fi\n'
                'if [ "$1" = "true" ]; then exit 0; fi\n'
                'if [ "$1" = "install" ]; then\n'
                "  shift\n"
                "  dir_mode=0; mode=0644; src=''; dst=''\n"
                "  while [ $# -gt 0 ]; do\n"
                '    case "$1" in\n'
                '      -d) dir_mode=1; shift ;;\n'
                '      -D|-T) shift ;;\n'
                '      -o|-g) shift 2 ;;\n'
                '      -m) mode="$2"; shift 2 ;;\n'
                '      *) if [ "$dir_mode" -eq 1 ]; then dst="$1"; elif [ -z "$src" ]; then src="$1"; else dst="$1"; fi; shift ;;\n'
                "    esac\n"
                "  done\n"
                f'  case "$dst" in\n'
                f'    {root!s}/*|{root!s}) target="$dst" ;;\n'
                f'    *) target={str(p08_root)!r}"$dst" ;;\n'
                "  esac\n"
                '  if [ "$dir_mode" -eq 1 ]; then exec ' + repr(real_install) + ' -d -m "$mode" "$target"; fi\n'
                f'  exec {real_install!r} -D -m "$mode" "$src" "$target"\n'
                "fi\n"
                f'if [ "$1" = "mktemp" ]; then shift; exec {real_mktemp!r} "$1"; fi\n'
                f'if [ "$1" = "tee" ]; then shift; exec {real_tee!r} "$1"; fi\n'
                'if [ "$1" = "chown" ]; then exit 0; fi\n'
                f'if [ "$1" = "chmod" ]; then shift; exec {real_chmod!r} "$@"; fi\n'
                'if [ "$1" = "mv" ]; then\n'
                f'  n=$(( $(cat {str(p08_mv_count)!r}) + 1 ))\n'
                f'  echo "$n" > {str(p08_mv_count)!r}\n'
                '  # Succeed on pre-mutation pending publish (#1), fail on post-install publish (#2)!\n'
                '  if [ "$n" -eq 2 ]; then echo "mv fail after install" >&2; exit 1; fi\n'
                f'  shift; exec {real_mv!r} "$@"\n'
                "fi\n"
                f'if [ "$1" = "rm" ]; then shift; exec {real_rm!r} "$@"; fi\n'
                f'if [ "$1" = "update-initramfs" ]; then shift; exec {str(p08_stub)!r}/update-initramfs "$@"; fi\n'
                "exit 0\n",
                encoding="utf-8",
            )
            (p08_stub / "sudo").chmod(0o755)
            p08_initrd_log = root / "p08-initrd.log"
            (p08_stub / "update-initramfs").write_text(
                f'#!/bin/sh\nprintf "%s\\n" "$*" >> {str(p08_initrd_log)!r}\nexit 0\n',
                encoding="utf-8",
            )
            (p08_stub / "update-initramfs").chmod(0o755)
            p08_env = {**base_env, "PATH": f"{p08_stub}{os.pathsep}{os.environ.get('PATH', '')}"}
            r_p08_fail = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(p08_cfg), "--json"],
                env=p08_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(r_p08_fail.returncode, 1, r_p08_fail.stdout)
            self.assertEqual(mod_dst.read_text(encoding="utf-8"), mod_src.read_text(encoding="utf-8"))
            self.assertFalse((p08_root / "etc/modprobe.d/99-symlink-ignored.conf").exists())
            self.assertIn("# initramfs-sha256: pending\n", p08_manifest.read_text(encoding="utf-8"))
            self.assertNotIn("99-symlink-ignored.conf", p08_manifest.read_text(encoding="utf-8"))
            self.assertFalse(p08_initrd_log.exists())

            # Next sync sees `# initramfs-sha256: pending` even though mod_dst matches source and rebuilds initramfs!
            p08_mv_count.write_text("10", encoding="utf-8")
            r_p08_ok = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(p08_cfg), "--json"],
                env=p08_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(r_p08_ok.returncode, 0, r_p08_ok.stdout + r_p08_ok.stderr)
            self.assertIn("rebuilt initramfs", json.loads(r_p08_ok.stdout)["actions"])
            self.assertIn(f"# initramfs-sha256: {p08_sha}\n", p08_manifest.read_text(encoding="utf-8"))
            self.assertEqual(len(p08_initrd_log.read_text(encoding="utf-8").splitlines()), 1)

            # 7) P1-1: Failing `systemctl disable --now` when pruning a unit MUST record an error,
            #    preserve the unit file on disk, and keep it tracked in the manifest for retry.
            p11_unit = p08_root / "etc/systemd/system/old-demo.service"
            p11_unit.parent.mkdir(parents=True, exist_ok=True)
            p11_unit.write_text("[Unit]\nDescription=Old\n", encoding="utf-8")
            p08_manifest.write_text(
                f"# Managed by dotfiles (chezmoi system/)\n# initramfs-sha256: {p08_sha}\n"
                "/etc/modprobe.d/10-gpu.conf\n/etc/systemd/system/old-demo.service\n",
                encoding="utf-8",
            )
            (p08_stub / "systemctl").write_text(
                '#!/bin/sh\nif [ "$1" = "disable" ] && [ "$2" = "--now" ]; then echo "disable failed" >&2; exit 1; fi\nexit 0\n',
                encoding="utf-8",
            )
            (p08_stub / "systemctl").chmod(0o755)
            # Route systemctl through p08_stub/sudo as well.
            (p08_stub / "sudo").write_text(
                (p08_stub / "sudo").read_text(encoding="utf-8").replace(
                    'exit 0\n',
                    f'if [ "$1" = "systemctl" ]; then shift; exec {str(p08_stub)!r}/systemctl "$@"; fi\nexit 0\n',
                ),
                encoding="utf-8",
            )
            (p08_stub / "sudo").chmod(0o755)
            r_p11 = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(p08_cfg), "--json"],
                env=p08_env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(r_p11.returncode, 1, r_p11.stdout)
            p11_json = json.loads(r_p11.stdout)
            self.assertTrue(any("systemctl disable --now old-demo.service" in i for i in p11_json["domains"]["system"]["issues"]), p11_json)
            self.assertTrue(p11_unit.is_file(), "unit file must NOT be unlinked when systemctl disable --now fails")
            self.assertIn("/etc/systemd/system/old-demo.service\n", p08_manifest.read_text(encoding="utf-8"))

            # 8) P1-1 regression guard: missing `systemctl` on PATH must ALSO refuse to unlink pruned unit!
            (p08_stub / "systemctl").unlink()
            p08_env_nosys = {**p08_env, "PATH": str(p08_stub)}
            r_p11_nosys = subprocess.run(
                [sys.executable, "-B", str(reconcile_bin), "--domain", "system", "--config", str(p08_cfg), "--json"],
                env=p08_env_nosys,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(r_p11_nosys.returncode, 1, r_p11_nosys.stdout)
            self.assertTrue(p11_unit.is_file(), "unit file must NOT be unlinked when systemctl is absent")
            self.assertIn("/etc/systemd/system/old-demo.service\n", p08_manifest.read_text(encoding="utf-8"))

    def test_alma_user_units_convergence(self):
        reconcile_bin = ROOT / "app/runtime/dotfiles-reconcile"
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
            engine = home / ".local/share/mise/shims/dotfiles"
            engine.parent.mkdir(parents=True)
            engine.write_text(
                '#!/bin/sh\ncase "$1" in\n  __runtime-check) exit 0 ;;\n'
                '  --version) echo "dotfiles 0.18.0" ;;\n  *) exit 1 ;;\nesac\n'
            )
            engine.chmod(0o755)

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
                        "--override-data", json.dumps({
                            "host": "dev-box",
                            "profile": "",
                            "hosts": {
                                "dev-box": {
                                    "profile": "desktop",
                                    "trust": "personal",
                                    "extra_bundles": ["alma"],
                                    "almaAlwaysOn": True,
                                }
                            },
                        }),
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
            cfg.update(target="dev-host", host="dev-host", alma_always_on=True)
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
    def test_adoption_trial(self):
        _run_script([sys.executable, str(TESTS / "check_adoption_trial.py")])

    @unittest.skipIf(os.environ.get("SKIP_RUST_APP") == "1", "Rust app binary tested in CI app job")
    def test_hardware_providers(self):
        _run_script([sys.executable, str(TESTS / "check_hardware_providers.py")])


class SecretHookChecks(unittest.TestCase):
    def test_secret_hooks_regression(self):
        _run_script([sys.executable, str(TESTS / "check_secrets_tests.py")])


if __name__ == "__main__":
    unittest.main(verbosity=2)
