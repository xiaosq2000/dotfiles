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

Daily commands: `dotfiles` (TUI), `dotfiles sync` (reconciles `~` and `/`, prompting `sudo` once if needed), `dotfiles update` (alias for `dotfiles sync --update`), `dotfiles reconcile`, `dotfiles doctor`, `dotfiles upgrade [TARGET|@group] [-n|-y|-i|-x]`, `dotfiles upgrade --recover`, `mise run check`, `mise run app:check`.

## Secrets, vault, and agent sandbox

Encrypted files (`encrypted_private_*.age`) decrypt via `~/.config/chezmoi/key.txt` (backed up in Bitwarden as `chezmoi age identity`; never deployed to `vps`).

- **Fleet trust boundary**: `vault` (`rbw`, `libsecret`) deploys only on solo personal hosts (`workstation`, `laptop`); shared hosts (`imrl`, `sicc`) take `secrets` (`age`, `sops`, `gh`) without a full Bitwarden client.
- **Coding-agent sandbox (`agent-jail`)**: all four agents (`claude`, `codex`, `agy`, `pi`) run under `$HOME`-allowlist `bwrap` (`--unshare-pid`) isolation paired with Linux `Landlock` (TCP `23001` blocked via ABI v4+ and abstract AF_UNIX sockets scoped via ABI v6+), with read-only `.git/{hooks,config}`, host startup/bytecode caches (`.cache/zsh`, `.cache/pre-commit`, `.cache/nvim`) and `PATH` bin dirs protected, and `HERDR_SOCKET_PATH`/`SSH_AUTH_SOCK`/X11/D-Bus denied by default. Opt in with `DOTFILES_JAIL_ALLOW_HERDR=1` (`--allow-herdr`), `DOTFILES_JAIL_ALLOW_SSH=1` (`--allow-ssh`), `DOTFILES_JAIL_ALLOW_X11=1` (`--allow-x11`), or `unjail <agent>`.
- **Scoped agent GitHub auth**: personal `~/.config/gh` is hidden and inherited `GH_TOKEN`/`GITHUB_TOKEN` env vars are stripped. Create a Fine-Grained PAT (`Contents`/`Pull requests`/`Issues` only; no repo deletion, secrets, or keys) and save it to `~/.config/gh-agent/hosts.yml` (mode `0600`, bypassing the hidden system keyring — choose `GitHub.com` -> `HTTPS` -> `Paste an authentication token`, not browser OAuth):

```sh
umask 077 && mkdir -p ~/.config/gh-agent
GH_CONFIG_DIR=~/.config/gh-agent gh auth login --insecure-storage -p https
# Verify hosts.yml directly on the host (point D-Bus at a nonexistent path so gh skips the personal keyring):
DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent GH_CONFIG_DIR=~/.config/gh-agent gh auth status
```

First-time `rbw` setup on personal `vault` hosts (against `bitwarden.com`, skipping `rbw register` causes HTTP 400 bot-detection errors; on GNOME, switch pinentry so the dialog does not grab the pointer while copying the API key):

```sh
rbw config set email <email>
rbw config set pinentry pinentry-curses && rbw stop-agent
rbw register   # personal API key from Bitwarden web vault
rbw login && rbw unlock
chezmoi apply  # fetches key; run once more so encrypted targets deploy
```

Shared hosts (`imrl`, `sicc`) without `vault`: validate and push `~/.config/chezmoi/key.txt` atomically once from a personal host:

```sh
key="$(rbw get "chezmoi age identity")" && printf '%s\n' "$key" | grep -q '^AGE-SECRET-KEY-' && \
  printf '%s\n' "$key" | ssh <host> 'umask 077 && mkdir -p ~/.config/chezmoi && tmp=$(mktemp ~/.config/chezmoi/key.txt.XXXXXX) && cat > "$tmp" && chmod 600 "$tmp" && mv -f "$tmp" ~/.config/chezmoi/key.txt'
```

Key rotation: `age-keygen -o` -> re-encrypt all `encrypted_*` files -> update `ageRecipient` in `.chezmoidata/secrets.toml` and Bitwarden -> `chezmoi init` on every host (keep the old key until all hosts rotate).

## Non-root zsh fallback

On hosts where `chsh` is unavailable (LDAP or non-system zsh), put an interactive-only handoff in untracked `~/.bash_profile` (never `~/.bashrc`, which breaks `scp`/`rsync`/non-interactive jobs):

```sh
case $- in *i*) for _z in "$HOME/.pixi/bin/zsh" /usr/bin/zsh; do [ -z "${NO_ZSH:-}" ] && [ -x "$_z" ] && export SHELL="$_z" && exec "$SHELL" -l; done ;; esac
[ -f "$HOME/.profile" ] && . "$HOME/.profile"
```

## Desktop packages

On Ubuntu desktops, `dotfiles sync` installs six font packages and [Zotero](https://github.com/retorquere/zotero-pkg) through APT. The Zotero source uses a dedicated `Signed-By` key (fingerprint `6B08A8822B395BCA067C88AAEB9B577A1C349BFC`); only the stable `zotero` package is eligible from it. APT handles subsequent system package upgrades.

`dotfiles upgrade @fonts` covers the remaining Fetch fonts. `dotfiles upgrade @zotero` covers only the MCP/CLI bridge. If APT installation is deferred or fails, Fetch retains the corresponding old copies until a successful handoff. Retry with `dotfiles sync`.

`dotfiles fetch status` checks locked font filenames and sizes offline. `dotfiles sync` repairs missing, symlinked, or size-changed files from the locked archive and verifies its SHA-256. The first sync with an older lock records matching local files without downloading; it cannot detect earlier losses or same-size edits.

### Zotero plugins

1. On a new desktop, open Zotero once to create the default profile, close it, then run `dotfiles sync`. First-time downloads require an authenticated GitHub CLI (`gh auth login`). To retry just integrations, use `dotfiles reconcile --domain integrations`.
2. Enable the new plugins under **Tools → Plugins**. Zotero controls updates, disabling and removal. For Extra Meta 0.1.8 or earlier, [download a newer XPI](https://github.com/xiaosq2000/zotero-extra-meta/releases/latest) and use **Install Plugin From File** once, without uninstalling first.

The desktop recommendations in `[zotero_plugins]` in `.chezmoidata/tools.toml` apply once per plugin ID per default profile. Existing plugins (including disabled ones) are adopted without downloads. The profile's `.dotfiles-bootstrap.json` records only completed IDs; removing a recommendation never uninstalls it, and removing a plugin never causes a reinstall. `--no-externals` skips new downloads. Shared preferences still use `user.js`; Zotero's APT package supplies the desktop launcher.

## Dashboard

Run `dotfiles` or preview the checkout with `mise run app:run`. Use `h`/`l` to switch tabs, `j`/`k` to move, `gg`/`G` to jump to the first/last visible row, and `?` for help.

- **Software** shows collections, matching software and details. Use `[` / `]` to focus collections / software; narrow terminals show two panes at a time. `Enter` or `za` toggles a branch, `zM` collapses all, `zR` expands all. `/` searches all software by name, tag, source or status (including `outdated`); `Esc` restores the prior list.
- **Metadata** lives on each software declaration: `tags = { roles = ["formatter", "linter"], ecosystems = ["python"] }`. Only `roles` is required. Use terms from [vocabulary.toml](.chezmoidata/vocabulary.toml). [Collections](.chezmoidata/collections.toml) match any listed value within a dimension and all specified dimensions. Children narrow the parent; headings without rules aggregate their children without duplicates. Tags do not select installs or authorize upgrades. Checkout previews use local metadata against the host inventory.
- **Agents** shows agent configuration, jail checks and skills. Agent packages remain under Software → Development → AI.

## App direction

- **One engine.** `app/` builds `dotfiles` as the single user-facing CLI and TUI (one Rust package today; matching runtime and optional add-ons may share a workspace later). Share logic across the CLI, inline picker, and full-screen TUI. Keep I/O out of rendering; feed background results into the event loop.
- **One build, many profiles.** The same build must serve both a clean source tree and an existing personal setup without forking the app. Keep shared code and templates free of personal host names or private files. Plug optional and personal capabilities in through declared data, namespaced overlays, or small versioned external contracts that pass stable action IDs rather than raw commands.
- **Safety and ownership.** Security checks fail closed (never drop sandboxing, privacy masking, upgrade locks, or prune allowlists). Missing optional prerequisites (`sudo`, desktop, credentials, or add-ons) fail open with clear status and retry steps. Every managed file, service, or state file has one owner; verify a replacement before taking over ownership or cleaning up the old one.
- **Upgrade.** Use only `reconcile.json`’s `upgrade_catalog`. Apply only approved plan items after rechecking the catalog under lock. Retry pending reconciliation with `dotfiles upgrade --recover`. Keep Fetch and Reconcile independent.
- **Releases.** Test by commit SHA without changing the installed version. Batch features into minor releases; reserve patches for fixes. Derive the mise pin, `v0.x.y` tag, and `dotfiles v0.x.y` title from `app/Cargo.toml`. From a reviewed version commit, `mise run app:release -- --publish` verifies both published Linux archives and their checksums before fast-forwarding an unchanged `origin/main` to the tagged commit.

Open personal maintenance items: [docs/todo.md](docs/todo.md). Active refactor plan: [docs/refactor-roadmap.md](docs/refactor-roadmap.md).
