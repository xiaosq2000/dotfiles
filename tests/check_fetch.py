#!/usr/bin/env python3
"""Exercise dotfiles-fetch in a disposable home.

By default every download in .chezmoidata/downloads.toml is replaced by a small
local fixture shaped like its upstream, and GitHub's release API is served from
files, so the run needs no network and takes seconds. It covers installing,
an offline sync, updating, a catalog change, deselecting, a failed download,
an unsupported platform and the terminfo copies.

--live installs the real catalog from the real upstreams instead and checks
that the commands run and the fonts parse. It downloads a few gigabytes.
--keep leaves the sandbox in place for inspection.
"""

import argparse
import hashlib
import http.server
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import zipfile
from pathlib import Path
from typing import cast

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]
FETCH = ROOT / "app/runtime/dotfiles-fetch"


class FixtureServer(http.server.ThreadingHTTPServer):
    objects: dict[str, Path]
    requests: list[str]


class Releases(http.server.BaseHTTPRequestHandler):
    """Redirect release assets to opaque object URLs, and serve commit archives directly."""

    def do_GET(self):
        server = cast(FixtureServer, self.server)
        server.requests.append(self.path)
        if self.path.startswith("/download/"):
            name = hashlib.sha256(self.path.encode()).hexdigest()
            self.send_response(302)
            self.send_header("Location", f"/objects/{name}?signature=fixture")
            self.end_headers()
            return
        path = server.objects.get(self.path.split("?")[0])
        if path is None or not path.is_file():
            self.send_error(404)
            return
        data = path.read_bytes()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, format, *args):
        pass


class Sandbox:
    def __init__(self, base, live):
        self.base = base
        self.fetch_bin = FETCH
        self.home = base / "home"
        self.home.mkdir()
        self.stubs = base / "stubs"
        self.stubs.mkdir()
        self.env = dict(
            os.environ,
            HOME=str(self.home),
            XDG_STATE_HOME=str(self.home / ".local/state"),
            XDG_CONFIG_HOME=str(self.home / ".config"),
            XDG_DATA_HOME=str(self.home / ".local/share"),
            XDG_CACHE_HOME=str(self.home / ".cache"),
            GITHUB_TOKEN=os.environ.get("GITHUB_TOKEN", "fixture"),
        )
        self.server = None
        if not live:
            self.env["DOTFILES_FETCH_GITHUB_API"] = (base / "api").as_uri()
            # Record cache refreshes instead of running them.
            for program in ["fc-cache", "update-desktop-database"]:
                stub = self.stubs / program
                stub.write_text(f'#!/bin/sh\necho {program} >> "$HOME/refreshes"\n')
                stub.chmod(0o755)
            self.env["PATH"] = f"{self.stubs}{os.pathsep}{os.environ['PATH']}"
            self.env["NO_PROXY"] = self.env["no_proxy"] = "127.0.0.1"
            server = FixtureServer(("127.0.0.1", 0), Releases)
            server.objects, server.requests = {}, []
            threading.Thread(target=server.serve_forever, daemon=True).start()
            self.server = server
            self.base_url = f"http://127.0.0.1:{server.server_address[1]}"
            self.env["DOTFILES_FETCH_GITHUB_CODELOAD"] = f"{self.base_url}/codeload"

    def fetch(self, *arguments, manifest=None, check=True):
        if manifest is not None:
            path = self.home / ".config/dotfiles/downloads.json"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(manifest, indent=2))
        result = subprocess.run([sys.executable, str(self.fetch_bin), *arguments], env=self.env,
                                text=True, capture_output=True, timeout=3600, check=False)
        print(result.stdout + result.stderr, end="", flush=True)
        if check and result.returncode:
            raise AssertionError(f"dotfiles-fetch {' '.join(arguments)} exited {result.returncode}")
        return result

    def refreshes(self):
        path = self.home / "refreshes"
        calls = path.read_text().split() if path.exists() else []
        path.unlink(missing_ok=True)
        return calls

    def lock(self):
        return json.loads((self.home / ".local/state/dotfiles/downloads.lock.json").read_text())["resources"]


# --------------------------------------------------------------------------
# Fixtures


def script(text):
    return f"#!/bin/sh\necho {text}\n".encode()


def tar(path, files, compression):
    with tarfile.open(path, "w:xz" if compression == "xz" else "w:gz") as archive:
        for name, content in files.items():
            member = tarfile.TarInfo(name)
            member.size = len(content)
            member.mode = 0o755 if content.startswith(b"#!") else 0o644
            archive.addfile(member, io.BytesIO(content))


def zip_(path, files):
    with zipfile.ZipFile(path, "w") as archive:
        for name, content in files.items():
            archive.writestr(name, content)


# Archive paths mapped to whether the catalog should install each file.
FONT_ARCHIVES = {
    "allo": {
        "Allo-1.2.5/fonts/otf/Allo-Regular.otf": True,
        "Allo-1.2.5/fonts/variable/AlloVariable.ttf": True,
        "Allo-1.2.5/fonts/webfonts/AlloVariable.woff2": False,
    },
    "newsreader": {
        "Newsreader-master/fonts/static/ttf/Newsreader72pt-Regular.ttf": True,
        "Newsreader-master/fonts/variable/ttf/Newsreader[opsz,wght].ttf": False,
    },
}


def payload(identifier, spec, version, directory):
    """Write a small fixture in the upstream format, including extensionless branch archives."""
    directory.mkdir(parents=True, exist_ok=True)
    pattern = spec.get("asset")
    if isinstance(pattern, dict):
        pattern = pattern["linux-amd64"]
    path = directory / (Path(pattern).name.replace("*", version) if pattern else f"{identifier}-{version}")
    if identifier == "kitty":
        tar(path, {"bin/kitty": script(f"kitty {version}"), "bin/kitten": script(f"kitten {version}"),
                   "lib/kitty/terminfo/x/xterm-kitty": f"terminfo {version}".encode(),
                   "share/icons/hicolor/256x256/apps/kitty.png": b"icon"}, "xz")
    elif identifier == "easytier":
        zip_(path, {f"easytier-linux-x86_64/{name}": script(f"{name} {version}")
                    for name in ("easytier-core", "easytier-cli")})
    elif identifier == "alma-server":
        tar(
            path,
            {f"alma-server-{version}-linux-x64/bin/alma-server": script(f"alma-server {version}")},
            "gz",
        )
    elif path.suffix == ".ttf":
        path.write_bytes(f"{identifier} {version}".encode())
    elif identifier in FONT_ARCHIVES:
        zip_(path, {name: f"{identifier} {version}".encode() for name in FONT_ARCHIVES[identifier]})
    else:
        zip_(path, {"Family/otf/Fixture.otf": f"{identifier} {version}".encode(),
                    "Family/ttf/Fixture.ttf": f"{identifier} {version}".encode(),
                    "Family/README.md": b"not a font", "Family/woff2/Fixture.woff2": b"web"})
    return path


def publish(box, identifier, spec, version):
    """Publish a local API response and serve only the exact asset or commit it identifies."""
    base = box.base
    spec = dict(spec)
    path = payload(identifier, spec, version, base / "assets" / identifier / version)
    if "url" in spec:
        archive, branch = spec["url"].removeprefix("https://codeload.github.com/").split("/refs/heads/")
        repo, _ = archive.rsplit("/", 1)
        sha = version * 40
        commit = base / "api/repos" / repo / "commits" / branch
        commit.parent.mkdir(parents=True, exist_ok=True)
        commit.write_text(json.dumps({"sha": sha, "commit": {"committer": {"date": "2026-01-15T12:00:00Z"}}}))
        box.server.objects[f"/codeload/{archive}/{sha}"] = path
        return spec
    tag = f"v{version}"
    release = base / "api/repos" / spec["github"] / "releases/latest"
    release.parent.mkdir(parents=True, exist_ok=True)
    raw_bytes = path.read_bytes()
    digest = hashlib.sha256(raw_bytes).hexdigest()
    route = f"/download/{path.relative_to(base).as_posix()}"
    box.server.objects[f"/objects/{hashlib.sha256(route.encode()).hexdigest()}"] = path
    if "sha256" in spec:
        spec["sha256"] = digest
    data = json.dumps({
        "tag_name": tag,
        "published_at": "2026-01-15T12:00:00Z",
        "html_url": f"https://github.com/{spec['github']}/releases/tag/{tag}",
        "assets": [{
            "name": path.name,
            "browser_download_url": box.base_url + route,
            "digest": f"sha256:{digest}",
            "size": len(raw_bytes),
        }],
    })
    release.write_text(data)
    tagged = release.parent / "tags" / tag
    tagged.parent.mkdir(parents=True, exist_ok=True)
    tagged.write_text(data)
    return spec


# --------------------------------------------------------------------------
# Checks


def fixtures(box, catalog):
    home = box.home
    store, fonts = home / ".local/opt/dotfiles", home / ".local/share/fonts/dotfiles"
    resources = {i: publish(box, i, dict(s, tag="v1") if "tag" in s else s, "1")
                 for i, s in catalog.items()}
    # Standard proxy env inheritance: NO_PROXY=127.0.0.1 bypasses HTTP_PROXY for
    # the local fixture server while keeping proxy handling standard.
    box.env["NO_PROXY"] = box.env["no_proxy"] = "127.0.0.1"
    for key in ("HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"):
        box.env[key] = "http://127.0.0.1:1"
    everything = {"platform": "linux-amd64", "resources": resources}

    # Installations made some other way, which must never be touched.
    manual = {
        home / ".local/bin/kitty": "manual kitty\n",
        home / ".local/bin/pi": "manual pi\n",
        home / ".local/bin/agy": "manual agy\n",
        home / ".pi/agent/settings.json": '{"theme":"custom"}\n',
        home / ".pi/agent/sessions/fixture.jsonl": "local session\n",
        home / ".local/share/fonts/fira/Fira.otf": "manual font\n",
        home / ".local/share/applications/kitty.desktop": "manual launcher\n",
        home / ".terminfo/x/xterm-kitty": "terminfo written by kitten ssh\n",
    }
    for path, content in manual.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)

    # What an interrupted run leaves behind is cleared by the next one.
    for leftover in [store / ".scratch-interrupted/download-x", fonts / ".fira.new/Fixture.otf"]:
        leftover.parent.mkdir(parents=True)
        leftover.write_text("partial")

    # A failed download installs the rest and exits 1 for a retry.
    fira_route = "/codeload/mozilla/Fira/zip/" + "1" * 40
    first_archive = box.server.objects.pop(fira_route)
    assert box.fetch("sync", manifest=everything, check=False).returncode == 1
    box.server.objects[fira_route] = first_archive
    assert "fira" not in box.lock() and "kitty" in box.lock()
    assert not (store / ".scratch-interrupted").exists() and not (fonts / ".fira.new").exists()

    box.fetch("sync", manifest=everything)
    lock = box.lock()
    assert set(lock) == set(catalog), set(catalog) ^ set(lock)
    # Existing unpinned locks retain their source fingerprints after this change.
    for identifier, spec in resources.items():
        if "tag" not in spec:
            legacy = hashlib.sha256(json.dumps([spec.get(k) for k in ("github", "asset", "file", "url")],
                                               sort_keys=True).encode()).hexdigest()
            assert lock[identifier]["source"] == legacy, identifier
    for command in ["kitty", "kitten"]:
        output = subprocess.run([str(store / "bin" / command)], capture_output=True, text=True, check=True).stdout
        assert output == f"{command} 1\n", (command, output)
    alma_payload_bin = store / "alma-server/current/bin/alma-server"
    assert subprocess.run([str(alma_payload_bin)], capture_output=True, text=True, check=True).stdout == "alma-server 1\n"
    assert not (store / "bin/alma-server").exists(), "raw alma-server must not be exposed on PATH"
    assert "tag" not in resources["easytier"]
    for name in ("easytier-core", "easytier-cli"):
        exe = store / "easytier/current" / name
        assert subprocess.check_output([exe], text=True) == f"{name} 1\n"
        assert not (store / "bin" / name).exists()
    # Every installed payload directory carries a .dotfiles-artifact.json descriptor.
    for art_id in ("kitty", "alma-server", "easytier"):
        art_path = store / art_id / "current/.dotfiles-artifact.json"
        assert art_path.is_file(), art_path
        art = json.loads(art_path.read_text(encoding="utf-8"))
        assert art["id"] == art_id and art["version"] == lock[art_id]["version"], art
        assert art["archive_sha256"] == lock[art_id]["sha256"] and art["spec_sha256"] == lock[art_id]["spec"], art
        assert art["installed_at"].endswith("Z"), art
    # Removing a verified private payload binary while keeping `current/` triggers missing-files repair.
    alma_payload_bin.unlink()
    assert "missing files" in box.fetch("status").stdout
    box.fetch("sync")
    assert alma_payload_bin.is_file() and os.access(alma_payload_bin, os.X_OK)
    assert subprocess.run([str(alma_payload_bin)], capture_output=True, text=True, check=True).stdout == "alma-server 1\n"
    for identifier, spec in catalog.items():
        if "fonts" in spec:
            installed = sorted(p.name for p in (fonts / identifier).iterdir())
            if identifier in FONT_ARCHIVES:
                assert installed == sorted(Path(p).name for p, keep in FONT_ARCHIVES[identifier].items() if keep), identifier
            else:
                assert len(installed) == 1 and installed[0].endswith((".otf", ".ttf")), (identifier, installed)
            assert lock[identifier]["font_files"] == {p.name: p.stat().st_size for p in (fonts / identifier).iterdir()}
        else:
            assert "font_files" not in lock[identifier]
    assert (home / ".terminfo/78/xterm-kitty").read_text() == "terminfo 1"
    assert "fc-cache" in box.refreshes()

    # Offline, a sync of what is installed needs nothing, and only puts back
    # a terminfo copy that was deleted.
    shutil.move(box.base / "api", box.base / "api-offline")
    shutil.move(box.base / "assets", box.base / "assets-offline")
    (home / ".terminfo/78/xterm-kitty").unlink()
    box.fetch("sync")
    assert box.refreshes() == []
    assert (home / ".terminfo/78/xterm-kitty").read_text() == "terminfo 1"
    box.fetch("status")

    # A catalog change reinstalls from the locked download, still offline for
    # the API: a release asset is immutable, so the lock is enough.
    shutil.move(box.base / "assets-offline", box.base / "assets")
    changed = dict(everything, resources=dict(resources, **{"maple-mono": dict(resources["maple-mono"], fonts=["*"])}))
    box.fetch("sync", manifest=changed)
    assert (fonts / "maple-mono/Fixture.ttf").exists() and (fonts / "maple-mono/README.md").exists()
    shutil.move(box.base / "api-offline", box.base / "api")
    box.fetch("sync", manifest=everything)

    # Update moves kitty to a new release and keeps one previous version. The
    # terminfo copy follows it into 78, which it wrote, but not into x, which
    # kitten ssh wrote before it.
    for version in ["2", "3"]:
        resources["kitty"] = publish(box, "kitty", catalog["kitty"], version)
        # Scoped outdated probe checks only requested ID(s) and surfaces size/published_at/release_url/kind.
        scoped = json.loads(box.fetch("outdated", "--json", "kitty").stdout)
        assert scoped["checked"] == 1 and len(scoped["items"]) == 1, scoped
        k_item = scoped["items"][0]
        assert k_item["id"] == "kitty" and k_item["status"] == "outdated", k_item
        assert k_item["kind"] == "app", k_item
        assert isinstance(k_item.get("size"), int) and k_item["size"] > 0, k_item
        assert k_item.get("published_at") == "2026-01-15T12:00:00Z", k_item
        assert k_item.get("release_url", "").endswith(f"/releases/tag/v{version}"), k_item
        assert "kitty" in box.fetch("outdated", "kitty").stdout
        assert box.fetch("outdated", "no-such-download", check=False).returncode == 1
        box.fetch("update", "kitty", manifest=everything)
        assert subprocess.run([str(store / "bin/kitty")], capture_output=True, text=True, check=True).stdout == f"kitty {version}\n"
    assert sorted(p.name for p in (store / "kitty").iterdir()) == ["current", "v2", "v3"]
    assert (home / ".terminfo/78/xterm-kitty").read_text() == "terminfo 3"

    # Scoped `update <id>` MUST NOT touch unrelated obsolete lock entries or unrelated missing resources.
    lock_file = home / ".local/state/dotfiles/downloads.lock.json"
    raw_lock = json.loads(lock_file.read_text(encoding="utf-8"))
    raw_lock["resources"]["obsolete-app"] = {"version": "v0", "source": "s", "spec": "p", "url": "file:///none", "sha256": "0" * 64}
    # A retired plugin lock owns only the staging directory, not the user's plugin or backups.
    legacy = store / "extra-meta/v1/extra-meta.xpi"
    installed_xpi = home / ".zotero/zotero/profile/extensions/extra-meta@dotfiles.local.xpi"
    backup = home / ".local/state/dotfiles/zotero-plugins/original.xpi"
    for path in (legacy, installed_xpi, backup):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"keep")
    raw_lock["resources"]["extra-meta"] = {"version": "v1", "bin": []}
    raw_lock["resources"].pop("libertinus", None)
    lock_file.write_text(json.dumps(raw_lock), encoding="utf-8")
    shutil.rmtree(fonts / "libertinus", ignore_errors=True)
    resources["kitty"] = publish(box, "kitty", catalog["kitty"], "4")
    box.fetch("update", "kitty", manifest=everything)
    assert subprocess.run([str(store / "bin/kitty")], capture_output=True, text=True, check=True).stdout == "kitty 4\n"
    after_scoped = box.lock()
    assert "obsolete-app" in after_scoped, "scoped update must never prune unrelated obsolete entries"
    assert "libertinus" not in after_scoped and not (fonts / "libertinus").exists(), "scoped update must never install unrelated missing entries"
    # Restore via full `sync` (which DOES prune obsolete-app and reinstall libertinus).
    box.fetch("sync", manifest=everything)
    restored = box.lock()
    assert "extra-meta" not in restored and not legacy.exists()
    assert installed_xpi.read_bytes() == backup.read_bytes() == b"keep"
    assert "obsolete-app" not in restored and "libertinus" in restored and (fonts / "libertinus").is_dir()

    # A stale pre-migration manifest must never prune the other locked entries.
    for invalid in ({"url": first_archive.as_uri()}, {"github": "owner/repo", "file": "font.ttf"},
                    dict(resources["kitty"], write={"extra": "text"}),
                    {"github": "owner/repo", "asset": "*.xpi", "extract": False, "filename": "old.xpi"}):
        result = box.fetch("sync", manifest=dict(everything, resources={"old": invalid}), check=False)
        assert result.returncode == 1 and "refresh the manifest" in result.stderr
        assert box.lock() == restored and (store / "bin/kitty").exists()

    # A branch repair uses the locked URL and digest, without losing the full commit.
    (fonts / "fira/Fixture.otf").unlink()
    original = first_archive.read_bytes()
    first_archive.write_bytes(b"tampered")
    assert "expected" in box.fetch("sync", manifest=everything, check=False).stderr
    assert box.lock()["fira"] == restored["fira"]
    first_archive.write_bytes(original)
    box.fetch("sync")
    assert box.lock()["fira"] == restored["fira"] and (fonts / "fira/Fixture.otf").exists()

    # Catalog pins win over the latest release, including explicit update.
    pinned_ids = ("alma-server", "maple-mono")
    v1_specs = {i: publish(box, i, dict(catalog[i], tag="v1"), "1") for i in pinned_ids}
    pinned_v1 = dict(everything, resources=dict(resources, **v1_specs))
    box.fetch("sync", manifest=pinned_v1)
    v2_specs = {i: publish(box, i, dict(catalog[i], tag="v2"), "2") for i in pinned_ids}
    newer = box.fetch("outdated", manifest=pinned_v1).stdout
    assert "catalog pin: v1" in newer
    box.fetch("update", *pinned_ids)
    assert all(box.lock()[i]["version"] == "v1" for i in pinned_ids)
    alma_payload_bin.unlink()
    box.fetch("sync")
    assert alma_payload_bin.is_file() and box.lock()["alma-server"]["version"] == "v1"

    # Changing a catalog pin upgrades on sync. Restoring it rolls back.
    for tag, specs in (("v2", v2_specs), ("v1", v1_specs)):
        pinned = dict(everything, resources=dict(resources, **specs))
        assert "catalog changed" in box.fetch("status", manifest=pinned).stdout
        box.fetch("sync")
        assert all(box.lock()[i]["version"] == tag for i in pinned_ids)
        assert (store / "alma-server/v1").exists() and (store / "alma-server/v2").exists()

    # A nonexistent pin fails without moving or deleting the installed version.
    missing = dict(everything, resources=dict(resources, **{"alma-server": dict(v1_specs["alma-server"], tag="v404")}))
    assert box.fetch("sync", manifest=missing, check=False).returncode == 1
    assert box.lock()["alma-server"]["version"] == "v1" and alma_payload_bin.is_file()

    # A tag endpoint that answers with another release is refused.
    tagged = box.base / "api/repos" / resources["alma-server"]["github"] / "releases/tags/v404"
    tagged.write_text((tagged.parent / "v2").read_text())
    assert "requested tag" in box.fetch("sync", check=False).stderr
    assert box.lock()["alma-server"]["version"] == "v1"

    # Empty font directories are treated as missing files and reinstalled.
    for font_file in (fonts / "fira").iterdir():
        font_file.unlink()
    assert "missing files" in box.fetch("status", manifest=pinned_v1).stdout
    box.fetch("sync")
    assert any((fonts / "fira").iterdir())

    # Interrupted swap recovery: scoped `update kitty` MUST NOT touch an unrelated
    # interrupted swap (`alma-server/.v1.old`); full `sync` restores it.
    shutil.move(store / "alma-server/v1", store / "alma-server/.v1.old")
    assert not (store / "alma-server/v1").exists()
    box.fetch("update", "kitty")
    assert (store / "alma-server/.v1.old").is_dir() and not (store / "alma-server/v1").exists(), (
        "scoped update must not recover or delete unrelated interrupted swaps"
    )
    box.fetch("sync")
    assert (store / "alma-server/v1").is_dir() and not (store / "alma-server/.v1.old").exists()

    # Symlinked .downloads.flock MUST be refused without truncating the symlink target (even on `outdated`).
    sentinel = home / "flock-sentinel.txt"
    sentinel.write_text("KEEP-ME\n", encoding="utf-8")
    flock_path = home / ".local/state/dotfiles/.downloads.flock"
    flock_path.unlink(missing_ok=True)
    flock_path.symlink_to(sentinel)
    bad_lock = box.fetch("outdated", "--json", check=False)
    assert bad_lock.returncode == 1
    assert sentinel.read_text(encoding="utf-8") == "KEEP-ME\n", "outdated truncated symlink target!"
    flock_path.unlink()

    # Deselecting removes everything a download installed, and nothing else.
    core = dict(everything, resources={"alma-server": resources["alma-server"]})
    box.fetch("sync", manifest=core)
    assert sorted(p.name for p in store.iterdir() if not p.name.startswith(".")) == ["alma-server", "bin"]
    assert not any((store / "bin").iterdir())
    assert not fonts.exists() or not any(fonts.iterdir())
    assert not (home / ".terminfo/78/xterm-kitty").exists()
    for path, content in manual.items():
        assert path.read_text() == content, path
    assert "fc-cache" in box.refreshes()

    # An entry with no download for this platform is skipped, not an error.
    assert "no download for darwin-arm64" in box.fetch(
        "sync", manifest=dict(core, platform="darwin-arm64", resources={"kitty": resources["kitty"]})
    ).stderr
    assert not (store / "kitty").exists() and not (store / "alma-server").exists()

    # A release asset whose bytes differ from its published digest is refused.
    tampered = publish(box, "kitty", catalog["kitty"], "4")
    (box.base / "assets/kitty/4/kitty-4-x86_64.txz").write_bytes(b"tampered")
    assert box.fetch("sync", manifest=dict(core, resources={"kitty": tampered}), check=False).returncode == 1

    # A committed catalog sha256 mismatch is refused even when the GitHub API digest matches.
    wrong_pin = dict(v2_specs["alma-server"], sha256="0" * 64)
    result = box.fetch("sync", manifest=dict(core, resources={"alma-server": wrong_pin}), check=False)
    assert result.returncode == 1 and "expected catalog" in result.stderr

    # A pinned release with no catalog or API digest fails closed.
    no_digest_spec = {k: v for k, v in v2_specs["maple-mono"].items() if k != "sha256"}
    tag_file = box.base / "api/repos" / no_digest_spec["github"] / "releases/tags/v2"
    tag_payload = json.loads(tag_file.read_text())
    tag_payload["assets"][0].pop("digest", None)
    tag_file.write_text(json.dumps(tag_payload))
    result = box.fetch("sync", manifest=dict(core, resources={"maple-mono": no_digest_spec}), check=False)
    assert result.returncode == 1 and "no digest to verify" in result.stderr

    # Unsafe version names from a release API are refused before touching the store.
    for bad_version in ("..", "current", ".hidden"):
        evil = publish(box, "kitty", catalog["kitty"], "9")
        rel_path = box.base / "api/repos" / evil["github"] / "releases/latest"
        rel_data = json.loads(rel_path.read_text())
        rel_data["tag_name"] = bad_version
        rel_path.write_text(json.dumps(rel_data))
        result = box.fetch("sync", manifest=dict(core, resources={"kitty": evil}), check=False)
        assert result.returncode == 1 and "unsafe version name" in result.stderr, bad_version

    # Post-fetch reconcile hook fires AFTER releasing `.downloads.flock`, passes
    # `--tool <changed_id>` for each changed resource, and is suppressed by
    # DOTFILES_SYNC_MANAGED=1, DOTFILES_RECONCILE_ACTIVE=1, and DOTFILES_UPGRADE_BATCH=1.
    hook_log = home / "reconcile-hook.log"
    runtime = box.base / "runtime"
    runtime.mkdir()
    (runtime / "reconcile").symlink_to(FETCH.parent / "reconcile", target_is_directory=True)
    box.fetch_bin = runtime / FETCH.name
    shutil.copy2(FETCH, box.fetch_bin)
    hook_bin = runtime / "dotfiles-reconcile"
    hook_bin.write_text(
        "#!/usr/bin/env python3\n"
        "import fcntl, os, sys\n"
        f"flock_file = {str(flock_path)!r}\n"
        f"log_file = {str(hook_log)!r}\n"
        "fd = os.open(flock_file, os.O_RDWR | os.O_CREAT, 0o600)\n"
        "try:\n"
        "    try:\n"
        "        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)\n"
        "    except BlockingIOError:\n"
        "        with open(log_file, 'a', encoding='utf-8') as fh:\n"
        "            fh.write('LOCK_HELD\\n')\n"
        "        sys.exit(1)\n"
        "    fcntl.flock(fd, fcntl.LOCK_UN)\n"
        "finally:\n"
        "    os.close(fd)\n"
        "with open(log_file, 'a', encoding='utf-8') as fh:\n"
        "    fh.write(' '.join(sys.argv[1:]) + '\\n')\n",
        encoding="utf-8",
    )
    hook_bin.chmod(0o755)
    hook_v1 = publish(box, "kitty", catalog["kitty"], "10")
    box.fetch("sync", manifest=dict(core, resources={"kitty": hook_v1}))
    assert hook_log.read_text(encoding="utf-8").splitlines() == ["--trigger fetch --tool kitty --quiet"], (
        hook_log.read_text(encoding="utf-8")
    )
    hook_log.write_text("", encoding="utf-8")
    # Multi-change sync (remove kitty, install alma-server) passes --tool for each changed ID.
    hook_alma = publish(box, "alma-server", catalog["alma-server"], "10")
    box.fetch("sync", manifest=dict(core, resources={"alma-server": hook_alma}))
    assert hook_log.read_text(encoding="utf-8").splitlines() == [
        "--trigger fetch --tool kitty --tool alma-server --quiet"
    ], hook_log.read_text(encoding="utf-8")
    hook_log.write_text("", encoding="utf-8")
    # No-op sync does not trigger hook.
    box.fetch("sync")
    assert hook_log.read_text(encoding="utf-8") == ""
    # Malformed lock IDs (e.g., comma-injected "other,alma-server" or leading-dash "-evil")
    # must NEVER widen hook scope or be passed to dotfiles-reconcile --tool.
    raw_hook_lock = json.loads(lock_file.read_text(encoding="utf-8"))
    raw_hook_lock["resources"]["other,alma-server"] = {"version": "v0", "bin": []}
    lock_file.write_text(json.dumps(raw_hook_lock), encoding="utf-8")
    box.fetch("sync")
    assert "other,alma-server" not in box.lock()
    assert hook_log.read_text(encoding="utf-8") == "", (
        f"malformed comma lock ID must not invoke reconcile hook: {hook_log.read_text(encoding='utf-8')!r}"
    )
    raw_hook_lock = json.loads(lock_file.read_text(encoding="utf-8"))
    raw_hook_lock["resources"]["-evil"] = {"version": "v0", "bin": []}
    lock_file.write_text(json.dumps(raw_hook_lock), encoding="utf-8")
    hook_v2 = publish(box, "kitty", catalog["kitty"], "11")
    box.fetch("sync", manifest=dict(core, resources={"alma-server": hook_alma, "kitty": hook_v2}))
    assert "-evil" not in box.lock()
    assert hook_log.read_text(encoding="utf-8").splitlines() == ["--trigger fetch --tool kitty --quiet"], (
        hook_log.read_text(encoding="utf-8")
    )
    hook_log.write_text("", encoding="utf-8")
    # Suppressed when DOTFILES_SYNC_MANAGED=1, DOTFILES_RECONCILE_ACTIVE=1, or DOTFILES_UPGRADE_BATCH=1.
    for guard_var in ("DOTFILES_SYNC_MANAGED", "DOTFILES_RECONCILE_ACTIVE", "DOTFILES_UPGRADE_BATCH"):
        saved = box.env.get(guard_var)
        box.env[guard_var] = "1"
        try:
            box.fetch("sync", manifest=dict(core, resources={"kitty": publish(box, "kitty", catalog["kitty"], f"12-{guard_var}")}))
            assert hook_log.read_text(encoding="utf-8") == "", guard_var
        finally:
            if saved is None:
                box.env.pop(guard_var, None)
            else:
                box.env[guard_var] = saved
    box.fetch_bin = FETCH

    # Branch archives follow commits, not HTTP validators. Skip the body even
    # for legacy locks with a moving URL and a SHA-256 display version.
    branch_manifest = dict(everything, resources={"fira": resources["fira"]})
    box.server.requests.clear()
    box.fetch("sync", manifest=branch_manifest)
    assert box.server.requests == [fira_route]
    locked = box.lock()["fira"]
    assert locked["version"] == "1111111" and locked["commit"] == "1" * 40
    assert locked["url"].endswith(fira_route)
    assert not {"etag", "last_modified", "final_url"}.intersection(locked)
    legacy = dict(locked, url=resources["fira"]["url"], version="sha256-legacy", etag="stale")
    lock_file.write_text(json.dumps({"resources": {"fira": legacy}}))
    box.server.requests.clear()
    box.refreshes()
    assert "1 up to date" in box.fetch("update").stdout
    assert json.loads(box.fetch("outdated", "--json").stdout)["items"] == []
    assert not box.server.requests and not box.refreshes() and box.lock()["fira"] == legacy
    legacy.pop("commit")
    lock_file.write_text(json.dumps({"resources": {"fira": legacy}}))
    assert json.loads(box.fetch("outdated", "--json").stdout)["items"][0]["status"] == "untracked"
    lock_file.write_text(json.dumps({"resources": {"fira": locked}}))

    # Never fall back to downloading the moving branch when the API fails.
    (box.base / "api/repos/mozilla/Fira/commits/master").write_text('{"sha":"invalid"}')
    bad_commit = box.fetch("outdated", "--json", check=False)
    assert bad_commit.returncode == 1 and json.loads(bad_commit.stdout)["failed"] == 1
    assert not box.server.requests and box.lock()["fira"] == locked

    publish(box, "fira", catalog["fira"], "2")
    changed = json.loads(box.fetch("outdated", "--json").stdout)
    assert changed["checked"] == 1 and not changed["failed"] and not box.server.requests
    item, = changed["items"]
    assert item["current"] == "1111111" and item["latest"] == "2222222" and item["status"] == "outdated"
    assert item["release_url"].endswith("/compare/1111111...2222222")
    assert item["published_at"] == "2026-01-15T12:00:00Z" and item["kind"] == "font"
    (fonts / "fira/Stale.otf").write_text("stale")

    # Progress FD emits structured checking/downloading events without polluting stdout/stderr.
    r_fd, w_fd = os.pipe()
    progress_env = {**box.env, "DOTFILES_FETCH_PROGRESS_FD": str(w_fd)}
    proc = subprocess.Popen(
        [sys.executable, str(FETCH), "update"],
        env=progress_env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        pass_fds=(w_fd,),
    )
    os.close(w_fd)
    events = []
    with os.fdopen(r_fd, "r", encoding="utf-8") as stream:
        for line in stream:
            if line.strip():
                events.append(json.loads(line)["message"])
    up_out, up_err = proc.communicate(timeout=60)
    assert proc.returncode == 0, up_err
    assert any("checking" in msg for msg in events), events
    assert any("downloading" in msg for msg in events), events
    assert "updated fira 1111111 -> 2222222" in up_out, up_out
    assert "\x1b[" not in up_err, up_err
    assert box.lock()["fira"]["version"] == "2222222" and box.lock()["fira"]["commit"] == "2" * 40
    assert box.server.requests == ["/codeload/mozilla/Fira/zip/" + "2" * 40]
    assert not (fonts / "fira/Stale.otf").exists()

    check_font_inventory(box, catalog["fira"])
    check_apt_replacement_extra_paths(box)
    check_mise_replacements_standalone_fetch(box)


def check_mise_replacements_standalone_fetch(box):
    """P0-2 & P0-3: standalone fetch enforces mise_replacements and rejects fetch-store APT probe symlinks."""
    home = box.home
    store = home / ".local/opt/dotfiles"
    lock_file = home / ".local/state/dotfiles/downloads.lock.json"

    # P0-2: Migrated download listed in `mise_replacements` is kept while no live mise replacement exists.
    (store / "agy/current").mkdir(parents=True, exist_ok=True)
    (store / "bin").mkdir(parents=True, exist_ok=True)
    old_agy = store / "agy/current/agy"
    old_agy.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    old_agy.chmod(0o755)
    old_agy_link = store / "bin/agy"
    old_agy_link.unlink(missing_ok=True)
    old_agy_link.symlink_to("../agy/current/agy")

    raw_lock = json.loads(lock_file.read_text(encoding="utf-8"))
    raw_lock["resources"]["agy"] = {"version": "1.0", "bin": ["agy"]}
    lock_file.write_text(json.dumps(raw_lock, indent=2), encoding="utf-8")

    mise_stub = box.stubs / "mise"
    mise_stub.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
    mise_stub.chmod(0o755)
    manifest = {
        "platform": "linux-amd64",
        "resources": {},
        "system_replacements": {},
        "mise_replacements": {"agy": "agy"},
    }
    assert "waiting for mise replacement" in box.fetch("status", manifest=manifest).stdout
    box.fetch("sync", manifest=manifest)
    assert old_agy.is_file() and old_agy_link.is_symlink() and "agy" in box.lock()

    # Stale shim without passing `mise which` still keeps Fetch payload.
    shims = home / ".local/share/mise/shims"
    shims.mkdir(parents=True, exist_ok=True)
    (shims / "agy").write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    (shims / "agy").chmod(0o755)
    box.fetch("sync", manifest=manifest)
    assert old_agy.is_file() and old_agy_link.is_symlink() and "agy" in box.lock()

    # Live independent mise replacement lets standalone fetch retire the old Fetch copy cleanly.
    real_agy = home / ".local/share/mise/installs/agy/1.0/bin/agy"
    real_agy.parent.mkdir(parents=True, exist_ok=True)
    real_agy.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    real_agy.chmod(0o755)
    mise_stub.write_text(
        f'#!/bin/sh\nif [ "$1" = "which" ] && [ "$2" = "agy" ]; then echo "{real_agy}"; exit 0; fi\nexit 1\n',
        encoding="utf-8",
    )
    box.fetch("sync", manifest=manifest)
    assert not (store / "agy").exists() and not old_agy_link.is_symlink() and "agy" not in box.lock()
    mise_stub.unlink(missing_ok=True)

    # P0-3: APT probe symlink resolving back into ~/.local/opt/dotfiles MUST NOT retire Fetch payload.
    (store / "zotero/current").mkdir(parents=True, exist_ok=True)
    old_zot = store / "zotero/current/zotero"
    old_zot.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    old_zot.chmod(0o755)
    old_zot_link = store / "bin/zotero"
    old_zot_link.unlink(missing_ok=True)
    old_zot_link.symlink_to("../zotero/current/zotero")
    raw_lock = json.loads(lock_file.read_text(encoding="utf-8"))
    raw_lock["resources"]["zotero"] = {"version": "7.0", "bin": ["zotero"]}
    lock_file.write_text(json.dumps(raw_lock, indent=2), encoding="utf-8")
    loop_probe = home / "apt-zotero-loop/zotero"
    loop_probe.parent.mkdir(parents=True, exist_ok=True)
    loop_probe.unlink(missing_ok=True)
    loop_probe.symlink_to(old_zot)
    dpkg_stub = box.stubs / "dpkg-query"
    dpkg_stub.write_text("#!/bin/sh\necho installed\n", encoding="utf-8")
    dpkg_stub.chmod(0o755)
    loop_manifest = {
        "platform": "linux-amd64",
        "resources": {},
        "system_replacements": {"zotero": {"package": "zotero", "path": str(loop_probe)}},
    }
    box.fetch("sync", manifest=loop_manifest)
    assert old_zot.is_file() and old_zot_link.is_symlink() and "zotero" in box.lock()
    dpkg_stub.unlink(missing_ok=True)


def check_apt_replacement_extra_paths(box):
    """Verify standalone fetch retains replaced payload until dpkg + path + extra_paths all pass."""
    home = box.home
    store = home / ".local/opt/dotfiles"
    lock_file = home / ".local/state/dotfiles/downloads.lock.json"
    (store / "zotero/current").mkdir(parents=True, exist_ok=True)
    (store / "bin").mkdir(parents=True, exist_ok=True)
    old_bin = store / "zotero/current/zotero"
    old_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    old_bin.chmod(0o755)
    old_link = store / "bin/zotero"
    old_link.unlink(missing_ok=True)
    old_link.symlink_to("../zotero/current/zotero")

    raw_lock = json.loads(lock_file.read_text(encoding="utf-8"))
    raw_lock["resources"]["zotero"] = {"version": "7.0", "bin": ["zotero"]}
    lock_file.write_text(json.dumps(raw_lock, indent=2), encoding="utf-8")

    rep_bin = home / "apt-zotero/bin/zotero"
    rep_desktop = home / "apt-zotero/applications/zotero.desktop"
    rep_bin.parent.mkdir(parents=True, exist_ok=True)
    rep_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    rep_bin.chmod(0o755)
    dpkg_stub = box.stubs / "dpkg-query"
    dpkg_stub.write_text("#!/bin/sh\necho installed\n", encoding="utf-8")
    dpkg_stub.chmod(0o755)

    manifest = {
        "platform": "linux-amd64",
        "resources": {},
        "system_replacements": {
            "zotero": {
                "package": "zotero",
                "path": str(rep_bin),
                "extra_paths": [str(rep_desktop)],
            }
        },
    }
    # Missing extra_paths (zotero.desktop) keeps Fetch payload usable even when dpkg + binary exist.
    assert "waiting for system package" in box.fetch("status", manifest=manifest).stdout
    box.fetch("sync", manifest=manifest)
    assert old_bin.is_file() and old_link.is_symlink() and "zotero" in box.lock()

    # Once zotero.desktop exists, sync retires the Fetch payload cleanly.
    rep_desktop.parent.mkdir(parents=True, exist_ok=True)
    rep_desktop.write_text("[Desktop Entry]\nExec=/usr/bin/zotero\n", encoding="utf-8")
    box.fetch("sync", manifest=manifest)
    assert not (store / "zotero").exists() and not old_link.is_symlink() and "zotero" not in box.lock()
    dpkg_stub.unlink(missing_ok=True)


def check_font_inventory(box, spec):
    """Exercise the real Fetch and Reconcile paths with a two-weight family."""
    spec = publish(box, "fira", spec, "3")
    route = "/codeload/mozilla/Fira/zip/" + "3" * 40
    archive = box.server.objects[route]
    zip_(archive, {"Fira/otf/Regular.otf": b"regular", "Fira/otf/Bold.otf": b"bold",
                   "Fira/ttf/Regular.ttf": b"other format"})
    manifest = {"platform": "linux-amd64", "resources": {"fira": spec}}
    box.fetch("update", "fira", manifest=manifest)
    expected = box.lock()["fira"]
    assert expected["font_files"] == {"Regular.otf": 7, "Bold.otf": 4}
    family = box.home / ".local/share/fonts/dotfiles/fira"
    regular, bold = family / "Regular.otf", family / "Bold.otf"
    (box.home / ".config/dotfiles/reconcile.json").write_text(json.dumps({
        "schema_version": 3, "target": "test", "kind": "host", "host": "test", "profile": "", "bundles": [],
        "selection": {"downloads": ["fira"]}, "digests": {"downloads": "unchanged"},
    }))

    def reconcile(*args):
        cmd = [sys.executable, str(FETCH.with_name("dotfiles-reconcile")),
               "--trigger", "sync", "--domain", "toolchain", "--json", *args]
        result = subprocess.run(cmd, env=box.env, capture_output=True, text=True, check=True)
        return json.loads(result.stdout)["actions"]

    assert reconcile() == ["dotfiles-fetch sync"]
    assert reconcile() == []
    # Upgrade a pre-inventory lock offline without adopting symlinks or arbitrary files.
    box.refreshes()
    box.server.requests.clear()
    lock_file = box.home / ".local/state/dotfiles/downloads.lock.json"
    legacy = dict(expected)
    legacy.pop("font_files")
    lock_file.write_text(json.dumps({"resources": {"fira": legacy}}))
    (family / "notes.txt").write_text("not a font")
    (family / "link.otf").symlink_to(regular)
    box.fetch("status")
    assert reconcile("--dry-run") == ["dotfiles-fetch sync"]
    assert reconcile("--no-externals") == [] and box.lock()["fira"] == legacy
    assert reconcile() == ["dotfiles-fetch sync"] and box.lock()["fira"] == expected
    assert reconcile() == [] and not box.server.requests and not box.refreshes()

    # One remaining weight must not mask loss, even if the manifest digest matches.
    bold.unlink()
    assert "missing files" in box.fetch("status").stdout
    assert reconcile("--dry-run") == ["dotfiles-fetch sync"]
    assert reconcile("--no-externals") == [] and not bold.exists()
    assert not box.server.requests
    original = archive.read_bytes()
    archive.write_bytes(b"tampered")
    assert "expected" in box.fetch("update", "fira", check=False).stderr
    assert regular.read_bytes() == b"regular" and box.lock()["fira"] == expected
    archive.write_bytes(original)
    publish(box, "fira", spec, "4")  # Sync must repair commit 3, not follow the branch.
    box.server.requests.clear()
    assert reconcile() == ["dotfiles-fetch sync"] and bold.read_bytes() == b"bold"
    assert box.server.requests == [route] and box.lock()["fira"] == expected
    assert "fc-cache" in box.refreshes() and reconcile() == []

    bold.write_bytes(b"b")
    assert "missing files" in box.fetch("status").stdout
    assert reconcile() == ["dotfiles-fetch sync"] and bold.read_bytes() == b"bold"
    outside = box.home / "manual.otf"
    outside.write_bytes(b"keep")
    bold.unlink()
    bold.symlink_to(outside)
    assert reconcile() == ["dotfiles-fetch sync"]
    assert not bold.is_symlink() and bold.read_bytes() == b"bold" and outside.read_bytes() == b"keep"


def live(box, catalog):
    store, fonts = box.home / ".local/opt/dotfiles", box.home / ".local/share/fonts/dotfiles"
    box.fetch("sync", manifest={"platform": "linux-amd64", "resources": catalog})
    box.fetch("status")
    for command in ["kitty", "kitten"]:
        result = subprocess.run([str(store / "bin" / command), "--version"], env=box.env,
                                capture_output=True, text=True, check=True)
        print(result.stdout.strip())
    for identifier, spec in catalog.items():
        if "fonts" in spec:
            files = list((fonts / identifier).iterdir())
            assert files, identifier
            if shutil.which("fc-scan"):
                for font in files:
                    subprocess.run(["fc-scan", "--format", "%{family}\n", str(font)], env=box.env,
                                   stdout=subprocess.DEVNULL, check=True)
    if shutil.which("fc-match"):
        family = tomllib.loads((ROOT / ".chezmoidata/downloads.toml").read_text())["typography"]["terminalFamily"]
        match = subprocess.check_output(["fc-match", "-f", "%{family}\n%{file}\n", family], env=box.env, text=True).splitlines()
        assert match[0] == family and match[1].startswith(str(fonts)), match
    if shutil.which("zsh"):
        subprocess.run(["zsh", "-fc", "zmodload zsh/terminfo; (( ${+terminfo[cuu1]} ))"],
                       env=dict(box.env, TERM="xterm-kitty"), check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--live", action="store_true")
    parser.add_argument("--keep", action="store_true")
    arguments = parser.parse_args()
    catalog = tomllib.loads((ROOT / ".chezmoidata/downloads.toml").read_text())["downloads"]
    base = Path(tempfile.mkdtemp(prefix="dotfiles-fetch-"))
    print(f"sandbox: {base}", flush=True)
    try:
        (live if arguments.live else fixtures)(Sandbox(base, arguments.live), catalog)
    except BaseException:
        print(f"failed; sandbox kept at {base}", flush=True)
        raise
    if not arguments.keep:
        shutil.rmtree(base)
    print("dotfiles-fetch checks passed")


if __name__ == "__main__":
    main()
