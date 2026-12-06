# dotfiles

Managed with [chezmoi](https://www.chezmoi.io/). Machine profiles, software bundles, themes, and policies live under `.chezmoidata/`; root-owned files live under `system/`.

## Install

> [!CAUTION]
> Replaces existing dotfiles in `~`. Back up first.

```sh
sh -c "$(curl -fsLS get.chezmoi.io)" -- init --apply xiaosq2000
```

Non-interactive:

```sh
chezmoi init --apply --promptString machine=workstation --promptString theme=rose-pine xiaosq2000
```

Daily commands: `dotfiles` (TUI), `dotfiles sync` (reconciles `~` and `/`, prompting `sudo` once if needed), `dotfiles update` (alias for `dotfiles sync --update`), `dotfiles doctor`, `dotfiles upgrade`, `mise run check`, `mise run cli-check`.

## Secrets & new-machine age key

Encrypted files (`encrypted_private_*.age`) decrypt via `~/.config/chezmoi/key.txt` (backed up in Bitwarden as `chezmoi age identity`; never deployed to `vps`).

First-time `rbw` setup (against `bitwarden.com`, skipping `rbw register` causes HTTP 400 bot-detection errors; on GNOME, switch pinentry so the dialog does not grab the pointer while copying the API key):

```sh
rbw config set email <email>
rbw config set pinentry pinentry-curses && rbw stop-agent
rbw register   # personal API key from Bitwarden web vault
rbw login && rbw unlock
chezmoi apply  # fetches key; run once more so encrypted targets deploy
```

Manual fallback:

```sh
mkdir -p ~/.config/chezmoi && rbw get "chezmoi age identity" > ~/.config/chezmoi/key.txt && chmod 600 ~/.config/chezmoi/key.txt && chezmoi apply
```

Key rotation: `age-keygen -o` -> re-encrypt all `encrypted_*` files -> update `ageRecipient` in `.chezmoidata/secrets.toml` and Bitwarden -> `chezmoi init` on every host (keep the old key until all hosts rotate).

## Non-root zsh fallback

On hosts where `chsh` is unavailable (LDAP or non-system zsh), put an interactive-only handoff in untracked `~/.bash_profile` (never `~/.bashrc`, which breaks `scp`/`rsync`/non-interactive jobs):

```sh
case $- in *i*) for _z in "$HOME/.pixi/bin/zsh" /usr/bin/zsh; do [ -z "${NO_ZSH:-}" ] && [ -x "$_z" ] && export SHELL="$_z" && exec "$SHELL" -l; done ;; esac
[ -f "$HOME/.profile" ] && . "$HOME/.profile"
```

Open personal maintenance items: [docs/todo.md](docs/todo.md).
