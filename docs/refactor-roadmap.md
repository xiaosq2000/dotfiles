# Refactoring & Open-Source Distribution Roadmap

> Status checked on **2026-12-16** against `main` (`b016143`).
> Keep this document updated as phases land; delete or archive once the open-source split completes.

## 1. Goal & Architectural Consensus

Refactor `dotfiles` into a high-cohesion, low-coupling **Research R&D Environment Distribution** (LazyVim model) while preserving 100% of daily UX across active machines and preparing for **macOS + Linux** first-class support:

| Dimension | Decision |
| --- | --- |
| **Positioning** | Cross-fleet R&D environment for AI-era researchers: local desktop/laptop + GPU servers + rootless Slurm HPC, OS-level coding-agent sandboxing, and academic workflows. |
| **3-Layer Split** | **1. Public Engine** (single Cargo workspace: cross-platform `core` + public optional Linux `ext-labnet` WG Mesh/Alma addon + versioned `runtime/`). **2. Public Starter** (thin forkable config template, 6–8 coarse bundles, zero personal data, `AI_ADOPT.md`). **3. Personal Layer** (N=1 campus SSL VPN, OEM laptop hardware, encrypted host data, plugged into the single TUI via stateless extension seams). |
| **Daily UX Contract** | Zero regression during migration: keep `Hardware` tab (dynamically hidden when empty) and layered 3-tier global topology (grid-snapped for arbitrary fleets with `TOPOLOGY · LOCAL` fallback); never maintain a second TUI in the personal layer. |
| **Naming & Releases** | Keep the `dotfiles` name until the public-repo split; follow [App direction](../README.md#app-direction) and [AGENTS.md](../AGENTS.md) (no unasked version bumps or releases). |

---

## 2. Completed Milestones (on `main`)

| Phase | PR / Commit | What Landed |
| --- | --- | --- |
| **PR 1: Foundation & De-hardcoding** | `#41` (`0c7145d`) | • Extracted [infra.rs](../app/src/infra.rs) and [platform/mod.rs](../app/src/platform/mod.rs) (Linux boundary), breaking `doctor ↔ domain` circular imports.<br>• Added rendered versioned [context.json.tmpl](../private_dot_config/dotfiles/context.json.tmpl) (removes ad-hoc TOML parsing from TUI startup).<br>• Added namespaced `[policy.overlays.*]` in [policy.toml](../.chezmoidata/policy.toml) + [policy.json.tmpl](../private_dot_config/dotfiles/policy.json.tmpl) to prevent Chezmoi array overwrite.<br>• Extracted [underlay.rs](../app/src/underlay.rs) to decouple [wg.rs](../app/src/wg.rs) from [vpn.rs](../app/src/vpn.rs).<br>• Moved host roles to declarative fields (`almaAlwaysOn`, `networkOrder`, `moshPixi`), purified `collect_mux()`, and neutralized shell/CLI help text. |
| **PR 2a: TUI Cards & Dynamic Topology** | `#43` (`557e2a6`) | • Unified Hardware and Network controls on serializable `ControlCard` ([cards.rs](../app/src/tui/cards.rs)) + in-process adapters ([adapters.rs](../app/src/tui/adapters.rs), [actions.rs](../app/src/tui/adapters/actions.rs)).<br>• Made the `Hardware` tab dynamic (`1..6` when cards exist, `1..5` when empty), including help modal and mouse hit-testing.<br>• Replaced hardcoded 6-node canvas with grid-snapped 3-tier bus topology ([topology.rs](../app/src/tui/topology.rs)) driven by optional `networkTier` in [machines.toml](../.chezmoidata/machines.toml), supporting `Wide`/`Standard`/`Compact`/`LOCAL` scales, explicit `ProxyJump`-only intra-column stems, and `◉` local glyph.<br>• Added `check_tui_fleet_independence()` in [check_repo_invariants.py](../tests/check_repo_invariants.py). |
| **TUI Visual Unification** | `#42` (`b016143`) | • Frameless navigation, unified control card styling, and inline upgrade picker polish on top of PR 2a. |

---

## 3. Next Todo Roadmap

### Step 1 (Next Immediate PR): PR 2b — External Extension Seams

Keep the extension surface minimal (<250 LOC on the engine side, stateless JSON, zero IPC daemon) so both public addons (`ext-labnet`) and private companions (`ops`) plug into the single CLI and TUI through identical contracts:

1. **Git-style external subcommand forwarding** ([cli/mod.rs](../app/src/cli/mod.rs))
   - Enable `#[command(external_subcommand)]` on top-level `Cli` (and/or `network` / `hardware` namespaces as needed).
   - Resolve `~/.local/libexec/dotfiles/ext/dotfiles-<cmd>` first, then `$PATH`, and `exec()` forwarding argv/env/exit code.
   - Surface discovered extensions automatically in `--help`.
2. **TUI stateless JSON card & topology providers** ([cards.rs](../app/src/tui/cards.rs), [topology.rs](../app/src/tui/topology.rs), [jobs.rs](../app/src/tui/jobs.rs))
   - Discover executable providers in `~/.local/libexec/dotfiles/hardware.d/*` and `~/.local/libexec/dotfiles/fleet.d/*` (invoked with `--json`, bounded timeout e.g. 2s, concurrent on the background `Jobs` worker, never blocking render).
   - Deserialize into existing `ControlCard` + optional `TopologyContribution` payloads (preserving `masked` privacy variants, `Execution::Foreground(PendingAction::RunCommand)` for interactive MFA/sudo flows, and `Execution::Background`).
   - Empty `hardware.d` + no built-in hardware cards continues to hide the `Hardware` tab automatically.
3. **Doctor JSON hook (`doctor.d/* --json`)**
   - Bounded 2s timeout returning `{status, summary, issues}` merged into CLI `dotfiles doctor` and TUI `Safety` tab.
   - Distinguish `not_selected` / `unsupported` / `misconfigured` cleanly.
4. **Declarative reconcile hooks (`reconcile.d/*.json`)**
   - Declarative manifest specifying `domain`, `triggers`, input digests, and command, honoring the existing domain order (`secrets → toolchain → skills → integrations → user-services → system`).
   - Return `deferred` (not a hard error) when a declared companion binary is not yet installed during first-boot `sync`.

**PR 2b Acceptance Criteria**:
- Fixture tests with mock scripts in `ext/`, `hardware.d/`, `fleet.d/`, `doctor.d/`, and `reconcile.d/` verify: forwarding, `--help` listing, dynamic `Hardware` tab activation/hiding from an external JSON card, topology node/edge injection, privacy masking (`m`), timeout isolation (a hung provider never stalls the TUI), and `reconcile.d` `deferred` status.
- `mise run app:check`, `unset DOTFILES_APP_BIN && mise run check`, and headless-`HOME` TUI tests all pass.

---

### Step 2: PR 3 — Cargo Workspace Split & Versioned Runtime Packaging

1. **Workspace split under `app/` (or root Workspace)**
   - `crates/common`: paths, process helpers, `platform::{linux, macos}` boundary.
   - `crates/core`: cross-platform main binary (`sync`, `reconcile`, `upgrade`, `doctor`, `theme`, `agent`, `jail`, `herdr`, pure SSH mux/tunnel, dynamic 5/6-tab TUI, PR 2b extension loaders).
   - `crates/ext-labnet`: public optional Linux addon containing de-hardcoded WireGuard Mesh (`sing-box` hub + `wg0`, [wg.rs](../app/src/wg.rs)) and sandboxed Alma mobile relay ([alma.rs](../app/src/alma.rs)), wired back into `core` via `ext/` + `fleet.d/` + `reconcile.d/` and optional underlay hook ([underlay.rs](../app/src/underlay.rs)).
2. **Personal companion extraction**
   - Move N=1 campus SSL VPN ([vpn.rs](../app/src/vpn.rs)) and OEM hardware controls ([host.rs](../app/src/host.rs), [keymap.rs](../app/src/keymap.rs)) into a single companion ops binary plugged in via PR 2b seams (`ext/`, `fleet.d/`, `hardware.d/`, `doctor.d/`, `reconcile.d/`).
3. **Versioned runtime release archive** ([release.yml](../.github/workflows/release.yml))
   - Bundle `runtime/` (`reconcile/`, `dotfiles-fetch`, `agent-jail`, schemas) alongside the compiled Rust binaries in each release tarball so downstream Starter repos pin only an engine version.
4. **Verify zero-regression cutover** on all active hosts before removing legacy built-in wiring.

---

### Step 3: Public Repository Split & Starter Template

1. Finalize distribution brand name `<brand>`.
2. Create two clean-history public repositories:
   - `<brand>`: public engine Workspace + bundled `runtime/` (CI verifies Linux `amd64`/`arm64` tests + `darwin` compilation + rootless/keyless container smoke test).
   - `<brand>-starter`: thin forkable Chezmoi template with 6–8 coarse bundles (`core`, `dev`, `agents`, `research`, `secrets`/`vault`, `desktop-linux`, `cjk`, `labnet`), example profiles (`machines.example.toml`, `agents.example.toml`), one-line container tryout, and `AI_ADOPT.md` (module extraction guide for coding agents).
3. Cut `xiaosq2000/dotfiles` over to a personal instance derived from `<brand>-starter` (keeping encrypted files, `[policy.overlays.personal]`, personal `system/`, and companion `ops`).

---

### Step 4: Organic Open-Source Launch Assets

1. **README hero**: one-sentence positioning + architecture diagram + 3 reproducible terminal recordings (`vhs`/`asciinema`):
   - TUI dashboard & live Theme Studio switching.
   - `agent-jail` blocking a simulated prompt-injected agent from reading `~/.ssh` / `~/.config/gh`.
   - Rootless HPC login-node bootstrap.
2. **Zero-risk entry points**: container tryout image, `Use this template` Starter, and `AI_ADOPT.md` copy-paste extraction prompts.
3. **Single high-signal launch**: targeted posts (e.g. `r/neovim`, `r/unixporn`, `r/MachineLearning`, `r/ClaudeAI`), relevant Awesome lists, and GitHub Topics.

---

### Step 5: First-Class macOS + Linux Support

Fill in the reserved cross-platform seams once a macOS host is available:
- `platform::macos` implementations (network interfaces, process inspection, service supervision, OS summary).
- [executable_dotfiles-fetch](../dot_local/libexec/dotfiles/executable_dotfiles-fetch) `darwin-arm64` assets & macOS font directories.
- `DarwinSeatbeltBackend` alongside `LinuxBwrapBackend` in [executable_agent-jail](../dot_local/libexec/dotfiles/executable_agent-jail) (never silently degrade to unsandboxed execution when a backend is unavailable).

---

## 4. Engineering Guardrails & Known Pitfalls

1. **Chezmoi array overwrite**: Chezmoi merges maps across `.chezmoidata/*.toml` but replaces same-name arrays. Always add machine/personal policy additions via namespaced `[policy.overlays.<name>]` tables, never by redefining top-level arrays.
2. **Reconcile pruning during cutover**: [user_services.py](../dot_local/libexec/dotfiles/reconcile/user_services.py) and [executable_dotfiles-fetch](../dot_local/libexec/dotfiles/executable_dotfiles-fetch) actively remove undeclared units/artifacts. Wire `reconcile.d` ownership **before** removing old declarations.
3. **Bundle `runtime/` with engine releases**: Do not ship bare Rust binaries without matching `reconcile/`/`fetch`/`agent-jail` runtime scripts and schemas.
4. **Passive SSH probe guard**: Background probes in [network.rs](../app/src/network.rs) must keep setting the passive-probe environment guard (`DOTFILES_VPN_AUTO=0` / generic `DOTFILES_PASSIVE_PROBE=1`) so TUI refresh never auto-triggers personal VPN logins.
5. **Companion binary bootstrap ordering**: Companion binaries install in the `toolchain` domain; `reconcile.d` hooks must return `deferred` when a companion binary is not yet present.
6. **Underlay ↔ WireGuard lock ordering**: Keep invoking `underlay_ensure_cmd` **before** acquiring `wg.rs`'s `lifecycle_lock` and forbid re-entrant loops.

---

## 5. Multi-Device Session Handoff Checklist

When picking up a phase in a new session or on another machine:
1. Create an isolated worktree outside this repository (`git worktree add /tmp/dotfiles-<phase> -b refactor/<phase> main`).
2. Keep production TUI code free of personal hostnames (`check_tui_fleet_independence()` enforces this on `ui.rs` and `topology.rs`).
3. Verify locally before pushing:
   ```bash
   mise run app:check
   unset DOTFILES_APP_BIN && mise run check
   HOME=/tmp/ci-empty-home XDG_CONFIG_HOME=/tmp/ci-empty-home/.config cargo test --locked --manifest-path app/Cargo.toml tui::
   ```
4. Never commit secrets, plaintext `/home/<user>/` paths, or unasked version bumps.
