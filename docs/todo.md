# Outstanding work

What is left to do, most useful first. Nothing here stops a machine from
working. Delete an entry once it is done; git keeps the history.

## Userspace WireGuard mesh via `sing-box`

Checked on 2026-12-04. Add direct UDP WireGuard connectivity from `laptop` to
`workstation` anchored on `imrl` over campus LAN or `dotfiles host vpn`, running
entirely in unprivileged userspace via `sing-box` 1.14+ (`with_wireguard`,
`with_gvisor`) with zero `lab-infra`, `sudo`, kernel `wg0`, or `DOCKER-USER`
changes. Defer `waypipe` and remote PDF viewers until the transport layer is
deployed.

| Layer | Design decision | Key details |
| --- | --- | --- |
| Mesh data plane (`sing-box`) | Unprivileged `system = false` endpoints with explicit per-hop rules | Set `mtu = 1280` (zero fragmentation inside `vpn0` ESP/TLS), `route.auto_detect_interface = false`, and explicit default-reject `route` rules on all three hosts. Assign RFC 6598 CGNAT `/32` addresses per peer: `imrl` hub (`listen_port = 28518`, `Linger=yes`) allows only `inbound = ["wg"]` + `laptop` `/32` -> `workstation` `/32` `TCP/22` back to `wg`; `workstation` (`Linger=yes`, `persistent_keepalive_interval = 25`) allows only `inbound = ["wg"]` + `hub` `/32` -> rewritten `127.0.0.1/32` `TCP/22` to `direct`, plus a lightweight periodic in-tunnel probe to `hub` `/32` so WireGuard dead-peer detection (~15 s) triggers immediate re-handshake after a hub restart instead of waiting for `RekeyAfterTime` (~120 s); `laptop` exposes a local `direct` TCP inbound (`127.0.0.1:28022` -> `workstation` `/32:22`). |
| Encrypted topology and secret boundary (`chezmoi`) | Age-encrypted `topology.toml` + closed-loop `masked_dirs` | Store peer `/32` addresses, UDP port, and WireGuard public keys in `private_dot_config/dotfiles/private_wireguard/encrypted_private_topology.toml.age` (`~/.config/dotfiles/wireguard/topology.toml`, `0600`), adding `private_dot_config/dotfiles/private_wireguard/` to `policy.repo.protected_source_dirs` and `.config/dotfiles/wireguard` to the no-key block of `.chezmoiignore`, while reusing `DOTFILES_VPN_AUTO=0` `ssh -G imrl` endpoint resolution. Add `.local/share/dotfiles/wg` to `policy.secrets.masked_dirs`, pre-create it (`0700`) in `run_after_85-user-units.sh.tmpl` before `agent-reconcile.py` runs, wire `key-guard.py` and `agent-reconcile.py` to consume `masked_dirs` / `masked_files` dynamically, and redact `private_key` values from `sing-box` `check`/`run` stderr before logging. |
| Service and Rust CLI (`cli/src/wg.rs`) | Independent `wg.service` sharing the `sing-box` binary | Manage `private_dot_config/systemd/user/wg.service` (`ExecStart=/usr/bin/env dotfiles host wg run`) via `dotfiles host wg` (`init`, `run`, `status`, `on`, `off`, `restart`), `dotfiles host status`, `dotfiles doctor` (reporting underlying route, hub reachability, end-to-end WG SSH probe, and `Linger=yes` on `imrl` and `workstation`), and the TUI. Keep `wg.service` independent from `sbc.service` (now and when personal `sbc` is rewritten in Rust inside `dotfiles`) so subscription refreshes, route changes, or TUN toggles never sever active SSH sessions. |
| Local SSH drop-in and TCP fallback | `laptop`-local `~/.ssh/config.d/` + `ssh-tunnel@imrl` fallback | Keep `dotfiles host vpn` (`vpn0`) and `ssh-tunnel@imrl.service` (`workstation-imrl` on `28080`) unchanged. Manage `~/.ssh/config.d/10-dotfiles-wg.conf` locally on `laptop` (`workstation-wg` first, then `workstation` and `ControlPath none` `workstation-bulk` -> `127.0.0.1:28022` with `HostKeyAlias workstation` once `workstation`'s host key is pinned in `known_hosts`), removing the drop-in on `wg off` so disabling `wg` never leaves dead loopback aliases or triggers `ssh-tunnel@imrl` restarts on other hosts. Include WG host aliases in `laptop`'s `dotfiles host vpn ensure` match rule while continuing to probe the campus endpoint directly. |

Rollout order:

1. **Stage 1 (`chezmoi` + CLI release)**: Close the `masked_dirs` loop across
   `.chezmoidata/policy.toml`, `key-guard.py`, `agent-reconcile.py`, and
   `run_after_85-user-units.sh.tmpl`; add encrypted `topology.toml` support,
   `wg.service`, and `dotfiles host wg` / `doctor` / TUI in `cli/`; verify with
   `mise run cli-check` and `mise run check`; then tag a `cli-v*` release and
   bump `[mise.dotfiles-cli]` in `.chezmoidata/mise.toml`.
2. **Stage 2 (guarded key bootstrap)**: Run `dotfiles sync` on `imrl`,
   `workstation`, and `laptop` so `~/.local/share/dotfiles/wg` (`0700`) is
   masked before any key exists, run `dotfiles host wg init` on each host,
   save public keys into encrypted `topology.toml` via `chezmoi add --encrypt` /
   `chezmoi re-add`, and sync all three hosts.
3. **Stage 3 (dual-path acceptance and cutover)**: Verify `Linger=yes` on
   `imrl` and `workstation`, enable `wg.service` on all three hosts, pin
   `HostKeyAlias workstation` in `laptop` `known_hosts`, validate fresh
   `ControlPath none` connections over both `workstation-wg` and
   `workstation-imrl` across campus LAN, off-campus `vpn0` auto-connect, bulk
   `rsync`, and hub-restart recovery, then promote `workstation` /
   `workstation-bulk` in `10-dotfiles-wg.conf`.

## Trust user hooks in Codex on each machine

Codex skips a user hook until it has been trusted, so on every machine that
runs Codex, `key-guard.py` (`PreToolUse`) and `agent-notify.py` (`Stop`) stay
off until trusted (the `key-guard` sandbox profile still guards keys in the
meantime). On each machine, after `dotfiles sync`:

1. Start `codex` and open `/hooks`.
2. Trust both `~/.agents/hooks/key-guard.py` (`PreToolUse`) and
   `~/.agents/hooks/agent-notify.py` (`Stop`).

Machines still to do: laptop, imrl, sicc. Drop a name once done,
and delete this entry when none are left. See [secrets.md](secrets.md).

## Finish the laptop's move to dotfiles-fetch

The laptop runs the dotfiles-fetch copies of kitty, Zotero, `tre` and the
fonts, and its dock, default terminal and `zotero://` handler name the
`dotfiles-*.desktop` launchers. Three things are left:

1. Quit every window of the old kitty, start kitty from the dock, then delete
   `~/.local/kitty.app`, its links `~/.local/bin/kitty` and
   `~/.local/bin/kitten`, and `kitty.desktop` and `kitty-open.desktop` in
   `~/.local/share/applications`. Run
   `update-desktop-database ~/.local/share/applications` afterwards. Shells in
   a kitty started from the old copy take `TERMINFO` and the shell integration
   from `~/.local/kitty.app`, so restart before deleting it.
2. Run `sudo rmdir /opt/zotero`. Zotero 9.0.6 was there; its files are gone,
   but the empty directory needs root to remove.
3. Once Zotero 10.0.3 has opened the library and works, delete
   `~/Zotero/zotero.sqlite.before-zotero-10`. It is the database as 9.0.6 left
   it, kept because opening the library upgrades the database and 9.0.6 may
   not read it afterwards.

## Not bugs

- Neovim's Mason installs language servers on a machine without the `dev`
  bundle. That is the intended fallback.
