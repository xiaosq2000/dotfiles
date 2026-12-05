# Outstanding work

What is left to do, most useful first. Nothing here stops a machine from
working. Delete an entry once it is done; git keeps the history.

## Roll out userspace WireGuard mesh (Stages 2–3)

Stage 1 (`cli-v0.7.0`, `wg.service`, `masked_dirs` closure, `dotfiles host wg`,
`doctor`, and TUI) is implemented. Defer `waypipe` and remote PDF viewers until
the mesh is active and cut over.

After merging and tagging `cli-v0.7.0`:

1. **Sync `imrl` and `workstation`**: run `dotfiles sync --update` on both hosts
   so `~/.local/share/dotfiles/wg` (`0700`) is masked and `dotfiles` `0.7.0` is
   installed.
2. **Bootstrap and enable canary on `laptop`**: run
   `dotfiles sync --update && dotfiles host wg bootstrap && dotfiles host wg on`
   (collects public keys over SSH while private keys remain local, encrypts
   `topology.toml` via `chezmoi`, enables `wg.service` on `imrl` and
   `workstation`, pins `workstation`'s host key, and writes `canary`
   `~/.ssh/config.d/10-dotfiles-wg.conf`). Commit and push the encrypted
   `private_dot_config/dotfiles/private_wireguard/encrypted_private_topology.toml.age`.
3. **Dual-path acceptance and promote**: validate `ssh -o ControlPath=none workstation-wg`
   alongside `workstation-imrl` on campus LAN, off-campus `vpn0` auto-connect,
   bulk `rsync`, `sbc` route switches, and `imrl` `wg.service` restart (~15 s
   recovery), then run `dotfiles host wg promote` on `laptop` (revert anytime
   with `dotfiles host wg demote` or `dotfiles host wg off`).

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
