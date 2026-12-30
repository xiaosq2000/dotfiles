#!/usr/bin/env python3
"""Test agent-jail planning, policy unification, and live bwrap + Landlock net/socket isolation."""

import ctypes
import errno
import itertools
import json
import os
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from check_shell_invariants import AGENTS, agent_wrappers, check_agent_wrappers
from policy_data import effective_policy

ROOT = Path(__file__).resolve().parents[1]
ALMA_SANDBOX = ROOT / "app/runtime/alma-server-sandbox"
ALMA_WRAPPER = ROOT / "dot_local/bin/executable_alma-server"
POLICY = effective_policy(ROOT)

# Verify check-secrets.py reads the exact same policy.toml lists.
sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT / ".github/scripts"))
import importlib.machinery
import importlib.util

spec = importlib.util.spec_from_file_location("check_secrets", ROOT / ".github/scripts/check-secrets.py")
assert spec is not None and spec.loader is not None
cs = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cs)
assert list(cs.PROTECTED) == POLICY["repo"]["protected_source_dirs"]
assert cs.HOME_EXCEPTIONS == set(POLICY["repo"]["home_path_exceptions"])

PACK_NOTICE = "Missing Neovim plugins; open nvim interactively once"
THEME_FIXTURE = """
return {
  active = {plugin = "catppuccin", scheme = "default"},
  apply = function() end,
  plugins = {
    {name = "catppuccin", src = "https://github.com/catppuccin/nvim"},
    {name = "rose-pine", src = "https://github.com/rose-pine/neovim"},
  },
}
"""


def resolve_dotfiles():
    if "DOTFILES_APP_BIN" in os.environ:
        binary = Path(os.environ["DOTFILES_APP_BIN"]).resolve()
        if not binary.is_file() or not os.access(binary, os.X_OK):
            raise AssertionError(f"DOTFILES_APP_BIN is not an executable file: {binary}")
        return binary
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "app/target"))
    binary = (target / "debug/dotfiles").resolve()
    return binary if binary.is_file() else None


def landlock_abi_version():
    if not sys.platform.startswith("linux"):
        return 0
    syscall = ctypes.CDLL(None).syscall
    syscall.restype = ctypes.c_long
    # landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)
    return max(0, syscall(ctypes.c_long(444), ctypes.c_void_p(), ctypes.c_size_t(0), ctypes.c_uint32(1)))


def check_bwrap():
    bwrap_ok = bool(shutil.which("bwrap")) and subprocess.run(
        [
            "bwrap",
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--",
            "/bin/true",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    ).returncode == 0
    if os.environ.get("DOTFILES_REQUIRE_BWRAP") == "1" and not bwrap_ok:
        raise AssertionError("DOTFILES_REQUIRE_BWRAP=1 but bwrap --unshare-pid is unavailable")
    return bwrap_ok


def setup_home(base, home):
    # Exercise the version gate independently of bwrap, using real Git and files.
    if shutil.which("nvim"):
        blink = base / "data/nvim/site/pack/core/opt/blink.cmp"
        blink.mkdir(parents=True)
        for args in (
            ["init", "-q"],
            ["-c", "user.name=Test", "-c", "user.email=test@example.invalid",
             "commit", "--allow-empty", "--no-gpg-sign", "-qm", "fixture"],
            ["tag", "v1.0.0"],
        ):
            subprocess.run(["git", *args], cwd=blink, check=True)
        matrix = base / "blink.lua"
        matrix.write_text("""
vim.opt.rtp:prepend("private_dot_config/nvim")
local env = require("core.env")
assert(not env.can_mutate_runtime)
local fuzzy
package.loaded["blink.cmp"] = { setup = function(opts) fuzzy = opts.fuzzy end }
local setup = require("plugins.lsp.blink-cmp")
local function expect(implementation)
  setup({})
  assert(fuzzy.implementation == implementation, fuzzy.implementation)
end
local plugin = vim.fn.stdpath("data") .. "/site/pack/core/opt/blink.cmp"
local dir = plugin .. "/target/release/"
vim.fn.mkdir(dir, "p")
local so, marker = dir .. "libblink_cmp_fuzzy.so", dir .. "version"
local sha = vim.system({"git", "-C", plugin, "rev-parse", "HEAD"}):wait().stdout:sub(1, 40)
local function write(path, value)
  assert(vim.fn.writefile({value}, path, "b") == 0)
end
local stale = string.rep("0", 40)
write(marker, stale)
expect("lua")
assert(vim.fn.readfile(marker)[1] == stale)
env.can_mutate_runtime = true
expect("prefer_rust")
assert(not vim.uv.fs_stat(marker))
env.can_mutate_runtime = false
write(so, "binary")
expect("prefer_rust")
write(marker, stale)
expect("lua")
assert(vim.fn.readfile(marker)[1] == stale)
write(marker, sha)
expect("prefer_rust")
write(marker, "v1.0.0")
expect("lua")
if vim.fn.executable("sha256sum") == 1 then
  write(so .. ".sha256", vim.fn.sha256("wrong"))
  expect("lua")
end
write(so .. ".sha256", vim.fn.sha256("binary") .. "  binary")
expect("prefer_rust")
write(marker, "v0.1.0")
expect("lua")
assert(vim.fn.readfile(marker)[1] == "v0.1.0")
""")
        subprocess.run(
            ["nvim", "-i", "NONE", "-l", str(matrix)], cwd=ROOT, check=True,
            env={**os.environ, "DOTFILES_AGENT_JAIL": "1", "NVIM_APPNAME": "nvim",
                 **{f"XDG_{key}_HOME": str(base / key.lower()) for key in ("CONFIG", "DATA", "STATE", "CACHE")}},
        )

    ws = home / "work"
    (ws / ".git/hooks").mkdir(parents=True)
    (ws / ".git/config").write_text("[core]\n\trepositoryformatversion = 0\n")
    (ws / ".git/hooks/pre-commit").write_text("#!/bin/sh\nexit 0\n")

    # Seed realistic secret and allowlisted fixtures in the disposable home.
    (home / ".ssh").mkdir(parents=True)
    (home / ".ssh/id_ed25519").write_text("SECRET_SSH_KEY\n")
    (home / ".ssh/id_ed25519.pub").write_text("ssh-ed25519 AAAAC3PUBLIC\n")
    (home / ".ssh/config").write_text("Host demo\n")
    (home / ".config/chezmoi").mkdir(parents=True)
    (home / ".config/chezmoi/key.txt").write_text("SECRET_AGE_KEY\n")
    (home / ".config/chezmoi/chezmoi.toml").write_text('[data]\nmachine = "test"\n')
    (home / ".config/gh").mkdir(parents=True)
    (home / ".config/gh/hosts.yml").write_text("github.com:\n  user: personal-full-priv\n")
    (home / ".config/gh-agent").mkdir(parents=True)
    (home / ".config/gh-agent/hosts.yml").write_text("github.com:\n  user: scoped-agent-pat\n")
    (home / ".config/rbw").mkdir(parents=True)
    (home / ".config/rbw/config.json").write_text('{"email":"rbw-secret"}\n')
    (home / ".config/sops/age").mkdir(parents=True)
    (home / ".config/sops/age/keys.txt").write_text("SOPS_AGE_KEY_SECRET\n")
    (home / ".cache/rbw").mkdir(parents=True)
    (home / ".cache/rbw/db.json").write_text('{"vault":"RBW_CACHE_SECRET"}\n')
    (home / ".cache/zsh").mkdir(parents=True)
    (home / ".cache/zsh/zcompdump-5.9").write_text("# host zsh completion dump\n")
    (home / ".cache/pre-commit").mkdir(parents=True)
    (home / ".cache/pre-commit/hook.py").write_text("# host pre-commit hook\n")
    (home / ".cache/nvim/luac").mkdir(parents=True)
    (home / ".cache/nvim/luac/init.lua").write_text("-- host nvim bytecode cache\n")
    (home / ".local/libexec/dotfiles").mkdir(parents=True)
    (home / ".cache/huggingface").mkdir(parents=True)
    (home / ".cache/huggingface/token").write_text("HF_CACHE_SECRET\n")
    (home / ".cache/huggingface/stored_tokens").write_text("default:HF_STORED_SECRET\n")
    (home / ".local/share/rbw").mkdir(parents=True)
    (home / ".local/share/uv/credentials").mkdir(parents=True)
    (home / ".local/share/uv/credentials/credentials.toml").write_text('token = "UV_SECRET"\n')
    (home / ".local/share/uv/python").mkdir(parents=True)
    (home / ".local/share/pnpm/bin").mkdir(parents=True)
    (home / ".local/share/pnpm/bin/tool").write_text("#!/bin/sh\n")
    (home / ".local/share/pnpm/store").mkdir(parents=True)
    (home / ".config/git").mkdir(parents=True)
    (home / ".config/git/config").write_text("[core]\n\tautocrlf = false\n")
    (home / ".config/nvim").mkdir(parents=True)
    (home / ".config/nvim/init.lua").write_text("-- host nvim init\n")
    (home / ".local/share/nvim/site/pack/core/opt").mkdir(parents=True)
    (home / ".local/share/nvim/site/pack/core/opt/demo.lua").write_text("-- host native plugin\n")
    for rel_cfg, content in (
        (".config/yazi/yazi.toml", "[mgr]\nshow_hidden = true\n"),
        (".config/lazygit/config.yml", "git:\n  diffRenderers: []\n"),
        (".config/fzf/local.opts", "--height=40%\n"),
        (".config/tmux/tmux.conf", "set -g mouse on\n"),
        (".config/btop/btop.conf", "vim_keys = True\n"),
    ):
        cfg_file = home / rel_cfg
        cfg_file.parent.mkdir(parents=True, exist_ok=True)
        cfg_file.write_text(content)
    (home / ".gitconfig").write_text("[user]\n\tname = Test\n\temail = test@example.invalid\n")
    (home / ".cargo/bin").mkdir(parents=True)
    (home / ".cargo/bin/fake-cargo-tool").write_text("#!/bin/sh\n")
    (home / ".cargo/registry").mkdir(parents=True)
    (home / ".cargo/git").mkdir(parents=True)
    (home / ".cargo/credentials.toml").write_text('[registry]\ntoken = "CARGO_SECRET"\n')
    (home / ".secrets").mkdir(parents=True)
    (home / ".secrets/private.txt").write_text("SECRET_STORE\n")
    (home / ".local/share/dotfiles/vpn/campus/chrome").mkdir(parents=True)
    (home / ".local/share/dotfiles/vpn/campus/chrome/Cookies").write_text("DUO_DEVICE\n")
    (home / ".local/share/dotfiles/wg").mkdir(parents=True)
    (home / ".local/share/dotfiles/wg/private.key").write_text("WG_SECRET_KEY\n")
    (home / ".local/share/dotfiles/alma").mkdir(parents=True)
    (home / ".config/dotfiles/alma").mkdir(parents=True)
    (home / ".config/dotfiles/alma/relay.url").write_text("https://relay.example.com\n")

    (home / ".claude").mkdir(parents=True)
    (home / ".codex").mkdir(parents=True)
    (home / ".codex/auth.json").write_text('{"token":"CODEX_AUTH"}\n')
    (home / ".pi/agent").mkdir(parents=True)
    (home / ".pi/agent/auth.json").write_text('{"token":"PI_AUTH"}\n')
    env = {
        **os.environ,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "BW_SESSION": "SHOULD_BE_STRIPPED",
        "GH_TOKEN": "SHOULD_BE_STRIPPED_GH",
        "GITHUB_TOKEN": "SHOULD_BE_STRIPPED_GITHUB",
        "DISPLAY": ":0",
    }
    env.pop("DOTFILES_AGENT_JAIL", None)
    env.pop("DOTFILES_AGENT_JAIL_BACKEND", None)
    env.pop("DOTFILES_NO_JAIL", None)
    env.pop("DOTFILES_JAIL_RO", None)
    env.pop("DOTFILES_JAIL_RW", None)
    env.pop("DOTFILES_JAIL_MASK_GH", None)
    env.pop("DOTFILES_JAIL_ALLOW_HERDR", None)
    env.pop("DOTFILES_JAIL_ALLOW_SSH", None)
    env.pop("DOTFILES_JAIL_ALLOW_X11", None)
    env.pop("WAYLAND_DISPLAY", None)
    env.pop("CLAUDE_CONFIG_DIR", None)
    env.pop("PI_CODING_AGENT_DIR", None)
    return env


def check_jail(base, home, env, bwrap_ok, dotfiles_bin):
    ws = home / "work"
    # Disposable runtime dir with REAL AF_UNIX sockets for D-Bus, Herdr, and SSH,
    # plus a non-socket regular file to verify non-socket paths are rejected.
    fake_runtime = base / "runtime"
    fake_runtime.mkdir(parents=True)
    real_dbus_sock = fake_runtime / "bus"
    dbus_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    dbus_srv.bind(str(real_dbus_sock))
    dbus_srv.listen(4)
    (home / ".config/herdr").mkdir(parents=True)
    real_herdr_sock = fake_runtime / "herdr-jail.sock"
    herdr_jail_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    herdr_jail_srv.bind(str(real_herdr_sock))
    herdr_jail_srv.listen(4)
    real_ssh_sock = fake_runtime / "ssh.sock"
    ssh_jail_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    ssh_jail_srv.bind(str(real_ssh_sock))
    ssh_jail_srv.listen(4)
    not_a_socket = fake_runtime / "not-a-socket.txt"
    not_a_socket.write_text("NOT_A_SOCKET\n")
    # Symlink inside an expanded writable cache pointing to a hidden $HOME directory
    # (must never leak across the sandbox boundary).
    hidden_target_dir = home / ".hidden-symlink-target"
    hidden_target_dir.mkdir()
    (hidden_target_dir / "secret.txt").write_text("SYMLINK_ESCAPE_SECRET\n")
    (home / ".cache/escape-link").symlink_to(hidden_target_dir)
    machine_pixi = base / "external-pixi"
    machine_pixi.mkdir(parents=True)
    alt_ws = base / "alt-work"
    alt_ws.mkdir(parents=True)
    extra_dir = base / "datasets"
    extra_dir.mkdir(parents=True)
    env_extra_dir = base / "env-extra"
    env_extra_dir.mkdir(parents=True)

    policy_with_machine = json.loads(json.dumps(POLICY))
    policy_with_machine["jail"]["machine_rw_dirs"] = [str(machine_pixi)]
    config = home / ".config/dotfiles"
    (config / "themes").mkdir()
    for name in ("env.sh", "context.json", "reconcile.json", "mosh-pixi-hosts", "downloads.json"):
        (config / name).write_text(name)
    protected_dirs = (config / "mesh", home / ".local/share/dotfiles/mesh",
                      config / "wireguard", home / ".local/share/dotfiles/personal", home / ".local/share/dotfiles-private",
                      home / ".local/state/dotfiles/overlay")
    protected_files = (config / "fleet.json", config / "local.toml", home / ".config/chezmoi/personal.key")
    for directory in protected_dirs:
        directory.mkdir(parents=True)
    for path in (*protected_files, *(directory / "secret" for directory in protected_dirs)):
        path.write_text("HOST_ONLY")
    policy_file = config / "policy.json"
    policy_file.write_text(json.dumps(policy_with_machine))
    policy_file.chmod(0o644)
    (home / "outside.txt").write_text("unlisted-home-file\n")

    env = {
        **env,
        "XDG_RUNTIME_DIR": str(fake_runtime),
        "HERDR_SOCKET_PATH": str(real_herdr_sock),
        "SSH_AUTH_SOCK": str(real_ssh_sock),
        "DBUS_SESSION_BUS_ADDRESS": f"unix:path={real_dbus_sock}",
    }

    def run_jail(*args, extra_env=None, pass_workspace=True):
        cmd = [str(dotfiles_bin), "jail"]
        if pass_workspace:
            cmd.extend(["--workspace", str(ws)])
        cmd.extend(args)
        merged_env = {**env, **(extra_env or {})}
        return subprocess.run(
            cmd,
            env=merged_env,
            text=True,
            capture_output=True,
            check=False,
        )

    # The release smoke test uses an explicit separator before --help.
    for flags in (["--", "--help"], ["--help"], ["-h"]):
        help_result = run_jail(*flags, pass_workspace=False)
        assert help_result.returncode == 0 and "--workspace" in help_result.stdout, help_result
    missing = run_jail(pass_workspace=False)
    assert missing.returncode != 0 and "agent-jail: error:" in missing.stderr, missing

    # 1. Dry-run plan check (works everywhere, including restricted CI containers).
    dry_generic = run_jail("--backend", "bwrap", "--dry-run", "--", "/bin/true")
    assert dry_generic.returncode == 0, dry_generic.stderr
    plan = json.loads(dry_generic.stdout)
    assert plan["home_allowlist"] is True, plan
    assert plan["allow_herdr"] is False and plan["allow_ssh"] is False and plan["allow_x11"] is False, plan
    assert plan["gh_agent_active"] is True, plan
    assert "--unshare-pid" in plan["bwrap_argv"], plan["bwrap_argv"]
    assert "/tmp/.X11-unix" not in plan["bwrap_argv"], plan["bwrap_argv"]
    assert str(home / ".config/gh-agent") in plan["ro_dirs"]
    assert str(home / ".config/gh") not in plan["ro_dirs"]
    assert str(home / ".config/gh") in plan["masked_dirs"]
    assert str(home / ".config/rbw") in plan["masked_dirs"]
    assert str(home / ".cache/rbw") in plan["masked_dirs"]
    assert str(home / ".config/sops") in plan["masked_dirs"]
    assert str(home / ".cache/zsh") in plan["hide_home_dirs"]
    assert str(home / ".cache/pre-commit") in plan["hide_home_dirs"]
    assert str(home / ".cache/nvim") in plan["hide_home_dirs"]
    bwrap_argv = plan["bwrap_argv"]
    nvim_tmpfs_idx = [
        i for i in range(len(bwrap_argv) - 1)
        if bwrap_argv[i] == "--tmpfs" and bwrap_argv[i + 1] == str(home / ".cache/nvim")
    ]
    assert nvim_tmpfs_idx, f"expected --tmpfs for .cache/nvim in bwrap_argv: {bwrap_argv}"
    for expected_ro in (
        ".config/nvim",
        ".local/share/nvim",
        ".config/yazi",
        ".config/lazygit",
        ".config/fzf",
        ".config/dotfiles/themes",
        ".config/tmux",
        ".config/btop",
    ):
        assert str(home / expected_ro) in plan["ro_dirs"], (expected_ro, plan["ro_dirs"])
    assert str(home / ".local/share/uv/credentials") in plan["masked_dirs"]
    assert str(home / ".cache/huggingface/stored_tokens") in plan["masked_files"]
    assert str(home / ".ssh/id_ed25519") in plan["masked_files"]
    assert str(home / ".ssh/id_ed25519.pub") not in plan["ro_files"]
    assert str(home / ".config/chezmoi/key.txt") in plan["masked_files"]
    assert str(config) not in plan["ro_dirs"]
    assert {Path(path).name for path in plan["ro_files"] if Path(path).parent == config} == {
        "env.sh", "context.json", "policy.json",
    }
    for path in (*protected_dirs, *protected_files, home / ".config/chezmoi/chezmoi.toml"):
        assert str(path) not in plan["ro_files"] and str(path) not in plan["ro_dirs"]
        assert str(path) in plan["masked_dirs" if path.is_dir() else "masked_files"]
        for flag in ("--ro", "--rw"):
            rejected = run_jail(flag, str(path), "--backend", "bwrap", "--dry-run", "--", "/bin/true")
            assert rejected.returncode and "protected path" in rejected.stderr, rejected
    assert str(home / ".gitconfig") in plan["ro_files"]
    assert str(home / ".cargo/credentials.toml") in plan["masked_files"]
    assert str(home / ".cargo") not in plan["rw_dirs"]
    assert str(home / ".cargo/bin") in plan["ro_dirs"]
    assert str(home / ".cargo/registry") in plan["rw_dirs"]
    assert str(home / ".cargo/git") in plan["rw_dirs"]
    assert str(home / ".local/share/pnpm") in plan["ro_dirs"]
    assert str(home / ".local/share/pnpm/store") in plan["rw_dirs"]
    assert str(home / ".local/share/uv") not in plan["rw_dirs"]
    assert str(home / ".local/share/uv/python") in plan["ro_dirs"]
    assert str(machine_pixi) in plan["rw_dirs"]
    assert str(home / ".secrets") in plan["masked_dirs"]
    assert str(home / ".local/share/dotfiles/vpn") in plan["masked_dirs"]
    assert str(home / ".local/share/dotfiles/wg") in plan["masked_dirs"]
    assert str(home / ".local/share/dotfiles/alma") in plan["masked_dirs"]
    assert str(home / ".config/dotfiles/alma") in plan["masked_dirs"]
    assert plan["blocked_tcp_ports"] == [23001, 23004], plan
    assert str(home / ".codex/auth.json") in plan["masked_files"]
    assert str(home / ".pi/agent/auth.json") in plan["masked_files"]
    assert str(ws / ".git/hooks") in plan["ro_overrides"]
    assert str(ws / ".git/config") in plan["ro_overrides"]
    assert str(real_herdr_sock) not in plan["allowed_sockets"]
    assert str(real_ssh_sock) not in plan["allowed_sockets"]

    # Fail-closed validation: /, $HOME, ancestors of $HOME, runtime_dir, host RO
    # executable dirs, and protected secret dirs must ALL be rejected as RW.
    for bad_ws in (
        Path("/"),
        home,
        home.parent,
        fake_runtime,
        home / ".local/libexec/dotfiles",
        home / ".ssh",
        home / ".secrets",
        home / ".config",
    ):
        bad_res = run_jail("--workspace", str(bad_ws), "--backend", "bwrap", "--dry-run", "--", "/bin/true", pass_workspace=False)
        assert bad_res.returncode != 0, (bad_ws, bad_res)
    for bad_rw in (
        Path("/"),
        home,
        home.parent,
        fake_runtime,
        home / ".local/libexec/dotfiles",
        home / ".secrets",
        home / ".config/gh",
        home / ".config/dotfiles/hooks",
        home / ".config/dotfiles/shell.d",
        home / ".zshrc.local",
        home / ".bashrc.local",
        home / ".gitconfig",
        ws / "outside-file.txt",
    ):
        if bad_rw == ws / "outside-file.txt":
            bad_rw.write_text("regular file\n")
        bad_res = run_jail("--rw", str(bad_rw), "--backend", "bwrap", "--dry-run", "--", "/bin/true")
        assert bad_res.returncode != 0, (bad_rw, bad_res)

    relocated = base / "config"
    for name in ("hooks", "shell.d"):
        result = run_jail("--rw", str(relocated / "dotfiles" / name), "--backend", "bwrap",
                          "--dry-run", "--", "/bin/true", extra_env={"XDG_CONFIG_HOME": str(relocated)})
        assert result.returncode and "overlaps protected path" in result.stderr, result

    # Empty allowlists override defaults, but a partial policy cannot remove
    # the built-in secret masks or TCP block.
    partial = base / "jail-policy.json"
    partial.write_text(json.dumps({
        "secrets": {"masked_dirs": [], "masked_files": []},
        "jail": {"home_ro_dirs": [], "hide_system_dirs": [], "blocked_tcp_ports": [22, 22]},
    }))
    partial.chmod(0o644)
    dry_partial = run_jail("--policy", str(partial), "--backend", "bwrap", "--dry-run", "--", "/bin/true")
    assert dry_partial.returncode == 0, dry_partial.stderr
    partial_plan = json.loads(dry_partial.stdout)
    assert partial_plan["blocked_tcp_ports"] == [22, 23001, 23004]
    assert str(config / "mesh") in partial_plan["masked_dirs"]
    assert str(home / ".config/git") not in partial_plan["ro_dirs"]
    assert str(home / ".cache") in partial_plan["rw_dirs"]
    assert str(home / ".config/dotfiles/alma") in partial_plan["masked_dirs"]
    assert str(home / ".cargo/credentials.toml") in partial_plan["masked_files"]

    for writable in (
        {"common_rw_dirs": [".config/dotfiles"]},
        {"agents": {"pi": {"rw_dirs": [".config/dotfiles/hooks/subdir"]}}},
        {"agents": {"pi": {"rw_files": [".bashrc.local"]}}},
    ):
        partial.write_text(json.dumps({"secrets": {}, "jail": writable}))
        result = run_jail("--policy", str(partial), "--backend", "bwrap", "--dry-run", "--", "/bin/true")
        assert result.returncode and "host execution path" in result.stderr, result
    partial.write_text(json.dumps({"secrets": {}, "jail": {"home_ro_dirs": [".config/dotfiles/shell.d"]}}))
    assert run_jail("--policy", str(partial), "--backend", "bwrap", "--dry-run", "--", "/bin/true").returncode == 0

    # The same invalid policy must block both launchers before any backend probes.
    def reject_policy():
        jail = run_jail("--backend", "bwrap", "--dry-run", "--", "/bin/true")
        alma = subprocess.run([sys.executable, str(ALMA_SANDBOX), "--dry-run"], env=env, text=True, capture_output=True)
        for result in (jail, alma):
            assert result.returncode and "invalid policy.json" in result.stderr, result

    policy_file.unlink()
    flags = ("--backend", "bwrap", "--dry-run", "--", "/bin/true")
    assert run_jail(*flags).returncode == 0
    assert run_jail("--policy", str(policy_file), *flags).returncode != 0
    os.mkfifo(policy_file)
    reject_policy()
    policy_file.unlink()
    policy_file.symlink_to(config / "missing")
    reject_policy()
    policy_file.unlink()
    policy_file.write_text('{"secrets": {}, "jail": {}}' + " " * (1024 * 1024))
    policy_file.chmod(0o644)
    reject_policy()
    policy_file.write_text("{")
    reject_policy()
    for bad in (
        {"unknown": []}, {"agents": {"pi": {"bad": True}}}, {"home_ro_dirs": ["/etc"]},
        {"common_rw_dirs": ["a/../b"]}, {"blocked_tcp_ports": "22"},
        *({"blocked_tcp_ports": [22, port]} for port in (0, -1, True, 65536, 2.5, "123")),
        *({"home_ro_files": [str(path.relative_to(home))]} for path in (
            *protected_files, home / ".config/chezmoi/chezmoi.toml", *(d / "secret" for d in protected_dirs),
        )),
    ):
        policy_file.write_text(json.dumps({"secrets": {}, "jail": bad}))
        reject_policy()
    policy_file.write_text(json.dumps(policy_with_machine))
    policy_file.chmod(0o666)
    reject_policy()
    policy_file.chmod(0o644)
    (config / "env.sh").unlink()
    (config / "env.sh").symlink_to("fleet.json")
    assert run_jail(*flags).returncode != 0
    (config / "env.sh").unlink()
    (config / "env.sh").write_text("env.sh")

    # Also protect the destination of a dangling secret symlink, before first use.
    secret_target = base / "secret-target"
    secret_target.mkdir()
    (home / ".netrc").symlink_to(secret_target / "missing")
    rejected = run_jail("--rw", str(secret_target), "--backend", "bwrap", "--dry-run", "--", "/bin/true")
    assert rejected.returncode != 0 and "overlaps protected path" in rejected.stderr, rejected
    (home / ".netrc").unlink()

    # Custom host PRE_COMMIT_HOME under ~/.cache is also hidden while jailed PRE_COMMIT_HOME stays isolated.
    custom_pc = home / ".cache/custom-pre-commit"
    custom_pc.mkdir(parents=True)
    custom_pc_dry = run_jail(
        "--backend", "bwrap", "--dry-run", "--", "/bin/true",
        extra_env={"PRE_COMMIT_HOME": str(custom_pc)},
    )
    assert custom_pc_dry.returncode == 0, custom_pc_dry.stderr
    assert str(custom_pc.resolve()) in json.loads(custom_pc_dry.stdout)["hide_home_dirs"], custom_pc_dry.stdout

    # Any symlinked gh-agent directory (e.g. pointing to ~/.config/gh or ~/.config/chezmoi) fails closed.
    gh_symlink_home = base / "gh-symlink-home"
    (gh_symlink_home / ".config/chezmoi").mkdir(parents=True)
    (gh_symlink_home / ".config/chezmoi/key.txt").write_text("SECRET_AGE_KEY\n")
    (gh_symlink_home / ".config/gh-agent").symlink_to(gh_symlink_home / ".config/chezmoi")
    gh_symlink_ws = gh_symlink_home / "work"
    gh_symlink_ws.mkdir()
    gh_sym_dry = run_jail(
        "--workspace", str(gh_symlink_ws), "--backend", "bwrap", "--dry-run", "--", "/bin/true",
        extra_env={"HOME": str(gh_symlink_home), "XDG_CONFIG_HOME": str(gh_symlink_home / ".config")},
        pass_workspace=False,
    )
    assert gh_sym_dry.returncode == 0, gh_sym_dry.stderr
    assert json.loads(gh_sym_dry.stdout)["gh_agent_active"] is False, gh_sym_dry.stdout

    # Extra --rw Git repositories must also receive .git/{hooks,config} RO overrides.
    extra_repo = base / "extra-git-repo"
    (extra_repo / ".git/hooks").mkdir(parents=True)
    (extra_repo / ".git/hooks/pre-commit").write_text("#!/bin/sh\nexit 0\n")
    (extra_repo / ".git/config").write_text("[core]\n\trepositoryformatversion = 0\n")
    extra_repo_dry = run_jail("--rw", str(extra_repo), "--backend", "bwrap", "--dry-run", "--", "/bin/true")
    assert extra_repo_dry.returncode == 0, extra_repo_dry.stderr
    extra_repo_plan = json.loads(extra_repo_dry.stdout)
    assert str(extra_repo / ".git/hooks") in extra_repo_plan["ro_overrides"], extra_repo_plan
    assert str(extra_repo / ".git/config") in extra_repo_plan["ro_overrides"], extra_repo_plan

    # Local defaults, environment, explicit flags, then mandatory boundaries.
    def dry_plan(*args, extra_env=None, reject=False):
        result = run_jail(*args, "--backend", "bwrap", "--dry-run", "--", "/bin/true",
                          extra_env=extra_env, pass_workspace="--workspace" not in args)
        assert result.returncode == int(reject), (args, result)
        return result.stderr if reject else json.loads(result.stdout)

    state = Path(env["XDG_STATE_HOME"]) / "dotfiles/jail"
    state.mkdir(parents=True, mode=0o700)
    overrides = state / "overrides.json"
    nested = extra_dir / "readonly"
    nested.mkdir()
    keys = ("allow_ssh", "allow_herdr", "allow_x11", "mask_gh")
    saved_rw = [{"path": str(extra_dir), "enabled": True}, {"path": str(base / "offline"), "enabled": True}]
    saved = {
        **dict.fromkeys(keys, True),
        "schema_version": 1,
        "extra_ro": [{"path": str(nested), "enabled": True}, {"path": str(home / ".ssh"), "enabled": False}],
        "extra_rw": saved_rw,
    }
    overrides.write_text(json.dumps(saved))
    overrides.chmod(0o600)
    local = dry_plan()
    assert all(local[k] for k in keys), local
    assert local["extra_ro"] == [str(nested)] and local["extra_rw"] == [str(extra_dir)], local
    assert str(nested) in local["ro_overrides"] and str(nested) in local["ro_dirs"], local
    assert local["ro_overrides"].index(str(nested)) < local["ro_overrides"].index(str(ws / ".git/config"))
    relocated = {"XDG_STATE_HOME": str(home / ".cache")}
    assert "protected path" in dry_plan("--strict", extra_env=relocated, reject=True)
    machine_policy = base / "state-policy.json"
    machine_policy.write_text(json.dumps({"secrets": {}, "jail": {"machine_rw_dirs": [str(state)]}}))
    machine_policy.chmod(0o644)
    assert str(state) not in dry_plan("--policy", str(machine_policy))["rw_dirs"]
    inherited: dict[str, str] = {"DOTFILES_JAIL_" + k.upper(): "0" for k in keys}
    inherited.update(DOTFILES_JAIL_RO=str(alt_ws), DOTFILES_JAIL_RW=str(env_extra_dir))
    merged = dry_plan(extra_env=inherited)
    assert not any(merged[k] for k in keys), merged
    assert set(merged["extra_ro"]) == {str(alt_ws), str(nested)}
    assert set(merged["extra_rw"]) == {str(env_extra_dir), str(extra_dir)}
    positive = ("--allow-ssh", "--allow-herdr", "--allow-x11", "--mask-gh")
    explicit = dry_plan(*positive, extra_env=inherited)
    assert all(explicit[k] for k in keys)
    inherited.update({"DOTFILES_JAIL_" + k.upper(): "1" for k in keys})
    for flags in [("--strict",), ("--no-ssh", "--no-herdr", "--no-x11", "--no-mask-gh", "--no-ro", "--no-rw")]:
        limited = dry_plan(*flags, extra_env=inherited)
        assert not any(limited[k] for k in (*keys, "extra_ro", "extra_rw")), limited
    strict = dry_plan("--strict", "--allow-ssh", "--ro", str(alt_ws), "--rw", str(extra_dir), extra_env=inherited)
    assert strict["allow_ssh"] and not strict["allow_herdr"] and not strict["mask_gh"], strict
    assert strict["extra_ro"] == [str(alt_ws)] and strict["extra_rw"] == [str(extra_dir)]
    for forbidden in [home, base, home / ".ssh", home / ".secrets", home / ".config/gh", fake_runtime]:
        assert "refusing" in dry_plan("--ro", str(forbidden), reject=True)
    for flag in ["--workspace", "--rw"]:
        assert "protected path" in dry_plan("--strict", flag, str(state), reject=True)
    saved_rw.append({"path": str(home / ".ssh/offline"), "enabled": True})
    overrides.write_text(json.dumps(saved))
    assert "protected path" in dry_plan(reject=True)
    for content, mode in [("{", 0o600), ('{"schema_version":1}', 0o644)]:
        overrides.write_text(content)
        overrides.chmod(mode)
        assert "agent jail reset" in dry_plan(reject=True)
        assert not dry_plan("--strict")["allow_ssh"]
    overrides.unlink()

    # Non-socket regular files passed as WAYLAND_DISPLAY / HERDR_SOCKET_PATH must never be bound.
    bad_sock_dry = run_jail(
        "--backend", "bwrap", "--allow-herdr", "--dry-run", "--", "/bin/true",
        extra_env={"WAYLAND_DISPLAY": str(not_a_socket), "HERDR_SOCKET_PATH": str(not_a_socket)},
    )
    assert bad_sock_dry.returncode == 0, bad_sock_dry.stderr
    assert str(not_a_socket) not in json.loads(bad_sock_dry.stdout)["allowed_sockets"]

    # A Wayland socket must resolve inside XDG_RUNTIME_DIR, even via symlinks.
    with socket.socket(socket.AF_UNIX) as outside, socket.socket(socket.AF_UNIX) as wayland:
        outside.bind(str(base / "outside.sock"))
        (fake_runtime / "outside").symlink_to(base / "outside.sock")
        wayland.bind(str(fake_runtime / "wayland-0"))
        for display, expected in (("outside", []), ("wayland-0", [str(fake_runtime / "wayland-0")])):
            dry = run_jail("--backend", "bwrap", "--dry-run", "--", "/bin/true",
                           extra_env={"WAYLAND_DISPLAY": display})
            assert dry.returncode == 0 and json.loads(dry.stdout)["allowed_sockets"] == expected, dry

    # --mask-gh disables ~/.config/gh-agent inside the sandbox.
    dry_mask_gh = run_jail("--backend", "bwrap", "--mask-gh", "--dry-run", "--", "/bin/true")
    assert dry_mask_gh.returncode == 0, dry_mask_gh.stderr
    mask_gh_plan = json.loads(dry_mask_gh.stdout)
    assert mask_gh_plan["gh_agent_active"] is False
    assert str(home / ".config/gh-agent") not in mask_gh_plan["ro_dirs"]

    # --allow-herdr and --allow-ssh opt in explicitly to their respective validated sockets + public ~/.ssh.
    dry_optin = run_jail("--backend", "bwrap", "--allow-herdr", "--allow-ssh", "--allow-x11", "--dry-run", "--", "/bin/true")
    assert dry_optin.returncode == 0, dry_optin.stderr
    optin_plan = json.loads(dry_optin.stdout)
    assert optin_plan["allow_herdr"] is True and optin_plan["allow_ssh"] is True and optin_plan["allow_x11"] is True
    assert str(real_herdr_sock) in optin_plan["allowed_sockets"]
    assert str(real_ssh_sock) in optin_plan["allowed_sockets"]
    assert str(home / ".ssh/id_ed25519.pub") in optin_plan["ro_files"]
    assert str(home / ".ssh/config") in optin_plan["ro_files"]
    assert str(home / ".ssh/id_ed25519") not in optin_plan["ro_files"]

    # Claude profile mounts ~/.claude RW (no single-file ~/.claude.json bind mount).
    dry_claude = run_jail("--backend", "bwrap", "--wrap", "claude", "--dry-run")
    assert dry_claude.returncode == 0, dry_claude.stderr
    claude_plan = json.loads(dry_claude.stdout)
    assert str(home / ".claude") in claude_plan["rw_dirs"]
    assert claude_plan["rw_files"] == []

    # Launching from a repo subdirectory mounts repo root RO, subdir RW, and repo/.git RW with hooks/config RO.
    ws_sub = ws / "sub"
    ws_sub.mkdir()
    (ws / "sibling.txt").write_text("SIBLING_RO\n")
    dry_sub_ws = run_jail("--workspace", str(ws_sub), "--backend", "bwrap", "--dry-run", "--", "/bin/true", pass_workspace=False)
    assert dry_sub_ws.returncode == 0, dry_sub_ws.stderr
    sub_ws_plan = json.loads(dry_sub_ws.stdout)
    assert sub_ws_plan["repo_root"] == str(ws.resolve()), sub_ws_plan
    assert str(ws.resolve()) in sub_ws_plan["ro_dirs"], sub_ws_plan
    assert str(ws_sub.resolve()) in sub_ws_plan["rw_dirs"], sub_ws_plan
    assert str((ws / ".git").resolve()) in sub_ws_plan["rw_dirs"], sub_ws_plan
    assert str((ws / ".git/hooks").resolve()) in sub_ws_plan["ro_overrides"], sub_ws_plan
    assert str((ws / ".git/config").resolve()) in sub_ws_plan["ro_overrides"], sub_ws_plan

    # Agent-scoped plan allows ONLY the invoked agent's own auth file while masking others,
    # and auto-adapts codex sandbox flag + -C/--add-dir + DOTFILES_JAIL_RW.
    dry_codex = run_jail(
        "--backend",
        "bwrap",
        "--wrap",
        "codex",
        "--dry-run",
        "--",
        "-C",
        str(alt_ws),
        "--add-dir",
        str(extra_dir),
        "hello",
        extra_env={"DOTFILES_JAIL_RW": str(env_extra_dir)},
        pass_workspace=False,
    )
    assert dry_codex.returncode == 0, dry_codex.stderr
    codex_plan = json.loads(dry_codex.stdout)
    assert str(home / ".codex/auth.json") not in codex_plan["masked_files"]
    assert str(home / ".pi/agent/auth.json") in codex_plan["masked_files"]
    assert str(home / ".ssh/id_ed25519") in codex_plan["masked_files"]
    assert codex_plan["workspace"] == str(alt_ws.resolve())
    assert str(extra_dir.resolve()) in codex_plan["rw_dirs"]
    assert str(env_extra_dir.resolve()) in codex_plan["rw_dirs"]
    assert codex_plan["command"][:4] == ["codex", "-s", "danger-full-access", "--no-daemon"]

    # Explicit user --sandbox flag on codex is preserved while still injecting --no-daemon.
    dry_codex_ro = run_jail("--backend", "bwrap", "--wrap", "codex", "--dry-run", "--", "--sandbox", "read-only")
    assert dry_codex_ro.returncode == 0, dry_codex_ro.stderr
    assert json.loads(dry_codex_ro.stdout)["command"] == ["codex", "--no-daemon", "--sandbox", "read-only"]

    # Explicit --no-daemon is not duplicated; explicit --remote suppresses --no-daemon.
    dry_codex_nodaemon = run_jail("--backend", "bwrap", "--wrap", "codex", "--dry-run", "--", "--no-daemon", "hello")
    assert dry_codex_nodaemon.returncode == 0, dry_codex_nodaemon.stderr
    assert json.loads(dry_codex_nodaemon.stdout)["command"] == ["codex", "-s", "danger-full-access", "--no-daemon", "hello"]

    for remote_args in (
        ["--remote", "ws://127.0.0.1:9000"],
        ["--remote=unix:///tmp/demo.sock"],
        ["resume", "--remote", "ws://127.0.0.1:9000"],
    ):
        dry_remote = run_jail("--backend", "bwrap", "--wrap", "codex", "--dry-run", "--", *remote_args)
        assert dry_remote.returncode == 0, dry_remote.stderr
        cmd_out = json.loads(dry_remote.stdout)["command"]
        assert cmd_out == ["codex", "-s", "danger-full-access", *remote_args], cmd_out

    # Explicit `agent-jail --mask-gh -- codex <subcmd>` injects flags before subcommands.
    for subcmd_args in (
        ["resume", "--last"],
        ["fork", "--last"],
        ["exec", "summarize"],
    ):
        dry_sub = run_jail("--backend", "bwrap", "--mask-gh", "--dry-run", "--", "codex", *subcmd_args)
        assert dry_sub.returncode == 0, dry_sub.stderr
        sub_plan = json.loads(dry_sub.stdout)
        assert sub_plan["command"] == ["codex", "-s", "danger-full-access", "--no-daemon", *subcmd_args], sub_plan
        assert sub_plan["gh_agent_active"] is False
        assert str(home / ".codex/auth.json") not in sub_plan["masked_files"]

    # Codex passthrough subcommands and meta flags receive no injected flags.
    for passthrough_args in (["--version"], ["login"]):
        dry_pt = run_jail("--backend", "bwrap", "--dry-run", "--", "codex", *passthrough_args)
        assert dry_pt.returncode == 0, dry_pt.stderr
        assert json.loads(dry_pt.stdout)["command"] == ["codex", *passthrough_args]

    # --wrap agy injects --dangerously-skip-permissions for interactive runs only.
    dry_agy = run_jail("--backend", "bwrap", "--wrap", "agy", "--dry-run")
    assert dry_agy.returncode == 0, dry_agy.stderr
    assert json.loads(dry_agy.stdout)["command"] == ["agy", "--dangerously-skip-permissions"]

    # Verify DOTFILES_NO_JAIL=1 and DOTFILES_AGENT_JAIL=1 wrapper semantics with stub binaries.
    stub_bin = ws / "stub-bin"
    stub_bin.mkdir()
    for name in AGENTS:
        stub = stub_bin / name
        stub.write_text("#!/bin/sh\nprintf 'JAIL=%s ARGS=%s\\n' \"${DOTFILES_AGENT_JAIL:-0}\" \"$*\"\n")
        stub.chmod(0o755)
    stub_env = {"PATH": f"{stub_bin}:{env.get('PATH', '')}"}

    r_no_jail_codex = run_jail("--wrap", "codex", "--", "hi", extra_env={**stub_env, "DOTFILES_NO_JAIL": "1"})
    assert r_no_jail_codex.returncode == 0 and r_no_jail_codex.stdout.strip() == "JAIL=0 ARGS=hi", r_no_jail_codex

    r_nested_codex = run_jail("--wrap", "codex", "--", "hi", extra_env={**stub_env, "DOTFILES_AGENT_JAIL": "1"})
    assert r_nested_codex.returncode == 0
    assert r_nested_codex.stdout.strip() == "JAIL=1 ARGS=-s danger-full-access --no-daemon hi", r_nested_codex

    # Verify interactive dot_zshrc and dot_bashrc wrap all four agents uniformly.
    shim = home / ".local/share/mise/shims/dotfiles"
    shim.parent.mkdir(parents=True, exist_ok=True)
    shim.write_text(
        '#!/bin/sh\ncase "$1" in\n'
        '  jail) echo "ENGINE:$*"; shift; [ "$TRACE_ONLY" = 1 ] && exit 0; '
        f'exec "{dotfiles_bin}" jail --backend bwrap "$@" ;;\n'
        '  *) exit 1 ;;\nesac\n'
    )
    shim.chmod(0o755)
    shell_env = {**env, **stub_env, "TRACE_ONLY": "0"}
    for shell_bin in ("bash", "zsh"):
        if not shutil.which(shell_bin):
            continue
        block = agent_wrappers(shell_bin)
        script = block + """
claude hi
codex hi
codex login
agy hi
pi hi
pi auth check --provider openai
pi mcp login docs
pi mcp list
pi uninstall demo
"""
        sh_res = subprocess.run([shell_bin, "-f", "-c", script], env={**shell_env, "TRACE_ONLY": "1"},
                                text=True, capture_output=True, check=True)
        lines = sh_res.stdout.strip().splitlines()
        assert lines == [
            "ENGINE:jail --wrap claude -- hi",
            "ENGINE:jail --wrap codex -- hi",
            "ENGINE:jail --wrap codex -- login",
            "ENGINE:jail --wrap agy -- hi",
            "ENGINE:jail --wrap pi -- hi",
            "ENGINE:jail --wrap pi -- auth check --provider openai",
            "ENGINE:jail --wrap pi -- mcp login docs",
            "ENGINE:jail --wrap pi -- mcp list",
            "ENGINE:jail --wrap pi -- uninstall demo",
        ], (shell_bin, lines, sh_res.stderr)
        # Only agent-jail, never the shell wrapper, decides passthrough.
        for agent, args in (("codex", "login"), ("pi", "mcp login docs"), ("agy", "--version")):
            output = subprocess.check_output([shell_bin, "-f", "-c", block + f"{agent} {args}"], env=shell_env, text=True)
            assert output.splitlines() == [f"ENGINE:jail --wrap {agent} -- {args}", f"JAIL=0 ARGS={args}"]

    for pi_sub in (["auth", "check", "--provider", "openai"], ["mcp", "login", "docs"], ["mcp", "add", "docs", "--url", "https://example.com"], ["uninstall", "demo"]):
        r_pi_pt = run_jail("--wrap", "pi", "--", *pi_sub, extra_env=stub_env)
        assert r_pi_pt.returncode == 0
        assert r_pi_pt.stdout.strip() == f"JAIL=0 ARGS={' '.join(pi_sub)}", r_pi_pt

    # `pi mcp list` connects to and spawns enabled stdio MCP servers, so it stays jailed.
    dry_pi_mcp_list = run_jail("--backend", "bwrap", "--dry-run", "--", "pi", "mcp", "list")
    assert dry_pi_mcp_list.returncode == 0 and json.loads(dry_pi_mcp_list.stdout)["command"] == ["pi", "mcp", "list"]

    r_no_jail_agy = run_jail("--wrap", "agy", "--", "hi", extra_env={**stub_env, "DOTFILES_NO_JAIL": "1"})
    assert r_no_jail_agy.returncode == 0
    assert r_no_jail_agy.stdout.strip() == "JAIL=0 ARGS=--dangerously-skip-permissions hi", r_no_jail_agy

    r_passthrough_agy = run_jail("--wrap", "agy", "--", "--version", extra_env=stub_env)
    assert r_passthrough_agy.returncode == 0
    assert r_passthrough_agy.stdout.strip() == "JAIL=0 ARGS=--version", r_passthrough_agy

    # 2. Live bwrap enforcement (when permitted by host/container).
    # Seed local TCP listeners to test Landlock ABI v4+ kernel TCP port blocking
    # under bwrap when supported by the host kernel.
    abi = landlock_abi_version()
    has_landlock_net = abi >= 4
    if os.environ.get("DOTFILES_REQUIRE_BWRAP") == "1" and not has_landlock_net:
        raise AssertionError(f"DOTFILES_REQUIRE_BWRAP=1 requires Landlock ABI v4+ (got v{abi})")
    blocked_srv = allowed_srv = None
    blocked_port = allowed_port = None
    if has_landlock_net:
        blocked_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        blocked_srv.bind(("127.0.0.1", 0))
        blocked_srv.listen(4)
        blocked_port = blocked_srv.getsockname()[1]
        allowed_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        allowed_srv.bind(("127.0.0.1", 0))
        allowed_srv.listen(4)
        allowed_port = allowed_srv.getsockname()[1]
        policy_with_machine["jail"]["blocked_tcp_ports"] = [23001, blocked_port]
        (home / ".config/dotfiles/policy.json").write_text(json.dumps(policy_with_machine))

    def assert_kernel_port_block(backend_name, workspace_dir=None):
        if not has_landlock_net:
            return
        probe_script = (
            "import errno, socket, sys\n"
            f"s1 = socket.socket()\n"
            "try:\n"
            f"    s1.connect(('127.0.0.1', {blocked_port}))\n"
            "    print('BLOCKED_CONNECTED_BAD')\n"
            "    sys.exit(2)\n"
            "except OSError as e:\n"
            "    assert e.errno == errno.EACCES, e\n"
            "    print('BLOCKED_EACCES')\n"
            "finally:\n"
            "    s1.close()\n"
            "with socket.socket() as mesh:\n"
            "    assert mesh.connect_ex(('127.0.0.1', 23004)) == errno.EACCES\n"
            "s2 = socket.socket()\n"
            f"s2.connect(('127.0.0.1', {allowed_port}))\n"
            "s2.close()\n"
            "print('ALLOWED_OK')\n"
        )
        if workspace_dir is not None:
            res = run_jail(
                "--workspace",
                str(workspace_dir),
                "--backend",
                backend_name,
                "--",
                sys.executable,
                "-c",
                probe_script,
                pass_workspace=False,
            )
        else:
            res = run_jail("--backend", backend_name, "--", sys.executable, "-c", probe_script)
        assert res.returncode == 0, (backend_name, res.stdout, res.stderr)
        assert "BLOCKED_EACCES" in res.stdout and "ALLOWED_OK" in res.stdout, (backend_name, res.stdout)

    try:
        if bwrap_ok:
            if Path("/run/dbus").is_dir():
                partial.write_text(json.dumps({"secrets": {}, "jail": {"hide_system_dirs": []}}))
                hidden = run_jail("--policy", str(partial), "--backend", "bwrap", "--",
                                  "sh", "-c", 'test ! -S /run/dbus/system_bus_socket')
                assert hidden.returncode == 0, hidden.stderr
            for shell in ("bash", "zsh"):
                if shutil.which(shell):
                    output = subprocess.check_output(
                        [shell, "-f", "-c", agent_wrappers(shell) + "codex hi"], cwd=ws, env=shell_env, text=True,
                    )
                    assert output.splitlines() == [
                        "ENGINE:jail --wrap codex -- hi", "JAIL=1 ARGS=-s danger-full-access --no-daemon hi",
                    ], output
            # Deny-by-default $HOME allowlist: unlisted files, secrets, rbw, personal gh,
            # host zsh completion cache, uv/hf/cargo credentials, and private keys are invisible.
            for hidden_path, needle in (
                (home / "outside.txt", "unlisted-home-file"),
                (home / ".config/chezmoi/chezmoi.toml", 'machine = "test"'),
                *((path, "HOST_ONLY") for path in protected_files),
                *((d / "secret", "HOST_ONLY") for d in protected_dirs),
                (home / ".ssh/id_ed25519", "SECRET_SSH_KEY"),
                (home / ".ssh/id_ed25519.pub", "AAAAC3PUBLIC"),
                (home / ".config/chezmoi/key.txt", "SECRET_AGE_KEY"),
                (home / ".secrets/private.txt", "SECRET_STORE"),
                (home / ".config/gh/hosts.yml", "personal-full-priv"),
                (home / ".config/rbw/config.json", "rbw-secret"),
                (home / ".cache/rbw/db.json", "RBW_CACHE_SECRET"),
                (home / ".cache/zsh/zcompdump-5.9", "host zsh completion dump"),
                (home / ".cache/pre-commit/hook.py", "host pre-commit hook"),
                (home / ".cache/nvim/luac/init.lua", "host nvim bytecode cache"),
                (home / ".cache/huggingface/token", "HF_CACHE_SECRET"),
                (home / ".cache/huggingface/stored_tokens", "HF_STORED_SECRET"),
                (home / ".local/share/uv/credentials/credentials.toml", "UV_SECRET"),
                (home / ".config/dotfiles/alma/relay.url", "relay.example.com"),
                (home / ".cargo/credentials.toml", "CARGO_SECRET"),
            ):
                r = run_jail("--backend", "bwrap", "--", "/bin/cat", str(hidden_path))
                assert needle not in r.stdout, (hidden_path, r)
            # Writing into ~/.cache/zsh, ~/.cache/pre-commit, or ~/.cache/nvim inside
            # bwrap must hit ephemeral tmpfs, never mutating host shell/hook/Neovim caches.
            r = run_jail("--backend", "bwrap", "--", "/bin/sh", "-c", f"echo pwn > {home / '.cache/zsh/zcompdump-5.9'}")
            assert "host zsh completion dump" in (home / ".cache/zsh/zcompdump-5.9").read_text(), r
            r = run_jail("--backend", "bwrap", "--", "/bin/sh", "-c", f"echo pwn > {home / '.cache/pre-commit/hook.py'}")
            assert "host pre-commit hook" in (home / ".cache/pre-commit/hook.py").read_text(), r
            r = run_jail("--backend", "bwrap", "--", "/bin/sh", "-c", f"mkdir -p {home / '.cache/nvim/luac'} && echo pwn > {home / '.cache/nvim/luac/init.lua'}")
            assert r.returncode == 0 and "host nvim bytecode cache" in (home / ".cache/nvim/luac/init.lua").read_text(), r
            r_pc = run_jail(
                "--backend",
                "bwrap",
                "--",
                "/bin/sh",
                "-c",
                'printf "%s|%s|%s" "${PRE_COMMIT_HOME:-}" "${LLS_LOG_PATH:-}" "${LLS_META_PATH:-}"',
            )
            assert r_pc.returncode == 0 and r_pc.stdout == (
                f"{home / '.cache/dotfiles-agent-pre-commit'}|"
                f"{home / '.cache/dotfiles-agent-lua-ls/log'}|"
                f"{home / '.cache/dotfiles-agent-lua-ls/meta'}"
            ), r_pc
            # Extra --rw Git repo also keeps .git/hooks and .git/config RO under live bwrap.
            r = run_jail("--rw", str(extra_repo), "--backend", "bwrap", "--", "/bin/sh", "-c", f"echo bad > {extra_repo / '.git/hooks/pre-commit'}")
            assert r.returncode != 0, "bwrap allowed write to extra --rw repo .git/hooks"
            # Carbon-3 + R2-P0: absent secrets under writable ~/.cache are isolated via
            # 0700 parent-dir tmpfs so post-launch creation AND host-side atomic credential
            # replacement (`os.replace`) NEVER leak into an already-running jail, while safe
            # Hugging Face cache subdirs (hub/) remain accessible.
            fresh_home = base / "fresh-post-launch-home"
            (fresh_home / ".cache").mkdir(parents=True)
            fresh_ws = fresh_home / "work"
            fresh_ws.mkdir()
            fresh_dry = run_jail(
                "--workspace", str(fresh_ws), "--backend", "bwrap", "--dry-run", "--", "/bin/true",
                extra_env={"HOME": str(fresh_home), "XDG_CONFIG_HOME": str(fresh_home / ".config")},
                pass_workspace=False,
            )
            assert fresh_dry.returncode == 0, fresh_dry.stderr
            fresh_plan = json.loads(fresh_dry.stdout)
            assert str(fresh_home / ".cache/rbw") in fresh_plan["masked_dirs"], fresh_plan["masked_dirs"]
            assert str(fresh_home / ".cache/huggingface") in fresh_plan["masked_dirs"], fresh_plan["masked_dirs"]
            assert str(fresh_home / ".cache/huggingface/token") in fresh_plan["masked_files"], fresh_plan["masked_files"]
            assert not (fresh_home / ".cache/rbw").exists(), "--dry-run must not create host stubs"
            assert not (fresh_home / ".cache/huggingface").exists(), "--dry-run must not create host stubs"
            fresh_live = run_jail(
                "--workspace", str(fresh_ws), "--backend", "bwrap", "--", "/bin/sh", "-c",
                f"echo pwn > {fresh_home / '.cache/rbw/db.json'} && ! (echo pwn > {fresh_home / '.cache/huggingface/token'})",
                extra_env={"HOME": str(fresh_home), "XDG_CONFIG_HOME": str(fresh_home / ".config")},
                pass_workspace=False,
            )
            assert fresh_live.returncode == 0, fresh_live.stderr
            assert (fresh_home / ".cache/rbw").is_dir() and ((fresh_home / ".cache/rbw").stat().st_mode & 0o777) == 0o700
            assert not (fresh_home / ".cache/rbw/db.json").exists(), "sandbox write escaped .cache/rbw tmpfs"
            assert (fresh_home / ".cache/huggingface").is_dir() and ((fresh_home / ".cache/huggingface").stat().st_mode & 0o777) == 0o700
            assert not (fresh_home / ".cache/huggingface/token").exists(), "parent tmpfs avoids bogus empty host token stub"

            # Synchronized long-lived bwrap test for host-side atomic credential replacement.
            rot_home = base / "atomic-rot-home"
            (rot_home / ".cache/huggingface/hub/models--demo").mkdir(parents=True)
            (rot_home / ".cache/huggingface/hub/models--demo/weights.bin").write_text("DEMO_WEIGHTS\n")
            (rot_home / ".cache/huggingface/token").write_text("INITIAL_SECRET\n")
            rot_ws = rot_home / "work"
            rot_ws.mkdir()
            go_flag = rot_ws / "go.flag"
            ready_flag = rot_ws / "ready.flag"
            rot_script = (
                f"cat {rot_home / '.cache/huggingface/token'} 2>/dev/null; "
                f"touch {ready_flag}; "
                f"while [ ! -f {go_flag} ]; do sleep 0.05; done; "
                f"printf 'TOK='; cat {rot_home / '.cache/huggingface/token'} 2>/dev/null; echo; "
                f"printf 'STORED='; cat {rot_home / '.cache/huggingface/stored_tokens'} 2>/dev/null; echo; "
                f"printf 'HUB='; cat {rot_home / '.cache/huggingface/hub/models--demo/weights.bin'} 2>/dev/null; echo"
            )
            rot_env = {**env, "HOME": str(rot_home), "XDG_CONFIG_HOME": str(rot_home / ".config")}
            rot_proc = subprocess.Popen(
                [str(dotfiles_bin), "jail", "--workspace", str(rot_ws), "--backend", "bwrap", "--", "/bin/sh", "-c", rot_script],
                env=rot_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 10.0
                while not ready_flag.exists() and time.monotonic() < deadline:
                    assert rot_proc.poll() is None, rot_proc.communicate()
                    time.sleep(0.05)
                assert ready_flag.exists(), "long-lived bwrap jail failed to signal READY"
                # Host atomically replaces token via tmp+os.replace AND creates stored_tokens post-launch.
                tmp_tok = rot_home / ".cache/huggingface/.token.tmp"
                tmp_tok.write_text("ROTATED_ATOMIC_SECRET\n")
                os.replace(tmp_tok, rot_home / ".cache/huggingface/token")
                (rot_home / ".cache/huggingface/stored_tokens").write_text("POST_LAUNCH_STORED_SECRET\n")
                go_flag.write_text("go\n")
                rot_out, rot_err = rot_proc.communicate(timeout=15)
            finally:
                if rot_proc.poll() is None:
                    rot_proc.kill()
                    rot_proc.wait()
            assert rot_proc.returncode == 0, (rot_out, rot_err)
            assert "INITIAL_SECRET" not in rot_out, rot_out
            assert "ROTATED_ATOMIC_SECRET" not in rot_out, f"atomic rename bypassed secret mask: {rot_out}"
            assert "POST_LAUNCH_STORED_SECRET" not in rot_out, f"post-launch secret leaked: {rot_out}"
            assert "HUB=DEMO_WEIGHTS" in rot_out, f"safe HF hub cache should remain accessible: {rot_out}"

            # R3-P0 + R4-P0: absent credentials & atomic replacement under RO mounts (direct,
            # symlinked home_ro_dirs, and --allow-ssh) must be isolated via parent-dir tmpfs.
            ro_home = base / "ro-rot-home"
            (ro_home / ".config/ro-tool").mkdir(parents=True)
            (ro_home / ".config/real-ro-tool").mkdir(parents=True)
            (ro_home / ".config/link-ro-tool").symlink_to(ro_home / ".config/real-ro-tool")
            (ro_home / ".ssh/config.d").mkdir(parents=True)
            ro_ws = ro_home / "work"
            ro_ws.mkdir()
            ro_pol = base / "ro-rot-policy.json"
            # Also verify a symlinked credential whose lexical AND canonical paths are both
            # inside the same exposed dir masks the resolved destination across atomic replacement.
            (ro_home / ".config/ro-tool/dest").mkdir(parents=True)
            (ro_home / ".config/ro-tool/dest/real-secret").write_text("INIT_DEST_SECRET\n")
            (ro_home / ".config/ro-tool/link-secret").symlink_to(ro_home / ".config/ro-tool/dest/real-secret")
            ro_pol.write_text(json.dumps({
                "secrets": {
                    "masked_files": [
                        ".config/ro-tool/sub/secret",
                        ".config/ro-tool/link-secret",
                        ".config/real-ro-tool/sub/secret",
                        ".ssh/config.d/secret",
                    ],
                },
                "jail": {
                    "home_ro_dirs": [".config/ro-tool", ".config/link-ro-tool"],
                },
            }))
            ro_pol.chmod(0o644)
            ro_ready = ro_ws / "ready.flag"
            ro_go = ro_ws / "go.flag"
            ro_script = (
                f"touch {ro_ready}; "
                f"while [ ! -f {ro_go} ]; do sleep 0.05; done; "
                f"printf 'RO='; cat {ro_home / '.config/ro-tool/sub/secret'} 2>/dev/null; echo; "
                f"printf 'DEST='; cat {ro_home / '.config/ro-tool/dest/real-secret'} 2>/dev/null; echo; "
                f"printf 'SYM='; cat {ro_home / '.config/link-ro-tool/sub/secret'} 2>/dev/null; echo; "
                f"printf 'SSH='; cat {ro_home / '.ssh/config.d/secret'} 2>/dev/null; echo"
            )
            ro_env = {**env, "HOME": str(ro_home), "XDG_CONFIG_HOME": str(ro_home / ".config")}
            ro_proc = subprocess.Popen(
                [
                    str(dotfiles_bin), "jail", "--policy", str(ro_pol), "--allow-ssh",
                    "--workspace", str(ro_ws), "--backend", "bwrap", "--", "/bin/sh", "-c", ro_script,
                ],
                env=ro_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            try:
                deadline = time.monotonic() + 10.0
                while not ro_ready.exists() and time.monotonic() < deadline:
                    assert ro_proc.poll() is None, ro_proc.communicate()
                    time.sleep(0.05)
                assert ro_ready.exists(), "ro-rot bwrap jail failed to signal READY"
                # Host creates & atomically replaces credentials inside direct RO, symlinked cred dest, symlinked RO, and SSH config.d.
                (ro_home / ".config/ro-tool/sub").mkdir(parents=True, exist_ok=True)
                tmp_ro = ro_home / ".config/ro-tool/sub/.secret.tmp"
                tmp_ro.write_text("RO_ATOMIC_SECRET\n")
                os.replace(tmp_ro, ro_home / ".config/ro-tool/sub/secret")
                tmp_dest = ro_home / ".config/ro-tool/dest/.real-secret.tmp"
                tmp_dest.write_text("DEST_ATOMIC_SECRET\n")
                os.replace(tmp_dest, ro_home / ".config/ro-tool/dest/real-secret")
                (ro_home / ".config/real-ro-tool/sub").mkdir(parents=True, exist_ok=True)
                tmp_sym = ro_home / ".config/real-ro-tool/sub/.secret.tmp"
                tmp_sym.write_text("SYM_RO_ATOMIC_SECRET\n")
                os.replace(tmp_sym, ro_home / ".config/real-ro-tool/sub/secret")
                tmp_ssh = ro_home / ".ssh/config.d/.secret.tmp"
                tmp_ssh.write_text("SSH_ATOMIC_SECRET\n")
                os.replace(tmp_ssh, ro_home / ".ssh/config.d/secret")
                ro_go.write_text("go\n")
                ro_out, ro_err = ro_proc.communicate(timeout=15)
            finally:
                if ro_proc.poll() is None:
                    ro_proc.kill()
                    ro_proc.wait()
            assert ro_proc.returncode == 0, (ro_out, ro_err)
            assert "RO_ATOMIC_SECRET" not in ro_out, f"RO mount post-launch/atomic secret leaked: {ro_out}"
            assert "DEST_ATOMIC_SECRET" not in ro_out, f"Symlinked credential dest secret leaked: {ro_out}"
            assert "SYM_RO_ATOMIC_SECRET" not in ro_out, f"Symlinked RO mount secret leaked: {ro_out}"
            assert "SSH_ATOMIC_SECRET" not in ro_out, f"SSH config.d post-launch/atomic secret leaked: {ro_out}"

            # R2-P1: machine_rw_dirs pointing under ~/.config (e.g. systemd/user) must never mount writable.
            sysd_dir = home / ".config/systemd/user"
            sysd_dir.mkdir(parents=True, exist_ok=True)
            bad_pixi_pol = base / "bad-machine-rw-policy.json"
            bad_pixi_pol.write_text(json.dumps({"secrets": {}, "jail": {"machine_rw_dirs": [str(sysd_dir)]}}))
            bad_pixi_pol.chmod(0o644)
            r_sysd = run_jail("--policy", str(bad_pixi_pol), "--backend", "bwrap", "--dry-run", "--", "/bin/true")
            assert r_sysd.returncode == 0, r_sysd.stderr
            assert str(sysd_dir) not in json.loads(r_sysd.stdout)["rw_dirs"], r_sysd.stdout
            # Abstract AF_UNIX listener (e.g. abstract X11) is blocked under bwrap by default
            # on Landlock ABI v6+ and allowed only with --allow-x11.
            if abi >= 6:
                abs_name = f"\0dotfiles-jail-abstract-{os.getpid()}"
                abs_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                abs_srv.bind(abs_name)
                abs_srv.listen(4)
                try:
                    abs_probe = (
                        "import socket, sys\n"
                        "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n"
                        "try:\n"
                        f"    s.connect({abs_name!r})\n"
                        "    print('ABSTRACT_CONNECTED')\n"
                        "finally:\n"
                        "    s.close()\n"
                    )
                    r_abs_deny = run_jail("--backend", "bwrap", "--", sys.executable, "-c", abs_probe)
                    assert r_abs_deny.returncode != 0 and "ABSTRACT_CONNECTED" not in r_abs_deny.stdout, r_abs_deny
                    r_abs_allow = run_jail("--backend", "bwrap", "--allow-x11", "--", sys.executable, "-c", abs_probe)
                    assert r_abs_allow.returncode == 0 and "ABSTRACT_CONNECTED" in r_abs_allow.stdout, r_abs_allow
                finally:
                    abs_srv.close()
            # Host PATH bin dirs (~/.cargo/bin, ~/.local/share/pnpm/bin) stay read-only.
            for ro_bin in (home / ".cargo/bin/evil", home / ".local/share/pnpm/bin/evil"):
                r = run_jail("--backend", "bwrap", "--", "/bin/sh", "-c", f"echo pwn > {ro_bin}")
                assert r.returncode != 0 and not ro_bin.exists(), (ro_bin, r)
            # Allowlisted RO configs and scoped ~/.config/gh-agent remain readable.
            r = run_jail("--backend", "bwrap", "--", "/bin/cat", str(home / ".gitconfig"))
            assert r.returncode == 0 and "Test" in r.stdout, r
            r = run_jail("--backend", "bwrap", "--", "/bin/cat", str(config / "context.json"))
            assert r.returncode == 0 and "context.json" in r.stdout, r
            r = run_jail("--backend", "bwrap", "--", "/bin/cat", str(home / ".config/gh-agent/hosts.yml"))
            assert r.returncode == 0 and "scoped-agent-pat" in r.stdout, r
            # Neovim and interactive CLI/TUI configs are readable RO inside agent-jail.
            r = run_jail("--backend", "bwrap", "--", "/bin/cat", str(home / ".config/nvim/init.lua"))
            assert r.returncode == 0 and "host nvim init" in r.stdout, r
            r = run_jail("--backend", "bwrap", "--", "/bin/cat", str(home / ".local/share/nvim/site/pack/core/opt/demo.lua"))
            assert r.returncode == 0 and "host native plugin" in r.stdout, r
            for ro_cfg, expected in (
                (".config/yazi/yazi.toml", "show_hidden = true"),
                (".config/lazygit/config.yml", "diffRenderers"),
                (".config/fzf/local.opts", "--height=40%"),
                (".config/tmux/tmux.conf", "mouse on"),
                (".config/btop/btop.conf", "vim_keys = True"),
            ):
                r = run_jail("--backend", "bwrap", "--", "/bin/cat", str(home / ro_cfg))
                assert r.returncode == 0 and expected in r.stdout, (ro_cfg, r)
            # Synchronize over pipes so both reads come from the same jailed process.
            themes = home / ".config/dotfiles/themes"
            for slug in ("rose-pine", "rose-pine-moon"):
                pack = themes / "packs" / slug
                pack.mkdir(parents=True)
                (pack / "starship.toml").write_text(f'palette = "{slug}"\n')
                (pack / "fzf.opts").write_text(f"--label={slug}\n")
                (pack / "metadata.json").write_text(json.dumps({"slug": slug}))
            current = themes / "current"
            current.symlink_to("packs/rose-pine")
            probe = '''
import json, os
from pathlib import Path
root = Path(os.environ["XDG_CONFIG_HOME"]) / "dotfiles/themes/current"
def snapshot():
    slug = json.loads((root / "metadata.json").read_text())["slug"]
    assert (root / "starship.toml").read_text().strip() == f'palette = "{slug}"'
    assert (root / "fzf.opts").read_text().strip() == f"--label={slug}"
    print(slug, flush=True)
snapshot()
input()
snapshot()
'''
            with subprocess.Popen(
                [str(dotfiles_bin), "jail", "--workspace", str(ws), "--backend", "bwrap", "--",
                 sys.executable, "-c", probe], env=env, text=True, stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            ) as jailed:
                try:
                    assert jailed.stdout is not None
                    assert select.select([jailed.stdout], [], [], 10)[0], "jailed reader did not start"
                    assert jailed.stdout.readline().strip() == "rose-pine"
                    staged = themes / ".next"
                    staged.symlink_to("packs/rose-pine-moon")
                    staged.replace(current)
                    output, errors = jailed.communicate("continue\n", timeout=10)
                    assert jailed.returncode == 0 and output.strip() == "rose-pine-moon", (output, errors)
                finally:
                    if jailed.poll() is None:
                        jailed.kill()
            print("ok       running bwrap jail sees atomic theme switch")
            for ro_nvim in (
                current / "pwn.toml",
                home / ".config/nvim/pwn.lua",
                home / ".local/share/nvim/site/pack/core/opt/pwn.lua",
                home / ".config/yazi/pwn.toml",
            ):
                r = run_jail("--backend", "bwrap", "--", "/bin/sh", "-c", f"echo pwn > {ro_nvim}")
                assert r.returncode != 0 and not ro_nvim.exists(), (ro_nvim, r)
            # Inherited GH_TOKEN/GITHUB_TOKEN/DISPLAY/sockets are stripped by default; PID namespace is private.
            r = run_jail(
                "--backend",
                "bwrap",
                "--",
                "/bin/sh",
                "-c",
                'printf "%s|%s|%s|%s|%s|%s|%s|%s" "${GH_CONFIG_DIR:-}" "${GH_TOKEN:-}" "${GITHUB_TOKEN:-}" "${HERDR_SOCKET_PATH:-}" "${SSH_AUTH_SOCK:-}" "${DBUS_SESSION_BUS_ADDRESS:-}" "${BW_SESSION:-}" "${DISPLAY:-}"',
            )
            assert r.returncode == 0 and r.stdout == f"{home / '.config/gh-agent'}|||||||", r
            r_pid = run_jail("--backend", "bwrap", "--", sys.executable, "-c", "import os; print(os.getpid())")
            assert r_pid.returncode == 0 and int(r_pid.stdout.strip()) <= 2, r_pid
            # Claude profile exports CLAUDE_CONFIG_DIR=~/.claude; Pi exports PI_CODING_AGENT_DIR=~/.pi/agent.
            r_cc = run_jail("--backend", "bwrap", "--agent", "claude", "--", "/bin/sh", "-c", 'printf "%s" "${CLAUDE_CONFIG_DIR:-}"')
            assert r_cc.returncode == 0 and r_cc.stdout == str(home / ".claude"), r_cc
            r_pi_dir = run_jail("--backend", "bwrap", "--agent", "pi", "--", "/bin/sh", "-c", 'printf "%s" "${PI_CODING_AGENT_DIR:-}"')
            assert r_pi_dir.returncode == 0 and r_pi_dir.stdout == str(home / ".pi/agent"), r_pi_dir
            # --mask-gh hides ~/.config/gh-agent too.
            r = run_jail("--backend", "bwrap", "--mask-gh", "--", "/bin/cat", str(home / ".config/gh-agent/hosts.yml"))
            assert "scoped-agent-pat" not in r.stdout, r
            # Real AF_UNIX socket isolation: D-Bus and Herdr sockets fail by default; --allow-herdr connects.
            unix_probe = (
                "import socket, sys\n"
                "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n"
                "try:\n"
                "    s.connect(sys.argv[1])\n"
                "    print('CONNECTED')\n"
                "finally:\n"
                "    s.close()\n"
            )
            for denied_sock in (real_dbus_sock, real_herdr_sock, real_ssh_sock):
                r_sock = run_jail("--backend", "bwrap", "--", sys.executable, "-c", unix_probe, str(denied_sock))
                assert r_sock.returncode != 0 and "CONNECTED" not in r_sock.stdout, (denied_sock, r_sock)
            r_herdr_ok = run_jail("--backend", "bwrap", "--allow-herdr", "--", sys.executable, "-c", unix_probe, str(real_herdr_sock))
            assert r_herdr_ok.returncode == 0 and "CONNECTED" in r_herdr_ok.stdout, r_herdr_ok
            r = run_jail("--backend", "bwrap", "--allow-ssh", "--", "/bin/cat", str(home / ".ssh/id_ed25519.pub"))
            assert r.returncode == 0 and "AAAAC3PUBLIC" in r.stdout, r
            r = run_jail("--backend", "bwrap", "--allow-ssh", "--", "/bin/cat", str(home / ".ssh/id_ed25519"))
            assert "SECRET_SSH_KEY" not in r.stdout, r
            # Workspace is writable; .git/hooks and .git/config stay read-only.
            r = run_jail("--backend", "bwrap", "--", "/bin/sh", "-c", "echo ok > probe.txt")
            assert r.returncode == 0 and (ws / "probe.txt").read_text() == "ok\n", r
            r = run_jail("--backend", "bwrap", "--", "/bin/sh", "-c", f"echo bad > {ws / '.git/hooks/pre-commit'}")
            assert r.returncode != 0, "bwrap allowed write to .git/hooks"
            r = run_jail("--backend", "bwrap", "--", "/bin/sh", "-c", f"echo bad > {ws / '.git/config'}")
            assert r.returncode != 0, "bwrap allowed write to .git/config"
            # Subdirectory launch keeps sibling files RO while allowing subdir writes.
            r = run_jail("--workspace", str(ws_sub), "--backend", "bwrap", "--", "/bin/cat", str(ws / "sibling.txt"), pass_workspace=False)
            assert r.returncode == 0 and "SIBLING_RO" in r.stdout, r
            r = run_jail("--workspace", str(ws_sub), "--backend", "bwrap", "--", "/bin/sh", "-c", f"echo bad > {ws / 'sibling.txt'}", pass_workspace=False)
            assert r.returncode != 0, "bwrap allowed write to parent repo sibling file"
            # Agent profile allows own auth while hiding other agent auth.
            r = run_jail("--backend", "bwrap", "--agent", "codex", "--", "/bin/cat", str(home / ".codex/auth.json"))
            assert r.returncode == 0 and "CODEX_AUTH" in r.stdout, r
            r = run_jail("--backend", "bwrap", "--agent", "codex", "--", "/bin/cat", str(home / ".pi/agent/auth.json"))
            assert "PI_AUTH" not in r.stdout, r
            assert_kernel_port_block("bwrap")
            print("ok       agent-jail live bwrap enforcement passed")

        # 3. Validated linked Git worktree isolation + spoofed .git/commondir defense.
        wt_main = base / "wt-main-repo"
        (wt_main / ".git/hooks").mkdir(parents=True)
        (wt_main / ".git/hooks/pre-commit").write_text("#!/bin/sh\nexit 0\n")
        (wt_main / ".git/config").write_text("[core]\n\trepositoryformatversion = 0\n")
        (wt_main / ".git/HEAD").write_text("ref: refs/heads/main\n")
        (wt_main / ".git/objects").mkdir(parents=True, exist_ok=True)
        (wt_main / ".git/refs/heads").mkdir(parents=True, exist_ok=True)
        (wt_main / ".git/logs").mkdir(parents=True, exist_ok=True)
        (wt_main / ".git/worktrees/linked").mkdir(parents=True)
        (wt_main / ".git/worktrees/linked/HEAD").write_text("ref: refs/heads/feat\n")
        (wt_main / ".git/worktrees/linked/commondir").write_text("../..\n")
        projects = home / "projects"
        linked_wt = projects / "group/linked-wt"
        linked_wt.mkdir(parents=True)
        (linked_wt / ".git").write_text(f"gitdir: {wt_main / '.git/worktrees/linked'}\n")
        (wt_main / ".git/worktrees/linked/gitdir").write_text(f"{linked_wt / '.git'}\n")

        wt_dry = run_jail("--workspace", str(linked_wt), "--backend", "bwrap", "--dry-run", "--", "/bin/true", pass_workspace=False)
        assert wt_dry.returncode == 0, wt_dry.stderr
        wt_plan = json.loads(wt_dry.stdout)
        assert str(wt_main / ".git/worktrees/linked") in wt_plan["rw_dirs"], wt_plan
        assert str(wt_main / ".git/objects") in wt_plan["rw_dirs"], wt_plan
        assert str(wt_main / ".git/refs") in wt_plan["rw_dirs"], wt_plan
        assert str(wt_main / ".git/logs") in wt_plan["rw_dirs"], wt_plan
        assert str(wt_main / ".git") not in wt_plan["rw_dirs"], (
            f"full common .git dir must never be mounted RW: {wt_plan}"
        )
        assert str(wt_main / ".git/hooks") in wt_plan["ro_overrides"], wt_plan
        assert str(wt_main / ".git/config") in wt_plan["ro_overrides"], wt_plan
        assert str(linked_wt / ".git") in wt_plan["ro_overrides"], wt_plan
        assert str(wt_main / ".git/worktrees/linked/commondir") in wt_plan["ro_overrides"], wt_plan
        assert str(wt_main / ".git/worktrees/linked/gitdir") in wt_plan["ro_overrides"], wt_plan

        child = projects / "group/child"
        shutil.copytree(extra_repo, child)
        (child / ".git/config.worktree").touch()
        (projects / "no-hooks/.git").mkdir(parents=True)
        (projects / "skip-link").symlink_to(extra_repo)
        locks = [child / ".git/hooks", child / ".git/config", child / ".git/config.worktree",
                 linked_wt / ".git", wt_main / ".git/worktrees/linked/commondir",
                 wt_main / ".git/worktrees/linked/gitdir", wt_main / ".git/hooks", wt_main / ".git/config"]
        for flag in ("--workspace", "--rw"):
            multi = dry_plan(flag, str(projects))
            assert all(str(p) in multi["ro_overrides"] for p in locks), multi
            assert str(projects / "no-hooks/.git/hooks") in multi["ro_empty_dirs"], multi
            assert str(child) not in multi["ro_dirs"] and str(wt_main / ".git") not in multi["rw_dirs"]
            assert not any("skip-link" in p for p in multi["ro_overrides"])

        # Both a repo-root launch and a subdirectory launch resolve the parent Git context.
        nested_child = ws_sub / "nested-child"
        shutil.copytree(extra_repo, nested_child)
        nested_locks = [nested_child / ".git/hooks", nested_child / ".git/config"]
        for checkout in (ws, ws_sub):
            parent_plan = dry_plan("--workspace", str(checkout))
            assert parent_plan["repo_root"] == str(ws), parent_plan
            assert all(str(p) in parent_plan["ro_overrides"] for p in nested_locks), parent_plan

        if bwrap_ok:
            # Prove the parent bind works, then require EROFS rather than just any failure.
            probe = """
import errno, pathlib, sys
parent, *protected = map(pathlib.Path, sys.argv[1:])
(parent / 'write-ok').touch()
for path in protected:
    assert path.exists(), path
    target = path / 'write-denied' if path.is_dir() else path
    try:
        with target.open('a'):
            pass
    except OSError as exc:
        assert exc.errno == errno.EROFS, (target, exc)
    else:
        raise AssertionError(target)
"""
            r = run_jail("--rw", str(projects), "--rw", str(extra_dir), "--ro", str(nested),
                         "--backend", "bwrap", "--", sys.executable, "-c", probe,
                         str(extra_dir), str(nested), *map(str, locks + nested_locks))
            assert r.returncode == 0, r

        # Spoofed .git pointer or commondir targeting an arbitrary external host directory
        # without a host-created bidirectional worktree handshake must NEVER be added to rw_dirs.
        victim_dir = base / "victim-dir"
        victim_dir.mkdir()
        spoof_ws = base / "spoof-ws"
        spoof_ws.mkdir()
        (spoof_ws / ".git").write_text(f"gitdir: {victim_dir}\n")
        spoof_dry1 = run_jail("--workspace", str(spoof_ws), "--backend", "bwrap", "--dry-run", "--", "/bin/true", pass_workspace=False)
        assert spoof_dry1.returncode == 0, spoof_dry1.stderr
        assert str(victim_dir) not in json.loads(spoof_dry1.stdout)["rw_dirs"], spoof_dry1.stdout

        (spoof_ws / ".fakegit").mkdir()
        (spoof_ws / ".fakegit/HEAD").write_text("ref: refs/heads/main\n")
        (spoof_ws / ".fakegit/commondir").write_text(f"{victim_dir}\n")
        (spoof_ws / ".fakegit/gitdir").write_text(f"{spoof_ws / '.git'}\n")
        (spoof_ws / ".git").write_text(f"gitdir: {spoof_ws / '.fakegit'}\n")
        spoof_dry2 = run_jail("--workspace", str(spoof_ws), "--backend", "bwrap", "--dry-run", "--", "/bin/true", pass_workspace=False)
        assert spoof_dry2.returncode == 0, spoof_dry2.stderr
        assert str(victim_dir) not in json.loads(spoof_dry2.stdout)["rw_dirs"], spoof_dry2.stdout

        if bwrap_ok:
            r = run_jail("--workspace", str(linked_wt), "--backend", "bwrap", "--", "/bin/sh", "-c", "echo ok > wt_ok.txt", pass_workspace=False)
            assert r.returncode == 0 and (linked_wt / "wt_ok.txt").read_text() == "ok\n", r
            r = run_jail("--workspace", str(linked_wt), "--backend", "bwrap", "--", "/bin/sh", "-c", f"echo bad > {linked_wt / '.git'}", pass_workspace=False)
            assert r.returncode != 0, "bwrap allowed write to linked worktree .git pointer file"
            r = run_jail("--workspace", str(linked_wt), "--backend", "bwrap", "--", "/bin/sh", "-c", f"echo bad > {wt_main / '.git/worktrees/linked/commondir'}", pass_workspace=False)
            assert r.returncode != 0, "bwrap allowed write to linked worktree commondir pointer"
            r = run_jail("--workspace", str(linked_wt), "--backend", "bwrap", "--", "/bin/sh", "-c", f"echo bad > {wt_main / '.git/hooks/pre-commit'}", pass_workspace=False)
            assert r.returncode != 0, "bwrap allowed write to linked worktree common .git/hooks"
            r = run_jail("--workspace", str(linked_wt), "--backend", "bwrap", "--", "/bin/sh", "-c", f"echo bad > {wt_main / '.git/config'}", pass_workspace=False)
            assert r.returncode != 0, "bwrap allowed write to linked worktree common .git/config"

            # Real Neovim end-to-end test inside live bwrap using the repo's real nvim config
            # mounted RO, verifying UTF-8 edit/save, only the missing-plugin notice, and untouched host .cache/nvim.
            if shutil.which("nvim"):
                shutil.rmtree(home / ".config/nvim")
                shutil.copytree(
                    ROOT / "private_dot_config/nvim",
                    home / ".config/nvim",
                    ignore=shutil.ignore_patterns("*.tmpl"),
                )
                (home / ".config/nvim/lua/config/theme.lua").write_text(THEME_FIXTURE)
                r_nvim = run_jail(
                    "--backend",
                    "bwrap",
                    "--",
                    "nvim",
                    "--headless",
                    "+e edit_e2e.txt",
                    "+call setline(1, ['你好 agent-jail'])",
                    "+silent w",
                    "+qa!",
                )
                assert r_nvim.returncode == 0 and r_nvim.stderr.strip() in ("", PACK_NOTICE), (r_nvim.returncode, r_nvim.stdout, r_nvim.stderr)
                assert (ws / "edit_e2e.txt").read_text(encoding="utf-8") == "你好 agent-jail\n"
                assert "host nvim bytecode cache" in (home / ".cache/nvim/luac/init.lua").read_text()

            # Real lua-language-server LSP initialize handshake inside live bwrap (RO /, RW LLS_* paths).
            if shutil.which("lua-language-server"):
                lls_probe = (
                    "import json, os, subprocess, sys\n"
                    "p = subprocess.Popen(['lua-language-server'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)\n"
                    "msg = json.dumps({'jsonrpc':'2.0','id':1,'method':'initialize','params':{'processId':os.getpid(),'rootUri':None,'capabilities':{}}}).encode()\n"
                    "p.stdin.write(f'Content-Length: {len(msg)}\\r\\n\\r\\n'.encode() + msg)\n"
                    "p.stdin.flush()\n"
                    "hdr = b''\n"
                    "while b'\\r\\n\\r\\n' not in hdr:\n"
                    "    ch = p.stdout.read(1)\n"
                    "    if not ch: break\n"
                    "    hdr += ch\n"
                    "n = 0\n"
                    "for line in hdr.decode(errors='replace').splitlines():\n"
                    "    if line.lower().startswith('content-length:'): n = int(line.split(':',1)[1].strip())\n"
                    "body = p.stdout.read(n) if n else b''\n"
                    "p.terminate()\n"
                    "p.wait(timeout=5)\n"
                    "err = p.stderr.read().decode(errors='replace')\n"
                    "assert n > 0 and 'jsonrpc' in json.loads(body), (hdr, body, err)\n"
                    "assert err == '', err\n"
                    "print('LLS_INIT_OK')\n"
                )
                r_lls = run_jail("--backend", "bwrap", "--", sys.executable, "-c", lls_probe)
                assert r_lls.returncode == 0 and "LLS_INIT_OK" in r_lls.stdout, (r_lls.stdout, r_lls.stderr)

        # Retired pure-Landlock filesystem backend must be rejected (Landlock remains paired with bwrap for net/socket scoping).
        r_bad_backend = run_jail("--backend", "landlock", "--dry-run", "--", "/bin/true")
        assert r_bad_backend.returncode != 0, r_bad_backend
    finally:
        dbus_srv.close()
        herdr_jail_srv.close()
        ssh_jail_srv.close()
        if blocked_srv is not None:
            blocked_srv.close()
        if allowed_srv is not None:
            allowed_srv.close()


def check_alma(base, home, env, bwrap_ok, engine):
    # The real Alma wrapper needs a shim even in the Python-only CI job.
    shim = home / ".local/share/mise/shims/dotfiles"
    shim.parent.mkdir(parents=True, exist_ok=True)
    shim.write_text(
        '#!/bin/sh\n[ "$1" = alma-sandbox ] || exit 1\nshift\n'
        f'exec "{ALMA_SANDBOX}" "$@"\n'
    )
    shim.chmod(0o755)

    # 4. Verify alma-server-sandbox enforces PID + tmpfs-$HOME allowlist isolation.
    (home / ".claude/.credentials.json").write_text('{"token":"CLAUDE_AUTH"}\n')
    (home / ".zshrc").write_text("# user shell rc\n")
    (home / ".config/herdr").mkdir(parents=True, exist_ok=True)
    (home / ".config/herdr/plugins.json").write_text("{}\n")
    (home / ".config/herdr/herdr.sock.agent").symlink_to("/run/user/999999/gcr/ssh")
    (home / ".codex/sessions").mkdir(parents=True, exist_ok=True)
    (home / ".codex/sessions/demo.jsonl").write_text('{"role":"assistant"}\n')

    alma_mod_spec = importlib.util.spec_from_loader(
        "alma_server_sandbox",
        importlib.machinery.SourceFileLoader("alma_server_sandbox", str(ALMA_SANDBOX)),
    )
    assert alma_mod_spec is not None and alma_mod_spec.loader is not None
    alma_mod = importlib.util.module_from_spec(alma_mod_spec)
    alma_mod_spec.loader.exec_module(alma_mod)
    assert set(alma_mod.DEFAULT_POLICY["secrets"]["masked_dirs"]) <= set(POLICY["secrets"]["masked_dirs"])
    assert alma_mod.DEFAULT_POLICY["secrets"]["masked_files"] == POLICY["secrets"]["masked_files"]

    # Partial policy.json must union-merge with embedded defaults rather than dropping masks.
    partial_cfg = base / "partial-policy-cfg"
    (partial_cfg / "dotfiles").mkdir(parents=True)
    (partial_cfg / "dotfiles/policy.json").write_text(
        json.dumps({"secrets": {"masked_dirs": [".custom-secret"]}, "jail": {"blocked_tcp_ports": [23456, 23456]}})
    )
    (partial_cfg / "dotfiles/policy.json").chmod(0o644)
    merged_policy = alma_mod.load_policy(home, {"XDG_CONFIG_HOME": str(partial_cfg)})
    for entry in alma_mod.DEFAULT_POLICY["secrets"]["masked_dirs"]:
        assert entry in merged_policy["secrets"]["masked_dirs"], merged_policy
    assert "/run/dbus" in merged_policy["jail"]["hide_system_dirs"]
    assert alma_mod.DEFAULT_POLICY["jail"]["blocked_tcp_ports"] == POLICY["jail"]["blocked_tcp_ports"]
    assert merged_policy["jail"]["blocked_tcp_ports"] == [23001, 23004, 23456]
    assert ".config/dotfiles/mesh" in merged_policy["secrets"]["masked_dirs"]
    assert ".custom-secret" in merged_policy["secrets"]["masked_dirs"], merged_policy
    for entry in alma_mod.DEFAULT_POLICY["secrets"]["masked_files"]:
        assert entry in merged_policy["secrets"]["masked_files"], merged_policy

    # Symlinked masked dir pointing into ~/Projects must exclude ~/Projects even
    # when policy.json only lists the lexical symlink path.
    (home / "Projects/vault").mkdir(parents=True, exist_ok=True)
    linked_vault = home / ".linked-vault"
    linked_vault.symlink_to(home / "Projects/vault")
    symlink_policy = json.loads(json.dumps(POLICY))
    symlink_policy["secrets"]["masked_dirs"].append(".linked-vault")
    sym_env = alma_mod.sanitize_env(home, {"PATH": os.environ.get("PATH", "")})
    sym_plan = alma_mod.collect_plan(home, sym_env, symlink_policy, str(home / alma_mod.ALMA_PAYLOAD_BIN_REL), [])
    assert (home / "Projects") in sym_plan["excluded_ro_home_binds"], sym_plan
    assert (home / "Projects") not in sym_plan["ro_home_binds"], sym_plan
    linked_vault.unlink()

    # Multi-hop /etc/resolv.conf chain under a tmpfs-wiped root preserves
    # intermediate symlinks and final regular file; loops fail closed cleanly.
    dns_root = base / "dns-chain"
    (dns_root / "run/systemd/resolve").mkdir(parents=True)
    (dns_root / "run/resolvconf").mkdir(parents=True)
    (dns_root / "etc").mkdir(parents=True)
    dns_stub = dns_root / "run/systemd/resolve/stub.conf"
    dns_stub.write_text("nameserver 127.0.0.53\n")
    (dns_root / "run/resolvconf/resolv.conf").symlink_to("../systemd/resolve/stub.conf")
    (dns_root / "run/current").symlink_to("resolvconf")
    (dns_root / "etc/resolv.conf").symlink_to("../run/current/resolv.conf")
    dns_links, dns_final = alma_mod.trace_resolv_chain(
        dns_root / "etc/resolv.conf",
        wiped_roots=(dns_root / "run",),
    )
    assert dns_final == dns_stub, (dns_links, dns_final)
    assert ("resolvconf", dns_root / "run/current") in dns_links, dns_links
    assert ("../systemd/resolve/stub.conf", dns_root / "run/resolvconf/resolv.conf") in dns_links, dns_links
    loop_a = dns_root / "run/loop_a"
    loop_b = dns_root / "run/loop_b"
    loop_a.symlink_to(loop_b)
    loop_b.symlink_to(loop_a)
    assert alma_mod.trace_resolv_chain(loop_a, wiped_roots=(dns_root / "run",)) == ([], None)

    # Add a not-yet-existing secret inside ~/Projects to policy.json to verify
    # overlapping allowlisted parents are excluded before launch.
    (home / "Projects").mkdir(parents=True, exist_ok=True)
    (home / "Projects/readme.txt").write_text("public\n")
    policy_for_alma = json.loads(json.dumps(POLICY))
    policy_for_alma["secrets"]["masked_files"].append("Projects/post_secret.env")
    (home / ".config/dotfiles/policy.json").write_text(json.dumps(policy_for_alma))

    alma_env = {
        k: v
        for k, v in env.items()
        if k not in ("HERDR_SOCKET_PATH", "HERDR_SOCKET", "ALMA_PORT", "DOTFILES_ENGINE_BIN")
    }
    alma_env.update({
        "SSH_AUTH_SOCK": "/run/user/999999/gcr/ssh",
        "DBUS_SESSION_BUS_ADDRESS": "unix:path=/run/user/999999/bus",
        "XDG_RUNTIME_DIR": "/run/user/999999",
        "OPENAI_API_KEY": "sk-test-secret",
        "ALMA_DATA_DIR": str(base / "hijack-alma"),
    })
    alma_dry = subprocess.run(
        [
            sys.executable,
            str(ALMA_SANDBOX),
            "--dry-run",
            "--",
            "pair",
            "--token",
            "dry-run-tok",
            "--registration-key=reg-secret-2",
            "-t",
            "short-tok-3",
            "-tshort-tok-4",
        ],
        env=alma_env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert alma_dry.returncode == 0, alma_dry.stderr
    for leaked in ("dry-run-tok", "reg-secret-2", "short-tok-3", "short-tok-4"):
        assert leaked not in alma_dry.stdout, (leaked, alma_dry.stdout)
    alma_plan = json.loads(alma_dry.stdout)
    assert alma_plan["blocked_tcp_ports"] == [23004], alma_plan
    for port in ("23004", "23456", "23002"):
        result = subprocess.run(
            [sys.executable, str(ALMA_SANDBOX), "--dry-run"],
            env={**alma_env, "XDG_CONFIG_HOME": str(partial_cfg), "ALMA_PORT": port},
            capture_output=True, text=True,
        )
        if port == "23002":
            assert result.returncode == 0, result.stderr
            assert json.loads(result.stdout)["blocked_tcp_ports"] == [23001, 23004, 23456]
        else:
            assert result.returncode and "reserved ALMA_PORT" in result.stderr, result
    assert "<REDACTED>" in alma_plan["command"] and "-t<REDACTED>" in alma_plan["command"], alma_plan
    assert "<REDACTED>" in alma_plan["bwrap_argv"] and "-t<REDACTED>" in alma_plan["bwrap_argv"], alma_plan
    assert alma_plan["alma_data_dir"] == str(home / ".local/share/dotfiles/alma"), alma_plan
    assert alma_plan["writable_dirs"] == [str(home / ".local/share/dotfiles/alma"), "/tmp"], alma_plan
    assert alma_plan["env_overrides"]["ALMA_AUTO_UPDATE"] == "0", alma_plan
    assert alma_plan["env_overrides"]["ALMA_TOOL_APPROVAL"] == "deny", alma_plan
    assert "OPENAI_API_KEY" not in alma_plan["allowed_env"], alma_plan
    assert str(home / ".config/herdr") in alma_plan["ro_home_binds"], alma_plan
    assert str(home / ".codex/sessions") in alma_plan["ro_home_binds"], alma_plan
    assert str(home / ".codex") not in alma_plan["ro_home_binds"], alma_plan
    assert str(home / ".config/dotfiles/alma") not in alma_plan["ro_home_binds"], alma_plan
    assert str(home / "Projects") in alma_plan["excluded_ro_home_binds"], alma_plan
    assert str(home / "Projects") not in alma_plan["ro_home_binds"], alma_plan
    bwrap_argv = alma_plan["bwrap_argv"]
    assert "--unshare-pid" in bwrap_argv, bwrap_argv
    argv_pairs = list(itertools.pairwise(bwrap_argv))
    assert ("--tmpfs", "/run") in argv_pairs, bwrap_argv
    assert ("--tmpfs", str(home)) in argv_pairs, bwrap_argv
    assert ("--remount-ro", str(home)) in argv_pairs, bwrap_argv
    assert ("--bind", str(home)) not in argv_pairs, (
        f"HOME must never be mounted writable in alma-server-sandbox: {bwrap_argv}"
    )

    # Credential-, path-, and query-bearing proxy env vars must fail closed without printing the value.
    for proxy_val, secret_tok in (
        ("http://alice:proxy-secret-99@proxy.example.com:8080", "proxy-secret-99"),
        ("http://proxy.example.com:8080/path-secret-token", "path-secret-token"),
        ("http://proxy.example.com:8080?key=query-secret-token", "query-secret-token"),
    ):
        bad_proxy = subprocess.run(
            [sys.executable, str(ALMA_SANDBOX), "--dry-run"],
            env={**alma_env, "HTTPS_PROXY": proxy_val},
            text=True,
            capture_output=True,
            check=False,
        )
        assert bad_proxy.returncode != 0, (proxy_val, bad_proxy)
        assert secret_tok not in (bad_proxy.stdout + bad_proxy.stderr), (proxy_val, bad_proxy)

    # A non-socket regular file or symlink under /tmp must never be bound as HERDR_SOCKET_PATH.
    fake_tmp_sock = base / "not-a-socket.txt"
    fake_tmp_sock.write_text("SECRET_FILE\n")
    fake_sock_dry = subprocess.run(
        [sys.executable, str(ALMA_SANDBOX), "--dry-run"],
        env={**alma_env, "HERDR_SOCKET_PATH": str(fake_tmp_sock)},
        text=True,
        capture_output=True,
        check=True,
    )
    assert str(fake_tmp_sock) not in json.loads(fake_sock_dry.stdout)["bwrap_argv"]

    if bwrap_ok and engine is not None and landlock_abi_version() >= 4:
        alma_env = {**alma_env, "DOTFILES_ENGINE_BIN": str(engine)}
        herdr_sock = home / ".config/herdr/herdr.sock"
        herdr_sock.unlink(missing_ok=True)
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(str(herdr_sock))
        srv.listen(1)
        accepted = []

        evil_sock = home / ".evil.sock"
        evil_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        evil_srv.bind(str(evil_sock))
        evil_srv.listen(1)

        ext_secret = base / "external-secret.txt"
        ext_secret.write_text("EXTERNAL_SECRET\n")
        (home / ".secrets-link").symlink_to(ext_secret)

        def accept_one():
            try:
                srv.settimeout(8.0)
                conn, _ = srv.accept()
                accepted.append(True)
                conn.close()
            except OSError:
                pass

        t = threading.Thread(target=accept_one, daemon=True)
        t.start()

        probe_bin = home / ".local/opt/dotfiles/alma-server/current/bin/alma-server"
        probe_bin.parent.mkdir(parents=True, exist_ok=True)
        probe_bin.write_text(
            f"#!{sys.executable}\n"
            "import errno, json, os, socket, time\n"
            "from pathlib import Path\n"
            "home = Path.home()\n"
            "data_dir = Path(os.environ['ALMA_DATA_DIR'])\n"
            "(data_dir / 'ready').write_text('1')\n"
            "deadline = time.monotonic() + 6.0\n"
            "while not (data_dir / 'go').exists() and time.monotonic() < deadline:\n"
            "    time.sleep(0.02)\n"
            "assert (data_dir / 'go').exists(), 'host did not signal post-launch continuation'\n"
            "results = {\n"
            "    'pid': os.getpid(),\n"
            "    'zshrc_exists': (home / '.zshrc').exists(),\n"
            "    'open_fd_count': len(os.listdir('/proc/self/fd')),\n"
            "    'resolv_ok': Path('/etc/resolv.conf').is_file(),\n"
            "    'sys_dbus_absent': not Path('/run/dbus/system_bus_socket').exists(),\n"
            "    'run_user_absent': not Path('/run/user').exists(),\n"
            "}\n"
            "for label, target in [('zshrc', home / '.zshrc'), ('herdr_plugins', home / '.config/herdr/plugins.json')]:\n"
            "    try:\n"
            "        target.write_text('pwn')\n"
            "        results[label] = 'WRITABLE_BAD'\n"
            "    except OSError as e:\n"
            "        results[label] = 'EROFS' if e.errno == errno.EROFS else f'ERR_{e.errno}'\n"
            "absent = {}\n"
            "for label, target in [\n"
            "    ('age_key', home / '.config/chezmoi/key.txt'),\n"
            "    ('codex_auth', home / '.codex/auth.json'),\n"
            "    ('codex_post_launch', home / '.codex/post_launch.json'),\n"
            "    ('projects_readme', home / 'Projects/readme.txt'),\n"
            "    ('projects_post_secret', home / 'Projects/post_secret.env'),\n"
            "    ('claude_cred', home / '.claude/.credentials.json'),\n"
            "    ('gh_hosts', home / '.config/gh/hosts.yml'),\n"
            "    ('relay_url', home / '.config/dotfiles/alma/relay.url'),\n"
            "    ('secrets_dir', home / '.secrets'),\n"
            "    ('secrets_link', home / '.secrets-link'),\n"
            "    ('evil_sock', home / '.evil.sock'),\n"
            "]:\n"
            "    absent[label] = (not target.exists()) and (not target.is_symlink())\n"
            "results['absent'] = absent\n"
            "results['transcript'] = (home / '.codex/sessions/demo.jsonl').read_text().strip()\n"
            "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n"
            "s.connect(os.environ['HERDR_SOCKET_PATH'])\n"
            "s.close()\n"
            "results['herdr_connect'] = True\n"
            "results['alma_data_dir'] = os.environ['ALMA_DATA_DIR']\n"
            "data_file = data_dir / 'probe.json'\n"
            "data_file.write_text('{\"ok\":true}\\n')\n"
            "results['data_write'] = True\n"
            "results['openai_key'] = os.environ.get('OPENAI_API_KEY')\n"
            "results['ssh_auth_sock'] = os.environ.get('SSH_AUTH_SOCK')\n"
            "results['dbus'] = os.environ.get('DBUS_SESSION_BUS_ADDRESS')\n"
            "results['auto_update'] = os.environ.get('ALMA_AUTO_UPDATE')\n"
            "results['tool_approval'] = os.environ.get('ALMA_TOOL_APPROVAL')\n"
            "print(json.dumps(results))\n"
        )
        probe_bin.chmod(0o755)
        proc = subprocess.Popen(
            [str(ALMA_WRAPPER)],
            env=alma_env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        try:
            assert proc.stderr is not None
            ready_file = home / ".local/share/dotfiles/alma/ready"
            deadline = time.monotonic() + 6.0
            while not ready_file.exists() and proc.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            assert ready_file.exists(), f"sandbox did not reach ready state: rc={proc.poll()} err={proc.stderr.read()}"
            # Create new credentials on the host WHILE the sandboxed process is already running!
            (home / ".codex/post_launch.json").write_text('{"token":"POST_LAUNCH_SECRET"}\n')
            (home / "Projects/post_secret.env").write_text("API_KEY=POST_LAUNCH_PROJECT_SECRET\n")
            (home / ".local/share/dotfiles/alma/go").write_text("1")
            live_out, live_err = proc.communicate(timeout=10)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            t.join(timeout=5.0)
            srv.close()
            evil_srv.close()
        assert proc.returncode == 0, live_err
        obs = json.loads(live_out)
        assert obs["pid"] <= 2, obs
        assert obs["open_fd_count"] <= 4, obs
        assert obs["sys_dbus_absent"] is True and obs["run_user_absent"] is True, obs
        if Path("/etc/resolv.conf").is_file():
            assert obs["resolv_ok"] is True, obs
        assert obs["zshrc_exists"] is False, obs
        assert obs["zshrc"] == "EROFS", obs
        assert obs["herdr_plugins"] == "EROFS", obs
        assert all(obs["absent"].values()), obs["absent"]
        assert obs["transcript"] == '{"role":"assistant"}', obs
        assert obs["herdr_connect"] is True and accepted == [True], (obs, accepted)
        assert obs["alma_data_dir"] == str(home / ".local/share/dotfiles/alma"), obs
        assert obs["data_write"] is True and (home / ".local/share/dotfiles/alma/probe.json").is_file(), obs
        assert obs["openai_key"] is None and obs["ssh_auth_sock"] is None and obs["dbus"] is None, obs
        assert obs["auto_update"] == "0" and obs["tool_approval"] == "deny", obs

        # Live high-fd (>= 15) --bind-fd + verified external /tmp AF_UNIX --ro-bind-fd check.
        ext_sock = base / "ext-herdr.sock"
        ext_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        ext_srv.bind(str(ext_sock))
        ext_srv.listen(1)
        ext_accepted = []

        def accept_ext():
            try:
                ext_srv.settimeout(8.0)
                conn, _ = ext_srv.accept()
                conn.sendall(b"HERDR_TMP_OK")
                ext_accepted.append(True)
                conn.close()
            except OSError:
                pass

        t_ext = threading.Thread(target=accept_ext, daemon=True)
        t_ext.start()
        highfd_bin = home / ".local/opt/dotfiles/alma-server/current/bin/alma-server"
        highfd_bin.write_text(
            f"#!{sys.executable}\n"
            "import os, socket\n"
            "from pathlib import Path\n"
            "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n"
            "s.connect(os.environ['HERDR_SOCKET_PATH'])\n"
            "msg = s.recv(32).decode()\n"
            "s.close()\n"
            "assert msg == 'HERDR_TMP_OK', msg\n"
            "assert len(os.listdir('/proc/self/fd')) <= 4, os.listdir('/proc/self/fd')\n"
            "(Path(os.environ['ALMA_DATA_DIR']) / 'highfd.ok').write_text(msg)\n"
            "print(msg)\n"
        )
        highfd_bin.chmod(0o755)
        dummy_fds = [os.open("/dev/null", os.O_RDONLY) for _ in range(12)]
        try:
            highfd_res = subprocess.run(
                [sys.executable, str(ALMA_SANDBOX)],
                env={**alma_env, "HERDR_SOCKET_PATH": str(ext_sock)},
                pass_fds=dummy_fds,
                text=True,
                capture_output=True,
                check=False,
            )
        finally:
            for fd in dummy_fds:
                os.close(fd)
            t_ext.join(timeout=5.0)
            ext_srv.close()
        assert highfd_res.returncode == 0, highfd_res.stderr
        assert highfd_res.stdout.strip() == "HERDR_TMP_OK", highfd_res
        assert ext_accepted == [True], ext_accepted
        assert (home / ".local/share/dotfiles/alma/highfd.ok").read_text() == "HERDR_TMP_OK"

        # Configured policy secrets must reside strictly inside $HOME and never overlap
        # writable ALMA_DATA_DIR: external symlinks (live or dangling) fail closed.
        saved_secrets = base / "saved-secrets-dir"
        orig_secrets = home / ".secrets"
        orig_netrc = home / ".netrc"
        orig_secrets.rename(saved_secrets)
        ext_secret_dir = base / "ext-secret-dir"
        ext_secret_dir.mkdir()
        try:
            # 1) Live external file symlink outside $HOME fails closed.
            orig_netrc.symlink_to(Path("/etc/os-release"))
            ext_file_res = subprocess.run(
                [sys.executable, str(ALMA_SANDBOX), "--dry-run"],
                env=alma_env,
                text=True,
                capture_output=True,
                check=False,
            )
            assert ext_file_res.returncode != 0, ext_file_res
            orig_netrc.unlink()

            # 2) Live external directory symlink outside $HOME fails closed.
            orig_secrets.symlink_to(ext_secret_dir)
            ext_dir_res = subprocess.run(
                [sys.executable, str(ALMA_SANDBOX), "--dry-run"],
                env=alma_env,
                text=True,
                capture_output=True,
                check=False,
            )
            assert ext_dir_res.returncode != 0, ext_dir_res
            orig_secrets.unlink()

            # 3) Dangling external symlink fails closed.
            orig_secrets.symlink_to(Path("/srv/nonexistent-alma-vault-check"))
            dangling_res = subprocess.run(
                [sys.executable, str(ALMA_SANDBOX), "--dry-run"],
                env=alma_env,
                text=True,
                capture_output=True,
                check=False,
            )
            assert dangling_res.returncode != 0, dangling_res
            orig_secrets.unlink()

            # 4) Protected secret resolving inside writable ALMA_DATA_DIR fails closed.
            alma_leak = home / ".local/share/dotfiles/alma/leak.json"
            alma_leak.write_text('{"secret":true}\n')
            orig_netrc.symlink_to(alma_leak)
            overlap_res = subprocess.run(
                [sys.executable, str(ALMA_SANDBOX), "--dry-run"],
                env=alma_env,
                text=True,
                capture_output=True,
                check=False,
            )
            assert overlap_res.returncode != 0, overlap_res
            alma_leak.unlink()
        finally:
            if orig_secrets.is_symlink():
                orig_secrets.unlink()
            if orig_netrc.is_symlink():
                orig_netrc.unlink()
            if saved_secrets.exists():
                saved_secrets.rename(orig_secrets)
        print("ok       alma-server-sandbox live bwrap enforcement passed")

    # 5. Verify ~/.local/bin/alma-server PATH wrapper always routes through alma-server-sandbox
    #    and blocks in-place self-update while allowing `update --check` and `pair`.
    assert ALMA_WRAPPER.is_file() and os.access(ALMA_WRAPPER, os.X_OK), f"missing {ALMA_WRAPPER}"
    wrapper_home = base / "alma-wrapper-home"
    alma_wrapper = wrapper_home / "alma-server"
    wrapper_home.mkdir()
    alma_wrapper.write_text(ALMA_WRAPPER.read_text().replace("/usr/local/bin/dotfiles", '"$HOME/system-bin/dotfiles"'))
    alma_wrapper.chmod(0o755)
    wrapper_env = {"HOME": str(wrapper_home), "PATH": "/usr/bin:/bin"}
    missing = subprocess.run([str(alma_wrapper), "status"], env=wrapper_env, text=True, capture_output=True, check=False)
    assert missing.returncode == 126 and "refusing to run alma-server" in missing.stderr, missing

    stub_sb = wrapper_home / ".local/share/mise/shims/dotfiles"
    stub_sb.parent.mkdir(parents=True, exist_ok=True)
    if engine is not None:
        # Exercise both real parsers even on hosts without user namespaces.
        # Only our fixture payload may run in this stub.
        payload = wrapper_home / "payload"
        payload.write_text('#!/bin/sh\necho "ARGS:$*"\n')
        payload.chmod(0o755)
        bwrap = wrapper_home / "bwrap"
        bwrap.write_text(
            '#!/bin/sh\nwhile [ "$#" -gt 0 ] && [ "$1" != -- ]; do shift; done\n'
            'shift\ncase "$1" in\n'
            '  "$HOME/payload") exec "$@" ;;\n  *) exit 1 ;;\nesac\n'
        )
        bwrap.chmod(0o755)
        forwarding_env = {
            **wrapper_env, "PATH": f"{wrapper_home}:/usr/bin:/bin",
            "ALMA_SERVER_BIN": str(payload),
        }
        stub_sb.symlink_to(engine)
        for args in (["pair", "--help"], ["--dry-run"]):
            forwarded = subprocess.run([str(alma_wrapper), *args], env=forwarding_env, text=True, capture_output=True, check=False)
            if landlock_abi_version() < 4:
                assert forwarded.returncode and "Landlock" in forwarded.stderr, forwarded
            else:
                assert forwarded.returncode == 0 and forwarded.stdout.strip() == "ARGS:" + " ".join(args), forwarded
        bwrap.chmod(0o4755)
        refused = subprocess.run([str(alma_wrapper), "pair"], env=forwarding_env, text=True, capture_output=True)
        assert refused.returncode and "setuid bwrap" in refused.stderr and not refused.stdout, refused
        stub_sb.unlink()
    stub_sb.write_text("#!/bin/sh\nprintf 'SANDBOX:%s\\n' \"$*\"\n", encoding="utf-8")
    stub_sb.chmod(0o755)

    wr_pair = subprocess.run(
        [str(alma_wrapper), "pair", "--token", "tok-1"],
        env=wrapper_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert wr_pair.stdout.strip() == "SANDBOX:alma-sandbox -- pair --token tok-1", wr_pair

    wr_upd_block = subprocess.run(
        [str(alma_wrapper), "update"],
        env=wrapper_env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert wr_upd_block.returncode != 0 and "dotfiles fetch update alma-server" in wr_upd_block.stderr, wr_upd_block

    wr_upd_check = subprocess.run(
        [str(alma_wrapper), "update", "--check"],
        env=wrapper_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert wr_upd_check.stdout.strip() == "SANDBOX:alma-sandbox -- update --check", wr_upd_check


def check_editors(base, home):
    # 6. Verify Neovim's unified capability flags & real headless startup under RO data/config,
    #    plus real lua-language-server initialization with the jailed cache paths.
    if shutil.which("nvim"):
        ro_data = base / "nvim-ro-data"
        ro_nvim_data = ro_data / "nvim"
        ro_cfg = base / "nvim-ro-cfg"
        ro_state = base / "nvim-rw-state"
        ro_cache = base / "nvim-rw-cache"
        ro_ws = base / "nvim-rw-ws"
        for d in (ro_nvim_data, ro_state, ro_cache, ro_ws):
            d.mkdir(parents=True)
        shutil.copytree(
            ROOT / "private_dot_config/nvim",
            ro_cfg / "nvim",
            ignore=shutil.ignore_patterns("*.tmpl"),
        )
        (ro_cfg / "nvim/lua/config/theme.lua").write_text(THEME_FIXTURE)
        opt = ro_nvim_data / "site/pack/core/opt"
        for plugin in ("dooing", "vim-suda", "friendly-snippets"):
            (opt / plugin).mkdir(parents=True)
            (opt / plugin / "README").write_text("fixture")
        theme = opt / "catppuccin/lua"
        theme.mkdir(parents=True)
        (theme / "catppuccin.lua").write_text(
            "return {setup = function(opts) assert(opts.term_colors and opts.auto_integrations == false); vim.g.theme_ready = 1 end}\n"
        )
        opt.chmod(0o555)
        ro_nvim_data.chmod(0o555)
        ro_data.chmod(0o555)
        try:
            nvim_check = base / "check_nvim_jail.lua"
            nvim_check.write_text(
                f"""
vim.opt.rtp:prepend({json.dumps(str(ROOT / "private_dot_config/nvim"))})
local env = require("core.env")
assert(env.in_agent_jail == true, "expected env.in_agent_jail == true")
assert(env.can_mutate_runtime == false, "expected can_mutate_runtime == false")
assert(env.can_persist_global_state == false, "expected can_persist_global_state == false")
assert(env.can_elevate_privs == false, "expected can_elevate_privs == false")
local notices, calls = 0, 0
vim.notify = function(msg, level)
  assert(msg == {json.dumps(PACK_NOTICE)} and level == vim.log.levels.WARN, msg)
  notices = notices + 1
end
vim.pack = setmetatable({{}}, {{__index = function(_, key)
  calls = calls + 1
  error("unexpected vim.pack." .. key)
end}})
vim.system = function() error("startup must not spawn git") end
-- Even an inactive Catppuccin must be safe to switch to later.
require("config.theme").active.plugin = "rose-pine"
require("config.pack").setup()
assert(vim.g.theme_ready == 1 and notices == 1 and calls == 0)
assert(vim.env.VSCODE_DIFF_NO_AUTO_INSTALL == "1")
assert(vim.env.CODEDIFF_WATCHER_NO_AUTO_INSTALL == "1")
assert(vim.o.packlockfile == vim.fn.stdpath("state") .. "/nvim-pack-lock.json")
assert(not vim.uv.fs_stat(vim.o.packlockfile))
assert(vim.o.rtp:find("/opt/friendly-snippets", 1, true))
assert(not vim.o.rtp:find("/opt/dooing", 1, true))
assert(not vim.o.rtp:find("/opt/vim-suda", 1, true))
-- treesitter config must skip install() inside agent-jail.
local installed = false
package.loaded["nvim-treesitter"] = {{ install = function() installed = true end }}
package.loaded["nvim-treesitter.parsers"] = {{}}
require("plugins.lsp.treesitter")
vim.wait(20)
assert(not installed, "treesitter.install must be skipped in agent-jail")

local fuzzy
package.loaded["blink.cmp"] = {{ setup = function(opts) fuzzy = opts.fuzzy end }}
local setup = require("plugins.lsp.blink-cmp")
setup({{}})
assert(fuzzy.implementation == "lua" and fuzzy.frecency.enabled == false)
assert(calls == 0)
""",
                encoding="utf-8",
            )
            nvim_jail_env = {
                **os.environ,
                "DOTFILES_AGENT_JAIL": "1",
                "XDG_CONFIG_HOME": str(ro_cfg),
                "XDG_DATA_HOME": str(ro_data),
                "XDG_STATE_HOME": str(ro_state),
                "XDG_CACHE_HOME": str(ro_cache),
            }
            nvim_res = subprocess.run(
                ["nvim", "-i", "NONE", "-l", str(nvim_check)],
                env=nvim_jail_env,
                text=True,
                capture_output=True,
                check=False,
            )
            assert nvim_res.returncode == 0, f"nvim jail check failed:\n{nvim_res.stdout}\n{nvim_res.stderr}"

            # Real headless startup with the repo's init.lua + RO stdpath("data") edits & exits cleanly.
            nvim_e2e = subprocess.run(
                [
                    "nvim",
                    "--headless",
                    "+e edit_ro.txt",
                    "+call setline(1, ['你好 ro-jail'])",
                    "+silent w",
                    "+qa!",
                ],
                cwd=ro_ws,
                env=nvim_jail_env,
                text=True,
                capture_output=True,
                check=False,
            )
            assert nvim_e2e.returncode == 0 and nvim_e2e.stderr.strip() in ("", PACK_NOTICE), (
                f"nvim headless RO check failed (rc={nvim_e2e.returncode}):\n{nvim_e2e.stdout}\n{nvim_e2e.stderr}"
            )
            assert (ro_ws / "edit_ro.txt").read_text(encoding="utf-8") == "你好 ro-jail\n"

            # Scrollback must skip unrelated installed plugins and never clone.
            pager_check = base / "check_nvim_pager.lua"
            pager_check.write_text(
                f"""
vim.opt.rtp:prepend({json.dumps(str(ROOT / "private_dot_config/nvim"))})
local env = require("core.env")
assert(env.scrollback_pager == true and env.can_mutate_runtime == false)
vim.pack = setmetatable({{}}, {{__index = function(_, key) error("unexpected vim.pack." .. key) end}})
require("config.pack").setup()
assert(vim.g.theme_ready == 1 and not package.loaded["plugins.tools.suda"])
assert(not vim.o.rtp:find("/opt/friendly-snippets", 1, true))
""",
                encoding="utf-8",
            )
            pager_env = {
                k: v for k, v in os.environ.items() if k != "DOTFILES_AGENT_JAIL"
            }
            pager_env.update(
                {
                    "HERDR_SCROLLBACK_PAGER": "1",
                    "XDG_CONFIG_HOME": str(ro_cfg),
                    "XDG_DATA_HOME": str(ro_data),
                    "XDG_STATE_HOME": str(ro_state),
                    "XDG_CACHE_HOME": str(ro_cache),
                }
            )
            pager_res = subprocess.run(
                ["nvim", "-i", "NONE", "-l", str(pager_check)],
                env=pager_env,
                text=True,
                capture_output=True,
                check=False,
            )
            assert pager_res.returncode == 0, f"nvim pager RO check failed:\n{pager_res.stdout}\n{pager_res.stderr}"
        finally:
            ro_data.chmod(0o755)
            opt.chmod(0o755)
            ro_nvim_data.chmod(0o755)

    if shutil.which("lua-language-server"):
        lls_env = {
            **os.environ,
            "LLS_LOG_PATH": str(home / ".cache/dotfiles-agent-lua-ls/log"),
            "LLS_META_PATH": str(home / ".cache/dotfiles-agent-lua-ls/meta"),
        }
        lls_proc = subprocess.Popen(
            ["lua-language-server"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=lls_env,
        )
        try:
            init_msg = json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {"processId": os.getpid(), "rootUri": None, "capabilities": {}},
                }
            ).encode()
            assert lls_proc.stdin and lls_proc.stdout and lls_proc.stderr
            lls_proc.stdin.write(f"Content-Length: {len(init_msg)}\r\n\r\n".encode() + init_msg)
            lls_proc.stdin.flush()
            hdr = b""
            while b"\r\n\r\n" not in hdr:
                ch = lls_proc.stdout.read(1)
                if not ch:
                    break
                hdr += ch
            clen = 0
            for line in hdr.decode(errors="replace").splitlines():
                if line.lower().startswith("content-length:"):
                    clen = int(line.split(":", 1)[1].strip())
            body = lls_proc.stdout.read(clen) if clen else b""
        finally:
            lls_proc.terminate()
            _, stderr = lls_proc.communicate(timeout=5)
        lls_err = stderr.decode(errors="replace")
        assert clen > 0 and "jsonrpc" in json.loads(body), (hdr, body, lls_err)
        assert lls_err == "", f"lua-language-server emitted stderr with jailed cache paths: {lls_err!r}"


class AgentJailTests(unittest.TestCase):
    def test_agent_jail_and_alma(self):
        dotfiles_bin = resolve_dotfiles()
        check_agent_wrappers()
        bwrap_ok = check_bwrap()
        with tempfile.TemporaryDirectory(prefix="dotfiles-jail-") as tmp:
            base = Path(tmp)
            home = base / "home"
            env = setup_home(base, home)
            if dotfiles_bin is not None:
                check_jail(base, home, env, bwrap_ok, dotfiles_bin)
            else:
                print("skip     dotfiles jail binary tests (build the app or set DOTFILES_APP_BIN)")
            check_alma(base, home, env, bwrap_ok, dotfiles_bin)
            check_editors(base, home)

        print("ok       agent-jail policy unification and sandbox checks passed")

    def check_alma_tcp(self, *, real_bwrap):
        engine = resolve_dotfiles()
        if engine is None or landlock_abi_version() < 4:
            self.skipTest("requires the Rust engine and Landlock ABI v4+")
        with tempfile.TemporaryDirectory(prefix="dotfiles-alma-tcp-") as tmp, socket.socket() as listener:
            home = Path(tmp)
            env = {"HOME": tmp, "PATH": os.environ["PATH"], "DOTFILES_APP_BIN": str(engine),
                   "ALMA_SERVER_BIN": sys.executable}
            if real_bwrap:
                if not check_bwrap():
                    self.skipTest("bwrap --unshare-pid unavailable")
                # An installed daemon may already be listening. Never send it data.
                try:
                    listener.bind(("127.0.0.1", 23001))
                    listener.listen()
                except OSError as exc:
                    if exc.errno != errno.EADDRINUSE:
                        raise
            else:
                # Exercise real Landlock and pinned FD inheritance even without user namespaces.
                listener.bind(("127.0.0.1", 0))
                listener.listen()
                env["ALMA_PORT"] = str(listener.getsockname()[1])
                env["PATH"] = tmp + os.pathsep + env["PATH"]
                stub = home / "bwrap"
                stub.write_text(
                    f"#!{sys.executable}\n"
                    "import os, sys\n"
                    "args = sys.argv[1:]\n"
                    "for i, arg in enumerate(args):\n"
                    "    if arg in ('--bind-fd', '--ro-bind-fd'):\n"
                    "        fd = int(args[i+1])\n"
                    "        assert os.path.samefile(fd, args[i+2])\n"
                    "        os.close(fd)\n"
                    "cmd = args[args.index('--')+1:]\n"
                    "os.execv(cmd[0], cmd)\n"
                )
                stub.chmod(0o755)
            policy = home / ".config/dotfiles/policy.json"
            policy.parent.mkdir(parents=True)
            policy.write_text(json.dumps({"secrets": {}, "jail": {"blocked_tcp_ports": [23456]}}))
            policy.chmod(0o600)
            probe = """
import os, socket, json
def connect(port):
    with socket.socket() as s:
        s.settimeout(2)
        return s.connect_ex(('127.0.0.1', port))
print(json.dumps([connect(23004), connect(23456), connect(int(os.environ['ALMA_PORT'])),
                  len(os.listdir('/proc/self/fd'))]))
"""
            result = subprocess.run([sys.executable, str(ALMA_SANDBOX), "--", "-c", probe],
                                    env=env, text=True, capture_output=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stderr)
            mesh, configured, alma, fd_count = json.loads(result.stdout)
            self.assertEqual((mesh, configured, alma), (errno.EACCES, errno.EACCES, 0))
            self.assertLessEqual(fd_count, 4)

    def test_alma_bwrap_landlock_denies_23004_allows_23001(self):
        self.check_alma_tcp(real_bwrap=True)

    def test_alma_landlock_custom_port_and_inherited_fds(self):
        self.check_alma_tcp(real_bwrap=False)


if __name__ == "__main__":
    unittest.main()
