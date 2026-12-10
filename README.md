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

## Secrets, vault, and agent sandbox

Encrypted files (`encrypted_private_*.age`) decrypt via `~/.config/chezmoi/key.txt` (backed up in Bitwarden as `chezmoi age identity`; never deployed to `vps`).

- **Fleet trust boundary**: `vault` (`rbw`, `libsecret`) deploys only on solo personal hosts (`workstation`, `laptop`); shared hosts (`imrl`, `sicc`) take `secrets` (`age`, `sops`, `gh`) without a full Bitwarden client.
- **Coding-agent sandbox (`agent-jail`)**: all four agents (`claude`, `codex`, `agy`, `pi`) run under `$HOME`-allowlist `bwrap`/`Landlock` isolation with read-only `.git/{hooks,config}`, TCP `23001` blocked, and `HERDR_SOCKET_PATH`/`SSH_AUTH_SOCK`/D-Bus denied by default. Opt in with `DOTFILES_JAIL_ALLOW_HERDR=1` (`--allow-herdr`), `DOTFILES_JAIL_ALLOW_SSH=1` (`--allow-ssh`), or `unjail <agent>`.
- **Scoped agent GitHub auth**: personal `~/.config/gh` is hidden from jailed agents. Create a Fine-Grained PAT (`Contents`/`Pull requests`/`Issues` only; no repo deletion, secrets, or keys) and sign in once:

```sh
GH_CONFIG_DIR=~/.config/gh-agent gh auth login
```

First-time `rbw` setup on personal `vault` hosts (against `bitwarden.com`, skipping `rbw register` causes HTTP 400 bot-detection errors; on GNOME, switch pinentry so the dialog does not grab the pointer while copying the API key):

```sh
rbw config set email <email>
rbw config set pinentry pinentry-curses && rbw stop-agent
rbw register   # personal API key from Bitwarden web vault
rbw login && rbw unlock
chezmoi apply  # fetches key; run once more so encrypted targets deploy
```

Shared hosts (`imrl`, `sicc`) without `vault`: push `~/.config/chezmoi/key.txt` once from a personal host:

```sh
rbw get "chezmoi age identity" | ssh <host> 'umask 077 && mkdir -p ~/.config/chezmoi && cat > ~/.config/chezmoi/key.txt'
```

Key rotation: `age-keygen -o` -> re-encrypt all `encrypted_*` files -> update `ageRecipient` in `.chezmoidata/secrets.toml` and Bitwarden -> `chezmoi init` on every host (keep the old key until all hosts rotate).

## Non-root zsh fallback

On hosts where `chsh` is unavailable (LDAP or non-system zsh), put an interactive-only handoff in untracked `~/.bash_profile` (never `~/.bashrc`, which breaks `scp`/`rsync`/non-interactive jobs):

```sh
case $- in *i*) for _z in "$HOME/.pixi/bin/zsh" /usr/bin/zsh; do [ -z "${NO_ZSH:-}" ] && [ -x "$_z" ] && export SHELL="$_z" && exec "$SHELL" -l; done ;; esac
[ -f "$HOME/.profile" ] && . "$HOME/.profile"
```

Open personal maintenance items: [docs/todo.md](docs/todo.md).
