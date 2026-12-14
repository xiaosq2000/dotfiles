"""Publish a reviewed release commit. No working tree, branch or version edits."""

import argparse
import hashlib
import json
import re
import subprocess
import tarfile
import tempfile
import time
import tomllib
from pathlib import Path

MAIN = "refs/heads/main"


def run(*args: str) -> str:
    return subprocess.check_output(args, text=True).strip()


def git(*args: str) -> str:
    return run("git", *args)


def version_at(commit: str) -> str:
    # The previous release may predate the source directory rename.
    paths = git("ls-tree", "-r", "--name-only", commit).splitlines()
    (manifest,) = (p for p in paths if p.count("/") == 1 and p.endswith("/Cargo.toml"))
    return tomllib.loads(git("show", f"{commit}:{manifest}"))["package"]["version"]


def version_pair(version: str) -> tuple[int, int]:
    if not re.fullmatch(r"0\.(0|[1-9]\d*)\.(0|[1-9]\d*)", version):
        raise ValueError(f"not a stable 0.x.y version: {version}")
    _, minor, patch = version.split(".")
    return int(minor), int(patch)


def remote_refs(tag_ref: str) -> tuple[str, str | None]:
    lines = git("ls-remote", "--refs", "origin", MAIN, tag_ref).splitlines()
    refs = {ref: sha for sha, ref in (line.split() for line in lines)}
    if MAIN not in refs:
        raise ValueError("origin/main is missing")
    return refs[MAIN], refs.get(tag_ref)


def verify_archives(directory: Path, tag: str) -> None:
    checksums = []
    for arch, machine in (("amd64", 62), ("arm64", 183)):
        path = directory / f"dotfiles-{tag}-linux-{arch}.tar.gz"
        with path.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        checksums.append(f"{digest}  {path.name}")
        with tarfile.open(path, "r:gz") as archive:
            (member,) = archive.getmembers()
            if member.name != "dotfiles" or not member.isfile() or not member.mode & 0o111:
                raise ValueError(f"invalid executable in {path.name}")
            binary = archive.extractfile(member)
            if binary is None:
                raise ValueError(f"missing executable in {path.name}")
            header = binary.read(20)
            # ELF64 little endian; e_machine identifies the target without running it.
            if header[:6] != b"\x7fELF\x02\x01" or header[18:20] != machine.to_bytes(2, "little"):
                raise ValueError(f"wrong architecture in {path.name}")
    if sorted((directory / "SHA256SUMS").read_text().splitlines()) != sorted(checksums):
        raise ValueError("published checksums do not match both Linux archives")


def release_for_tag(repo: str, tag: str) -> dict | None:
    # Include drafts; an existing release can outlive its original Git tag.
    pages = json.loads(run("gh", "api", "--paginate", "--slurp", f"repos/{repo}/releases?per_page=100"))
    matches = [r for page in pages for r in page if r["tag_name"] == tag]
    if len(matches) > 1:
        raise ValueError(f"multiple releases for {tag}")
    return matches[0] if matches else None


def verify_release(repo: str, tag: str, head: str) -> None:
    deadline = time.monotonic() + 30 * 60
    expected = {"SHA256SUMS", *(f"dotfiles-{tag}-linux-{arch}.tar.gz" for arch in ("amd64", "arm64"))}
    while True:
        release = release_for_tag(repo, tag)
        if release:
            if release["target_commitish"] != head or release["name"] != f"dotfiles {tag}" or release["prerelease"]:
                raise ValueError(f"{tag} does not identify the reviewed release commit {head}")
            if not release["draft"]:
                uploaded = {a["name"] for a in release["assets"] if a["state"] == "uploaded"}
                if not expected <= uploaded:
                    raise ValueError(f"{tag} published without all three assets")
                break
        if time.monotonic() >= deadline:
            raise ValueError(f"{tag} not published; check Actions and retry this commit")
        time.sleep(15)
    with tempfile.TemporaryDirectory(prefix="dotfiles-release-") as tmp:
        run("gh", "release", "download", tag, "-R", repo, "--dir", tmp,
            "--pattern", "SHA256SUMS", "--pattern", f"dotfiles-{tag}-linux-*.tar.gz")
        verify_archives(Path(tmp), tag)


def publish() -> None:
    head = git("rev-parse", "HEAD")
    if git("status", "--porcelain"):
        raise ValueError("release requires a clean checkout")
    version = version_at(head)
    tag = f"v{version}"
    tag_ref = f"refs/tags/{tag}"
    spec = tomllib.loads(git("show", f"{head}:.chezmoidata/mise.toml"))["mise"]["dotfiles"]
    repo = spec["tool"].removeprefix("github:")
    if spec.get("version_prefix") != "v" or "version" in spec:
        raise ValueError("mise must install the Cargo version with the v tag prefix")
    for flags in ((), ("--push",)):
        url = git("remote", "get-url", *flags, "--all", "origin").removesuffix(".git")
        if url not in (f"git@github.com:{repo}", f"https://github.com/{repo}", f"ssh://git@github.com/{repo}"):
            raise ValueError("origin must match the dotfiles GitHub repository")
    base, existing = remote_refs(tag_ref)
    git("merge-base", "--is-ancestor", base, head)
    minor, patch = version_pair(version_at(base))
    if version_pair(version) not in ((minor + 1, 0), (minor, patch + 1)):
        raise ValueError("prepare a minor or patch release relative to origin/main")
    if existing is not None and existing != head:
        raise ValueError(f"{tag} already points elsewhere")
    run("cargo", "check", "--locked", "--manifest-path", "app/Cargo.toml")
    if existing is None:
        if release_for_tag(repo, tag) is not None:
            raise ValueError(f"{tag} release exists without its tag; refusing to reuse it")
        git("push", "--no-follow-tags", "origin", f"{head}:{tag_ref}")
    print(f"Waiting for dotfiles {tag} at {head} ...", flush=True)
    verify_release(repo, tag, head)
    if remote_refs(tag_ref) != (base, head):
        raise ValueError("origin/main or release tag changed; not deploying")
    git("push", "--no-follow-tags", "origin", f"{head}:{MAIN}")
    print(f"Verified and deployed dotfiles {tag}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--publish", action="store_true", required=True, help="publish HEAD and advance origin/main")
    parser.parse_args()
    try:
        publish()
    except (OSError, ValueError, subprocess.CalledProcessError, tarfile.TarError) as exc:
        raise SystemExit(f"release stopped: {exc}") from exc
