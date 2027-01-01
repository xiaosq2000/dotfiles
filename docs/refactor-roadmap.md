# One dotfiles for a new researcher and an existing installation

Checked on 2026-12-28. Release baseline: `v0.24.0` (M7.1–M7.2 + M6 security hardening; M7.3 planned, M7.4 deferred).

**Target model:** one full-featured public `dotfiles` distribution (engine + generic Linux/researcher environment) that neither new users nor the maintainer ever fork. Single-machine users customize via `~/.config/dotfiles/local.toml`; multi-host maintainers attach one client-side encrypted private overlay (`dotfiles-private`) split into two cryptographic trust tiers (`shared/` and `personal/`).

This is a working plan, not installation instructions. Update it as milestones land. Follow [App direction](../README.md#app-direction) and [repository rules](../AGENTS.md).

## Implementation status

| Area | Change | What is in place |
| --- | --- | --- |
| Core boundaries | `#41` | `infra.rs`, `platform/linux.rs`, rendered `context.json`, `[policy.overlays.*]`, declarative host roles. EasyTier Mesh Phase 3B retired `wg` and `underlay.rs`. |
| TUI cards & topology | `#42`, `#43` | `ControlCard`, dynamic `Hardware` tab (hidden when empty), 3-tier `topology.rs`, fleet-name check on `ui.rs` and `topology.rs`. |
| Software & plugins | `#45`, `#46`, `#47` | Consolidated `mise` catalog, native Neovim `vim.pack`, Software collections and a separate `Agents` tab. |
| Dual-profile baseline | `#49`, M1 | Templates and runtime decoupled from personal/repo-dev files; `tests/fixtures/clean_sample/` and `mise run dual-profile` verify the same binary on a rootless clean sample and an isolated existing profile. |
| Hardware providers | `#52`, `#53` (M2) | External `hardware.d/` v1 provider engine and five standalone providers (`battery`, `dgpu`, `refresh`, `keymap`, `logid`); built-in fallbacks retired. |
| Sync, locks & handoff | `#54`–`#57` (M3, `v0.18.1`) | Scoped reconcile, 5-state user UX, single-pass keyless/unlock sync, Writer Gate lock (`U → R → D`), proof-based handoffs, `initramfs` recovery, companion boundary. |
| Shared runtime & archive | `#58`, `#59` (M4, `v0.19.0`) | One Cargo package, `provider_exec.rs`, passive SSH guards, matched `dotfiles` + `libexec/dotfiles/` release archives with fail-closed cold-start verification. |
| Native jail & modular TUI | `#64`–`#67` (M5, `v0.20.0`–`v0.21.0`) | Offline theme packs + Rust activator, native Rust `agent-jail` (`bwrap` + Landlock), modular TUI page/widget architecture, persistent jail defaults CLI/TUI control plane. |
| Overlay & public split | `#68`–`#71` (M6, `v0.23.1`) | `fleet.json`, `local.toml`, `chezmoi.toml [data]` overlays, native two-tier `dotfiles overlay`, dual post-quantum Age keys (`mlkem768x25519`), stacked `system/` with offline freeze, three public profiles (`minimal`, `server`, `desktop`), generic `shell.d` + `network-cost` hook, and full-repo leak/ciphertext guards. |
| Orthogonal model & adoption | **M7.1–M7.2 (`v0.24.0`)** | Orthogonal `profiles` / `bundles` / `trust` / `hosts` model, focused capability bundles (`core`, `crypto`, `keyring`, `dev`, `agents`, `research`, `desktop`, `cjk`, `alma`), single `manageSystem` gate, bundles-only `hardware_providers`, settled clean-history decision, [AI_ADOPT.md](../AI_ADOPT.md), and offline disposable sandbox trial (`mise run adopt-trial`). |
| Adoption & first-run UX | **M7.3 (planned)** | Public single-host TUI landing fix (`Software` default, hide empty `Machines`, `local.toml` opt-out hints), adoption-time `local.apps.<name> = "external"` (`nvim`/`tmux`/`kitty`/`git`), zero-fork `dot_zshrc` alias fix, Day-1+ `dotfiles init` wizard, product-homepage `README.md` + `docs/` split + reproducible Ratatui PNG screenshots, 15 s Fast Trial container + zero-`mise` `scripts/try.sh`, and 4-step guardrailed [AI_ADOPT.md](../AI_ADOPT.md). |
| Productization & handoff | **M7.4 (deferred)** | Runtime proof-based binary/download/service handoff for `local.apps.<name> = "external"`, signed release manifest verification (beyond `SHA256SUMS`), and standalone `dotfiles demo` subcommand. |

## Architecture decisions (settled)

- **Two dotfiles repositories, zero forks (no `Starter` repo):** keep `app/` and the full generic environment in one public `dotfiles` repo so engine/template contracts stay atomic and every user upgrades cleanly via `git pull --ff-only` / `dotfiles update`. Personal data lives in a separate private overlay repo (`dotfiles-private`).
- **Keep generic hardware and networking in public `dotfiles`:** `mesh`, `vpn`, `alma`, and the five `hardware.d/` providers stay in public `dotfiles` as data-activated optional capabilities after removing personal constants (no `ext-labnet` repo and no speculative `fleet.d/` / `doctor.d/` / `ext/` IPC splits).
- **Keep external ops tools independent:** external VPN/proxy/VPS managers remain separate repositories; `dotfiles` removes hardcoded references to their internal paths or route names.
- **Zero-trust remote, two cryptographic tiers:** treat even a private GitHub repo as untrusted for plaintext secrets. Never commit root private keys (`shared` Age key, `personal`/SOPS Age keys, signing keys, SSH private keys) to any Git repo; store them in a password manager (e.g., `rbw`) and `0600` local files on authorized solo devices.

## What belongs where

| Layer | Location | Provides | Can change without |
| --- | --- | --- | --- |
| **Public `dotfiles`** | `~/.local/share/chezmoi` (public Git, unmodified `main`) | Rust CLI/TUI engine (`app/`), matched runtime, full generic shell/Neovim/terminal/theme/skill environment, generic `agent-jail`, de-personalized optional `hardware.d/` & networking, generic host profiles (`minimal`, `server`, `desktop`). | Touching any user's personal inventory or secrets. |
| **Local overrides** | `~/.config/dotfiles/local.toml` + native drop-ins (`~/.zshrc.local`, `kitty.local.conf`, `tmux.local.conf`) | Single-machine customization (`extra_*`/`exclude_*` tools, custom `pixi` paths, personal model routing) with zero Git fork or second repo. | Creating merge conflicts on `dotfiles update`. |
| **Private overlay (`dotfiles-private`)** | `~/.local/share/dotfiles-private` (private Git + client-side encryption) | Personal `data/*.toml` overlays (`data/hosts.toml`, private capability bundles, policy/model overrides, private `AGENTS` snippet), host-specific `system/hosts/<host>/`, plus two encrypted tiers: `shared/` and `personal/`. | Forking `dotfiles` or leaking private topology publicly. |
| **Root keys & external ops code** | Password manager (`rbw`) + local `0600` files; separate project repos | Root private keys and standalone infrastructure tools (e.g., VPS/proxy managers). Encrypted ops inventories (such as SOPS YAML) sync via `dotfiles-private/personal/` double-wrapped with the `personal` Age key. | Coupling shell dotfiles to infrastructure releases or exposing root keys to Git. |

## Four trust zones

Security boundaries follow who can read the host's RAM/disk, not `.chezmoiignore` alone:

| Trust zone | Hosts / context | Keys held | Sync path | Visible assets |
| --- | --- | --- | --- | --- |
| **`public`** | Public edge / VPS | None | Public `dotfiles` only | Base generic terminal environment only. |
| **`shared`** | Multi-tenant / shared servers (third-party root exists) | `shared` Age key only | Read-only deploy key; `dotfiles update` | Public base + `shared/` (SSH aliases, lab storage/scheduler notes). Mathematically unable to decrypt `personal/`. |
| **`personal`** | Solo owned devices (full-disk encryption, sole root) | `shared` + `personal` Age keys (backed up in `rbw`) | Read-write; `dotfiles update` | Everything, including `personal/` (double-wrapped SOPS ops inventories, VPS recovery runbooks, host-specific `system/`). |
| **`agent-jail`** | Sandboxed coding agents (`bwrap` + Landlock) | None | Read-only minimal projection | Workspace + allowlisted toolchains + minimal per-host `context.json` + `shared`-tier compute notes only. Never sees `personal/` recovery/ops docs or full multi-host topology. |

## Completed milestones (M1–M5)

### M1 — Dual-profile baseline (completed, `#49`)

- `tests/fixtures/clean_sample/` and `mise run dual-profile` run the same compiled `dotfiles` binary against a rootless clean profile (no `sudo`, no desktop, no user systemd bus, no `app/` checkout) and an isolated copy of an existing profile, backed by Rust dual-snapshot TUI tests.
- [check_repo_invariants.py](../tests/check_repo_invariants.py) checks every tracked path and text file, including tests and documentation.

### M2 — External hardware providers (completed, `#52`–`#53`)

- All five hardware controls (`battery`, `dgpu`, `refresh`, `keymap`, `logid`) run through external `hardware.d/` v1 providers; built-in fallbacks and `DOTFILES_HARDWARE_BUILTIN` are retired.
- CLI and TUI share action dispatch via [provider_exec.rs](../app/src/provider_exec.rs) and [ControlCard](../app/src/tui/cards.rs) with 2 s probe deadlines, strict permission checks, and passive/write separation, verified by [check_hardware_providers.py](../tests/check_hardware_providers.py).

### M3 — Interrupt-safe sync and recovery (completed, `#54`–`#57`, `v0.18.1`)

- All user surfaces (`dotfiles sync`, `dotfiles doctor`, TUI Safety) project domain state into five user-facing states (`Ready`, `Pending`, `Not selected`, `Unsupported`, `Failed`) with no `reconcile` jargon.
- Enforces scoped execution (`effective_scope = trigger ∩ requested`), Writer Gate lock ordering (`U → R → D`), single-pass keyless/unlock key fetch, proof-based handoffs (`Deselect`/`Replace`/`Transfer`), `# initramfs-sha256:` tracking, and declarative companion ownership.

### M4 — Matched engine and runtime archive (completed, `#58`–`#59`, `v0.19.0`)

- Single Cargo package staging `<prefix>/dotfiles` + `<prefix>/libexec/dotfiles/` + `RUNTIME_VERSION`; verified by [check_release.py](../tests/check_release.py).
- Missing, unsafe, or version-mismatched runtimes fail closed before writes; thin non-root installs bootstrap the exact pinned archive via `SHA256SUMS` in private temporary storage.

### M5 — Native Rust sandbox and modular TUI (completed, `#64`–`#67`, `v0.20.0`–`v0.21.0`)

- [app/src/jail/](../app/src/jail/) replaces Python `agent-jail` with native Rust `bwrap` + Landlock enforcement, verified by [check_agent_jail.py](../tests/check_agent_jail.py).
- [app/src/tui/pages/](../app/src/tui/pages/) and [app/src/tui/widgets/](../app/src/tui/widgets/) modularize the TUI; [app/src/jail/overrides.rs](../app/src/jail/overrides.rs) shares persistent jail defaults across CLI, doctor, and TUI.

## Active & upcoming milestones (M6–M7)

### M6 — Zero-fork overlay, two-tier trust split, and publicization (completed, `#68`–`#71`, `v0.23.0`)

Keep the trust bundles until M7. Select hardware and host-specific system files only through private data.

#### M6 PR 1A — Truthful `dry-run`, sandbox boundaries, and fail-closed policy (completed, `#68`)

1. **Truthful `sync --dry-run` & connectivity safety:**
   - Have [app/src/cli/commands.rs](../app/src/cli/commands.rs) always render a candidate `reconcile.json` for `dotfiles sync --dry-run` rather than reusing the old deployed file.
   - Surface planned VPN/WireGuard `restart`/`stop`/`off` actions in [app/runtime/reconcile/user_services.py](../app/runtime/reconcile/user_services.py) dry-run output, and never auto-restart already-active network services when `reconcile-state.json` is missing or unreadable (`Pending` instead).
2. **Narrow `.config/dotfiles` sandbox exposure & physically separate `personal/`:**
   - Replace the broad `.config/dotfiles` entry in `policy.jail.home_ro_dirs` with `.config/dotfiles/themes` plus explicit `home_ro_files` (`env.sh`, `context.json`, `policy.json`), keeping `reconcile.json`, `mosh-pixi-hosts`, `downloads.json`, `wireguard/`, and host-only fleet data outside the agent mount.
   - Remove `.config/chezmoi/chezmoi.toml` from `home_ro_files`, add `.config/dotfiles/wireguard`, `.config/dotfiles/fleet.json`, `.config/chezmoi/chezmoi.toml`, `.config/chezmoi/personal.key`, `.config/dotfiles/local.toml`, and `.local/share/dotfiles-private` to mandatory protected roots, and strip Age/SOPS credential env vars inside `agent-jail`.
   - Place `personal/` recovery and ops docs under `~/.local/share/dotfiles/personal/` (outside `.agents/` and all sandbox mounts, preventing post-start directory leak windows); extend [app/src/tui/docs.rs](../app/src/tui/docs.rs) to also scan it for host TUI operators.
3. **Isomorphic single-host `context.json` + `0600` `fleet.json`:**
   - Trim `~/.config/dotfiles/context.json` to the active machine's sanitized spec plus theme/bundle catalogs (zero sibling hosts, `vpns`, or `wireguard`).
   - Render full `machines` / `vpns` / `wireguard` to `0600` `~/.config/dotfiles/fleet.json`; have [app/src/infra.rs](../app/src/infra.rs) overlay readable `fleet.json` (only those fleet fields) onto the same `ChezmoiData` struct, and never fall back to live `chezmoi data` inside `agent-jail`.
4. **Fail-closed `load_policy()`:**
   - Return `Result<PolicyFile>` from `load_policy()` in [app/src/jail/policy.rs](../app/src/jail/policy.rs) (and align [app/runtime/alma-server-sandbox](../app/runtime/alma-server-sandbox)): fall back to defaults only when no `--policy` flag was passed and the default file is truly `ENOENT` (excluding dangling symlinks); reject corrupt JSON, invalid schema/ports, and `home_ro_files` paths overlapping protected roots. Keep `dotfiles doctor` distinguishing missing default policy from invalid policy.

#### M6 PR 1B — Native `chezmoi.toml [data]` overlays, `local.toml`, and unified selection (completed, `#69`)

1. **Zero-symlink data overlay via `.chezmoi.toml.tmpl` (`[data]`):**
   - Have [.chezmoi.toml.tmpl](../.chezmoi.toml.tmpl) read optional `~/.local/share/dotfiles-private/data/*.toml` and `~/.config/dotfiles/local.toml` directly (`stat` + `include` + `deepCopy`/`mustMergeOverwrite`) and write the merged overlay tables into `0600` `~/.config/chezmoi/chezmoi.toml` (`[data]`). The public repo `.chezmoidata/` stays untouched (no symlinks, no dangling-symlink crashes in `agent-jail` or bare `chezmoi`, and `chezmoi.toml` retains last-known-good `[data]` when the private repo is offline).
   - Enforce a strict allowlist on `~/.config/dotfiles/local.toml` before merging (`[local]`, `[agents.overlays.local.*]`, `[policy.overlays.local.*]` only — `local.toml` cannot alter `machines.*.trust`, `system_policy`, or `policy.jail`).
2. **Forward-compatible `local.toml`, unified selection, and `effective_pixi`:**
   - Support `[local]` (`extra_packages`, `exclude_packages`, `extra_mise`, `exclude_mise`, `extra_downloads`, `exclude_downloads`, `agent_instructions`), `[local.pixi]`, and M7-reserved `[local.apps]` (validated and passed through without side effects).
   - Extend [.chezmoitemplates/software-selection](../.chezmoitemplates/software-selection) and consolidate Rust's duplicated bundle loops (`doctor.rs`, `herdr.rs`, `tui/software.rs`) into `ChezmoiData::effective_selection()` in [app/src/model.rs](../app/src/model.rs); reject excludes that break bootstrap or active service dependencies (`mise`, `dotfiles`, `chezmoi`, `alma-server` when `alma = true`).
   - Compute one `effective_pixi` shared across [pixi/config.toml.tmpl](../private_dot_config/pixi/config.toml.tmpl), [policy.json.tmpl](../private_dot_config/dotfiles/policy.json.tmpl), [reconcile.json.tmpl](../private_dot_config/dotfiles/reconcile.json.tmpl), and [toolchain.py](../app/runtime/reconcile/toolchain.py).
3. **Agent overlays, modular `AGENTS.md`, and authoritative `vpns_config` digest:**
   - Extend [.chezmoitemplates/agent-reconcile.py](../.chezmoitemplates/agent-reconcile.py) to merge `[agents.overlays.*]` with `"local"` explicitly ordered last (`'l' < 'p'`).
   - Convert `private_dot_agents/AGENTS.md` to `AGENTS.md.tmpl` concatenating plain-text agent-safe base + optional overlay/`local` instructions (no nested template execution).
   - Hash the single authoritative `vpns.toml` file (private override when present, else public base) for `digests.vpns_config` in [reconcile.json.tmpl](../private_dot_config/dotfiles/reconcile.json.tmpl) and preserve `digests.system_tree` for raw `chezmoi apply` onchange triggers.

#### M6 PR 1C — Native multi-source `chezmoi` `overlay` (2 keys) and stacked `system/` (completed, `#70`)

1. **`dotfiles overlay` CLI & pre-apply refresh (`app/src/overlay.rs`):**
   - Implement `dotfiles overlay attach|status|edit|add|chezmoi` as thin wrappers around `~/.local/share/dotfiles-private` and native `chezmoi -S <tier>` invocations.
   - During `dotfiles sync`, refresh `chezmoi.toml` via `chezmoi init` when `local.toml` or an attached, readable private repo's `data/*.toml` changed (skipping `init` if an attached private repo is offline so last-known-good `[data]` is preserved). On `dotfiles sync --update`, `git pull --ff-only` the private repo (fail-open to `Pending` when offline).
   - Route private write paths (retired `wg.rs`, TUI edit hints/actions) to the owning overlay source when attached instead of writing private files back to public `dotfiles`.
2. **Native multi-source `overlay` reconcile domain & two-key bootstrap:**
   - Keep `~/.config/chezmoi/key.txt` as the `shared` Age key and add `~/.config/chezmoi/personal.key` for `personal` (two keys total, zero transitional third identity). Only `personal` (`vault`) hosts bootstrap keys via `rbw`; `shared` hosts never sign into personal Bitwarden.
   - Add `app/runtime/reconcile/overlay.py` (`secrets → overlay → system → toolchain → skills → integrations → user-services`), treating `dotfiles-private/shared/` and `dotfiles-private/personal/` as standard `chezmoi` source trees with generated per-tier config (`umask = 0o022`, minimal `[data]`, `useBuiltinAge = true`), independent `--persistent-state` (`~/.local/state/dotfiles/overlay/{shared,personal}.boltdb`), and `--less-interactive --error-on-conflict --no-tty`. Re-verify public `chezmoi verify` after overlay applies; skip missing repos or keys (`Not selected` / `Pending`) without pruning deployed targets.
3. **Three-tier `system/` stacking with offline freeze:**
   - Extend [app/runtime/reconcile/system.py](../app/runtime/reconcile/system.py) and [app/src/doctor.rs](../app/src/doctor.rs) to stack `public/system/<bundle>` < `private/system/bundles/<bundle>` < `private/system/machines/<machine>` under `/var/lib/dotfiles/managed-system-files` (avoiding bundle/machine name collisions), writing `# system-roots:` across manifest writes. If an attached private repo or its `system/` tree is unavailable/unreadable, freeze the entire `system` domain (`Pending`: no install, overwrite, prune, or reload).
4. **Tests:** add offline coverage across `base only`, `base + local.toml`, and `base + two-tier private overlay` (verifying truthful `dry-run`, `shared` hosts skipping `personal/` cleanly, offline private repos preserving `~` and `/`, and corrupt `policy.json` failing closed).

#### M6 PR 2 — Private overlay and live cutover (operator verification)

Keep machine profiles, hardware bundles, network settings and agent preferences
in private data. Encrypt shared and personal files separately. Validate each
host with `dotfiles sync --dry-run` before applying. The public checks do not
verify live migrations or access to the private repository.

#### M6 PR 3 — Public profiles and repository checks (completed, `#71`)

- `minimal` is the default; `server` adds development tools and `desktop` adds GUI software. `container` is reserved for CI.
- Public data selects no hardware providers, credentials, model routes or private networks. Shell extensions and the optional `network-cost` hook live outside the public source.
- The repository check rejects tracked ciphertext and personal identifiers. `mise run dual-profile` exercises the full public source, the thin sample and a synthetic two-tier private overlay with one build.
- **Operator follow-up (completed 2026-12-28):** shared and personal Age keys rotated to post-quantum `mlkem768x25519` (`AGE-SECRET-KEY-PQ-`), all 28 encrypted overlay files verified on PQ stanzas, legacy keys retired.

**Exit for M6:** public `dotfiles` contains zero private hosts, zero `.age` files, and works out of the box for a stranger on a rootless Linux server or desktop; all maintainer hosts run stably on `public dotfiles + dotfiles-private` with zero regressions.

### M7 — Post-split hardening

1. **M7.1 — Orthogonal data model (`profiles` / `bundles` / `trust` / `hosts`) & M6 boundary hardening (completed):**
   - **Decoupled `trust` from `bundles`:** `trust` (`public` / `shared` / `personal`) controls key and overlay access only; retired the legacy `secrets` and `vault` bundles in favor of pure software bundles `crypto` (`age`, `sops`) and `keyring` (`rbw`, `libsecret-tools`).
   - **Separated public `profiles` from concrete `hosts`:** [.chezmoidata/profiles.toml](../.chezmoidata/profiles.toml) defines reusable public presets (`minimal`, `server`, `desktop`, `container`); private overlays define concrete `[hosts.<name>]` in `data/hosts.toml` inheriting a `profile` plus `extra_bundles`/`exclude_bundles` and host-only facts. [.chezmoitemplates/effective-host](../.chezmoitemplates/effective-host) enforces strict typing across direct and inherited profiles and resolves targets canonically across templates, Python reconcile (`schema_version = 3`), and Rust CLI/TUI (`context.json`/`fleet.json` `schema_version = 2` with shared `generation` digest and `profiles` sanitization).
   - **Capability-named bundles & unified providers:** split public bundles into `core`, `crypto`, `keyring`, `dev`, `agents`, `research`, `desktop`, `cjk`, and `alma`; derived `hardware_providers` strictly from bundles in declaration order; replaced the host-level `alma` boolean with the `alma` bundle (enforcing concrete `trust = "personal"` + `manageSystem = true`); stacked private system trees under `system/bundles/<bundle>/` and `system/hosts/<host>/` with fail-closed legacy `system/machines/` detection.
   - **Single root-management gate & safe M6→M7 cutover:** retired the overlapping `sudo` host flag in favor of `manageSystem` alone, renamed `chezmoi init` parameters to `profile`/`host`, and added Pre-Init fail-closed guards rejecting legacy `machine` configs on `--promptDefaults` to prevent silent downgrades or partial migrations.
   - **M6 security & SSOT closures:** physically isolated personal shell extensions under `~/.local/share/dotfiles/personal/shell.d/` and wired `overlay.py` preflight against `policy.json` exposed zones; pre-masked absent secrets under writable jail parents (`~/.cache`); restricted `local.toml` `[policy.overlays.local]` strictly to monotonic tightening; centralized `DOTFILES_AGENT_JAIL` live-`chezmoi` blocking in `infra::load_data_with()`; separated `DOTFILES_HOST` inspection from local mutation authorization; and extended `integrations.py` to manage `pre-commit`/`pre-push` secret hooks on `dotfiles-private`.
2. **M7.2 — Clean-history decision & adoption polish (completed):**
   - **Settled history decision:** keep the existing public Git repository and history (no new repository or history rewrite). Security relies on rotated post-quantum keys (`mlkem768x25519`), retired legacy credentials, and full-repo leak/ciphertext CI invariants; legacy host names in old commits carry no secret value.
   - **Onboarding & disposable trial:** added [AI_ADOPT.md](../AI_ADOPT.md) (for humans and coding agents) and the offline disposable Bubblewrap/isolated-`$HOME` onboarding check ([check_adoption_trial.py](../tests/check_adoption_trial.py), `mise run adopt-trial`) verifying fresh `minimal`, `server`, `desktop`, and `local.toml` adoption with zero network, keys, or `sudo`.
3. **M7.3 — Adoption & first-run experience (planned, target `v0.25.0`, 2 PRs):**
   - **PR 1 — Public single-host polish, adoption-time opt-out, and Day-1+ `dotfiles init` wizard:**
     - **Single-host TUI landing cleanup:** hide `Machines` when no private overlay/host inventory is attached, default `App::new` to `Software` (instead of an empty `Network` tab) when no connection cards or hosts exist, and display the exact `local.toml` add/exclude snippet for the selected tool in the `Software` detail pane.
     - **Lightweight adoption-time `local.apps.<name> = "external"`:** reuse existing `[local.apps]` validation in [.chezmoi.toml.tmpl](../.chezmoi.toml.tmpl) to skip managed configs and theme targets in [.chezmoiignore](../.chezmoiignore) / [.chezmoitemplates/theme-targets](../.chezmoitemplates/theme-targets) for the four highest-conflict apps (`nvim`, `tmux`, `kitty`, `git`), leaving runtime binary/download/service pruning to M7.4.
     - **Zero-fork shell alias safety:** fix `*config` aliases in [dot_zshrc](../dot_zshrc) on public profiles so they open/point to `~/.zshrc.local`, `~/.config/dotfiles/local.toml`, or `kitty.local.conf` instead of running `chezmoi edit` against the public checkout and breaking `ff-only` updates.
     - **Day-1+ interactive `dotfiles init` wizard:** add `dotfiles init` using the existing Ratatui `Viewport::Inline` picker pattern ([upgrade.rs](../app/src/cli/upgrade.rs)) plus full non-interactive flags (`--profile`, `--host`, `--theme`, `--overlay`, `--apply`, `--no-sudo`, `--no-externals`, `--yes`), with no Day-0 repo-cloning or `chezmoi`-installer bootstrap (humans enter via transparent `chezmoi init` or AI-assisted onboarding). Covers optional private overlay attach, `profile`/`host` and `theme` selection, `desktop` sudo opt-in/out, opt-out selection for existing `nvim`/`tmux`/`kitty`/`git` configs, optional commented `~/.config/dotfiles/local.toml` starter creation (never overwriting an existing file), `chezmoi init`, `chezmoi diff` summary, and confirmed `cmd_sync` (fail-closed inside `agent-jail`).
   - **PR 2 — Product-homepage `README.md`, `docs/` split, reproducible screenshots, zero-risk trials, and AI onboarding:**
     - **Product-homepage [README.md](../README.md):** rewrite in English around a 30-second pitch, four core capabilities (Rust TUI dashboard, Theme Studio cross-tool theming, `bwrap`+Landlock AI agent sandbox, zero-fork `local.toml` customization plus non-destructive `~/.gitconfig` precedence), three reproducible PNG screenshots under `docs/assets/` (`themes.png`, `software.png`, `agents-safety.png`, total `< 1 MB`, rendered from clean public `server` Ratatui buffers via `mise run docs:screenshots`), and three entry paths (Try first, Adopt with your AI agent, Install manually).
     - **Documentation split (`docs/`):** move deep reference material out of `README.md` into `docs/customization.md`, `docs/security-and-agents.md`, and `docs/architecture.md` (migrating `App direction` and updating links in [AGENTS.md](../AGENTS.md), this roadmap, and [remote-visual-workflow.md](designs/remote-visual-workflow.md)).
     - **Zero-risk trials (no GHCR image):** upgrade the `README.md` `docker`/`podman run` trial to a 15-second Fast Trial (`minimal`, `--no-externals`, dropping straight into interactive Zsh + TUI with a welcome banner guiding `dotfiles`, `dotfiles theme`, `nvim`, `tmux`, `yazi`, optional one-command `dotfiles sync` for full toolchains, and `GITHUB_TOKEN` pass-through against rate limits); add a zero-`mise` local `bwrap` interactive trial script (`scripts/try.sh`, ignored in `.chezmoiignore` and `NON_CHEZMOI_TOP_DIRS`) hiding the caller's real `$HOME`.
     - **AI-agent-friendly [AI_ADOPT.md](../AI_ADOPT.md):** add a copy-paste prompt on the `README.md` homepage pointing to a strict 4-step guardrail contract (1. detect OS/existing configs/tools; 2. back up every colliding target to `~/.dotfiles-backup-<timestamp>/` with explicit rollback/uninstall commands; 3. migrate aliases and preferences into `~/.zshrc.local` and `local.toml`; 4. present `chezmoi diff` and require explicit approval before `apply`, respecting `--no-sudo`).
   - **Dogfooding execution cadence (User #1 playable slices):** build in an external git worktree across five `< 90 s` isolated `bwrap` checkpoints (`CP 0` single-host TUI + PNG prototypes → `CP 1` `dotfiles init` + lightweight `local.apps` interactive slice → `CP 2` `README.md` + 15 s trial + `scripts/try.sh` → `CP 3` zero-context blind-adopter subagent test of `AI_ADOPT.md` on a dirty sandbox `$HOME` → `CP 4` `docs/` split + full test/invariant gates), maintaining a running Taste & Design Decision Log per checkpoint.
4. **M7.4 — Post-adoption hardening & productization (deferred):**
   - Runtime proof-based handoff and retirement for `local.apps.<name> = "external"` binaries, downloads, launchers, and systemd units.
   - Signed release manifest verification (in addition to `SHA256SUMS`).
   - Standalone `dotfiles demo` isolated preview subcommand.

## Planned features

- **[Remote visual workflow](designs/remote-visual-workflow.md)** *(Draft design)*: zero-VPN, multi-device visual companion layer for research figures/media (`cloudflared` + Cloudflare Access + `FileBrowser Quantum`) and a standalone Rust micro-tool for live LaTeX SyncTeX + `pdfpc` Beamer video presentations, aligned with M7 capability bundles.
- **[Self-hosted EasyTier relay mesh](designs/easytier-relay-mesh.md)** *(Approved design)*: always-on, zero-secret blind public relay + EasyTier L3 overlay mesh (`100.64.10.0/24` personal peers + `100.64.11.0/24` mapped `/32` cluster proxies, single encrypted `manifest.toml` SSOT under `personal/`, orthogonal `mesh` bundle, root-owned `easytier-core` + polkit-scoped `CAP_NET_ADMIN` system service, `/run/dbus` + Landlock `23004` isolation) retiring the WireGuard mesh (`wg0` + hub) while keeping Campus SSL VPN, Alma relay, and reverse tunnels intact as independent rescue paths.
- **Disposable public edge / VPS baseline** *(Recorded for future milestone)*: zero-secret public Ubuntu server profile/bundle (`trust = "public"`, `manageSystem = true`, no `dotfiles-private` or Age keys) plus a standardized onboarding/retirement checklist for disposable relay and anti-censorship proxy VPS nodes—declaratively provisioning key-only `sshd`, default-deny firewall (`ufw`), `fail2ban`, `fq` + `BBR` sysctls, and `journald` disk budgets in one command so public VPS nodes can be rotated across cloud providers in minutes.

## Review table for independence

Use this table when reviewing a change. Each row names a user goal, the mechanism that owns it, and a concrete check that other behavior stays untouched.

| User goal | Owning mechanism | Change one thing; check what stays unchanged |
| --- | --- | --- |
| 1. Run a compatible version | Versioned engine and runtime | Upgrade the engine; personal files and `local.toml` survive. |
| 2. Choose the desired environment | Profile, bundles, and `local.toml` | Edit tags or `local.toml`; upstream updates stay `ff-only` and upgrade authorization stays explicit. |
| 3. Establish a usable base | Public base files and toolchains | Remove all credentials and overlays; shell and selected user tools still work. |
| 4. Protect private resources | Trust zones (`shared`/`personal`), encrypted overlay, and sandbox policy | Compromise a `shared` host or remove a sandbox backend; `personal/` stays undecryptable and agents never run unprotected. |
| 5. Apply only authorized changes | Approved plan and executor | Change the catalog after approval; no stale operation runs. |
| 6. Add optional capabilities | Data-gated modules and `hardware.d/` contracts | Disable networking or hardware; generic SSH and local controls remain. |
| 7. Finish or recover a change | Ownership checks and completion records | Interrupt a handoff or lose overlay access; existing resources remain usable and unpruned. |
| 8. Inspect the environment | Passive probes and diagnostics | Refresh status; no login, service start, or package change. |
| 9. Operate through one interface | CLI/TUI and action dispatch | Remove hardware cards; other pages and shortcuts still work. |

## Verification for each implementation PR

Use an isolated worktree outside this source tree. Record the tested commit, profile, checks, and any skipped live tests. Keep personal outputs out of PRs.

```sh
mise run app:check
mise run check
```
