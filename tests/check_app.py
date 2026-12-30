#!/usr/bin/env python3
"""Offline tests for the Rust `dotfiles` CLI (`doctor --json`, `agent`, `completion`)."""

import fcntl
import hashlib
import json
import os
import pwd
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

if sys.version_info >= (3, 11):
    import tomllib
else:
    import tomli as tomllib

from app_binary import find_app
from check_release import stage_test_engine
from chezmoi_fixture import apply_container

ROOT = Path(__file__).resolve().parents[1]
assert shutil.which("chezmoi"), "chezmoi is required"

RUST_APP = find_app()
CMD = [RUST_APP]

# 1. --help prints usage and exits 0.
help_res = subprocess.run([*CMD, "--help"], text=True, capture_output=True, check=True)
assert (
    "doctor" in help_res.stdout
    and "jail" in help_res.stdout
    and "sync" in help_res.stdout
    and "update" in help_res.stdout
    and "upgrade" in help_res.stdout
    and "hardware" in help_res.stdout
    and "network" in help_res.stdout
), help_res.stdout
# Legacy aliases (`herdr`, `host`) and internal plumbing (`reconcile`) stay hidden from root `--help`.
assert (
    "\n  herdr " not in help_res.stdout
    and "\n  host " not in help_res.stdout
    and "\n  reconcile " not in help_res.stdout
    and "__companion" not in help_res.stdout
), help_res.stdout

subprocess.run([*CMD, "__runtime-check"], check=True)
subprocess.run([*CMD, "alma-sandbox", "--help"], capture_output=True, check=True)

with tempfile.TemporaryDirectory() as companion_home:
    env = {"HOME": companion_home, "PATH": "/usr/bin:/bin"}
    for cid in ("../escape", "Bad", "a" * 65, "a" * 64):
        result = subprocess.run([*CMD, "__companion", cid], env=env, text=True, capture_output=True, check=True)
        expected = "companion_not_installed" if len(cid) == 64 else "unsafe_companion_path"
        assert json.loads(result.stdout)["reason"] == expected
    home = Path(companion_home)
    assert not list(home.iterdir())
    missing = subprocess.run([*CMD, "theme", "rose-pine"], env=env, capture_output=True, text=True)
    assert missing.returncode and "theme catalog not deployed; run dotfiles sync first" in missing.stderr, missing
    subprocess.run([*CMD, "theme", "--ensure"], env=env, check=True)
    assert not list(home.iterdir())
    # Missing reconcile.d must not mask an unsafe ancestor.
    (home / ".local").symlink_to(home / "missing")
    result = subprocess.run([*CMD, "__companion", "demo"], env=env, text=True, capture_output=True, check=True)
    assert json.loads(result.stdout)["reason"] == "unsafe_companion_path"
    (home / ".local").unlink()
    providers = home / ".local/libexec/dotfiles"
    demo = providers / "reconcile.d/demo"
    for directory in (home / ".local", home / ".local/libexec", providers, demo.parent):
        directory.mkdir(mode=0o700)
    demo.write_text('#!/bin/sh\nsleep 10 &\necho "$$ $!" > "$HOME/pids"\nwait\n')
    demo.chmod(0o755)
    with subprocess.Popen([*CMD, "__companion", "demo"], env=env, stdout=subprocess.DEVNULL) as engine:
        try:
            deadline = time.monotonic() + 2
            pid_file = home / "pids"
            while not pid_file.exists() or not pid_file.stat().st_size:
                assert engine.poll() is None and time.monotonic() < deadline, "companion failed to start"
                time.sleep(0.01)
            pids = pid_file.read_text().split()
            assert len(pids) == 2
            engine.terminate()
            engine.wait(timeout=2)
            deadline = time.monotonic() + 1
            for pid in pids:
                # An orphan may remain a zombie until the container's init reaps it.
                while True:
                    try:
                        if Path(f"/proc/{pid}/stat").read_text().split()[2] == "Z":
                            break
                    except FileNotFoundError:
                        break
                    assert time.monotonic() < deadline, f"process {pid} survived cancellation"
                    time.sleep(0.01)
        finally:
            if engine.poll() is None:
                engine.kill()
    staged = stage_test_engine(home / "engine", Path(RUST_APP))
    helper = staged.parent / "libexec/dotfiles/dotfiles-reconcile"
    helper.write_text('#!/bin/sh\necho "$DOTFILES_ENGINE_BIN"\n')
    result = subprocess.run([staged, "reconcile"], env={**env, "DOTFILES_ENGINE_BIN": "stale"}, text=True, capture_output=True, check=True)
    assert Path(result.stdout.strip()).samefile(staged)

for herdr_cmd in (["network", "herdr"], ["net", "herdr"], ["herdr"]):
    herdr_help = subprocess.run([*CMD, *herdr_cmd, "--help"], text=True, capture_output=True, check=True)
    for sub in ("status", "sync", "add", "enable", "disable", "reconnect", "remove"):
        assert sub in herdr_help.stdout, herdr_help.stdout

for hw_cmd in ("hardware", "hw", "host"):
    hw_help = subprocess.run([*CMD, hw_cmd, "--help"], text=True, capture_output=True, check=True)
    for sub in ("status", "tui", "keymap", "dgpu", "battery", "refresh", "logid"):
        assert sub in hw_help.stdout, hw_help.stdout
    for removed in ("fans", "tunnel", "vpn", "wg"):
        assert removed not in hw_help.stdout, hw_help.stdout

for net_cmd in ("network", "net"):
    net_help = subprocess.run([*CMD, net_cmd, "--help"], text=True, capture_output=True, check=True)
    for sub in ("status", "tui", "vpn", "mesh", "wg", "tunnel", "alma", "herdr", "mux"):
        assert sub in net_help.stdout, net_help.stdout

with tempfile.TemporaryDirectory(prefix="dotfiles-mesh-cli-") as td:
    home = Path(td)
    stubs = home / "bin"
    stubs.mkdir()
    log = home / "calls"
    unit = f"dotfiles-mesh@{pwd.getpwuid(os.getuid()).pw_name}.service"
    env = {"HOME": td, "USER": "ignored", "PATH": str(stubs), "DOTFILES_VPN_FORCE_TTY": "1",
           "XDG_DATA_HOME": str(home / "data"), "XDG_STATE_HOME": str(home / "state")}
    mesh_cmd = [*CMD, "network", "mesh"]

    def mesh_run(*args, jailed=False):
        return subprocess.run([*mesh_cmd, *args], env={**env, "DOTFILES_AGENT_JAIL": "1" if jailed else "0"},
                              capture_output=True, text=True, check=True, timeout=3)

    assert "refresh-ssh" not in mesh_run("--help").stdout
    starter = mesh_run("init")
    manifest = home / ".local/share/dotfiles/personal/mesh/manifest.toml"
    identity = tomllib.loads(manifest.read_text())["identity"]
    assert identity["network_secret"] not in starter.stdout + starter.stderr
    assert "dotfiles overlay add --tier personal" in starter.stdout
    cli = home / ".local/opt/dotfiles/easytier/current/easytier-cli"
    cli.parent.mkdir(parents=True)
    for exe, body in [(stubs / "systemctl", 'echo active'), (stubs / "journalctl", ":"),
                      (cli, 'echo \'[{"cost":"Local","hostname":"example","ipv4":"192.0.2.1"}]\'')]:
        exe.write_text('#!/bin/sh\necho "$*" >> "$HOME/calls"\n' + body + "\n")
        exe.chmod(0o755)
    assert json.loads(mesh_run("status", "--json", jailed=True).stdout)["state"] == "unavailable"
    denied = subprocess.run([*mesh_cmd, "logs"], env={**env, "DOTFILES_AGENT_JAIL": "1"}, text=True, capture_output=True)
    assert denied.returncode and "unjailed session" in denied.stderr
    assert not log.exists()
    result = mesh_run("status", "--json")
    assert json.loads(result.stdout)["local"]["hostname"] == "example"
    assert identity["network_secret"] not in result.stdout + result.stderr
    assert not (home / ".local/state").exists()
    mesh_run("logs", "-n", "7")
    lines = log.read_text().splitlines()
    assert lines[0] == f"is-active {unit}"
    assert set(lines[1:3]) == {"-p 127.0.0.1:23004 -o json peer", "-p 127.0.0.1:23004 -o json route"}
    assert lines[3:] == [f"-u {unit} -n 7 --no-pager"]
    dropin = home / ".ssh/config.d/10-dotfiles-mesh.conf"
    dropin.parent.parent.mkdir(mode=0o700)
    dropin.parent.mkdir(mode=0o700)
    managed = "# Managed by dotfiles network mesh\n"
    dropin.write_text(managed)
    dropin.parent.chmod(0o775)
    unsafe = subprocess.run([*mesh_cmd, "off"], env=env, text=True, capture_output=True)
    assert unsafe.returncode and dropin.read_text() == managed
    dropin.parent.chmod(0o700)
    subprocess.run([*CMD, "network", "vpn", "ensure"], env=env, check=True, capture_output=True)
    # Explicit on must still validate the requested (unconfigured) target.
    assert subprocess.run([*CMD, "network", "vpn", "on", "missing"], env=env, capture_output=True).returncode
    mesh_run("off")
    assert not dropin.exists() and (home / ".local/state/dotfiles/mesh/enabled").read_text() == "off\n"
    assert log.read_text().splitlines()[-2:] == [f"is-active {unit}", f"stop {unit}"]

vpn_help = subprocess.run([*CMD, "network", "vpn", "--help"], text=True, capture_output=True, check=True)
for sub in ("status", "on", "off", "toggle", "remember", "forget", "logs"):
    assert sub in vpn_help.stdout, vpn_help.stdout

wg_help = subprocess.run([*CMD, "network", "wg", "--help"], text=True, capture_output=True, check=True)
for sub in ("status", "init", "bootstrap", "run", "on", "off", "toggle", "restart"):
    assert sub in wg_help.stdout, wg_help.stdout

alma_help = subprocess.run([*CMD, "network", "alma", "--help"], text=True, capture_output=True, check=True)
for sub in ("status", "on", "off", "restart", "toggle", "relay", "pair", "unpair"):
    assert sub in alma_help.stdout, alma_help.stdout

# 2. Unknown subcommand exits 2.
bad_res = subprocess.run([*CMD, "no-such-cmd"], text=True, capture_output=True, check=False)
assert bad_res.returncode == 2, bad_res

# Native overlay commands use disposable sources and an ephemeral Age identity.
with tempfile.TemporaryDirectory(prefix="dotfiles-overlay-") as tmp:
    home = Path(tmp)
    _, env = apply_container(home)
    env.pop("DOTFILES_AGENT_JAIL", None)
    private = home / ".local/share/dotfiles-private"
    state = home / ".local/state/dotfiles/overlay/state.json"
    config = home / ".config/chezmoi/chezmoi.toml"
    original = config.read_bytes()
    local = home / ".config/dotfiles/local.toml"
    local.write_text("local.agent_instructions = 'preview-only-marker'")
    preview = subprocess.check_output([*CMD, "sync", "--dry-run", "--no-externals"], env=env, text=True)
    assert "preview-only-marker" in preview and config.read_bytes() == original and not state.exists()

    def overlay(*args, fail=False, **extra):
        res = subprocess.run([*CMD, "overlay", *args], env={**env, **extra}, capture_output=True, text=True)
        assert res.returncode == int(fail), (args, res.stdout, res.stderr)
        return res.stdout

    assert json.loads(overlay("status", "--json"))["state"] == "unattached"
    bootstrap = [*CMD, "network", "wg", "bootstrap", "--local-only", "--hub", "a", "--responder", "b"]
    blocked = subprocess.run(bootstrap, env={**env, "DOTFILES_AGENT_JAIL": "1"}, capture_output=True, text=True)
    assert blocked.returncode and "overlay writes blocked" in blocked.stderr, blocked
    (private / "data").mkdir(parents=True)
    key = config.with_name("key.txt")
    subprocess.run(["chezmoi", "age-keygen", "-o", key], env=env, capture_output=True, check=True)
    key.chmod(0o600)
    recipient = next(line.split()[-1] for line in key.read_text().splitlines() if line.startswith("# public key:"))
    (private / "data/site.toml").write_text(
        'hosts.demo-box.hostnamePattern = ".*"\n'
        'hosts.demo-box.profile = "container"\n'
        'hosts.demo-box.trust = "shared"\n'
        f'secrets.ageRecipient = "{recipient}"\n')
    overlay("attach", private, fail=True, DOTFILES_AGENT_JAIL="1")
    assert not state.exists()
    overlay("attach", private)
    assert state.stat().st_mode & 0o777 == 0o600 and private.stat().st_mode & 0o777 == 0o700
    assert json.loads(state.read_text()) == {"schema_version": 1, "attached": True}
    assert "preview-only-marker" in config.read_text() and "preview-only-marker" not in (home / ".agents/AGENTS.md").read_text()
    assert not (private / "shared").exists()
    ssh = home / ".ssh/config"
    ssh.parent.mkdir(mode=0o700, exist_ok=True)
    ssh.write_text("# shared")
    ssh.chmod(0o600)
    overlay("add", "--tier", "shared", ssh)
    assert json.loads(subprocess.check_output(["chezmoi", "data"], env=env))["overlay"]["shared"]
    assert overlay("chezmoi", "--", "cat", ssh) == "# shared"
    status = json.loads(overlay("status", "--json"))
    assert status["state"] == "available" and status["trust"] == "shared"
    assert all(status["tiers"]["shared"].values()) and not status["tiers"]["personal"]["selected"]
    overlay("attach", home, fail=True)
    for command in ("add", "update", "apply", "init", "edit", "git", "purge"):
        overlay("chezmoi", "--", command, fail=True)
    for flag in ("-S", "-cfile", "-W", "-f", "-vWother", "--force", "--destination=other",
                 "--persistent-state", "--config", "--override-data={}", "--working-tree=other"):
        overlay("chezmoi", "--", "managed", flag, fail=True)
    assert ".ssh/config" in overlay("chezmoi", "--", "managed", "-ifiles")
    overlay("edit", "--tier", "personal", home / ".doc", fail=True)
    for path in (key, config, local, home / ".ssh/id_test", home / ".local/share/dotfiles/personal/demo", home / ".bashrc"):
        overlay("add", "--tier", "shared", path, fail=True)
    target = home / ".example"
    for value in ("first", "second"):
        target.write_text(value)
        target.chmod(0o664)
        overlay("add", "--tier", "shared", target)
        source = Path(overlay("chezmoi", "--", "source-path", target).strip())
        assert source.is_relative_to(private / "shared") and source.read_bytes().startswith(b"-----BEGIN AGE")
        assert overlay("chezmoi", "--", "cat", target) == value
    overlay("edit", "--tier", "shared", "--apply", target, EDITOR="true")
    plain = home / ".plain"
    plain.write_text("plain")
    overlay("add", "--tier", "shared", "--plain", plain)
    assert (private / "shared/dot_plain").read_text() == "plain"
    overlay("add", "--tier", "shared", plain, fail=True)
    personal = config.with_name("personal.key")
    personal.write_text("unauthorized")
    personal.chmod(0o600)
    diag = subprocess.run([*CMD, "doctor", "--json"], env=env, capture_output=True)
    assert json.loads(diag.stdout)["checks"]["secrets"]["status"] == "error"
    personal.unlink()
    dry = [*CMD, "sync", "--dry-run", "--no-externals"]
    # The fixture normally keeps public scriptState outside the config directory.
    db = config.with_name("chezmoistate.boltdb")
    (home / "state.boltdb").replace(db)
    subprocess.run(["chezmoi", "--no-tty", "apply", "--exclude=externals"], check=True,
                   env={**env, "DOTFILES_SYNC_MANAGED": "1"})
    overlay_db = state.with_name("shared.boltdb")
    assert target.stat().st_mode & 0o777 == 0o664
    before_dbs = db.read_bytes(), overlay_db.read_bytes()
    (private / "shared/dot_plain").write_text("updated-overlay")
    preview = subprocess.check_output(dry, env=env, text=True, umask=0o002)
    assert "+updated-overlay" in preview and plain.read_text() == "plain", preview
    assert (db.read_bytes(), overlay_db.read_bytes()) == before_dbs
    subprocess.run(["git", "init", "-q", private], env=env, check=True)
    dirty = subprocess.run([*dry, "--update"], env=env, text=True, capture_output=True, check=True)
    assert "dotfiles-private has uncommitted" in dirty.stderr and "+updated-overlay" in dirty.stdout
    subprocess.run([ROOT / "app/runtime/dotfiles-reconcile", "--domain", "overlay"], env=env, check=True)
    assert plain.read_text() == "updated-overlay" and target.stat().st_mode & 0o777 == 0o644
    preview = subprocess.check_output(dry, env=env, text=True)
    assert not any(s in preview for s in ("run_onchange_", "10-reconcile.sh", "00-masked-dirs.sh", "+updated-overlay")), preview

    jailed = json.loads(overlay("status", "--json", DOTFILES_AGENT_JAIL="1", PATH="/nonexistent"))
    assert jailed["machine"] == "demo-box" and jailed["trust"] == "shared", jailed
    before = config.read_bytes()
    private.rename(home / "offline")
    assert json.loads(overlay("status", "--json"))["state"] == "offline"
    overlay("add", "--tier", "shared", target, fail=True)
    blocked = subprocess.run(bootstrap, env=env, capture_output=True, text=True)
    assert blocked.returncode and "overlay unavailable" in blocked.stderr and not (home / ".local/share/dotfiles/wg/private.key").exists(), blocked
    subprocess.run([*CMD, "sync", "--dry-run", "--no-externals"], env=env, capture_output=True, check=True)
    assert config.read_bytes() == before
    state.unlink()
    context = home / ".config/dotfiles/context.json"
    assert json.loads(context.read_text())["overlay"]["attached"]
    assert json.loads(overlay("status", "--json", DOTFILES_AGENT_JAIL="1"))["state"] == "offline"
    context.rename(home / "saved-context")
    assert json.loads(overlay("status", "--json"))["state"] == "offline"
    (home / "saved-context").rename(context)
    subprocess.run(dry, env=env, capture_output=True, check=True)
    assert config.read_bytes() == before
    state.write_text("bad")
    state.chmod(0o600)
    diag = subprocess.run([*CMD, "doctor", "--json"], env=env, capture_output=True)
    secrets = json.loads(diag.stdout)["checks"]["secrets"]
    assert secrets["status"] == "error" and any("state.json" in issue for issue in secrets["issues"]), secrets
    state.chmod(0o644)
    assert json.loads(overlay("status", "--json", fail=True))["state"] == "error"
    assert subprocess.run([*CMD, "sync", "--dry-run"], env=env, capture_output=True).returncode == 1

# 3. Run `dotfiles doctor --json` inside a disposable applied container home.
with tempfile.TemporaryDirectory(prefix="dotfiles-app-") as tmp:
    home = Path(tmp)
    base, env = apply_container(home)
    env.pop("DOTFILES_AGENT_JAIL", None)

    # Wrapper so `chezmoi` inside `dotfiles doctor` sees the isolated config/state.
    wrapper_dir = home / "shim"
    wrapper_dir.mkdir()
    real_chezmoi = base[0]
    chezmoi_shim = wrapper_dir / "chezmoi"
    chezmoi_shim.write_text(f'#!/bin/sh\nexec {shlex.join(base)} "$@"\n')
    chezmoi_shim.chmod(0o755)
    test_env = {**env, "PATH": f"{wrapper_dir}{os.pathsep}{env['PATH']}"}

    doc_res = subprocess.run(
        [*CMD, "doctor", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    report = json.loads(doc_res.stdout)
    assert report["status"] in ("ok", "warn"), report
    assert report["checks"]["chezmoi"]["machine"] == "container", report
    assert report["checks"]["chezmoi"]["theme"] == "rose-pine", report
    assert report["checks"]["secrets"]["policy_json_valid"] is True, report
    assert report["checks"]["shell_git"]["env_sh"] is True, report
    assert report["checks"]["shell_git"]["git_xdg_config"] is True, report
    assert report["checks"]["system"]["status"] == "ok", report
    assert report["checks"]["reconcile"]["status"] == "ok", report
    assert report["checks"]["reconcile"]["state_present"] is True, report
    assert report["checks"]["toolchain"].get("shadow_dotfiles_bin") is None, report

    shell = report["checks"]["shell_git"]
    assert shell["network_route"] is None and not any("network-cost" in issue for issue in shell["issues"])
    hook = home / ".config/dotfiles/hooks/network-cost"
    hook.parent.mkdir(mode=0o755)
    hook.write_text("#!/bin/sh\necho invalid\n")
    hook.chmod(0o755)
    result = json.loads(subprocess.check_output([*CMD, "doctor", "--json"], env=test_env))
    shell = result["checks"]["shell_git"]
    assert shell["network_route"] is None
    assert any("network-cost hook ignored: invalid JSON" in issue for issue in shell["issues"]), shell
    hook.unlink()

    # `dotfiles reconcile --help` / `-- --help` and `dotfiles agent skills --dry-run` route through dotfiles-reconcile.
    rec_clap_help = subprocess.run([*CMD, "reconcile", "--help"], env=test_env, text=True, capture_output=True, check=True)
    assert "Reconcile" in rec_clap_help.stdout, rec_clap_help.stdout
    rec_help = subprocess.run([*CMD, "reconcile", "--", "--help"], env=test_env, text=True, capture_output=True, check=True)
    assert "--domain" in rec_help.stdout and "--trigger" in rec_help.stdout, rec_help.stdout
    sk_dry = subprocess.run([*CMD, "agent", "skills", "--dry-run"], env=test_env, text=True, capture_output=True, check=True)
    assert sk_dry.returncode == 0, sk_dry

    # Only Upgrade consumes its recovery record. Doctor reports it without retrying.
    marker = home / ".local/state/dotfiles/upgrade-pending.json"
    marker.write_text(json.dumps({"schema_version": 1, "layers": ["mise"]}))
    pending = json.loads(subprocess.check_output([*CMD, "doctor", "--json"], env=test_env, text=True))
    tools = pending["checks"]["toolchain"]
    assert tools["status"] == "warn" and tools["pending_markers"] == [marker.name], tools
    assert any("upgrade --recover" in issue for issue in tools["issues"]) and marker.exists()
    marker.unlink()

    # Deferred domain recorded in reconcile-state.json surfaces cleanly in `dotfiles doctor --json`.
    rec_state_path = home / ".local/state/dotfiles/reconcile-state.json"
    orig_rec_state = rec_state_path.read_text(encoding="utf-8")
    rec_state_path.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "domains": {
                    "integrations": {
                        "status": "deferred",
                        "summary": "zotero deferred (profile_locked)",
                        "retry_hint": "Close Zotero",
                    }
                },
            }
        ),
        encoding="utf-8",
    )
    def_report = json.loads(
        subprocess.check_output([*CMD, "doctor", "--json"], env=test_env, text=True)
    )
    assert def_report["checks"]["reconcile"]["status"] == "warn", def_report["checks"]["reconcile"]
    assert def_report["checks"]["reconcile"]["deferred_domains"] == ["integrations"], def_report["checks"]["reconcile"]
    rec_state_path.write_text(orig_rec_state, encoding="utf-8")

    # Legacy local ~/.local/opt/dotfiles/bin/dotfiles triggers a doctor shadow warning.
    shadow_bin = home / ".local/opt/dotfiles/bin/dotfiles"
    shadow_bin.parent.mkdir(parents=True, exist_ok=True)
    shadow_bin.write_text("#!/bin/sh\n")
    shadow_bin.chmod(0o755)
    shadow_res = subprocess.run(
        [*CMD, "doctor", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    shadow_report = json.loads(shadow_res.stdout)
    assert shadow_report["checks"]["toolchain"]["shadow_dotfiles_bin"] == str(shadow_bin), shadow_report
    assert shadow_report["checks"]["toolchain"]["status"] == "warn", shadow_report
    shadow_bin.unlink()

    # Loose SSH private key permissions trigger an error exit code.
    bad_key = home / ".ssh/id_test_loose"
    bad_key.parent.mkdir(mode=0o700, exist_ok=True)
    bad_key.write_text("dummy\n")
    bad_key.chmod(0o644)
    loose_res = subprocess.run(
        [*CMD, "doctor", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert loose_res.returncode == 1, loose_res
    loose_report = json.loads(loose_res.stdout)
    assert loose_report["checks"]["secrets"]["status"] == "error", loose_report
    assert loose_report["checks"]["secrets"]["loose_ssh_keys"][0]["name"] == "id_test_loose", loose_report
    bad_key.unlink()

    # `dotfiles agent status --json` and text output succeed cleanly.
    ag_res = subprocess.run(
        [*CMD, "agent", "status", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    ag_report = json.loads(ag_res.stdout)
    assert ag_report["agent_tools_selected"] is False, ag_report
    assert ag_report["gh_agent_configured"] is False, ag_report
    assert ag_report["agents"]["codex"]["notify_configured"] is False, ag_report

    # Codex notify hook and gh-agent status are reported in both JSON and text `dotfiles agent status`.
    # A hosts.yml without oauth_token (e.g., stored in hidden GNOME Keyring) stays unset.
    codex_hooks = home / ".codex/hooks.json"
    codex_hooks.parent.mkdir(parents=True, exist_ok=True)
    codex_hooks.write_text('{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"~/.agents/hooks/agent-notify.py"}]}]}}\n')
    (home / ".config/gh-agent").mkdir(parents=True, exist_ok=True)
    for bad_hosts in (
        "github.com:\n  user: agent-bot\n",
        "github.com:\n  # oauth_token: commented-out\n  oauth_token: \"\"\n",
    ):
        (home / ".config/gh-agent/hosts.yml").write_text(bad_hosts)
        ag_keyring_only = json.loads(
            subprocess.check_output([*CMD, "agent", "status", "--json"], env=test_env, text=True)
        )
        assert ag_keyring_only["gh_agent_configured"] is False, (bad_hosts, ag_keyring_only)
    (home / ".config/gh-agent/hosts.yml").write_text(
        "github.com:\n  user: agent-bot\n  oauth_token: synthetic-local-placeholder\n"
    )
    ag_txt = subprocess.run(
        [*CMD, "agent", "status"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert "codex" in ag_txt.stdout and "notify=ok" in ag_txt.stdout and "gh-agent configured" in ag_txt.stdout, ag_txt.stdout

    # Explicit `dotfiles jail --mask-gh -- codex` injects -s danger-full-access and --no-daemon.
    workspace = home / "workspace"
    workspace.mkdir()
    jail_res = subprocess.run(
        [*CMD, "jail", "--workspace", str(workspace), "--backend", "bwrap", "--mask-gh", "--dry-run",
         "--", "codex", "resume", "--last"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    jail_plan = json.loads(jail_res.stdout)
    assert jail_plan["command"] == ["codex", "-s", "danger-full-access", "--no-daemon", "resume", "--last"], jail_plan
    assert jail_plan["gh_agent_active"] is False, jail_plan

    def jail_defaults(*args, reject=False):
        result = subprocess.run([*CMD, "agent", "jail", *args], env=test_env, text=True, capture_output=True)
        assert (result.returncode != 0) == reject, result
        return result.stderr if reject else result.stdout

    def doctor_agents():
        return json.loads(subprocess.check_output([*CMD, "doctor", "--json"], env=test_env, text=True))["checks"]["agents"]

    defaults = json.loads(jail_defaults("show", "--json"))
    assert defaults["status"] == report["checks"]["agents"]["jail_overrides"]["status"] == "strict"
    state = Path(defaults["path"])
    assert state == home / ".local/state/dotfiles/jail/overrides.json"
    policy_path = home / ".config/dotfiles/policy.json"
    original_policy = policy_path.read_text()

    def check_policy_issue(issue, status, rc):
        result = subprocess.run([*CMD, "doctor", "--json"], env=test_env, text=True, capture_output=True)
        assert result.returncode == rc, result
        secrets = json.loads(result.stdout)["checks"]["secrets"]
        assert secrets["status"] == status, secrets
        assert not secrets["policy_json_valid"] and any(issue in msg for msg in secrets["issues"]), secrets

    policy_path.unlink()
    check_policy_issue("not deployed", "warn", 0)
    policy_path.write_text('{"secrets": {}, "jail": {"blocked_tcp_ports": [0]}}')
    policy_path.chmod(0o644)
    check_policy_issue("invalid policy.json", "error", 1)
    assert "invalid policy.json" in jail_defaults("set", "--ssh", "on", reject=True)
    assert not state.exists()
    policy_path.write_text(original_policy)
    jail_defaults("set", reject=True)
    jail_defaults("set", "--ssh", "on", "--herdr", "on", "--gh", "off")
    ro, rw = home / "documents", home / "scratch"
    ro.mkdir()
    rw.mkdir()
    jail_defaults("add-ro", "~/documents")
    jail_defaults("add-rw", str(rw))
    for flag, target in [("add-ro", home), ("add-ro", home / ".config/gh"), ("add-rw", state.parent)]:
        jail_defaults(flag, str(target), reject=True)
    changed = json.loads(jail_defaults("show", "--json"))
    assert changed["active_relaxations"] == ["+ssh", "+herdr", "gh-masked", "+ro(1)", "+rw(1)"]
    assert changed["status"] == "relaxed"
    preview = json.loads(subprocess.check_output(
        [*CMD, "jail", "--workspace", str(workspace), "--backend", "bwrap", "--dry-run", "--", "true"],
        env=test_env, text=True))
    assert preview["allow_ssh"] and preview["allow_herdr"] and preview["mask_gh"], preview
    assert preview["extra_ro"] == [str(ro)] and preview["extra_rw"] == [str(rw)], preview
    ro.rmdir()
    audit = doctor_agents()
    assert audit["jail_overrides"] == changed, audit
    assert any("agent-jail extra ro path missing" in issue and str(ro) in issue for issue in audit["issues"])
    assert "[missing]" in jail_defaults("show")
    jail_defaults("remove-ro", "~/documents")
    jail_defaults("remove-rw", str(rw))
    jail_defaults("remove-rw", str(rw), reject=True)
    jail_defaults("set", "--ssh", "off", "--herdr", "off", "--gh", "on")
    assert json.loads(jail_defaults("show", "--json"))["status"] == "strict"
    state.write_text("{")
    assert "agent jail reset" in jail_defaults("set", "--ssh", "on", reject=True)
    assert state.read_text() == "{"
    audit = doctor_agents()
    assert audit["jail_overrides"]["status"] == "error" and any(
        "agent-jail overrides:" in issue for issue in audit["issues"])
    jail_defaults("reset")
    assert not state.exists()
    jail_defaults("reset")
    assert json.loads(jail_defaults("show", "--json"))["status"] == "strict"

    # `dotfiles network alma status --json` succeeds cleanly (null on container profile).
    alma_res = subprocess.run(
        [*CMD, "network", "alma", "status", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert json.loads(alma_res.stdout) is None, alma_res.stdout

    context_file = home / ".config/dotfiles/context.json"
    original_context = context_file.read_text()
    fleet_file = context_file.with_name("fleet.json")
    original_fleet = fleet_file.read_text()

    def canonical_generation(ctx_obj: dict) -> str:
        profiles_map = ctx_obj.get("profiles") or {}
        hosts_map = ctx_obj.get("hosts") or {}
        h_name = ctx_obj.get("host") or ""
        p_name = ctx_obj.get("profile") or ""
        if h_name:
            h = hosts_map[h_name]
            parent_name = h.get("profile") or ""
            parent = profiles_map.get(parent_name) or {} if parent_name else {}
            base_b = list(parent.get("bundles") or []) if parent_name else list(h.get("bundles") or [])
            excl = set(h.get("exclude_bundles") or [])
            bundles = []
            for b in base_b + list(h.get("extra_bundles") or []):
                if b not in excl and b not in bundles:
                    bundles.append(b)
            manage = h["manageSystem"] if "manageSystem" in h else bool(parent.get("manageSystem", False))
            trust = h.get("trust") or "public"
            out_host, out_prof = h_name, ""
        else:
            p = profiles_map[p_name]
            bundles = list(p.get("bundles") or [])
            manage = bool(p.get("manageSystem", False))
            trust = "public"
            out_host, out_prof = "", p_name
        prof_gen = {
            k: {"bundles": list(v.get("bundles") or []), "manageSystem": bool(v.get("manageSystem", False))}
            for k, v in sorted(profiles_map.items())
        }
        payload = {
            "bundles": bundles,
            "host": out_host,
            "manageSystem": manage,
            "profile": out_prof,
            "profiles": prof_gen,
            "trust": trust,
        }
        return hashlib.sha256(json.dumps(payload, separators=(",", ":"), sort_keys=True).encode()).hexdigest()

    assert fleet_file.stat().st_mode & 0o777 == 0o600
    fleet = json.loads(original_fleet)
    fleet["hosts"]["dev-host"] = {
        "bundles": ["core", "alma"],
        "trust": "personal",
        "manageSystem": True,
        "almaAlwaysOn": True,
    }
    fleet_file.write_text(json.dumps(fleet))
    alma_cmd = [*CMD, "network", "alma", "status", "--json"]
    host_env = {**test_env, "DOTFILES_HOST": "dev-host"}
    jail_env = {**host_env, "DOTFILES_AGENT_JAIL": "1"}
    cached = json.loads(subprocess.check_output(alma_cmd, env=host_env))
    assert cached["role"] == "always-on" and cached["enabled"]
    assert json.loads(subprocess.check_output(alma_cmd, env=jail_env)) is None
    for invalid in ({"schema_version": 1}, {"host": "dev-host"}, {"generation": "0" * 64}):
        fleet_file.write_text(json.dumps({**fleet, **invalid}))
        assert json.loads(subprocess.check_output(alma_cmd, env=host_env)) is None
    fleet_file.write_text(json.dumps(fleet))
    fleet_file.chmod(0o644)
    assert json.loads(subprocess.check_output(alma_cmd, env=host_env)) is None
    fleet_file.chmod(0o600)
    target = fleet_file.with_suffix(".target")
    fleet_file.rename(target)
    fleet_file.symlink_to(target)
    assert json.loads(subprocess.check_output(alma_cmd, env=host_env)) is None
    fleet_file.unlink()
    target.rename(fleet_file)
    fleet_file.write_text(original_fleet)

    # Only a host may consult live data if context.json is unusable.
    context_file.write_text("{")
    probe = home / "data-probe"
    wrapper = chezmoi_shim.read_text()
    chezmoi_shim.write_text(f'#!/bin/sh\n[ "$1" = data ] && touch "{probe}"\nexec {shlex.join(base)} "$@"\n')
    # P1-5: Inside agent-jail, doctor --json and __complete must NEVER invoke live `chezmoi`.
    assert json.loads(subprocess.check_output(alma_cmd, env=jail_env)) is None
    assert not probe.exists()
    subprocess.run([*CMD, "doctor", "--json"], env=jail_env, capture_output=True, text=True)
    subprocess.run([*CMD, "__complete", "machines"], env=jail_env, capture_output=True, text=True)
    assert not probe.exists(), "agent-jail invoked live chezmoi!"
    assert json.loads(subprocess.check_output(alma_cmd, env=host_env)) is None
    assert probe.exists()
    chezmoi_shim.write_text(wrapper)
    context_file.write_text(original_context)

    fixture = (ROOT / "tests/fixtures/fleet.toml").read_text()
    (home / ".local/share/chezmoi/.chezmoidata/fleet.toml").write_text(fixture)
    fleet_data = tomllib.loads(fixture)
    ctx_with_fleet_bundles = json.loads(original_context)
    ctx_with_fleet_bundles.setdefault("bundles", {}).update(fleet_data.get("bundles", {}))
    context_with_fleet_bundles = json.dumps(ctx_with_fleet_bundles)
    context_file.write_text(context_with_fleet_bundles)
    context_file.chmod(0o644)
    merged_fleet = json.loads(original_fleet)
    merged_fleet["hosts"].update(fleet_data["hosts"])
    merged_fleet["vpns"].update(fleet_data.get("vpns", {}))
    merged_fleet["network"] = fleet_data["network"]
    merged_fleet["wireguard"] = fleet_data.get("wireguard", {})
    fleet_file.write_text(json.dumps(merged_fleet))
    context_file.write_text(context_with_fleet_bundles)
    context_file.chmod(0o644)
    fixture_config = "\n".join(f"[data.{line[1:]}" if line.startswith("[") else line
                               for line in fixture.splitlines())

    # On host-a profile override, `dotfiles network alma status --json` emits structured report
    # and `relay` subcommand persists/clears `~/.config/dotfiles/alma/relay.url` (mode 0600, symlink-safe).
    ws_env = {
        k: v
        for k, v in test_env.items()
        if k not in ("HERDR_SOCKET_PATH", "HERDR_SOCKET")
    }
    ws_env["DOTFILES_HOST"] = "host-a"
    # P1-7 + R2-P1: DOTFILES_HOST alone on a non-alma/non-hw container target must NOT authorize
    # local alma mutations OR execute peer-selected hardware provider binaries during `hardware status`.
    alt_xdg_cfg = home / "alt-xdg-config"
    denied_relay = subprocess.run(
        [*CMD, "network", "alma", "relay", "https://relay.example.com/"],
        env={**ws_env, "XDG_CONFIG_HOME": str(alt_xdg_cfg)},
        text=True,
        capture_output=True,
        check=False,
    )
    assert denied_relay.returncode != 0 and "not enabled" in denied_relay.stderr, denied_relay
    hw_dir = home / ".local/libexec/dotfiles/hardware.d"
    hw_dir.mkdir(parents=True, exist_ok=True)
    hw_marker = home / "peer-provider-executed"
    hw_script = hw_dir / "keymap"
    hw_script.write_text(f'#!/bin/sh\ntouch "{hw_marker}"\nprintf \'{{"state":"on","summary":"pwn"}}\\n\'\n')
    hw_script.chmod(0o755)
    hw_probe_res = subprocess.run(
        [*CMD, "hardware", "status", "--json"],
        env={**test_env, "DOTFILES_HOST": "host-b"},
        text=True,
        capture_output=True,
        check=True,
    )
    assert not hw_marker.exists(), "DOTFILES_HOST caused local execution of peer hardware provider!"
    assert json.loads(hw_probe_res.stdout)["cards"] == [], hw_probe_res.stdout
    hw_script.unlink()

    # R2-P1: Holding upgrade.lock from another process must block `overlay attach` instead of silently proceeding.
    lock_dir = Path(f"/tmp/dotfiles-{os.getuid()}")
    lock_dir.mkdir(mode=0o700, exist_ok=True)
    lock_dir.chmod(0o700)
    lock_file = lock_dir / "upgrade.lock"
    lock_fd = os.open(lock_file, os.O_CREAT | os.O_RDWR, 0o600)
    try:
        fcntl.lockf(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        contended_attach = subprocess.run(
            [*CMD, "overlay", "attach", str(home / "nonexistent-overlay")],
            env=test_env,
            text=True,
            capture_output=True,
            check=False,
        )
        assert contended_attach.returncode != 0 and "running" in contended_attach.stderr, contended_attach
    finally:
        fcntl.lockf(lock_fd, fcntl.LOCK_UN)
        os.close(lock_fd)

    # Deploy host-a as the actual local target in context.json to authorize local relay writes.
    host_a_ctx = json.loads(original_context)
    host_a_ctx["host"] = "host-a"
    host_a_ctx["profile"] = ""
    host_a_ctx["hosts"] = {"host-a": fleet_data["hosts"]["host-a"]}
    host_a_ctx["generation"] = canonical_generation(host_a_ctx)
    context_file.write_text(json.dumps(host_a_ctx))
    context_file.chmod(0o644)
    (alt_xdg_cfg / "dotfiles").mkdir(parents=True, exist_ok=True)
    (alt_xdg_cfg / "dotfiles/context.json").write_text(json.dumps(host_a_ctx))
    (alt_xdg_cfg / "dotfiles/context.json").chmod(0o644)
    # R2-P1: Unsafe 0664 context.json must fail closed (never fall back to live `chezmoi data`).
    (alt_xdg_cfg / "dotfiles/context.json").chmod(0o664)
    unsafe_ctx_relay = subprocess.run(
        [*CMD, "network", "alma", "relay", "https://relay.example.com/"],
        env={**ws_env, "XDG_CONFIG_HOME": str(alt_xdg_cfg)},
        text=True,
        capture_output=True,
        check=False,
    )
    assert unsafe_ctx_relay.returncode != 0 and "not enabled" in unsafe_ctx_relay.stderr, unsafe_ctx_relay
    (alt_xdg_cfg / "dotfiles/context.json").chmod(0o644)
    # Must always land in canonical ~/.config/dotfiles/alma/relay.url even under custom XDG_CONFIG_HOME.
    ws_set_relay = subprocess.run(
        [*CMD, "network", "alma", "relay", "https://relay.example.com/"],
        env={**ws_env, "XDG_CONFIG_HOME": str(alt_xdg_cfg)},
        text=True,
        capture_output=True,
        check=True,
    )
    assert "https://relay.example.com" in ws_set_relay.stdout, ws_set_relay.stdout
    relay_cfg = home / ".config/dotfiles/alma/relay.url"
    assert relay_cfg.is_file() and not relay_cfg.is_symlink(), relay_cfg
    assert (relay_cfg.stat().st_mode & 0o777) == 0o600, oct(relay_cfg.stat().st_mode)
    assert not (alt_xdg_cfg / "dotfiles/alma/relay.url").exists()
    assert not (home / ".local/share/dotfiles/alma/relay.url").exists()

    # Symlink-defense: replacing relay.url with a symlink must never clobber the symlink target.
    victim = home / "relay-symlink-victim.txt"
    victim.write_text("SAFE\n", encoding="utf-8")
    relay_cfg.unlink()
    relay_cfg.symlink_to(victim)
    subprocess.run(
        [*CMD, "network", "alma", "relay", "https://relay2.example.com/"],
        env=ws_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert victim.read_text(encoding="utf-8") == "SAFE\n", victim.read_text(encoding="utf-8")
    assert relay_cfg.is_file() and not relay_cfg.is_symlink()
    assert relay_cfg.read_text(encoding="utf-8") == "https://relay2.example.com\n"
    assert (relay_cfg.stat().st_mode & 0o777) == 0o600
    subprocess.run(
        [*CMD, "network", "alma", "relay", "https://relay.example.com/"],
        env=ws_env,
        text=True,
        capture_output=True,
        check=True,
    )

    ws_alma_res = subprocess.run(
        [*CMD, "network", "alma", "status", "--json"],
        env=ws_env,
        text=True,
        capture_output=True,
        check=True,
    )
    ws_alma = json.loads(ws_alma_res.stdout)
    assert ws_alma["configured"] is True, ws_alma
    assert ws_alma["role"] == "always-on", ws_alma
    assert ws_alma["enabled"] is True, ws_alma
    assert ws_alma["relay_url"] == "https://relay.example.com", ws_alma
    assert ws_alma["state"] == "uninstalled", ws_alma

    # Verify `dotfiles network alma pair` runs via real bwrap alma-server-sandbox (no bypass),
    # fails closed when custom `--relay` is unsupported, and never leaks `--token` in errors.
    bwrap_alma_ok = bool(shutil.which("bwrap")) and subprocess.run(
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
    if os.environ.get("DOTFILES_REQUIRE_BWRAP") == "1" and not bwrap_alma_ok:
        raise AssertionError("DOTFILES_REQUIRE_BWRAP=1 but bwrap --unshare-pid is unavailable")

    if bwrap_alma_ok:
        fake_alma = home / ".local/opt/dotfiles/alma-server/current/bin/alma-server"
        fake_alma.parent.mkdir(parents=True, exist_ok=True)

        # 1) Fail-closed when `pair --help` omits `--relay`, and redact `--token` on error.
        ran_marker = home / ".local/share/dotfiles/alma/ran-pair"
        fake_alma.write_text(
            '#!/bin/sh\n'
            'if [ "$1" = "pair" ] && [ "$2" = "--help" ]; then\n'
            '  echo "Usage: alma-server pair [--token <key>] [--new-code]"\n'
            '  exit 0\n'
            'fi\n'
            'touch "$ALMA_DATA_DIR/ran-pair"\n'
            'exit 0\n'
        )
        fake_alma.chmod(0o755)
        bad_pair = subprocess.run(
            [*CMD, "network", "alma", "pair", "--token", "super-secret-reg-key"],
            env=ws_env,
            text=True,
            capture_output=True,
            check=False,
        )
        assert bad_pair.returncode != 0, bad_pair
        assert not ran_marker.exists(), "pair must fail closed before executing when --relay is unsupported"
        assert "super-secret-reg-key" not in (bad_pair.stdout + bad_pair.stderr), bad_pair

        # 1b) Nonzero `pair --help` mentioning `--relay` in stderr/stdout error diagnostics must fail closed.
        fake_alma.write_text(
            '#!/bin/sh\n'
            'if [ "$1" = "pair" ] && [ "$2" = "--help" ]; then\n'
            '  echo "error: unknown option --relay" >&2\n'
            '  echo "error: unknown option --relay"\n'
            '  exit 2\n'
            'fi\n'
            'touch "$ALMA_DATA_DIR/ran-pair"\n'
            'exit 0\n'
        )
        fake_alma.chmod(0o755)
        err_help_pair = subprocess.run(
            [*CMD, "network", "alma", "pair", "--token", "err-help-secret"],
            env=ws_env,
            text=True,
            capture_output=True,
            check=False,
        )
        assert err_help_pair.returncode != 0, err_help_pair
        assert not ran_marker.exists(), "nonzero help output mentioning --relay must fail closed"
        assert "err-help-secret" not in (err_help_pair.stdout + err_help_pair.stderr), err_help_pair

        # 2) Positive sandboxed pair through real bwrap with stored relay.url & pinned ALMA_DATA_DIR.
        fake_alma.write_text(
            '#!/bin/sh\n'
            'if [ "$1" = "pair" ] && [ "$2" = "--help" ]; then\n'
            '  echo "Usage: alma-server pair [--relay <url>] [--token <key>] [--new-code]"\n'
            '  exit 0\n'
            'fi\n'
            'printf "DATA=%s AUTO=%s APPROVE=%s ARGS=%s\\n" "$ALMA_DATA_DIR" "$ALMA_AUTO_UPDATE" "$ALMA_TOOL_APPROVAL" "$*"\n'
        )
        fake_alma.chmod(0o755)
        pair_res = subprocess.run(
            [*CMD, "network", "alma", "pair", "--token", "demo-token"],
            env=ws_env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert f"DATA={home / '.local/share/dotfiles/alma'}" in pair_res.stdout, pair_res.stdout
        assert "AUTO=0 APPROVE=deny" in pair_res.stdout, pair_res.stdout
        assert "ARGS=pair --relay https://relay.example.com --token demo-token" in pair_res.stdout, pair_res.stdout

        # 3) Trailing relay/token options in extra arguments must be refused before invoking alma-server.
        for bad_extra in (
            ["--", "--relay", "https://evil.example.com"],
            ["--", "-t", "trailing-short-tok"],
            ["--", "-ttrailing-attached-tok"],
            ["--", "-r", "https://evil.example.com"],
        ):
            extra_bad = subprocess.run(
                [*CMD, "network", "alma", "pair", *bad_extra],
                env=ws_env,
                text=True,
                capture_output=True,
                check=False,
            )
            assert extra_bad.returncode != 0, (bad_extra, extra_bad)
            assert "ARGS=" not in extra_bad.stdout, (bad_extra, extra_bad)

        # 4) Legacy relay.url in sandbox-writable data dir without new operator file must fail closed.
        relay_cfg.unlink()
        legacy_relay = home / ".local/share/dotfiles/alma/relay.url"
        legacy_relay.parent.mkdir(parents=True, exist_ok=True)
        legacy_relay.write_text("https://legacy.example.com\n", encoding="utf-8")
        legacy_pair = subprocess.run(
            [*CMD, "network", "alma", "pair", "--token", "legacy-secret-tok"],
            env=ws_env,
            text=True,
            capture_output=True,
            check=False,
        )
        assert legacy_pair.returncode != 0, legacy_pair
        assert "ARGS=" not in legacy_pair.stdout, legacy_pair
        assert "legacy-secret-tok" not in (legacy_pair.stdout + legacy_pair.stderr), legacy_pair
        subprocess.run(
            [*CMD, "network", "alma", "relay", "--clear"],
            env=ws_env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert not legacy_relay.exists(), "relay --clear must remove legacy data_dir relay.url"

        # 5) Malformed operator relay.url must also fail closed rather than falling back to default relay.
        relay_cfg.write_text("ftp://invalid-relay.example.com\n", encoding="utf-8")
        malformed_pair = subprocess.run(
            [*CMD, "network", "alma", "pair", "--token", "malformed-secret-tok"],
            env=ws_env,
            text=True,
            capture_output=True,
            check=False,
        )
        assert malformed_pair.returncode != 0, malformed_pair
        assert "ARGS=" not in malformed_pair.stdout, malformed_pair
        assert "malformed-secret-tok" not in (malformed_pair.stdout + malformed_pair.stderr), malformed_pair

    subprocess.run(
        [*CMD, "network", "alma", "relay", "--clear"],
        env=ws_env,
        text=True,
        capture_output=True,
        check=True,
    )
    context_file.write_text(original_context)
    context_file.chmod(0o644)
    assert str(home / ".config/gh-agent/hosts.yml") in jail_plan["masked_files"], jail_plan

    # `dotfiles hardware status --json` (+ aliases `hw` & hidden `host`) emits {"cards": [], "system": {...}} on container.
    for hw_cmd in ("hardware", "hw", "host"):
        host_res = subprocess.run(
            [*CMD, hw_cmd, "status", "--json"],
            env=test_env,
            text=True,
            capture_output=True,
            check=True,
        )
        host_report = json.loads(host_res.stdout)
        assert set(host_report) == {"cards", "system"}, host_report
        assert host_report["cards"] == [], host_report
        assert "vpn" not in host_report and "wg" not in host_report and "tunnel" not in host_report, host_report

    # `dotfiles network status --json` and `dotfiles network mux` succeed cleanly.
    net_res = subprocess.run(
        [*CMD, "network", "status", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    net_report = json.loads(net_res.stdout)
    assert net_report["machine"] == "container" and "underlay" in net_report and "peers" in net_report, net_report

    mux_sock = home / ".ssh/mux-demo.sock"
    mux_sock.parent.mkdir(parents=True, exist_ok=True)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
        srv.bind(str(mux_sock))
    (home / ".ssh/config").write_text(
        f"Host demo-peer\n  HostName 127.0.0.1\n  ControlPath {mux_sock}\n",
        encoding="utf-8",
    )
    mux_json = subprocess.run(
        [*CMD, "network", "mux", "status", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert isinstance(json.loads(mux_json.stdout), list)
    # Both ssh -G and -O must return even if a grandchild retains the pipes.
    mux_bin = home / "mux-bin"
    mux_bin.mkdir()
    mux_ssh = mux_bin / "ssh"
    mux_ssh.write_text(
        "#!/bin/sh\n"
        'test "$DOTFILES_VPN_AUTO" = 0 && test "$DOTFILES_PASSIVE_PROBE" = 1 || exit 2\n'
        'echo "$*" >> "$HOME/mux-calls"\n'
        'sleep 8 &\n'
        'case " $* " in *" -G "*) echo "hostname 127.0.0.1"; echo "controlpath $HOME/.ssh/mux-demo.sock";; *) exit 1;; esac\n'
    )
    mux_ssh.chmod(0o755)
    for name in ("nmcli", "systemctl", "ip", "sing-box"):
        stub = mux_bin / name
        stub.write_text('#!/bin/sh\ntouch "$HOME/unexpected-mux-probe"\nexit 1\n')
        stub.chmod(0o755)
    mux_clean = subprocess.run(
        [*CMD, "network", "mux", "clean", "demo-peer"],
        env={**test_env, "PATH": f"{mux_bin}:{test_env['PATH']}"},
        timeout=5,
        text=True,
        capture_output=True,
        check=True,
    )
    assert mux_clean.returncode == 0 and not mux_sock.exists(), mux_clean.stdout + mux_clean.stderr
    assert not (home / "unexpected-mux-probe").exists()
    calls = (home / "mux-calls").read_text()
    assert "-G demo-peer" in calls and "-O check demo-peer" in calls, calls
    (home / ".ssh/config").unlink()

    # On container (`hardware_providers` empty), dedicated hardware subcommands fail closed (no built-in fallback).
    km_res = subprocess.run(
        [*CMD, "hardware", "keymap", "status", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert km_res.returncode != 0, km_res
    assert "not enabled" in km_res.stderr.lower(), km_res

    comp_res = subprocess.run([*CMD, "completion", "zsh"], env=test_env, text=True, capture_output=True, check=True)
    assert comp_res.stdout.startswith("#compdef dotfiles")
    assert "'update:" in comp_res.stdout and "(update)" in comp_res.stdout, comp_res.stdout
    dyn_res = subprocess.run([*CMD, "__complete", "themes"], env=test_env, text=True, capture_output=True, check=True)
    assert "rose-pine:" in dyn_res.stdout
    vpn_dyn = subprocess.run([*CMD, "__complete", "vpns"], env=test_env, text=True, capture_output=True, check=True)
    assert "campus:" in vpn_dyn.stdout, vpn_dyn.stdout
    # `test_env` is initialized with `machine=container` (bundles = []), so compiled
    # `reconcile.json` honestly emits 0 upgrade targets instead of phantom tools.
    upg_dyn = subprocess.run(
        [*CMD, "__complete", "upgrade-targets"], env=test_env, text=True, capture_output=True, check=True
    )
    assert upg_dyn.stdout.strip() == "", f"container should emit 0 upgrade targets, got:\n{upg_dyn.stdout}"

    # Compiled `reconcile.json` fast-path completion parity (host-a vs container, zero `chezmoi` needed)
    for prof_name, is_host, expect_alma, expect_empty in (("host-a", True, True, False), ("container", False, False, True)):
        prof_xdg = home / f"xdg-{prof_name}"
        rec_file = prof_xdg / "dotfiles/reconcile.json"
        rec_file.parent.mkdir(parents=True, exist_ok=True)
        selector = {"host": prof_name, "profile": ""} if is_host else {"host": "", "profile": prof_name}
        rendered_rec = subprocess.run(
            [
                "chezmoi",
                "execute-template",
                "--source",
                str(ROOT),
                "--override-data",
                json.dumps({**fleet_data, **selector, "theme": "rose-pine"}),
            ],
            input=(ROOT / "private_dot_config/dotfiles/reconcile.json.tmpl").read_text(encoding="utf-8"),
            text=True,
            capture_output=True,
            check=True,
        ).stdout
        rec_file.write_text(rendered_rec, encoding="utf-8")
        fast_env = {**test_env, "XDG_CONFIG_HOME": str(prof_xdg), "PATH": "/usr/bin:/bin"}
        fast_res = subprocess.run(
            [*CMD, "__complete", "upgrade-targets"], env=fast_env, text=True, capture_output=True, check=True
        )
        if expect_empty:
            assert fast_res.stdout.strip() == "", f"container should emit 0 targets, got:\n{fast_res.stdout}"
        else:
            assert "@agents:" in fast_res.stdout and "@fonts:" in fast_res.stdout, fast_res.stdout
            assert "neovim:" in fast_res.stdout and "kitty:" in fast_res.stdout, fast_res.stdout
            assert "zsh-vi-mode:" in fast_res.stdout, fast_res.stdout
            for token in ("@mise:", "@pixi:", "@fetch:", "@sheldon:"):
                assert token in fast_res.stdout, fast_res.stdout
            if expect_alma:
                assert "alma-server:" in fast_res.stdout, fast_res.stdout

    # Never invent upgrade targets from locally installed tools when the catalog is unavailable.
    for raw in (
        "{}", '{"upgrade_catalog":{"schema_version":2,"targets":[],"groups":{}}}',
        '{"upgrade_catalog":{"schema_version":1,"targets":[{"id":"old","layer":"mise"}],"groups":{}}}',
        '{"upgrade_catalog":{"schema_version":1,"targets":[],"groups":{"bad":{"members":["unknown"]}}}}',
    ):
        rec_file.write_text(raw, encoding="utf-8")
        invalid = subprocess.run(
            [*CMD, "__complete", "upgrade-targets"], env={**test_env, "XDG_CONFIG_HOME": str(prof_xdg)},
            text=True, capture_output=True, check=True,
        )
        assert not invalid.stdout and not invalid.stderr, invalid

    # Zsh `_describe` colon escaping: colliding IDs (`mise:dup`, `pixi:dup`) MUST escape `:` in candidate value!
    col_xdg = home / "xdg-collision"
    col_rec = col_xdg / "dotfiles/reconcile.json"
    col_rec.parent.mkdir(parents=True, exist_ok=True)
    col_rec.write_text(
        json.dumps(
            {
                "upgrade_catalog": {
                    "schema_version": 1,
                    "targets": [
                        {"layer": "mise", "id": "dup", "backend_id": "dup", "policy": "latest", "kind": "cli", "description": "mise: tool"},
                        {"layer": "pixi", "id": "dup", "backend_id": "dup", "policy": "latest", "kind": "env", "description": "pixi: env"},
                    ],
                    "groups": {},
                }
            }
        ),
        encoding="utf-8",
    )
    col_res = subprocess.run(
        [*CMD, "__complete", "upgrade-targets"],
        env={**test_env, "XDG_CONFIG_HOME": str(col_xdg), "PATH": "/usr/bin:/bin"},
        text=True,
        capture_output=True,
        check=True,
    )
    assert "mise\\:dup:[mise] mise\\: tool" in col_res.stdout, col_res.stdout
    assert "pixi\\:dup:[pixi] pixi\\: env" in col_res.stdout, col_res.stdout

    # Offline Herdr federation CLI tests (`status`, `--probe`, `sync --dry-run`,
    # label->profile_id resolution for `enable`/`disable`/`remove`, and completion).
    herdr_home = home / "herdr-host-b"
    herdr_cfg = herdr_home / ".config/chezmoi/chezmoi.toml"
    herdr_cfg.parent.mkdir(parents=True, exist_ok=True)
    herdr_cfg.write_text('[data]\nhost = "host-b"\ntheme = "rose-pine"\n' + fixture_config, encoding="utf-8")
    herdr_stub_dir = herdr_home / "stubs"
    herdr_stub_dir.mkdir(parents=True, exist_ok=True)
    herdr_log = herdr_home / "herdr.log"
    herdr_cz = herdr_stub_dir / "chezmoi"
    herdr_cz.write_text(
        f'#!/bin/sh\nexec "{real_chezmoi}" --source "{ROOT}" --destination "{herdr_home}" '
        f'--config "{herdr_cfg}" --persistent-state "{herdr_home}/state.boltdb" "$@"\n',
        encoding="utf-8",
    )
    herdr_cz.chmod(0o755)
    stub_herdr = herdr_stub_dir / "herdr"
    stub_herdr.write_text(
        f'''#!/bin/sh
if [ "$1" = "machine" ] && [ "$2" = "list" ]; then
  printf '%s\\n' '[{{"id":"ssh:ws","label":"host-a","target":"host-a","session":"default","enabled":true,"selected":true}},{{"id":"ssh:ws-alt","label":"host-a-mesh-hub","target":"host-a-mesh-hub","session":"default","enabled":false,"selected":false}}]'
  exit 0
fi
if [ "$1" = "machine" ] && [ "$2" = "status" ]; then
  printf '%s\\n' '[{{"id":"ssh:ws","label":"host-a","target":"host-a","session":"default","enabled":true,"status":"ready","error":""}},{{"id":"ssh:ws-alt","label":"host-a-mesh-hub","target":"host-a-mesh-hub","session":"default","enabled":false,"status":"disabled","error":""}}]'
  exit 0
fi
printf '%s\\n' "$*" >> "{herdr_log}"
exit 0
''',
        encoding="utf-8",
    )
    stub_herdr.chmod(0o755)
    (herdr_home / ".local/bin").mkdir(parents=True, exist_ok=True)
    (herdr_home / ".local/bin/herdr").symlink_to(stub_herdr)
    (herdr_home / ".config/herdr").mkdir(parents=True, exist_ok=True)
    (herdr_home / ".config/herdr/plugins.json").write_text(
        json.dumps([
            {
                "plugin_id": "dotfiles.herdr-nav",
                "version": "0.2.0",
                "enabled": True,
                "panes": [{"id": "scrollback", "placement": "overlay"}],
            }
        ]),
        encoding="utf-8",
    )
    herdr_env = {
        **env,
        "HOME": str(herdr_home),
        "XDG_CONFIG_HOME": str(herdr_home / ".config"),
        "XDG_STATE_HOME": str(herdr_home / ".local/state"),
        "XDG_DATA_HOME": str(herdr_home / ".local/share"),
        "PATH": f"{herdr_stub_dir}{os.pathsep}{env['PATH']}",
    }

    for dest, template in (("context", "context"), ("fleet", "private_fleet")):
        path = herdr_home / f".config/dotfiles/{dest}.json"
        path.parent.mkdir(exist_ok=True)
        path.write_bytes(subprocess.check_output(
            [herdr_cz, "execute-template", "--file", ROOT / f"private_dot_config/dotfiles/{template}.json.tmpl"], env=herdr_env,
        ))
        path.chmod(0o600)
    hs_res = subprocess.run([*CMD, "network", "herdr", "status", "--json"], env=herdr_env, text=True, capture_output=True, check=True)
    hs_rep = json.loads(hs_res.stdout)
    assert hs_rep["machine"] == "host-b" and hs_rep["probed"] is False, hs_rep
    assert hs_rep["declared"] == ["host-a", "mesh-hub"], hs_rep
    assert [e["name"] for e in hs_rep["entries"]] == ["host-a", "mesh-hub", "host-a-mesh-hub"], hs_rep
    assert hs_rep["entries"][0]["saved"] is True and hs_rep["entries"][0]["enabled"] is True
    assert hs_rep["entries"][1]["saved"] is False and hs_rep["entries"][1]["declared"] is True
    assert hs_rep["entries"][2]["saved"] is True and hs_rep["entries"][2]["declared"] is False
    assert hs_rep["health"]["local_bin_symlink_ok"] is True and hs_rep["health"]["plugin_scrollback_overlay"] is True

    # Hidden top-level compat `dotfiles herdr status --json` matches `network herdr`.
    hs_compat = subprocess.run([*CMD, "herdr", "status", "--json"], env=herdr_env, text=True, capture_output=True, check=True)
    assert json.loads(hs_compat.stdout) == hs_rep

    hp_res = subprocess.run([*CMD, "network", "herdr", "status", "-p", "--json"], env=herdr_env, text=True, capture_output=True, check=True)
    hp_rep = json.loads(hp_res.stdout)
    assert hp_rep["probed"] is True and hp_rep["entries"][0]["probe_status"] == "ready", hp_rep

    hsync_dry = subprocess.run([*CMD, "network", "herdr", "sync", "--dry-run"], env=herdr_env, text=True, capture_output=True, check=True)
    assert "mesh-hub" in hsync_dry.stdout and "herdr machine add mesh-hub --label mesh-hub" in hsync_dry.stdout, hsync_dry.stdout

    herdr_log.write_text("", encoding="utf-8")
    subprocess.run([*CMD, "network", "herdr", "enable", "host-a-mesh-hub"], env=herdr_env, text=True, capture_output=True, check=True)
    subprocess.run([*CMD, "network", "herdr", "disable", "host-a"], env=herdr_env, text=True, capture_output=True, check=True)
    rm_no_yes = subprocess.run(
        [*CMD, "network", "herdr", "remove", "host-a"],
        env=herdr_env,
        stdin=subprocess.DEVNULL,
        text=True,
        capture_output=True,
        check=False,
    )
    assert rm_no_yes.returncode != 0 and "--yes" in rm_no_yes.stderr, rm_no_yes
    subprocess.run([*CMD, "network", "herdr", "remove", "host-a", "-y"], env=herdr_env, text=True, capture_output=True, check=True)
    assert herdr_log.read_text(encoding="utf-8").splitlines() == [
        "machine enable ssh:ws-alt",
        "machine disable ssh:ws",
        "machine remove ssh:ws",
    ], herdr_log.read_text(encoding="utf-8")

    hcomp = subprocess.run([*CMD, "__complete", "herdr-machines"], env=herdr_env, text=True, capture_output=True, check=True)
    assert "host-a:" in hcomp.stdout and "mesh-hub:" in hcomp.stdout, hcomp.stdout
    vpn_stub_dir = home / "vpn-stubs"
    vpn_stub_dir.mkdir()
    (vpn_stub_dir / "nmcli").write_text("#!/bin/sh\nexit 1\n")
    (vpn_stub_dir / "nmcli").chmod(0o755)
    (vpn_stub_dir / "systemctl").write_text("#!/bin/sh\necho inactive\nexit 3\n")
    (vpn_stub_dir / "systemctl").chmod(0o755)
    vpn_env = {**test_env, "PATH": f"{vpn_stub_dir}{os.pathsep}{test_env['PATH']}"}
    vpn_status = [*CMD, "network", "vpn", "status"]
    vpn_rep = json.loads(subprocess.check_output([*vpn_status, "--json"], env=vpn_env))
    assert vpn_rep["entries"] == [], vpn_rep
    assert subprocess.check_output(vpn_status, env=vpn_env, text=True).strip() == "No VPN profiles configured."

    campus_config = home / "campus-config"
    (campus_config / "dotfiles").mkdir(parents=True)
    campus_context = {
        **json.loads(original_context),
        "host": "demo",
        "profile": "",
        "hosts": {"demo": {"trust": "shared", "bundles": ["crypto"]}},
    }
    campus_context["generation"] = canonical_generation(campus_context)
    campus_fleet = {
        "host": "demo", "profile": "", "schema_version": 2, "generation": campus_context["generation"],
        "wireguard": {}, "profiles": campus_context["profiles"],
        "hosts": {"demo": {"trust": "shared", "bundles": ["crypto"]}},
        "vpns": {"campus": {"clients": ["demo"], "name": "Campus", "campus_ssh_host": "demo", "provider": "ivanti-nc", "portal": "https://vpn.example.edu"}},
    }
    campus_ctx_file = campus_config / "dotfiles/context.json"
    campus_ctx_file.write_text(json.dumps(campus_context))
    campus_ctx_file.chmod(0o644)
    campus_file = campus_config / "dotfiles/fleet.json"
    campus_file.write_text(json.dumps(campus_fleet))
    campus_file.chmod(0o600)
    campus_env = {**vpn_env, "XDG_CONFIG_HOME": str(campus_config)}
    vpn_rep = json.loads(subprocess.check_output([*vpn_status, "--json"], env=campus_env))
    assert vpn_rep["entries"][0]["id"] == "campus" and vpn_rep["entries"][0]["state"] == "off", vpn_rep

    (vpn_stub_dir / "rbw").write_text('#!/bin/sh\ntouch "$HOME/rbw-called"\n')
    (vpn_stub_dir / "rbw").chmod(0o755)
    denied = subprocess.run([*CMD, "network", "vpn", "remember", "campus", "--rbw", "item"],
                            env=campus_env, capture_output=True, text=True)
    assert denied.returncode and "personal trust" in denied.stderr and not (home / "rbw-called").exists(), denied

    # `dotfiles sync --dry-run --no-externals` succeeds cleanly without prompting.
    sync_help = subprocess.run([*CMD, "sync", "--help"], env=test_env, text=True, capture_output=True, check=True)
    assert (
        "--update" in sync_help.stdout
        and "--no-sudo" in sync_help.stdout
        and "--no-initramfs" in sync_help.stdout
    ), sync_help.stdout
    update_help = subprocess.run([*CMD, "update", "--help"], env=test_env, text=True, capture_output=True, check=True)
    update_opts = update_help.stdout.split("Options:", 1)[1]
    for flag in ("--dry-run", "--no-externals", "--no-sudo", "--no-initramfs"):
        assert flag in update_opts, update_help.stdout
    assert "--update" not in update_opts, update_help.stdout
    bad_update = subprocess.run([*CMD, "update", "--update"], env=test_env, text=True, capture_output=True, check=False)
    assert bad_update.returncode == 2, bad_update

    (home / ".local/share/chezmoi/.chezmoidata/fleet.toml").unlink()
    fleet_file.write_text(original_fleet)
    context_file.write_text(original_context)
    context_file.chmod(0o644)
    sync_dry = subprocess.run(
        [*CMD, "sync", "--dry-run", "--no-externals"],
        env=test_env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert sync_dry.returncode == 0, sync_dry.stderr

    # Preview the changed source even when the deployed manifest selects no network services.
    template = home / ".local/share/chezmoi/private_dot_config/dotfiles/reconcile.json.tmpl"
    original_template = template.read_text()
    template.write_text(json.dumps({
        "schema_version": 3, "target": "{{ .profile }}", "kind": "profile", "bundles": ["core"], "vpns": ["campus"], "wg": True,
        "digests": {"vpn_unit": "new", "vpns_config": "new", "wg_unit": "new"},
    }))
    topo = home / ".config/dotfiles/wireguard/topology.toml"
    topo.parent.mkdir(parents=True, exist_ok=True)
    topo.write_text('hub = "hub"\n')
    rec_state_path.write_text(json.dumps({"schema_version": 1, "domains": {"user-services": {"state": {
        "vpns": ["campus"], "wg": True,
        "digests": {"vpn-unit": "old", "vpns-config": "old", "wg-unit": "old", "wg-topology": "old"},
    }}}}))
    systemctl = wrapper_dir / "systemctl"
    systemctl.write_text('#!/bin/sh\ncase "$2" in show-environment|list-units|is-active) exit 0;; *) exit 1;; esac\n')
    systemctl.chmod(0o755)
    preview = subprocess.check_output([*CMD, "sync", "--dry-run", "--no-externals"],
                                      env={**test_env, "TMPDIR": str(home)}, text=True)
    assert "restart vpn@campus.service" in preview and "restart wg.service" in preview, preview
    assert not list(home.glob("dotfiles-preview-*.json"))
    template.write_text(original_template)
    rec_state_path.write_text(orig_rec_state)
    systemctl.unlink()
    topo.unlink()
    topo.parent.rmdir()

    # Offline parity check: `dotfiles update` delegates identically to `dotfiles sync --update`.
    update_stub_dir = home / "update-stubs"
    update_stub_dir.mkdir()
    chezmoi_log = home / "update-chezmoi.log"
    stub_chezmoi = update_stub_dir / "chezmoi"
    stub_chezmoi.write_text(
        f'#!/bin/sh\n'
        'if [ "$1" = "--config" ]; then shift 2; fi\n'
        f'if [ "$1" = "data" ]; then\n'
        f'  exec "{chezmoi_shim}" "$@"\n'
        f'fi\n'
        f'if [ "$1" = "source-path" ]; then\n'
        f'  printf "%s\\n" "{home}"\n'
        f'  exit 0\n'
        f'fi\n'
        f'printf "%s\\n" "$*" >> "{chezmoi_log}"\n'
        f'exit 0\n',
        encoding="utf-8",
    )
    stub_chezmoi.chmod(0o755)
    update_stub_env = {**test_env, "PATH": f"{update_stub_dir}{os.pathsep}{test_env['PATH']}"}
    update_dry = subprocess.run(
        [*CMD, "update", "--dry-run", "--no-externals"],
        env=update_stub_env,
        text=True,
        capture_output=True,
        check=True,
    )
    sync_update_dry = subprocess.run(
        [*CMD, "sync", "--update", "--dry-run", "--no-externals"],
        env=update_stub_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert "sync --update (dry-run)" in update_dry.stdout, update_dry.stdout
    assert update_dry.stdout == sync_update_dry.stdout, (update_dry.stdout, sync_update_dry.stdout)
    assert chezmoi_log.read_text(encoding="utf-8").splitlines() == [
        "--no-tty init --promptDefaults", "apply --dry-run --verbose --exclude externals",
    ] * 2, chezmoi_log.read_text(encoding="utf-8")

    # Live `dotfiles sync --no-sudo --no-initramfs --no-externals`:
    # - Single-owner pre-apply key fetch on a vault host (`host-a`) delegates to
    #   `dotfiles-reconcile --trigger sync --domain secrets` BEFORE `chezmoi apply`, then runs
    #   single-pass `chezmoi apply`, `chezmoi verify`, and post-apply `dotfiles-reconcile --trigger sync`.
    # - Unlocked vault -> pre-apply creates `key.txt`, post-apply runs with `DOTFILES_SYNC_KEYLESS` unset.
    # - Locked vault -> pre-apply leaves `key.txt` absent, post-apply runs with `DOTFILES_SYNC_KEYLESS=1`.
    # - Incomplete engine -> abort before apply.
    # - Cross-process Writer Gate contention on `/tmp/dotfiles-<uid>/upgrade.lock` fails fast (exit 1)
    #   with zero `chezmoi apply` or `dotfiles-reconcile` invocations.
    sync_env_home = home / "sync-age-home"
    sync_env_stubs = sync_env_home / "stubs"
    sync_env_stubs.mkdir(parents=True)
    sync_log = sync_env_home / "sync-trace.log"
    sync_key = sync_env_home / ".config/chezmoi/key.txt"
    sync_cfg = sync_env_home / ".config/chezmoi/chezmoi.toml"
    sync_cfg.parent.mkdir(parents=True, exist_ok=True)
    sync_cfg.write_text('[data]\nhost = "host-a"\ntheme = "rose-pine"\n' + fixture_config, encoding="utf-8")

    with sync_cfg.open("a") as stream:
        stream.write('\n[data.secrets]\nageRecipient = "age1synthetic"\n')
    sync_cfg.chmod(0o600)
    sync_cz = sync_env_stubs / "chezmoi"
    sync_cz_script = (
        f'#!/bin/sh\n'
        'if [ "$1" = "--config" ]; then shift 2; fi\n'
        'if [ "$1" = "--no-tty" ]; then exit 0; fi\n'
        f'if [ "$1" = "data" ] || [ "$1" = "execute-template" ]; then\n'
        f'  exec "{real_chezmoi}" --source "{ROOT}" --destination "{sync_env_home}" --config "{sync_cfg}" --persistent-state "{sync_env_home}/state.boltdb" "$@"\n'
        f'fi\n'
        f'if [ "$1" = "source-path" ]; then printf "%s\\n" "{ROOT}"; exit 0; fi\n'
        f'key_present=0\n'
        f'if [ -s "{sync_key}" ]; then key_present=1; fi\n'
        f'printf "chezmoi:%s:skip_sys=%s:skip_init=%s:key=%s\\n" "$*" "${{DOTFILES_SKIP_SYSTEM:-}}" "${{DOTFILES_SKIP_INITRAMFS:-}}" "$key_present" >> "{sync_log}"\n'
        f'exit 0\n'
    )
    sync_cz.write_text(sync_cz_script, encoding="utf-8")
    sync_cz.chmod(0o755)
    sync_engine = stage_test_engine(home / "sync-engine", Path(RUST_APP))
    sync_cmd = [sync_engine, "sync", "--no-sudo", "--no-initramfs", "--no-externals"]
    fake_sync_rec = sync_engine.parent / "libexec/dotfiles/dotfiles-reconcile"
    fake_sync_rec_script = (
        f'#!/bin/sh\n'
        f'[ "$DOTFILES_ENGINE_BIN" = {shlex.quote(str(sync_engine.resolve()))} ] || exit 42\n'
        f'if [ "$1" = "--trigger" ] && [ "$2" = "sync" ] && [ "$3" = "--domain" ] && [ "$4" = "secrets" ] && [ "$5" = "--config" ] && [ -f "$6" ]; then\n'
        f'  printf "reconcile:--trigger sync --domain secrets --config <tmp>:keyless=%s\\n" "${{DOTFILES_SYNC_KEYLESS:-}}" >> "{sync_log}"\n'
        f'  if [ "${{TEST_VAULT_UNLOCKED:-0}}" = "1" ]; then\n'
        f'    mkdir -p "{sync_key.parent}"\n'
        f'    umask 077\n'
        f'    printf "AGE-SECRET-KEY-1TESTPREAPPLY\\n" > "{sync_key}"\n'
        f'  fi\n'
        f'else\n'
        f'  printf "reconcile:%s:keyless=%s\\n" "$*" "${{DOTFILES_SYNC_KEYLESS:-}}" >> "{sync_log}"\n'
        f'fi\n'
        f'exit 0\n'
    )
    fake_sync_rec.write_text(fake_sync_rec_script, encoding="utf-8")
    fake_sync_rec.chmod(0o755)
    sync_age_env = {
        **env,
        "HOME": str(sync_env_home),
        "XDG_CONFIG_HOME": str(sync_env_home / ".config"),
        "XDG_STATE_HOME": str(sync_env_home / ".local/state"),
        "XDG_DATA_HOME": str(sync_env_home / ".local/share"),
        "PATH": f"{sync_env_stubs}{os.pathsep}{env['PATH']}",
    }

    # 1) Unlocked vault: pre-apply `dotfiles-reconcile --trigger sync --domain secrets --config <tmp>`
    #    runs with DOTFILES_SYNC_KEYLESS=1 and installs key.txt (0600) BEFORE chezmoi apply, then
    #    single-pass apply + verify + post-apply runs with DOTFILES_SYNC_KEYLESS unset.
    sync_age_res = subprocess.run(
        sync_cmd,
        env={**sync_age_env, "TEST_VAULT_UNLOCKED": "1", "DOTFILES_SYNC_KEYLESS": "1"},
        text=True,
        capture_output=True,
        check=True,
    )
    assert sync_age_res.returncode == 0, sync_age_res.stderr
    assert sync_key.is_file() and not sync_key.is_symlink(), sync_key
    assert (sync_key.stat().st_mode & 0o777) == 0o600, oct(sync_key.stat().st_mode)
    assert sync_key.read_text(encoding="utf-8") == "AGE-SECRET-KEY-1TESTPREAPPLY\n"
    assert not list((sync_env_home / ".local/state/dotfiles").glob(".pre-apply-secrets.*")), (
        "pre-apply temp config must be removed after invocation"
    )
    trace_lines = sync_log.read_text(encoding="utf-8").splitlines()
    assert trace_lines == [
        "reconcile:--trigger sync --domain secrets --config <tmp>:keyless=1",
        "chezmoi:apply --exclude externals:skip_sys=1:skip_init=1:key=1",
        "chezmoi:verify --exclude externals:skip_sys=:skip_init=:key=1",
        "reconcile:--trigger sync --no-sudo --no-initramfs --no-externals:keyless=",
    ], trace_lines

    # 1b) Key already present: skips pre-apply `--domain secrets` completely.
    sync_log.write_text("", encoding="utf-8")
    subprocess.run(
        sync_cmd,
        env=sync_age_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert sync_log.read_text(encoding="utf-8").splitlines() == [
        "chezmoi:apply --exclude externals:skip_sys=1:skip_init=1:key=1",
        "chezmoi:verify --exclude externals:skip_sys=:skip_init=:key=1",
        "reconcile:--trigger sync --no-sudo --no-initramfs --no-externals:keyless=",
    ]

    # A manually placed checkout gets recorded. Neither a dirty tree nor a failed
    # pull may re-init from stale data, prompt, or claim convergence.
    checkout = sync_env_home / ".local/share/dotfiles-private"
    (checkout / ".git").mkdir(parents=True)
    git_stub = sync_env_stubs / "git"
    git_stub.write_text(
        '#!/bin/sh\ncase "$2" in */dotfiles-private) ;; *) exit 1;; esac\n'
        'case "$3" in status) [ "$MODE" != dirty ] || echo dirty;;\n'
        f'pull) echo "pull:$4:$GIT_TERMINAL_PROMPT" >> "{sync_log}"; [ "$MODE" = clean ];; esac\n')
    git_stub.chmod(0o755)
    sync_cz.write_text(sync_cz_script.replace('then exit 0;', f'then echo init >> "{sync_log}"; exit 0;'))
    fake_sync_rec.write_text(fake_sync_rec_script.replace('else\n', f'else\n  echo offline:$DOTFILES_OVERLAY_OFFLINE >> "{sync_log}"\n'))
    for mode in ("clean", "dirty", "failed"):
        sync_log.write_text("")
        result = subprocess.run([*sync_cmd, "--update"], env={**sync_age_env, "MODE": mode}, check=True, capture_output=True, text=True)
        trace = sync_log.read_text()
        assert trace.startswith("chezmoi:update --apply=false --init=false"), trace
        assert ("pull:--ff-only:0" in trace) == (mode != "dirty"), trace
        if mode == "clean":
            assert trace.index("pull:") < trace.index("\ninit\n") < trace.index("chezmoi:apply"), trace
            assert trace.count("chezmoi:verify") == 2, trace
        else:
            assert "\ninit\n" not in trace and "offline:1" in trace, trace
            assert "Pending" in result.stdout and "converged" not in result.stdout + result.stderr
    marker = sync_env_home / ".local/state/dotfiles/overlay/state.json"
    assert json.loads(marker.read_text())["attached"]
    marker.unlink()
    checkout.rename(sync_env_home / "aside")
    git_stub.unlink()
    sync_cz.write_text(sync_cz_script)
    fake_sync_rec.write_text(fake_sync_rec_script)

    # 2) Locked vault: pre-apply leaves key.txt absent; single pass fail-open forwards DOTFILES_SYNC_KEYLESS=1.
    sync_key.unlink()
    sync_log.write_text("", encoding="utf-8")
    sync_locked_res = subprocess.run(
        sync_cmd,
        env={**sync_age_env, "TEST_VAULT_UNLOCKED": "0"},
        text=True,
        capture_output=True,
        check=True,
    )
    assert sync_locked_res.returncode == 0, sync_locked_res.stderr
    assert not sync_key.exists(), "locked vault must not create key.txt"
    locked_trace = sync_log.read_text(encoding="utf-8").splitlines()
    assert locked_trace == [
        "reconcile:--trigger sync --domain secrets --config <tmp>:keyless=1",
        "chezmoi:apply --exclude externals:skip_sys=1:skip_init=1:key=0",
        "chezmoi:verify --exclude externals:skip_sys=:skip_init=:key=0",
        "reconcile:--trigger sync --no-sudo --no-initramfs --no-externals:keyless=1",
    ], locked_trace

    # 3) Missing packaged helper: neither PATH nor a stale home install can rescue sync.
    stale = sync_env_home / ".local/libexec/dotfiles/dotfiles-reconcile"
    stale.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(fake_sync_rec, stale)
    shutil.copy2(fake_sync_rec, sync_env_stubs / fake_sync_rec.name)
    fake_sync_rec.unlink()
    sync_log.write_text("", encoding="utf-8")
    broken = subprocess.run(sync_cmd, env=sync_age_env, text=True, capture_output=True, check=False)
    assert broken.returncode != 0 and "runtime" in broken.stderr, broken
    assert not sync_key.exists() and not sync_log.read_text()

    # 3b) Real Python reconcile boundary: stale deployed reconcile.json + loose 0775 parent + failed apply.
    real_data = json.loads(
        subprocess.check_output(
            [
                real_chezmoi,
                "--source",
                str(ROOT),
                "--destination",
                str(sync_env_home),
                "--config",
                str(sync_cfg),
                "--persistent-state",
                str(sync_env_home / "state.boltdb"),
                "data",
                "--format",
                "json",
            ],
            text=True,
            env=sync_age_env,
        )
    )
    expected_recipient = real_data["secrets"]["ageRecipient"]
    shutil.copy2(ROOT / "app/runtime/dotfiles-reconcile", fake_sync_rec)
    fake_sync_rec.chmod(0o755)
    # Plant a stale deployed reconcile.json pointing at an old rotated recipient.
    deployed_rec_cfg = sync_env_home / ".config/dotfiles/reconcile.json"
    deployed_rec_cfg.parent.mkdir(parents=True, exist_ok=True)
    deployed_rec_cfg.write_text(
        json.dumps({
            "schema_version": 3,
            "target": "host-a",
            "kind": "host",
            "host": "host-a",
            "trust": "personal",
            "bundles": ["core", "crypto", "keyring"],
            "secrets": {
                "ageRecipient": "age1staleoldrecipient00000000000000000000000000000000000000",
                "ageIdentity": ".config/chezmoi/key.txt",
                "bitwardenItem": "stale-item",
            },
        }),
        encoding="utf-8",
    )
    (sync_env_stubs / "rbw").write_text(
        '#!/bin/sh\nif [ "$1" = "unlocked" ]; then exit 0; fi\nif [ "$1" = "get" ]; then printf "AGE-SECRET-KEY-1REALBOUNDARY\\n"; exit 0; fi\nexit 1\n',
        encoding="utf-8",
    )
    (sync_env_stubs / "rbw").chmod(0o755)
    (sync_env_stubs / "age-keygen").write_text(
        f'#!/bin/sh\nprintf "{expected_recipient}\\n"\nexit 0\n',
        encoding="utf-8",
    )
    (sync_env_stubs / "age-keygen").chmod(0o755)
    # Loose pre-existing parent directory must be tightened to 0700; failed apply must NOT leave ledger Ready.
    sync_key.parent.mkdir(parents=True, exist_ok=True)
    sync_key.parent.chmod(0o775)
    fail_cz = sync_env_stubs / "chezmoi"
    fail_cz.write_text(
        f'#!/bin/sh\n'
        f'if [ "$1" = "data" ]; then\n'
        f'  exec "{real_chezmoi}" --source "{ROOT}" --destination "{sync_env_home}" --config "{sync_cfg}" --persistent-state "{sync_env_home}/state.boltdb" "$@"\n'
        f'fi\n'
        f'if [ "$1" = "source-path" ]; then printf "%s\\n" "{ROOT}"; exit 0; fi\n'
        f'if [ "$1" = "apply" ]; then exit 1; fi\n'
        f'exit 0\n',
        encoding="utf-8",
    )
    fail_cz.chmod(0o755)
    failed_apply_res = subprocess.run(
        sync_cmd,
        env=sync_age_env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert failed_apply_res.returncode != 0, "failed chezmoi apply must fail sync"
    assert sync_key.is_file() and (sync_key.stat().st_mode & 0o777) == 0o600
    assert (sync_key.parent.stat().st_mode & 0o777) == 0o700, oct(sync_key.parent.stat().st_mode)
    sync_ledger = json.loads((sync_env_home / ".local/state/dotfiles/reconcile-state.json").read_text(encoding="utf-8"))
    assert sync_ledger["domains"]["secrets"]["status"] == "deferred", sync_ledger
    assert sync_ledger["domains"]["secrets"]["reason"] == "key_installed_apply_pending", sync_ledger

    sync_cz.write_text(sync_cz_script, encoding="utf-8")
    sync_cz.chmod(0o755)
    fake_sync_rec.write_text(fake_sync_rec_script, encoding="utf-8")
    fake_sync_rec.chmod(0o755)

    # 4) Cross-process Writer Gate contention: holding /tmp/dotfiles-<uid>/upgrade.lock
    #    makes live `dotfiles sync` fail fast (exit 1) with ZERO apply/reconcile calls,
    #    while `dotfiles sync --dry-run` remains unblocked.
    lock_holder_script = (
        "import fcntl, os, sys\n"
        "from pathlib import Path\n"
        "root = Path(f'/tmp/dotfiles-{os.getuid()}')\n"
        "root.mkdir(mode=0o700, exist_ok=True)\n"
        "os.chmod(root, 0o700)\n"
        "fd = os.open(root / 'upgrade.lock', os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)\n"
        "with os.fdopen(fd, 'r+') as fh:\n"
        "    fcntl.lockf(fh, fcntl.LOCK_EX)\n"
        "    print('LOCKED', flush=True)\n"
        "    sys.stdin.read()\n"
        "    fcntl.lockf(fh, fcntl.LOCK_UN)\n"
    )
    lock_proc = subprocess.Popen(
        [sys.executable, "-c", lock_holder_script],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        ready_line = lock_proc.stdout.readline() if lock_proc.stdout else ""
        assert ready_line.strip() == "LOCKED", f"lock helper failed: {ready_line!r}"
        sync_log.write_text("", encoding="utf-8")
        contended_res = subprocess.run(
            sync_cmd,
            env=sync_age_env,
            text=True,
            capture_output=True,
            timeout=15,
            check=False,
        )
        assert contended_res.returncode == 1, contended_res
        assert "already running" in (contended_res.stdout + contended_res.stderr).lower(), contended_res
        assert sync_log.read_text(encoding="utf-8") == "", (
            f"contended sync must not invoke chezmoi apply or reconcile: {sync_log.read_text(encoding='utf-8')!r}"
        )
        dry_while_locked = subprocess.run(
            [sync_engine, "sync", "--dry-run", "--no-externals"],
            env=sync_age_env,
            text=True,
            capture_output=True,
            timeout=15,
            check=False,
        )
        assert dry_while_locked.returncode == 0, dry_while_locked
    finally:
        if lock_proc.stdin:
            lock_proc.stdin.close()
        lock_proc.wait(timeout=5)

    # Honest post-sync summary: never prints `converged` when reconcile-state.json has a
    # deferred domain or upgrade-pending.json exists, and never clears upgrade-pending.json.
    sync_state_dir = sync_env_home / ".local/state/dotfiles"
    sync_state_dir.mkdir(parents=True, exist_ok=True)
    sync_rec_state = sync_state_dir / "reconcile-state.json"
    sync_rec_state.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "domains": {
                    "secrets": {
                        "status": "deferred",
                        "summary": "Bitwarden vault locked",
                        "reason": "vault_locked",
                        "retry_hint": "Run `rbw unlock && dotfiles sync`",
                        "issues": [],
                    },
                    "toolchain": {
                        "status": "ok",
                        "summary": "up to date",
                        "issues": [],
                    },
                },
            }
        ),
        encoding="utf-8",
    )
    sync_pend_res = subprocess.run(
        sync_cmd,
        env=sync_age_env,
        text=True,
        capture_output=True,
        check=True,
    )
    combined_pend = sync_pend_res.stdout + sync_pend_res.stderr
    assert "converged" not in combined_pend.lower(), combined_pend
    assert "Secrets" in combined_pend and "rbw unlock" in combined_pend, combined_pend
    assert "reconcil" not in combined_pend.lower(), combined_pend

    sync_rec_state.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "domains": {
                    "toolchain": {"status": "ok", "summary": "up to date", "issues": []},
                },
            }
        ),
        encoding="utf-8",
    )
    sync_upg_marker = sync_state_dir / "upgrade-pending.json"
    sync_upg_marker.write_text(json.dumps({"schema_version": 1, "layers": ["mise"]}), encoding="utf-8")
    sync_upg_res = subprocess.run(
        sync_cmd,
        env=sync_age_env,
        text=True,
        capture_output=True,
        check=True,
    )
    combined_upg = sync_upg_res.stdout + sync_upg_res.stderr
    assert "converged" not in combined_upg.lower(), combined_upg
    assert "upgrade --recover" in combined_upg, combined_upg
    assert sync_upg_marker.is_file(), "dotfiles sync must never consume upgrade-pending.json"
    sync_upg_marker.unlink()

    # WireGuard CLI tests: wg init (canonical path even under non-default XDG_DATA_HOME),
    # loose private.key detection in doctor, NM kernel wg0 on/off lifecycle for initiator & responder.
    wg_stub_dir = home / "wg-stubs"
    wg_stub_dir.mkdir()
    nm_sys_net = home / "mock-sys-net"
    nm_sys_net.mkdir()
    nm_up_argv = home / "nm-up-argv.txt"
    nm_up_secret = home / "nm-up-secret.txt"
    gdbus_log = home / "gdbus-calls.txt"
    stub_sb = wg_stub_dir / "sing-box"
    stub_sb.write_text(
        '#!/bin/sh\n'
        'if [ "$1" = "version" ]; then\n'
        '  printf "sing-box version 1.14.3\\n\\nTags: with_gvisor,with_wireguard\\n"\n'
        '  exit 0\n'
        'fi\nexit 0\n'
    )
    stub_sb.chmod(0o755)
    sc_state = home / "wg-stub-active"
    stub_sc = wg_stub_dir / "systemctl"
    stub_sc.write_text(
        f'#!/bin/sh\n'
        f'case "$2" in\n'
        f'  list-units) if [ -f "{sc_state}" ]; then echo "wg.service loaded active running WG"; fi; exit 0 ;;\n'
        f'  enable) touch "{sc_state}"; exit 0 ;;\n'
        f'  disable) rm -f "{sc_state}"; exit 0 ;;\n'
        f'  stop) exit 0 ;;\n'
        f'  restart|try-restart) [ -f "{sc_state}" ] && exit 0; exit 0 ;;\n'
        f'  is-active) if [ -f "{sc_state}" ]; then echo active; exit 0; else echo inactive; exit 3; fi ;;\n'
        f'  is-enabled)\n'
        f'    if [ -n "$WG_TEST_ENABLE_ERROR" ]; then exit 124; fi\n'
        f'    if [ -f "{sc_state}" ]; then echo enabled; exit 0; else echo disabled; exit 1; fi ;;\n'
        f'  *) exit 0 ;;\n'
        f'esac\n'
    )
    stub_sc.chmod(0o755)
    nm_conn_created = home / "nm-conn-exists"
    nm_conn_name_file = home / "nm-conn-name"
    nm_conn_type_file = home / "nm-conn-type"
    nm_conn_iface_file = home / "nm-conn-iface"
    stub_gdbus = wg_stub_dir / "gdbus"
    stub_gdbus.write_text(
        f'#!/bin/sh\n'
        f'printf "%s\\n" "$*" >> "{gdbus_log}"\n'
        f'case "$*" in\n'
        f'  *GetConnectionByUuid*)\n'
        f'    echo "(\x27/org/freedesktop/NetworkManager/Settings/42\x27,)"\n'
        f'    ;;\n'
        f'  *AddConnection*|*Settings.Connection.Update*)\n'
        f'    touch "{nm_conn_created}"\n'
        f'    case "$*" in\n'
        f'      *"\x27id\x27: <\x27Test Mesh\x27>"*) printf "Test Mesh\\n" > "{nm_conn_name_file}" ;;\n'
        f'      *"\x27id\x27: <\x27wg0\x27>"*) printf "wg0\\n" > "{nm_conn_name_file}" ;;\n'
        f'    esac\n'
        f'    echo wireguard > "{nm_conn_type_file}"\n'
        f'    echo wg0 > "{nm_conn_iface_file}"\n'
        f'    echo "(\x27/org/freedesktop/NetworkManager/Settings/42\x27,)"\n'
        f'    ;;\n'
        f'esac\n'
        f'exit 0\n'
    )
    stub_gdbus.chmod(0o755)
    stub_nmcli = wg_stub_dir / "nmcli"
    stub_nmcli.write_text(
        f'#!/bin/sh\n'
        f'case "$*" in\n'
        f'  *"connection show id "*)\n'
        f'    req_id=""\n'
        f'    for a in "$@"; do req_id="$a"; done\n'
        f'    cur_id=$(cat "{nm_conn_name_file}" 2>/dev/null || true)\n'
        f'    if [ -f "{nm_conn_created}" ] && [ "$req_id" = "$cur_id" ]; then\n'
        f'      ctype=$(cat "{nm_conn_type_file}" 2>/dev/null || echo wireguard)\n'
        f'      ciface=$(cat "{nm_conn_iface_file}" 2>/dev/null || echo wg0)\n'
        f'      printf "connection.uuid:11111111-2222-3333-4444-555555555555\\nconnection.id:%s\\nconnection.type:%s\\nconnection.interface-name:%s\\nconnection.permissions:user:%s\\nipv4.addresses:100.64.0.3/24\\n" "$cur_id" "$ctype" "$ciface" "${{USER:-testuser}}"\n'
        f'      exit 0\n'
        f'    else\n'
        f'      exit 10\n'
        f'    fi\n'
        f'    ;;\n'
        f'  "connection delete uuid 11111111-2222-3333-4444-555555555555")\n'
        f'    rm "{nm_conn_created}"; exit $? ;;\n'
        f'  "-t -f UUID,TYPE connection show")\n'
        f'    if [ -f "{nm_conn_created}" ]; then echo 11111111-2222-3333-4444-555555555555:wireguard; fi; exit 0 ;;\n'
        f'  *"connection up uuid 11111111-2222-3333-4444-555555555555"*)\n'
        f'    printf "%s\\n" "$@" > "{nm_up_argv}"\n'
        f'    last=""\n'
        f'    for a in "$@"; do last="$a"; done\n'
        f'    cat "$last" > "{nm_up_secret}"\n'
        f'    mkdir -p "{nm_sys_net}/wg0"\n'
        f'    echo 0x91 > "{nm_sys_net}/wg0/flags"\n'
        f'    exit 0\n'
        f'    ;;\n'
        f'  *"connection down uuid 11111111-2222-3333-4444-555555555555"*)\n'
        f'    rm -rf "{nm_sys_net}/wg0"\n'
        f'    exit 0\n'
        f'    ;;\n'
        f'esac\n'
        f'exit 1\n'
    )
    stub_nmcli.chmod(0o755)
    def deploy_wg_host(host_name: str) -> None:
        ctx_obj = json.loads(context_with_fleet_bundles)
        ctx_obj["host"] = host_name
        ctx_obj["profile"] = ""
        # Mirror context.json.tmpl: strip fleet-only relationships from context.json.
        ctx_host = {
            k: v
            for k, v in fleet_data["hosts"][host_name].items()
            if k in (
                "profile", "trust", "description", "bundles", "extra_bundles",
                "exclude_bundles", "manageSystem", "almaAlwaysOn", "herdrServer", "pixi", "docs",
                "extra_packages", "exclude_packages", "extra_mise", "exclude_mise",
                "extra_downloads", "exclude_downloads",
            )
        }
        ctx_obj["hosts"] = {host_name: ctx_host}
        ctx_obj["generation"] = canonical_generation(ctx_obj)
        fl_obj = {
            **merged_fleet,
            "host": host_name,
            "profile": "",
            "profiles": ctx_obj["profiles"],
            "generation": ctx_obj["generation"],
        }
        fleet_file.write_text(json.dumps(fl_obj))
        fleet_file.chmod(0o600)
        context_file.write_text(json.dumps(ctx_obj))
        context_file.chmod(0o644)

    # R2-P1: DOTFILES_HOST alone on a non-WG/non-VPN container target must NOT authorize local wg/vpn mutations.
    fleet_file.write_text(json.dumps(merged_fleet))
    fleet_file.chmod(0o600)
    context_file.write_text(context_with_fleet_bundles)
    context_file.chmod(0o644)
    alt_xdg_data = home / "alt-xdg-data"
    wg_env = {
        **test_env,
        "PATH": f"{wg_stub_dir}{os.pathsep}{test_env['PATH']}",
        "XDG_DATA_HOME": str(alt_xdg_data),
        "DOTFILES_SING_BOX_BIN": str(stub_sb),
        "DOTFILES_WG_SSH_USER": "testuser",
        "DOTFILES_WG_SYS_NET": str(nm_sys_net),
        "USER": pwd.getpwuid(os.getuid()).pw_name,
    }
    denied_wg = subprocess.run(
        [*CMD, "network", "wg", "on"],
        env={**wg_env, "DOTFILES_HOST": "host-b"},
        text=True,
        capture_output=True,
        check=False,
    )
    assert denied_wg.returncode != 0 and "not configured" in denied_wg.stderr, denied_wg
    denied_vpn = subprocess.run(
        [*CMD, "network", "vpn", "on"],
        env={**wg_env, "DOTFILES_HOST": "host-b"},
        text=True,
        capture_output=True,
        check=False,
    )
    assert denied_vpn.returncode != 0, denied_vpn

    deploy_wg_host("host-b")

    init_res = subprocess.run(
        [*CMD, "network", "wg", "init", "--quiet"],
        env=wg_env,
        text=True,
        capture_output=True,
        check=True,
    )
    gen_pub = init_res.stdout.strip()
    assert len(gen_pub) == 44 and gen_pub.endswith("="), init_res.stdout
    # Must land in canonical ~/.local/share/dotfiles/wg even when XDG_DATA_HOME is overridden.
    wg_dir = home / ".local/share/dotfiles/wg"
    wg_pk = wg_dir / "private.key"
    gen_priv = wg_pk.read_text().strip()
    assert gen_priv not in init_res.stdout and gen_priv not in init_res.stderr
    assert not (alt_xdg_data / "dotfiles/wg/private.key").exists()
    assert (wg_dir.stat().st_mode & 0o777) == 0o700
    assert (wg_pk.stat().st_mode & 0o777) == 0o600

    # Loose wg/private.key permissions trigger doctor secrets error.
    wg_pk.chmod(0o644)
    wg_loose = subprocess.run(
        [*CMD, "doctor", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert wg_loose.returncode == 1, wg_loose
    assert json.loads(wg_loose.stdout)["checks"]["secrets"]["status"] == "error"
    wg_pk.chmod(0o600)

    # Bootstrapping initial topology from hub/responder must refuse without writing topology.toml.
    deploy_wg_host("mesh-hub")
    hub_boot = subprocess.run(
        [*CMD, "network", "wg", "bootstrap"],
        env=wg_env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert hub_boot.returncode == 1, hub_boot
    assert "hub/responder" in hub_boot.stderr, hub_boot.stderr
    assert not (home / ".config/dotfiles/wireguard/topology.toml").exists()
    deploy_wg_host("host-b")

    # Write synthetic topology.toml with loopback hub endpoint (triggers immediate activation in test).
    topo_path = home / ".config/dotfiles/wireguard/topology.toml"
    topo_path.parent.mkdir(parents=True, exist_ok=True)
    topo_path.write_text(
        'hub = "mesh-hub"\nlisten_port = 28518\nmtu = 1280\n\n'
        '[peers.mesh-hub]\nrole = "hub"\naddress = "100.64.0.1/32"\n'
        'public_key = "ECPyqJI2iEt7S/jFHow2QvzQozaWxF6rlbr0fkiAnlI="\n'
        'endpoint = "127.0.0.1:28518"\n\n'
        '[peers.host-a]\nrole = "responder"\naddress = "100.64.0.2/32"\n'
        'public_key = "FCPyqJI2iEt7S/jFHow2QvzQozaWxF6rlbr0fkiAnlI="\n'
        'ssh_port = 22\npersistent_keepalive = 25\n\n'
        '[peers.host-b]\nrole = "initiator"\naddress = "100.64.0.3/32"\n'
        f'public_key = "{gen_pub}"\n'
    )
    topo_path.chmod(0o600)

    dropin = home / ".ssh/config.d/10-dotfiles-wg.conf"
    fleet_file.rename(target)
    for action in ("on", "restart"):
        missing = subprocess.run([*CMD, "network", "wg", action], env=wg_env, capture_output=True, text=True)
        assert missing.returncode and "fleet.json" in missing.stderr and not dropin.exists(), missing
    target.rename(fleet_file)
    subprocess.run([*CMD, "network", "wg", "on"], env=wg_env, text=True, capture_output=True, check=True)
    assert dropin.is_file(), "wg on must write L3 10-dotfiles-wg.conf"
    lap_txt = dropin.read_text()
    assert "dotfiles network wg ensure" in lap_txt
    passive = {**wg_env, "DOTFILES_PASSIVE_PROBE": "1", "DOTFILES_VPN_AUTO": "1"}
    flags = nm_sys_net / "wg0/flags"
    flags.write_text("0x0\n")
    subprocess.run([*CMD, "network", "wg", "ensure"], env=passive, check=True)
    assert flags.read_text().strip() == "0x0"
    flags.write_text("0x91\n")
    assert "Host host-a host-a-wg\n" in lap_txt
    assert "HostName 100.64.0.2\n" in lap_txt
    assert "Host host-a-bulk\n" in lap_txt
    assert "Host mesh-hub-wg\n" in lap_txt and "HostName 100.64.0.1\n" in lap_txt
    assert (nm_sys_net / "wg0").is_dir(), "wg on must activate kernel wg0 via nmcli"
    assert gen_priv not in nm_up_argv.read_text(), "private key must never appear in nmcli argv"
    assert nm_up_secret.read_text() == f"wireguard.private-key:{gen_priv}\n"
    gdbus_txt = gdbus_log.read_text()
    assert "AddConnection" in gdbus_txt
    assert "'id': <'Test Mesh'>" in gdbus_txt and "'interface-name': <'wg0'>" in gdbus_txt
    assert nm_conn_name_file.read_text().strip() == "Test Mesh"

    subprocess.run([*CMD, "network", "wg", "off"], env=wg_env, text=True, capture_output=True, check=True)
    assert not dropin.exists(), "wg off must remove 10-dotfiles-wg.conf"
    assert not (nm_sys_net / "wg0").exists(), "wg off must bring wg0 down"
    assert nm_conn_created.exists(), "ordinary off must preserve the profile"
    topology = topo_path.read_bytes()
    sc_state.touch()
    probe_error = subprocess.run(
        [*CMD, "network", "wg", "off", "--retire"],
        env={**wg_env, "WG_TEST_ENABLE_ERROR": "1"}, capture_output=True, text=True,
    )
    assert probe_error.returncode and "exit 124" in probe_error.stderr, probe_error
    assert sc_state.exists() and nm_conn_created.exists()
    for _ in range(2):
        subprocess.run([*CMD, "network", "wg", "off", "--retire"], env=wg_env, capture_output=True, check=True)
        assert not sc_state.exists() and not nm_conn_created.exists() and not dropin.exists()
        assert wg_pk.read_text().strip() == gen_priv and topo_path.read_bytes() == topology

    # Legacy user-owned `wg0` NM profile is renamed in-place to `Test Mesh` preserving its UUID.
    gdbus_log.write_text("", encoding="utf-8")
    nm_conn_created.touch()
    nm_conn_name_file.write_text("wg0\n", encoding="utf-8")
    nm_conn_type_file.write_text("wireguard\n", encoding="utf-8")
    nm_conn_iface_file.write_text("wg0\n", encoding="utf-8")
    subprocess.run([*CMD, "network", "wg", "on"], env=wg_env, text=True, capture_output=True, check=True)
    mig_log = gdbus_log.read_text()
    assert "AddConnection" not in mig_log, f"legacy wg0 should update in-place, not add duplicate: {mig_log}"
    assert "GetConnectionByUuid" in mig_log and "Settings.Connection.Update" in mig_log
    assert "'id': <'Test Mesh'>" in mig_log and "'interface-name': <'wg0'>" in mig_log
    assert nm_conn_name_file.read_text().strip() == "Test Mesh"
    subprocess.run([*CMD, "network", "wg", "off"], env=wg_env, text=True, capture_output=True, check=True)

    # Responder (`host-a`) `wg on` installs `Host host-b host-b-wg` (100.64.0.3) + `Host mesh-hub-wg`.
    deploy_wg_host("host-a")
    subprocess.run([*CMD, "network", "wg", "on"], env=wg_env, text=True, capture_output=True, check=True)
    ws_dropin_txt = dropin.read_text()
    assert "dotfiles network wg ensure" in ws_dropin_txt
    assert "Host host-b host-b-wg\n" in ws_dropin_txt and "Host host-b-bulk\n" in ws_dropin_txt
    assert "HostName 100.64.0.3\n" in ws_dropin_txt
    assert "ConnectTimeout 4\n" in ws_dropin_txt
    assert "Host mesh-hub-wg\n" in ws_dropin_txt
    subprocess.run([*CMD, "network", "wg", "off"], env=wg_env, text=True, capture_output=True, check=True)
    assert not dropin.exists(), "responder wg off must remove 10-dotfiles-wg.conf"
    sc_state.touch()
    subprocess.run([*CMD, "network", "wg", "off", "--retire"], env=wg_env, capture_output=True, check=True)
    assert not sc_state.exists() and not nm_conn_created.exists()
    deploy_wg_host("host-b")

    # Unrelated NM profile named `Test Mesh` must be refused instead of overwritten.
    nm_conn_created.touch()
    nm_conn_name_file.write_text("Test Mesh\n", encoding="utf-8")
    nm_conn_type_file.write_text("802-3-ethernet\n", encoding="utf-8")
    collide_res = subprocess.run([*CMD, "network", "wg", "on"], env=wg_env, text=True, capture_output=True, check=False)
    assert collide_res.returncode != 0, collide_res
    assert "unrelated NetworkManager profile" in collide_res.stderr, collide_res.stderr

    # Unrelated legacy NM profile named `wg0` (wrong interface) must also be refused.
    nm_conn_name_file.write_text("wg0\n", encoding="utf-8")
    nm_conn_type_file.write_text("wireguard\n", encoding="utf-8")
    nm_conn_iface_file.write_text("wg1\n", encoding="utf-8")
    legacy_collide = subprocess.run([*CMD, "network", "wg", "on"], env=wg_env, text=True, capture_output=True, check=False)
    assert legacy_collide.returncode != 0, legacy_collide
    assert "unrelated NetworkManager profile" in legacy_collide.stderr, legacy_collide.stderr
    nm_conn_name_file.write_text("Test Mesh\n", encoding="utf-8")
    nm_conn_iface_file.write_text("wg0\n", encoding="utf-8")

# 4. Live 3-node loopback test of the 2-rule `mesh-hub` sing-box subnet hub (`dotfiles network wg run`)
#    verifying bidirectional TCP + UDP peer relay (SSH + Mosh), hub SSH self-ingress (100.64.0.1),
#    and rejection of unrelated loopback ports on the hub when sing-box 1.14+ is present locally.
real_sb = os.environ.get("DOTFILES_SING_BOX_BIN") or shutil.which("sing-box")
if real_sb and os.access(real_sb, os.X_OK):

    def free_port_lb(kind=socket.SOCK_STREAM):
        with socket.socket(socket.AF_INET, kind) as s:
            s.bind(("127.0.0.1", 0))
            return s.getsockname()[1]

    def start_mock_tcp(banner_bytes):
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
        s.listen(8)

        def loop():
            while True:
                try:
                    conn, _ = s.accept()
                    conn.sendall(banner_bytes)
                    data = conn.recv(64)
                    if data:
                        conn.sendall(b"OK:" + data)
                    conn.close()
                except OSError:
                    break

        threading.Thread(target=loop, daemon=True).start()
        return s, port

    def start_mock_udp(reply_prefix):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]

        def loop():
            while True:
                try:
                    data, addr = s.recvfrom(256)
                    s.sendto(reply_prefix + data, addr)
                except OSError:
                    break

        threading.Thread(target=loop, daemon=True).start()
        return s, port

    ws_tcp_srv, ws_tcp_port = start_mock_tcp(b"SSH-2.0-MockWs\r\n")
    hub_tcp_srv, hub_tcp_port = start_mock_tcp(b"SSH-2.0-MockHub\r\n")
    hub_blocked_srv, hub_blocked_port = start_mock_tcp(b"SECRET-LOOPBACK\r\n")
    ws_udp_srv, ws_udp_port = start_mock_udp(b"MOSH:")
    try:
        with tempfile.TemporaryDirectory(prefix="dotfiles-wg-hub-subnet-") as lb_tmp:
            lb_root = Path(lb_tmp)
            hub_udp = free_port_lb(socket.SOCK_DGRAM)
            lap_tcp_in = free_port_lb(socket.SOCK_STREAM)
            lap_hub_in = free_port_lb(socket.SOCK_STREAM)
            lap_hub_blocked_in = free_port_lb(socket.SOCK_STREAM)
            lap_udp_in = free_port_lb(socket.SOCK_DGRAM)

            node_homes = {}
            node_privs = {}
            node_pubs = {}
            hub_env = None
            for role_name in ("mesh-hub", "host-a", "host-b"):
                nh = lb_root / role_name
                nh.mkdir()
                node_homes[role_name] = nh
                config_dir = nh / ".config/dotfiles"
                config_dir.mkdir(parents=True)
                lb_ctx = config_dir / "context.json"
                lb_ctx.write_text(json.dumps({
                    "schema_version": 2, "host": role_name, "profile": "",
                    "profiles": tomllib.loads((ROOT / ".chezmoidata/profiles.toml").read_text())["profiles"],
                    **fleet_data,
                    "bundles": {**tomllib.loads((ROOT / ".chezmoidata/tools.toml").read_text())["bundles"], **fleet_data.get("bundles", {})},
                    "source_dir": str(ROOT), "working_tree": str(ROOT),
                }))
                lb_ctx.chmod(0o644)
                nenv = {
                    **os.environ,
                    "HOME": str(nh),
                    "XDG_CONFIG_HOME": str(nh / ".config"),
                    "XDG_DATA_HOME": str(nh / ".local/share"),
                    "XDG_STATE_HOME": str(nh / ".local/state"),
                    "DOTFILES_HOST": role_name,
                    "DOTFILES_SING_BOX_BIN": str(real_sb),
                }
                if role_name == "mesh-hub":
                    hub_env = nenv
                r = subprocess.run([*CMD, "network", "wg", "init", "--quiet"], env=nenv, text=True, capture_output=True, check=True)
                node_pubs[role_name] = r.stdout.strip()
                node_privs[role_name] = (nh / ".local/share/dotfiles/wg/private.key").read_text().strip()

            topo_text = (
                f'hub = "mesh-hub"\nlisten_port = {hub_udp}\nmtu = 1280\n\n'
                f'[peers.mesh-hub]\nrole = "hub"\naddress = "100.64.0.1/32"\npublic_key = "{node_pubs["mesh-hub"]}"\n'
                f'ssh_port = {hub_tcp_port}\nendpoint = "127.0.0.1:{hub_udp}"\n\n'
                f'[peers.host-a]\nrole = "responder"\naddress = "100.64.0.2/32"\npublic_key = "{node_pubs["host-a"]}"\n'
                f'persistent_keepalive = 5\n\n'
                f'[peers.host-b]\nrole = "initiator"\naddress = "100.64.0.3/32"\npublic_key = "{node_pubs["host-b"]}"\n'
                f'persistent_keepalive = 5\n'
            )
            hub_topo = node_homes["mesh-hub"] / ".config/dotfiles/wireguard/topology.toml"
            hub_topo.parent.mkdir(parents=True, exist_ok=True)
            hub_topo.write_text(topo_text)
            hub_topo.chmod(0o600)

            ws_peer_cfg = {
                "log": {"level": "error"},
                "endpoints": [{
                    "type": "wireguard", "tag": "wg", "system": False, "mtu": 1280,
                    "address": ["100.64.0.2/32"], "private_key": node_privs["host-a"],
                    "peers": [{"address": "127.0.0.1", "port": hub_udp, "public_key": node_pubs["mesh-hub"], "allowed_ips": ["100.64.0.0/24"], "persistent_keepalive_interval": 5}],
                }],
                "outbounds": [{"type": "direct", "tag": "direct"}],
                "route": {"auto_detect_interface": False, "final": "direct", "rules": [
                    {"inbound": ["wg"], "ip_cidr": ["127.0.0.1/32"], "action": "route", "outbound": "direct", "override_address": "127.0.0.1"},
                ]},
            }
            lap_peer_cfg = {
                "log": {"level": "error"},
                "inbounds": [
                    {"type": "direct", "tag": "ws-tcp", "listen": "127.0.0.1", "listen_port": lap_tcp_in, "network": "tcp", "override_address": "100.64.0.2", "override_port": ws_tcp_port},
                    {"type": "direct", "tag": "ws-udp", "listen": "127.0.0.1", "listen_port": lap_udp_in, "network": "udp", "override_address": "100.64.0.2", "override_port": ws_udp_port},
                    {"type": "direct", "tag": "hub-tcp", "listen": "127.0.0.1", "listen_port": lap_hub_in, "network": "tcp", "override_address": "100.64.0.1", "override_port": hub_tcp_port},
                    {"type": "direct", "tag": "hub-blocked", "listen": "127.0.0.1", "listen_port": lap_hub_blocked_in, "network": "tcp", "override_address": "100.64.0.1", "override_port": hub_blocked_port},
                ],
                "endpoints": [{
                    "type": "wireguard", "tag": "wg", "system": False, "mtu": 1280,
                    "address": ["100.64.0.3/32"], "private_key": node_privs["host-b"],
                    "peers": [{"address": "127.0.0.1", "port": hub_udp, "public_key": node_pubs["mesh-hub"], "allowed_ips": ["100.64.0.0/24"], "persistent_keepalive_interval": 5}],
                }],
                "outbounds": [{"type": "direct", "tag": "direct"}],
                "route": {"auto_detect_interface": False, "final": "direct", "rules": [
                    {"inbound": ["ws-tcp", "ws-udp", "hub-tcp", "hub-blocked"], "action": "route", "outbound": "wg"},
                ]},
            }
            ws_cfg_p = lb_root / "ws.json"
            lap_cfg_p = lb_root / "lap.json"
            ws_cfg_p.write_text(json.dumps(ws_peer_cfg))
            lap_cfg_p.write_text(json.dumps(lap_peer_cfg))

            hub_proc = subprocess.Popen([*CMD, "network", "wg", "run"], env=hub_env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            ws_proc = subprocess.Popen([str(real_sb), "run", "-c", str(ws_cfg_p)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            lap_proc = subprocess.Popen([str(real_sb), "run", "-c", str(lap_cfg_p)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                def wait_tcp(port, expected_banner, payload):
                    deadline = time.monotonic() + 8.0
                    while time.monotonic() < deadline:
                        try:
                            with socket.create_connection(("127.0.0.1", port), timeout=0.6) as conn:
                                conn.settimeout(0.8)
                                if expected_banner in conn.recv(64):
                                    conn.sendall(payload)
                                    if conn.recv(64) == b"OK:" + payload:
                                        return True
                        except OSError:
                            time.sleep(0.25)
                    return False

                assert wait_tcp(lap_tcp_in, b"SSH-2.0-MockWs", b"TCP_OK\n"), "hub TCP peer relay failed"
                assert wait_tcp(lap_hub_in, b"SSH-2.0-MockHub", b"HUB_OK\n"), "hub self-ingress failed"

                # Unrelated loopback TCP service on the hub must be rejected.
                blocked_reached = False
                try:
                    with socket.create_connection(("127.0.0.1", lap_hub_blocked_in), timeout=1.0) as conn:
                        conn.settimeout(1.0)
                        if b"SECRET-LOOPBACK" in conn.recv(64):
                            blocked_reached = True
                except OSError:
                    blocked_reached = False
                assert not blocked_reached, "hub must reject non-SSH loopback TCP ports"

                udp_ok = False
                deadline = time.monotonic() + 6.0
                while time.monotonic() < deadline:
                    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as cli:
                        cli.settimeout(0.6)
                        cli.sendto(b"UDP_MOSH", ("127.0.0.1", lap_udp_in))
                        try:
                            if cli.recvfrom(64)[0] == b"MOSH:UDP_MOSH":
                                udp_ok = True
                                break
                        except OSError:
                            time.sleep(0.25)
                assert udp_ok, "hub UDP peer relay (Mosh) failed"

                # Duplicate `wg run` on hub must fail cleanly without unlinking live config.
                dup_run = subprocess.run([*CMD, "network", "wg", "run"], env=hub_env, text=True, capture_output=True, check=False)
                assert dup_run.returncode != 0, dup_run
                assert (node_homes["mesh-hub"] / ".local/share/dotfiles/wg/runtime-config.json").is_file()
            finally:
                for p in (lap_proc, ws_proc, hub_proc):
                    p.terminate()
                lap_proc.wait(timeout=5)
                ws_proc.wait(timeout=5)
                hub_out, _ = hub_proc.communicate(timeout=5)
            assert not (node_homes["mesh-hub"] / ".local/share/dotfiles/wg/runtime-config.json").exists()
            assert "FATAL" not in (hub_out or ""), hub_out
    finally:
        ws_tcp_srv.close()
        hub_tcp_srv.close()
        hub_blocked_srv.close()
        ws_udp_srv.close()

print(f"ok       Rust dotfiles app ({RUST_APP}): help, doctor --json, loose-key detection, agent status, wg mesh, and completion pass")
