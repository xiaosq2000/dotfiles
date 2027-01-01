"""Offline EasyTier privilege boundary, Fetch handoff, and system service lifecycle."""

import errno
import importlib.machinery
import importlib.util
import io
import json
import os
import pwd
import runpy
import secrets
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

if __package__:  # Match unittest discover -s tests for direct tests.test_mesh runs.
    sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_repo_invariants as invariants
from check_reconcile import ENGINE, HAS_ENGINE, ROOT, ReconcileEnv, _write_sudo_stub
from app.runtime.reconcile import cli, common, system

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


class MeshRelayTests(unittest.TestCase):
    unit = "dotfiles-mesh-relay.service"
    sync = ["--domain", "user-services"]
    fetch = ["--trigger", "fetch", "--tool", "easytier"]

    def setUp(self):
        self.env = self.enterContext(ReconcileEnv())
        self.cfg = {"trust": "shared", "manage_system": False, "bundles": ["mesh-relay"],
                    "digests": {"mesh_relay_unit": "unit-a"}}
        self.env.write_cfg(self.cfg)
        home = self.env.home
        (home / ".config").chmod(0o755)
        self.env.cfg_path.parent.chmod(0o700)
        self.log = home / "calls"
        self.env.stub_systemctl(log=self.log)
        self.binary = home / ".local/opt/dotfiles/easytier/current/easytier-core"
        self.binary.parent.mkdir(parents=True)
        self.config = home / ".config/dotfiles/mesh-relay/relay.toml"
        self.service = home / ".config/systemd/user" / self.unit
        self.service.parent.mkdir(parents=True)
        self.link = self.service.parent / "default.target.wants" / self.unit
        shutil.copyfile(ROOT / "private_dot_config/systemd/user" / self.unit, self.service)

    def ready(self):
        self.binary.write_text("core-a")
        self.binary.chmod(0o755)
        self.config.parent.mkdir(mode=0o700, exist_ok=True)
        self.config.write_text("# relay")
        self.config.chmod(0o600)

    def outcome(self, args=None):
        return self.env.run_json(args or self.sync, check=False)[1]["domains"]["user-services"]

    def test_defer_without_bus_and_reject_unsafe_config(self):
        self.assertEqual(self.outcome()["reason"], "mesh_relay_binary_missing")
        self.assertEqual(stat.S_IMODE(self.config.parent.stat().st_mode), 0o700)
        self.binary.write_text("not executable")
        self.assertEqual(self.outcome(self.fetch)["reason"], "mesh_relay_binary_missing")
        self.binary.chmod(0o755)
        self.assertEqual(self.outcome()["reason"], "mesh_relay_config_missing")
        self.ready()
        for path, mode in [(self.config, 0o644), (self.config.parent, 0o755), (self.config.parent.parent, 0o775)]:
            old = path.stat().st_mode
            path.chmod(mode)
            self.assertEqual(self.outcome()["status"], "error")
            path.chmod(old)
        for path in (self.config, self.config.parent, self.config.parent.parent):
            real = path.rename(path.with_suffix(".real"))
            path.symlink_to(real)
            self.assertEqual(self.outcome()["status"], "error")
            path.unlink()
            real.rename(path)
        self.assertFalse(self.log.exists())
        self.assertFalse(self.link.is_symlink())

    def test_relay_reconciles_while_legacy_retirement_is_pending(self):
        self.ready()
        self.link.parent.mkdir(mode=0o755)
        for directory in (self.service.parent.parent, self.service.parent):
            directory.chmod(0o755)
        self.env.write_state({"user-services": {"status": "ok", "state": {"wg": True}}})
        self.env.stub_cmd("nmcli", "exit 1")
        sync = [*self.sync, "--trigger", "sync"]
        result = self.outcome(sync)
        self.assertEqual(result["reason"], "wg_retirement_pending")
        self.assertTrue(result["state"]["wg"])
        self.assertTrue(result["state"]["mesh_relay"])
        self.assertEqual(result["state"]["items"]["mesh-relay"]["status"], "ok")
        self.assertEqual(self.link.resolve(strict=True), self.service)

        self.env.stub_systemctl(log=self.log, active_units=(self.unit,))
        self.env.stub_cmd("nmcli", "exit 0")
        self.config.write_text("# changed")
        self.assertTrue(self.outcome(self.fetch)["state"]["wg"])
        self.assertIn(f"--user restart {self.unit}", self.log.read_text())
        result = self.outcome(sync)
        self.assertEqual(result["status"], "ok")
        self.assertFalse(result["state"]["wg"])
        self.assertTrue(result["state"]["mesh_relay"])
        self.assertEqual(self.log.read_text().count(f"--user restart {self.unit}"), 1)

    def test_enable_restart_and_retire(self):
        self.ready()
        self.assertIn("-r 127.0.0.1:23004 --rpc-portal-whitelist 0.0.0.0/32 --no-tun\n", self.service.read_text())
        self.assertEqual(self.outcome()["status"], "ok")
        self.assertEqual(self.link.resolve(strict=True), self.service)
        self.assertIn(f"--user start {self.unit}", self.log.read_text())
        self.env.stub_systemctl(log=self.log, active_units=(self.unit,), list_units=(self.unit,))
        self.log.write_text("")
        self.assertEqual(self.outcome()["status"], "ok")
        self.assertNotIn("daemon-reload", self.log.read_text())
        self.cfg["digests"] = {"mesh_relay_unit": "unit-b"}
        self.env.write_cfg(self.cfg)
        for count, args in enumerate((self.sync, self.sync, self.fetch), 1):
            if count == 2:
                self.config.write_text("# changed")
            if count == 3:
                self.binary.write_text("core-b")
            self.assertEqual(self.outcome(args)["status"], "ok")
            self.assertEqual(self.log.read_text().count(f"--user restart {self.unit}"), count)
        self.env.write_cfg({"bundles": []})
        self.assertEqual(self.outcome()["status"], "ok")
        for action in ("stop", "reset-failed"):
            self.assertIn(f"--user {action} {self.unit}", self.log.read_text())
        self.assertFalse(self.link.is_symlink())
        self.assertFalse(self.service.exists())
        self.assertTrue(self.config.exists())

    @unittest.skipUnless(HAS_ENGINE, "requires built dotfiles CLI")
    def test_client_status_projects_latency_next_hop(self):
        self.env.stub_systemctl(body="echo active")
        self.env.stub_cmd("easytier-cli", """case "$5" in
  peer) echo '[{"hostname":"anchor","ipv4":"192.0.2.1","cost":"relay","lat_ms":512}]' ;;
  route) echo '[{"ipv4":"192.0.2.1","next_hop_hostname":"relay-b","next_hop_hostname_lat_first":"PublicServer_edge-a"}]' ;;
esac""", directory=self.binary.parent)
        status = subprocess.check_output([ENGINE, "network", "mesh", "status"], env=self.env.env(), text=True)
        self.assertIn("mesh-relay (via edge-a): anchor 192.0.2.1 12.0 ms", status)

    def test_companion_handoff_preserves_unit_and_enablement(self):
        self.ready()
        self.assertEqual(self.outcome()["status"], "ok")
        self.log.write_text("")
        self.env.write_cfg({"companions": [{"id": "other", "owns": [f"service:{self.unit}"]}]})
        self.assertEqual(self.outcome()["status"], "ok")
        self.assertEqual(self.log.read_text(), "")
        self.assertEqual(self.link.resolve(strict=True), self.service)

    def test_first_enable_failure_never_strands_wants_link(self):
        self.ready()
        for failure in ("daemon-reload", "start"):
            self.env.write_cfg(self.cfg)
            self.env.stub_systemctl(body=f'case "$2" in is-active) exit 3;; {failure}) exit 1;; esac\nexit 0')
            self.assertEqual(self.outcome()["status"], "error")
            self.assertFalse(self.link.is_symlink())
            self.env.write_cfg({"bundles": []})
            self.assertEqual(self.outcome()["status"], "ok")
            self.assertFalse(self.link.is_symlink())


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
        self.config = self.home / ".config/dotfiles"
        self.config.mkdir(parents=True)
        self.selection = {"schema_version": 3, "target": "first", "host": "first", "kind": "host",
                          "trust": "personal", "manage_system": True, "mesh": True, "bundles": ["mesh"]}
        (self.config / "reconcile.json").write_text(json.dumps(self.selection))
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

    def test_subset_inline_tables_are_closed(self):
        for text in ('identity = { network_name = "value" }\n[identity]\nnetwork_secret = "other"',
                     '[nodes.first]\nproxies = { example = "a" }\n[nodes.first.proxies]',
                     'nodes = { first = "a" }\n[nodes.second]'):
            for parse in (tomllib.loads, mesh.parse_subset):
                with self.subTest(parser=parse.__name__, text=text), self.assertRaises(ValueError):
                    parse(text)

    def test_subset_rejects_non_toml_whitespace(self):
        for text in ('schema_version\u00a0= 1', 'schema_version =\u00a01',
                     'relay_peers = [\u00a0"one"]', 'relay_peers = ["one",\u00a0"two"]',
                     'example = { cidr = "one",\u00a0mapped = "two" }'):
            for parse in (tomllib.loads, mesh.parse_subset):
                with self.subTest(parser=parse.__name__, text=text), self.assertRaises(ValueError):
                    parse(text)

    def test_fleet_route_boundaries(self):
        manifest = self.read()
        second = manifest["nodes"]["second"]
        for prefix in (16, 30):
            with patch.dict(second, ipv4=f"192.0.2.2/{prefix}"):
                mesh.render(manifest, "first")
        for address in ("192.0.2.2/1", "192.0.2.2/8", "192.0.2.2/15", "192.0.2.2/31", "192.0.2.2/32",
                        "192.0.2.1/25", "203.0.113.2/24"):
            with self.subTest(address=address), patch.dict(second, ipv4=address), self.assertRaises(ValueError):
                mesh.render(manifest, "first")
        for mapped in ("198.51.100.2/32", "203.0.113.1/32", "192.0.2.99/32"):
            proxies = {"other": {"cidr": "198.51.100.2/32", "mapped": mapped}}
            with self.subTest(mapped=mapped), patch.dict(second, proxies=proxies), self.assertRaises(ValueError):
                mesh.render(manifest, "first")

    def test_physical_routes_are_disjoint_across_the_fleet(self):
        for same_node in (True, False):
            for reverse in (True, False):
                with self.subTest(same_node=same_node, reverse=reverse):
                    manifest = self.read()
                    nodes = manifest["nodes"]
                    name = "first" if same_node else "second"
                    proxies = nodes[name].setdefault("proxies", {})
                    proxies["other"] = {"cidr": "203.0.113.1/32", "mapped": "203.0.113.2/32"}
                    if reverse:
                        if same_node:
                            nodes[name]["proxies"] = dict(reversed(proxies.items()))
                        else:
                            manifest["nodes"] = dict(reversed(nodes.items()))
                    with self.assertRaises(ValueError):
                        mesh.render(manifest, "first")

        # The physical address collides only with a subnet declared later.
        manifest = self.read()
        manifest["nodes"]["second"]["ipv4"] = "198.51.100.2/24"
        with self.assertRaises(ValueError):
            mesh.render(manifest, "first")

    def test_context_host_inheritance(self):
        context = self.config / "context.json"
        spec = {"profile": "base", "trust": "personal", "extra_bundles": ["mesh"]}
        parent = {"bundles": ["core"], "manageSystem": True}
        data = {"host": "first", "hosts": {"first": spec}, "profiles": {"base": parent}}
        context.write_text(json.dumps(data))
        self.assertEqual(mesh.active_host(self.home), "first")
        parent["manageSystem"] = False
        spec["manageSystem"] = True
        context.write_text(json.dumps(data))
        self.assertEqual(mesh.active_host(self.home), "first")

    def test_launcher_eligibility_and_restart_policy(self):
        unit = (ROOT / "system/mesh" / system.MESH_TEMPLATE[1:]).read_text()
        self.assertIn(f"ConditionFileIsExecutable={mesh.CORE}", unit.split("[Service]")[0])
        self.assertIn("RestartPreventExitStatus=78", unit.split("[Service]")[1])
        for key in ("CapabilityBoundingSet", "AmbientCapabilities"):
            self.assertIn(f"{key}=CAP_NET_ADMIN CAP_NET_RAW", unit.splitlines())
        self.assertIn("RestrictAddressFamilies=AF_INET AF_INET6 AF_NETLINK AF_UNIX", unit.splitlines())
        self.assertEqual(mesh.active_host(self.home), "first")
        context = self.config / "context.json"
        reconcile = self.config / "reconcile.json"
        context.write_text(json.dumps({"host": "second", "hosts": {
            "first": {"trust": "personal", "manageSystem": True, "bundles": ["mesh"]},
        }}))
        with self.assertRaises(ValueError):
            mesh.active_host(self.home)

        def launch(code):
            with (
                patch.object(pwd, "getpwuid", return_value=SimpleNamespace(pw_dir=str(self.home))),
                patch.object(os, "execv") as execute,
                patch.object(os, "open", wraps=os.open) as opened,
                patch("sys.stderr", new_callable=io.StringIO) as stderr,
                self.assertRaises(SystemExit) as stopped,
            ):
                runpy.run_path(str(LAUNCHER), run_name="__main__")
            execute.assert_not_called()
            self.assertFalse(any(call.args[0] == "/" for call in opened.call_args_list))
            self.assertEqual(stopped.exception.code, code)
            self.assertEqual(bool(stderr.getvalue()), code == 78)
            self.assertNotIn(self.secret, stderr.getvalue())

        launch(78)
        spec = {"profile": "base", "trust": "personal", "extra_bundles": ["mesh"]}
        parent = {"bundles": ["core"], "manageSystem": True}
        for changes in ({"trust": "shared"}, {"manageSystem": False}, {"manageSystem": 1},
                        {"extra_bundles": []}, {"exclude_bundles": ["mesh"]},
                        {"exclude_bundles": "mesh"}, {"profile": "missing"}):
            with self.subTest(context_changes=changes):
                context.write_text(json.dumps({"host": "first", "hosts": {"first": {**spec, **changes}},
                                               "profiles": {"base": parent}}))
                launch(78)
        context.write_text('{"host":"first"}')
        launch(78)
        context.unlink()
        for changes in ({"mesh": False, "bundles": []}, {"trust": "shared"}, {"trust": "public"},
                        {"manage_system": False}, {"kind": "profile", "host": "", "profile": "base",
                                                   "target": "base", "trust": "public", "mesh": False, "bundles": []}):
            with self.subTest(changes=changes):
                reconcile.write_text(json.dumps({**self.selection, **changes}))
                launch(0)
        for changes in ({"schema_version": 2}, {"schema_version": 3.0}, {"kind": "other"}, {"trust": "unknown"},
                        {"host": "second"}, {"host": " ", "target": " "}, {"kind": "profile", "profile": "first"},
                        {"kind": "profile", "host": "", "profile": "base"},
                        {"mesh": False}, {"bundles": []}, {"bundles": "mesh"}, {"bundles": ["mesh", ""]},
                        {"bundles": ["mesh", 1]}, {"mesh": 1}, {"manage_system": 1}):
            with self.subTest(changes=changes):
                reconcile.write_text(json.dumps({**self.selection, **changes}))
                launch(78)
        for field in self.selection:
            with self.subTest(missing=field):
                reconcile.write_text(json.dumps({k: v for k, v in self.selection.items() if k != field}))
                launch(78)
        reconcile.write_text(self.secret)
        launch(78)
        reconcile.unlink()
        launch(78)

    def intent_path(self):
        state = self.home / ".local/state"
        for directory in (state, state / "dotfiles", state / "dotfiles/mesh"):
            directory.mkdir(mode=0o700)
        return state / "dotfiles/mesh/enabled"

    def test_unsafe_intent_is_config_error(self):
        intent = self.intent_path()
        for case in ("off", "auto", "bad", "", "0" * 65, "symlink", "fifo"):
            with self.subTest(case=case):
                if case == "symlink":
                    intent.symlink_to(self.root / "missing")
                elif case == "fifo":
                    os.mkfifo(intent)
                else:
                    intent.write_text(case)
                    intent.chmod({"off": 0o644, "auto": 0o666}.get(case, 0o600))
                with (
                    patch.object(pwd, "getpwuid", return_value=SimpleNamespace(pw_dir=str(self.home))),
                    patch("sys.stderr", new_callable=io.StringIO),
                    self.assertRaises(SystemExit) as stopped,
                ):
                    runpy.run_path(str(LAUNCHER), run_name="__main__")
                self.assertEqual(stopped.exception.code, 78)
                intent.unlink()

    def test_only_local_proxies_keep_raw_capability_at_exec(self):
        manifest = self.read()
        trusted = SimpleNamespace(st_mode=stat.S_IFREG | 0o755, st_uid=0)
        with (
            patch.object(mesh.pwd, "getpwuid", return_value=SimpleNamespace(pw_dir=str(self.home))),
            patch.object(mesh, "read_manifest", return_value=manifest),
            patch.object(Path, "lstat", return_value=trusted),
            patch.object(os, "access", return_value=True),
            patch.object(mesh, "drop_cap_net_raw") as drop,
            patch.object(os, "execv") as execute,
        ):
            mesh.main()
            drop.assert_not_called()
            execute.assert_called_once()
            self.selection.update(host="second", target="second")
            (self.config / "reconcile.json").write_text(json.dumps(self.selection))
            for explicit in (False, True):
                if explicit:
                    manifest["nodes"]["second"]["proxies"] = {}
                drop.reset_mock()
                execute.reset_mock()
                execute.side_effect = lambda *_: drop.assert_called_once_with()
                mesh.main()
                execute.assert_called_once()
            execute.reset_mock()
            drop.side_effect = PermissionError
            with self.assertRaises(PermissionError):
                mesh.main()
            execute.assert_not_called()

    def test_intent_host_resolution_and_exec_boundary(self):
        intent = self.intent_path()
        spec = {"trust": "personal", "manageSystem": True, "bundles": ["mesh"]}
        (self.config / "context.json").write_text(json.dumps({"host": "first", "hosts": {"first": spec}}))
        manifest = self.read()
        with (
            patch.object(mesh.pwd, "getpwuid", return_value=SimpleNamespace(pw_dir=str(self.home))),
            patch.object(mesh, "read_manifest", return_value=manifest) as read,
            patch.object(mesh.os, "execv") as execute,
        ):
            for value in ("0", " off\n", "false"):
                intent.write_text(value)
                intent.chmod(0o600)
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
                                               "latency_first": True, "bind_device": False, "enable_kcp_proxy": True,
                                               "enable_udp_fec": True, "enable_udp_fec_kcp": True, "enable_quic_proxy": False,
                                               "no_tun": False})


class CapabilityTests(unittest.TestCase):
    def setUp(self):
        def mock(module, name):
            patcher = patch.object(module, name)
            self.addCleanup(patcher.stop)
            return patcher.start()

        self.libc = mock(mesh.ctypes, "CDLL").return_value
        self.libc.prctl.return_value = self.libc.capset.return_value = 0
        self.status = mock(mesh, "capabilities")
        self.get_errno = mock(mesh.ctypes, "get_errno")

    def test_lower_and_clear_preserves_other_capabilities_in_both_words(self):
        admin, raw = 1 << 12, 1 << 13
        other = (admin, admin | (1 << 40), 1 << 33, admin)
        self.status.side_effect = [tuple(bits | raw for bits in other), other]
        mesh.drop_cap_net_raw()
        self.libc.prctl.assert_called_once_with(47, 3, 13, 0, 0)
        self.libc.capset.assert_called_once()
        header, data = self.libc.capset.call_args.args
        self.assertEqual(list(header), [0x20080522, 0])
        self.assertEqual([(word.effective, word.permitted, word.inheritable) for word in data],
                         [(admin, admin, 0), (0, 256, 2)])
        self.assertEqual(self.libc.method_calls[0][0], "prctl")

    def test_drop_fails_closed_for_each_held_set_and_false_success(self):
        for i in range(4):
            self.status.return_value = tuple(1 << 13 if j == i else 0 for j in range(4))
            for call in (self.libc.prctl, self.libc.capset):
                call.return_value = -1
                for error in (errno.EPERM, errno.EINVAL):
                    self.get_errno.return_value = error
                    with self.assertRaises(OSError):
                        mesh.drop_cap_net_raw()
                call.return_value = 0
            with self.assertRaises(ValueError):
                mesh.drop_cap_net_raw()

    def test_only_expected_unprivileged_errors_are_tolerated(self):
        self.status.return_value = (0, 0, 0, 0)
        self.libc.prctl.return_value = self.libc.capset.return_value = -1
        for error in (errno.EPERM, errno.EINVAL):
            self.get_errno.return_value = error
            mesh.drop_cap_net_raw()
        self.assertEqual(self.libc.capset.call_count, 2)
        self.get_errno.return_value = errno.EIO
        with self.assertRaises(OSError):
            mesh.drop_cap_net_raw()


class PrivilegeBoundaryTests(unittest.TestCase):
    def test_raw_socket_invariant_requires_positive_packet_free_allowlist(self):
        for key in ("AmbientCapabilities", "CapabilityBoundingSet"):
            unit = f"[Service]\n{key}=CAP_NET_ADMIN CAP_NET_RAW\n"
            safe = "RestrictAddressFamilies=AF_INET AF_UNIX\n"
            for restriction in ("", "# " + safe, safe + "RestrictAddressFamilies=",
                                "RestrictAddressFamilies=~AF_INET", safe + "RestrictAddressFamilies=AF_PACKET",
                                "[Unit]\n" + safe):
                with self.subTest(key=key, restriction=restriction), patch.object(invariants, "fail") as fail:
                    invariants.check_raw_socket_families("test.service", unit + restriction)
                    fail.assert_called()
            with patch.object(invariants, "fail") as fail:
                invariants.check_raw_socket_families("test.service", unit + safe)
                fail.assert_not_called()

    def test_status_requires_all_four_sets(self):
        status = "CapEff:\t1000\nCapPrm:\t3000\nCapInh:\t0010\nCapBnd:\tffff\n"
        with patch.object(Path, "read_text", return_value=status) as read:
            with self.assertRaises(KeyError):
                mesh.capabilities()
            read.return_value += "CapAmb:\t2000\n"
            self.assertEqual(mesh.capabilities(), (4096, 12288, 16, 8192))


class SystemTests(unittest.TestCase):
    def test_save_state_creates_private_mesh_ancestors_under_group_umask(self):
        with ReconcileEnv() as env:
            local = env.home / ".local"
            local.mkdir(mode=0o755)
            previous = os.umask(0o002)
            try:
                common.save_state(env.state_path, {})
            finally:
                os.umask(previous)
            self.assertEqual(stat.S_IMODE(local.stat().st_mode), 0o755)
            for directory in (local / "state", env.state_path.parent):
                self.assertEqual(stat.S_IMODE(directory.stat().st_mode), 0o700)
            self.assertEqual(stat.S_IMODE(env.state_path.stat().st_mode), 0o600)
            self.assertEqual(mesh.read_intent(env.home), "auto")
            common.atomic_write_text(env.state_path.parent / "mesh/enabled", "on\n")
            self.assertEqual(mesh.read_intent(env.home), "on")

    @unittest.skipUnless(shutil.which("chezmoi"), "requires chezmoi with builtin age")
    def test_personal_overlay_never_logs_decrypted_manifest(self):
        with ReconcileEnv() as env:
            chezmoi = shutil.which("chezmoi")
            (env.stubs / "chezmoi").symlink_to(chezmoi)
            public = env.home / ".local/share/chezmoi"
            for directory in (public.parent.parent, public.parent, public):
                directory.mkdir(mode=0o755)
            key = env.home / ".config/chezmoi/personal.key"
            key.parent.mkdir(mode=0o700, parents=True)
            subprocess.run([chezmoi, "age-keygen", "-o", key], env=env.env(), capture_output=True, check=True)
            key.chmod(0o600)
            recipient = next(s.split()[-1] for s in key.read_text().splitlines() if s.startswith("# public key:"))
            cfg = env.home / "encrypt.toml"
            cfg.write_text(f'encryption="age"\nuseBuiltinAge=true\n[age]\nrecipient="{recipient}"\n')
            env.write_cfg({"trust": "personal", "source_dir": str(public),
                           "secrets": {"personal": {"ageRecipient": recipient}}})
            env.cfg_path.with_name("policy.json").write_text('{"jail": {}, "secrets": {}}')
            source = env.home / ".local/share/dotfiles-private/personal/dot_local/share/dotfiles/private_personal/private_mesh/encrypted_private_manifest.toml.age"
            source.parent.mkdir(parents=True)
            target = env.home / mesh.MANIFEST
            old, new = secrets.token_hex(32), secrets.token_hex(32)

            def check(*args, fail=False):
                result = env.run(["--domain", "overlay", *args], check=False)
                ledger = env.state_path.read_text() if env.state_path.exists() else ""
                for sentinel in (old, new):
                    self.assertFalse(sentinel in result.stdout + result.stderr + ledger)
                self.assertEqual(result.returncode, int(fail), result.stdout + result.stderr)
                return result.stdout

            for secret in (old, new):
                data = f'[identity]\nnetwork_secret = "{secret}"\n'.encode()
                source.write_bytes(subprocess.run([chezmoi, "encrypt", "-c", cfg], env=env.env(), input=data,
                                                  capture_output=True, check=True).stdout)
                self.assertIn(str(mesh.MANIFEST), check("--dry-run"))
                check("--dry-run", "--json")
                self.assertEqual(target.exists(), secret == new)
                previous = os.umask(0o002)
                try:
                    check("--json")
                finally:
                    os.umask(previous)
                self.assertEqual(mesh.read_intent(env.home), "auto")
                self.assertTrue(target.read_bytes() == data)

            # Malicious diagnostics on either stream must not enter the report or ledger.
            (env.stubs / "chezmoi").unlink()
            for action in ("apply", "status", "verify", "managed"):
                env.stub_cmd("chezmoi", f'''case " $* " in
  *"/personal "*" {action} "*) echo "{old}"; echo "{new}" >&2; exit 1 ;;
esac
exec "{chezmoi}" "$@"''')
                flags = [] if action == "verify" else ["--dry-run"]
                check(*flags, fail=True)
                report = json.loads(check(*flags, "--json", fail=True))
                self.assertIn(f"personal {action} failed", report["domains"]["overlay"]["summary"])

    def test_mesh_dropin_refresh_and_deselection_without_user_bus(self):
        self.assertEqual(cli.FETCH_ROUTES["easytier"], (("user-services", frozenset({"mesh-relay"})),))
        with ReconcileEnv() as env:
            env.write_cfg({"trust": "personal", "manage_system": True, "bundles": ["mesh"]})
            log = env.home / "calls"
            tool = env.stub_cmd("dotfiles", 'echo "$*" >> "$HOME/calls"')
            env.stub_cmd("systemctl", 'echo unexpected >> "$HOME/calls"; exit 1')
            dropin = env.home / ".ssh/config.d/10-dotfiles-mesh.conf"
            dropin.parent.parent.mkdir(mode=0o700)
            dropin.parent.mkdir(mode=0o700)
            sync = ["--domain", "user-services"]
            upgrade = ["--trigger", "mise", "--tool", "dotfiles"]
            stub_env = env.env(DOTFILES_ENGINE_BIN="")
            env.run(sync, env=stub_env)
            self.assertFalse(dropin.exists())
            managed = "# Managed by dotfiles network mesh\n"
            dropin.write_text(managed)
            env.run([*sync, "--dry-run"], env=stub_env)
            env.run(["--trigger", "fetch", "--tool", "easytier"], env=stub_env)
            self.assertEqual(log.read_text().splitlines(), ["network mesh refresh-ssh"])
            for args in (sync, upgrade):
                result = env.run_json(args, env=stub_env)[1]["domains"]["user-services"]
                self.assertEqual(result["state"]["items"]["mesh"]["status"], "ok")
            env.stub_cmd("dotfiles", "exit 1")
            failed = env.run_json(upgrade, env=stub_env, check=False)[1]["domains"]["user-services"]
            self.assertEqual(failed["state"]["items"]["mesh"]["status"], "error")
            self.assertEqual(dropin.read_text(), managed)
            env.write_cfg({"bundles": []})
            env.stub_cmd("dotfiles", 'echo "$*" >> "$HOME/calls"')
            env.run([*sync, "--dry-run"], env=stub_env)
            env.run(upgrade, env=stub_env)
            self.assertEqual(log.read_text().splitlines(), ["network mesh refresh-ssh"] * 4)
            self.assertTrue(dropin.exists())  # Only the CLI may remove it when installed.
            tool.unlink()
            dropin.write_text("handwritten")
            self.assertEqual(env.run(sync, env=stub_env, check=False).returncode, 1)
            self.assertEqual(dropin.read_text(), "handwritten")
            dropin.unlink()
            other = env.home / "other"
            other.write_text(managed)
            dropin.symlink_to(other)
            self.assertEqual(env.run(sync, env=stub_env, check=False).returncode, 1)
            self.assertTrue(dropin.is_symlink())
            dropin.unlink()
            dropin.write_text(managed)
            env.run(sync, env=stub_env)
            self.assertFalse(dropin.exists())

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

    def test_managed_destinations_require_regular_root_owned_files(self):
        with ReconcileEnv() as env:
            dst = env.home / "rule"
            dst.write_text("rule")
            dst.chmod(0o644)
            link = env.home / "link"
            link.symlink_to(dst)
            self.assertFalse(system._managed_file(link, 0o644, str(env.home)))
            self.assertTrue(system._managed_file(dst, 0o644, str(env.home)))
            for uid, gid in ((0, 0), (0, 1), (1, 0)):
                meta = SimpleNamespace(st_mode=stat.S_IFREG | 0o644, st_uid=uid, st_gid=gid)
                with patch.object(Path, "lstat", return_value=meta):
                    self.assertEqual(system._managed_file(dst, 0o644, ""), uid == gid == 0)

    def test_fetch_install_pending_upgrade_and_ordered_prune(self):
        with ReconcileEnv() as env:
            root, log, manifest = env.home / "root", env.home / "log", env.home / "manifest"
            _write_sudo_stub(env.stubs, root, log=log)
            env.stub_cmd("systemctl", r'''
case "$1" in
  list-units|list-unit-files)
    # Filtered listings return 1 when the last matching instance disappears.
    case "$*" in
      *--state*|*'@*'*)
        if [ "$1" = list-units ]; then
          [ ! -e "$HOME/stopped" ] || exit 1
        elif [ -e "$HOME/disabled" ] && [ -e "$HOME/runtime-disabled" ]; then
          exit 1
        fi ;;
      *) [ "$*" = "$1 --no-legend --no-pager --plain --full" ] || exit 2 ;;
    esac
    [ ! -e "$HOME/$1-failure" ] || exit 1
    if [ "$1" = list-units ]; then
      echo 'other@running.service loaded active running'
      echo 'dotfiles-mesh@inactive.service loaded inactive dead'
      [ -e "$HOME/stopped" ] || echo 'dotfiles-mesh@running.service loaded active running'
    else
      echo 'dotfiles-mesh@.service indirect enabled'
      echo 'dotfiles-mesh@unselected.service disabled enabled'
      echo 'other@boot.service enabled'
      [ -e "$HOME/disabled" ] || echo 'dotfiles-mesh@boot.service enabled disabled'
      [ -e "$HOME/runtime-disabled" ] || echo 'dotfiles-mesh@temporary.service enabled-runtime disabled'
    fi ;;
  is-enabled)
    [ "$#" = 2 ] || exit 2
    if [ -e "$HOME/runtime-only" ]; then echo enabled-runtime; else echo enabled; fi ;;
  enable)
    [ -e "$HOME/enable-failure" ] || rm -f "$HOME/runtime-only" ;;
  stop)
    [ ! -e "$HOME/stop-failure" ] || exit 1
    case "$2" in
      *@running.service) touch "$HOME/stopped" ;;
      *@boot.service|*@linked.service|*@temporary.service) ;;
      *) exit 2 ;;
    esac ;;
  show)
    echo "verify $*" >> "$HOME/log"
    [ ! -e "$HOME/show-failure" ] || exit 1
    if [ -e "$HOME/still-active" ]; then
      echo ActiveState=active
    elif [ "$6" = dotfiles-mesh@boot.service ] && [ ! -e "$HOME/reset" ]; then
      echo ActiveState=failed
    else
      echo ActiveState=inactive
    fi
    if [ -e "$HOME/still-running" ] || { [ -e "$HOME/live-after-reset" ] && [ -e "$HOME/reset" ]; }; then
      echo MainPID=42
    else
      echo MainPID=0
    fi ;;
  reset-failed)
    [ "$#" = 2 ] && [ "$2" = dotfiles-mesh@boot.service ] || exit 2
    [ ! -e "$HOME/reset-failure" ] || exit 1
    [ -e "$HOME/still-failed" ] || touch "$HOME/reset" ;;
  disable)
    [ ! -e "$HOME/disable-failure" ] || exit 1
    case "$2" in
      --runtime)
        [ ! -e "$HOME/runtime-failure" ] || exit 1
        case "$3" in
          *@linked.service) rm "$HOME/root/run/systemd/system/multi-user.target.requires/$3" ;;
          *@temporary.service) touch "$HOME/runtime-disabled" ;;
          *) exit 2 ;;
        esac ;;
      *@linked.service) rm "$HOME/root/etc/systemd/system/multi-user.target.wants/$2" ;;
      *@boot.service) [ -e "$HOME/still-enabled" ] || touch "$HOME/disabled" ;;
      *) exit 2 ;;
    esac ;;
  is-active) exit 1 ;;
  daemon-reload) ;;
  *) exit 2 ;;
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
            self.assertIn("install -D -T ", log.read_text())
            self.assertIn(f"systemctl enable dotfiles-mesh@{pwd.getpwuid(os.getuid()).pw_name}.service", log.read_text())
            self.assertNotIn(system.MESH_CORE, manifest.read_text())
            (env.home / "runtime-only").touch()
            (env.home / "enable-failure").touch()
            log.write_text("")
            failed = env.run_json(args, check=False)[1]["domains"]["system"]
            self.assertEqual(failed["status"], "error")
            self.assertIn("persistent enablement", str(failed["issues"]))
            (env.home / "enable-failure").unlink()
            env.run(args)
            self.assertFalse((env.home / "runtime-only").exists())
            self.assertEqual(log.read_text().count("systemctl enable "), 2)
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
            poison_tmp = env.home / "poison-tmpdir"
            poison_tmp.mkdir()
            for version in (b"\x00\xffpayload\x00", b"upgrade\x00\xfe"):
                core.write_bytes(version)
                # Point TMPDIR/TEMP/TMP at an existing user dir and assert _install_mesh_core never writes to it.
                env.run(
                    args,
                    env=env.env(
                        TMPDIR=str(poison_tmp),
                        TEMP=str(poison_tmp),
                        TMP=str(poison_tmp),
                    ),
                )
                self.assertEqual(installed.read_bytes(), version)
                self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o755)
                self.assertIn(system.MESH_CORE, manifest.read_text())
                self.assertEqual(list(poison_tmp.iterdir()), [])
            self.assertNotIn("restart", log.read_text())
            operations = log.read_text()
            self.assertIn("mktemp /usr/local/libexec/dotfiles/.easytier-core.tmp.", operations)
            self.assertIn("tee /usr/local/libexec/dotfiles/.easytier-core.tmp.", operations)
            self.assertIn("chown 0:0 /usr/local/libexec/dotfiles/.easytier-core.tmp.", operations)
            self.assertIn("chmod 0755 /usr/local/libexec/dotfiles/.easytier-core.tmp.", operations)
            self.assertIn("mv -fT /usr/local/libexec/dotfiles/.easytier-core.tmp.", operations)
            for forbidden in ("/proc/", "easytier/current/", "poison-tmpdir"):
                self.assertNotIn(forbidden, operations)
            for line in operations.splitlines():
                if "easytier-core" in line:
                    self.assertNotIn("/tmp/", line)
            before = installed.stat().st_ino
            for fail_kwargs, payload in (
                ({"fail_tee": True}, b"tee-failed-payload"),
                ({"fail_chown": True}, b"chown-failed-payload"),
                ({"fail_chmod": True}, b"chmod-failed-payload"),
            ):
                core.write_bytes(payload)
                _write_sudo_stub(env.stubs, root, log=log, **fail_kwargs)
                self.assertEqual(env.run(args, check=False).returncode, 1)
                self.assertEqual(installed.read_bytes(), b"upgrade\x00\xfe")
                self.assertEqual(installed.stat().st_ino, before)
                self.assertEqual(list(installed.parent.glob(".easytier-core.tmp.*")), [])
            core.write_bytes(b"next")
            count = env.home / "moves"
            count.write_text("0")
            _write_sudo_stub(env.stubs, root, log=log, mv_count=count, fail_mv_n=1)
            self.assertEqual(env.run(args, check=False).returncode, 1)
            self.assertEqual(installed.read_bytes(), b"upgrade\x00\xfe")
            self.assertEqual(installed.stat().st_ino, before)
            self.assertEqual(list(installed.parent.glob(".easytier-core.tmp.*")), [])
            env.run(args)
            self.assertNotEqual(installed.stat().st_ino, before)
            self.assertEqual(installed.read_bytes(), b"next")
            core.unlink()
            self.assertEqual(env.run_json(args)[1]["domains"]["system"]["reason"], "mesh_binary_pending")
            self.assertTrue(installed.exists())
            env.write_cfg({**cfg, "bundles": []})
            links = (unit.parent / "multi-user.target.wants/dotfiles-mesh@linked.service",
                     root / "run/systemd/system/multi-user.target.requires/dotfiles-mesh@linked.service")
            masks = [root / scope / "systemd/system/dotfiles-mesh@masked.service" for scope in ("etc", "run")]
            masks.extend(link.with_name("dotfiles-mesh@masked.service") for link in links)
            for mask in masks:
                mask.parent.mkdir(parents=True, exist_ok=True)
                mask.symlink_to("/dev/null")
            exit_failures = ("stop-failure", "show-failure", "still-active", "still-running",
                             "reset-failure", "still-failed", "live-after-reset")
            for failure in ("list-units-failure", "list-unit-files-failure", *exit_failures,
                            "disable-failure", "runtime-failure", "still-enabled", None):
                for marker in ("stopped", "disabled", "runtime-disabled", "reset"):
                    (env.home / marker).unlink(missing_ok=True)
                for link in links:
                    link.parent.mkdir(parents=True, exist_ok=True)
                    if not link.is_symlink():
                        link.symlink_to(unit)
                log.write_text("")
                if failure:
                    (env.home / failure).touch()
                    self.assertEqual(env.run(args, check=False).returncode, 1)
                    self.assertTrue(unit.exists() and rule.exists() and installed.exists())
                    self.assertIn(system.MESH_TEMPLATE, manifest.read_text())
                    self.assertNotIn("rm -f", log.read_text())
                    if failure in exit_failures:
                        self.assertNotIn("systemctl disable", log.read_text())
                    if failure in ("still-active", "still-running"):
                        self.assertNotIn("reset-failed", log.read_text())
                    if failure in ("reset-failure", "still-failed", "live-after-reset"):
                        self.assertEqual(log.read_text().count("systemctl reset-failed dotfiles-mesh@boot.service"), 1)
                    (env.home / failure).unlink()
                else:
                    env.run(args)
            operations = log.read_text()
            self.assertFalse(any(link.is_symlink() for link in links))
            self.assertTrue(all(mask.readlink() == Path("/dev/null") for mask in masks))
            self.assertNotIn("@masked.service", operations)
            self.assertEqual(operations.count("reset-failed"), 1)
            boot = "dotfiles-mesh@boot.service"
            verify_boot = f"verify show -p ActiveState -p MainPID {boot}"
            reset = operations.index(f"systemctl reset-failed {boot}")
            self.assertLess(operations.index(verify_boot), reset)
            self.assertLess(operations.index(verify_boot, reset), operations.index(f"systemctl disable {boot}"))
            for command in ("list-units", "list-unit-files"):
                filtered = ["--state=enabled", "dotfiles-mesh@*.service"]
                result = system.run_cmd([str(env.stubs / "systemctl"), command, *filtered], env=env.env())
                self.assertEqual(result.returncode, 1)
            for instance, scopes in (("boot", ("",)), ("linked", ("", "--runtime ")),
                                     ("temporary", ("--runtime ",)), ("running", ())):
                name = f"dotfiles-mesh@{instance}.service"
                stop = operations.index(f"systemctl stop {name}")
                verify = operations.index(f"verify show -p ActiveState -p MainPID {name}")
                self.assertLess(stop, verify)
                self.assertLess(verify, operations.index("rm -f"))
                for scope in scopes:
                    disable = operations.index(f"systemctl disable {scope}{name}")
                    self.assertLess(verify, disable)
                    self.assertLess(disable, operations.index("rm -f"))
            self.assertNotIn("disable --now", operations)
            self.assertLess(operations.index(f"rm -f {system.MESH_TEMPLATE}"), operations.index("daemon-reload"))
            self.assertFalse(unit.exists() or rule.exists() or installed.exists())
            self.assertNotIn(system.MESH_CORE, manifest.read_text())

    def test_write_root_file_streams_without_tempfiles_and_cleans_up(self):
        with ReconcileEnv() as env:
            root, log = env.home / "root", env.home / "sudo.log"
            manifest = env.home / "var/lib/dotfiles/managed-system-files"
            installed = root / system.MESH_CORE[1:]
            ro_tmp = env.home / "ro-tmpdir"
            ro_tmp.mkdir()
            ro_tmp.chmod(0o500)
            try:
                ro_env = env.env(TMPDIR=str(ro_tmp), TEMP=str(ro_tmp), TMP=str(ro_tmp))
                ctx = cli._make_context(ro_env, {}, "sync")
                self.assertEqual(ctx.env["TMPDIR"], str(ro_tmp))
                self.assertEqual(ctx.env["TEMP"], str(ro_tmp))
                self.assertEqual(ctx.env["TMP"], str(ro_tmp))
                sudo = str(_write_sudo_stub(env.stubs, root, log=log))

                def forbid_tempfile(*_a, **_kw):
                    raise AssertionError("privileged publication must not create local temp files")

                with (
                    patch.dict(os.environ, {"TMPDIR": str(ro_tmp), "TEMP": str(ro_tmp), "TMP": str(ro_tmp)}),
                    patch.object(tempfile, "mkstemp", side_effect=forbid_tempfile),
                    patch.object(tempfile, "TemporaryFile", side_effect=forbid_tempfile),
                    patch.object(tempfile, "TemporaryDirectory", side_effect=forbid_tempfile),
                ):
                    binary_v1 = b"\x00\xff\xfeelf-mesh-v1\x00"
                    system._install_mesh_core(ctx, sudo, binary_v1)
                    self.assertEqual(installed.read_bytes(), binary_v1)
                    self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o755)
                    ops = log.read_text().splitlines()
                    self.assertEqual(len(ops), 6, ops)
                    self.assertEqual(ops[0], "install -d -o root -g root -m 0755 /usr/local/libexec/dotfiles")
                    self.assertEqual(ops[1], "mktemp /usr/local/libexec/dotfiles/.easytier-core.tmp.XXXXXX")
                    self.assertTrue(ops[2].startswith("tee /usr/local/libexec/dotfiles/.easytier-core.tmp."))
                    stage = ops[2].split()[1]
                    self.assertEqual(ops[3], f"chown 0:0 {stage}")
                    self.assertEqual(ops[4], f"chmod 0755 {stage}")
                    self.assertEqual(ops[5], f"mv -fT {stage} {system.MESH_CORE}")

                    log.write_text("")
                    manifest_v1 = "# Managed by dotfiles\n/usr/local/libexec/dotfiles/easytier-core\n"
                    self.assertTrue(system._publish_manifest(ctx, sudo, str(manifest), manifest_v1))
                    self.assertEqual(manifest.read_text(), manifest_v1)
                    self.assertEqual(stat.S_IMODE(manifest.stat().st_mode), 0o644)
                    m_ops = log.read_text().splitlines()
                    self.assertEqual(len(m_ops), 6, m_ops)
                    self.assertEqual(m_ops[0], f"install -d -o root -g root -m 0755 {manifest.parent}")
                    self.assertEqual(m_ops[1], f"mktemp {manifest.parent}/.managed-system-files.tmp.XXXXXX")
                    m_stage = m_ops[2].split()[1]
                    self.assertEqual(m_ops[2], f"tee {m_stage}")
                    self.assertEqual(m_ops[3], f"chown 0:0 {m_stage}")
                    self.assertEqual(m_ops[4], f"chmod 0644 {m_stage}")
                    self.assertEqual(m_ops[5], f"mv -fT {m_stage} {manifest}")

                    core_ino = installed.stat().st_ino
                    manifest_ino = manifest.stat().st_ino
                    for label, stub_kwargs in (
                        ("tee", {"fail_tee": True}),
                        ("chown", {"fail_chown": True}),
                        ("chmod", {"fail_chmod": True}),
                        ("mv", {"fail_mv_n": 1}),
                    ):
                        with self.subTest(step=label):
                            mv_counter = env.home / f"mv-{label}"
                            mv_counter.write_text("0")
                            extra = {"mv_count": mv_counter} if "fail_mv_n" in stub_kwargs else {}
                            sudo = str(_write_sudo_stub(env.stubs, root, log=log, **stub_kwargs, **extra))
                            log.write_text("")
                            with self.assertRaises(OSError):
                                system._install_mesh_core(ctx, sudo, b"bad-core")
                            self.assertEqual(installed.read_bytes(), binary_v1)
                            self.assertEqual(installed.stat().st_ino, core_ino)
                            self.assertEqual(list(installed.parent.glob(".easytier-core.tmp.*")), [])
                            self.assertIn("rm -f /usr/local/libexec/dotfiles/.easytier-core.tmp.", log.read_text())

                            mv_counter.write_text("0")
                            log.write_text("")
                            self.assertFalse(system._publish_manifest(ctx, sudo, str(manifest), "bad-manifest\n"))
                            self.assertEqual(manifest.read_text(), manifest_v1)
                            self.assertEqual(manifest.stat().st_ino, manifest_ino)
                            self.assertEqual(list(manifest.parent.glob(".managed-system-files.tmp.*")), [])
                            self.assertIn(f"rm -f {manifest.parent}/.managed-system-files.tmp.", log.read_text())
            finally:
                ro_tmp.chmod(0o700)

    def test_fetch_creates_private_state_dir_under_group_umask(self):
        with ReconcileEnv() as env:
            cfg = env.home / ".config/dotfiles/downloads.json"
            cfg.parent.mkdir(parents=True, exist_ok=True)
            cfg.write_text('{"platform": "linux-amd64", "selected": [], "resources": {}}\n', encoding="utf-8")
            fetch_bin = ROOT / "app/runtime/dotfiles-fetch"
            res = subprocess.run(
                ["sh", "-c", f'umask 002 && "{sys.executable}" "{fetch_bin}" status'],
                env=env.env(),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            for rel in (".local/state", ".local/state/dotfiles"):
                mode = stat.S_IMODE((env.home / rel).stat().st_mode)
                self.assertEqual(mode, 0o700, (rel, oct(mode)))
            self.assertEqual(mesh.read_intent(env.home), "auto")
