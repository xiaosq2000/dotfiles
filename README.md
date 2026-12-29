# dotfiles

Set up a Linux shell, Neovim, Git and command-line tools with one command.
[chezmoi](https://www.chezmoi.io/) manages the files in your home directory.
The `dotfiles` command installs tools, checks your setup and opens a dashboard.
You don’t need a private repository or any credentials to get started.

## Install

Choose the smallest public profile that fits your machine (each profile composes
focused capability bundles from [.chezmoidata/tools.toml](.chezmoidata/tools.toml)):

| Profile | Use it on | What you get |
| --- | --- | --- |
| `minimal` (default) | A shell account or a small server | `core` bundle: Zsh, Neovim, Git, tmux and core CLI tools. No sudo required. |
| `server` | A development server or WSL | Everything in `minimal`, plus `dev`, `agents` and `research` bundles (compilers, LSPs, coding agents, LaTeX/ML CLIs). No sudo required. |
| `desktop` | A Linux desktop or laptop | Everything in `server`, plus `desktop` and `cjk` bundles (Kitty, Zathura, Zotero, fonts, Fcitx5). System packages and files need sudo (`manageSystem = true`). |

**Back up your existing dotfiles first.** Applying a profile can replace files in
your home directory. Install [chezmoi](https://www.chezmoi.io/install/), then
run the following command, replacing `desktop` with your chosen profile:

```sh
chezmoi init --apply --promptString profile=desktop --promptString theme=rose-pine xiaosq2000
```

To review changes first, omit `--apply`, run `chezmoi diff`, then run
`chezmoi apply` when ready. Open a new terminal after installation. For a
disposable container/sandbox trial or AI-assisted onboarding, see
[AI_ADOPT.md](AI_ADOPT.md).

| Command | What it does |
| --- | --- |
| `dotfiles` | Open the dashboard. |
| `dotfiles sync` | Apply configuration changes and retry unfinished setup. Preview with `--dry-run`; skip system changes with `--no-sudo`. |
| `dotfiles update` | Pull configuration updates and sync. |
| `dotfiles doctor` | Check what works and what needs attention. |
| `dotfiles upgrade` | Review software updates. Use `--dry-run` for a preview. |

## Customize one machine

Keep your changes outside the checkout so you can update without merging files.
For example, to add a Pixi package, create `~/.config/dotfiles/local.toml`:

```toml
[local]
extra_packages = ["htop"]
```

Use `extra_mise` or `extra_downloads` for tools in the [mise](.chezmoidata/mise.toml)
or [download](.chezmoidata/downloads.toml) catalogs. The matching
`exclude_packages`, `exclude_mise` and `exclude_downloads` lists remove optional
items from your selection. Run `dotfiles sync` after editing.

- **Shell:** put aliases in `~/.zshrc.local` or `~/.bashrc.local`. Each shell
  first loads matching `*.zsh` or `*.bash` files from
  `~/.config/dotfiles/shell.d/` in filename order.
- **Download costs:** create the hook directory with
  `(umask 022 && mkdir -p ~/.config/dotfiles/hooks)`. An optional executable at
  `~/.config/dotfiles/hooks/network-cost` can print one JSON object, for example
  `{"status":"metered","label":"Mobile","warning":"Switch to Wi-Fi"}`.
  Use `direct` or `metered`; the warning is optional. The hook runs with a
  limited environment and a two-second timeout. The hook and directories
  through the config directory must be owned by you or root, not symlinks,
  and not writable by group or others. The dashboard shows the route and
  upgrades warn about metered downloads. A missing hook is silent. If a hook
  is unsafe or returns invalid output, `dotfiles doctor` reports why and
  upgrades warn you to verify the connection.

Both paths under `~/.config` use `$XDG_CONFIG_HOME` when set.

## Coding agents

The shell commands for Claude Code, Codex, Antigravity CLI and Pi use
`dotfiles jail`. It uses Bubblewrap and Linux Landlock to limit access to your
home directory, protect Git hooks and configuration, and hide personal
credentials and sockets. If isolation is unavailable, the agent won’t run.
Use `dotfiles doctor` to check prerequisites.

For GitHub access, use a separate fine-grained token limited to the repositories
and permissions the agent needs. Your normal GitHub CLI login is hidden.
To save the token in a file rather than the host keyring, choose **Paste an
authentication token** when prompted:

```sh
(
  umask 077
  mkdir -p ~/.config/gh-agent
  GH_CONFIG_DIR=~/.config/gh-agent gh auth login --hostname github.com --insecure-storage -p https
)
```

Keep `~/.config/gh-agent/hosts.yml` private (mode `0600`). Agents can read it.

## Desktop packages and Zotero

On Ubuntu, `dotfiles sync` installs desktop packages through APT, including
Zotero from a dedicated signed repository. APT handles subsequent updates.
Use `dotfiles upgrade @fonts` for separately downloaded fonts and
`dotfiles upgrade @zotero` for the CLI bridge.

To install recommended plugins, open Zotero once, close it, sign in with
`gh auth login` and run `dotfiles sync`. Enable the plugins under **Tools →
Plugins**. Zotero manages plugin updates and removal. Existing plugins are
left in place. Use `--no-externals` to skip downloads.

## Non-root Zsh fallback

If you can’t change your login shell, add this to `~/.bash_profile`, not
`~/.bashrc`. It leaves non-interactive SSH commands and file transfers alone.

```sh
case $- in
  *i*) if [ -z "${NO_ZSH:-}" ] && [ -x "$HOME/.pixi/bin/zsh" ]; then
         export SHELL="$HOME/.pixi/bin/zsh"
         exec "$SHELL" -l
       fi ;;
esac
[ -f "$HOME/.profile" ] && . "$HOME/.profile"
```

## Dashboard

Run `dotfiles`. Use `h`/`l` to switch tabs, `j`/`k` to move and `?` for help.
Search **Software** with `/`. **Agents** shows sandbox checks and skills.
**Hardware** appears only when providers are selected.

## Advanced: multi-machine private overlay

For several machines, keep concrete `[hosts.*]` definitions (inheriting a public
profile plus `extra_bundles` and host-only facts) and private files in a separate
repository (`data/hosts.toml`, `shared/`, `personal/`, `system/hosts/<host>/`).
See `dotfiles overlay --help` for how to attach it, check its status and edit
files. Host `trust` (`public` / `shared` / `personal`) controls key and overlay
access independently of software bundles; keep keys out of Git. Preview with
`dotfiles sync --dry-run` before applying.

## App direction

- **One engine.** `app/` builds `dotfiles` as the single user-facing CLI and TUI (one Rust package today; matching runtime and optional add-ons may share a workspace later). Share logic across the CLI, inline picker, and full-screen TUI. Keep I/O out of rendering; feed background results into the event loop.
- **One build, many profiles.** The same build must serve both a clean source tree and an existing personal setup without forking the app. Keep shared code and templates free of personal host names or private files. Plug optional and personal capabilities in through declared data, namespaced overlays, or small versioned external contracts that pass stable action IDs rather than raw commands.
- **Safety and ownership.** Security checks fail closed (never drop sandboxing, privacy masking, upgrade locks, or prune allowlists). Missing optional prerequisites (`sudo`, desktop, credentials, or add-ons) fail open with clear status and retry steps. Every managed file, service, or state file has one owner; verify a replacement before taking over ownership or cleaning up the old one.
- **Upgrade.** Use only `reconcile.json`’s `upgrade_catalog`. Apply only approved plan items after rechecking the catalog under lock. Retry pending reconciliation with `dotfiles upgrade --recover`. Keep Fetch and Reconcile independent.
- **Releases.** Test by commit SHA without changing the installed version. Batch features into minor releases; reserve patches for fixes. Derive the mise pin, `v0.x.y` tag, and `dotfiles v0.x.y` title from `app/Cargo.toml`. From a reviewed version commit, `mise run app:release -- --publish` verifies both published Linux archives and their checksums before fast-forwarding an unchanged `origin/main` to the tagged commit.

Active roadmap: [docs/refactor-roadmap.md](docs/refactor-roadmap.md). Feature designs: [docs/designs/remote-visual-workflow.md](docs/designs/remote-visual-workflow.md), [docs/designs/easytier-relay-mesh.md](docs/designs/easytier-relay-mesh.md).
