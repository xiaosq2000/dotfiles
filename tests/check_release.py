"""Exercise the entire release gate without invoking Git, Cargo or GitHub."""

import hashlib
import io
import json
import sys
import tarfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from app import release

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
        with tarfile.open(path, "w:gz") as archive:
            info = tarfile.TarInfo("dotfiles")
            info.size = len(data)
            info.mode = 0o755
            archive.addfile(info, io.BytesIO(data))
        checksums.append(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}")
    if fault == "checksum":
        checksums.pop()
    (directory / "SHA256SUMS").write_text("\n".join(checksums) + "\n")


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
