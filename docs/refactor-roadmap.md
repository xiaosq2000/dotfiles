# One dotfiles for a new researcher and an existing installation

**Next demonstration:** run the same build twice. A new researcher gets a useful
Linux environment without the maintainer's data. An existing user keeps their
shortcuts, hardware controls, network, credentials and agent protections.
Neither user maintains a second copy of the app.

This is a plan, not installation instructions. Baseline: 2026-12-20, `main`
at `e5a03cd`. Follow [App direction](../README.md#app-direction) and
[repository rules](../AGENTS.md). Keep the current name and one CLI/TUI.
Do not split repositories, publish a release or move live resources to run the first demo.

## What users must be able to do

| User | What they do | What must not happen |
| --- | --- | --- |
| New Linux user | Preview a small install, select tools, apply, open Software, change theme and inspect an upgrade plan. | No personal machine names, credentials, private assets or lab connections required. Existing file conflicts are visible before writes. |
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
permission. Start with Core and Development. Candidate choices for later:
AI Agents, Research, Desktop, CJK, Secrets and Lab Network. Selecting Secrets
must not implicitly opt a shared host into a personal vault.

## Delivery order and acceptance tests

### M1 — Show a clean environment alongside the current one (next PR)

1. Build a **small, explicitly selected sample source** in this repository.
   Use a fictional profile, a theme and a useful set of tools. Include no
   personal overlays, encrypted files, private inventory or companion binaries.
   An empty home with the full personal source tree is not this test.
2. Reuse the isolation pattern in [the container fixture](../tests/chezmoi_fixture.py):
   separate home, configuration, state, cache and disposable source repository.
   Keep the caller's Git hooks, login files and services untouched. Use offline
   fixtures in CI; distinguish simulated installs from a real container smoke test.
3. Show a preview listing planned tools, file conflicts, system work and
   credential requirements. Seed an existing user file; cancelling leaves it
   unchanged. Apply the accepted plan, open the dashboard, preview an upgrade,
   change only the theme and repeat sync. The second unchanged sync should do
   no additional managed work.
4. Run that **same binary** against a representative existing profile in
   isolation. Compare selected tools, visible actions, shortcuts, privacy
   masking, agent restrictions and topology with the baseline. Use synthetic
   data for public tests; check real devices privately before removing old paths.

**Exit:** one reproducible demo command, both profiles passing, and a short
list of any remaining assumptions about the original user. Treat a hidden
dependency as a finding to fix, not a reason to copy private files into the sample.
No new installer UI or general plugin framework is needed for this milestone.

### M2 — Move one hardware control without changing its use (PR 2b)

Pilot the battery charge limit. A supported laptop still shows the same
control and shortcut. A server with no hardware cards hides Hardware.
Changing the device implementation must not require an engine rebuild.
Keep the built-in fallback until a side-by-side comparison passes; only one
implementation may act on the device at a time.

- Start with a read-only card and an explicit user action. Keep the external
  data format small and versioned. Adapt it to [ControlCard](../app/src/tui/cards.rs)
  internally. Expose stable action IDs, not internal Rust enums or arbitrary
  commands supplied by a status response.
- Use short-lived processes, no daemon. Share discovery, version checks,
  output limits, error reporting and timeouts. Test invalid JSON, incompatible
  versions, duplicate IDs, missing tools, masked output and a stuck provider.
  Run probes in [background jobs](../app/src/tui/jobs.rs), never during rendering.
- Keep passive probes separate from authorized writes. Discovering help must
  not execute an arbitrary provider. Only explicitly trusted providers may
  run automatically. Do not forward secrets by default. Interactive authentication
  belongs to an explicit foreground action.

Candidate entry points from PR 2b, **not a frozen API**:

| Entry | First acceptance test |
| --- | --- |
| `ext/dotfiles-<cmd>` | Help lists the command; explicit invocation preserves arguments and exit status without shadowing built-ins. |
| `hardware.d/` | A provider adds a card; missing, malformed or slow output does not stall other pages. Target a two-second probe deadline. |
| `fleet.d/` | Synthetic nodes and edges render at all supported widths, including local-only fallback. Privacy mode hides sensitive details. |
| `doctor.d/` | CLI and Safety report the same finding; querying does not start a connection or request credentials. |
| `reconcile.d/` | **M3 only:** a selected but not-yet-installed companion reports pending; no unrelated domain runs or deletes its resources. |

Prove the hardware path first. Add the other entry points as real consumers
need them, rather than implementing five separate execution systems.

### M3 — Make sync safe to interrupt and easy to resume (PR 2c)

| User sees | Meaning | Next step |
| --- | --- | --- |
| Ready | The requested result was verified. | None. |
| Pending | A selected task needs a prerequisite, permission or credential. | Name the missing condition and how to retry. |
| Not selected | The user did not request this capability. | No action and no warning. |
| Unsupported | This machine cannot provide it. | Explain the limitation; never silently bypass isolation. |
| Failed | An attempted operation failed. | Identify the affected item and a safe recovery action. |

These are display semantics, not replacements for existing machine-readable
statuses or exit codes. Distinguish optional pending work from an unmet
required task. Never claim the whole machine is ready when a required task failed.

- **First install:** deploy ordinary files and the tools needed for credentials
  without requiring a key. Use an existing identity when available. Otherwise
  obtain one only on authorized hosts, then apply protected targets. Verify that
  unlocking later does not reinstall unrelated tools or repeat the entire sync.
- **Do not blindly reorder domains.** The [current order](../dot_local/libexec/dotfiles/reconcile/common.py)
  is `secrets → system → toolchain → skills → integrations → user-services`.
  Preserve system installation before Fetch cleanup. Test first boot without
  a vault client, a locked vault, a shared host and a host without system privileges.
- **Upgrade:** keep sync separate from upgrade. Revalidate the approved catalog
  under lock, record work before mutation, reconcile only affected domains,
  then confirm completion. A failed or deferred acknowledgement retains the
  recovery record. [Recovery tests](../tests/check_upgrade.py) must show that
  `upgrade --recover` does not approve more upgrades.
- **Ownership:** name the current owner of each managed file, service or
  artifact. Stage and verify the replacement before transferring ownership.
  On failure keep the old resource usable. Test both package handoff and an
  interrupted move to an extension before enabling automatic cleanup.
- **Automatic hooks:** specify owner, domain, triggers and inputs. Respect
  dry-run, permission limits, skipped external downloads and existing trigger
  restrictions. Hooks must not recursively launch a full sync.

### M4 — Deliver the engine and runtime together (PR 3a/3b)

1. Package the binary, Reconcile, Fetch, agent jail and schemas as a matched
   release. Test the unpacked archive without this checkout. Reject an
   incompatible runtime before writes. Keep the previous working version
   available until verification succeeds. The Starter pins one engine version.
2. Use a Cargo workspace for shared platform helpers, the core binary and
   optional Linux lab networking. Keep generic SSH, tunnels and multiplexing
   usable without lab networking. Move personal VPN and device logic to
   `ops` only after the M2 and M3 tests pass.
3. Preserve passive SSH guards (`DOTFILES_PASSIVE_PROBE=1`,
   `DOTFILES_VPN_AUTO=0`). Run [underlay setup](../app/src/underlay.rs)
   **before** taking the [WireGuard lifecycle lock](../app/src/wg.rs).
   Test direct reachability without a VPN and prevent recursive recovery.
4. Compare both profiles and verify daily workflows on active machines before
   retiring built-ins. Keep a documented way back for each cutover.

## How to review independence

Use this table when reviewing a change. A row names a user requirement (FR),
the mechanism responsible (DP) and a concrete check that another result stays
independent. Delivery milestones are not the order in which every command runs.

| FR | Responsible design (DP) | Change one thing; check what stays unchanged |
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

The design goal is a **lower-triangular** dependency matrix: later choices
must not force earlier requirements to be redesigned. Two splits matter most:
ordinary vs protected files, and executing an approved change vs confirming
its completion. Verify each direction with tests; a drawing or a crate split
alone does not prove independence. Track first-run success, unchanged second
syncs and successful recovery separately for each user scenario.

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
unset DOTFILES_APP_BIN
mise run check
```

Also run TUI tests with an empty temporary home and isolated XDG directories,
keeping Cargo and Rust toolchain caches available. Run the milestone-specific
fixtures above as they land. The repository checks alone do not prove that
a clean install or a live migration works.
