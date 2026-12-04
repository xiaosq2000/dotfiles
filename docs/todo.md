# Outstanding work

What is left to do, most useful first. Nothing here stops a machine from
working. Delete an entry once it is done; git keeps the history.

## WireGuard direct access and remote LaTeX preview

Planned on 2026-12-04. Replace the off-campus `mosh` + reverse-tunnel workflow
and manual PDF `scp` copies with direct L3 WireGuard connectivity between
`laptop` and `workstation` (anchored on `imrl` over campus LAN or
`dotfiles host vpn`), native Wayland Zathura forwarding via `waypipe`, and
Kitty graphics previews over `kitten ssh`.

| Layer | Design decision | Key details |
| --- | --- | --- |
| Network hub (`imrl` / `lab-infra`) | Kernel `wg0` hub with pair-isolated forwarding | Use a dedicated RFC 6598 CGNAT `/24` subnet so it never collides with campus, Docker, or residential/hotspot RFC 1918 ranges. Manage `wg0`, IP forwarding, and `DOCKER-USER` rules in `lab-infra` (`services/wireguard/` + `inventory/wireguard-imrl.sops.yaml`), allowing forwarding only per explicit `(client, desktop)` peer pair so labmates can share the hub while remaining L3-isolated. |
| Personal peers and keys (`chezmoi`) | Host-local root private keys + `dotfiles host wg` | Generate `/etc/wireguard/private.key` (`0600 root:root`) locally on `laptop` and `workstation` so keys never enter Git and stay unreadable to user-space coding agents. Keep public topology metadata in `.chezmoidata/wireguard.toml` and resolve the hub endpoint locally via `ssh -G imrl` (matching `.chezmoidata/vpns.toml`). Route only the WireGuard `/24` (`AllowedIPs`), enable always-on startup, and manage lifecycle/health via `dotfiles host wg` (`init`, `status`, `on`, `off`) and `dotfiles doctor`. Keep `ssh-tunnel@imrl.service` active as a TCP fallback. |
| Display transport (`waypipe` + SSH) | Fixed Wayland socket + automatic `waypipe recon` | Keep interactive `ssh` delegating to `kitten ssh` (preserving remote-CWD splits, `kitty-scrollback.nvim`, and Kitty graphics). Decouple `waypipe` (`-c zstd=3`, lossless) with SSH `RemoteForward` Unix sockets and helpers under `~/.local/libexec/dotfiles/` that keep a fixed `WAYLAND_DISPLAY` and `--control` pipe on `workstation`, running `waypipe recon` on reconnect so long-lived `tmux` and `herdr` Neovim sessions recover Zathura after multi-hour suspend without restarting. |
| Viewers (Zathura + Yazi) | Native Wayland Zathura + existing `yazi.nvim` | Update `dot_local/bin/executable_zathura` to force `GDK_BACKEND=x11` under SSH only when `WAYLAND_DISPLAY` is unset, keeping native Wayland HiDPI rendering and bidirectional SyncTeX over `waypipe`. Declare `wireguard-tools`, `waypipe`, and `poppler-utils` in `.chezmoidata/tools.toml`, and reuse existing `yazi` / `yazi.nvim` (`<localleader>-`) for quick PDF and figure previews instead of adding new Neovim image plugins. |

Rollout order:

1. **Stage 1 (`chezmoi`)**: Add `.chezmoidata/wireguard.toml`, declare
   `wireguard-tools`, `waypipe`, and `poppler-utils` in `.chezmoidata/tools.toml`,
   implement `dotfiles host wg` and `dotfiles doctor` checks in `cli/`, fix
   `dot_local/bin/executable_zathura`, and add the fixed-socket `waypipe recon`
   helpers under `~/.local/libexec/dotfiles/`. Verify with `mise run cli-check`
   and `mise run check`.
2. **Stage 2 (`lab-infra`)**: Add the `services/wireguard/` Ansible role,
   pair-scoped `DOCKER-USER` ACL rules, and SOPS inventory template, then pass
   offline syntax and repository checks.
3. **Stage 3 (deployment)**: Run `dotfiles sync` and `dotfiles host wg init` on
   `laptop` and `workstation`, register their public keys in `lab-infra` and
   deploy `imrl`, point the primary `workstation` host entry in encrypted
   `~/.ssh/config` to its WireGuard address (keeping the reverse-tunnel alias as
   fallback), and verify bidirectional SyncTeX, `<localleader>-` PDF previews,
   and suspend-reconnect recovery.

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
