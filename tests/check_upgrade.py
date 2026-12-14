#!/usr/bin/env python3
"""Comprehensive adversarial verification suite for the modular `upgrade/` engine and CLI."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parent.parent
LIBEXEC = ROOT / "dot_local/libexec/dotfiles"
SCRIPT = LIBEXEC / "executable_upgrade-toolchain.py"
if str(LIBEXEC) not in sys.path:
    sys.path.insert(0, str(LIBEXEC))

from upgrade.adapters.pixi import parse_pixi_search_output  # noqa: E402
from upgrade.adapters.sheldon import apply_sheldon  # noqa: E402
from upgrade.cache import cache_path, invalidate_cache, save_cached_probes, state_fingerprint  # noqa: E402
from upgrade.catalog import load_catalog, resolve_filters  # noqa: E402
from upgrade.model import (  # noqa: E402
    ApprovedOp,
    LayerProbe,
    classify_bump,
    compare_versions,
    diff_snapshots,
    format_age,
    is_newer_version,
    parse_human_size,
)
from upgrade.runner import upgrade_lock  # noqa: E402


def _write_exec(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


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
    subprocess.run(["git", "-C", str(work), "add", "."], check=True, capture_output=True, env=env)
    subprocess.run(["git", "-C", str(work), "commit", "-m", msg], check=True, capture_output=True, env=env)
    subprocess.run(["git", "-C", str(work), "push", "origin", "main"], check=True, capture_output=True, env=env)
    return subprocess.run(
        ["git", "-C", str(work), "rev-parse", "HEAD"], check=True, capture_output=True, text=True, env=env
    ).stdout.strip()


def _make_git_plugin(
    base: Path, name: str, *, detached: bool = False, advance_origin: bool = True
) -> tuple[Path, Path, Path, str, str]:
    """Create a bare origin repo + work clone + local checkout (optionally with an unpulled v2 commit)."""
    origin = base / f"origin-{name}.git"
    work = base / f"work-{name}"
    local = base / "sheldon-repos" / name
    env = _git_env()
    subprocess.run(["git", "init", "--bare", "-b", "main", str(origin)], check=True, capture_output=True, env=env)
    subprocess.run(["git", "clone", str(origin), str(work)], check=True, capture_output=True, env=env)
    (work / "plugin.zsh").write_text("# v1\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(work), "add", "."], check=True, capture_output=True, env=env)
    subprocess.run(["git", "-C", str(work), "commit", "-m", "v1"], check=True, capture_output=True, env=env)
    subprocess.run(["git", "-C", str(work), "push", "-u", "origin", "main"], check=True, capture_output=True, env=env)
    sha1 = subprocess.run(
        ["git", "-C", str(work), "rev-parse", "HEAD"], check=True, capture_output=True, text=True, env=env
    ).stdout.strip()

    subprocess.run(["git", "clone", str(origin), str(local)], check=True, capture_output=True, env=env)
    if detached:
        subprocess.run(["git", "-C", str(local), "checkout", "--detach", sha1], check=True, capture_output=True, env=env)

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
    libexec = home / ".local/libexec/dotfiles"
    cfg_dir = home / ".config/dotfiles"
    data_dir = home / ".local/share"
    state_dir = home / ".local/state/dotfiles"
    cache_dir = home / ".cache"
    log_file = tmp / "invocations.jsonl"

    for d in (bin_dir, libexec, cfg_dir, data_dir, state_dir, cache_dir):
        d.mkdir(parents=True, exist_ok=True)

    # Create two real local sheldon git plugins (alpha + beta)
    _, alpha_work, alpha_dir, _, _ = _make_git_plugin(tmp, "alpha", detached=detached_sheldon, advance_origin=True)
    _, beta_work, beta_dir, _, _ = _make_git_plugin(tmp, "beta", detached=False, advance_origin=beta_advance)

    sheldon_lock = data_dir / "sheldon/plugins.lock"
    sheldon_lock.parent.mkdir(parents=True, exist_ok=True)
    sheldon_lock.write_text(
        f'[[plugins]]\nname = "alpha"\ndir = "{alpha_dir}"\n\n'
        f'[[plugins]]\nname = "beta"\ndir = "{beta_dir}"\n',
        encoding="utf-8",
    )

    reconcile_cfg = {
        "schema_version": 1,
        "machine": "testbox",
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
                "mise": {"description": "All mise items", "members": ["mise:gh", "mise:stylua", "mise:dotfiles", "mise:sheldon"]},
                "pixi": {"description": "All pixi items", "members": ["pixi:mise", "pixi:ffmpeg", "pixi:git-tool"]},
                "fetch": {"description": "All fetch items", "members": ["fetch:kitty", "fetch:fira"]},
                "sheldon": {"description": "All sheldon items", "members": ["sheldon:alpha", "sheldon:beta"]},
                "fonts": {"description": "Fonts", "members": ["fetch:fira"]},
                "agents": {"description": "Agents", "members": ["mise:gh", "fetch:kitty"]},
            },
        },
    }
    (cfg_dir / "reconcile.json").write_text(json.dumps(reconcile_cfg, indent=2), encoding="utf-8")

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
        json.dumps({"mise": "2026.1.0", "ffmpeg": "7.0.0", "git-tool": "0.1.0", "stray-env": "1.0.0"}),
        encoding="utf-8",
    )
    _write_exec(
        bin_dir / "pixi",
        f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

LOG = Path({str(log_file)!r})
STATE = Path({str(pixi_state)!r})
FAIL_JSON = {pixi_fail_json!r}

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
if mode == "empty_json":
    print(json.dumps({{}}))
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

    # Fake sbc (supports optional mid-run reconcile.json mutation hook for cache-interleaving tests)
    _write_exec(
        bin_dir / "sbc",
        """#!/usr/bin/env python3
import os, shutil, sys
from pathlib import Path

if sys.argv[1:] == ["route"]:
    swap_src = os.environ.get("TEST_SBC_SWAP_RECONCILE_SRC")
    swap_dst = os.environ.get("TEST_SBC_SWAP_RECONCILE_DST")
    if swap_src and swap_dst and Path(swap_src).is_file():
        shutil.copyfile(swap_src, swap_dst)
    print(os.environ.get("TEST_SBC_ROUTE", "ai-only"))
    sys.exit(0)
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
    return [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines() if line.strip()]


def _run(args: list[str], env: dict[str, str], stdin_text: str = "") -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT)] + args,
        env=env,
        input=stdin_text,
        text=True,
        capture_output=True,
        check=False,
    )


def test_release_credentials_stay_on_official_api() -> None:
    from http.client import HTTPMessage
    import io
    from unittest.mock import patch
    import urllib.request

    from upgrade.adapters.mise import _enrich_github_release
    from upgrade.changelog import _fetch_github_release_body
    from upgrade.model import PlanItem

    requests = []

    def respond(req, **_kwargs):
        requests.append(req)
        return io.BytesIO(b'{"name":"test","body":"notes","published_at":"2026-01-01"}')

    endpoints = (
        ("https://api.github.com", True),
        ("https://api.github.com:443", True),
        ("http://api.github.com", False),
        ("https://api.github.com:8443", False),
        ("https://api.github.com.example.org", False),
        ("http://127.0.0.1:8080", False),
    )
    with patch("urllib.request.urlopen", respond):
        for base, trusted in endpoints:
            env = {"DOTFILES_GITHUB_API": base, "GH_TOKEN": "fixture", "DOTFILES_UPGRADE_GITHUB_API": "on"}
            requests.clear()
            item = PlanItem("mise", "test", "github:example/tool", "1", "2")
            _enrich_github_release(item, env)
            assert item.published_at == "2026-01-01"
            assert _fetch_github_release_body("example/tool", "2", env) == ("test", "notes")
            assert len(requests) == 2
            for req in requests:
                assert req.get_header("Authorization") == ("Bearer fixture" if trusted else None), base
                redirect = urllib.request.HTTPRedirectHandler().redirect_request(
                    req, io.BytesIO(), 302, "redirect", HTTPMessage(), "https://example.org/elsewhere"
                )
                assert redirect and not redirect.has_header("Authorization"), base


def test_unit_helpers() -> None:
    assert is_newer_version("1.0.0-rc.9", "1.0.0-rc.10")
    assert is_newer_version("1.0.0-rc.1", "1.0.0")
    assert not is_newer_version("1.0.0", "1.0.0-rc.1")
    assert compare_versions("2.0", "2.0") == 0
    assert classify_bump("1.2.3", "2.0.0") == "major"
    assert classify_bump("1.2.3", "1.3.0") == "minor"
    assert classify_bump("1.2.3", "1.2.4") == "patch"
    assert classify_bump("abcdef1", "1234567") == "git"
    assert parse_human_size("67.7 MiB") == round(67.7 * 1024 * 1024)
    assert format_age("2020-01-01T00:00:00Z") is not None
    assert diff_snapshots(None, {"a": "1"}) is None
    assert diff_snapshots({"a": "1"}, None) is None
    parsed = parse_pixi_search_output(
        "Package   git\nVersion   2.48.0\nSize      10 MiB\n\nOther Versions (12)\nVersion   Build\n1.0.0     h0\n"
    )
    assert parsed["version"] == "2.48.0", parsed
    assert parsed["size_bytes"] == 10 * 1024 * 1024, parsed


def test_catalog_and_authoritative_bounds() -> None:
    """P0 (#4): Authoritative compiled catalog strictly bounds scope (empty container & stray lock plugins)."""
    with tempfile.TemporaryDirectory() as td:
        env, log_file, paths = _make_sandbox(Path(td))
        cat = load_catalog(env)
        assert cat.source == str(paths["reconcile_json"])
        assert cat.mise_release_age == "1d"

        # Bare `mise` -> pixi:mise with @mise hint
        f1 = resolve_filters(["mise"], [], None, cat)
        assert f1.layers == ["pixi"] and f1.include["pixi"] == {"mise"}
        assert any("@mise" in n for n in f1.notices), f1.notices

        # @agents + -x kitty
        f2 = resolve_filters(["@agents"], ["kitty"], None, cat)
        assert f2.layers == ["mise"] and f2.include["mise"] == {"gh"}

        # Aliases (`ffprobe` -> pixi:ffmpeg, `kitten` -> fetch:kitty)
        f3 = resolve_filters(["ffprobe", "kitten"], [], None, cat)
        assert f3.include == {"pixi": {"ffmpeg"}, "fetch": {"kitty"}}

        # Unknown target suggests close match
        try:
            resolve_filters(["kittyy"], [], None, cat)
            raise AssertionError("expected ValueError")
        except ValueError as exc:
            assert "kitty" in str(exc)

        # Stray lock-only sheldon plugin (`beta` in plugins.lock, NOT in compiled catalog) MUST NOT be enrolled!
        rec = json.loads(paths["reconcile_json"].read_text())
        rec["upgrade_catalog"]["targets"] = [
            t for t in rec["upgrade_catalog"]["targets"] if not (t["layer"] == "sheldon" and t["id"] == "beta")
        ]
        rec["upgrade_catalog"]["groups"]["sheldon"]["members"] = ["sheldon:alpha"]
        paths["reconcile_json"].write_text(json.dumps(rec))
        cat_trimmed = load_catalog(env)
        assert ("sheldon", "beta") not in cat_trimmed.entries
        # `--only sheldon -x @sheldon` MUST exclude all sheldon targets (beta never leaks!)
        try:
            resolve_filters([], ["@sheldon"], ["sheldon"], cat_trimmed)
            raise AssertionError("expected ValueError: all targets excluded")
        except ValueError as exc:
            assert "excluded" in str(exc)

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
        assert _read_log(log_file) == [], f"empty container catalog must not touch backends: {_read_log(log_file)}"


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


def test_cooldown_partitioning_and_production_reconcile_contract() -> None:
    """P0 + P1 (#7): cooldown batch isolation + strict production `--trigger upgrade --layers` contract."""
    with tempfile.TemporaryDirectory() as td:
        env, log_file, _ = _make_sandbox(Path(td))
        cmds = json.dumps({"cmd": "apply", "keys": ["mise:gh", "mise:stylua"]}) + "\n"
        res = _run(["--only", "mise", "--protocol", "ndjson", "--no-doctor"], env, stdin_text=cmds)
        assert res.returncode == 0, res.stderr
        events = [json.loads(ln) for ln in res.stdout.splitlines() if ln.strip()]
        assert any(e["event"] == "finished" and e["exit_code"] == 0 for e in events), events

        logs = _read_log(log_file)
        mise_upgrades = [e for e in logs if e["tool"] == "mise" and e["argv"][:1] == ["upgrade"]]
        assert len(mise_upgrades) == 2, f"expected 2 partitioned mise upgrades, got {mise_upgrades}"
        normal_call = [c for c in mise_upgrades if "aqua:cli/cli" in c["argv"]][0]
        cd_call = [c for c in mise_upgrades if "aqua:JohnnyMorganz/StyLua" in c["argv"]][0]
        assert normal_call["age"] != "0", f"normal call leaked cooldown bypass: {normal_call}"
        assert cd_call["age"] == "0", f"cooldown call missing MISE_MINIMUM_RELEASE_AGE=0: {cd_call}"
        assert normal_call["batch"] == "1" and cd_call["batch"] == "1"

        # Verify strict production `dotfiles-reconcile --trigger upgrade --layers mise --json`
        rec_calls = [e for e in logs if e["tool"] == "dotfiles-reconcile"]
        assert len(rec_calls) == 1
        assert rec_calls[0]["argv"] == ["--trigger", "upgrade", "--layers", "mise", "--json"], rec_calls
        assert rec_calls[0]["batch"] is None
        assert not (Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json").exists()


def test_pixi_fallback_preserves_exclusions_and_rolling_opt_in() -> None:
    """P0 + P1 (#10): pixi fallback preserves exclusions AND never auto-selects git/rolling envs."""
    with tempfile.TemporaryDirectory() as td:
        env, log_file, _ = _make_sandbox(Path(td), pixi_fail_json=True)
        # Ordinary --yes with -x ffmpeg: MUST update ONLY `mise`, NEVER `ffmpeg` or `git-tool`!
        res = _run(["--only", "pixi", "-x", "ffmpeg", "--yes", "--no-doctor", "--json"], env)
        assert res.returncode == 0, res.stderr
        data = json.loads(res.stdout)
        pixi_items = {it["id"]: it for it in data["probes"]["pixi"]["items"]}
        assert set(pixi_items) == {"mise", "git-tool"}, pixi_items
        assert pixi_items["mise"]["default_selected"] is True
        assert pixi_items["git-tool"]["status"] == "rolling" and pixi_items["git-tool"]["default_selected"] is False

        updates = [e for e in _read_log(log_file) if e["tool"] == "pixi" and e["argv"][:2] == ["global", "update"]]
        assert len(updates) == 1 and updates[0]["argv"] == ["global", "update", "mise"], updates

        # With --check-rolling, git-tool IS selected
        log_file.unlink(missing_ok=True)
        res2 = _run(["--only", "pixi", "-x", "ffmpeg", "--check-rolling", "--refresh", "--yes", "--no-doctor", "--json"], env)
        assert res2.returncode == 0, res2.stderr
        updates2 = [e for e in _read_log(log_file) if e["tool"] == "pixi" and e["argv"][:2] == ["global", "update"]]
        assert updates2[0]["argv"] == ["global", "update", "git-tool", "mise"], updates2


def test_sheldon_never_widens_and_pins_planned_commit() -> None:
    """P0 (#3) & P1 (#6): Sheldon never calls `lock --update`, works on detached HEAD, refuses stale commits."""
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        # alpha has v2 waiting (detached HEAD); beta starts up-to-date!
        env, log_file, paths = _make_sandbox(tmp, detached_sheldon=True, beta_advance=False)

        # Start NDJSON session on UNFILTERED `--only sheldon`: probe sees ONLY alpha outdated.
        # Now push a brand-new commit to beta BEFORE approving alpha!
        # Even though alpha == 100% of probed outdated items, beta MUST NOT be updated!
        proc = subprocess.Popen(
            [sys.executable, str(SCRIPT), "--only", "sheldon", "--protocol", "ndjson", "--no-doctor"],
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        assert proc.stdin and proc.stdout
        plan_event = None
        for line in proc.stdout:
            ev = json.loads(line)
            if ev["event"] == "plan_ready":
                plan_event = ev
                break
        assert plan_event is not None and [it["id"] for it in plan_event["items"]] == ["alpha"], plan_event

        beta_before = subprocess.check_output(["git", "-C", str(paths["beta_dir"]), "rev-parse", "HEAD"], text=True).strip()
        _push_commit(paths["beta_work"], "v2-unapproved", "# unapproved\n")

        proc.stdin.write(json.dumps({"cmd": "apply", "keys": ["sheldon:alpha"]}) + "\n")
        proc.stdin.flush()
        proc.stdin.close()
        out_rest = proc.stdout.read()
        rc = proc.wait(timeout=15)
        assert rc == 0, out_rest

        beta_after = subprocess.check_output(["git", "-C", str(paths["beta_dir"]), "rev-parse", "HEAD"], text=True).strip()
        assert beta_after == beta_before, "unapproved beta was modified by whole-layer sheldon update!"
        sh_calls = [e["argv"] for e in _read_log(log_file) if e["tool"] == "sheldon"]
        assert sh_calls == [["--non-interactive", "lock"]], sh_calls

        # Stale plan test (#6): probe beta (now at v2), then push v3 to beta's origin BEFORE applying v2 -> MUST REFUSE!
        proc2 = subprocess.Popen(
            [sys.executable, str(SCRIPT), "sheldon:beta", "--refresh", "--protocol", "ndjson", "--no-doctor"],
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        assert proc2.stdin and proc2.stdout
        for line in proc2.stdout:
            if json.loads(line)["event"] == "plan_ready":
                break
        _push_commit(paths["beta_work"], "v3-stale", "# stale\n")
        proc2.stdin.write(json.dumps({"cmd": "apply", "keys": ["sheldon:beta"]}) + "\n")
        proc2.stdin.flush()
        proc2.stdin.close()
        evs2 = [json.loads(ln) for ln in proc2.stdout.read().splitlines() if ln.strip()]
        rc2 = proc2.wait(timeout=15)
        assert rc2 == 1, evs2
        assert any("stale plan" in e.get("error_output", "") for e in evs2 if e["event"] == "layer_done"), evs2
        assert (
            subprocess.check_output(["git", "-C", str(paths["beta_dir"]), "rev-parse", "HEAD"], text=True).strip()
            == beta_before
        ), "stale plan silently advanced beta!"

        # Missing checkout refuses unscoped `sheldon lock --update`
        shutil.rmtree(paths["beta_dir"])
        cat = load_catalog(env)
        log_file.unlink(missing_ok=True)
        apply_res = apply_sheldon(env, cat, [ApprovedOp(layer="sheldon", id="beta", backend_id="beta")])
        assert apply_res.status == "error" and apply_res.failed_keys == ["sheldon:beta"]
        assert _read_log(log_file) == []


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
        noop_fetch = _run(["fetch:kitty", "--yes", "--refresh", "--no-doctor"], {**env, "TEST_FETCH_NOOP_UPDATE": "1"})
        assert noop_fetch.returncode == 0
        assert not any(e["tool"] == "dotfiles-reconcile" for e in _read_log(log_file)), _read_log(log_file)
        assert not (Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json").exists()

        # 2b. Same-version fetch payload reinstall (sha256 changed, version unchanged) MUST trigger reconcile!
        log_file.unlink(missing_ok=True)
        reinstall_fetch = _run(
            ["fetch:kitty", "--yes", "--refresh", "--no-doctor"],
            {**env, "TEST_FETCH_SAME_VERSION_REINSTALL": "1"},
        )
        assert reinstall_fetch.returncode == 0, reinstall_fetch.stderr
        rec_after_reinstall = [e for e in _read_log(log_file) if e["tool"] == "dotfiles-reconcile"]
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
            {**env, "TEST_RECONCILE_MODE": "deferred", "TEST_FETCH_SAME_VERSION_REINSTALL": "2"},
        )
        assert def_v.returncode == 0, def_v.stderr
        assert marker.is_file() and "fetch" in json.loads(marker.read_text())["layers"], (
            "verbose mode lost deferred reconcile status and deleted upgrade-pending.json!"
        )

        # 3c. Missing/unrecognized reconcile status (`{}` with exit 0) MUST stay `warn` & keep `upgrade-pending.json`!
        marker.unlink(missing_ok=True)
        empty_rec = _run(
            ["fetch:kitty", "--yes", "--refresh", "--no-doctor", "--json"],
            {**env, "TEST_RECONCILE_MODE": "empty_json", "TEST_FETCH_SAME_VERSION_REINSTALL": "3"},
        )
        assert empty_rec.returncode == 0, empty_rec.stderr
        assert json.loads(empty_rec.stdout)["reconcile"]["status"] == "warn"
        assert marker.is_file() and "fetch" in json.loads(marker.read_text())["layers"], (
            "unconfirmed `{}` reconcile JSON cleared upgrade-pending.json!"
        )

        # 4. Fail-closed breadcrumb (#8a): symlinked upgrade-pending.json MUST block mutation BEFORE calling mise!
        marker.unlink(missing_ok=True)
        victim = tmp / "victim.txt"
        victim.write_text("SAFE\n")
        marker.symlink_to(victim)
        log_file.unlink(missing_ok=True)
        bad_res = _run(["fetch:kitty", "--yes", "--refresh", "--no-doctor"], env)
        assert bad_res.returncode == 1
        assert victim.read_text() == "SAFE\n"
        assert not any(e["tool"] == "dotfiles-fetch" and e["argv"][:1] == ["update"] for e in _read_log(log_file))
        marker.unlink()

        # 5. Concurrent upgrade_lock exclusion (#8b)
        with upgrade_lock(nonblocking=True) as got1:
            assert got1 is True
            probe_lock = subprocess.run(
                [
                    sys.executable,
                    "-c",
                    f"import sys; sys.path.insert(0, {str(LIBEXEC)!r}); "
                    "from upgrade.runner import upgrade_lock\n"
                    "with upgrade_lock(nonblocking=True) as ok: sys.exit(0 if not ok else 9)",
                ],
                check=False,
            )
            assert probe_lock.returncode == 0, "second process acquired held upgrade_lock!"


def test_explicit_recovery_without_new_upgrades() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log, _ = _make_sandbox(Path(td))
        marker = Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json"
        args = ["mise:gh", "--yes", "--refresh", "--no-doctor", "--json"]
        deferred = {**env, "TEST_RECONCILE_MODE": "deferred"}
        assert json.loads(_run(args, deferred).stdout)["reconcile"]["status"] == "deferred"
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
        assert res.returncode == 1 and json.loads(res.stdout)["reconcile"]["status"] == "deferred", res.stderr
        assert marker.exists()
        res = _run(retry, env)
        assert res.returncode == 0 and json.loads(res.stdout)["reconcile"]["status"] == "ok"
        assert not marker.exists()
        assert json.loads(_run(retry, env).stdout)["status"] == "noop"
        assert [(e["tool"], e["argv"]) for e in _read_log(log)] == [
            ("dotfiles-reconcile", ["--trigger", "upgrade", "--layers", "mise", "--json"])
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
        with subprocess.Popen(
            [sys.executable, str(SCRIPT), "mise:gh", "--protocol", "ndjson", "--no-doctor"],
            env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        ) as proc:
            assert proc.stdout
            plan = next(e for e in map(json.loads, proc.stdout) if e["event"] == "plan_ready")
            assert [it["key"] for it in plan["items"]] == ["mise:gh"]
            cat = manifest["upgrade_catalog"]
            cat["targets"] = [t for t in cat["targets"] if t["id"] != "gh"]
            for group in cat["groups"].values():
                group["members"] = [m for m in group["members"] if m != "mise:gh"]
            path.write_text(json.dumps(manifest))
            out, err = proc.communicate(json.dumps({"cmd": "apply", "keys": ["mise:gh"]}) + "\n", timeout=10)
            assert proc.returncode != 0 and "catalog" in out.lower(), (out, err)
        assert not any(e["argv"][:1] == ["upgrade"] for e in _read_log(log))
        assert not (Path(env["XDG_STATE_HOME"]) / "dotfiles/upgrade-pending.json").exists()


def test_require_compiled_catalog() -> None:
    with tempfile.TemporaryDirectory() as td:
        env, log, paths = _make_sandbox(Path(td))
        path = paths["reconcile_json"]
        path.unlink()
        for data in (None, "{", "{}", '{"upgrade_catalog":{"schema_version":2,"targets":[]}}',
                     '{"upgrade_catalog":{"schema_version":1,"targets":[{}],"groups":{}}}'):
            if data is not None:
                path.write_text(data)
            res = _run(["--yes", "--no-doctor"], env)
            assert res.returncode != 0 and "dotfiles sync" in res.stderr, (data, res.stdout, res.stderr)
            assert not log.exists()


def test_ndjson_malformed_payloads_probe_errors_and_cache_race() -> None:
    """P0 (#2) + P1 (#9a, #11b): reject dict/mixed apply keys; propagate probe errors; cache race invalidation."""
    with tempfile.TemporaryDirectory() as td:
        env, log_file, _ = _make_sandbox(Path(td))

        # 1. Malformed NDJSON payloads: dict with false values, mixed array, non-object -> ALL exit 2 & 0 mutations!
        for bad_cmd in (
            json.dumps({"cmd": "apply", "keys": {"mise:gh": False, "mise:stylua": False}}),
            json.dumps({"cmd": "apply", "keys": ["mise:gh", 42]}),
            json.dumps(["mise:gh"]),
            json.dumps({"cmd": "apply", "keys": ["mise:dotfiles"]}),
        ):
            log_file.unlink(missing_ok=True)
            r = _run(["--only", "mise", "--protocol", "ndjson"], env, stdin_text=bad_cmd + "\n")
            assert r.returncode == 2, f"expected exit 2 for {bad_cmd}, got {r.returncode}: {r.stdout}"
            assert not any(e["argv"][:1] == ["upgrade"] for e in _read_log(log_file)), f"mutated on {bad_cmd}!"

        # 2. Probe error propagation in NDJSON `--yes` (#9a): failed mise probe MUST exit 1 (never noop 0!)
        fail_nd = _run(
            ["--only", "mise", "--yes", "--refresh", "--no-doctor", "--protocol", "ndjson"],
            {**env, "TEST_MISE_OUTDATED_FAIL": "1"},
        )
        assert fail_nd.returncode == 1, fail_nd.stdout
        evs = [json.loads(ln) for ln in fail_nd.stdout.splitlines() if ln.strip()]
        assert any(e["event"] == "finished" and e["exit_code"] == 1 for e in evs), evs

        # 3. Probe cache race safety (#11b): invalidation during probe prevents repopulating stale cache!
        invalidate_cache(env)
        pre_fp = state_fingerprint(env)
        # Simulate concurrent apply invalidating cache before slow probe saves
        invalidate_cache(env)
        save_cached_probes(
            env,
            {"mise": LayerProbe("mise", "ok", 0.1)},
            filter_sig="mise:*!",
            catalog_digest=load_catalog(env).snapshot_digest(),
            now_flag=False,
            check_rolling=False,
            expected_fingerprint=pre_fp,
        )
        assert not cache_path(env).exists(), "stale concurrent probe repopulated invalidated cache!"

        # 3b. P0 interleaving (#4/#11): reconcile.json changes DURING `sbc route` (removing `gh` after catalog load).
        # Subsequent `--only mise --yes` under catalog B MUST NOT reuse catalog A's cache or upgrade removed `gh`!
        tmp_dir = log_file.parent
        rec_path = Path(env["XDG_CONFIG_HOME"]) / "dotfiles/reconcile.json"
        orig_rec_text = rec_path.read_text(encoding="utf-8")
        rec_b = json.loads(orig_rec_text)
        rec_b["upgrade_catalog"]["targets"] = [
            t for t in rec_b["upgrade_catalog"]["targets"] if not (t["layer"] == "mise" and t["id"] == "gh")
        ]
        rec_b["upgrade_catalog"]["groups"]["mise"]["members"] = [
            m for m in rec_b["upgrade_catalog"]["groups"]["mise"]["members"] if m != "mise:gh"
        ]
        rec_b_file = tmp_dir / "reconcile-B.json"
        rec_b_file.write_text(json.dumps(rec_b), encoding="utf-8")

        swap_env = {
            **env,
            "TEST_SBC_SWAP_RECONCILE_SRC": str(rec_b_file),
            "TEST_SBC_SWAP_RECONCILE_DST": str(rec_path),
        }
        r_probe_a = _run(["--only", "mise", "--refresh", "--dry-run", "--json"], swap_env)
        assert r_probe_a.returncode == 0, r_probe_a.stderr
        assert any(it["id"] == "gh" for it in json.loads(r_probe_a.stdout)["probes"]["mise"]["items"])

        # Now run `--only mise --yes` against catalog B (which removed `gh`): `gh` MUST NOT be upgraded!
        log_file.unlink(missing_ok=True)
        r_apply_b = _run(["--only", "mise", "--yes", "--no-doctor", "--json"], env)
        assert r_apply_b.returncode == 0, r_apply_b.stderr
        assert not any(
            e["tool"] == "mise" and e["argv"][:1] == ["upgrade"] and "aqua:cli/cli" in e["argv"]
            for e in _read_log(log_file)
        ), f"cache bypass upgraded removed target gh: {_read_log(log_file)}"
        rec_path.write_text(orig_rec_text, encoding="utf-8")

        # 4. Failure accounting + doctor warn/error exit semantics
        fail_env = {**env, "TEST_FETCH_FAIL_FIRA": "1", "TEST_PIXI_FAIL_PKG": "ffmpeg"}
        r_acc = _run(["--only", "fetch,pixi", "--dry-run", "--refresh", "--json"], fail_env)
        d_acc = json.loads(r_acc.stdout)
        assert d_acc["probes"]["fetch"]["failed"] == 1 and d_acc["probes"]["fetch"]["up_to_date"] == 0
        assert d_acc["probes"]["pixi"]["failed"] == 1 and d_acc["probes"]["pixi"]["up_to_date"] == 0

        warn_doc = _run(
            ["--only", "mise", "--yes", "--refresh", "--json"],
            {**env, "TEST_MISE_UP_TO_DATE": "1", "TEST_DOCTOR_MODE": "warn"},
        )
        assert warn_doc.returncode == 0 and json.loads(warn_doc.stdout)["doctor"]["status"] == "warn"
        err_doc = _run(
            ["--only", "mise", "--yes", "--refresh", "--json"],
            {**env, "TEST_MISE_UP_TO_DATE": "1", "TEST_DOCTOR_MODE": "error"},
        )
        assert err_doc.returncode == 1 and json.loads(err_doc.stdout)["doctor"]["status"] == "error"

        # 5. Snapshot failure produces diff_available=False (never fabricates removals)
        sf = _run(["mise:gh", "--yes", "--refresh", "--no-doctor", "--json"], {**env, "TEST_MISE_LS_FAIL": "1"})
        assert sf.returncode == 0
        assert json.loads(sf.stdout)["results"][0]["diff_available"] is False


def main() -> int:
    test_release_credentials_stay_on_official_api()
    test_unit_helpers()
    test_catalog_and_authoritative_bounds()
    test_cli_validation_and_option_terminator()
    test_cooldown_partitioning_and_production_reconcile_contract()
    test_pixi_fallback_preserves_exclusions_and_rolling_opt_in()
    test_sheldon_never_widens_and_pins_planned_commit()
    test_noop_deferred_reconcile_fail_closed_marker_and_lock()
    test_explicit_recovery_without_new_upgrades()
    test_reject_stale_approval()
    test_require_compiled_catalog()
    test_ndjson_malformed_payloads_probe_errors_and_cache_race()
    print("All modular upgrade engine checks passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
