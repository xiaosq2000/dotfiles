#!/usr/bin/env python3
"""Offline tests for the Rust `dotfiles` CLI (`doctor --json`, `agent`, `completion`)."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
assert shutil.which("chezmoi"), "chezmoi is required"


def find_rust_cli():
    override = os.environ.get("DOTFILES_CLI_BIN")
    if override:
        path = Path(override)
        assert path.is_file() and os.access(path, os.X_OK), f"DOTFILES_CLI_BIN not executable: {path}"
        return str(path)
    for candidate in (
        ROOT / "cli/target/release/dotfiles",
        ROOT / "cli/target/debug/dotfiles",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    found = shutil.which("dotfiles")
    assert found, "Rust `dotfiles` binary not found (run `cargo build --manifest-path cli/Cargo.toml` or install via mise)"
    return found


RUST_CLI = find_rust_cli()
CMD = [RUST_CLI]

# 1. --help prints usage and exits 0.
help_res = subprocess.run([*CMD, "--help"], text=True, capture_output=True, check=True)
assert (
    "doctor" in help_res.stdout
    and "jail" in help_res.stdout
    and "upgrade" in help_res.stdout
    and "host" in help_res.stdout
), help_res.stdout

host_help = subprocess.run([*CMD, "host", "--help"], text=True, capture_output=True, check=True)
for sub in ("keymap", "dgpu", "battery", "refresh", "tunnel", "vpn", "wg", "logid"):
    assert sub in host_help.stdout, host_help.stdout
assert "fans" not in host_help.stdout, host_help.stdout

vpn_help = subprocess.run([*CMD, "host", "vpn", "--help"], text=True, capture_output=True, check=True)
for sub in ("status", "on", "off", "toggle", "remember", "forget", "logs"):
    assert sub in vpn_help.stdout, vpn_help.stdout

wg_help = subprocess.run([*CMD, "host", "wg", "--help"], text=True, capture_output=True, check=True)
for sub in ("status", "init", "bootstrap", "run", "on", "off", "toggle", "restart", "promote", "demote"):
    assert sub in wg_help.stdout, wg_help.stdout

# 2. Unknown subcommand exits 2.
bad_res = subprocess.run([*CMD, "no-such-cmd"], text=True, capture_output=True, check=False)
assert bad_res.returncode == 2, bad_res

# 3. Run `dotfiles doctor --json` inside a disposable applied container home.
with tempfile.TemporaryDirectory(prefix="dotfiles-cli-") as tmp:
    home = Path(tmp)
    cfg = home / ".config/chezmoi/chezmoi.toml"
    state = home / "state.boltdb"
    env = {
        **os.environ,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "GIT_CONFIG_NOSYSTEM": "1",
    }
    subprocess.run(
        [
            "chezmoi", "--source", str(ROOT), "--destination", str(home),
            "--config", str(cfg), "--persistent-state", str(state),
            "init", "--apply", "--no-tty", "--exclude", "externals",
            "--promptString", "machine=container", "--promptString", "theme=rose-pine",
        ],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=True,
    )

    # Wrapper so `chezmoi` inside `dotfiles doctor` sees the isolated config/state.
    wrapper_dir = home / "shim"
    wrapper_dir.mkdir()
    real_chezmoi = shutil.which("chezmoi")
    chezmoi_shim = wrapper_dir / "chezmoi"
    chezmoi_shim.write_text(
        f'#!/bin/sh\nexec "{real_chezmoi}" --source "{ROOT}" --destination "{home}" '
        f'--config "{cfg}" --persistent-state "{state}" "$@"\n'
    )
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
    assert report["checks"]["toolchain"].get("shadow_dotfiles_bin") is None, report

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
    assert ag_report["agents"]["codex"]["sandbox_profile"] is False, ag_report

    # Codex sandbox_profile is reported in both JSON and text `dotfiles agent status`.
    codex_cfg = home / ".codex/config.toml"
    codex_cfg.parent.mkdir(parents=True, exist_ok=True)
    codex_cfg.write_text('default_permissions = "key-guard"\n')
    ag_txt = subprocess.run(
        [*CMD, "agent", "status"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert "codex" in ag_txt.stdout and "sandbox=ok" in ag_txt.stdout, ag_txt.stdout

    # Explicit `dotfiles jail --mask-gh -- codex` injects -s danger-full-access and --no-daemon.
    (home / ".config/gh").mkdir(parents=True, exist_ok=True)
    (home / ".config/gh/hosts.yml").write_text("github.com:\n  user: demo\n")
    jail_res = subprocess.run(
        [*CMD, "jail", "--backend", "bwrap", "--mask-gh", "--dry-run", "--", "codex", "resume", "--last"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    jail_plan = json.loads(jail_res.stdout)
    assert jail_plan["command"] == ["codex", "-s", "danger-full-access", "--no-daemon", "resume", "--last"], jail_plan
    assert str(home / ".config/gh/hosts.yml") in jail_plan["masked_files"], jail_plan

    # `dotfiles host status --json` and `dotfiles host keymap status --json` succeed cleanly.
    host_res = subprocess.run(
        [*CMD, "host", "status", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    host_report = json.loads(host_res.stdout)
    assert "keymap" in host_report and "system" in host_report, host_report

    km_res = subprocess.run(
        [*CMD, "host", "keymap", "status", "--json"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    km_report = json.loads(km_res.stdout)
    assert "installed" in km_report and "keyboards" in km_report, km_report

    comp_res = subprocess.run([*CMD, "completion", "zsh"], env=test_env, text=True, capture_output=True, check=True)
    assert comp_res.stdout.startswith("#compdef dotfiles")
    dyn_res = subprocess.run([*CMD, "__complete", "themes"], env=test_env, text=True, capture_output=True, check=True)
    assert "rose-pine:" in dyn_res.stdout
    vpn_dyn = subprocess.run([*CMD, "__complete", "vpns"], env=test_env, text=True, capture_output=True, check=True)
    assert "um:" in vpn_dyn.stdout, vpn_dyn.stdout
    vpn_stub_dir = home / "vpn-stubs"
    vpn_stub_dir.mkdir()
    (vpn_stub_dir / "nmcli").write_text("#!/bin/sh\nexit 1\n")
    (vpn_stub_dir / "nmcli").chmod(0o755)
    (vpn_stub_dir / "systemctl").write_text("#!/bin/sh\necho inactive\nexit 3\n")
    (vpn_stub_dir / "systemctl").chmod(0o755)
    vpn_env = {**test_env, "PATH": f"{vpn_stub_dir}{os.pathsep}{test_env['PATH']}"}
    vpn_json = subprocess.run([*CMD, "host", "vpn", "status", "--json"], env=vpn_env, text=True, capture_output=True, check=True)
    vpn_rep = json.loads(vpn_json.stdout)
    assert vpn_rep["entries"][0]["id"] == "um" and vpn_rep["entries"][0]["state"] == "off", vpn_rep

    # `dotfiles sync --dry-run --no-externals` succeeds cleanly without prompting.
    sync_help = subprocess.run([*CMD, "sync", "--help"], env=test_env, text=True, capture_output=True, check=True)
    assert "--no-sudo" in sync_help.stdout and "--no-initramfs" in sync_help.stdout, sync_help.stdout
    sync_dry = subprocess.run(
        [*CMD, "sync", "--dry-run", "--no-externals"],
        env=test_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert sync_dry.returncode == 0, sync_dry.stderr

    # WireGuard CLI tests: wg init (canonical path even under non-default XDG_DATA_HOME),
    # loose private.key detection in doctor, readiness gating on wg on, promote/demote/off lifecycle.
    import socket, threading, time

    def free_port(kind=socket.SOCK_STREAM):
        with socket.socket(socket.AF_INET, kind) as s:
            s.bind(("127.0.0.1", 0))
            return s.getsockname()[1]

    wg_stub_dir = home / "wg-stubs"
    wg_stub_dir.mkdir()
    sample_priv = "+MY09NzXzzA4eiiw6vxb6A67jfY2hh/GWzxbzwj/IUo="
    sample_pub = "DCOyqJI2iEt7S/jFHow2QvzQozaWxF6rlbr0fkiAnlI="
    stub_sb = wg_stub_dir / "sing-box"
    stub_sb.write_text(
        f'#!/bin/sh\n'
        f'if [ "$1" = "version" ]; then\n'
        f'  printf "sing-box version 1.14.3\\n\\nTags: with_gvisor,with_wireguard\\n"\n'
        f'  exit 0\n'
        f'fi\n'
        f'if [ "$1" = "generate" ] && [ "$2" = "wg-keypair" ]; then\n'
        f'  printf "PrivateKey: {sample_priv}\\nPublicKey: {sample_pub}\\n"\n'
        f'  exit 0\n'
        f'fi\nexit 0\n'
    )
    stub_sb.chmod(0o755)
    sc_state = home / "wg-stub-active"
    stub_sc = wg_stub_dir / "systemctl"
    stub_sc.write_text(
        f'#!/bin/sh\n'
        f'case "$2" in\n'
        f'  enable) touch "{sc_state}"; exit 0 ;;\n'
        f'  disable|stop) rm -f "{sc_state}"; exit 0 ;;\n'
        f'  restart|try-restart) [ -f "{sc_state}" ] && exit 0; exit 0 ;;\n'
        f'  is-active) if [ -f "{sc_state}" ]; then echo active; exit 0; else echo inactive; exit 3; fi ;;\n'
        f'  is-enabled) if [ -f "{sc_state}" ]; then echo enabled; exit 0; else echo disabled; exit 1; fi ;;\n'
        f'  *) exit 0 ;;\n'
        f'esac\n'
    )
    stub_sc.chmod(0o755)
    stub_ssh_keygen = wg_stub_dir / "ssh-keygen"
    stub_ssh_keygen.write_text(
        '#!/bin/sh\n'
        'if [ "${MOCK_WG_SSH_MODE:-}" = "ok" ] || [ "${MOCK_WG_SSH_MODE:-}" = "hang" ]; then\n'
        '  printf "workstation ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockKey\\n"\n'
        '  exit 0\n'
        'fi\n'
        'exit 1\n'
    )
    stub_ssh_keygen.chmod(0o755)
    stub_ssh = wg_stub_dir / "ssh"
    stub_ssh.write_text(
        f'#!/bin/sh\n'
        f'case "${{MOCK_WG_SSH_MODE:-}}" in\n'
        f'  ok)\n'
        f'    case " $* " in\n'
        f'      *" workstation-wg "*)\n'
        f'        DOTFILES_AGENT_JAIL=0 DOTFILES_VPN_AUTO=1 "{RUST_CLI}" host wg ensure || exit 1\n'
        f'        ;;\n'
        f'    esac\n'
        f'    exit 0\n'
        f'    ;;\n'
        f'  hang)\n'
        f'    sleep 10\n'
        f'    exit 0\n'
        f'    ;;\n'
        f'  *)\n'
        f'    echo "mock ssh refused" >&2\n'
        f'    exit 255\n'
        f'    ;;\n'
        f'esac\n'
    )
    stub_ssh.chmod(0o755)
    alt_xdg_data = home / "alt-xdg-data"
    wg_env = {
        **test_env,
        "PATH": f"{wg_stub_dir}{os.pathsep}{test_env['PATH']}",
        "XDG_DATA_HOME": str(alt_xdg_data),
        "DOTFILES_MACHINE": "laptop",
        "DOTFILES_SING_BOX_BIN": str(stub_sb),
        "DOTFILES_WG_SSH_USER": "testuser",
    }

    init_res = subprocess.run(
        [*CMD, "host", "wg", "init", "--quiet"],
        env=wg_env,
        text=True,
        capture_output=True,
        check=True,
    )
    assert init_res.stdout.strip() == sample_pub, init_res.stdout
    assert sample_priv not in init_res.stdout and sample_priv not in init_res.stderr
    # Must land in canonical ~/.local/share/dotfiles/wg even when XDG_DATA_HOME is overridden.
    wg_dir = home / ".local/share/dotfiles/wg"
    wg_pk = wg_dir / "private.key"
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
    hub_boot = subprocess.run(
        [*CMD, "host", "wg", "bootstrap"],
        env={**wg_env, "DOTFILES_MACHINE": "imrl"},
        text=True,
        capture_output=True,
        check=False,
    )
    assert hub_boot.returncode == 1, hub_boot
    assert "hub/responder" in hub_boot.stderr, hub_boot.stderr
    assert not (home / ".config/dotfiles/wireguard/topology.toml").exists()

    # Write synthetic topology.toml with an ephemeral local port.
    mock_wg_port = free_port(socket.SOCK_STREAM)
    topo_path = home / ".config/dotfiles/wireguard/topology.toml"
    topo_path.parent.mkdir(parents=True, exist_ok=True)
    topo_path.write_text(
        f'hub = "imrl"\nlisten_port = 28518\nmtu = 1280\nlocal_ssh_port = {mock_wg_port}\n\n'
        '[peers.imrl]\nrole = "hub"\naddress = "100.64.0.1/32"\n'
        'public_key = "ECPyqJI2iEt7S/jFHow2QvzQozaWxF6rlbr0fkiAnlI="\n'
        'endpoint = "127.0.0.1:28518"\n\n'
        '[peers.workstation]\nrole = "responder"\naddress = "100.64.0.2/32"\n'
        'public_key = "FCPyqJI2iEt7S/jFHow2QvzQozaWxF6rlbr0fkiAnlI="\n'
        'ssh_port = 22\npersistent_keepalive = 25\n\n'
        '[peers.laptop]\nrole = "initiator"\naddress = "100.64.0.3/32"\n'
        f'public_key = "{sample_pub}"\n'
    )
    topo_path.chmod(0o600)

    dropin = home / ".ssh/config.d/10-dotfiles-wg.conf"
    # Without a live listener on mock_wg_port, `wg on` must fail and NOT publish drop-in.
    on_not_ready = subprocess.run([*CMD, "host", "wg", "on"], env=wg_env, text=True, capture_output=True, check=False)
    assert on_not_ready.returncode == 1, on_not_ready
    assert not dropin.exists(), "wg on must not leave dead 10-dotfiles-wg.conf when listener is not ready"

    # Bind mock listener on mock_wg_port to exercise ready on -> promote -> off -> on -> demote -> off.
    mock_listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    mock_listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    mock_listener.bind(("127.0.0.1", mock_wg_port))
    mock_listener.listen(8)
    try:
        subprocess.run([*CMD, "host", "wg", "on"], env=wg_env, text=True, capture_output=True, check=True)
        assert dropin.is_file(), "wg on must write 10-dotfiles-wg.conf once listener is ready"
        canary_txt = dropin.read_text()
        assert "Host workstation-wg\n" in canary_txt and "Host workstation-bulk" not in canary_txt

        # Promote without pinned known_hosts and live SSH must refuse.
        promo_fail = subprocess.run([*CMD, "host", "wg", "promote"], env=wg_env, text=True, capture_output=True, check=False)
        assert promo_fail.returncode == 1, promo_fail

        # Non-force promote with live SSH triggering `Match exec ... dotfiles host wg ensure`
        # (and stale/absent runtime state) must NOT self-deadlock on lifecycle.lock.
        kh_path = home / ".ssh/known_hosts"
        kh_path.parent.mkdir(parents=True, exist_ok=True)
        kh_path.write_text("workstation ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockKey\n")
        wg_runtime_state = home / ".local/state/dotfiles/wg/runtime.json"
        wg_runtime_state.unlink(missing_ok=True)
        promo_live = subprocess.run(
            [*CMD, "host", "wg", "promote"],
            env={**wg_env, "MOCK_WG_SSH_MODE": "ok"},
            text=True,
            capture_output=True,
            timeout=5,
            check=True,
        )
        assert "wg promoted to default" in promo_live.stdout, promo_live.stdout
        assert wg_runtime_state.is_file(), "mock ssh Match exec must have exercised locked wg ensure"
        default_txt = dropin.read_text()
        assert "Host workstation-wg workstation\n" in default_txt and "Host workstation-bulk\n" in default_txt
        subprocess.run([*CMD, "host", "wg", "demote"], env=wg_env, text=True, capture_output=True, check=True)
        assert "Host workstation-bulk" not in dropin.read_text()

        # A hung SSH verification child must be killed within the configured timeout.
        promo_hang = subprocess.run(
            [*CMD, "host", "wg", "promote"],
            env={
                **wg_env,
                "MOCK_WG_SSH_MODE": "hang",
                "DOTFILES_WG_SSH_VERIFY_TIMEOUT_MS": "250",
            },
            text=True,
            capture_output=True,
            timeout=3,
            check=False,
        )
        assert promo_hang.returncode == 1, promo_hang
        assert "timed out" in promo_hang.stderr, promo_hang.stderr

        # Promote with --force succeeds and persists default mode across off -> on.
        subprocess.run([*CMD, "host", "wg", "promote", "--force"], env=wg_env, text=True, capture_output=True, check=True)
        default_txt = dropin.read_text()
        assert "Host workstation-wg workstation\n" in default_txt and "Host workstation-bulk\n" in default_txt
        subprocess.run([*CMD, "host", "wg", "off"], env=wg_env, text=True, capture_output=True, check=True)
        assert not dropin.exists(), "wg off must remove 10-dotfiles-wg.conf"
        subprocess.run([*CMD, "host", "wg", "on"], env=wg_env, text=True, capture_output=True, check=True)
        assert "Host workstation-bulk\n" in dropin.read_text(), "promoted mode must persist across off/on"
        subprocess.run([*CMD, "host", "wg", "demote"], env=wg_env, text=True, capture_output=True, check=True)
        assert "Host workstation-bulk" not in dropin.read_text()
        subprocess.run([*CMD, "host", "wg", "off"], env=wg_env, text=True, capture_output=True, check=True)

        # Responder (`workstation`) `wg on` installs `Host laptop laptop-wg` + `Host laptop-bulk` drop-in.
        topo_path.write_text(
            topo_path.read_text().replace(
                f"local_ssh_port = {mock_wg_port}\n",
                f"local_ssh_port = {mock_wg_port}\nresponder_local_ssh_port = {mock_wg_port}\n",
            )
        )
        ws_wg_env = {**wg_env, "DOTFILES_MACHINE": "workstation"}
        subprocess.run([*CMD, "host", "wg", "on"], env=ws_wg_env, text=True, capture_output=True, check=True)
        ws_dropin_txt = dropin.read_text()
        assert "Host laptop laptop-wg\n" in ws_dropin_txt and "Host laptop-bulk\n" in ws_dropin_txt
        assert "ConnectTimeout 4\n" in ws_dropin_txt
        subprocess.run([*CMD, "host", "wg", "off"], env=ws_wg_env, text=True, capture_output=True, check=True)
        assert not dropin.exists(), "responder wg off must remove 10-dotfiles-wg.conf"
    finally:
        mock_listener.close()

# 4. Live 3-node loopback bidirectional `dotfiles host wg run` integration
#    (workstation -> laptop AND laptop -> workstation + supervisor lock + hub restart DPD recovery)
#    when sing-box 1.14+ is present locally.
real_sb = Path.home() / ".local/share/sbc/bin/sing-box"
if real_sb.is_file() and os.access(real_sb, os.X_OK):
    import socket, threading, time

    def free_port_lb(kind=socket.SOCK_STREAM):
        with socket.socket(socket.AF_INET, kind) as s:
            s.bind(("127.0.0.1", 0))
            return s.getsockname()[1]

    def start_mock_sshd(banner_bytes):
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

    srv, target_port = start_mock_sshd(b"SSH-2.0-MockDotfilesWg\r\n")
    lap_srv, lap_target_port = start_mock_sshd(b"SSH-2.0-MockLaptopWg\r\n")
    try:
        with tempfile.TemporaryDirectory(prefix="dotfiles-wg-loopback-") as lb_tmp:
            lb_root = Path(lb_tmp)
            hub_udp = free_port_lb(socket.SOCK_DGRAM)
            lap_tcp = free_port_lb(socket.SOCK_STREAM)
            ws_tcp = free_port_lb(socket.SOCK_STREAM)
            node_homes = {}
            node_envs = {}
            node_pubs = {}
            for role_name in ("imrl", "workstation", "laptop"):
                nh = lb_root / role_name
                nh.mkdir()
                node_homes[role_name] = nh
                nenv = {
                    **os.environ,
                    "HOME": str(nh),
                    "XDG_CONFIG_HOME": str(nh / ".config"),
                    "XDG_DATA_HOME": str(nh / ".local/share"),
                    "XDG_STATE_HOME": str(nh / ".local/state"),
                    "DOTFILES_MACHINE": role_name,
                    "DOTFILES_SING_BOX_BIN": str(real_sb),
                }
                node_envs[role_name] = nenv
                r = subprocess.run([*CMD, "host", "wg", "init", "--quiet"], env=nenv, text=True, capture_output=True, check=True)
                node_pubs[role_name] = r.stdout.strip()

            topo_text = (
                f'hub = "imrl"\nlisten_port = {hub_udp}\nmtu = 1280\n'
                f'local_ssh_port = {lap_tcp}\nresponder_local_ssh_port = {ws_tcp}\n\n'
                f'[peers.imrl]\nrole = "hub"\naddress = "100.64.0.1/32"\npublic_key = "{node_pubs["imrl"]}"\n'
                f'endpoint = "127.0.0.1:{hub_udp}"\n\n'
                f'[peers.workstation]\nrole = "responder"\naddress = "100.64.0.2/32"\npublic_key = "{node_pubs["workstation"]}"\n'
                f'ssh_port = 22\ntarget_ssh_port = {target_port}\npersistent_keepalive = 25\n\n'
                f'[peers.laptop]\nrole = "initiator"\naddress = "100.64.0.3/32"\npublic_key = "{node_pubs["laptop"]}"\n'
                f'ssh_port = 22\ntarget_ssh_port = {lap_target_port}\npersistent_keepalive = 25\n'
            )
            procs = {}
            try:
                for role_name in ("imrl", "workstation", "laptop"):
                    nh = node_homes[role_name]
                    tp = nh / ".config/dotfiles/wireguard/topology.toml"
                    tp.parent.mkdir(parents=True, exist_ok=True)
                    tp.write_text(topo_text)
                    tp.chmod(0o600)
                    procs[role_name] = subprocess.Popen(
                        [*CMD, "host", "wg", "run"],
                        env=node_envs[role_name],
                        stdout=subprocess.PIPE,
                        stderr=subprocess.STDOUT,
                        text=True,
                    )

                def wait_banner(port, expected_banner, timeout_s, payload):
                    deadline = time.monotonic() + timeout_s
                    while time.monotonic() < deadline:
                        try:
                            with socket.create_connection(("127.0.0.1", port), timeout=0.6) as conn:
                                conn.settimeout(0.8)
                                banner = conn.recv(64)
                                if expected_banner in banner:
                                    conn.sendall(payload)
                                    reply = conn.recv(64)
                                    if reply == b"OK:" + payload:
                                        return True
                        except OSError:
                            time.sleep(0.3)
                    return False

                # Exercise workstation -> laptop FIRST (proves laptop's startup DPD registers it on hub).
                assert wait_banner(ws_tcp, b"SSH-2.0-MockLaptopWg", 8.0, b"FROM_WS\n"), (
                    "initial workstation -> laptop bidirectional wg relay failed"
                )
                assert wait_banner(lap_tcp, b"SSH-2.0-MockDotfilesWg", 8.0, b"HELLO\n"), (
                    "initial laptop -> workstation wg relay failed"
                )

                # A second concurrent `wg run` on laptop must fail cleanly without unlinking live state.
                dup_run = subprocess.run(
                    [*CMD, "host", "wg", "run"],
                    env=node_envs["laptop"],
                    text=True,
                    capture_output=True,
                    check=False,
                )
                assert dup_run.returncode != 0, dup_run
                assert (node_homes["laptop"] / ".local/share/dotfiles/wg/runtime-config.json").is_file()

                # Restart ONLY hub (`imrl`) and verify automatic DPD recovery (~15s) in BOTH directions.
                procs["imrl"].terminate()
                procs["imrl"].communicate(timeout=5)
                procs["imrl"] = subprocess.Popen(
                    [*CMD, "host", "wg", "run"],
                    env=node_envs["imrl"],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                )
                assert wait_banner(ws_tcp, b"SSH-2.0-MockLaptopWg", 24.0, b"RECOVERED_WS\n"), (
                    "hub restart DPD recovery (workstation -> laptop) did not complete within 24s"
                )
                assert wait_banner(lap_tcp, b"SSH-2.0-MockDotfilesWg", 24.0, b"RECOVERED\n"), (
                    "hub restart DPD recovery (laptop -> workstation) did not complete within 24s"
                )
            finally:
                proc_logs = {}
                # Tear down edge peers before the hub so shutdown order stays deterministic.
                for role_name in ("workstation", "laptop"):
                    pr = procs.get(role_name)
                    if pr is not None:
                        pr.terminate()
                for role_name in ("workstation", "laptop"):
                    pr = procs.get(role_name)
                    if pr is not None:
                        out, _ = pr.communicate(timeout=5)
                        proc_logs[role_name] = out or ""
                if "imrl" in procs:
                    procs["imrl"].terminate()
                    out, _ = procs["imrl"].communicate(timeout=5)
                    proc_logs["imrl"] = out or ""
                for role_name, nh in node_homes.items():
                    assert not (nh / ".local/share/dotfiles/wg/runtime-config.json").exists(), role_name
            for node in ("workstation", "laptop"):
                assert not re.search(
                    r"100\.64\.0\.1:\d+.*connection was refused",
                    proc_logs.get(node, ""),
                ), proc_logs.get(node, "")
            for node in ("imrl", "workstation", "laptop"):
                assert "FATAL" not in proc_logs.get(node, ""), proc_logs.get(node, "")
    finally:
        srv.close()
        lap_srv.close()

print(f"ok       Rust dotfiles CLI ({RUST_CLI}): help, doctor --json, loose-key detection, agent status, wg mesh, and completion pass")
