# Outstanding work

What is left to do, most useful first. Nothing here stops a machine from
working. Delete an entry once it is done; git keeps the history.

## Remote Wayland PDF preview over WireGuard (`waypipe` + Zathura)

Checked on 2026-12-05. The userspace WireGuard mesh (`dotfiles host wg`) is
deployed across `laptop`, `imrl`, and `workstation`. Once `laptop` promotes
`workstation` to default (`dotfiles host wg promote`), layer remote LaTeX PDF
preview on top:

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

## Trust user hooks in Codex on each machine

Codex skips a user hook until it has been trusted, so on every machine that
runs Codex, `key-guard.py` (`PreToolUse`) and `agent-notify.py` (`Stop`) stay
off until trusted (the `key-guard` sandbox profile still guards keys in the
meantime). On each machine, after `dotfiles sync`:

1. Start `codex` and open `/hooks`.
2. Trust both `~/.agents/hooks/key-guard.py` (`PreToolUse`) and
   `~/.agents/hooks/agent-notify.py` (`Stop`).

Machines still to do: laptop, imrl, sicc. Drop a name once done,
and delete this entry when none are left.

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
