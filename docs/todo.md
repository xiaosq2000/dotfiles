# Outstanding work

What is left to do, most useful first. Nothing here stops a machine from
working. Delete an entry once it is done; git keeps the history.

## Remote Wayland PDF preview over WireGuard (`waypipe` + Zathura)

Checked on 2026-12-07. The L3 WireGuard mesh (`dotfiles network wg`,
NetworkManager profile `IMRL Mesh` on kernel `wg0` across `laptop` and
`workstation` via `imrl` hub) is active with `workstation` targeting
`100.64.0.2` directly, and `cli/src/vpn.rs` (`is_busy_ssh_cmdline`) already
ignores `waypipe` SSH helpers. Layer remote LaTeX PDF preview on top:

- **Display transport (`waypipe` + SSH)**: Keep interactive `ssh` delegating to
  `kitten ssh` (preserving remote-CWD splits, `kitty-scrollback.nvim`, and Kitty
  graphics). Decouple `waypipe` (`-c zstd=3`, lossless) with SSH
  `RemoteForward` Unix sockets and helpers under `~/.local/libexec/dotfiles/`
  that maintain a fixed `WAYLAND_DISPLAY` and `--control` pipe on
  `workstation`, running `waypipe recon` on reconnect so long-lived `tmux` and
  `herdr` Neovim sessions survive multi-hour suspend without restarting.
- **Viewers (Zathura + Yazi)**: Update `dot_local/bin/executable_zathura` to
  force `GDK_BACKEND=x11` under SSH only when `WAYLAND_DISPLAY` is unset
  (keeping native Wayland HiDPI rendering and bidirectional SyncTeX over
  `waypipe`), declare `waypipe` and `poppler-utils` in
  `.chezmoidata/tools.toml`, and reuse existing `yazi` / `yazi.nvim`
  (`<localleader>-`) for quick PDF and figure previews.

## Not bugs

- Neovim's Mason installs language servers on a machine without the `dev`
  bundle. That is the intended fallback.
