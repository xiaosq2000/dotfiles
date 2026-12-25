# One dotfiles for a new researcher and an existing installation

**Next demonstration:** run the same build twice. A new researcher gets a useful
Linux environment without the maintainer's data. An existing user keeps their
shortcuts, hardware controls, network, credentials and agent protections.
Neither user maintains a second copy of the app.

This is a working plan, not installation instructions. Update it as milestones
land; archive or remove it once the public split finishes. Release baseline:
app `v0.19.0` (`dbae717`). Follow [App direction](../README.md#app-direction)
and [repository rules](../AGENTS.md). Keep the current name and one CLI/TUI.
Do not split repositories, publish a release or move live resources to run the
first demo.

## Implementation status

| Area | Change | What is in place |
| --- | --- | --- |
| Core boundaries | `#41` | `infra.rs`, `platform/linux.rs`, rendered `context.json`, `[policy.overlays.*]`, `underlay.rs`, declarative host roles. |
| TUI cards & topology | `#42`, `#43` | `ControlCard`, dynamic `Hardware` tab (hidden when empty), 3-tier `topology.rs`, fleet-name check on `ui.rs` and `topology.rs`. |
| Software & plugins | `#45`, `#46`, `#47` | Consolidated `mise` catalog, native Neovim `vim.pack`, Software collections and a separate `Agents` tab. |
| Dual-profile baseline | `#49`, M1 | Templates and runtime decoupled from personal/repo-dev files; `tests/fixtures/clean_sample/` and `mise run dual-profile` verify the same binary on a rootless clean sample and an isolated existing profile. |
| Hardware providers | `#52` (M2 PR 1) | External `hardware.d/` v1 provider engine and five standalone providers (`battery`, `dgpu`, `refresh`, `keymap`, `logid`). |
| Hardware cutover | `#53` (M2 PR 2) | Built-in hardware fallbacks and `DOTFILES_HARDWARE_BUILTIN` retired, `hardware status --json` converged to `{ cards, system }`, and `LEGACY_PERSONAL_FILES` shrunk from 8 to 5. |
| Sync scoping & UX | `#54` (M3 PR 1) | Scoped reconcile routing/isolation (`effective_scope = trigger ∩ requested`), Fetch/Mise & integration bugfixes, non-activating `wg refresh-ssh`, presentation-layer 5-state UX without `reconcile` jargon, and `user_services.py` removed from `LEGACY_PERSONAL_FILES` (5 → 4). |
| Keyless sync & locks | `#55` (M3 PR 2) | Single-pass keyless/unlock sync with fail-closed pre-apply key fetch, unidirectional outer Writer Gate lock (`U → R → D`), hardened `node_lock` & `.chezmoiignore` (`lstat` + `secrets` gate + `machines/**`), deployed-target WG/SSH digests, hook guards, and `upgrade --recover` crash/lock/ack-isolation tests. |
| Handoff & companions | `#56`, `#57` (M3, `v0.18.1`) | Proof-based handoffs, `initramfs` recovery, declarative companion ownership, and simplified reconcile and key-fetch paths. |
| Shared provider execution | `#58` (M4 PR 1) | One Cargo package, `LEGACY_PERSONAL_FILES` at zero, passive SSH guards, and one Rust executor for hardware and companions. |
| Matched release archive | `#59` (M4 PR 2, `v0.19.0`) | Binary and versioned runtime installed together; thin sources bootstrap the exact pin without deploying helpers into the home directory. |

## What users must be able to do

| User | What they do | What must not happen |
| --- | --- | --- |
| New Linux user | Preview planned changes before writes, select tools, apply, open Software, change theme and inspect an upgrade plan. | No personal machine names, credentials, private assets or lab connections required. Existing file conflicts are visible before writes. |
| Researcher on a shared server | Install user tools without administrator rights or a desktop session. See what was skipped and why. | No password prompt for system work; a missing desktop or user service manager does not block shell setup. |
| Existing laptop or workstation user | Use the same keys, hardware controls, topology, VPN, remote access, agent isolation and upgrade recovery. | No silent removal of software, services or profiles. No extra login just for opening a page. |
| Returning user on another machine | Install the public version, supply their own profile, authorize private access and sync. | No engine edits, copied application code or requirement to adopt the maintainer's network. |

## What belongs where

| Part | Provides | Can change without |
| --- | --- | --- |
| Engine | One CLI/TUI, sync, upgrade, recovery, diagnostics, sandbox mechanisms, platform adapters and matching runtime. | Replacing personal settings. |
| Starter | A small, forkable Chezmoi template, sample profiles, themes and recommended software bundles. | Rebuilding the engine. |
| Optional capabilities | Application integrations, hardware support and the optional Linux lab network add-on (`ext-labnet`: WireGuard and Alma). | Making every user install them. |
| Personal layer | Private inventory, encrypted data, policy overrides, custom system files and the user's own VPN/device companion (`ops`). | Forking the CLI/TUI or publishing personal data. |

These are product responsibilities, not four repositories. A bundle selects
what to install; a collection helps users find it; an approved upgrade plan
determines what may change. Editing tags or a theme must not grant upgrade
permission.

Keep the current six bundles (`core`, `secrets`, `vault`, `dev`, `desktop`,
`laptop`) on existing machine profiles through M1–M4. For the clean sample and
future Starter, start with `core` and `dev`; candidate bundles for later are
`agents`, `research`, `desktop`, `cjk`, `secrets` and `labnet`. Selecting
`secrets` must not implicitly opt a shared host into a personal `vault`.

## Delivery order and acceptance tests

### M1 — Show a clean environment alongside the current one (completed)

1. Build a **small, clean sample source** by assembling an explicit allowlist of
   files into a temporary directory during tests. Store sample TOML data under
   `tests/fixtures/` without using a nested `.chezmoidata/` directory inside
   this repository, so [check_repo_invariants.py](../tests/check_repo_invariants.py)
   keeps preventing template data leaks. Use a fictional profile, a theme and a
   useful set of tools. Exclude personal overlays, encrypted files, `system/`,
   companion binaries and repository development trees (`app/`, `tests/`,
   `.github/`). An empty home backed by the full personal repository is not this
   test.
2. Keep `app/` and `dot_local/libexec/dotfiles/` out of the sample. The test
   copies the Cargo version into the sample's `[mise.dotfiles]` pin before
   rendering. Templates need only the pin, not a checkout of the engine.
3. Reuse the isolation pattern in [the container fixture](../tests/chezmoi_fixture.py):
   separate home, configuration, state, cache and disposable source repository.
   Keep the caller's Git hooks, login files and services untouched. Use offline
   fixtures in CI; distinguish simulated installs from a real container smoke
   test. Include a rootless server case (no `sudo`, no desktop, no user systemd
   bus).
4. Reuse existing dry-run commands (`chezmoi diff` / `chezmoi apply --dry-run`
   and `dotfiles sync --dry-run`) to show planned file changes, conflicts and
   system work before writes. Seed an existing user file and verify dry-run
   leaves it unchanged. Apply, open the dashboard, preview an upgrade, change
   only the theme and repeat sync. The second unchanged sync should do no
   additional managed work.
5. Run that **same binary** against a representative existing profile in
   isolation. Compare selected tools, visible actions, shortcuts, privacy
   masking, agent restrictions and topology with the baseline. Use synthetic
   data for public tests; check real devices privately before removing old paths.

**Exit:** `mise run dual-profile` runs the same binary against both
`tests/fixtures/clean_sample/` (rootless server) and an isolated copy of the
existing profile, backed by Rust dual-snapshot TUI tests.

`LEGACY_PERSONAL_FILES` in [check_repo_invariants.py](../tests/check_repo_invariants.py)
is empty. Keep personal inventory and policy in data, not shared code.

### M2 — Move one hardware control without changing its use (completed)

All five hardware controls (`battery`, `dgpu`, `refresh`, `keymap`, `logid`)
now run through external `hardware.d/` v1 providers, and the built-in Rust
hardware fallbacks have been removed. A supported laptop or desktop keeps the
same controls and shortcuts; a server with no declared providers hides Hardware
and fails closed on dedicated `dotfiles hardware <provider>` subcommands.
Changing a device implementation does not require an engine rebuild.

- CLI subcommands (`dotfiles hardware <provider>`, `dotfiles hardware run`) and
  the Hardware tab share the same provider action dispatch, with no separate
  built-in or `sudo sh -c` path in
  [actions.rs](../app/src/tui/adapters/actions.rs).
- The external v1 JSON contract adapts to
  [ControlCard](../app/src/tui/cards.rs) internally and exposes stable action
  IDs rather than internal Rust enums or arbitrary commands.
- Providers run as short-lived processes with shared discovery, schema checks,
  output limits, error cards, and 2 s probe deadlines in
  [background jobs](../app/src/tui/jobs.rs), never during rendering.
- Passive probes stay separate from authorized writes. Help discovery does not
  execute providers, only explicitly declared `hardware_providers` under a
  non-group/world-writable `hardware.d/` tree execute, secrets are not
  forwarded by default, and interactive authentication runs in an explicit
  foreground action. Verified by
  [check_hardware_providers.py](../tests/check_hardware_providers.py).
- Migration and CLI contract: existing installations run `dotfiles sync` to
  deploy `hardware_providers` into `context.json` and `hardware.d/`
  executables; `DOTFILES_HARDWARE_BUILTIN` is retired,
  `dotfiles hardware status --json` always emits `{ cards, system }`, and
  `dotfiles hardware dgpu status` exits `1` when the helper is absent or
  reports `error`.

Candidate entry points, **not a frozen API**:

| Entry | First acceptance test |
| --- | --- |
| `ext/dotfiles-<cmd>` | Help lists the command; explicit invocation preserves arguments and exit status without shadowing built-ins. |
| `hardware.d/` | A provider adds a card; missing, malformed or slow output does not stall other pages. Target a two-second probe deadline. |
| `fleet.d/` | Synthetic nodes and edges render at all supported widths, including local-only fallback. Privacy mode hides sensitive details. |
| `doctor.d/` | CLI and Safety report the same finding; querying does not start a connection or request credentials. |
| `reconcile.d/` | A missing declared companion reports `Pending` without running unrelated domains or deleting owned resources. Rust validates and runs it through the same executor as `hardware.d/`. |

The hardware path is now proven. Add the other entry points as real consumers
need them, rather than implementing five separate execution systems.

### M3 — Make sync safe to interrupt and easy to resume (completed)

Sync, upgrade recovery, root activation, and cross-manager handoffs now
converge safely after interruptions, unmet prerequisites, or concurrent
invocations without deleting working files, tools, or services. All user
surfaces (`dotfiles sync`, `dotfiles doctor`, and TUI Safety → Drift) project
machine-readable domain state into the five user-facing states below with no
`reconcile` jargon:

| User sees | Meaning | Next step |
| --- | --- | --- |
| Ready | The requested result was verified. | None. |
| Pending | A selected task needs a prerequisite, permission or credential. | Name the missing condition and how to retry. |
| Not selected | The user did not request this capability. | No action and no warning. |
| Unsupported | This machine cannot provide it. | Explain the limitation; never silently bypass isolation. |
| Failed | An attempted operation failed. | Identify the affected item and a safe recovery action. |

- **Scoped routing & non-interference (`#54`):** trigger execution enforces
  `effective_scope = trigger_allowed_scope ∩ requested_scope`, guards every
  plan/stop/prune branch in [user_services.py](../app/runtime/reconcile/user_services.py)
  and [integrations.py](../app/runtime/reconcile/integrations.py),
  separates pure SSH drop-in rendering (`wg refresh-ssh`) from VPN activation,
  records per-operation toolchain receipts (`pixi`/`mise`/`sheldon`/`fetch`),
  and removes `user_services.py` from `LEGACY_PERSONAL_FILES` (`5 → 4`).
- **Single-pass keyless/unlock sync & Writer Gate lock (`#55`):**
  [commands.rs](../app/src/cli/commands.rs) performs fail-closed pre-apply key
  acquisition when `rbw` is unlocked and eliminates the redundant full second
  apply/reconcile pass. Non-dry-run `sync` and `upgrade` share the outer Writer
  Gate lock (`U → R → D`), hardened Python `node_lock`, gated `.chezmoiignore`
  (`lstat` + `secrets` + `machines/**`), deployed-target WG/SSH digests, and
  hook recursion/flag guards. Verified by first-boot and crash/lock/ack-isolation
  recovery tests in [check_reconcile.py](../tests/check_reconcile.py),
  [check_app.py](../tests/check_app.py), and [check_upgrade.py](../tests/check_upgrade.py).
- **Proof-based handoffs, `initramfs` recovery & companion boundary (M3 PR 3):**
  explicit `Deselect` / `Replace` / `Transfer` helpers in `reconcile/handoff.py`
  protect APT ↔ Fetch and Pixi/Fetch ↔ Mise transitions; `/var/lib/dotfiles/managed-system-files`
  tracks `# initramfs-sha256:` across both Python [system.py](../app/runtime/reconcile/system.py)
  and Rust [doctor.rs](../app/src/doctor.rs) so skipped or failed rebuilds
  retry reliably; declarative `companions` in `reconcile.json` report absent
  companions as `Pending` (`Companion (<id>)`) while blocking built-in
  `user-services` from stopping or pruning transferred units.

### M4 — Deliver the engine and runtime together (completed)

**Execution boundary (#58).** Keep one Cargo package. Hardware and companions
share [provider_exec.rs](../app/src/provider_exec.rs). The companion call is
inverted: Python passes a declared ID and flags to the hidden `dotfiles
__companion` filter and consumes its JSON result. Rust validates the provider
path, restricts its environment and bounds execution. Passive SSH sets
`DOTFILES_PASSIVE_PROBE=1` and `DOTFILES_VPN_AUTO=0`; [underlay setup](../app/src/underlay.rs)
precedes the [WireGuard lifecycle lock](../app/src/wg.rs).

**Distribution (#59).** [Cargo staging](../app/build.rs) and the
[Linux archive](../app/package_release.py) use the same layout:
`<prefix>/dotfiles` plus `<prefix>/libexec/dotfiles/` containing Reconcile,
Fetch, Alma sandbox, machine and `RUNTIME_VERSION`. Only `dotfiles`
is exposed at the root. The canonical executable selects the prefix. Missing,
unsafe or version-mismatched runtimes stop sync and upgrade before writes;
neither `PATH` nor home-directory helpers are fallbacks. The Chezmoi modifier
[agent-reconcile.py](../.chezmoitemplates/agent-reconcile.py) is source-only,
not an installed runtime entrypoint.

**Cold start.** Direct Chezmoi apply prefers a validated exact-pin mise shim.
A full checkout can run the source reconciler. On a thin non-root install the
hook verifies the pinned platform archive against `SHA256SUMS`, unpacks it in
private temporary storage, checks the runtime and runs reconciliation once.
The stage is discarded on exit; mise owns the persistent install. Managed sync
skips the hook to avoid a second pass.

**Cutover and rollback.** Keep the previous mise installation. To try an older
installed packaged version, set `previous` to its exact version and run
`mise exec "github:xiaosq2000/dotfiles@$previous" -- dotfiles __runtime-check`,
then repeat with `doctor --json`. For a persistent rollback restore the matching
source revision and pin before applying. Never mix helpers across versions.
Pre-archive releases need their matching Chezmoi source and legacy scripts.

### M5 — Native sandbox engine and modular TUI control plane

| Change | Status | Scope |
| --- | --- | --- |
| PR 1 | Completed (#65) | [Native Rust jail](../app/src/jail/) powers `dotfiles jail` and the doctor backend check. Retire `app/runtime/agent-jail` from the source and archive. Verify plans and live enforcement with [check_agent_jail.py](../tests/check_agent_jail.py). |
| PR 2 | Completed (#66) | Each [TUI page](../app/src/tui/pages/) owns its rendering, shortcuts and footer hints. [Shared widgets](../app/src/tui/widgets/) provide layout, text formatting and checklist navigation. |
| PR 3 | Completed | [app/src/jail/overrides.rs](../app/src/jail/overrides.rs) shares persistent defaults and policy validation across the launcher, `dotfiles agent jail`, doctor and the Agents/Safety TUI panels. |

## Review table for independence

Use this table when reviewing a change. Each row names a user goal, the
mechanism that owns it, and a concrete check that other behavior stays
untouched.

| User goal | Owning mechanism | Change one thing; check what stays unchanged |
| --- | --- | --- |
| 1. Run a compatible version | Versioned engine and runtime | Upgrade the engine; personal files survive. |
| 2. Choose the desired environment | Profile and bundle selection | Edit tags; install targets and upgrade eligibility stay fixed. |
| 3. Establish a usable base | Ordinary files and tool installation | Remove credentials; shell and selected user tools still work. |
| 4. Protect private resources | Identity, protected files and sandbox policy | Remove a sandbox backend; the agent never runs unprotected. |
| 5. Apply only authorized changes | Approved plan and executor | Change the catalog after approval; no stale operation runs. |
| 6. Add optional capabilities | Provider contracts and adapters | Remove lab networking; generic SSH and local controls remain. |
| 7. Finish or recover a change | Ownership checks and completion records | Interrupt a handoff; the existing resource remains usable. |
| 8. Inspect the environment | Passive probes and diagnostics | Refresh status; no login, service start or package change. |
| 9. Operate through one interface | CLI/TUI and action dispatch | Remove hardware cards; other pages and shortcuts still work. |

Later choices (optional add-ons, hardware controls, or UI layout) must not force
earlier foundations (version checks, bundle selection, keyless setup, sandboxing,
or upgrade locks) to be redesigned. Two splits matter most: ordinary vs protected
files, and running an approved change vs confirming its completion. Prove each
split with tests; moving code into crates does not prove independence on its own.
Track first-run success, unchanged second syncs and recovery separately for each
user scenario.

## Test harness updates

Already in place:

- `mise run check` always builds and tests the local checkout binary unless
  `DOTFILES_USE_EXTERNAL_APP_BIN=1` and `DOTFILES_APP_BIN` are both set.
- `mise run dual-profile` (also wired into `mise run check` and CI `app`) runs
  the same binary against the assembled clean sample (rootless server) and an
  isolated copy of a representative existing profile.
- `mise run app:check` and CI run `tui::` tests (including dual-profile TUI
  snapshots) with an empty temporary `HOME` and isolated `XDG_*` paths
  automatically.
- [check_repo_invariants.py](../tests/check_repo_invariants.py) enforces both
  passive SSH guards and separates shared-code checks from fleet checks.
- [check_release.py](../tests/check_release.py) verifies archive membership,
  permissions and architecture, then runs the unpacked engine outside the
  checkout. The clean profile tests a rejected checksum and a successful
  offline bootstrap through the real Chezmoi hook.

## After the four demonstrations

- Split into a public engine and a thin Starter only after checking the
  exported trees and history for private data. Keep personal policy additions
  in namespaced overlays: Chezmoi replaces same-name arrays. Preserve the
  [software collection rules](../README.md#dashboard) and native Neovim
  plugin ownership. Do not hard-code tab counts or fleet names.
- Add a disposable container trial, adoption guide (`AI_ADOPT.md`) and short
  recordings of the dashboard, agent isolation and rootless setup. Do not
  advertise live platform support based only on fixture tests.
- Verify Linux amd64/arm64 archives. Prepare macOS compilation separately
  from device testing of services, process/network probes, downloads, fonts
  and sandbox enforcement. Never fall back to unisolated agent execution.

## Verification for each implementation PR

Use an isolated worktree outside this source tree. Record the tested commit,
profile, checks and any skipped live tests. Keep personal outputs out of PRs.

```sh
mise run app:check
mise run check
```

Run the milestone-specific fixtures above as they land. Repository checks alone
do not prove that a clean install or a live migration works.
