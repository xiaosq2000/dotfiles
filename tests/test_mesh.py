"""Offline EasyTier privilege boundary, Fetch handoff, and system service lifecycle."""

import importlib.machinery
import importlib.util
import os
import pwd
import secrets
import stat
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from check_reconcile import ROOT, ReconcileEnv, _write_sudo_stub
from app.runtime.reconcile import cli, system

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib


LAUNCHER = ROOT / "system/mesh/usr/local/libexec/dotfiles-mesh-run"
loader = importlib.machinery.SourceFileLoader("mesh_run", str(LAUNCHER))
spec = importlib.util.spec_from_loader(loader.name, loader)
assert spec is not None
mesh = importlib.util.module_from_spec(spec)
loader.exec_module(mesh)


class LauncherTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.home = self.root / "fixture"
        self.manifest = self.home / mesh.MANIFEST
        self.manifest.parent.mkdir(parents=True)
        for directory in self.manifest.parents:
            if directory == self.root:
                break
            directory.chmod(0o700)
        self.secret = secrets.token_hex(32)
        self.text = f'''schema_version = 1
relay_peers = [
    "tcp://relay.invalid:12345", # example
    "udp://relay.invalid:12345",
]
[identity]
network_name = "{secrets.token_hex(16)}"
network_secret = "{self.secret}"
[nodes.first]
ipv4 = "192.0.2.1/24"
ssh_port = 22
[nodes.first.proxies]
example = {{ cidr = "198.51.100.1/32", mapped = "203.0.113.1/32" }}
[nodes.second]
ipv4 = "192.0.2.2/24"
'''
        self.manifest.write_text(self.text)
        self.manifest.chmod(0o600)

    def read(self):
        # Substitute a temporary filesystem root, not an exemption for writable /tmp.
        real_open = os.open

        def under_root(path, flags, **kwargs):
            return real_open(self.root if path == "/" else path, flags, **kwargs)

        with patch.object(mesh.os, "open", under_root):
            return mesh.read_manifest(Path("/fixture"))

    def test_manifest_directory_and_file_protection(self):
        self.assertEqual(self.read(), tomllib.loads(self.text))
        with patch.object(mesh, "tomllib", None):
            self.assertEqual(self.read(), tomllib.loads(self.text))
        for mode in (0o644, 0o400, 0o660, 0o4600):
            self.manifest.chmod(mode)
            with self.assertRaises(ValueError):
                self.read()
        self.manifest.chmod(0o600)
        fstat = os.fstat

        def different_owner(fd):
            meta = fstat(fd)
            if stat.S_ISREG(meta.st_mode):
                return SimpleNamespace(st_uid=os.getuid() + 1, st_mode=meta.st_mode)
            return meta

        with patch.object(mesh.os, "fstat", different_owner), self.assertRaises(ValueError):
            self.read()
        ancestor = self.home / ".local/share"
        ancestor.chmod(0o775)
        with self.assertRaises(ValueError):
            self.read()
        ancestor.chmod(0o755)
        for path in (ancestor, self.manifest):
            real = path.rename(path.with_suffix(".real"))
            path.symlink_to(real)
            with self.assertRaises(OSError):
                self.read()
            path.unlink()
            real.rename(path)

    def test_fail_closed_on_invalid_fields_including_remote_nodes(self):
        for original, replacement in (
            ("schema_version = 1", "schema_version = 2"), ("schema_version = 1", "schema_version = true"),
            ("relay_peers =", "unknown = 1\nrelay_peers ="), ("tcp://", "http://"),
            ("relay.invalid", "user@relay.invalid"), (":12345", ":65536"), (":12345", ":0"),
            (self.secret, "a" * 63), (self.secret, "x" * 64), ("network_name =", "extra = 1\nnetwork_name ="),
            ("ssh_port = 22", "ssh_port = 0"), ("ssh_port = 22", "ssh_port = true"),
            ("192.0.2.2/24", "192.0.2.2"), ("192.0.2.2/24", "0.0.0.0/0"), ("192.0.2.2/24", "::1/64"),
            ("[nodes.second]", "[nodes.second]\nextra = 1"), ("cidr =", "extra = 1, cidr ="),
            ("198.51.100.1/32", "198.51.100.1/24"), ("203.0.113.1/32", "0.0.0.0/0"),
            ("schema_version = 1", "schema_version = 1\nschema_version = 1"),
            ("[identity]", "[identity]\n[identity]"),
        ):
            for parse in (tomllib.loads, mesh.parse_subset):
                with self.subTest(field=original if original != self.secret else "secret", parser=parse.__name__), self.assertRaises(ValueError):
                    mesh.render(parse(self.text.replace(original, replacement)), "first")
        manifest = self.read()
        for field, value in (("network_name", "f" * 31), ("network_secret", 42)):
            with patch.dict(manifest["identity"], {field: value}), self.assertRaises(ValueError):
                mesh.render(manifest, "first")
        with self.assertRaises(ValueError):
            mesh.render(manifest, "absent")
        self.assertNotIn("proxy_network", tomllib.loads(mesh.render(manifest, "second")))

    def test_intent_host_resolution_and_exec_boundary(self):
        intent = self.home / ".local/state/dotfiles/mesh/enabled"
        intent.parent.mkdir(parents=True)
        config = self.home / ".config/dotfiles"
        config.mkdir(parents=True)
        self.assertRaises(ValueError, mesh.active_host, self.home)
        (config / "context.json").write_text('{"host":""}')
        (config / "reconcile.json").write_text('{"host":"second"}')
        self.assertEqual(mesh.active_host(self.home), "second")
        (config / "context.json").write_text('{"host":"first"}')
        manifest = self.read()
        with (
            patch.object(mesh.pwd, "getpwuid", return_value=SimpleNamespace(pw_dir=str(self.home))),
            patch.object(mesh, "read_manifest", return_value=manifest) as read,
            patch.object(mesh.os, "execv") as execute,
        ):
            for value in ("0", " off\n", "false"):
                intent.write_text(value)
                with self.assertRaises(SystemExit) as stopped:
                    mesh.main()
                self.assertEqual(stopped.exception.code, 0)
            read.assert_not_called()
            intent.unlink()
            fake = self.root / "binary"
            fake.write_text("test")
            fake.chmod(0o755)
            link = self.root / "link"
            link.symlink_to(fake)
            with patch.object(mesh, "CORE", link), self.assertRaises(ValueError):
                mesh.main()
            with patch.object(Path, "lstat", return_value=SimpleNamespace(st_mode=stat.S_IFREG | 0o755, st_uid=1)), self.assertRaises(ValueError):
                mesh.main()
            execute.assert_not_called()
            trusted = SimpleNamespace(st_mode=stat.S_IFREG | 0o755, st_uid=0)

            captured = []

            def capture(_binary, argv):
                path = Path(argv[2])
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
                self.assertEqual(stat.S_IMODE(path.parent.stat().st_mode), 0o700)
                captured.append(path.read_text())

            execute.side_effect = capture
            with patch.object(Path, "lstat", return_value=trusted), patch.object(os, "access", return_value=True):
                mesh.main()
            read.assert_called_with(self.home)
            execute.assert_called_once()
            binary, argv = execute.call_args.args
            self.assertEqual(binary, system.MESH_CORE)
            self.assertEqual(argv, [binary, "-c", argv[2], "-r", "127.0.0.1:23004", "--rpc-portal-whitelist", "127.0.0.1/32"])
            self.assertFalse(any(self.secret in value for value in [*argv, *os.environ.values()]))
            self.assertFalse(Path(argv[2]).exists())
            (raw,) = captured
            self.assertNotIn("rpc_portal", raw)
            parsed = tomllib.loads(raw)
            self.assertEqual(parsed["hostname"], "first")
            self.assertEqual(parsed["network_identity"], manifest["identity"])
            self.assertEqual([p["uri"] for p in parsed["peer"]], manifest["relay_peers"])
            self.assertEqual(parsed["listeners"], ["udp://0.0.0.0:0", "tcp://0.0.0.0:0"])
            self.assertEqual(parsed["proxy_network"], [{"cidr": "198.51.100.1/32", "mapped_cidr": "203.0.113.1/32", "allow": ["tcp", "udp", "icmp"]}])
            self.assertEqual(parsed["flags"], {"dev_name": "mesh0", "encryption_algorithm": "aes-gcm", "private_mode": True,
                                               "latency_first": True, "enable_kcp_proxy": False, "enable_quic_proxy": False, "no_tun": False})


class SystemTests(unittest.TestCase):
    def test_fetch_without_tools_merges_all_routes(self):
        ctx = cli._make_context({}, {}, "fetch")
        with patch.dict(cli.FETCH_ROUTES, {"other": (("skills", None),)}):
            self.assertIn(("skills", None), cli._plan_domains(ctx, None))
            ctx.tools = ("alma-server",)
            self.assertNotIn(("skills", None), cli._plan_domains(ctx, None))

    def test_bundle_only_public_and_private_host(self):
        with ReconcileEnv() as env:
            private = env.home / "private"
            marker = private / "hosts/mesh/etc/marker"
            marker.parent.mkdir(parents=True)
            marker.touch()
            files = system._collect_desired_system_files(ROOT, "mesh", "host", [], private)
            self.assertEqual(list(files), ["/etc/marker"])
            self.assertEqual(files["/etc/marker"][0], marker)

    def test_fetch_install_pending_upgrade_and_ordered_prune(self):
        with ReconcileEnv() as env:
            root, log, manifest = env.home / "root", env.home / "log", env.home / "manifest"
            _write_sudo_stub(env.stubs, root, log=log)
            env.stub_cmd("systemctl", '''
case "$1" in
  list-units)
    [ ! -e "$HOME/enumeration-failure" ] || exit 1
    [ -e "$HOME/stopped" ] || echo 'dotfiles-mesh@running.service loaded active running'
    ;;
  list-unit-files)
    echo 'dotfiles-mesh@.service disabled'
    [ -e "$HOME/disabled" ] || echo 'dotfiles-mesh@boot.service enabled'
    ;;
  disable)
    [ ! -e "$HOME/disable-failure" ] || exit 1
    case "$3" in
      *@running.service) touch "$HOME/stopped" ;;
      *@linked.service) rm "$HOME/root/etc/systemd/system/multi-user.target.wants/$3" ;;
      *@boot.service) [ -e "$HOME/still-enabled" ] || touch "$HOME/disabled" ;;
      *) exit 1 ;;
    esac ;;
  show)
    echo "verify $*" >> "$HOME/log"
    echo 'ActiveState=inactive'
    if [ -e "$HOME/still-running" ]; then echo MainPID=42; else echo MainPID=0; fi ;;
  is-active) exit 1 ;;
esac
''')
            policy = tomllib.loads((ROOT / ".chezmoidata/system.toml").read_text())["system_policy"]
            cfg = {"source_dir": str(ROOT), "trust": "personal", "manage_system": True, "bundles": ["mesh"],
                   "system_policy": {**policy, "superseded_files": [], "manifest_path": str(manifest), "test_root_prefix": str(root)}}
            env.write_cfg(cfg)
            args = ["--domain", "system"]
            unit = root / system.MESH_TEMPLATE[1:]
            rule = root / "usr/share/polkit-1/rules.d/60-dotfiles-mesh.rules"
            installed = root / system.MESH_CORE[1:]
            for _ in range(2):
                result = env.run_json(args)[1]["domains"]["system"]
                self.assertEqual(result["status"], "deferred")
                self.assertEqual(result["reason"], "mesh_binary_pending")
                self.assertEqual(result["retry_hint"], "Run dotfiles sync after fetch completes")
            self.assertTrue(unit.is_file() and rule.is_file())
            self.assertIn(f"systemctl enable dotfiles-mesh@{pwd.getpwuid(os.getuid()).pw_name}.service", log.read_text())
            self.assertNotIn(system.MESH_CORE, manifest.read_text())
            current = env.home / ".local/opt/dotfiles/easytier/current"
            release = current.parent / "release"
            release.mkdir(parents=True)
            current.symlink_to(release)
            core = current / "easytier-core"
            core.symlink_to("/bin/true")
            self.assertEqual(env.run(args, check=False).returncode, 1)
            core.unlink()
            core.write_bytes(b"payload")
            self.assertEqual(env.run(args, check=False).returncode, 1)
            core.chmod(0o755)
            for version in (b"payload", b"upgrade"):
                core.write_bytes(version)
                env.run(args)
                self.assertEqual(installed.read_bytes(), version)
                self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o755)
                self.assertIn(system.MESH_CORE, manifest.read_text())
            self.assertNotIn("restart", log.read_text())
            core.unlink()
            self.assertEqual(env.run_json(args)[1]["domains"]["system"]["reason"], "mesh_binary_pending")
            self.assertTrue(installed.exists())
            env.write_cfg({**cfg, "bundles": []})
            for failure in ("enumeration-failure", "disable-failure", "still-running", "still-enabled", None):
                for marker in ("stopped", "disabled"):
                    (env.home / marker).unlink(missing_ok=True)
                link = unit.parent / "multi-user.target.wants/dotfiles-mesh@linked.service"
                link.parent.mkdir(exist_ok=True)
                if not link.is_symlink():
                    link.symlink_to("../" + unit.name)
                log.write_text("")
                if failure:
                    (env.home / failure).touch()
                    self.assertEqual(env.run(args, check=False).returncode, 1)
                    self.assertTrue(unit.exists() and rule.exists() and installed.exists())
                    self.assertIn(system.MESH_TEMPLATE, manifest.read_text())
                    self.assertNotIn("rm -f", log.read_text())
                    (env.home / failure).unlink()
                else:
                    env.run(args)
            operations = log.read_text()
            self.assertFalse(link.is_symlink())
            for instance in ("boot", "linked", "running"):
                name = f"dotfiles-mesh@{instance}.service"
                self.assertLess(operations.index(f"disable --now {name}"), operations.index("verify show", operations.index(f"disable --now {name}")))
            self.assertLess(operations.rindex("verify show"), operations.index("rm -f"))
            self.assertLess(operations.index(f"rm -f {system.MESH_TEMPLATE}"), operations.index("daemon-reload"))
            self.assertFalse(unit.exists() or rule.exists() or installed.exists())
            self.assertNotIn(system.MESH_CORE, manifest.read_text())
