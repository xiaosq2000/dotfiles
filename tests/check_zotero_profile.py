#!/usr/bin/env python3
"""Offline tests for one-time Zotero bootstrap and desktop handoff."""

import fcntl
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path
from zipfile import ZipFile

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]
RECONCILE = ROOT / "app/runtime/dotfiles-reconcile"
PLUGINS = tomllib.loads((ROOT / ".chezmoidata/tools.toml").read_text())["zotero_plugins"]
BBT = "better-bibtex@iris-advies.com"
EXTRA = "extra-meta@dotfiles.local"
ARXIV = "arxiv@allanchain.github.com"

# Serve small releases by repo, not by plugin ID or path supplied by Reconcile.
GH = r'''#!/usr/bin/env python3
import fcntl, hashlib, json, os, sys
from pathlib import Path

args = sys.argv[1:]
home = Path.home()
mode = os.environ.get("FAULT", "")
assert args[0] == "release" and os.environ["GH_PROMPT_DISABLED"] == "1"
repo = args[args.index("--repo")+1]
plugin, asset = json.loads((home / "releases").read_text())[repo]
with (home / "calls").open("a") as log:
    print(args[1], plugin, file=log)
if mode == "login":
    sys.exit(4)
source = home / "assets" / plugin
if args[1] == "view":
    digest = "sha256:" + hashlib.sha256(source.read_bytes()).hexdigest()
    item = {"name": asset, "digest": None if mode == "missing" else digest}
    print(json.dumps({"tagName": "v1", "assets": [item] * (2 if mode == "ambiguous" else 1)}))
else:
    assert args[1] == "download" and args[-1] == "v1"
    assert args[args.index("--pattern")+1] == asset
    output = Path(args[args.index("--output")+1])
    profile = output.parent.parent
    # A download may take minutes. Zotero must still be able to launch.
    with (profile / ".parentlock").open("a") as lock:
        fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    if mode == "race":
        (profile / "extensions" / (plugin + ".xpi")).write_bytes(b"manual")
    output.write_bytes(b"tampered" if mode == "tamper" else source.read_bytes())
'''


def executable(path, source):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(source)
    path.chmod(0o755)


def package(path, plugin):
    with ZipFile(path, "w") as archive:
        app = {"id": plugin, "update_url": "https://example.org/updates.json"}
        archive.writestr("manifest.json", json.dumps({"version": "1", "applications": {"zotero": app}}))


with tempfile.TemporaryDirectory(prefix="zotero-profile-") as directory:
    home = Path(directory)
    config = home / ".config/dotfiles/reconcile.json"
    config.parent.mkdir(parents=True)
    shared = config.with_name("zotero-user.js")
    shared.write_text('user_pref("extensions.startupScanScopes", 1);\n')
    root = home / ".zotero/zotero"
    profile = root / "random.default"
    ini = root / "profiles.ini"
    prefs = profile / "user.js"
    record = profile / ".dotfiles-bootstrap.json"
    extensions = profile / "extensions"
    bbt = extensions / f"{BBT}.xpi"
    arxiv = extensions / f"{ARXIV}.xpi"
    extra = extensions / f"{EXTRA}.xpi"
    calls = home / "calls"
    assets = home / "assets"
    assets.mkdir()
    releases = {}
    for key, spec in PLUGINS.items():
        releases[spec["repo"]] = (key, spec["asset"].replace("*", "1"))
        package(assets / key, key)
    (home / "releases").write_text(json.dumps(releases))
    executable(home / ".local/bin/gh", GH)
    cfg = {
        "machine": "fixture", "schema_version": 1, "bundles": ["desktop"],
        "zotero_plugins": dict(PLUGINS), "system_policy": {"test_root_prefix": str(home / "system")},
    }

    def run(*args, fault="", status="ok"):
        config.write_text(json.dumps(cfg))
        result = subprocess.run(
            [sys.executable, "-B", str(RECONCILE), "--domain", "integrations", "--json", *args],
            env={"HOME": str(home), "PATH": "/usr/bin:/bin", "FAULT": fault},
            check=True, text=True, capture_output=True,
        )
        out = json.loads(result.stdout)
        assert out["status"] == status, out
        return out

    # No profile, ambiguous defaults, or non-desktop machines never create a profile.
    assert "Open Zotero" in str(run(status="deferred"))
    assert not root.exists() and not calls.exists()
    profile.mkdir(parents=True)
    ini.write_text("[Profile0]\nPath=random.default\n[Profile1]\nPath=other\n")
    assert "cannot identify" in str(run(status="deferred"))
    ini.write_text("[Profile0]\nPath=random.default\nDefault=1\n[Profile1]\nPath=other\n")
    cfg["bundles"] = []
    run()
    cfg["bundles"] = ["desktop"]
    dry = run("--dry-run")
    assert len(dry["actions"]) == 4 and not any(profile.iterdir()) and not calls.exists()

    with (profile / ".parentlock").open("a") as lock:
        fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        assert "Close Zotero" in str(run(status="deferred"))
        assert not prefs.exists() and not record.exists() and not calls.exists()
    ext_skip = run("--no-externals", status="deferred")
    assert ext_skip["domains"]["integrations"]["reason"] == "zotero_externals_skipped", ext_skip
    assert prefs.is_symlink() and prefs.resolve() == shared and not record.exists() and not calls.exists()

    # Mixed migration: opaque user file and disabled registry entry are already owned by Zotero.
    extensions.mkdir()
    bbt.write_bytes(b"manual version")
    registry = profile / "extensions.json"
    registry.write_text(json.dumps({"addons": [{"id": ARXIV, "active": False, "userDisabled": True}]}))
    assert "gh auth login" in str(run(fault="login", status="deferred"))
    assert set(json.loads(record.read_text())["plugins"]) == {BBT, ARXIV}
    assert calls.read_text().splitlines() == [f"view {EXTRA}"]
    assert not extra.exists() and not arxiv.exists() and bbt.read_bytes() == b"manual version"
    for fault, message in (("missing", "missing GitHub"), ("ambiguous", "exactly one"), ("tamper", "mismatch")):
        assert message in str(run(fault=fault, status="deferred"))
        assert not extra.exists() and not list(profile.glob(".dotfiles-xpi-*"))
    package(assets / EXTRA, "incorrect@example.org")
    assert "unexpected plugin ID" in str(run(status="deferred"))
    assert not extra.exists() and EXTRA not in record.read_text()
    package(assets / EXTRA, EXTRA)
    calls.write_text("")
    assert "installed Extra Meta" in run()["actions"]
    assert extra.read_bytes() == (assets / EXTRA).read_bytes()
    assert calls.read_text().splitlines() == [f"view {EXTRA}", f"download {EXTRA}"]
    assert json.loads(record.read_text()) == {"plugins": sorted(PLUGINS)}
    assert not (home / ".local/state/dotfiles/zotero-plugins").exists()

    # Upgrades, removal, even temporarily dropping a recommendation never reset the record.
    calls.unlink()
    bbt.unlink()
    registry.unlink()
    extra.write_bytes(b"user downgrade")
    cfg["zotero_plugins"] = {BBT: PLUGINS[BBT]}
    original = record.stat().st_mtime_ns
    assert not run()["actions"]
    cfg["zotero_plugins"] = dict(PLUGINS)
    with (profile / ".parentlock").open("a") as lock:
        fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        assert not run()["actions"]
    assert not bbt.exists() and not arxiv.exists() and extra.read_bytes() == b"user downgrade"
    assert not calls.exists() and record.stat().st_mtime_ns == original
    for custom in ("file", "link"):
        prefs.unlink()
        if custom == "file":
            prefs.write_text("// local")
        else:
            prefs.symlink_to("missing")
        run()
        assert (os.readlink(prefs) == "missing" if custom == "link" else prefs.read_text() == "// local")

    # New profile, independent record. Only new recommendations are considered.
    other = home / "other"
    other.mkdir()
    ini.write_text(f"[Profile0]\nPath={other}\nIsRelative=0\n")
    other_record = other / record.name
    other_ext = other / "extensions"
    cfg["zotero_plugins"] = {EXTRA: PLUGINS[EXTRA]}
    run()
    assert (other_ext / extra.name).read_bytes() == (assets / EXTRA).read_bytes()
    (other_ext / extra.name).unlink()
    calls.write_text("")
    cfg["zotero_plugins"][BBT] = PLUGINS[BBT]
    run(fault="race")
    assert calls.read_text().splitlines() == [f"view {BBT}", f"download {BBT}"]
    assert not (other_ext / extra.name).exists() and (other_ext / bbt.name).read_bytes() == b"manual"
    (other_ext / arxiv.name).symlink_to("missing")
    cfg["zotero_plugins"][ARXIV] = PLUGINS[ARXIV]
    calls.unlink()
    run()
    assert (other_ext / arxiv.name).is_symlink() and not calls.exists()
    assert json.loads(other_record.read_text()) == {"plugins": sorted(PLUGINS)}

    # A damaged receipt must not be treated as permission to re-bootstrap.
    other_record.write_text("corrupt")
    run(status="deferred")
    assert other_record.read_text() == "corrupt" and not calls.exists()
    other_record.unlink()
    other_record.symlink_to(record)
    run(status="deferred")
    assert other_record.is_symlink() and not calls.exists()

    # The old launcher remains usable until dpkg finishes the APT handoff.
    other_record.unlink()
    other_record.write_text(json.dumps({"plugins": sorted(PLUGINS)}))
    launcher = home / ".local/libexec/dotfiles/zotero-launch"
    executable(launcher, r'''#!/usr/bin/env sh
# Lightweight Zotero launcher that flushes any deferred plugin update right
# before Zotero acquires .parentlock, then execs Zotero directly.
set -eu

STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"
DEFERRED="$STATE_HOME/dotfiles/zotero-deferred"
RECONCILE="$HOME/.local/libexec/dotfiles/dotfiles-reconcile"
ZOTERO_BIN="$HOME/.local/opt/dotfiles/zotero/current/zotero"

if [ -f "$DEFERRED" ] && [ -x "$RECONCILE" ]; then
    "$RECONCILE" --trigger zotero --quiet >/dev/null 2>&1 || true
fi

if [ ! -x "$ZOTERO_BIN" ]; then
    echo "zotero-launch: $ZOTERO_BIN not found; run 'dotfiles sync'" >&2
    exit 127
fi

exec "$ZOTERO_BIN" "$@"
''')
    apps = home / ".local/share/applications"
    apps.mkdir(parents=True)
    legacy = apps / "dotfiles-zotero.desktop"
    previous = f"""[Desktop Entry]
Type=Application
Name=Zotero
NoDisplay=true
Exec="{launcher}" --url %u
Icon=/usr/lib/zotero/icons/icon128.png
MimeType=x-scheme-handler/zotero;
Terminal=false
"""
    legacy.write_text(previous)
    vendor = home / "system/usr/share/applications/zotero.desktop"
    vendor.parent.mkdir(parents=True)
    vendor.write_text("[Desktop Entry]\nExec=/usr/bin/zotero --url %u\n")
    executable(home / "system/usr/bin/zotero", "#!/bin/sh\nexit 0\n")
    dpkg = home / ".local/bin/dpkg-query"
    executable(dpkg, "#!/bin/sh\necho unpacked\n")
    run()
    assert launcher.is_file() and legacy.read_text() == previous
    executable(dpkg, "#!/bin/sh\necho installed\n")
    run("--dry-run")
    assert launcher.is_file() and legacy.read_text() == previous
    legacy.write_text(previous + "# local changes\n")
    run()
    assert launcher.is_file() and legacy.read_text().endswith("# local changes\n")
    legacy.write_text(previous)
    original_launcher = launcher.read_text()
    run()
    assert not launcher.exists() and not legacy.exists() and vendor.is_file()

    # An explicit association keeps a hidden, direct alias; unrelated defaults never change.
    executable(launcher, original_launcher)
    legacy.write_text(previous)
    mime = home / ".config/mimeapps.list"
    defaults = "[Default Applications]\nx-scheme-handler/zotero=dotfiles-zotero.desktop;\ntext/plain=local.desktop;\n"
    mime.write_text(defaults)
    run()
    assert not launcher.exists() and mime.read_text() == defaults
    assert "NoDisplay=true" in legacy.read_text() and "Exec=/usr/bin/zotero --url %u" in legacy.read_text()
    assert not run()["actions"] and not calls.exists()

print("ok       Zotero: bootstrap, adoption, uninstall, retry, lock, integrity and desktop handoff")
