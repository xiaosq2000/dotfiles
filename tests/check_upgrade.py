#!/usr/bin/env python3
"""Offline upgrade integration: real CLI, local Git origins and instrumented backends."""

from __future__ import annotations

import contextlib
import fcntl
import json
import os
import pty
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path

from app_binary import find_app
from check_release import stage_test_engine

ROOT = Path(__file__).resolve().parents[1]
APP = Path(find_app()).resolve()


def _cmd(env: dict[str, str]) -> list[str]:
    return [str(Path(env['HOME']).parent / 'engine/dotfiles'), 'upgrade']


def _write_exec(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding="utf-8")
    path.chmod(0o755)


def _git_env() -> dict[str, str]:
    return {
        **os.environ,
        "GIT_AUTHOR_NAME": "Test",
        "GIT_AUTHOR_EMAIL": "test@example.com",
        "GIT_COMMITTER_NAME": "Test",
        "GIT_COMMITTER_EMAIL": "test@example.com",
    }


def _push_commit(work: Path, msg: str, content: str) -> str:
    env = _git_env()
    (work / "plugin.zsh").write_text(content, encoding="utf-8")
    subprocess.run(
        ["git", "-C", str(work), "add", "."], check=True, capture_output=True, env=env
    )
    subprocess.run(
        ["git", "-C", str(work), "commit", "-m", msg],
        check=True,
        capture_output=True,
        env=env,
    )
    subprocess.run(
        ["git", "-C", str(work), "push", "origin", "main"],
        check=True,
        capture_output=True,
        env=env,
    )
    return subprocess.run(
        ["git", "-C", str(work), "rev-parse", "HEAD"],
        check=True,
        capture_output=True,
        text=True,
        env=env,
    ).stdout.strip()


def _make_git_plugin(
    base: Path, name: str, *, detached: bool = False, advance_origin: bool = True
) -> tuple[Path, Path, Path, str, str]:
    """Create a bare origin repo + work clone + local checkout (optionally with an unpulled v2 commit)."""
    origin = base / f"origin-{name}.git"
    work = base / f"work-{name}"
    local = base / "sheldon-repos" / name
    env = _git_env()
    subprocess.run(
        ["git", "init", "--bare", "-b", "main", str(origin)],
        check=True,
        capture_output=True,
        env=env,
    )
    subprocess.run(
        ["git", "clone", str(origin), str(work)],
        check=True,
        capture_output=True,
        env=env,
    )
    (work / "plugin.zsh").write_text("# v1\n", encoding="utf-8")
    subprocess.run(
        ["git", "-C", str(work), "add", "."], check=True, capture_output=True, env=env
    )
    subprocess.run(
        ["git", "-C", str(work), "commit", "-m", "v1"],
        check=True,
        capture_output=True,
        env=env,
    )
    subprocess.run(
        ["git", "-C", str(work), "push", "-u", "origin", "main"],
        check=True,
        capture_output=True,
        env=env,
    )
    sha1 = subprocess.run(
        ["git", "-C", str(work), "rev-parse", "HEAD"],
        check=True,
        capture_output=True,
        text=True,
        env=env,
    ).stdout.strip()

    subprocess.run(
        ["git", "clone", str(origin), str(local)],
        check=True,
        capture_output=True,
        env=env,
    )
    if detached:
        subprocess.run(
            ["git", "-C", str(local), "checkout", "--detach", sha1],
            check=True,
            capture_output=True,
            env=env,
        )

    sha2 = _push_commit(work, "v2", "# v2\n") if advance_origin else sha1
    return origin, work, local, sha1, sha2


def _make_sandbox(
    tmp: Path,
    *,
    pixi_fail_json: bool = False,
    detached_sheldon: bool = False,
    beta_advance: bool = True,
) -> tuple[dict[str, str], Path, dict[str, Path]]:
    home = tmp / "home"
    bin_dir = home / ".local/bin"
    engine = stage_test_engine(tmp / 'engine', APP)
    libexec = engine.parent / 'libexec/dotfiles'
    cfg_dir = home / ".config/dotfiles"
    data_dir = home / ".local/share"
    state_dir = home / ".local/state/dotfiles"
    cache_dir = home / ".cache"
    log_file = tmp / "invocations.jsonl"

    for d in (bin_dir, libexec, cfg_dir, data_dir, state_dir, cache_dir):
        d.mkdir(parents=True, exist_ok=True)

    # Create two real local sheldon git plugins (alpha + beta)
    _, alpha_work, alpha_dir, _, _ = _make_git_plugin(
        tmp, "alpha", detached=detached_sheldon, advance_origin=True
    )
    _, beta_work, beta_dir, _, _ = _make_git_plugin(
        tmp, "beta", detached=False, advance_origin=beta_advance
    )

    sheldon_lock = data_dir / "sheldon/plugins.lock"
    sheldon_lock.parent.mkdir(parents=True, exist_ok=True)
    sheldon_lock.write_text(
        f'[[plugins]]\nname = "alpha"\ndir = "{alpha_dir}"\n\n'
        f'[[plugins]]\nname = "beta"\ndir = "{beta_dir}"\n',
        encoding="utf-8",
    )

    reconcile_cfg = {
        "schema_version": 3,
        "target": "testbox",
        "kind": "host",
        "host": "testbox",
        "profile": "",
        "upgrade_catalog": {
            "schema_version": 1,
            "mise_release_age": "1d",
            "targets": [
                {
                    "layer": "mise",
                    "id": "gh",
                    "backend_id": "aqua:cli/cli",
                    "kind": "cli",
                    "policy": "latest",
                    "requested": "latest",
                    "aliases": ["aqua:cli/cli", "cli"],
                    "description": "GitHub CLI",
                },
                {
                    "layer": "mise",
                    "id": "stylua",
                    "backend_id": "aqua:JohnnyMorganz/StyLua",
                    "kind": "cli",
                    "policy": "latest",
                    "requested": "latest",
                    "aliases": ["StyLua"],
                    "description": "Lua formatter",
                },
                {
                    "layer": "mise",
                    "id": "dotfiles",
                    "backend_id": "github:xiaosq2000/dotfiles",
                    "kind": "cli",
                    "policy": "exact",
                    "requested": "0.13.1",
                    "aliases": [],
                    "description": "dotfiles",
                },
                {
                    "layer": "mise",
                    "id": "sheldon",
                    "backend_id": "aqua:rossmacarthur/sheldon",
                    "kind": "cli",
                    "policy": "latest",
                    "requested": "latest",
                    "aliases": [],
                    "description": "Zsh plugin manager",
                },
                {
                    "layer": "pixi",
                    "id": "mise",
                    "backend_id": "mise",
                    "kind": "env",
                    "policy": "latest",
                    "requested": "*",
                    "channels": ["conda-forge"],
                    "git": False,
                    "aliases": [],
                    "description": "pixi global environment",
                },
                {
                    "layer": "pixi",
                    "id": "ffmpeg",
                    "backend_id": "ffmpeg",
                    "kind": "env",
                    "policy": "latest",
                    "requested": "*",
                    "channels": ["conda-forge"],
                    "git": False,
                    "aliases": ["ffprobe"],
                    "description": "pixi global environment",
                },
                {
                    "layer": "pixi",
                    "id": "git-tool",
                    "backend_id": "git-tool",
                    "kind": "env",
                    "policy": "latest",
                    "requested": "*",
                    "channels": ["conda-forge"],
                    "git": True,
                    "aliases": [],
                    "description": "git pixi global environment",
                },
                {
                    "layer": "fetch",
                    "id": "kitty",
                    "backend_id": "kitty",
                    "kind": "app",
                    "policy": "latest",
                    "requested": "latest",
                    "aliases": ["kitten"],
                    "description": "fetch app",
                },
                {
                    "layer": "fetch",
                    "id": "fira",
                    "backend_id": "fira",
                    "kind": "font",
                    "policy": "latest",
                    "requested": "latest",
                    "aliases": [],
                    "description": "fetch font",
                },
                {
                    "layer": "sheldon",
                    "id": "alpha",
                    "backend_id": "alpha",
                    "kind": "zsh",
                    "policy": "latest",
                    "requested": "HEAD",
                    "aliases": [],
                    "description": "alpha plugin",
                },
                {
                    "layer": "sheldon",
                    "id": "beta",
                    "backend_id": "beta",
                    "kind": "zsh",
                    "policy": "latest",
                    "requested": "HEAD",
                    "aliases": [],
                    "description": "beta plugin",
                },
            ],
            "groups": {
                "mise": {
                    "description": "All mise items",
                    "members": [
                        "mise:gh",
                        "mise:stylua",
                        "mise:dotfiles",
                        "mise:sheldon",
                    ],
                },
                "pixi": {
                    "description": "All pixi items",
                    "members": ["pixi:mise", "pixi:ffmpeg", "pixi:git-tool"],
                },
                "fetch": {
                    "description": "All fetch items",
                    "members": ["fetch:kitty", "fetch:fira"],
                },
                "sheldon": {
                    "description": "All sheldon items",
                    "members": ["sheldon:alpha", "sheldon:beta"],
                },
                "fonts": {"description": "Fonts", "members": ["fetch:fira"]},
                "agents": {
                    "description": "Agents",
                    "members": ["mise:gh", "fetch:kitty"],
                },
            },
        },
    }
    (cfg_dir / "reconcile.json").write_text(
        json.dumps(reconcile_cfg, indent=2), encoding="utf-8"
    )

    # Initial fetch lock
    lock_file = state_dir / "downloads.lock.json"
    lock_file.write_text(
        json.dumps(
            {
                "resources": {
                    "kitty": {"version": "v0.40.0", "sha256": "aaa111"},
                    "fira": {"version": "v1.0", "sha256": "bbb222"},
                }
            }
        ),
        encoding="utf-8",
    )

    # State file for fake mise versions
    mise_state = tmp / "mise_versions.json"
    mise_state.write_text(
        json.dumps(
            {
                "aqua:cli/cli": "2.60.0",
                "aqua:JohnnyMorganz/StyLua": "2.0.0",
                "github:xiaosq2000/dotfiles": "0.13.1",
                "aqua:unmanaged/extra": "1.0.0",
            }
        ),
        encoding="utf-8",
    )

    # Fake mise
    _write_exec(
        bin_dir / "mise",
        f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

LOG = Path({str(log_file)!r})
STATE = Path({str(mise_state)!r})

def log(argv):
    with LOG.open("a") as fh:
        fh.write(json.dumps({{
            "tool": "mise",
            "argv": argv,
            "age": os.environ.get("MISE_MINIMUM_RELEASE_AGE"),
            "batch": os.environ.get("DOTFILES_UPGRADE_BATCH"),
        }}) + "\\n")

args = sys.argv[1:]
log(args)
vers = json.loads(STATE.read_text())

if args and args[0] == "ls":
    if os.environ.get("TEST_MISE_LS_FAIL") == "1":
        sys.exit(1)
    out = {{k: [{{"version": v, "active": True}}] for k, v in vers.items()}}
    print(json.dumps(out))
    sys.exit(0)

if args and args[0] == "outdated":
    if os.environ.get("TEST_MISE_OUTDATED_FAIL") == "1":
        sys.stderr.write("network error contacting registry\\n")
        sys.exit(1)
    if os.environ.get("TEST_MISE_UP_TO_DATE") == "1":
        print("{{}}")
        sys.exit(0)
    is_bump = "--bump" in args
    age0 = os.environ.get("MISE_MINIMUM_RELEASE_AGE") == "0"
    explicit = [a for a in args[1:] if not a.startswith("-")]
    out = {{}}
    def want(k):
        return not explicit or k in explicit
    if want("aqua:cli/cli") and vers["aqua:cli/cli"] == "2.60.0":
        out["aqua:cli/cli"] = {{"name": "aqua:cli/cli", "current": "2.60.0", "latest": "2.61.0", "requested": "latest"}}
    if age0 and want("aqua:JohnnyMorganz/StyLua") and vers["aqua:JohnnyMorganz/StyLua"] == "2.0.0":
        out["aqua:JohnnyMorganz/StyLua"] = {{"name": "aqua:JohnnyMorganz/StyLua", "current": "2.0.0", "latest": "2.1.0", "requested": "latest"}}
    if is_bump and want("github:xiaosq2000/dotfiles"):
        out["github:xiaosq2000/dotfiles"] = {{"name": "github:xiaosq2000/dotfiles", "current": "0.13.1", "latest": "0.14.0", "requested": "0.13.1"}}
    # Unmanaged tool only appears if caller did not bound backends
    if not explicit and vers.get("aqua:unmanaged/extra") == "1.0.0":
        out["aqua:unmanaged/extra"] = {{"name": "aqua:unmanaged/extra", "current": "1.0.0", "latest": "2.0.0", "requested": "latest"}}
    print(json.dumps(out))
    sys.exit(0)

if args and args[0] == "upgrade":
    ready_path = os.environ.get("TEST_MISE_BARRIER_READY")
    if ready_path:
        import time
        marker_path = Path(os.environ["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
        snap = {{
            "pid": os.getpid(),
            "exists": marker_path.is_file(),
            "content": json.loads(marker_path.read_text()) if marker_path.is_file() else None,
        }}
        tmp_ready = Path(ready_path + ".tmp")
        tmp_ready.write_text(json.dumps(snap))
        tmp_ready.replace(ready_path)
        time.sleep(30)
        sys.exit(0)
    if os.environ.get("TEST_MISE_APPLY_FAIL"):
        sys.stderr.write("installer: unknown flag --something")
        sys.exit(1)
    targets = [a for a in args[1:] if not a.startswith("-")]
    for t in targets:
        if t == "aqua:cli/cli":
            vers[t] = "2.61.0"
        elif t == "aqua:JohnnyMorganz/StyLua":
            vers[t] = "2.1.0"
    STATE.write_text(json.dumps(vers))
    sys.exit(0)

if args and args[0] == "reshim":
    sys.exit(0)

sys.exit(0)
""",
    )

    # Fake pixi
    pixi_state = tmp / "pixi_versions.json"
    pixi_state.write_text(
        json.dumps(
            {
                "mise": "2026.1.0",
                "ffmpeg": "7.0.0",
                "git-tool": "0.1.0",
                "stray-env": "1.0.0",
            }
        ),
        encoding="utf-8",
    )
    _write_exec(
        bin_dir / "pixi",
        f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

LOG = Path({str(log_file)!r})
STATE = Path({str(pixi_state)!r})
FAIL_JSON = {pixi_fail_json!r} or os.environ.get("TEST_PIXI_FAIL_JSON")

args = sys.argv[1:]
with LOG.open("a") as fh:
    fh.write(json.dumps({{"tool": "pixi", "argv": args, "batch": os.environ.get("DOTFILES_UPGRADE_BATCH")}}) + "\\n")

vers = json.loads(STATE.read_text())

if args[:3] == ["global", "list", "--json"]:
    if FAIL_JSON:
        sys.stderr.write("error: unexpected argument '--json'\\n")
        sys.exit(2)
    out = {{"envs": {{k: {{"dependencies": {{k: v}}}} for k, v in vers.items()}}}}
    print(json.dumps(out))
    sys.exit(0)

if args[:2] == ["info", "--json"]:
    if FAIL_JSON:
        sys.exit(2)
    print(json.dumps({{"platform": "linux-64"}}))
    sys.exit(0)

if args and args[0] == "search":
    pkg = args[1]
    if os.environ.get("TEST_PIXI_FAIL_PKG") == pkg:
        sys.stderr.write("network timeout\\n")
        sys.exit(1)
    if os.environ.get("TEST_PIXI_UP_TO_DATE") == "1":
        print(f"Package   {{pkg}}\\nVersion   {{vers.get(pkg, '1.0.0')}}\\nSize      1.2 MiB\\n")
        sys.exit(0)
    nxt = "2026.2.0" if pkg == "mise" else ("7.1.0" if pkg == "ffmpeg" else "2.0.0")
    print(f'''Package   {{pkg}}
Version   {{nxt}}
Size      12.5 MiB
Timestamp 2026-01-10 12:00:00 UTC

Other Versions (5)
Version   Build
1.0.0     h1234
''')
    sys.exit(0)

if args[:2] == ["global", "update"]:
    targets = args[2:]
    for t in targets:
        if t == "mise":
            vers[t] = "2026.2.0"
        elif t == "ffmpeg":
            vers[t] = "7.1.0"
        elif t == "git-tool":
            vers[t] = "0.2.0"
    STATE.write_text(json.dumps(vers))
    sys.exit(0)
sys.exit(0)
""",
    )

    # Fake dotfiles-fetch
    _write_exec(
        libexec / "dotfiles-fetch",
        f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

LOG = Path({str(log_file)!r})
LOCK = Path({str(lock_file)!r})

args = sys.argv[1:]
with LOG.open("a") as fh:
    fh.write(json.dumps({{"tool": "dotfiles-fetch", "argv": args, "batch": os.environ.get("DOTFILES_UPGRADE_BATCH")}}) + "\\n")

if args and args[0] == "outdated":
    ids = [a for a in args[1:] if not a.startswith("-")]
    lock = json.loads(LOCK.read_text())["resources"]
    items = []
    errors = []
    if os.environ.get("TEST_FETCH_UP_TO_DATE") != "1":
        if (not ids or "kitty" in ids) and lock["kitty"]["version"] == "v0.40.0":
            items.append({{
                "id": "kitty",
                "current": "v0.40.0",
                "latest": "v0.41.0",
                "pinned": None,
                "status": "outdated",
                "kind": "app",
                "size": 52428800,
                "published_at": "2026-01-15T12:00:00Z",
                "release_url": "https://github.com/kovidgoyal/kitty/releases/tag/v0.41.0",
            }})
        if (not ids or "fira" in ids) and os.environ.get("TEST_FETCH_FAIL_FIRA") == "1":
            errors.append({{"id": "fira", "error": "HTTP 503"}})
    payload = {{"checked": len(ids) if ids else 2, "failed": len(errors), "items": items, "errors": errors}}
    print(json.dumps(payload))
    sys.exit(1 if errors else 0)

if args and args[0] == "update":
    ready_path = os.environ.get("TEST_FETCH_BARRIER_READY")
    if ready_path:
        import time
        marker_path = Path(os.environ["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
        snap = {{
            "pid": os.getpid(),
            "exists": marker_path.is_file(),
            "content": json.loads(marker_path.read_text()) if marker_path.is_file() else None,
        }}
        tmp_ready = Path(ready_path + ".tmp")
        tmp_ready.write_text(json.dumps(snap))
        tmp_ready.replace(ready_path)
        time.sleep(30)
        sys.exit(0)
    ids = args[1:]
    lock = json.loads(LOCK.read_text())
    if os.environ.get("TEST_FETCH_NOOP_UPDATE") == "1":
        # Validator-only backfill (etag changed, version & sha256 identical) -> still a true no-op!
        for i in ids:
            if i == "kitty":
                lock["resources"]["kitty"]["etag"] = '"etag-v1"'
        LOCK.write_text(json.dumps(lock))
        sys.exit(0)
    reinstall_sha = os.environ.get("TEST_FETCH_SAME_VERSION_REINSTALL")
    if reinstall_sha:
        # Same version, changed archive sha256 -> MUST trigger reconcile!
        for i in ids:
            if i == "kitty":
                lock["resources"]["kitty"]["sha256"] = f"reinstalled-{{reinstall_sha}}"
        LOCK.write_text(json.dumps(lock))
        sys.exit(0)
    for i in ids:
        if i == "kitty":
            lock["resources"]["kitty"]["version"] = "v0.41.0"
            lock["resources"]["kitty"]["sha256"] = "ddd444"
    LOCK.write_text(json.dumps(lock))
    sys.exit(0)
sys.exit(0)
""",
    )

    # Fake sheldon
    _write_exec(
        bin_dir / "sheldon",
        f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

LOG = Path({str(log_file)!r})
args = sys.argv[1:]
with LOG.open("a") as fh:
    fh.write(json.dumps({{"tool": "sheldon", "argv": args, "batch": os.environ.get("DOTFILES_UPGRADE_BATCH")}}) + "\\n")
sys.exit(0)
""",
    )

    # STRICT fake dotfiles-reconcile enforcing production `--trigger upgrade --layers <csv> --json` contract!
    _write_exec(
        libexec / "dotfiles-reconcile",
        f"""#!/usr/bin/env python3
import argparse, json, os, sys
from pathlib import Path

LOG = Path({str(log_file)!r})
args = sys.argv[1:]
with LOG.open("a") as fh:
    fh.write(json.dumps({{
        "tool": "dotfiles-reconcile",
        "argv": args,
        "batch": os.environ.get("DOTFILES_UPGRADE_BATCH"),
    }}) + "\\n")

parser = argparse.ArgumentParser()
parser.add_argument("--trigger", required=True, choices=("upgrade",))
parser.add_argument("--layers", required=True)
parser.add_argument("--json", action="store_true")
parsed = parser.parse_args(args)

mode = os.environ.get("TEST_RECONCILE_MODE", "ok")
if mode == "fail":
    print(json.dumps({{"status": "error", "trigger": parsed.trigger, "domains": {{}}, "actions": []}}))
    sys.exit(1)
if mode == "deferred":
    print(json.dumps({{
        "status": "deferred",
        "trigger": parsed.trigger,
        "domains": {{"integrations": {{"status": "deferred", "summary": "zotero running", "actions": [], "issues": []}}}},
        "actions": [],
    }}))
    sys.exit(0)
if mode == "empty_stdout":
    sys.exit(0)
if mode == "empty_json":
    print(json.dumps({{}}))
    sys.exit(0)
if mode == "garbage":
    print("not valid json {{{{")
    sys.exit(0)
print(json.dumps({{
    "status": "ok",
    "trigger": parsed.trigger,
    "domains": {{"integrations": {{"status": "ok", "summary": "synced", "actions": ["herdr refreshed"], "issues": []}}}},
    "actions": ["herdr refreshed"],
}}))
sys.exit(0)
""",
    )

    # Fake dotfiles CLI (doctor)
    _write_exec(
        bin_dir / "dotfiles",
        f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

LOG = Path({str(log_file)!r})
args = sys.argv[1:]
with LOG.open("a") as fh:
    fh.write(json.dumps({{
        "tool": "dotfiles",
        "argv": args,
        "batch": os.environ.get("DOTFILES_UPGRADE_BATCH"),
    }}) + "\\n")
mode = os.environ.get("TEST_DOCTOR_MODE", "ok")
if mode == "warn":
    print(json.dumps({{"status": "warn", "issues": [{{"severity": "warn", "message": "sample warning"}}]}}))
    sys.exit(0)
if mode == "error":
    print(json.dumps({{"status": "error", "issues": [{{"severity": "error", "message": "sample error"}}]}}))
    sys.exit(1)
print(json.dumps({{"status": "ok", "issues": []}}))
sys.exit(0)
""",
    )


    env = {
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(data_dir),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "XDG_CACHE_HOME": str(cache_dir),
        "PATH": f"{bin_dir}:/usr/bin:/bin",
        "DOTFILES_UPGRADE_GITHUB_API": "off",
        "DOTFILES_UPGRADE_CACHE_TTL": "300",
        "PYTHONDONTWRITEBYTECODE": "1",
    }
    paths = {
        "libexec": libexec,
        "alpha_work": alpha_work,
        "alpha_dir": alpha_dir,
        "beta_work": beta_work,
        "beta_dir": beta_dir,
        "reconcile_json": cfg_dir / "reconcile.json",
    }
    return env, log_file, paths


def _read_log(log_file: Path) -> list[dict]:
    if not log_file.is_file():
        return []
    return [
        json.loads(line)
        for line in log_file.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def _run(
    args: list[str], env: dict[str, str], stdin_text: str = ""
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        _cmd(env) + args,
        env=env,
        input=stdin_text,
        text=True,
        capture_output=True,
        check=False,
    )


def _picker(env, args, keys, before_approval=None):
    master_fd, slave_fd = pty.openpty()
    fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    saved_lflag = termios.tcgetattr(slave_fd)[3]
    assert (saved_lflag & termios.ICANON) and (saved_lflag & termios.ECHO)
    try:
        env_use = {**env, "TERM": "xterm-256color"}
        proc = subprocess.Popen(
            [*_cmd(env), "-i", *args],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            env=env_use,
            close_fds=True,
        )
        captured = bytearray()
        deadline = time.monotonic() + 8.0
        answered_dsr = False
        sent_key = False
        while time.monotonic() < deadline:
            rlist, _, _ = select.select([master_fd], [], [], 0.05)
            if rlist:
                try:
                    chunk = os.read(master_fd, 4096)
                    if not chunk:
                        break
                    captured.extend(chunk)
                except OSError:
                    break
            if not answered_dsr and b"\x1b[6n" in captured:
                os.write(master_fd, b"\x1b[10;1R")
                answered_dsr = True
            if not sent_key and b"Select Upgrades" in captured:
                if before_approval:
                    before_approval()
                os.write(master_fd, keys)
                sent_key = True
            if proc.poll() is not None:
                break
        rc = proc.wait(timeout=5)
        after_lflag = termios.tcgetattr(slave_fd)[3]
        assert (after_lflag & termios.ICANON) and (after_lflag & termios.ECHO), (
            "PTY termios ICANON/ECHO not restored after Ratatui exit!"
        )
        assert answered_dsr and sent_key, captured
        return rc, captured.decode(errors="replace")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        for fd in (slave_fd, master_fd):
            try:
                os.close(fd)
            except OSError:
                pass


def test_release_credentials_stay_on_official_api() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, _, _ = _make_sandbox(Path(td))
        log = Path(td) / "requests"
        _write_exec(
            Path(env["HOME"]) / ".local/bin/curl",
            f"""#!/usr/bin/env python3
import json, os, sys
assert sys.argv[1] == "-q" and "--location" not in sys.argv and "-L" not in sys.argv
assert "GH_TOKEN" not in os.environ and "GITHUB_TOKEN" not in os.environ
assert "fixture" not in str(sys.argv)
with open({str(log)!r}, "a") as out:
    print(json.dumps([sys.argv[-1], sys.stdin.read().strip()]), file=out)
print(json.dumps({{"name": "test", "body": "notes", "published_at": "2026-01-01"}}))
""",
        )
        for base, trusted in (
            ("https://api.github.com", True),
            ("https://api.github.com:443", True),
            ("http://api.github.com", False),
            ("https://api.github.com:8443", False),
            ("https://api.github.com.example.org", False),
            ("http://127.0.0.1:8080", False),
        ):
            log.unlink(missing_ok=True)
            settings = env | {
                "DOTFILES_GITHUB_API": base,
                "GH_TOKEN": "fixture",
                "DOTFILES_UPGRADE_GITHUB_API": "on",
            }
            result = _run(["--refresh", "--changelog", "gh", "--json"], settings)
            assert json.loads(result.stdout)["body"] == "notes", result
            requests = [json.loads(line) for line in log.read_text().splitlines()]
            assert len(requests) == 1
            for url, header in requests:
                assert url.startswith(base + "/repos/cli/cli/releases/tags/")
                assert header == ("Authorization: Bearer fixture" if trusted else ""), (
                    base
                )


def test_catalog_and_authoritative_bounds() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log_file, paths = _make_sandbox(Path(td))
        catalog = json.loads(_run(["--list-targets", "--json"], env).stdout)
        assert catalog["catalog_source"] == str(paths["reconcile_json"])
        assert catalog["mise_release_age"] == "1d"
        assert not log_file.exists()

        def probe(*args):
            result = _run([*args, "-n", "--json"], env)
            assert result.returncode == 0, result.stderr
            return json.loads(result.stdout)

        assert set(probe()["probes"]) == {"mise", "pixi", "fetch", "sheldon"}
        bare = probe("mise")["filter"]
        assert bare["layers"] == ["pixi"] and any("@mise" in n for n in bare["notices"])
        assert probe("@agents", "-x", "kitty")["filter"]["layers"] == ["mise"]
        aliases = probe("ffprobe", "kitten")["probes"]
        assert {i["key"] for p in aliases.values() for i in p["items"]} == {
            "pixi:ffmpeg",
            "fetch:kitty",
        }
        assert "kitty" in _run(["kittyy", "-n"], env).stderr

        # Stray lock-only sheldon plugin (`beta` in plugins.lock, NOT in compiled catalog) MUST NOT be enrolled!
        rec = json.loads(paths["reconcile_json"].read_text())
        rec["upgrade_catalog"]["targets"] = [
            t
            for t in rec["upgrade_catalog"]["targets"]
            if not (t["layer"] == "sheldon" and t["id"] == "beta")
        ]
        rec["upgrade_catalog"]["groups"]["sheldon"]["members"] = ["sheldon:alpha"]
        paths["reconcile_json"].write_text(json.dumps(rec))
        assert [
            it["id"] for it in probe("--only", "sheldon")["probes"]["sheldon"]["items"]
        ] == ["alpha"]
        excluded = _run(["--only", "sheldon", "-x", "@sheldon", "-n"], env)
        assert excluded.returncode == 2 and "excluded" in excluded.stderr

        # Empty authoritative catalog (e.g. `container`) with populated backends -> 0 updates, 0 mutations!
        rec["upgrade_catalog"]["targets"] = []
        rec["upgrade_catalog"]["groups"] = {}
        paths["reconcile_json"].write_text(json.dumps(rec))
        log_file.unlink(missing_ok=True)
        empty_res = _run(["--yes", "--refresh", "--no-doctor", "--json"], env)
        assert empty_res.returncode == 0, empty_res.stderr
        empty_data = json.loads(empty_res.stdout)
        assert empty_data["status"] == "noop"
        assert empty_data["results"] == []
        assert _read_log(log_file) == [], (
            f"empty container catalog must not touch backends: {_read_log(log_file)}"
        )


def test_cli_validation_and_option_terminator() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log_file, _ = _make_sandbox(Path(td))
        assert _run(["-i", "-y"], env).returncode == 2
        assert _run(["--json", "-v", "--dry-run"], env).returncode == 2
        assert _run(["--json"], env).returncode == 2
        # `-- --yes` MUST remain a positional target (unknown target), NEVER auto-approve!
        pos_yes = _run(["--", "--yes"], env)
        assert pos_yes.returncode == 2, pos_yes.stderr
        assert "unknown target" in pos_yes.stderr.lower()
        assert not any(e["argv"][:1] == ["upgrade"] for e in _read_log(log_file))

        # Intermixed flags + positional targets work (`gh -x @fonts kitty`)
        res = _run(["gh", "-x", "@fonts", "kitty", "--dry-run", "--json"], env)
        assert res.returncode == 0, res.stderr
        data = json.loads(res.stdout)
        assert data["filter"]["layers"] == ["mise", "fetch"]
        lt = _run(["--list-targets", "--json"], env)
        assert lt.returncode == 0
        assert "agents" in json.loads(lt.stdout)["groups"]


def test_picker_approval_and_production_reconcile_contract() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log_file, _ = _make_sandbox(Path(td))
        for cancel in (b"q", b"\x03", b"a\r"):
            assert _picker(env, ["--only", "mise"], cancel)[0] == 0
        assert not any(e["argv"][:1] == ["upgrade"] for e in _read_log(log_file))
        assert not any(e["tool"] == "dotfiles" for e in _read_log(log_file))
        rc, out = _picker(env, ["--only", "mise"], b"c\r")
        assert rc == 0, out

        logs = _read_log(log_file)
        mise_upgrades = [
            e for e in logs if e["tool"] == "mise" and e["argv"][:1] == ["upgrade"]
        ]
        assert len(mise_upgrades) == 2, (
            f"expected 2 partitioned mise upgrades, got {mise_upgrades}"
        )
        normal_call = next(c for c in mise_upgrades if "aqua:cli/cli" in c["argv"])
        cd_call = next(
            c for c in mise_upgrades if "aqua:JohnnyMorganz/StyLua" in c["argv"]
        )
        assert normal_call["age"] != "0", (
            f"normal call leaked cooldown bypass: {normal_call}"
        )
        assert cd_call["age"] == "0", (
            f"cooldown call missing MISE_MINIMUM_RELEASE_AGE=0: {cd_call}"
        )
        assert normal_call["batch"] == "1" and cd_call["batch"] == "1"

        # Verify strict production `dotfiles-reconcile --trigger upgrade --layers mise --json`
        rec_calls = [e for e in logs if e["tool"] == "dotfiles-reconcile"]
        assert len(rec_calls) == 1
        assert rec_calls[0]["argv"] == [
            "--trigger",
            "upgrade",
            "--layers",
            "mise",
            "--json",
        ], rec_calls
        assert rec_calls[0]["batch"] is None
        assert not (
            Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
        ).exists()


def test_pixi_fallback_preserves_exclusions_and_rolling_opt_in() -> None:
    """P0 + P1 (#10): pixi fallback preserves exclusions AND never auto-selects git/rolling envs."""
    with tempfile.TemporaryDirectory() as td:
        env, log_file, _ = _make_sandbox(Path(td), pixi_fail_json=True)
        # Ordinary --yes with -x ffmpeg: MUST update ONLY `mise`, NEVER `ffmpeg` or `git-tool`!
        res = _run(
            ["--only", "pixi", "-x", "ffmpeg", "--yes", "--no-doctor", "--json"], env
        )
        assert res.returncode == 0, res.stderr
        data = json.loads(res.stdout)
        pixi_items = {it["id"]: it for it in data["probes"]["pixi"]["items"]}
        assert set(pixi_items) == {"mise", "git-tool"}, pixi_items
        assert pixi_items["mise"]["default_selected"] is True
        assert (
            pixi_items["git-tool"]["status"] == "rolling"
            and pixi_items["git-tool"]["default_selected"] is False
        )

        updates = [
            e
            for e in _read_log(log_file)
            if e["tool"] == "pixi" and e["argv"][:2] == ["global", "update"]
        ]
        assert len(updates) == 1 and updates[0]["argv"] == [
            "global",
            "update",
            "mise",
        ], updates

        # With --check-rolling, git-tool IS selected
        log_file.unlink(missing_ok=True)
        res2 = _run(
            [
                "--only",
                "pixi",
                "-x",
                "ffmpeg",
                "--check-rolling",
                "--refresh",
                "--yes",
                "--no-doctor",
                "--json",
            ],
            env,
        )
        assert res2.returncode == 0, res2.stderr
        updates2 = [
            e
            for e in _read_log(log_file)
            if e["tool"] == "pixi" and e["argv"][:2] == ["global", "update"]
        ]
        assert updates2[0]["argv"] == ["global", "update", "git-tool", "mise"], updates2


def test_sheldon_never_widens_and_pins_planned_commit() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log_file, paths = _make_sandbox(
            Path(td), detached_sheldon=True, beta_advance=False
        )

        def head(name):
            return subprocess.check_output(
                ["git", "-C", paths[name], "rev-parse", "HEAD"], text=True
            ).strip()

        beta_before = head("beta_dir")
        rc, out = _picker(
            env,
            ["--only", "sheldon"],
            b"\r",
            lambda: _push_commit(paths["beta_work"], "v2-unapproved", "# unapproved\n"),
        )
        assert rc == 0 and head("alpha_dir") == head("alpha_work"), out
        assert head("beta_dir") == beta_before
        assert [e["argv"] for e in _read_log(log_file) if e["tool"] == "sheldon"] == [
            ["--non-interactive", "lock"]
        ]

        rc, out = _picker(
            env,
            ["sheldon:beta", "--refresh"],
            b"\r",
            lambda: _push_commit(paths["beta_work"], "v3-stale", "# stale\n"),
        )
        assert rc == 1 and "stale plan" in out and head("beta_dir") == beta_before, out
        log_file.unlink(missing_ok=True)
        rc, out = _picker(
            env,
            ["sheldon:beta", "--refresh"],
            b"\r",
            lambda: paths["beta_dir"].rename(Path(td) / "moved"),
        )
        assert rc == 1 and not log_file.exists(), out


def test_noop_deferred_reconcile_fail_closed_marker_and_lock() -> None:
    """P0 + P1 (#7, #8): no-op never reconciles; deferred keeps marker; symlinked marker fails closed; lock excludes."""
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        env, log_file, _ = _make_sandbox(tmp)

        # 1. Non-interactive EOF aborts with exit 1 & ZERO mutations
        assert _run(["--only", "mise"], env, stdin_text="").returncode == 1
        assert not any(e["argv"][:1] == ["upgrade"] for e in _read_log(log_file))
        assert not any(e["tool"] == "dotfiles-reconcile" for e in _read_log(log_file))

        # 2. Confirmed no-change fetch update (validator-only etag backfill) does NOT trigger mutating reconcile
        log_file.unlink(missing_ok=True)
        noop_fetch = _run(
            ["fetch:kitty", "--yes", "--refresh", "--no-doctor"],
            {**env, "TEST_FETCH_NOOP_UPDATE": "1"},
        )
        assert noop_fetch.returncode == 0
        assert not any(
            e["tool"] == "dotfiles-reconcile" for e in _read_log(log_file)
        ), _read_log(log_file)
        assert not (
            Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
        ).exists()

        # 2b. Same-version fetch payload reinstall (sha256 changed, version unchanged) MUST trigger reconcile!
        log_file.unlink(missing_ok=True)
        reinstall_fetch = _run(
            ["fetch:kitty", "--yes", "--refresh", "--no-doctor"],
            {**env, "TEST_FETCH_SAME_VERSION_REINSTALL": "1"},
        )
        assert reinstall_fetch.returncode == 0, reinstall_fetch.stderr
        rec_after_reinstall = [
            e for e in _read_log(log_file) if e["tool"] == "dotfiles-reconcile"
        ]
        assert len(rec_after_reinstall) == 1 and rec_after_reinstall[0]["argv"] == [
            "--trigger",
            "upgrade",
            "--layers",
            "fetch",
            "--json",
        ], rec_after_reinstall

        # 3. Deferred reconcile (exit 0, status="deferred") KEEPS upgrade-pending.json intact (both normal & `-v`)!
        marker = Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
        def_res = _run(
            ["mise:gh", "--yes", "--refresh", "--no-doctor", "--json"],
            {**env, "TEST_RECONCILE_MODE": "deferred"},
        )
        assert def_res.returncode == 0, def_res.stderr
        def_data = json.loads(def_res.stdout)
        assert def_data["reconcile"]["status"] == "deferred"
        assert marker.is_file() and "mise" in json.loads(marker.read_text())["layers"]

        # 3b. Verbose mode (`-v`) MUST ALSO preserve deferred status and keep `upgrade-pending.json`!
        marker.unlink(missing_ok=True)
        def_v = _run(
            ["fetch:kitty", "--yes", "--refresh", "--no-doctor", "-v"],
            {
                **env,
                "TEST_RECONCILE_MODE": "deferred",
                "TEST_FETCH_SAME_VERSION_REINSTALL": "2",
            },
        )
        assert def_v.returncode == 0, def_v.stderr
        assert (
            marker.is_file() and "fetch" in json.loads(marker.read_text())["layers"]
        ), (
            "verbose mode lost deferred reconcile status and deleted upgrade-pending.json!"
        )

        # 3c. Missing/unrecognized reconcile status (`{}` with exit 0) MUST fail closed (exit 1, error) & keep `upgrade-pending.json`!
        marker.unlink(missing_ok=True)
        empty_rec = _run(
            ["fetch:kitty", "--yes", "--refresh", "--no-doctor", "--json"],
            {
                **env,
                "TEST_RECONCILE_MODE": "empty_json",
                "TEST_FETCH_SAME_VERSION_REINSTALL": "3",
            },
        )
        assert empty_rec.returncode == 1, empty_rec.stderr
        assert json.loads(empty_rec.stdout)["reconcile"]["status"] == "error"
        assert (
            marker.is_file() and "fetch" in json.loads(marker.read_text())["layers"]
        ), "unconfirmed `{}` reconcile JSON cleared upgrade-pending.json!"

        # 4. Fail-closed breadcrumb (#8a): symlinked upgrade-pending.json MUST block mutation BEFORE calling mise!
        marker.unlink(missing_ok=True)
        victim = tmp / "victim.txt"
        victim.write_text("SAFE\n")
        marker.symlink_to(victim)
        log_file.unlink(missing_ok=True)
        bad_res = _run(["fetch:kitty", "--yes", "--refresh", "--no-doctor"], env)
        assert bad_res.returncode == 1
        assert victim.read_text() == "SAFE\n"
        assert not any(
            e["tool"] == "dotfiles-fetch" and e["argv"][:1] == ["update"]
            for e in _read_log(log_file)
        )
        marker.unlink()
        # Interoperate with the per-UID lock held by another process.
        lock = Path(f"/tmp/dotfiles-{os.getuid()}/upgrade.lock")
        with lock.open("r+") as guard:
            fcntl.lockf(guard, fcntl.LOCK_EX)
            with subprocess.Popen(
                [*_cmd(env), "--recover", "--json"], env=env, stdout=subprocess.PIPE
            ) as proc:
                try:
                    proc.wait(timeout=0.25)
                    raise AssertionError("recovery bypassed the lock")
                except subprocess.TimeoutExpired:
                    fcntl.lockf(guard, fcntl.LOCK_UN)
                assert proc.wait(timeout=5) == 0


def test_explicit_recovery_without_new_upgrades() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log, _ = _make_sandbox(Path(td))
        marker = Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
        args = ["mise:gh", "--yes", "--refresh", "--no-doctor", "--json"]
        deferred = {**env, "TEST_RECONCILE_MODE": "deferred"}
        assert (
            json.loads(_run(args, deferred).stdout)["reconcile"]["status"] == "deferred"
        )
        original = marker.read_bytes()
        log.unlink()
        # A normal no-op or dry run must never silently approve recovery.
        assert json.loads(_run(args, env).stdout)["status"] == "noop"
        assert _run(["--dry-run", "--refresh", "mise:gh"], env).returncode == 0
        assert not any(e["tool"] == "dotfiles-reconcile" for e in _read_log(log))
        log.unlink()
        for bad in ("--yes", "--dry-run", "-i", "mise:gh", "--list-targets"):
            assert _run(["--recover", bad], env).returncode == 2
        assert not log.exists() and marker.read_bytes() == original

        retry = ["--recover", "--json"]
        res = _run(retry, deferred)
        assert (
            res.returncode == 1
            and json.loads(res.stdout)["reconcile"]["status"] == "deferred"
        ), res.stderr
        assert marker.exists()
        res = _run(retry, env)
        assert (
            res.returncode == 0
            and json.loads(res.stdout)["reconcile"]["status"] == "ok"
        )
        assert not marker.exists()
        assert json.loads(_run(retry, env).stdout)["status"] == "noop"
        assert [(e["tool"], e["argv"]) for e in _read_log(log)] == [
            (
                "dotfiles-reconcile",
                ["--trigger", "upgrade", "--layers", "mise", "--json"],
            )
        ] * 2

        log.unlink()
        for data in ("{", '{"schema_version": 1, "layers": ["unknown"]}'):
            marker.write_text(data)
            assert _run(retry, env).returncode != 0
            assert marker.read_text() == data and not log.exists()


def test_reject_stale_approval() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log, paths = _make_sandbox(Path(td))
        path = paths["reconcile_json"]
        manifest = json.loads(path.read_text())

        def change_catalog():
            cat = manifest["upgrade_catalog"]
            cat["targets"] = [t for t in cat["targets"] if t["id"] != "gh"]
            for group in cat["groups"].values():
                group["members"] = [m for m in group["members"] if m != "mise:gh"]
            path.write_text(json.dumps(manifest))

        rc, out = _picker(env, ["mise:gh"], b"\r", change_catalog)
        assert rc == 1 and "catalog changed" in out, out
        assert not any(e["argv"][:1] == ["upgrade"] for e in _read_log(log))
        assert not (
            Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
        ).exists()


def test_require_compiled_catalog() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log, paths = _make_sandbox(Path(td))
        path = paths["reconcile_json"]
        path.unlink()
        for data in (
            None,
            "{",
            "{}",
            '{"upgrade_catalog":{"schema_version":2,"targets":[]}}',
            '{"upgrade_catalog":{"schema_version":1,"targets":[{}],"groups":{}}}',
        ):
            if data is not None:
                path.write_text(data)
            res = _run(["--yes", "--no-doctor"], env)
            assert res.returncode != 0 and "dotfiles sync" in res.stderr, (
                data,
                res.stdout,
                res.stderr,
            )
            assert not log.exists()


def _network_hook(env):
    path = Path(env["XDG_CONFIG_HOME"]) / "dotfiles/hooks/network-cost"
    path.parent.mkdir(parents=True)
    for directory in path.parents[:3]:
        directory.chmod(0o755)
    return path


def test_network_cost() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, _, _ = _make_sandbox(Path(td))
        hook = _network_hook(env)

        def warning(**extra):
            res = _run(["--only", "mise", "--refresh", "--dry-run", "--json"], {**env, **extra})
            assert res.returncode == 0, res.stderr
            return json.loads(res.stdout).get("proxy_warning")

        proxy = {"HTTPS_PROXY": "http://127.0.0.1:1"}
        assert warning() is None
        assert "verify unmetered" in warning(**proxy)
        for status in ("direct", "metered"):
            payload = json.dumps({"status": status, "label": "\x1b[31mMobile\x1b[m\nlink"})
            _write_exec(hook, f"#!/bin/sh\nprintf '%s\\n' '{payload}'\n")
            if status == "direct":
                assert warning() is None
                assert "unset before large downloads" in warning(**proxy)
            else:
                assert "metered network route (Mobile link)" in warning()
        _write_exec(hook, """#!/bin/sh
echo '{"status":"metered","label":"cell","warning":"Use Wi-Fi"}'
""")
        assert warning() == "Use Wi-Fi"

        def invalid(reason):
            message = warning()
            assert message.startswith("network-cost hook invalid (") and reason in message, message
            assert "verify unmetered before large downloads" in message, message

        hook.chmod(0o600)
        invalid("not executable")
        hook.chmod(0o777)
        invalid("group/world-writable")
        hook.chmod(0o755)
        hook.parent.chmod(0o777)
        invalid("group/world-writable")
        hook.parent.chmod(0o755)
        hook.rename(hook.with_suffix(".sh"))
        hook.symlink_to(hook.with_suffix(".sh"))
        invalid("symlink")
        hook.unlink()
        _write_exec(hook, """#!/bin/sh
echo '{"status":"metered","label":"cell"}'
exit 1
""")
        invalid("exit code 1")
        for output in ("", "bad", '{"status":"unknown","label":"X"}'):
            _write_exec(hook, f"#!/bin/sh\necho '{output}'\n")
            invalid("invalid JSON")
            assert "verify unmetered" in warning(**proxy)
        _write_exec(hook, """#!/bin/sh
echo '{"status":"direct","label":" "}'
""")
        invalid("empty route label")
        _write_exec(hook, "#!/bin/sh\nhead -c 4097 /dev/zero\n")
        invalid("stdout exceeded")
        _write_exec(hook, "#!/bin/sh\nexec sleep 5\n")
        invalid("timed out")


def test_probe_errors_and_cache_race() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, _, _ = _make_sandbox(Path(td))
        fail = _run(
            ["--only", "mise", "--yes", "--refresh", "--no-doctor", "--json"],
            {**env, "TEST_MISE_OUTDATED_FAIL": "1"},
        )
        assert (
            fail.returncode == 1
            and json.loads(fail.stdout)["probes"]["mise"]["failed"] == 4
        )
        # A concurrent invalidation during a slow probe prevents stale writes.
        cache = Path(env["XDG_CACHE_HOME"]) / "dotfiles"
        cache.mkdir(exist_ok=True)
        _write_exec(
            Path(env["HOME"]) / ".local/bin/pixi",
            f"""#!/bin/sh
echo 42 > '{cache}/upgrade-probe.epoch'
exit 1
""",
        )
        assert _run(["-n", "--only", "pixi"], env).returncode == 0
        assert not (cache / "upgrade-probe.json").exists()
        env, log_file, _ = _make_sandbox(Path(td) / "second")
        # Subsequent `--only mise --yes` under catalog B MUST NOT reuse catalog A's cache or upgrade removed `gh`!
        tmp_dir = log_file.parent
        rec_path = Path(env["XDG_CONFIG_HOME"]) / "dotfiles/reconcile.json"
        orig_rec_text = rec_path.read_text(encoding="utf-8")
        rec_b = json.loads(orig_rec_text)
        rec_b["upgrade_catalog"]["targets"] = [
            t
            for t in rec_b["upgrade_catalog"]["targets"]
            if not (t["layer"] == "mise" and t["id"] == "gh")
        ]
        rec_b["upgrade_catalog"]["groups"]["mise"]["members"] = [
            m
            for m in rec_b["upgrade_catalog"]["groups"]["mise"]["members"]
            if m != "mise:gh"
        ]
        rec_b_file = tmp_dir / "reconcile-B.json"
        rec_b_file.write_text(json.dumps(rec_b), encoding="utf-8")

        hook = _network_hook(env)
        _write_exec(hook, f"""#!/bin/sh
cp '{rec_b_file}' '{rec_path}'
echo '{{"status":"direct","label":"local"}}'
""")
        r_probe_a = _run(
            ["--only", "mise", "--refresh", "--dry-run", "--json"], env
        )
        hook.unlink()
        assert json.loads(rec_path.read_text()) == rec_b
        assert r_probe_a.returncode == 0, r_probe_a.stderr
        assert any(
            it["id"] == "gh"
            for it in json.loads(r_probe_a.stdout)["probes"]["mise"]["items"]
        )

        # Now run `--only mise --yes` against catalog B (which removed `gh`): `gh` MUST NOT be upgraded!
        log_file.unlink(missing_ok=True)
        r_apply_b = _run(["--only", "mise", "--yes", "--no-doctor", "--json"], env)
        assert r_apply_b.returncode == 0, r_apply_b.stderr
        assert not any(
            e["tool"] == "mise"
            and e["argv"][:1] == ["upgrade"]
            and "aqua:cli/cli" in e["argv"]
            for e in _read_log(log_file)
        ), f"cache bypass upgraded removed target gh: {_read_log(log_file)}"
        rec_path.write_text(orig_rec_text, encoding="utf-8")

        # 4. Failure accounting + doctor warn/error exit semantics
        fail_env = {**env, "TEST_FETCH_FAIL_FIRA": "1", "TEST_PIXI_FAIL_PKG": "ffmpeg"}
        r_acc = _run(
            ["--only", "fetch,pixi", "--dry-run", "--refresh", "--json"], fail_env
        )
        d_acc = json.loads(r_acc.stdout)
        assert (
            d_acc["probes"]["fetch"]["failed"] == 1
            and d_acc["probes"]["fetch"]["up_to_date"] == 0
        )
        assert (
            d_acc["probes"]["pixi"]["failed"] == 1
            and d_acc["probes"]["pixi"]["up_to_date"] == 0
        )

        warn_doc = _run(
            ["--only", "mise", "--yes", "--refresh", "--json"],
            {**env, "TEST_MISE_UP_TO_DATE": "1", "TEST_DOCTOR_MODE": "warn"},
        )
        assert (
            warn_doc.returncode == 0
            and json.loads(warn_doc.stdout)["doctor"]["status"] == "warn"
        )
        err_doc = _run(
            ["--only", "mise", "--yes", "--refresh", "--json"],
            {**env, "TEST_MISE_UP_TO_DATE": "1", "TEST_DOCTOR_MODE": "error"},
        )
        assert (
            err_doc.returncode == 1
            and json.loads(err_doc.stdout)["doctor"]["status"] == "error"
        )

        # 5. Snapshot failure produces diff_available=False (never fabricates removals)
        sf = _run(
            ["mise:gh", "--yes", "--refresh", "--no-doctor", "--json"],
            {**env, "TEST_MISE_LS_FAIL": "1"},
        )
        assert sf.returncode == 0
        assert json.loads(sf.stdout)["results"][0]["diff_available"] is False


def test_cached_plan_and_public_report() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log, _ = _make_sandbox(Path(td))
        args = ["--dry-run", "--json"]
        result = _run(args, env)
        report = json.loads(result.stdout)
        assert report["schema_version"] == 2 and report["mode"] == "dry_run"
        assert report["exit_code"] == result.returncode == 0
        assert (
            not report["results"] and not report["doctor"] and not report["reconcile"]
        )
        assert set(report["probes"]) == {"mise", "pixi", "fetch", "sheldon"}
        items = {i["key"]: i for p in report["probes"].values() for i in p["items"]}
        assert {k for k, i in items.items() if i["default_selected"]} == {
            "mise:gh",
            "pixi:ffmpeg",
            "pixi:mise",
            "fetch:kitty",
            "sheldon:alpha",
            "sheldon:beta",
        }
        assert items["mise:dotfiles"]["status"] == "pinned"
        assert items["mise:stylua"]["status"] == "cooldown"
        assert items["pixi:git-tool"]["status"] == "rolling"
        assert not any(
            e["argv"][0] in {"upgrade", "update", "lock", "reshim"}
            or e["argv"][:2] == ["global", "update"]
            for e in _read_log(log)
        )
        log.unlink()
        assert json.loads(_run(args, env).stdout)["probes"] == report["probes"]
        assert not log.exists()
        assert _run([*args, "--refresh"], env).returncode == 0 and log.exists()

        # A cache hit must never authorize an argument absent from the deployed catalog.
        path = Path(env["XDG_CACHE_HOME"]) / "dotfiles/upgrade-probe.json"
        cache = json.loads(path.read_text())
        for item in cache["probes"]["mise"]["items"]:
            if item["id"] == "gh":
                item["backend_id"] = "unmanaged"
        path.write_text(json.dumps(cache))
        log.unlink()
        assert _run(["--yes", "--no-doctor", "--json"], env).returncode == 0
        assert [e["argv"] for e in _read_log(log) if e["argv"][0] == "upgrade"] == [
            ["upgrade", "--global", "aqua:cli/cli"]
        ]


def test_review_boundaries() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log, paths = _make_sandbox(Path(td))
        for args in (
            ["--changelog", "@agents"],
            ["--changelog", "gh", "kitty"],
            ["--list-targets", "-y"],
        ):
            assert _run(args, env).returncode == 2
        assert not log.exists()
        for target, fault in (
            ("gh", "TEST_MISE_OUTDATED_FAIL"),
            ("fira", "TEST_FETCH_FAIL_FIRA"),
        ):
            result = _run(["--changelog", target, "--json"], env | {fault: "1"})
            assert (
                result.returncode == 1
                and json.loads(result.stdout)["status"] == "error"
            ), result

        args = ["--only", "pixi", "-n", "--json"]
        assert (
            json.loads(_run(args, env | {"TEST_PIXI_FAIL_JSON": "1"}).stdout)["probes"][
                "pixi"
            ]["status"]
            == "warn"
        )
        assert json.loads(_run(args, env).stdout)["probes"]["pixi"]["status"] == "ok"
        catalog = json.loads(paths["reconcile_json"].read_text())
        for item in catalog["upgrade_catalog"]["targets"]:
            if item["id"] in ("git-tool", "alpha"):
                item["policy"] = "exact"
        paths["reconcile_json"].write_text(json.dumps(catalog))
        report = json.loads(
            _run(
                ["git-tool", "sheldon:alpha", "-y", "--json", "--no-doctor"], env
            ).stdout
        )
        assert report["status"] == "noop"
        assert all(
            p["items"][0]["status"] == "pinned" for p in report["probes"].values()
        )

        marker = Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
        marker.write_text(json.dumps({"schema_version": 1, "layers": ["mise"]}))
        log.unlink()
        for target, extra in (
            ("pixi:ffmpeg", {}),
            ("fetch:kitty", {"TEST_FETCH_NOOP_UPDATE": "1"}),
        ):
            result = _run([target, "-y", "--no-doctor", "--json"], env | extra)
            assert (
                result.returncode == 0
                and json.loads(result.stdout)["reconcile"] is None
            )
        assert _run(["fetch:kitty", "-y", "--no-doctor"], env).returncode == 0
        assert [
            e["argv"][3] for e in _read_log(log) if e["tool"] == "dotfiles-reconcile"
        ] == ["fetch"]
        assert json.loads(marker.read_text())["layers"] == ["mise"]
        assert _run(["--recover"], env).returncode == 0 and not marker.exists()


def test_partial_failure_and_retry() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log, _ = _make_sandbox(Path(td))
        result = _run(["-y", "--json", "@agents"], env | {"TEST_MISE_APPLY_FAIL": "1"})
        report = json.loads(result.stdout)
        assert result.returncode == report["exit_code"] == 1
        assert report["retry_command"] == "dotfiles upgrade mise:gh"
        assert [e["argv"] for e in _read_log(log) if e["argv"][0] == "upgrade"] == [
            ["upgrade", "--global", "aqua:cli/cli"]
        ]
        assert [r["status"] for r in report["results"]] == ["error", "ok"]
        assert report["reconcile"]["status"] == "ok"
        assert any(e["argv"] == ["update", "kitty"] for e in _read_log(log))


def test_pixi_modern_array_json_and_self_update() -> None:
    """Verify modern `pixi global list --json` array schema and `pixi:pixi` self-update ordering."""
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        env, log_file, paths = _make_sandbox(tmp)
        rec = json.loads(paths["reconcile_json"].read_text())
        rec["upgrade_catalog"]["targets"].insert(
            0,
            {
                "layer": "pixi",
                "id": "pixi",
                "backend_id": "pixi",
                "kind": "self",
                "policy": "latest",
                "requested": "latest",
                "channels": [],
                "git": False,
                "aliases": [],
                "description": "Pixi package manager",
            },
        )
        rec["upgrade_catalog"]["groups"]["pixi"]["members"].insert(0, "pixi:pixi")
        paths["reconcile_json"].write_text(json.dumps(rec))

        pixi_state = tmp / "pixi_modern_state.json"
        pixi_state.write_text(
            json.dumps(
                {
                    "self": "0.87.0",
                    "envs": {"mise": "2026.1.0", "ffmpeg": "7.0.0", "git-tool": "0.1.0"},
                }
            ),
            encoding="utf-8",
        )
        _write_exec(
            Path(env["HOME"]) / ".local/bin/pixi",
            f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

LOG = Path({str(log_file)!r})
STATE = Path({str(pixi_state)!r})
args = sys.argv[1:]
with LOG.open("a") as fh:
    fh.write(json.dumps({{"tool": "pixi", "argv": args}}) + "\\n")
st = json.loads(STATE.read_text())

if args == ["--version"]:
    print(f"pixi {{st['self']}}")
    sys.exit(0)
if args == ["info", "--json"]:
    print(json.dumps({{"platform": "linux-64", "version": st["self"]}}))
    sys.exit(0)
if args == ["global", "list", "--json"]:
    # Modern pixi >=0.87 top-level JSON array schema
    print(json.dumps([
        {{"name": k, "dependencies": [{{"name": k, "version": v}}]}}
        for k, v in st["envs"].items()
    ]))
    sys.exit(0)
if args and args[0] == "search":
    pkg = args[1]
    nxt = "2026.2.0" if pkg == "mise" else "7.1.0"
    print(f"Package   {{pkg}}\\nVersion   {{nxt}}\\nSize      8.0 MiB\\n")
    sys.exit(0)
if args[:1] == ["self-update"]:
    assert "--no-release-note" in args and "--version" in args, args
    ver = args[args.index("--version") + 1]
    st["self"] = ver
    STATE.write_text(json.dumps(st))
    sys.exit(0)
if args[:2] == ["global", "update"]:
    for t in args[2:]:
        if t == "mise":
            st["envs"][t] = "2026.2.0"
        elif t == "ffmpeg":
            st["envs"][t] = "7.1.0"
    STATE.write_text(json.dumps(st))
    sys.exit(0)
sys.exit(0)
""",
        )
        _write_exec(
            Path(env["HOME"]) / ".local/bin/curl",
            """#!/usr/bin/env python3
import json, sys
url = sys.argv[-1]
if url.endswith("/repos/prefix-dev/pixi/releases/latest"):
    print(json.dumps({
        "tag_name": "v0.88.0",
        "published_at": "2026-12-22T00:00:00Z",
        "html_url": "https://github.com/prefix-dev/pixi/releases/tag/v0.88.0",
    }))
elif "/repos/prefix-dev/pixi/releases/tags/" in url:
    print(json.dumps({
        "name": "pixi v0.88.0",
        "tag_name": "v0.88.0",
        "body": "Faster global env updates.",
    }))
else:
    sys.exit(22)
""",
        )

        gh_env = env | {
            "DOTFILES_GITHUB_API": "https://api.github.com",
            "DOTFILES_UPGRADE_GITHUB_API": "on",
            "GH_TOKEN": "fixture-token",
        }
        # 1. Bare `pixi` selects only `pixi:pixi` with a notice pointing to `@pixi`.
        dry = _run(["pixi", "-n", "--json"], gh_env)
        assert dry.returncode == 0, dry.stderr
        dry_data = json.loads(dry.stdout)
        assert dry_data["probes"]["pixi"]["status"] == "ok"
        assert [i["key"] for i in dry_data["probes"]["pixi"]["items"]] == ["pixi:pixi"]
        assert dry_data["probes"]["pixi"]["items"][0]["kind"] == "self"
        assert any("@pixi" in n for n in dry_data["filter"]["notices"])

        # 2. `--changelog pixi` fetches prefix-dev/pixi release notes.
        ch = _run(["--changelog", "pixi", "--json"], gh_env)
        assert ch.returncode == 0 and "Faster global env updates." in json.loads(ch.stdout)["body"], ch

        # 3. Human dry-run plan uses clean semantic diff layout without bracket badges.
        human = _run(["@pixi", "-n", "--refresh"], gh_env)
        assert human.returncode == 0, human.stderr
        assert "0.87.0 → 0.88.0" in human.stdout and "self" in human.stdout, human.stdout
        assert "7.0.0 → 7.1.0" in human.stdout and "2026.1.0 → 2026.2.0" in human.stdout, human.stdout
        assert "[patch]" not in human.stdout and "[minor]" not in human.stdout, human.stdout
        assert "pixi probe unavailable" not in human.stdout, human.stdout

        # 4. `@pixi --yes` runs `pixi self-update --version 0.88.0` BEFORE `pixi global update`.
        log_file.unlink(missing_ok=True)
        applied = _run(["@pixi", "--yes", "--refresh", "--no-doctor", "--json"], gh_env)
        assert applied.returncode == 0, applied.stderr
        app_data = json.loads(applied.stdout)
        assert app_data["status"] == "ok"
        pixi_calls = [
            e["argv"]
            for e in _read_log(log_file)
            if e["tool"] == "pixi" and e["argv"][:1] in (["self-update"], ["global"])
        ]
        self_idx = next(i for i, a in enumerate(pixi_calls) if a[:1] == ["self-update"])
        upd_idx = next(i for i, a in enumerate(pixi_calls) if a[:2] == ["global", "update"])
        assert self_idx < upd_idx, pixi_calls
        assert pixi_calls[self_idx] == ["self-update", "--version", "0.88.0", "--no-release-note"]
        assert pixi_calls[upd_idx] == ["global", "update", "ffmpeg", "git-tool", "mise"]

        # 5. Verify human apply report formatting when only `pixi` self upgrades.
        st = json.loads(pixi_state.read_text())
        st["self"] = "0.87.0"
        pixi_state.write_text(json.dumps(st))
        human_apply = _run(["pixi", "--yes", "--refresh", "--no-doctor"], gh_env)
        assert human_apply.returncode == 0, human_apply.stderr
        assert "✓  pixi" in human_apply.stdout and "pixi 0.87.0 → 0.88.0" in human_apply.stdout, human_apply.stdout


@contextlib.contextmanager
def _hold_upgrade_lock():
    """Hold /tmp/dotfiles-<uid>/upgrade.lock via fcntl.lockf in an isolated helper child."""
    script = """
import fcntl, os, sys
from pathlib import Path
root = Path(f"/tmp/dotfiles-{os.getuid()}")
root.mkdir(mode=0o700, exist_ok=True)
os.chmod(root, 0o700)
fd = os.open(root / "upgrade.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
with os.fdopen(fd, "r+") as fh:
    fcntl.lockf(fh, fcntl.LOCK_EX)
    print("LOCKED", flush=True)
    sys.stdin.read()
    fcntl.lockf(fh, fcntl.LOCK_UN)
"""
    proc = subprocess.Popen(
        [sys.executable, "-c", script],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        line = proc.stdout.readline() if proc.stdout else ""
        err_text = proc.stderr.read() if line.strip() != "LOCKED" and proc.stderr else ""
        assert line.strip() == "LOCKED", f"lock helper failed: {line!r} {err_text}"
        yield proc
    finally:
        if proc.stdin:
            with contextlib.suppress(OSError):
                proc.stdin.close()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def _pid_exited(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    except PermissionError:
        return False
    try:
        stat_txt = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return True
    _, _, rest = stat_txt.rpartition(") ")
    return rest.startswith("Z")


def _assert_pid_exits_promptly(pid: int, label: str, timeout: float = 2.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if _pid_exited(pid):
            return
        time.sleep(0.02)
    with contextlib.suppress(ProcessLookupError, OSError):
        os.kill(pid, signal.SIGKILL)
    raise AssertionError(f"{label} (pid {pid}) survived parent termination")


def test_pre_mutation_persistence_and_sigkill_recovery() -> None:
    """Barrier-synchronized SIGKILL/SIGINT proves upgrade-pending.json persists before mutation, backends do not orphan, and --recover runs only scoped postflight."""
    for target, layer, env_key, kill_sig in (
        ("mise:gh", "mise", "TEST_MISE_BARRIER_READY", signal.SIGKILL),
        ("fetch:kitty", "fetch", "TEST_FETCH_BARRIER_READY", signal.SIGKILL),
        ("mise:gh", "mise", "TEST_MISE_BARRIER_READY", signal.SIGINT),
    ):
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            env, log_file, _ = _make_sandbox(tmp)
            marker = Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
            ready_file = tmp / f"{layer}-{kill_sig.name}-ready.json"

            proc = subprocess.Popen(
                # Reset inherited SIG_IGN without running Python between fork and exec.
                ["env", "--default-signal=INT", *_cmd(env), target, "--yes", "--refresh", "--no-doctor"],
                env={**env, env_key: str(ready_file)},
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            backend_pid: int | None = None
            try:
                deadline = time.monotonic() + 8.0
                while not ready_file.is_file() and time.monotonic() < deadline:
                    if proc.poll() is not None:
                        out, err = proc.communicate(timeout=2)
                        raise AssertionError(
                            f"upgrade exited before {layer} barrier: rc={proc.returncode} out={out!r} err={err!r}"
                        )
                    time.sleep(0.02)
                assert ready_file.is_file(), f"{layer} backend did not reach pre-mutation barrier"
                snap = json.loads(ready_file.read_text(encoding="utf-8"))
                backend_pid = snap["pid"]
                assert snap["exists"] is True, f"upgrade-pending.json missing before {layer} mutation: {snap}"
                assert snap["content"]["schema_version"] == 1 and snap["content"]["layers"] == [layer], snap

                # Kill the orchestrator mid-flight with SIGKILL or SIGINT.
                os.kill(proc.pid, kill_sig)
                rc = proc.wait(timeout=5)
                assert rc == -kill_sig, (kill_sig, rc)

                # PR_SET_PDEATHSIG must terminate the direct backend child promptly (zero orphans!).
                _assert_pid_exits_promptly(backend_pid, f"{layer} backend after {kill_sig.name}")
                backend_pid = None
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                if backend_pid is not None:
                    with contextlib.suppress(ProcessLookupError, OSError):
                        os.kill(backend_pid, signal.SIGKILL)

            assert marker.is_file(), f"upgrade-pending.json did not survive {kill_sig.name} for {layer}"
            assert json.loads(marker.read_text(encoding="utf-8"))["layers"] == [layer]
            assert not any(
                e["tool"] == "dotfiles-reconcile" for e in _read_log(log_file)
            ), _read_log(log_file)

            log_file.unlink(missing_ok=True)
            rec = _run(["--recover", "--json"], env)
            assert rec.returncode == 0, rec.stderr
            rec_data = json.loads(rec.stdout)
            assert rec_data["reconcile"]["status"] == "ok", rec_data
            assert not marker.exists(), "upgrade --recover must clear marker on ok ack"
            assert [(e["tool"], e["argv"]) for e in _read_log(log_file)] == [
                (
                    "dotfiles-reconcile",
                    ["--trigger", "upgrade", "--layers", layer, "--json"],
                )
            ], _read_log(log_file)


def test_mismatched_runtime_blocks_upgrade() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log, paths = _make_sandbox(Path(td))
        (paths['libexec'] / 'RUNTIME_VERSION').write_text('0.0.1\n')
        result = _run(['fetch:kitty', '--yes', '--refresh', '--no-doctor'], env)
        assert result.returncode != 0 and 'runtime' in result.stderr, result
        assert not _read_log(log), 'backend ran before runtime validation'
        assert not (Path(env['XDG_STATE_HOME']) / 'dotfiles/upgrade-pending.json').exists()


def test_failed_nonjson_and_missing_reconcile_ack_retention() -> None:
    """Invalid acknowledgements retain pending work; missing runtime blocks apply and recovery."""
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        env, log, paths = _make_sandbox(tmp)
        marker = Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
        rec_bin = paths['libexec'] / 'dotfiles-reconcile'

        for idx, (mode, expected_issue_substr) in enumerate(
            (
                ("fail", None),
                ("empty_stdout", "no JSON status"),
                ("empty_json", "missing/unrecognized status"),
                ("garbage", "non-JSON"),
            )
        ):
            marker.unlink(missing_ok=True)
            apply_res = _run(
                ["fetch:kitty", "--yes", "--refresh", "--no-doctor", "--json"],
                {
                    **env,
                    "TEST_RECONCILE_MODE": mode,
                    "TEST_FETCH_SAME_VERSION_REINSTALL": f"ack-{idx}-{mode}",
                },
            )
            assert apply_res.returncode == 1, (mode, apply_res)
            apply_data = json.loads(apply_res.stdout)
            assert apply_data["reconcile"]["status"] == "error", (mode, apply_data)
            if expected_issue_substr:
                assert any(
                    expected_issue_substr in iss["message"]
                    for iss in apply_data["reconcile"]["issues"]
                ), (mode, apply_data)
            assert marker.is_file() and json.loads(marker.read_text())["layers"] == ["fetch"], mode

            rec_res = _run(["--recover", "--json"], {**env, "TEST_RECONCILE_MODE": mode})
            assert rec_res.returncode == 1, (mode, rec_res)
            rec_data = json.loads(rec_res.stdout)
            assert rec_data["reconcile"]["status"] == "error", (mode, rec_data)
            if expected_issue_substr:
                assert any(
                    expected_issue_substr in iss["message"]
                    for iss in rec_data["reconcile"]["issues"]
                ), (mode, rec_data)
            assert marker.is_file() and json.loads(marker.read_text())["layers"] == ["fetch"], mode

        # Missing dotfiles-reconcile binary on upgrade --yes and upgrade --recover
        saved_rec = tmp / "saved-dotfiles-reconcile"
        rec_bin.rename(saved_rec)
        try:
            pending = marker.read_bytes()
            calls = _read_log(log)
            miss_apply = _run(
                ["fetch:kitty", "--yes", "--refresh", "--no-doctor", "--json"],
                {**env, "TEST_FETCH_SAME_VERSION_REINSTALL": "missing-apply"},
            )
            assert miss_apply.returncode != 0 and 'runtime' in miss_apply.stderr, miss_apply
            assert marker.read_bytes() == pending
            miss_recover = _run(["--recover", "--json"], env)
            assert miss_recover.returncode != 0 and 'runtime' in miss_recover.stderr, miss_recover
            assert marker.read_bytes() == pending and _read_log(log) == calls
        finally:
            saved_rec.rename(rec_bin)

        # Restoring dotfiles-reconcile lets --recover succeed and clear the retained marker.
        ok_recover = _run(["--recover", "--json"], env)
        assert ok_recover.returncode == 0, ok_recover
        assert not marker.exists()


def test_lock_contention_and_catalog_drift_on_upgrade_yes() -> None:
    """Waiting `upgrade --yes` revalidates the catalog under lock and refuses stale approval with zero mutations."""
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        env, log_file, paths = _make_sandbox(tmp)
        marker = Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"

        with _hold_upgrade_lock():
            proc = subprocess.Popen(
                [*_cmd(env), "mise:gh", "--yes", "--refresh", "--no-doctor", "--json"],
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 8.0
                while time.monotonic() < deadline:
                    if any(
                        e["tool"] == "mise" and e["argv"][:1] == ["outdated"]
                        for e in _read_log(log_file)
                    ):
                        break
                    if proc.poll() is not None:
                        out, err = proc.communicate(timeout=2)
                        raise AssertionError(
                            f"upgrade exited before lock wait: rc={proc.returncode} out={out!r} err={err!r}"
                        )
                    time.sleep(0.02)
                else:
                    raise AssertionError("mise outdated probe never ran")

                # Confirm upgrade --yes is actively blocked waiting on upgrade.lock.
                time.sleep(0.25)
                assert proc.poll() is None, "upgrade --yes bypassed upgrade.lock"

                # Mutate reconcile.json catalog while holding the lock.
                manifest = json.loads(paths["reconcile_json"].read_text(encoding="utf-8"))
                cat = manifest["upgrade_catalog"]
                cat["targets"] = [t for t in cat["targets"] if t["id"] != "gh"]
                for grp in cat["groups"].values():
                    grp["members"] = [m for m in grp["members"] if m != "mise:gh"]
                paths["reconcile_json"].write_text(json.dumps(manifest), encoding="utf-8")
            except BaseException:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                raise

        stdout, stderr = proc.communicate(timeout=8)
        assert proc.returncode == 1, f"expected stale catalog rejection: rc={proc.returncode} out={stdout!r} err={stderr!r}"
        report = json.loads(stdout)
        assert any(
            "catalog changed" in r.get("error_output", "")
            for r in report.get("results", [])
        ), report
        assert not any(
            e["tool"] == "mise" and e["argv"][:1] == ["upgrade"]
            for e in _read_log(log_file)
        ), _read_log(log_file)
        assert not marker.exists()


def test_scoped_upgrade_ack_isolation() -> None:
    """Real dotfiles-reconcile: unrelated Zotero deferred never blocks mise ack; pnpm/herdr errors retain marker."""
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        env, _, paths = _make_sandbox(tmp)
        home = Path(env["HOME"])
        bin_dir = home / ".local/bin"
        libexec = paths['libexec']
        state_dir = Path(env["XDG_STATE_HOME"]) / "dotfiles"
        marker = state_dir / "upgrade-pending.json"
        rec_state = state_dir / "reconcile-state.json"

        # Restore the real entrypoint alongside the staged Python modules.
        shutil.copyfile(ROOT / 'app/runtime/dotfiles-reconcile', libexec / 'dotfiles-reconcile')

        # Configure reconcile.json with desktop+dev bundles and pnpm+herdr selected in mise.
        rec_cfg = json.loads(paths["reconcile_json"].read_text(encoding="utf-8"))
        rec_cfg["bundles"] = ["core", "dev", "desktop"]
        rec_cfg["selection"] = {"mise": ["pnpm", "herdr"], "downloads": [], "system_packages": []}
        rec_cfg["herdr_plugin_manifest"] = {}
        rec_cfg["user_services"] = {"wg": False, "alma": False, "tunnels": [], "vpns": []}
        paths["reconcile_json"].write_text(json.dumps(rec_cfg, indent=2), encoding="utf-8")

        # Install real-looking herdr binary (resolved by `mise which herdr`) and controllable pnpm stub.
        real_herdr = tmp / "mise-store/herdr"
        _write_exec(real_herdr, "#!/bin/sh\nexit 0\n")
        _write_exec(
            bin_dir / "mise",
            f"""#!/usr/bin/env python3
import os, sys
if sys.argv[1:3] == ["which", "herdr"]:
    if os.environ.get("TEST_HERDR_BROKEN") == "1":
        sys.stderr.write("herdr not installed\\n")
        sys.exit(1)
    print({str(real_herdr)!r})
    sys.exit(0)
sys.exit(1)
""",
        )
        pnpm_root = tmp / "pnpm-global-root"
        pnpm_root.mkdir(parents=True, exist_ok=True)
        pnpm_bin_state = tmp / "pnpm-global-bin-dir.txt"
        _write_exec(
            bin_dir / "pnpm",
            f"""#!/usr/bin/env python3
import os, sys
from pathlib import Path
if os.environ.get("TEST_PNPM_BROKEN") == "1":
    sys.stderr.write("pnpm broken\\n")
    sys.exit(1)
args = sys.argv[1:]
cfg = Path({str(pnpm_bin_state)!r})
if args == ["config", "get", "global-bin-dir"]:
    print(cfg.read_text().strip() if cfg.is_file() else "")
    sys.exit(0)
if args[:3] == ["config", "set", "global-bin-dir"] and len(args) == 4:
    cfg.write_text(args[3])
    sys.exit(0)
if args == ["root", "--global"]:
    print({str(pnpm_root)!r})
    sys.exit(0)
sys.exit(0)
""",
        )

        # Pre-seed an unrelated Zotero deferral in reconcile-state.json.
        rec_state.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "domains": {
                        "integrations": {
                            "status": "deferred",
                            "summary": "Zotero is running",
                            "reason": "zotero_locked",
                            "retry_hint": "Close Zotero and run `dotfiles sync`",
                            "issues": [],
                            "state": {
                                "items": {
                                    "zotero": {
                                        "status": "deferred",
                                        "summary": "Zotero is running",
                                        "reason": "zotero_locked",
                                        "retry_hint": "Close Zotero and run `dotfiles sync`",
                                        "issues": [],
                                    }
                                }
                            },
                        }
                    },
                }
            ),
            encoding="utf-8",
        )

        # 1. Unrelated Zotero deferral MUST NOT block `mise` upgrade recovery ack,
        #    and Zotero's persisted deferral in reconcile-state.json MUST remain intact.
        marker.write_text(json.dumps({"schema_version": 1, "layers": ["mise"]}), encoding="utf-8")
        ok_res = _run(["--recover", "--json"], env)
        assert ok_res.returncode == 0, ok_res.stdout + ok_res.stderr
        ok_data = json.loads(ok_res.stdout)
        assert ok_data["reconcile"]["status"] == "ok", ok_data
        assert not marker.exists(), "unrelated Zotero deferred blocked mise recovery ack!"
        persisted = json.loads(rec_state.read_text(encoding="utf-8"))
        assert persisted["domains"]["integrations"]["status"] == "deferred", persisted
        assert persisted["domains"]["integrations"]["reason"] == "zotero_locked", persisted

        # 2. A `pnpm` failure MUST exit 1 and retain `upgrade-pending.json`.
        marker.write_text(json.dumps({"schema_version": 1, "layers": ["mise"]}), encoding="utf-8")
        pnpm_fail = _run(["--recover", "--json"], {**env, "TEST_PNPM_BROKEN": "1"})
        assert pnpm_fail.returncode == 1, pnpm_fail.stdout + pnpm_fail.stderr
        assert json.loads(pnpm_fail.stdout)["reconcile"]["status"] == "error"
        assert marker.is_file() and json.loads(marker.read_text())["layers"] == ["mise"]

        # 3. A `herdr` failure MUST exit 1 and retain `upgrade-pending.json`.
        (bin_dir / "herdr").unlink(missing_ok=True)
        herdr_fail = _run(["--recover", "--json"], {**env, "TEST_HERDR_BROKEN": "1"})
        assert herdr_fail.returncode == 1, herdr_fail.stdout + herdr_fail.stderr
        assert json.loads(herdr_fail.stdout)["reconcile"]["status"] == "error"
        assert marker.is_file() and json.loads(marker.read_text())["layers"] == ["mise"]

        # 4. Once pnpm + herdr are healthy again, recovery clears the retained marker.
        final_ok = _run(["--recover", "--json"], env)
        assert final_ok.returncode == 0, final_ok.stdout + final_ok.stderr
        assert not marker.exists()


def main() -> int:
    test_release_credentials_stay_on_official_api()
    test_catalog_and_authoritative_bounds()
    test_cli_validation_and_option_terminator()
    test_picker_approval_and_production_reconcile_contract()
    test_pixi_fallback_preserves_exclusions_and_rolling_opt_in()
    test_pixi_modern_array_json_and_self_update()
    test_sheldon_never_widens_and_pins_planned_commit()
    test_noop_deferred_reconcile_fail_closed_marker_and_lock()
    test_explicit_recovery_without_new_upgrades()
    test_pre_mutation_persistence_and_sigkill_recovery()
    test_mismatched_runtime_blocks_upgrade()
    test_failed_nonjson_and_missing_reconcile_ack_retention()
    test_lock_contention_and_catalog_drift_on_upgrade_yes()
    test_scoped_upgrade_ack_isolation()
    test_reject_stale_approval()
    test_require_compiled_catalog()
    test_network_cost()
    test_probe_errors_and_cache_race()
    test_review_boundaries()
    test_partial_failure_and_retry()
    test_cached_plan_and_public_report()
    print("All native upgrade checks passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
