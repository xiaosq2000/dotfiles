"""Offline release gate, matched runtime fixtures and unpacked distribution checks."""

import grp
import hashlib
import io
import json
import os
import pwd
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from app import package_release, release

VERSION = tomllib.loads((ROOT / 'app/Cargo.toml').read_text())['package']['version']


def stage_test_engine(dest_dir: Path, binary: Path) -> Path:
    """Independent writable test copy with the same permissions as a release."""
    runtime = dest_dir / 'libexec/dotfiles'
    modules = runtime / 'reconcile'
    modules.mkdir(parents=True)
    for directory in (dest_dir, runtime.parent, runtime, modules):
        directory.chmod(0o755)
    engine = dest_dir / 'dotfiles'
    shutil.copyfile(binary, engine)
    engine.chmod(0o755)
    for name, mode in package_release.expected_runtime_members().items():
        target = dest_dir / name
        if target.name == 'RUNTIME_VERSION':
            target.write_text(VERSION + '\n')
        else:
            shutil.copyfile(package_release.RUNTIME / target.relative_to(runtime), target)
        target.chmod(mode)
    return engine


TAG = "v0.3.0"
REF = f"refs/tags/{TAG}"


def publish_assets(directory: Path, fault: str) -> None:
    checksums = []
    for arch, machine in (("amd64", 62), ("arm64", 183)):
        if arch == "arm64" and fault == "missing":
            break
        if fault == "wrong platform":
            machine = 62
        data = b"\x7fELF\x02\x01" + bytes(12) + machine.to_bytes(2, "little")
        path = directory / f"dotfiles-{TAG}-linux-{arch}.tar.gz"
        binary = directory / 'dotfiles'
        binary.write_bytes(data)
        package_release.build_archive(binary, package_release.RUNTIME, TAG[1:], path)
        binary.unlink()
        checksums.append(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}")
    if fault == "checksum":
        checksums.pop()
    (directory / "SHA256SUMS").write_text("\n".join(checksums) + "\n")


class Archive(unittest.TestCase):
    def app_binary(self):
        binary = Path(os.environ.get('DOTFILES_APP_BIN', ROOT / 'app/target/debug/dotfiles'))
        if not binary.is_file() and 'DOTFILES_APP_BIN' not in os.environ:
            self.skipTest('build dotfiles to exercise the unpacked archive')
        self.assertTrue(binary.is_file(), binary)
        return binary.resolve()

    def test_invalid_members(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            publish_assets(root, '')
            original = root / f'dotfiles-{TAG}-linux-amd64.tar.gz'
            damaged = root / 'bad.tar.gz'
            for fault in ('missing', 'extra', 'symlink', 'mode', 'version', 'missing dir', 'dir mode', 'dir type'):
                with self.subTest(fault=fault):
                    with tarfile.open(original) as src, tarfile.open(damaged, 'w:gz') as dst:
                        for member in src:
                            if member.isdir():
                                if member.name == 'libexec/dotfiles/reconcile':
                                    if fault == 'missing dir':
                                        continue
                                    if fault == 'dir mode':
                                        member.mode = 0o775
                                    if fault == 'dir type':
                                        member.type = tarfile.REGTYPE
                                dst.addfile(member)
                                continue
                            data = src.extractfile(member).read()
                            if member.name == 'libexec/dotfiles/RUNTIME_VERSION':
                                if fault == 'missing':
                                    continue
                                if fault == 'symlink':
                                    member.type = tarfile.SYMTYPE
                                    member.linkname = 'machine'
                                    member.size = 0
                                if fault == 'mode':
                                    member.mode = 0o666
                                if fault == 'version':
                                    data = b'0.0.1\n'
                            dst.addfile(member, io.BytesIO(data))
                        if fault == 'extra':
                            dst.addfile(tarfile.TarInfo('unexpected'))
                    with self.assertRaises(ValueError):
                        package_release.verify_archive(damaged, TAG, 'amd64')

    def test_unpacked_release(self):
        binary = self.app_binary()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / 'home'
            home.mkdir()
            env = {'HOME': str(home), 'PATH': '/usr/bin:/bin'}
            archive = root / 'release.tar.gz'
            package_release.build_archive(binary, package_release.RUNTIME, VERSION, archive)
            package_release.verify_archive(archive, f'v{VERSION}')
            install = Path('mise/installs/github-example-dotfiles') / VERSION
            prefix = root / install
            for mask, dest in ((0o002, root / 'upg' / install), (0o022, prefix)):
                with self.subTest(umask=oct(mask)):
                    previous = os.umask(mask)
                    try:
                        dest.mkdir(parents=True)
                        self.assertEqual(dest.stat().st_mode & 0o777, 0o777 & ~mask)
                        with tarfile.open(archive) as tar:
                            names = {Path(name).name for name in tar.getnames()}
                            self.assertFalse(names & {'sync_themes.py', 'themes-upstream.toml'})
                            tar.extractall(dest, filter='data')
                        result = subprocess.run(
                            [dest / 'dotfiles', '__runtime-check'], cwd=root, env=env, text=True, capture_output=True, check=False,
                        )
                    finally:
                        os.umask(previous)
                    if mask == 0o002:
                        user = pwd.getpwuid(os.geteuid())
                        group = grp.getgrgid(dest.stat().st_gid)
                        private = (
                            user.pw_uid != 0 and user.pw_gid == group.gr_gid
                            and user.pw_name == group.gr_name and set(group.gr_mem) <= {user.pw_name}
                        )
                        if not private:
                            self.assertNotEqual(result.returncode, 0, result)
                            continue
                    self.assertEqual(result.returncode, 0, result)

            engine = prefix / 'dotfiles'

            def run(*args):
                return subprocess.run([engine, *args], cwd=root, env=env, text=True, capture_output=True, check=False)

            version = run('--version')
            self.assertEqual(version.returncode, 0, version)
            self.assertEqual(version.stdout.strip(), f'dotfiles {VERSION}')
            plan = run('alma-sandbox', '--dry-run', '--', 'pair', '--help')
            self.assertEqual(plan.returncode, 0, plan)
            self.assertEqual(json.loads(plan.stdout)['command'][-2:], ['pair', '--help'])
            for cmd in ('reconcile', 'fetch', 'jail'):
                result = run(cmd, '--', '--help')
                self.assertEqual(result.returncode, 0, result)

            if mise := shutil.which('mise'):
                self.assertEqual([p for p in prefix.iterdir() if p.is_file() and os.access(p, os.X_OK)], [engine])
                resolved = subprocess.run(
                    [mise, 'exec', f'github:example/dotfiles@{VERSION}', '--', 'which', 'dotfiles'],
                    cwd=root,
                    env={
                        **env, 'HOME': str(root), 'MISE_DATA_DIR': str(root / 'mise'),
                        'MISE_OFFLINE': '1', 'MISE_AUTO_INSTALL': '0',
                    },
                    capture_output=True, text=True, check=True,
                )
                self.assertEqual(resolved.stdout.strip(), str(engine), resolved)

    def test_runtime_faults(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / 'home'
            home.mkdir()
            env = {'HOME': str(home), 'PATH': '/usr/bin:/bin'}
            engine = stage_test_engine(root / 'prefix', self.app_binary())
            runtime = engine.parent / 'libexec/dotfiles'
            subprocess.run([engine, '__runtime-check'], cwd=root, env=env, check=True)
            self.assertFalse((runtime / 'theme').exists())

            def rejected():
                for cmd in ('__runtime-check', 'sync'):
                    with self.subTest(cmd=cmd):
                        result = subprocess.run([engine, cmd], cwd=root, env=env, text=True, capture_output=True, check=False)
                        self.assertNotEqual(result.returncode, 0, result)
                        self.assertIn('runtime', result.stderr)
                        self.assertEqual(list(home.iterdir()), [])

            stamp = runtime / 'RUNTIME_VERSION'
            stamp.write_text('0.0.1\n')
            rejected()
            stamp.unlink()
            rejected()
            valid = root / 'version'
            valid.write_text(VERSION + '\n')
            valid.chmod(0o644)
            stamp.symlink_to(valid)
            rejected()
            stamp.unlink()
            valid.rename(stamp)
            modules = runtime / 'reconcile'
            cli = modules / 'cli.py'
            saved = cli.rename(root / 'cli.py')
            rejected()
            saved.rename(cli)
            for mode in (0o664, 0o666):
                with self.subTest(mode=oct(mode)):
                    cli.chmod(mode)
                    rejected()
            cli.chmod(0o644)
            handoff = modules / 'handoff.py'
            saved = handoff.rename(root / 'handoff.py')
            handoff.symlink_to(saved)
            rejected()
            saved.replace(handoff)
            for directory in (modules, runtime):
                directory.chmod(0o777)
                rejected()
                directory.chmod(0o755)


class Gate(unittest.TestCase):
    def exercise(self, fault="", existing=""):
        self.pushes = []

        def fake(*args):
            nonlocal existing
            match args:
                case ("git", "rev-parse", "HEAD"):
                    return "candidate"
                case ("git", "status", "--porcelain"):
                    return "M local" if fault == "dirty" else ""
                case ("git", "ls-tree", "-r", "--name-only", commit):
                    return "app/Cargo.toml" if commit == "candidate" else "prev/Cargo.toml"
                case ("git", "show", "base:prev/Cargo.toml"):
                    return 'package.version = "0.2.1"'
                case ("git", "show", "candidate:app/Cargo.toml"):
                    return 'package.version = "0.3.0"'
                case ("git", "show", "candidate:.chezmoidata/mise.toml"):
                    return '[mise.dotfiles]\ntool = "github:example/repo"\nversion_prefix = "v"'
                case ("git", "remote", "get-url", *_):
                    return "git@github.com:example/repo.git"
                case ("git", "ls-remote", "--refs", "origin", "refs/heads/main", ref):
                    self.assertEqual(ref, REF)
                    base = "moved" if fault == "main moved" and existing else "base"
                    return f"{base} refs/heads/main" + (f"\n{existing} {REF}" if existing else "")
                case ("git", "merge-base", "--is-ancestor", "base", "candidate") | ("cargo", "check", "--locked", *_):
                    return ""
                case ("git", "push", "--no-follow-tags", "origin", refspec):
                    self.pushes.append(refspec)
                    existing = "other" if fault == "tag moved" else "candidate"
                    return ""
                case ("gh", "api", "--paginate", "--slurp", "repos/example/repo/releases?per_page=100"):
                    if not existing and fault != "orphan":
                        return "[[]]"
                    names = ["SHA256SUMS", *(f"dotfiles-{TAG}-linux-{arch}.tar.gz" for arch in ("amd64", "arm64"))]
                    return json.dumps([[{
                        "name": f"dotfiles {TAG}", "tag_name": TAG,
                        "target_commitish": "old" if fault == "stale" else "candidate",
                        "draft": fault == "orphan", "prerelease": False,
                        "assets": [{"name": n, "state": "uploaded"} for n in names if fault != "incomplete" or n != "SHA256SUMS"],
                    }]])
                case ("gh", "release", "download", tag, "-R", "example/repo", "--dir", tmp, *_):
                    self.assertEqual(tag, TAG)
                    publish_assets(Path(tmp), fault)
                    return ""
                case _:
                    self.fail(args)

        with patch.object(release, "run", fake):
            release.publish()

    def test_publish_and_resume(self):
        self.exercise()
        self.assertEqual(self.pushes, [f"candidate:{REF}", "candidate:refs/heads/main"])
        self.exercise(existing="candidate")
        self.assertEqual(self.pushes, ["candidate:refs/heads/main"])

    def test_release_identity_and_readiness(self):
        workflow = (Path(__file__).resolve().parents[1] / ".github/workflows/release.yml").read_text()
        self.assertIn('--verify-tag --target "$GITHUB_SHA"', workflow)
        for fault in ("stale", "orphan", "incomplete"):
            with self.subTest(fault=fault), self.assertRaises(ValueError):
                self.exercise(fault, existing="" if fault == "orphan" else "candidate")
            self.assertEqual(self.pushes, [])

    def test_failure_never_advances_main(self):
        for fault in ("dirty", "taken", "main moved", "tag moved", "missing", "checksum", "wrong platform"):
            with self.subTest(fault=fault):
                with self.assertRaises((ValueError, FileNotFoundError)):
                    self.exercise(fault, existing="other" if fault == "taken" else "")
                self.assertEqual(self.pushes, [] if fault in ("dirty", "taken") else [f"candidate:{REF}"])


if __name__ == "__main__":
    unittest.main()
