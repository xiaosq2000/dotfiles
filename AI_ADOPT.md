# Adopting `dotfiles` (Humans & Coding Agents)

This repository is designed to be used directly without forking. Single-machine
users pick one public profile and keep personal tweaks in
`~/.config/dotfiles/local.toml`. Multi-host maintainers attach an optional
encrypted private overlay repository.

## 1. Pick a profile

Public profiles in [.chezmoidata/profiles.toml](.chezmoidata/profiles.toml)
compose focused capability bundles from [.chezmoidata/tools.toml](.chezmoidata/tools.toml):

| Profile | Bundles | System writes (`manageSystem`) | Best for |
| --- | --- | --- | --- |
| `minimal` (default) | `core` | `false` (no sudo) | Shell accounts, jump hosts, small servers |
| `server` | `core`, `dev`, `agents`, `research` | `false` (no sudo) | Linux dev servers, GPU nodes, WSL |
| `desktop` | `core`, `dev`, `agents`, `research`, `desktop`, `cjk` | `true` (opt out before first apply via `DOTFILES_SKIP_SYSTEM=1`) | Linux desktops and laptops |

Optional standalone bundles you can add on private hosts (or inspect in
`tools.toml`): `crypto` (`age`, `sops`), `keyring` (`rbw`, `libsecret-tools`),
and `alma` (sandboxed mobile relay, personal hosts with `manageSystem = true`
only).

## 2. Try it in a disposable environment first

### Option A: Disposable Linux container (Docker or Podman)

```sh
docker run --rm -it ubuntu:24.04 bash -lc '
  apt-get update && apt-get install -y curl git ca-certificates python3
  useradd -m adopter && su - adopter -c "
    sh -c \"\$(curl -fsLS get.chezmoi.io)\" -- -b \"\$HOME/.local/bin\"
    PATH=\"\$HOME/.local/bin:\$PATH\" chezmoi init --apply --promptString profile=minimal --promptString theme=rose-pine xiaosq2000
    PATH=\"\$HOME/.local/bin:\$PATH\" chezmoi status
  "
'
```

*(For a config-files-only smoke check without downloading toolchains, pass `--exclude externals` and `DOTFILES_NO_EXTERNALS=1`.)*

### Option B: Rootless disposable trial (no container daemon)

From a local checkout, run the disposable Bubblewrap (`bwrap --unshare-net`,
hiding your real `$HOME`) trial that tests `minimal`, `server`, `desktop`, and
`local.toml` overrides against a locally compiled `dotfiles` binary without
touching your real home directory:

```sh
DOTFILES_REQUIRE_BWRAP=1 mise run adopt-trial
```

## 3. Install on a real Linux host

Back up existing dotfiles first. Install [chezmoi](https://www.chezmoi.io/install/),
then preview with `chezmoi diff` before applying (`dotfiles` CLI is installed
during the first apply):

```sh
# 1. Initialize without modifying ~ yet (replace `server` with `minimal` or `desktop`)
chezmoi init --promptString profile=server --promptString theme=rose-pine xiaosq2000

# 2. Review planned file changes
chezmoi diff
```

Decide **before your first `chezmoi apply`** whether to allow root/system
changes on `desktop` (`minimal` and `server` never touch `/`):

```sh
# 3a. Rootless / no-sudo apply (skips distro packages and /etc changes on desktop)
DOTFILES_SKIP_SYSTEM=1 chezmoi apply

# 3b. Full apply (allows sudo-backed desktop packages and /etc config on desktop)
chezmoi apply
```

Open a new terminal after installation, then verify health and preview future
syncs with `dotfiles`:

```sh
dotfiles doctor
dotfiles sync --dry-run --no-sudo
```

## 4. Customize without forking (`local.toml`)

Keep machine-specific overrides outside the Git checkout so `dotfiles update`
always fast-forwards cleanly. Create `~/.config/dotfiles/local.toml`:

```toml
[local]
extra_packages = ["htop"]
exclude_mise = ["lazydocker"]
extra_downloads = []
agent_instructions = """
- Prefer `uv run pytest` in Python repositories.
"""

[local.pixi]
# Set cacheDir and detachedEnvironments together on the same filesystem, or leave both empty.
cacheDir = ""
detachedEnvironments = ""
repodataDir = ""
```

Available selection lists in `[local]`: `extra_packages`, `exclude_packages`,
`extra_mise`, `exclude_mise`, `extra_downloads`, `exclude_downloads`.
`local.toml` is strictly allowlisted: under `[policy.overlays.local]`, only
monotonic tightening fields (`secrets.masked_*`, `jail.hide_home_dirs`,
`jail.blocked_tcp_ports`, `repo.unexposed_config_dirs`) are permitted so
`local.toml` can never weaken sandbox isolation. For explicit per-machine
sandbox mounts, use `dotfiles agent jail add-ro` / `add-rw`.

After editing `local.toml`, run `dotfiles sync` (which automatically refreshes
`~/.config/chezmoi/chezmoi.toml` from `local.toml` and applies changes).

Shell drop-ins that never conflict with upstream updates:

- `~/.zshrc.local` or `~/.bashrc.local`
- `~/.config/dotfiles/shell.d/*.zsh` or `*.bash` (sourced in filename order)
- `~/.local/share/dotfiles/personal/shell.d/*.zsh` or `*.bash` (host-only personal tier, isolated from `agent-jail`)
- `~/.config/kitty/kitty.local.conf` and `~/.config/tmux/tmux.local.conf`

## 5. Multi-host private overlay (optional)

If you manage multiple hosts with private SSH/WireGuard configs, host-specific
`pixi` paths, or encrypted notes, keep them in a separate private repository
(`~/.local/share/dotfiles-private`) instead of forking this repo:

- `data/hosts.toml`: `[hosts.<name>]` entries inheriting `profile = "minimal" | "server" | "desktop"` with `extra_bundles`, `exclude_bundles`, `trust = "public" | "shared" | "personal"`, `hostnamePattern`, and `[hosts.<name>.pixi]`.
- `data/tools.toml`: optional private capability bundles (e.g., input remapping or display power controls).
- `shared/` and `personal/`: client-side `age`-encrypted chezmoi source trees decoupled by trust tier.
- `system/bundles/<bundle>/` and `system/hosts/<host>/`: optional root-owned `/etc` overlays for hosts with `manageSystem = true`.

Run `dotfiles overlay --help` to attach, inspect, or edit private overlay files.

## 6. Guidance for AI coding agents assisting adoption

When helping a user adopt or troubleshoot this repository:

1. **Do not fork or edit tracked files for personal tweaks.** Put single-host
   custom packages, exclusions, Pixi paths, and agent instructions in
   `~/.config/dotfiles/local.toml` or `~/.zshrc.local`.
2. **Preview before mutating.** Before the first apply, use `chezmoi diff`.
   Once `dotfiles` is installed, use `dotfiles doctor --json` and
   `dotfiles sync --dry-run --no-sudo` before applying changes.
3. **Never invoke `sudo` unapproved.** Use `DOTFILES_SKIP_SYSTEM=1 chezmoi apply`
   on first install or `dotfiles sync --no-sudo` afterward whenever root changes
   are not explicitly approved.
4. **Respect security boundaries.** Never bypass `dotfiles jail`, weaken
   `~/.config/dotfiles/policy.json`, or store credentials/keys inside a Git
   repository.
5. **Force re-prompting when switching profiles or hosts on an existing config.**
   `promptStringOnce` preserves cached choices unless `--prompt` is passed:
   - Switch public profile (no private overlay):
     `chezmoi init --prompt --promptString profile=<name> --promptString theme=<theme>`
   - Switch to a private host (overlay attached):
     `chezmoi init --prompt --promptString host=<name> --promptString theme=<theme>`
   - Switch from a private host back to a public profile (overlay still attached):
     `chezmoi init --prompt --promptString host= --promptString profile=<name> --promptString theme=<theme>`
