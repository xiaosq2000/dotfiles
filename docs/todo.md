# Outstanding work

What is left to do, most useful first. Nothing here stops a machine from
working. Delete an entry once it is done; git keeps the history.

## Userspace WireGuard mesh via `sing-box`

Checked on 2026-12-04. Add direct UDP WireGuard connectivity from `laptop` (and
optionally `sicc`) to `workstation` anchored on `imrl` over campus LAN or
`dotfiles host vpn`, running entirely in unprivileged userspace via `sing-box`
1.14+ (`with_wireguard`, `with_gvisor`) with zero `lab-infra`, `sudo`, kernel
`wg0`, or `DOCKER-USER` changes. Defer `waypipe` and remote PDF viewers until
the transport layer is deployed.

| Layer | Design decision | Key details |
| --- | --- | --- |
| Mesh data plane (`sing-box`) | Unprivileged `system = false` WireGuard endpoints | Run `imrl` as hub (`listen_port = 28518`, `Linger=yes`), `workstation` as responder (`persistent_keepalive_interval = 25`, `expose_ports = [22]` -> `direct`), and `laptop` as initiator with a local `direct` TCP inbound (`127.0.0.1:28022` -> `workstation` `:22`). Assign RFC 6598 CGNAT `/32` addresses per node so gVisor routes mesh peers over the tunnel instead of an on-link subnet, enforce `(source_ip_cidr, ip_cidr)` pair rules on the hub, and keep `route.auto_detect_interface = false` (`UNCONN 0.0.0.0` UDP socket) so `laptop` roams seamlessly across `vpn0` and campus LAN without restarts. |
| Topology and secret boundary (`chezmoi`) | Public `.chezmoidata/wireguard.toml` + masked local keys | Store only non-secret role, RFC 6598 `/32` address, port, and public-key metadata in `.chezmoidata/wireguard.toml`, resolving the hub endpoint locally via `ssh -G imrl` (matching `.chezmoidata/vpns.toml`). Add `.local/share/dotfiles/wg` to `policy.secrets.masked_dirs` in `.chezmoidata/policy.toml` so host-local `private.key` (`0600`) and rendered `runtime.json` (`0600`) stay unreadable to `agent-jail`, `key-guard.py`, and Codex sandboxes without requiring root. |
| Service and Rust CLI (`cli/src/wg.rs`) | Independent `wg.service` sharing the `sing-box` binary | Manage `private_dot_config/systemd/user/wg.service` (`ExecStart=/usr/bin/env dotfiles host wg run`) via `dotfiles host wg` (`init`, `run`, `status`, `on`, `off`, `restart`), `dotfiles host status`, `dotfiles doctor` (including `Linger=yes` checks on `imrl` and `workstation`), and the TUI. Resolve `~/.local/share/sbc/bin/sing-box` (falling back to `PATH`), generate keys via `sing-box generate wg-keypair`, validate with `sing-box check`, and `exec` `sing-box run`. |
| Daemon boundary and SSH integration | Separate mesh plane + `ssh-tunnel@imrl` TCP fallback | Keep `wg.service` separate from `sbc.service` (both now and when personal `sbc` is rewritten in Rust inside `dotfiles`, where `sbc-tun` should also exclude campus and `100.64.0.0/10` via `route_exclude_address`) so subscription refreshes, route changes, or TUN toggles never sever active SSH sessions. Keep `dotfiles host vpn` (`vpn0`) and `ssh-tunnel@imrl.service` (`workstation-imrl` on `28080`) unchanged; point `laptop`'s `Host workstation` (and `ControlPath none` `workstation-bulk`) to `127.0.0.1:28022` with `HostKeyAlias workstation` under the existing `dotfiles host vpn ensure` match rule. |

Rollout order:

1. **Stage 1 (`chezmoi`)**: Add `.chezmoidata/wireguard.toml`, mask
   `.local/share/dotfiles/wg` in `.chezmoidata/policy.toml`, add
   `private_dot_config/systemd/user/wg.service`, and implement `dotfiles host wg`,
   `dotfiles doctor`, and TUI integration in `cli/`. Verify with
   `mise run cli-check` and `mise run check`.
2. **Stage 2 (bootstrap keys)**: Run `dotfiles sync` and `dotfiles host wg init`
   on `imrl`, `workstation`, and `laptop`, commit their public keys to
   `.chezmoidata/wireguard.toml`, and sync all three hosts.
3. **Stage 3 (cutover and verification)**: Enable `wg.service` on `imrl`,
   `workstation`, and `laptop`, update `workstation` and `workstation-bulk` in
   encrypted `~/.ssh/config` (keeping `workstation-imrl` as TCP fallback), and
   verify off-campus `vpn0` auto-connect, bulk `rsync`, and suspend/roam recovery.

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
