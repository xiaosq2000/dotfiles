#!/usr/bin/env python3
"""Offline unit and end-to-end stub tests for `dotfiles upgrade`."""

import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "dot_local/libexec/dotfiles/executable_upgrade-toolchain.py"

loader = importlib.machinery.SourceFileLoader("upgrade_toolchain", str(SCRIPT))
spec = importlib.util.spec_from_loader("upgrade_toolchain", loader)
mod = importlib.util.module_from_spec(spec)
loader.exec_module(mod)


def test_parse_only():
    assert mod.parse_only(None) == ["mise", "pixi", "fetch", "sheldon", "pi"]
    assert mod.parse_only(["sheldon,mise"]) == ["mise", "sheldon"]
    assert mod.parse_only(["pi", "pixi,fetch"]) == ["pixi", "fetch", "pi"]
    try:
        mod.parse_only(["unknown"])
    except ValueError:
        pass
    else:
        raise AssertionError("expected ValueError for invalid layer")


def test_mise_friendly_names_and_parsers():
    friendly = mod.load_mise_friendly_names({"HOME": "/nonexistent"})
    assert friendly.get("aqua:cli/cli") == "gh", friendly
    assert friendly.get("aqua:mvdan/sh") == "shfmt", friendly
    assert friendly.get("github:xiaosq2000/dotfiles") == "dotfiles-cli", friendly
    assert mod.short_mise_name("aqua:cli/cli", friendly) == "gh"
    assert mod.short_mise_name("npm:@scope/custom-tool", friendly) == "custom-tool"
    assert mod.short_mise_name("rust", friendly) == "rust"

    ls_json = json.dumps({
        "aqua:cli/cli": [
            {"version": "2.82.0", "installed": True, "active": False},
            {"version": "2.83.0", "installed": True, "active": True},
        ],
        "aqua:BurntSushi/ripgrep": [
            {"version": "16.0.0", "installed": True, "active": True},
        ],
    })
    parsed = mod.parse_mise_ls_json(ls_json, friendly)
    assert parsed == {"gh": "2.83.0", "ripgrep": "16.0.0"}, parsed

    outdated_json = json.dumps({
        "aqua:cli/cli": {"name": "aqua:cli/cli", "current": "2.83.0", "latest": "2.84.0"},
        "aqua:mvdan/sh": {"name": "aqua:mvdan/sh", "current": "3.11.0", "latest": "3.12.0"},
    })
    changes = mod.parse_mise_outdated_json(outdated_json, friendly)
    assert [(c.name, c.old, c.new, c.kind) for c in changes] == [
        ("gh", "2.83.0", "2.84.0", "available"),
        ("shfmt", "3.11.0", "3.12.0", "available"),
    ], changes


def test_toml_fallback_without_tomllib():
    mise_toml_text = (ROOT / ".chezmoidata/mise.toml").read_text(encoding="utf-8")
    parsed_fallback = mod._parse_simple_toml(mise_toml_text)
    fallback_map = {
        spec["tool"]: tool_id
        for tool_id, spec in (parsed_fallback.get("mise") or {}).items()
        if isinstance(spec, dict) and isinstance(spec.get("tool"), str)
    }
    assert fallback_map.get("aqua:cli/cli") == "gh", fallback_map
    assert fallback_map.get("aqua:mvdan/sh") == "shfmt", fallback_map
    assert fallback_map.get("aqua:ip7z/7zip") == "7zip", fallback_map
    assert fallback_map.get("github:xiaosq2000/dotfiles") == "dotfiles-cli", fallback_map
    if mod.tomllib is not None:
        stdlib_data = mod.tomllib.loads(mise_toml_text)
        stdlib_map = {
            spec["tool"]: tool_id
            for tool_id, spec in (stdlib_data.get("mise") or {}).items()
            if isinstance(spec, dict) and isinstance(spec.get("tool"), str)
        }
        assert fallback_map == stdlib_map

    sample_lock = '''
version = "0.8.5" # inline comment

[[plugins]] # array entry
name = "fzf-tab" # keep # inside comment out
source_dir = "/opt/sheldon/repos/Aloxaf/fzf-tab"
files = [
    "/opt/sheldon/repos/Aloxaf/fzf-tab/fzf-tab.plugin.zsh",
    "[[plugins]]",
]

[plugins.hooks]
name = "decoy-inside-subtable"
pre = """
[[plugins]]
name = "decoy-inside-multiline"
source_dir = "/opt/decoy"
"""

[[plugins]]
name = 'zsh-vi-mode'
source_dir = '/opt/sheldon/repos/jeffreytse/zsh-vi-mode'
single_line_triple = """ok"""

[templates]
source = """
source "{{ file }}"
"""
'''
    parsed_lock = mod._parse_simple_toml(sample_lock)
    plugins = [(p["name"], p["source_dir"]) for p in parsed_lock["plugins"]]
    assert plugins == [
        ("fzf-tab", "/opt/sheldon/repos/Aloxaf/fzf-tab"),
        ("zsh-vi-mode", "/opt/sheldon/repos/jeffreytse/zsh-vi-mode"),
    ], plugins
    if mod.tomllib is not None:
        stdlib_lock = mod.tomllib.loads(sample_lock)
        assert plugins == [(p["name"], p["source_dir"]) for p in stdlib_lock["plugins"]]

    # Verify load_mise_friendly_names and _load_sheldon_plugins work with tomllib absent.
    orig_tomllib = mod.tomllib
    try:
        mod.tomllib = None
        friendly = mod.load_mise_friendly_names({"HOME": "/nonexistent"})
        assert friendly == fallback_map
        with tempfile.TemporaryDirectory(prefix="dotfiles-upgrade-toml-") as tmp:
            fake_home = Path(tmp)
            lock_path = fake_home / ".local/share/sheldon/plugins.lock"
            lock_path.parent.mkdir(parents=True, exist_ok=True)
            lock_path.write_text(sample_lock, encoding="utf-8")
            loaded = mod._load_sheldon_plugins(fake_home)
            assert loaded == [
                ("fzf-tab", Path("/opt/sheldon/repos/Aloxaf/fzf-tab")),
                ("zsh-vi-mode", Path("/opt/sheldon/repos/jeffreytse/zsh-vi-mode")),
            ], loaded
    finally:
        mod.tomllib = orig_tomllib


def test_pixi_parser():
    sample = (
        "\x1b[35mchezmoi\x1b[0m \x1b[2m2.74.2\x1b[0m\n"
        "└── exposed       chezmoi\n\n"
        "ffmpeg 9.1.0\n"
        "└── exposed       ffmpeg, ffplay\n\n"
        "multi\n"
        "├── tool-a 1.2.0\n"
        "└── exposed       tool-a\n"
    )
    parsed = mod.parse_pixi_global_list(sample)
    assert parsed == {"chezmoi": "2.74.2", "ffmpeg": "9.1.0", "multi/tool-a": "1.2.0"}, parsed


def test_doctor_issue_extraction():
    ok_report = {"status": "ok", "checks": {"chezmoi": {"status": "ok"}}}
    assert mod.extract_doctor_issues(ok_report) == []

    mixed = {
        "status": "error",
        "checks": {
            "chezmoi": {"status": "warn", "drifted_count": 2},
            "secrets": {"status": "error", "issues": ["age key too open"]},
            "toolchain": {"status": "ok", "issues": []},
        },
    }
    issues = mod.extract_doctor_issues(mixed)
    assert ("warn", "chezmoi: 2 drifted file(s)") in issues, issues
    assert ("error", "secrets: age key too open") in issues, issues


def _init_git_repo(path, env):
    path.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "-b", "main", str(path)], env=env, check=True, capture_output=True)
    subprocess.run(["git", "-C", str(path), "config", "user.name", "Test"], env=env, check=True)
    subprocess.run(["git", "-C", str(path), "config", "user.email", "test@example.com"], env=env, check=True)


def test_end_to_end_structured_diff_and_flags():
    with tempfile.TemporaryDirectory(prefix="dotfiles-upgrade-") as tmp:
        base = Path(tmp)
        home = base / "home"
        stubs = base / "stubs"
        state_dir = base / "state"
        log_file = base / "calls.jsonl"
        home.mkdir()
        stubs.mkdir()
        state_dir.mkdir()

        git_env = {**os.environ, "HOME": str(home), "GIT_CONFIG_GLOBAL": "/dev/null"}

        # Set up a real local bare remote + cloned sheldon plugin repo so dry-run git ls-remote
        # and real upgrade git pull both produce real commit SHAs.
        remote_bare = base / "remotes/zsh-vi-mode.git"
        remote_bare.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", "--bare", "-b", "main", str(remote_bare)], env=git_env, check=True, capture_output=True)

        work_src = base / "work-src"
        _init_git_repo(work_src, git_env)
        (work_src / "plugin.zsh").write_text("v1\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(work_src), "add", "."], env=git_env, check=True)
        subprocess.run(["git", "-C", str(work_src), "commit", "-m", "v1"], env=git_env, check=True, capture_output=True)
        subprocess.run(["git", "-C", str(work_src), "remote", "add", "origin", str(remote_bare)], env=git_env, check=True)
        subprocess.run(["git", "-C", str(work_src), "push", "-u", "origin", "main"], env=git_env, check=True, capture_output=True)
        old_sha = subprocess.check_output(["git", "-C", str(work_src), "rev-parse", "--short", "HEAD"], env=git_env, text=True).strip()

        plugin_repo = home / ".local/share/sheldon/repos/github.com/jeffreytse/zsh-vi-mode"
        plugin_repo.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "clone", str(remote_bare), str(plugin_repo)], env=git_env, check=True, capture_output=True)

        # Advance bare remote by one commit so dry-run & upgrade observe old_sha -> new_sha.
        (work_src / "plugin.zsh").write_text("v2\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(work_src), "add", "."], env=git_env, check=True)
        subprocess.run(["git", "-C", str(work_src), "commit", "-m", "v2"], env=git_env, check=True, capture_output=True)
        subprocess.run(["git", "-C", str(work_src), "push", "origin", "main"], env=git_env, check=True, capture_output=True)
        new_sha = subprocess.check_output(["git", "-C", str(work_src), "rev-parse", "--short", "HEAD"], env=git_env, text=True).strip()

        sheldon_lock = home / ".local/share/sheldon/plugins.lock"
        sheldon_lock.write_text(
            f'[[plugins]]\nname = "zsh-vi-mode"\nsource_dir = "{plugin_repo}"\n',
            encoding="utf-8",
        )

        # Initial lock/state files for fetch, pi, mise, pixi.
        fetch_lock = home / ".local/state/dotfiles/downloads.lock.json"
        fetch_lock.parent.mkdir(parents=True, exist_ok=True)
        fetch_lock.write_text(json.dumps({"resources": {"zotero": {"version": "7.0.29"}}}), encoding="utf-8")

        pi_npm = home / ".pi/agent/npm"
        (pi_npm / "node_modules/pi-subagents").mkdir(parents=True, exist_ok=True)
        (pi_npm / "package.json").write_text(json.dumps({"dependencies": {"pi-subagents": "^0.89.0"}}), encoding="utf-8")
        (pi_npm / "node_modules/pi-subagents/package.json").write_text(
            json.dumps({"name": "pi-subagents", "version": "0.89.0"}), encoding="utf-8"
        )

        (state_dir / "mise_ver").write_text("2.83.0", encoding="utf-8")
        (state_dir / "pixi_ver").write_text("9.0.1", encoding="utf-8")

        logger_preamble = (
            "import json, os, subprocess, sys\n"
            "from pathlib import Path\n"
            'with Path(os.environ["UPGRADE_TEST_LOG"]).open("a") as fh:\n'
            '    fh.write(json.dumps({"cmd": Path(sys.argv[0]).name, "args": sys.argv[1:], '
            '"http_proxy": os.environ.get("http_proxy"), "https_proxy": os.environ.get("https_proxy"), '
            '"min_age": os.environ.get("MISE_MINIMUM_RELEASE_AGE")}) + "\\n")\n'
        )

        def make_stub(path, body):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"#!/usr/bin/env python3\n{logger_preamble}\n{body}\n", encoding="utf-8")
            path.chmod(0o755)

        make_stub(
            stubs / "mise",
            """
state = Path(os.environ["UPGRADE_STATE_DIR"]) / "mise_ver"
ver = state.read_text().strip()
args = sys.argv[1:]
if args[:3] == ["ls", "--global", "--json"]:
    print(json.dumps({
        "aqua:cli/cli": [{"version": ver, "installed": True, "active": True}],
        "aqua:BurntSushi/ripgrep": [{"version": "16.0.0", "installed": True, "active": True}],
    }))
elif args[:1] == ["outdated"]:
    if "--json" in args:
        print(json.dumps({"aqua:cli/cli": {"name": "aqua:cli/cli", "current": ver, "latest": "2.84.0"}}))
    else:
        print(f"aqua:cli/cli {ver} -> 2.84.0")
elif args[:1] == ["upgrade"]:
    if os.environ.get("FAIL_MISE") == "1":
        print("simulated mise failure", file=sys.stderr)
        sys.exit(1)
    state.write_text("2.84.0")
    print("mise upgraded aqua:cli/cli")
elif args[:1] == ["reshim"]:
    pass
""",
        )

        make_stub(
            stubs / "pixi",
            """
state = Path(os.environ["UPGRADE_STATE_DIR"]) / "pixi_ver"
ver = state.read_text().strip()
args = sys.argv[1:]
if args[:2] == ["global", "list"]:
    print(f"chezmoi 2.74.2\\n└── exposed       chezmoi\\n\\nffmpeg {ver}\\n└── exposed       ffmpeg\\n")
elif args[:2] == ["global", "update"]:
    if os.environ.get("FAIL_PIXI") == "1":
        print("pixi network error", file=sys.stderr)
        sys.exit(1)
    state.write_text("9.1.0")
    print("(updated)   ffmpeg 9.1.0")
""",
        )

        make_stub(
            home / ".local/libexec/dotfiles/dotfiles-fetch",
            """
args = sys.argv[1:]
pfd = os.environ.get("DOTFILES_FETCH_PROGRESS_FD")
if pfd:
    with os.fdopen(os.dup(int(pfd)), "w") as pf:
        pf.write(json.dumps({"message": "checking 1/1 (zotero)..."}) + "\\n")
        pf.flush()
lock = Path(os.environ["HOME"]) / ".local/state/dotfiles/downloads.lock.json"
if args[:1] == ["outdated"]:
    if "--json" in args:
        print(json.dumps({
            "checked": 3,
            "failed": 0,
            "items": [
                {"id": "zotero", "current": "7.0.29", "latest": "7.0.30", "pinned": None, "status": "outdated"},
                {"id": "better-bibtex", "current": "v1", "latest": "v2", "pinned": "v1", "status": "pinned"},
                {"id": "pingfang", "current": "sha256-abc", "latest": None, "pinned": None, "status": "untracked"},
            ],
        }))
    else:
        print("zotero 7.0.29 -> 7.0.30")
elif args[:1] == ["update"]:
    lock.write_text(json.dumps({"resources": {"zotero": {"version": "7.0.30"}}}))
    print("updated zotero 7.0.29 -> 7.0.30")
""",
        )

        make_stub(
            stubs / "sheldon",
            f"""
before = subprocess.check_output(["git", "-C", {str(plugin_repo)!r}, "rev-parse", "--short", "HEAD"], text=True).strip()
subprocess.run(["git", "-C", {str(plugin_repo)!r}, "pull", "--ff-only", "origin", "main"], check=True, capture_output=True)
after = subprocess.check_output(["git", "-C", {str(plugin_repo)!r}, "rev-parse", "--short", "HEAD"], text=True).strip()
if before != after:
    print(f"Updated https://github.com/jeffreytse/zsh-vi-mode ({{before}} to {{after}})")
else:
    print("Checked https://github.com/jeffreytse/zsh-vi-mode")
""",
        )

        make_stub(
            stubs / "pi",
            """
pkg = Path(os.environ["HOME"]) / ".pi/agent/npm/node_modules/pi-subagents/package.json"
pkg.write_text(json.dumps({"name": "pi-subagents", "version": "0.90.0"}))
print("updated pi-subagents")
""",
        )

        make_stub(
            stubs / "dotfiles",
            """
args = sys.argv[1:]
mode = os.environ.get("DOCTOR_MODE", "ok")
if args == ["doctor", "--json"]:
    if mode == "warn":
        print(json.dumps({
            "status": "warn",
            "checks": {"chezmoi": {"status": "warn", "drifted_count": 1}},
        }))
        sys.exit(0)
    if mode == "error":
        print(json.dumps({
            "status": "error",
            "checks": {"secrets": {"status": "error", "issues": ["key permissions too open"]}},
        }))
        sys.exit(1)
    print(json.dumps({"status": "ok", "checks": {"chezmoi": {"status": "ok"}}}))
    sys.exit(0)
print("VERBOSE DOCTOR FULL OUTPUT")
""",
        )

        env = {
            **os.environ,
            "HOME": str(home),
            "PATH": f"{stubs}{os.pathsep}{os.environ['PATH']}",
            "UPGRADE_TEST_LOG": str(log_file),
            "UPGRADE_STATE_DIR": str(state_dir),
            "http_proxy": "http://proxy.example:1080",
            "https_proxy": "http://proxy.example:1080",
            "GITHUB_TOKEN": "stub-token",
            "NO_COLOR": "1",
        }

        # 1. Dry-run renders unified A -> B across mise, fetch (with pinned + untracked note),
        #    and real read-only sheldon git ls-remote, while noting pixi/pi lack dry-run probes.
        dry = subprocess.run(
            [sys.executable, str(SCRIPT), "--dry-run"],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert "inheriting shell proxy" in dry.stdout
        assert "gh" in dry.stdout and "2.83.0" in dry.stdout and "2.84.0" in dry.stdout, dry.stdout
        assert "zotero" in dry.stdout and "7.0.29" in dry.stdout and "7.0.30" in dry.stdout, dry.stdout
        assert "better-bibtex" in dry.stdout and "pinned: v1" in dry.stdout, dry.stdout
        assert "1 URL download checked by `dotfiles fetch update`" in dry.stdout, dry.stdout
        assert "zsh-vi-mode" in dry.stdout and old_sha in dry.stdout and new_sha in dry.stdout, dry.stdout
        assert "no dry-run probe" in dry.stdout, dry.stdout
        assert "doctor" not in dry.stdout, dry.stdout

        dry_calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
        dry_invoked = [(c["cmd"], c["args"]) for c in dry_calls]
        assert ("mise", ["outdated", "--json"]) in dry_invoked, dry_invoked
        assert ("dotfiles-fetch", ["outdated", "--json"]) in dry_invoked, dry_invoked
        assert ("mise", ["upgrade"]) not in dry_invoked
        assert ("dotfiles", ["doctor", "--json"]) not in dry_invoked
        assert all(c["min_age"] is None for c in dry_calls), dry_calls
        log_file.unlink()

        # 2. Full structured upgrade computes exact A -> B for all 5 layers + collapses healthy doctor.
        up = subprocess.run(
            [sys.executable, str(SCRIPT)],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        for token in (
            "gh", "2.83.0", "2.84.0",
            "ffmpeg", "9.0.1", "9.1.0",
            "zotero", "7.0.29", "7.0.30",
            "zsh-vi-mode", old_sha, new_sha,
            "pi-subagents", "0.89.0", "0.90.0",
            "doctor", "healthy",
            "5 updated",
        ):
            assert token in up.stdout, f"missing {token!r} in:\n{up.stdout}"
        assert "VERBOSE DOCTOR FULL OUTPUT" not in up.stdout
        assert "\x1b[" not in up.stderr, up.stderr

        calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
        assert calls
        for call in calls:
            assert call["http_proxy"] == "http://proxy.example:1080", call
            assert call["https_proxy"] == "http://proxy.example:1080", call
            assert call["min_age"] is None, call
        invoked = [(c["cmd"], c["args"]) for c in calls]
        assert ("mise", ["upgrade"]) in invoked
        assert ("mise", ["reshim"]) in invoked
        assert ("pixi", ["global", "update"]) in invoked
        assert ("dotfiles-fetch", ["update"]) in invoked
        assert ("sheldon", ["--non-interactive", "lock", "--update"]) in invoked
        assert ("pi", ["update", "--extensions"]) in invoked
        assert ("dotfiles", ["doctor", "--json"]) in invoked
        log_file.unlink()

        # 3. Second run with no changes collapses every layer to "up to date".
        noop = subprocess.run(
            [sys.executable, str(SCRIPT)],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert "all up to date" in noop.stdout, noop.stdout
        log_file.unlink()

        # 4. --now passes MISE_MINIMUM_RELEASE_AGE=0; --no-doctor skips doctor; --only still runs doctor by default.
        subprocess.run(
            [sys.executable, str(SCRIPT), "--dry-run", "--now", "--only", "mise"],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        now_dry = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
        assert now_dry == [{
            "cmd": "mise",
            "args": ["outdated", "--json"],
            "http_proxy": "http://proxy.example:1080",
            "https_proxy": "http://proxy.example:1080",
            "min_age": "0",
        }], now_dry
        log_file.unlink()

        subprocess.run(
            [sys.executable, str(SCRIPT), "--now", "--only", "mise", "--no-doctor"],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        now_calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
        assert all(c["cmd"] != "dotfiles" for c in now_calls), now_calls
        mise_now = [c for c in now_calls if c["cmd"] == "mise"]
        assert all(c["min_age"] == "0" for c in mise_now), mise_now
        assert ("mise", ["upgrade"]) in [(c["cmd"], c["args"]) for c in mise_now]
        assert ("mise", ["reshim"]) in [(c["cmd"], c["args"]) for c in mise_now]
        log_file.unlink()

        # 5. --verbose streams raw output and invokes full human `dotfiles doctor`.
        verb = subprocess.run(
            [sys.executable, str(SCRIPT), "--verbose", "--only", "mise"],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert "$ mise upgrade" in verb.stdout and "VERBOSE DOCTOR FULL OUTPUT" in verb.stdout, verb.stdout
        v_calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
        assert ("dotfiles", ["doctor"]) in [(c["cmd"], c["args"]) for c in v_calls], v_calls
        log_file.unlink()

        # 6. Doctor warnings expand cleanly (exit 0); doctor errors expand cleanly (exit 1).
        doc_warn = subprocess.run(
            [sys.executable, str(SCRIPT), "--only", "pi"],
            env={**env, "DOCTOR_MODE": "warn"},
            text=True,
            capture_output=True,
            check=True,
        )
        assert "1 warning" in doc_warn.stdout and "chezmoi: 1 drifted file(s)" in doc_warn.stdout, doc_warn.stdout
        log_file.unlink()

        doc_err = subprocess.run(
            [sys.executable, str(SCRIPT), "--only", "pi"],
            env={**env, "DOCTOR_MODE": "error"},
            text=True,
            capture_output=True,
            check=False,
        )
        assert doc_err.returncode == 1
        assert "key permissions too open" in doc_err.stdout, doc_err.stdout
        log_file.unlink()

        # 7. Layer failure continues remaining layers and surfaces captured stderr inline.
        fail = subprocess.run(
            [sys.executable, str(SCRIPT), "--only", "pixi,pi", "--no-doctor"],
            env={**env, "FAIL_PIXI": "1"},
            text=True,
            capture_output=True,
            check=False,
        )
        assert fail.returncode == 1
        assert "pixi network error" in fail.stdout, fail.stdout
        assert "pi" in fail.stdout and "up to date" in fail.stdout, fail.stdout


if __name__ == "__main__":
    test_parse_only()
    test_mise_friendly_names_and_parsers()
    test_toml_fallback_without_tomllib()
    test_pixi_parser()
    test_doctor_issue_extraction()
    test_end_to_end_structured_diff_and_flags()
    print("ok       dotfiles upgrade: structured diffs, dry-run, doctor, flags, and proxy inheritance pass")
