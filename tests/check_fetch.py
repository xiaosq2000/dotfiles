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
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parents[1]
FETCH = ROOT / "dot_local/libexec/dotfiles/executable_dotfiles-fetch"


class Releases(http.server.BaseHTTPRequestHandler):
    """Serves release assets the way GitHub does: /download/<path> redirects
    to an object URL whose name has nothing to do with the asset's. Also serves
    /smart/ endpoints with HEAD, ETag/304, versioned redirects, and /codeload/
    branch archives for smart-skip regression tests."""

    def _serve_smart(self, head_only):
        routes = self.server.smart
        if self.path in routes:
            spec = routes[self.path]
            if "redirect" in spec:
                self.send_response(302)
                self.send_header("Location", spec["redirect"])
                self.end_headers()
                return
            etag = spec.get("etag")
            if etag and self.headers.get("If-None-Match") == etag:
                self.send_response(304)
                self.send_header("ETag", etag)
                self.end_headers()
                return
            data = spec["path"].read_bytes()
            if not head_only:
                self.server.get_counts[self.path] = self.server.get_counts.get(self.path, 0) + 1
            self.send_response(200)
            if etag:
                self.send_header("ETag", etag)
            if spec.get("last_modified"):
                self.send_header("Last-Modified", spec["last_modified"])
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            if not head_only:
                self.wfile.write(data)
            return
        self.send_error(404)

    def do_HEAD(self):
        if self.path.startswith(("/smart/", "/codeload/")):
            self._serve_smart(head_only=True)
            return
        self.send_error(405)

    def do_GET(self):
        if self.path.startswith(("/smart/", "/codeload/")):
            self._serve_smart(head_only=False)
            return
        root = self.server.root
        if self.path.startswith("/download/"):
            name = hashlib.sha256(self.path.encode()).hexdigest()
            self.server.objects[name] = root / self.path[len("/download/"):]
            self.send_response(302)
            self.send_header("Location", f"/objects/{name}?signature=fixture")
            self.end_headers()
            return
        path = self.server.objects.get(self.path.split("?")[0][len("/objects/"):])
        if path is None or not path.is_file():
            self.send_error(404)
            return
        data = path.read_bytes()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *arguments):
        pass


class Sandbox:
    def __init__(self, base, live):
        self.base = base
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
            self.env["DOTFILES_FETCH_GITHUB_RAW"] = (base / "raw").as_uri()
            # Record cache refreshes instead of running them.
            for program in ["fc-cache", "update-desktop-database"]:
                stub = self.stubs / program
                stub.write_text(f'#!/bin/sh\necho {program} >> "$HOME/refreshes"\n')
                stub.chmod(0o755)
            self.env["PATH"] = f"{self.stubs}{os.pathsep}{os.environ['PATH']}"
            self.env["NO_PROXY"] = self.env["no_proxy"] = "127.0.0.1"
            server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Releases)
            server.root, server.objects, server.smart, server.get_counts = base, {}, {}, {}
            threading.Thread(target=server.serve_forever, daemon=True).start()
            self.server = server
            self.base_url = f"http://127.0.0.1:{server.server_address[1]}"
            self.releases = f"{self.base_url}/download"
            self.env["DOTFILES_FETCH_GITHUB_CODELOAD"] = f"{self.base_url}/codeload"

    def fetch(self, *arguments, manifest=None, check=True):
        if manifest is not None:
            path = self.home / ".config/dotfiles/downloads.json"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(manifest, indent=2))
        result = subprocess.run([sys.executable, str(FETCH), *arguments], env=self.env,
                                text=True, capture_output=True, timeout=3600)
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
    with tarfile.open(path, f"w:{compression}") as archive:
        for name, content in files.items():
            member = tarfile.TarInfo(name)
            member.size = len(content)
            member.mode = 0o755 if content.startswith(b"#!") else 0o644
            archive.addfile(member, io.BytesIO(content))


def zip_(path, files):
    with zipfile.ZipFile(path, "w") as archive:
        for name, content in files.items():
            archive.writestr(name, content)


# Font archives whose layout the catalog's globs depend on. The first member of
# each is the only one the catalog installs; the rest are upstream's other
# formats, which must stay out.
FONT_ARCHIVES = {
    "inter": ["extras/otf/Inter-Regular.otf", "extras/ttf/Inter-Regular.ttf", "InterVariable.ttf"],
    "newsreader": ["Newsreader-master/fonts/static/ttf/Newsreader72pt-Regular.ttf",
                   "Newsreader-master/fonts/variable/ttf/Newsreader[opsz,wght].ttf"],
}


def payload(identifier, spec, version, directory):
    """Write a download shaped like identifier's upstream, named the way the
    catalog's asset pattern expects, and return its path. A URL download gets
    no extension at all, as Zotero's redirect does, so the format has to come
    from the bytes."""
    directory.mkdir(parents=True, exist_ok=True)
    pattern = spec.get("asset") or spec.get("file")
    if isinstance(pattern, dict):
        pattern = pattern["linux-amd64"]
    path = directory / (Path(pattern).name.replace("*", version) if pattern else f"{identifier}-{version}")
    if identifier == "kitty":
        tar(path, {"bin/kitty": script(f"kitty {version}"), "bin/kitten": script(f"kitten {version}"),
                   "lib/kitty/terminfo/x/xterm-kitty": f"terminfo {version}".encode(),
                   "share/icons/hicolor/256x256/apps/kitty.png": b"icon"}, "xz")
    elif identifier == "zotero":
        tar(path, {"Zotero_linux-x86_64/zotero": script(f"zotero {version}"),
                   "Zotero_linux-x86_64/icons/icon128.png": b"icon"}, "xz")
    elif identifier == "alma-server":
        tar(
            path,
            {f"alma-server-{version}-linux-x64/bin/alma-server": script(f"alma-server {version}")},
            "gz",
        )
    elif spec.get("extract") is False:
        zip_(path, {"manifest.json": json.dumps({"version": version}).encode()})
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
    """Serve version of identifier where its spec will look for it. Returns
    the spec to put in the manifest: a URL download points at the fixture, and
    a GitHub one is unchanged, since the fixture API answers for it."""
    base = box.base
    spec = dict(spec)
    path = payload(identifier, spec, version, base / "assets" / identifier / version)
    if "github" not in spec:
        spec["url"] = path.as_uri()
        return spec
    tag = f"v{version}"
    release = base / "api/repos" / spec["github"] / "releases/latest"
    release.parent.mkdir(parents=True, exist_ok=True)
    assets = []
    if "file" in spec:
        raw = base / "raw" / spec["github"] / tag / spec["file"]
        raw.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(path, raw)
    else:
        raw_bytes = path.read_bytes()
        digest = hashlib.sha256(raw_bytes).hexdigest()
        url = f"{box.releases}/{path.relative_to(base).as_posix()}"
        assets.append({
            "name": path.name,
            "browser_download_url": url,
            "digest": f"sha256:{digest}",
            "size": len(raw_bytes),
        })
        if "sha256" in spec:
            spec["sha256"] = digest
    data = json.dumps({
        "tag_name": tag,
        "published_at": "2026-01-15T12:00:00Z",
        "html_url": f"https://github.com/{spec['github']}/releases/tag/{tag}",
        "assets": assets,
    })
    release.write_text(data)
    tagged = release.parent / "tags" / tag
    tagged.parent.mkdir(parents=True, exist_ok=True)
    tagged.write_text(data)
    return spec


# --------------------------------------------------------------------------
# Checks


def fixtures(box, catalog):
    # Offline-only legacy specs exercise migration from real Fetch layouts and
    # the direct URL / raw GitHub file handlers without requesting them live.
    catalog.update({
        "zotero": {"strip": 1, "bin": ["zotero"],
                   "write": {"distribution/policies.json": '{"policies":{"DisableAppUpdate":true}}'}},
        "tex-gyre-pagella": {"fonts": ["*.otf"]},
        "inter": {"github": "rsms/inter", "asset": "Inter-*.zip", "fonts": ["extras/otf/*.otf"]},
        "noto-color-emoji": {"github": "googlefonts/noto-emoji", "file": "2D/fonts/NotoColorEmoji.ttf", "fonts": ["*.ttf"]},
    })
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
        home / ".local/bin/rtk": "manual rtk\n",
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
    broken = dict(everything, resources=dict(resources, fira=dict(resources["fira"], url=(box.base / "missing.zip").as_uri())))
    assert box.fetch("sync", manifest=broken, check=False).returncode == 1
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
    for command in ["kitty", "kitten", "zotero"]:
        output = subprocess.run([str(store / "bin" / command)], capture_output=True, text=True, check=True).stdout
        assert output == f"{command} 1\n", (command, output)
    alma_payload_bin = store / "alma-server/current/bin/alma-server"
    assert subprocess.run([str(alma_payload_bin)], capture_output=True, text=True, check=True).stdout == "alma-server 1\n"
    assert not (store / "bin/alma-server").exists(), "raw alma-server must not be exposed on PATH"
    # Every installed payload directory carries a .dotfiles-artifact.json descriptor.
    for art_id in ("kitty", "zotero", "alma-server", "better-bibtex"):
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
    assert json.loads((store / "zotero/current/distribution/policies.json").read_text()) == {"policies": {"DisableAppUpdate": True}}
    # XPI is a zip package, but Zotero needs the archive itself (plus .dotfiles-artifact.json).
    for xpi_id, spec in catalog.items():
        if spec.get("extract") is False and spec.get("filename", "").endswith(".xpi"):
            filename = spec["filename"]
            plugin = store / xpi_id / "current" / filename
            with zipfile.ZipFile(plugin) as package:
                assert json.loads(package.read("manifest.json"))["version"] == "1"
            assert sorted(path.name for path in plugin.parent.iterdir()) == [".dotfiles-artifact.json", filename]
    plugin = store / "better-bibtex/current/better-bibtex.xpi"
    for identifier, spec in catalog.items():
        if "fonts" in spec:
            installed = sorted(p.name for p in (fonts / identifier).iterdir())
            assert len(installed) == 1 and installed[0].endswith((".otf", ".ttf")), (identifier, installed)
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
    # A corrupted raw package is detected and restored from the locked asset.
    plugin.write_bytes(b"damaged")
    assert "missing files" in box.fetch("status").stdout
    box.fetch("sync")
    with zipfile.ZipFile(plugin) as package:
        assert json.loads(package.read("manifest.json"))["version"] == "1"
    changed = dict(everything, resources=dict(resources, **{"maple-mono": dict(resources["maple-mono"], fonts=["*"])}))
    box.fetch("sync", manifest=changed)
    assert (fonts / "maple-mono/Fixture.ttf").exists() and (fonts / "maple-mono/README.md").exists()
    shutil.move(box.base / "api-offline", box.base / "api")
    box.fetch("sync", manifest=everything)

    # The slide typefaces install their static files and nothing else.
    for identifier, members in FONT_ARCHIVES.items():
        assert sorted(p.name for p in (fonts / identifier).iterdir()) == [Path(members[0]).name], identifier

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
        assert subprocess.run([str(store / "bin/kitty")], capture_output=True, text=True).stdout == f"kitty {version}\n"
    assert sorted(p.name for p in (store / "kitty").iterdir()) == ["current", "v2", "v3"]
    assert (home / ".terminfo/78/xterm-kitty").read_text() == "terminfo 3"

    # Scoped `update <id>` MUST NOT touch unrelated obsolete lock entries or unrelated missing resources.
    lock_file = home / ".local/state/dotfiles/downloads.lock.json"
    raw_lock = json.loads(lock_file.read_text(encoding="utf-8"))
    raw_lock["resources"]["obsolete-app"] = {"version": "v0", "source": "s", "spec": "p", "url": "file:///none", "sha256": "0" * 64}
    raw_lock["resources"].pop("inter", None)
    lock_file.write_text(json.dumps(raw_lock), encoding="utf-8")
    shutil.rmtree(fonts / "inter", ignore_errors=True)
    resources["kitty"] = publish(box, "kitty", catalog["kitty"], "4")
    box.fetch("update", "kitty", manifest=everything)
    assert subprocess.run([str(store / "bin/kitty")], capture_output=True, text=True).stdout == "kitty 4\n"
    after_scoped = box.lock()
    assert "obsolete-app" in after_scoped, "scoped update must never prune unrelated obsolete entries"
    assert "inter" not in after_scoped and not (fonts / "inter").exists(), "scoped update must never install unrelated missing entries"
    # Restore via full `sync` (which DOES prune obsolete-app and reinstall inter).
    box.fetch("sync", manifest=everything)
    restored = box.lock()
    assert "obsolete-app" not in restored and "inter" in restored and (fonts / "inter").is_dir()

    # A rolling URL whose bytes did not change is left alone by update; one
    # whose bytes did is reinstalled without the files it no longer has.
    box.refreshes()
    box.fetch("update", "pingfang")
    assert box.refreshes() == [], "an unchanged download was reinstalled"
    (fonts / "fira/Stale.otf").write_text("stale")
    zip_(Path(resources["fira"]["url"][len("file://"):]), {"Family/otf/New.otf": b"fira 2"})
    box.fetch("update", "fira")
    assert sorted(p.name for p in (fonts / "fira").iterdir()) == ["New.otf"]

    # Catalog pins win over the latest release, including explicit update.
    pinned_ids = ("better-bibtex", "extra-meta")
    v1_specs = {i: publish(box, i, dict(catalog[i], tag="v1"), "1") for i in pinned_ids}
    pinned_v1 = dict(everything, resources=dict(resources, **v1_specs))
    box.fetch("sync", manifest=pinned_v1)
    v2_specs = {i: publish(box, i, dict(catalog[i], tag="v2"), "2") for i in pinned_ids}
    newer = box.fetch("outdated", manifest=pinned_v1).stdout
    assert "catalog pin: v1" in newer
    box.fetch("update", *pinned_ids)
    assert all(box.lock()[i]["version"] == "v1" for i in pinned_ids)
    plugin.unlink()
    box.fetch("sync")
    assert plugin.is_file() and box.lock()["better-bibtex"]["version"] == "v1"

    # Changing a catalog pin upgrades on sync. Restoring it rolls back.
    for tag, specs in (("v2", v2_specs), ("v1", v1_specs)):
        pinned = dict(everything, resources=dict(resources, **specs))
        assert "catalog changed" in box.fetch("status", manifest=pinned).stdout
        box.fetch("sync")
        assert all(box.lock()[i]["version"] == tag for i in pinned_ids)
        assert (store / "better-bibtex/v1").exists() and (store / "better-bibtex/v2").exists()

    # A nonexistent pin fails without moving or deleting the installed version.
    missing = dict(everything, resources=dict(resources, **{"better-bibtex": dict(v1_specs["better-bibtex"], tag="v404")}))
    assert box.fetch("sync", manifest=missing, check=False).returncode == 1
    assert box.lock()["better-bibtex"]["version"] == "v1" and plugin.is_file()

    # A tag endpoint that answers with another release is refused.
    tagged = box.base / "api/repos" / resources["better-bibtex"]["github"] / "releases/tags/v404"
    tagged.write_text((tagged.parent / "v2").read_text())
    assert "requested tag" in box.fetch("sync", check=False).stderr
    assert box.lock()["better-bibtex"]["version"] == "v1"

    # Empty font directories are treated as missing files and reinstalled.
    for font_file in (fonts / "fira").iterdir():
        font_file.unlink()
    assert "missing files" in box.fetch("status", manifest=pinned_v1).stdout
    box.fetch("sync")
    assert any((fonts / "fira").iterdir())

    # Interrupted swap recovery: scoped `update kitty` MUST NOT touch an unrelated
    # interrupted swap (`better-bibtex/.v1.old`); full `sync` restores it.
    shutil.move(store / "better-bibtex/v1", store / "better-bibtex/.v1.old")
    assert not (store / "better-bibtex/v1").exists()
    box.fetch("update", "kitty")
    assert (store / "better-bibtex/.v1.old").is_dir() and not (store / "better-bibtex/v1").exists(), (
        "scoped update must not recover or delete unrelated interrupted swaps"
    )
    box.fetch("sync")
    assert (store / "better-bibtex/v1").is_dir() and not (store / "better-bibtex/.v1.old").exists()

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
    core = dict(everything, resources={"zotero": resources["zotero"]})
    box.fetch("sync", manifest=core)
    assert sorted(p.name for p in store.iterdir() if not p.name.startswith(".")) == ["bin", "zotero"]
    assert sorted(p.name for p in (store / "bin").iterdir()) == ["zotero"]
    assert not fonts.exists() or not any(fonts.iterdir())
    assert not (home / ".terminfo/78/xterm-kitty").exists()
    for path, content in manual.items():
        assert path.read_text() == content, path
    assert "fc-cache" in box.refreshes()

    # An entry with no download for this platform is skipped, not an error.
    assert "no download for darwin-arm64" in box.fetch(
        "sync", manifest=dict(core, platform="darwin-arm64", resources={"kitty": resources["kitty"]})
    ).stderr
    assert not (store / "kitty").exists() and not (store / "zotero").exists()

    # A release asset whose bytes differ from its published digest is refused.
    tampered = publish(box, "kitty", catalog["kitty"], "4")
    (box.base / "assets/kitty/4/kitty-4-x86_64.txz").write_bytes(b"tampered")
    assert box.fetch("sync", manifest=dict(core, resources={"kitty": tampered}), check=False).returncode == 1

    # A committed catalog sha256 mismatch is refused even when the GitHub API digest matches.
    wrong_pin = dict(v2_specs["better-bibtex"], sha256="0" * 64)
    result = box.fetch("sync", manifest=dict(core, resources={"better-bibtex": wrong_pin}), check=False)
    assert result.returncode == 1 and "expected catalog" in result.stderr

    # A pinned release with no catalog or API digest fails closed.
    no_digest_spec = {k: v for k, v in v2_specs["extra-meta"].items() if k != "sha256"}
    tag_file = box.base / "api/repos" / no_digest_spec["github"] / "releases/tags/v2"
    tag_payload = json.loads(tag_file.read_text())
    tag_payload["assets"][0].pop("digest", None)
    tag_file.write_text(json.dumps(tag_payload))
    result = box.fetch("sync", manifest=dict(core, resources={"extra-meta": no_digest_spec}), check=False)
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

    # Post-fetch reconcile hook fires on payload change (or zotero-deferred) and is suppressed
    # by DOTFILES_RECONCILE_ACTIVE=1 and DOTFILES_UPGRADE_BATCH=1.
    hook_log = home / "reconcile-hook.log"
    hook_bin = home / ".local/libexec/dotfiles/dotfiles-reconcile"
    hook_bin.parent.mkdir(parents=True, exist_ok=True)
    hook_bin.write_text(f'#!/bin/sh\necho "$*" >> "{hook_log}"\n', encoding="utf-8")
    hook_bin.chmod(0o755)
    hook_v1 = publish(box, "kitty", catalog["kitty"], "10")
    box.fetch("sync", manifest=dict(core, resources={"kitty": hook_v1}))
    assert hook_log.read_text(encoding="utf-8").splitlines() == ["--trigger fetch --quiet"]
    hook_log.write_text("", encoding="utf-8")
    # No-op sync does not trigger hook.
    box.fetch("sync")
    assert hook_log.read_text(encoding="utf-8") == ""
    # Suppressed when DOTFILES_RECONCILE_ACTIVE=1 or DOTFILES_UPGRADE_BATCH=1.
    for guard_var in ("DOTFILES_RECONCILE_ACTIVE", "DOTFILES_UPGRADE_BATCH"):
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
    # zotero-deferred triggers hook even on a no-op sync.
    zdef = home / ".local/state/dotfiles/zotero-deferred"
    zdef.write_text("profile_locked\n", encoding="utf-8")
    box.fetch("sync")
    assert hook_log.read_text(encoding="utf-8").splitlines() == ["--trigger fetch --quiet"]
    zdef.unlink()
    hook_bin.unlink()

    # Smart direct-URL validation: Zotero versioned redirect + ETag/304 + codeload commit SHA
    # + legacy lock backfill + outdated --json + progress pipe FD.
    smart_dir = box.base / "smart-assets"
    z29 = payload("zotero", catalog["zotero"], "7.0.29", smart_dir / "z29")
    z30 = payload("zotero", catalog["zotero"], "7.0.30", smart_dir / "z30")
    pg1 = payload("tex-gyre-pagella", catalog["tex-gyre-pagella"], "1", smart_dir / "pg1")
    pg2 = payload("tex-gyre-pagella", catalog["tex-gyre-pagella"], "2", smart_dir / "pg2")
    fira1 = payload("fira", catalog["fira"], "1", smart_dir / "fira1")
    fira2 = payload("fira", catalog["fira"], "2", smart_dir / "fira2")

    box.server.smart["/smart/zotero/dl"] = {"redirect": "/smart/client/release/7.0.29/Zotero-7.0.29_linux-x86_64.tar.xz"}
    box.server.smart["/smart/client/release/7.0.29/Zotero-7.0.29_linux-x86_64.tar.xz"] = {"path": z29, "etag": '"z-29"'}
    box.server.smart["/smart/client/release/7.0.30/Zotero-7.0.30_linux-x86_64.tar.xz"] = {"path": z30, "etag": '"z-30"'}
    box.server.smart["/smart/pagella/qpl2_501otf.zip"] = {"path": pg1, "etag": '"pg-1"'}
    box.server.smart["/codeload/mozilla/Fira/zip/refs/heads/master"] = {"path": fira1}

    commit_file = box.base / "api/repos/mozilla/Fira/commits/master"
    commit_file.parent.mkdir(parents=True, exist_ok=True)
    sha1 = "1111111" + "a" * 33
    sha2 = "2222222" + "b" * 33
    commit_file.write_text(json.dumps({"sha": sha1}))

    smart_manifest = {
        "platform": "linux-amd64",
        "resources": {
            "zotero": dict(catalog["zotero"], url=f"{box.base_url}/smart/zotero/dl"),
            "tex-gyre-pagella": dict(catalog["tex-gyre-pagella"], url=f"{box.base_url}/smart/pagella/qpl2_501otf.zip"),
            "fira": dict(catalog["fira"], url=f"{box.base_url}/codeload/mozilla/Fira/zip/refs/heads/master"),
        },
    }
    box.fetch("sync", manifest=smart_manifest)
    lock = box.lock()
    assert lock["zotero"]["version"] == "7.0.29", lock["zotero"]
    assert lock["zotero"]["etag"] == '"z-29"', lock["zotero"]
    assert lock["zotero"]["final_url"].endswith("Zotero-7.0.29_linux-x86_64.tar.xz"), lock["zotero"]
    assert lock["tex-gyre-pagella"]["etag"] == '"pg-1"', lock["tex-gyre-pagella"]
    assert lock["fira"]["version"] == "1111111", lock["fira"]
    assert lock["fira"]["commit"] == sha1, lock["fira"]
    assert box.server.get_counts == {
        "/smart/client/release/7.0.29/Zotero-7.0.29_linux-x86_64.tar.xz": 1,
        "/smart/pagella/qpl2_501otf.zip": 1,
        "/codeload/mozilla/Fira/zip/refs/heads/master": 1,
    }, box.server.get_counts

    # Unchanged update skips ALL 3 downloads (0 extra GETs) and reports up to date.
    up_noop = box.fetch("update")
    assert "3 up to date" in up_noop.stdout, up_noop.stdout
    assert box.server.get_counts == {
        "/smart/client/release/7.0.29/Zotero-7.0.29_linux-x86_64.tar.xz": 1,
        "/smart/pagella/qpl2_501otf.zip": 1,
        "/codeload/mozilla/Fira/zip/refs/heads/master": 1,
    }, box.server.get_counts
    out_clean = json.loads(box.fetch("outdated", "--json").stdout)
    assert out_clean["checked"] == 3 and out_clean["failed"] == 0 and out_clean["items"] == [], out_clean

    # Legacy lock missing etag/final_url downloads once, skips reinstall, and backfills validators.
    lock_path = box.home / ".local/state/dotfiles/downloads.lock.json"
    raw_lock = json.loads(lock_path.read_text())
    for k in ("etag", "last_modified", "final_url"):
        raw_lock["resources"]["tex-gyre-pagella"].pop(k, None)
    lock_path.write_text(json.dumps(raw_lock, indent=2))
    box.refreshes()
    box.fetch("update", "tex-gyre-pagella")
    assert box.refreshes() == [], "unchanged backfill must not trigger fc-cache"
    assert box.lock()["tex-gyre-pagella"]["etag"] == '"pg-1"'
    assert box.server.get_counts["/smart/pagella/qpl2_501otf.zip"] == 2
    box.fetch("update", "tex-gyre-pagella")
    assert box.server.get_counts["/smart/pagella/qpl2_501otf.zip"] == 2, "subsequent update should hit 304"

    # Advance all 3 upstreams -> outdated --json detects all 3 with 0 body downloads.
    box.server.smart["/smart/zotero/dl"] = {"redirect": "/smart/client/release/7.0.30/Zotero-7.0.30_linux-x86_64.tar.xz"}
    box.server.smart["/smart/pagella/qpl2_501otf.zip"] = {"path": pg2, "etag": '"pg-2"'}
    box.server.smart["/codeload/mozilla/Fira/zip/refs/heads/master"] = {"path": fira2}
    commit_file.write_text(json.dumps({"sha": sha2}))

    out_changed = json.loads(box.fetch("outdated", "--json").stdout)
    by_id = {item["id"]: item for item in out_changed["items"]}
    assert by_id["zotero"]["current"] == "7.0.29" and by_id["zotero"]["latest"] == "7.0.30" and by_id["zotero"]["status"] == "outdated", by_id
    assert by_id["fira"]["current"] == "1111111" and by_id["fira"]["latest"] == "2222222" and by_id["fira"]["status"] == "outdated", by_id
    assert by_id["tex-gyre-pagella"]["status"] == "outdated", by_id
    assert box.server.get_counts.get("/smart/client/release/7.0.30/Zotero-7.0.30_linux-x86_64.tar.xz", 0) == 0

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
    assert "updated zotero 7.0.29 -> 7.0.30" in up_out, up_out
    assert "updated fira 1111111 -> 2222222" in up_out, up_out
    assert "\x1b[" not in up_err, up_err
    assert box.lock()["zotero"]["version"] == "7.0.30"
    assert box.lock()["fira"]["version"] == "2222222"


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
