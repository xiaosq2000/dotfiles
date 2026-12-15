#!/usr/bin/env python3
"""Check Zotero profile reconciliation and zotero-launch fast-path without changing the real profile."""

import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[1]
RECONCILE = ROOT / "dot_local/libexec/dotfiles/executable_dotfiles-reconcile"
LAUNCHER = ROOT / "dot_local/libexec/dotfiles/executable_zotero-launch"
chezmoi = shutil.which("chezmoi")
assert chezmoi, "chezmoi is required"
template = ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl"
bbt_version = "9.0.71"
bbt_id = "better-bibtex@iris-advies.com"
extra_version = "0.1.7"
extra_id = "extra-meta@dotfiles.local"
arxiv_version = "0.4.2"
arxiv_id = "arxiv@allanchain.github.com"


def make_plugin(path, plugin_id, ver):
    path.parent.mkdir(parents=True, exist_ok=True)
    with ZipFile(path, "w") as package:
        package.writestr(
            "manifest.json",
            json.dumps(
                {
                    "version": ver,
                    "applications": {"zotero": {"id": plugin_id}},
                }
            ),
        )


with tempfile.TemporaryDirectory(prefix="zotero-profile-") as directory:
    home = Path(directory)
    config = home / "chezmoi.toml"
    rec_cfg = home / ".config/dotfiles/reconcile.json"
    base_env = {
        **os.environ,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "PATH": "/usr/bin:/bin",
    }

    def render(machine):
        config.write_text(f'[data]\nmachine = "{machine}"\ntheme = "rose-pine"\n')
        raw = subprocess.check_output(
            [
                chezmoi,
                "--source",
                str(ROOT),
                "--destination",
                str(home),
                "--config",
                str(config),
                "execute-template",
                "--file",
                str(template),
            ],
            env=base_env,
            text=True,
        )
        rec_cfg.parent.mkdir(parents=True, exist_ok=True)
        rec_cfg.write_text(raw, encoding="utf-8")
        return raw

    def setup():
        return subprocess.run(
            [
                sys.executable,
                "-B",
                str(RECONCILE),
                "--trigger",
                "zotero",
                "--config",
                str(rec_cfg),
            ],
            env=base_env,
            check=True,
            text=True,
            capture_output=True,
        )

    render("laptop")
    assert "profile unavailable" in setup().stderr
    deferred_marker = home / ".local/state/dotfiles/zotero-deferred"
    assert deferred_marker.is_file()

    shared = home / ".config/dotfiles/zotero-user.js"
    shared.parent.mkdir(parents=True, exist_ok=True)
    shared.write_text("// fixture\n")
    zotero = home / ".zotero/zotero"
    profile = zotero / "random.default"
    profile.mkdir(parents=True)
    ini = zotero / "profiles.ini"
    ini.write_text("[Profile0]\nName=default\nIsRelative=1\nPath=random.default\nDefault=1\n")
    link = profile / "user.js"
    result = setup()
    assert "linked" in result.stdout
    assert "Better BibTeX package missing" in result.stderr
    assert "Extra Meta package missing" in result.stderr
    assert "arXiv Workflow package missing" in result.stderr
    assert link.is_symlink() and link.resolve() == shared
    assert not setup().stdout  # Repeated reconcile is a no-op for user.js.

    # Neither a user file nor another link may be replaced.
    link.unlink()
    link.write_text("// user settings\n")
    assert "already exists" in setup().stderr
    assert link.read_text() == "// user settings\n" and not link.is_symlink()
    link.unlink()
    link.symlink_to(profile / "missing")
    assert "already exists" in setup().stderr and link.is_symlink()
    assert os.readlink(link) == str(profile / "missing")
    link.unlink()

    # An ambiguous profile is not modified.
    ini.write_text("[Profile0]\nPath=random.default\n[Profile1]\nPath=other.default\n")
    assert "cannot identify the default profile" in setup().stderr
    assert not link.exists() and not link.is_symlink()

    # A machine without the desktop bundle does not touch the profile.
    ini.write_text("[Profile0]\nPath=random.default\n")
    render("container")
    setup()
    assert not link.exists() and not link.is_symlink()
    render("laptop")

    bbt_pkg = home / ".local/opt/dotfiles/better-bibtex/current/better-bibtex.xpi"
    extra_pkg = home / ".local/opt/dotfiles/extra-meta/current/extra-meta.xpi"
    arxiv_pkg = home / ".local/opt/dotfiles/arxiv-workflow/current/arxiv-workflow.xpi"
    bbt_target = profile / "extensions" / f"{bbt_id}.xpi"
    extra_target = profile / "extensions" / f"{extra_id}.xpi"
    arxiv_target = profile / "extensions" / f"{arxiv_id}.xpi"
    make_plugin(bbt_pkg, bbt_id, bbt_version)
    make_plugin(extra_pkg, extra_id, extra_version)
    make_plugin(arxiv_pkg, arxiv_id, arxiv_version)

    # When Zotero holds .parentlock, reconcile records zotero-deferred and exits 0 cleanly.
    with (profile / ".parentlock").open("w") as lock:
        fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        locked = setup()
        assert "close Zotero" in locked.stderr
        assert not bbt_target.exists() and not extra_target.exists() and not arxiv_target.exists()
        assert deferred_marker.is_file()

    installed = setup()
    assert "installed Better BibTeX" in installed.stdout
    assert "installed Extra Meta" in installed.stdout
    assert "installed arXiv Workflow" in installed.stdout
    assert bbt_target.read_bytes() == bbt_pkg.read_bytes()
    assert extra_target.read_bytes() == extra_pkg.read_bytes()
    assert arxiv_target.read_bytes() == arxiv_pkg.read_bytes()
    assert (extra_target.stat().st_mode & 0o777) == 0o644
    assert (arxiv_target.stat().st_mode & 0o777) == 0o644
    assert not deferred_marker.exists()
    assert not setup().stdout

    # A valid older plugin is saved before replacement. A newer one is never downgraded.
    make_plugin(bbt_target, bbt_id, "1.0.0")
    old = bbt_target.read_bytes()
    backup = home / ".local/state/dotfiles/zotero-plugins" / f"{hashlib.sha256(old).hexdigest()}.xpi"
    assert "installed Better BibTeX" in setup().stdout
    assert backup.read_bytes() == old and bbt_target.read_bytes() == bbt_pkg.read_bytes()
    make_plugin(bbt_target, bbt_id, "9999.0.0")
    newer = bbt_target.read_bytes()
    assert "downgrade skipped" in setup().stderr and bbt_target.read_bytes() == newer

    # An unmanaged plugin link and an invalid package are left unchanged.
    bbt_target.unlink()
    bbt_target.symlink_to(profile / "outside.xpi")
    assert "is a symlink" in setup().stderr and bbt_target.is_symlink()
    bbt_target.unlink()
    bbt_target.write_bytes(b"not a zip file")
    assert "installation skipped" in setup().stderr
    assert bbt_target.read_bytes() == b"not a zip file"
    assert deferred_marker.is_file(), "invalid .xpi failure must preserve zotero-deferred marker"

    # Zotero needs a one-time enable and per-plugin auto-update setting for BBT and arXiv Workflow.
    bbt_target.write_bytes(bbt_pkg.read_bytes())
    state = profile / "extensions.json"
    state.write_text(json.dumps({"addons": [{"id": bbt_id, "active": False, "applyBackgroundUpdates": 1}]}))
    result = setup()
    assert not deferred_marker.exists(), "successful recovery must clear zotero-deferred marker"
    assert "enable Better BibTeX" in result.stderr
    assert "automatic updates to Off" in result.stderr
    state.write_text(
        json.dumps(
            {
                "addons": [
                    {"id": bbt_id, "active": True, "applyBackgroundUpdates": 0},
                    {"id": extra_id, "active": False, "applyBackgroundUpdates": 1},
                ]
            }
        )
    )
    result = setup()
    assert "enable Extra Meta" in result.stderr
    assert "automatic updates to Off" not in result.stderr
    state.write_text(
        json.dumps(
            {
                "addons": [
                    {"id": bbt_id, "active": True, "applyBackgroundUpdates": 0},
                    {"id": extra_id, "active": True, "applyBackgroundUpdates": 1},
                    {"id": arxiv_id, "active": False, "applyBackgroundUpdates": 1},
                ]
            }
        )
    )
    result = setup()
    assert "enable arXiv Workflow" in result.stderr
    assert "automatic updates to Off" in result.stderr
    state.write_text(
        json.dumps(
            {
                "addons": [
                    {"id": bbt_id, "active": True, "applyBackgroundUpdates": 0},
                    {"id": extra_id, "active": True, "applyBackgroundUpdates": 1},
                    {"id": arxiv_id, "active": True, "applyBackgroundUpdates": 0},
                ]
            }
        )
    )
    assert not setup().stderr

    # Hermeticity check: mutating downloads.lock.json must never change rendered reconcile.json.
    lock_file = home / ".local/state/dotfiles/downloads.lock.json"
    lock_file.parent.mkdir(parents=True, exist_ok=True)
    rendered_v1 = render("laptop")
    lock_file.write_text(json.dumps({"resources": {"better-bibtex": {"sha256": "bbt-v2"}}}))
    assert render("laptop") == rendered_v1

    # zotero-launch fast-path: skips reconcile when zotero-deferred is absent, flushes before exec when present.
    launch_log = home / "launch.log"
    fake_zotero = home / ".local/opt/dotfiles/zotero/current/zotero"
    fake_zotero.parent.mkdir(parents=True, exist_ok=True)
    fake_zotero.write_text(f'#!/bin/sh\necho "zotero:$*" >> "{launch_log}"\n', encoding="utf-8")
    fake_zotero.chmod(0o755)
    fake_reconcile = home / ".local/libexec/dotfiles/dotfiles-reconcile"
    fake_reconcile.parent.mkdir(parents=True, exist_ok=True)
    fake_reconcile.write_text(
        f'#!/bin/sh\necho "reconcile:$*" >> "{launch_log}"\nrm -f "{deferred_marker}"\n',
        encoding="utf-8",
    )
    fake_reconcile.chmod(0o755)

    # Never invoke a real /usr/bin/zotero, even if installed on the test host.
    system_bin = home / "usr/bin/zotero"
    system_bin.parent.mkdir(parents=True)
    launcher = home / "zotero-launch"
    launcher.write_text(LAUNCHER.read_text().replace("/usr/bin/zotero", str(system_bin)))
    launcher.chmod(0o755)
    dpkg = system_bin.with_name("dpkg-query")
    dpkg.write_text('#!/bin/sh\necho "$PKG_STATUS"\n')
    dpkg.chmod(0o755)
    launch_env = {**base_env, "PATH": f"{system_bin.parent}:/usr/bin:/bin", "PKG_STATUS": "unpacked"}
    deferred_marker.unlink(missing_ok=True)
    subprocess.run([str(launcher), "--url", "zotero://test"], env=launch_env, check=True)
    assert launch_log.read_text(encoding="utf-8").splitlines() == ["zotero:--url zotero://test"]

    system_bin.write_text(f'#!/bin/sh\necho "system:$*" >> "{launch_log}"\n')
    system_bin.chmod(0o755)
    subprocess.run([str(launcher), "partial"], env=launch_env, check=True)
    assert launch_log.read_text().splitlines()[-1] == "zotero:partial"

    launch_log.write_text("", encoding="utf-8")
    deferred_marker.write_text("profile_locked:1\n", encoding="utf-8")
    launch_env["PKG_STATUS"] = "installed"
    subprocess.run([str(launcher), "--url", "zotero://flush"], env=launch_env, check=True)
    assert launch_log.read_text(encoding="utf-8").splitlines() == [
        "reconcile:--trigger zotero --quiet",
        "system:--url zotero://flush",
    ]
    assert not deferred_marker.exists()
    fake_zotero.unlink()
    subprocess.run([str(launcher), "fast"], env=launch_env, check=True)
    assert launch_log.read_text().splitlines()[-1] == "system:fast"

print("ok       Zotero profile: linking, locked deferral, backup, no downgrade, addon status, and launcher flush")
