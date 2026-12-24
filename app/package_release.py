"""Build and verify the matched Linux engine and runtime distribution."""

import argparse
import gzip
import io
import re
import tarfile
from pathlib import Path

RUNTIME = Path(__file__).resolve().parent / "runtime"
PREFIX = "libexec/dotfiles/"
DIRECTORIES = ("libexec", "libexec/dotfiles", "libexec/dotfiles/reconcile")
ENTRYPOINTS = (
    "dotfiles-reconcile",
    "dotfiles-fetch",
    "agent-jail",
    "alma-server-sandbox",
    "theme",
    "machine",
)
MACHINES = {"amd64": 62, "arm64": 183}


def expected_runtime_members(runtime_dir: Path = RUNTIME) -> dict[str, int]:
    """Return archive paths and exact file modes, excluding the engine."""
    modules = sorted(runtime_dir.glob("reconcile/*.py"))
    if not modules:
        raise ValueError("missing reconcile modules")
    return {
        PREFIX + "RUNTIME_VERSION": 0o644,
        **{PREFIX + name: 0o755 for name in ENTRYPOINTS},
        **{PREFIX + "reconcile/" + path.name: 0o644 for path in modules},
    }


def build_archive(binary: Path, runtime_dir: Path, version: str, output: Path) -> None:
    members = {"dotfiles": 0o755, **expected_runtime_members(runtime_dir)}
    with (
        output.open("wb") as raw,
        gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed,
        tarfile.open(fileobj=compressed, mode="w") as tar,
    ):
        for name in DIRECTORIES:
            info = tarfile.TarInfo(name)
            info.type = tarfile.DIRTYPE
            info.mode = 0o755
            info.size = 0
            tar.addfile(info)
        for name, mode in members.items():
            info = tarfile.TarInfo(name)  # zero owner, group and timestamp
            info.mode = mode
            if name == PREFIX + "RUNTIME_VERSION":
                data = (version + "\n").encode()
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
            else:
                path = (
                    binary
                    if name == "dotfiles"
                    else runtime_dir / name.removeprefix(PREFIX)
                )
                if path.is_symlink() or not path.is_file():
                    raise ValueError(f"invalid package input: {path}")
                info.size = path.stat().st_size
                with path.open("rb") as stream:
                    tar.addfile(info, stream)


def verify_archive(path: Path, tag: str, arch: str | None = None) -> None:
    if not re.fullmatch(r"v\d+\.\d+\.\d+", tag):
        raise ValueError(f"invalid release tag: {tag}")
    if arch is None and (
        match := re.search(r"-linux-(amd64|arm64)\.tar\.gz$", path.name)
    ):
        arch = match[1]
    expected = {**dict.fromkeys(DIRECTORIES, 0o755), "dotfiles": 0o755, **expected_runtime_members()}
    with tarfile.open(path, "r:gz") as tar:
        for member in tar:
            valid_type = (
                member.isdir() and member.size == 0
                if member.name in DIRECTORIES
                else member.isfile()
            )
            if not valid_type or expected.pop(member.name, None) != member.mode:
                raise ValueError(
                    f"unexpected, duplicate or invalid member: {member.name}"
                )
            if member.name not in ("dotfiles", PREFIX + "RUNTIME_VERSION"):
                continue
            stream = tar.extractfile(member)
            if stream is None:
                raise ValueError(f"missing {member.name}")
            if member.name == "dotfiles":
                header = stream.read(20)
                machine = int.from_bytes(header[18:20], "little")
                if (
                    len(header) != 20
                    or header[:6] != b"\x7fELF\x02\x01"
                    or machine not in MACHINES.values()
                    or (arch and machine != MACHINES.get(arch))
                ):
                    raise ValueError(f"wrong architecture in {path.name}")
            elif stream.read(len(tag) + 1) != (tag.removeprefix("v") + "\n").encode():
                raise ValueError(f"runtime version mismatch in {path.name}")
    if expected:
        raise ValueError(f"missing archive members: {', '.join(expected)}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--build", action="store_true")
    mode.add_argument("--verify", type=Path)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--runtime-dir", type=Path)
    parser.add_argument("--version")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--tag")
    parser.add_argument("--arch", choices=MACHINES)
    args = parser.parse_args()
    try:
        if args.build:
            if not all((args.binary, args.runtime_dir, args.version, args.output)):
                parser.error(
                    "--build requires --binary, --runtime-dir, --version and --output"
                )
            build_archive(args.binary, args.runtime_dir, args.version, args.output)
        else:
            if not args.tag:
                parser.error("--verify requires --tag")
            verify_archive(args.verify, args.tag, args.arch)
    except (OSError, ValueError, tarfile.TarError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
