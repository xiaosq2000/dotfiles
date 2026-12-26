# One dotfiles for a new researcher and an existing installation

Checked on 2026-12-26. Release baseline: `v0.21.0` (`a06ef96`; current `main` at `759d289`).

**Target model:** one full-featured public `dotfiles` distribution (engine + generic Linux/researcher environment) that neither new users nor the maintainer ever fork. Single-machine users customize via `~/.config/dotfiles/local.toml`; multi-host maintainers attach one client-side encrypted private overlay (`dotfiles-private`) split into two cryptographic trust tiers (`shared/` and `personal/`).

This is a working plan, not installation instructions. Update it as milestones land. Follow [App direction](../README.md#app-direction) and [repository rules](../AGENTS.md).

## Implementation status

| Area | Change | What is in place |
| --- | --- | --- |
| Core boundaries | `#41` | `infra.rs`, `platform/linux.rs`, rendered `context.json`, `[policy.overlays.*]`, `underlay.rs`, declarative host roles. |
| TUI cards & topology | `#42`, `#43` | `ControlCard`, dynamic `Hardware` tab (hidden when empty), 3-tier `topology.rs`, fleet-name check on `ui.rs` and `topology.rs`. |
| Software & plugins | `#45`, `#46`, `#47` | Consolidated `mise` catalog, native Neovim `vim.pack`, Software collections and a separate `Agents` tab. |
| Dual-profile baseline | `#49`, M1 | Templates and runtime decoupled from personal/repo-dev files; `tests/fixtures/clean_sample/` and `mise run dual-profile` verify the same binary on a rootless clean sample and an isolated existing profile. |
| Hardware providers | `#52`, `#53` (M2) | External `hardware.d/` v1 provider engine and five standalone providers (`battery`, `dgpu`, `refresh`, `keymap`, `logid`); built-in fallbacks retired. |
| Sync, locks & handoff | `#54`–`#57` (M3, `v0.18.1`) | Scoped reconcile, 5-state user UX, single-pass keyless/unlock sync, Writer Gate lock (`U → R → D`), proof-based handoffs, `initramfs` recovery, companion boundary. |
| Shared runtime & archive | `#58`, `#59` (M4, `v0.19.0`) | One Cargo package, `provider_exec.rs`, passive SSH guards, matched `dotfiles` + `libexec/dotfiles/` release archives with fail-closed cold-start verification. |
| Native jail & modular TUI | `#64`–`#67` (M5, `v0.20.0`–`v0.21.0`) | Offline theme packs + Rust activator, native Rust `agent-jail` (`bwrap` + Landlock), modular TUI page/widget architecture, persistent jail defaults CLI/TUI control plane. |
| Overlay & public split | **M6 (next)** | `local.toml` + `dotfiles overlay`, `shared/` vs `personal/` two-tier encryption, minimal per-host `context.json` & tiered skill visibility, full de-personalization of public `dotfiles`. |
| Post-split hardening | **M7 (planned)** | Orthogonal machine trust vs software bundles, clean-epoch history decision, single-app opt-out (`apps.<name> = "external"`), signed release manifests, `dotfiles init`/`demo`. |

## Architecture decisions (settled)

- **Two dotfiles repositories, zero forks (no `Starter` repo):** keep `app/` and the full generic environment in one public `dotfiles` repo so engine/template contracts stay atomic and every user upgrades cleanly via `git pull --ff-only` / `dotfiles update`. Personal data lives in a separate private overlay repo (`dotfiles-private`).
- **Keep generic hardware and networking in public `dotfiles`:** `wg`, `vpn`, `alma`, and the five `hardware.d/` providers stay in public `dotfiles` as data-activated optional capabilities after removing personal constants (no `ext-labnet` repo and no speculative `fleet.d/` / `doctor.d/` / `ext/` IPC splits).
- **Keep external ops tools independent:** external VPN/proxy/VPS managers remain separate repositories; `dotfiles` removes hardcoded references to their internal paths or route names.
- **Zero-trust remote, two cryptographic tiers:** treat even a private GitHub repo as untrusted for plaintext secrets. Never commit root private keys (`shared` Age key, `personal`/SOPS Age keys, signing keys, SSH private keys) to any Git repo; store them in a password manager (e.g., `rbw`) and `0600` local files on authorized solo devices.

## What belongs where

| Layer | Location | Provides | Can change without |
| --- | --- | --- | --- |
| **Public `dotfiles`** | `~/.local/share/chezmoi` (public Git, unmodified `main`) | Rust CLI/TUI engine (`app/`), matched runtime, full generic shell/Neovim/terminal/theme/skill environment, generic `agent-jail`, de-personalized optional `hardware.d/` & networking, generic host profiles (`minimal`, `server`, `desktop`, `laptop`). | Touching any user's personal inventory or secrets. |
| **Local overrides** | `~/.config/dotfiles/local.toml` + native drop-ins (`~/.zshrc.local`, `kitty.local.conf`, `tmux.local.conf`) | Single-machine customization (`extra_*`/`exclude_*` tools, custom `pixi` paths, personal model routing) with zero Git fork or second repo. | Creating merge conflicts on `dotfiles update`. |
| **Private overlay (`dotfiles-private`)** | `~/.local/share/dotfiles-private` (private Git + client-side encryption) | Personal `data/*.toml` overlays (machine table, policy/model overrides, private `AGENTS` snippet), host-specific `system/<host>/`, plus two encrypted tiers: `shared/` and `personal/`. | Forking `dotfiles` or leaking private topology publicly. |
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
- `LEGACY_PERSONAL_FILES` in [check_repo_invariants.py](../tests/check_repo_invariants.py) is empty for production Rust/runtime code.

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

### M6 — Zero-fork overlay, two-tier trust split, and publicization (next)

Keep existing bundles unchanged during M6 so the public/private split stays isolated from bundle refactoring. Execute in three sequential, reversible PRs:

#### M6 PR 1 — Local overrides, `dotfiles overlay`, and agent context boundaries (in-place, zero breakage)

1. **Additive/subtractive data hooks (forward-compatible schema):**
   - Update [.chezmoi.toml.tmpl](../.chezmoi.toml.tmpl) to glob `.chezmoidata/*machines*.toml` (matching `themes-*.toml`). Ignore `.chezmoidata/90-private-*.toml` and `.chezmoidata/99-local.toml` in `.gitignore`.
   - Extend [.chezmoitemplates/software-selection](../.chezmoitemplates/software-selection) and [.chezmoitemplates/agent-reconcile.py](../.chezmoitemplates/agent-reconcile.py) to support `extra_packages`, `extra_mise`, `exclude_mise`, `extra_downloads`, `exclude_downloads`, and `[agents.overlays.*]`.
   - Design `~/.config/dotfiles/local.toml` so its schema stays forward-compatible with future M7 keys (such as `apps.<name> = "external"`).
2. **`dotfiles overlay` command and `overlay` reconcile domain:**
   - Implement `dotfiles overlay attach|status|edit` and an `overlay` reconcile step that links `~/.local/share/dotfiles-private/data/*.toml` and `~/.config/dotfiles/local.toml`, decrypts `shared/` with the `shared` Age key and `personal/` with the `personal` Age key (only on `personal`-tier hosts), and tracks deployed paths in `~/.local/state/dotfiles/overlay-manifest.json`.
   - Missing keys or unavailable overlay repos must fail open without pruning existing deployed targets (`Pending`, never silent deletion).
   - Extend [app/runtime/reconcile/system.py](../app/runtime/reconcile/system.py) to stack `system/` roots (`public/system/<bundle>` < `private/system/<bundle>` < `private/system/<machine>`) under one `/var/lib/dotfiles/managed-system-files` ledger.
   - Support modular personal agent instructions (public `~/.agents/AGENTS.md` + optional private overlay snippet) without hardcoding personal network tools in the public base.
3. **Minimal agent-visible context & tiered skill visibility:**
   - Stop dumping the full multi-host `machines` / `vpns` / `wireguard` tables into agent-readable `~/.config/dotfiles/context.json` (project a minimal per-host view, or separate control-plane metadata from the agent RO mount).
   - Enforce tiered skill visibility in [app/runtime/reconcile/skills.py](../app/runtime/reconcile/skills.py) and [app/src/jail/](../app/src/jail/) so `shared`-tier compute/path notes can stay readable to jailed agents while `personal/` recovery and ops docs remain invisible.
   - Make `load_policy()` fail closed on corrupt policy files rather than silently falling back past user restrictions.
4. **Tests:** add offline coverage for `base only`, `base + local.toml`, and `base + two-tier private overlay` (verifying that a `shared` host skips `personal/` cleanly without error or pruning).

#### M6 PR 2 — Stand up `dotfiles-private` and migrate live machines

1. Create private `dotfiles-private` with `gitleaks` and ciphertext hooks enforcing encryption under `shared/` and `personal/` (including double-wrapping external SOPS YAML inventories under `personal/` so YAML keys are hidden from the remote).
2. Migrate personal `machines.toml`, personal VPN configs, `[policy.overlays.personal]`, personal model overrides, private `AGENTS` instructions, host-specific `system/<host>/` files, SSH/WireGuard configs, private `machines` skill (split into `shared/` compute notes vs `personal/` recovery/ops docs), and personal ops inventories.
3. Cut over live hosts incrementally: solo personal hosts first (`dotfiles sync --dry-run` → byte-for-byte parity → `dotfiles sync`), then shared servers (read-only deploy key + `shared` key only), then public edge/VPS hosts (pure public profile, zero private repo or keys).

#### M6 PR 3 — De-personalize public `dotfiles`, tighten full-repo guard, and rotate `shared` key

1. Replace personal machine entries in public `.chezmoidata/machines.toml` with generic presets (`minimal`, `server`, `desktop`, `laptop`).
2. Remove all remaining personal coupling from public tracked files: personal model pins & `strict = true` default in `.chezmoidata/agents.toml`, personal proxy/VPN/IP literals in `AGENTS.md`, `app/src/` (`wg.rs`, `underlay.rs`, `upgrade/runner.rs`, `jail/policy.rs`), `system/`, `docs/`, and all `encrypted_*.age` files. Replace proxy-specific download checks with a generic network-cost hook.
3. Upgrade [check_repo_invariants.py](../tests/check_repo_invariants.py) to scan all tracked public files (including `.toml`, `.md`, filenames, and tests) for personal identifiers, move personal-host assertions into `dotfiles-private`, and upgrade `mise run dual-profile` to validate the full public repo directly.
4. Rotate the `shared` Age key after cutover so any archived copies of old public `.age` blobs become unusable.

**Exit for M6:** public `dotfiles` contains zero private hosts, zero `.age` files, and works out of the box for a stranger on a rootless Linux server or desktop; all maintainer hosts run stably on `public dotfiles + dotfiles-private` for several weeks with zero regressions.

### M7 — Post-split hardening (after M6 stabilizes)

1. **Orthogonal bundles redesign:** separate machine trust level (`public` / `shared` / `personal`) from pure software bundles—retire the conflated `secrets`/`vault` bundle roles and split `dev` into focused bundles (e.g., `dev`, `agents`, `research`, `desktop`, `cjk`).
2. **Clean history epoch & adoption polish:** archive legacy history privately and decide whether to publish a clean-history public epoch (zero legacy hostnames or `.age` blobs), paired with a disposable container trial and `AI_ADOPT.md`.
3. **Productization upgrades (building on M6 `local.toml`):** add single-app opt-out (`apps.<name> = "external"` via proof-based handoff), signed release manifest verification (in addition to `SHA256SUMS`), an interactive `dotfiles init` profile wizard, and `dotfiles demo` isolated preview.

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
