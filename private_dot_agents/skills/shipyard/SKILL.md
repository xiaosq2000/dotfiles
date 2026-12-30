---
name: shipyard
description: >-
  Manual-only HITL autonomous shipping orchestrator with MIT Axiomatic Design review,
  parallel PR slices, blind red-team review, taste-decision logging, and UAT gating.
  Use ONLY when the user explicitly invokes /shipyard, $shipyard, or /skill:shipyard,
  or explicitly asks to run the shipyard workflow. Do not auto-invoke.
disable-model-invocation: true
---

# Shipyard

High-autonomy, parallel, HITL-gated delivery protocol for features, refactors,
overnight builds, and releases: **Contract → Dual Review & DAG → Parallel Slice
Loop → UAT Handoff**.

- **Composition**: delegate Git, worktree, PR, and CI operations to
  `git-shipping` and repository `AGENTS.md`; delegate sibling-pane agent control
  to `herdr`; layer any active domain skill (e.g., `academic-research`) or
  repository `AGENTS.md` for domain verification proofs, resource ceilings,
  audit paths, and hard exclusions. Do not duplicate their mechanics here.
- **Safety**: never bypass configured sandboxing/jail, credential isolation, or
  protected branch rules. Never silently skip Red-Team review; fall back to the
  HITL relay pack when automated channels are blocked.
- **References**:
  - [references/prompts.md](references/prompts.md): role briefs and G3 handoff
    template.
  - [references/commands.md](references/commands.md): concrete CLI command
    recipes (channel probing, worker dispatch, diff export, HITL relay pack, and
    integration commands).

## Roles & Isolation Boundaries

| Role | Execution profile | Owns | Boundary |
| --- | --- | --- | --- |
| **Orchestrator** | Primary high-reasoning agent | Sole HITL owner; contract, DAG slicing, dispatch, sanity/unslop pass, fact-check verdicts, decision log, Git/PR/CI, G3 handoff | Direct edits only for tiny mechanical fixes (never feature work) |
| **Architect** | Independent read-only subagent | Design and full-series diff review via MIT Axiomatic Design | Strictly read-only |
| **Implementer** | Isolated coding worker (high reasoning) | Code, tests, local gates, runtime proof, taste-decision reporting | Read-write in slice worktree only; never push, merge, or release |
| **Red-Team** | Independent read-only reviewer (highest reasoning) | Blind design-risk and per-PR diff review for real defects | Strictly read-only, fresh session per round, zero implementation rationale; bound by Trust Boundary + Evidence Bar |

Resolve concrete tools and model slugs from user/repository `AGENTS.md` or the
Phase 0 contract.

## Design Axioms (MIT Axiomatic Design)

Apply Nam Pyo Suh's two axioms to architecture review and PR slicing:

1. **Independence Axiom**: map each functional requirement to an orthogonal
   module, config, or interface so changing one leaves others untouched.
   Orthogonal file and interface boundaries define which slices can run in parallel.
2. **Information Axiom**: among independent designs, pick minimum complexity
   (fewest concepts, states, branches, and special cases). This governs both
   subtraction and human reviewability.

## Branch Topology & HITL Gates

Base branch defaults to the repository's default branch, or the base branch
declared in repository `AGENTS.md`, and stays lean — never merge into it without
G3 approval.

- **Series (multi-PR)**: branch `feat/<topic>` from `<base>` and push it as the
  integration target. Run orthogonal slices concurrently in separate worktrees
  (`feat/<topic>-<nn>-<slug>`, placed per `git-shipping` / repository `AGENTS.md`).
  Auto squash-merge passing slice PRs into `feat/<topic>` sequentially (rebase
  and re-verify on integration). After all slices land and pass full-series
  Architect review, open one final PR (`feat/<topic>` → `<base>`) for remote CI
  and stop at **G3**.
- **Single-PR**: branch directly from `<base>`, open PR targeting `<base>`, and
  stop at **G3**. Call Architect before coding when design trade-offs exist;
  skip only when the design path is uniquely determined.

| Gate | Trigger | Orchestrator deliverable | Human action |
| --- | --- | --- | --- |
| **G1 Approval** | Before first code edit | 6-item contract + review summary & slice DAG (when applicable) | Approve scope, trust boundary, cadence, and slices |
| **G2 Circuit Breaker** | Any breaker fires | 1-paragraph fact summary + 2–3 options (recommended first) | Decide path (or resolved at G3 if `overnight`) |
| **G3 UAT & Merge** | Final PR → `<base>` has green CI | ROI-ordered handoff (Decision Log, parked items, Human UAT, PR table) | Run UAT and approve merge into `<base>` |
| **G4 Release** *(optional)* | After G3 (only if in contract) | `chore(release)` PR + green CI | Approve merge and tag/push |

Between gates, execute autonomously without interrupting the user.

## Worker Dispatch & Channel Fallback (Fail-Closed)

Select the first available channel; never silently skip Red-Team review:

1. **Direct headless worker**: non-interactive CLI dispatch executed inside the
   target worktree. Enforce an explicit read-only tool allowlist and a fresh
   ephemeral session for every Red-Team round.
2. **Sibling `herdr` pane**: when direct headless execution is unavailable and
   running inside Herdr (`herdr` skill), launch a fresh sibling pane/session per
   role and per Red-Team round; never reuse the Implementer session for review.
3. **HITL Relay Pack**: when sandbox or credential isolation blocks channels 1
   and 2, write a self-contained brief, clean diff, and exact copy-paste command
   to `/tmp/<topic>-review/`, pause, and resume once the user returns the output.

Use the verified CLI recipes in [references/commands.md](references/commands.md)
rather than probing flags ad hoc.

## Phase 0: Contract Before Code

Read repository `AGENTS.md` (plus roadmap or active domain skill if present),
then draft 6 concise items for **G1**:

1. **Goal**: one-sentence user-facing change or deletion.
2. **Mode & cadence**: `Series` or `Single-PR`; `interactive` (default) or
   `overnight`; `<base>` and `feat/<topic>` (if `Series`).
3. **Trust boundary**: explicit in-scope vs. out-of-scope threats (grounded in
   repository `AGENTS.md` or system architecture).
4. **Verification & runtime proof**: repo gates plus at least one real
   behavioral check (execution, dry-run diff, or integration probe, plus any
   active domain-skill proof stages).
5. **Slicing & reviewability**: slice by orthogonal concepts and human
   reviewability — each slice owns one coherent, independently revertible
   concern; split or simplify whenever orthogonal concepts become tangled.
6. **Authorization & stop point**: default authorizes auto squash-merge of
   passing slices into `feat/<topic>` and stops at **G3**; state explicitly if
   **G4** is included.

**Circuit breakers (G2)**:
- A slice exceeds 2 review-fix or CI-retry rounds, or still has a verified `P0`
  after 2 rounds.
- A fix alters out-of-contract public interfaces, external schemas, migrations,
  or dependencies, crosses the trust boundary, or violates an active domain
  skill's hard boundary.
- A slice becomes conceptually tangled and cannot be cleanly simplified or split
  for human review.
- Verification or review is blocked by sandbox, credentials, or external outages.

**Overnight isolation**: in `overnight` mode, if a slice hits G2, park it on its
own branch (never force-merge or guess across irreversible boundaries), skip
dependent slices, continue orthogonal slices, and surface all parked items at G3.

## Phase 1: Alignment, Dual Review & Slice DAG

1. Resolve ambiguous product or architecture choices in one concise round.
2. Save a clean design draft to `/tmp/<topic>-review/design.md` (no justification
   history) and run **Architect** (MIT axioms + subtraction) and **Red-Team**
   (in-boundary failure modes) in parallel.
3. Build a dependency DAG of independently revertible PR slices grouped into
   parallel waves (non-overlapping file sets per wave), then stop at **G1**.

## Phase 2: Parallel Slice Loop & Review Triage

Maintain `/tmp/<topic>-review/decisions.md` across all waves:
- Irreversible or cross-boundary choices hit **G2** (never guessed silently).
- Reversible local taste and design decisions not specified in the user's prompt
  are resolved by the Information Axiom (simplest option) and appended
  immediately with the other options considered.

Run wave by wave (parallel within each orthogonal wave, sequential on integration):

1. **Implement**: dispatch Implementer with spec, file scope, trust boundary,
   runtime proof command, and mandatory taste-decision reporting.
2. **Sanity & unslop (Orchestrator)**: inspect diff stat and conceptual focus,
   verify local gates and runtime proof output, strip dead code, scope drift,
   and filler comments, and append decisions to `decisions.md`.
3. **Blind Red-Team**: export clean diff + stripped brief (goal, trust boundary,
   evidence bar — zero implementation rationale) to `/tmp/<topic>-review/pr-<n>.diff`
   and run a fresh read-only Red-Team reviewer.
4. **Fact-check & 3-way verdict (Orchestrator)**: never forward raw Red-Team
   output straight to Implementer. Verify each `P0`/`P1` against source code,
   drop hallucinations/speculation, and assign:
   - **`Fix`**: verified correctness, data-safety, or in-boundary security bug.
   - **`Simplify`**: eliminate the failure mode by removing branches, state, or
     abstractions instead of adding guards.
   - **`Reject`**: out of trust boundary, lacks a concrete trigger path, or
     defensive complexity exceeds risk. Log a 1-line rationale; add no guard.
5. **Patch & integrate**: dispatch approved `Fix`/`Simplify` items only (or
   apply tiny mechanical fixes directly). Re-run gates and runtime proof;
   re-review at most once if `P0` or semantics changed (max 2 rounds). Open PR
   per `git-shipping`, verify CI (or full local gates if `feat/<topic>` has no
   remote CI), and auto squash-merge Series slices into `feat/<topic>`.
6. **Series closing pass (`Series` only)**: run full gates + end-to-end proof on
   `feat/<topic>`, run **Architect** on `<base>...feat/<topic>` to strip cross-PR
   glue, then open the final PR targeting `<base>`.

## Phase 3: UAT Handoff & Release Gate (G3 → Optional G4)

1. Push every verifiable check into Phase 2 automated proof. Limit the Human UAT
   checklist (`<= 5` items; 0 commands for pure internal refactors) strictly to
   what agents cannot or must not verify:
   - Privileged operations, live credentials, or irreversible external side effects.
   - Perceptual/ergonomic UX, rendered visual artifacts, or live hardware/network
     behavior.
   - Active domain-skill human gates (e.g., experiment or publication sign-off).
   - Taste/design trade-offs (`Decision Log`), critical `Reject`/`Simplify`
     verdicts, and trunk accountability.
2. Deliver the ROI-ordered G3 handoff via [references/prompts.md](references/prompts.md).
3. Merge into `<base>` only on explicit user approval; run **G4** only when in
   contract and after G3 sign-off.

## Domain Overlays

When an active domain skill (such as `academic-research`) or repository
`AGENTS.md` applies, layer its contracts onto Shipyard without duplicating them
here:

- Map Phase 2 runtime proof and G3 UAT to that domain's staged verification and
  human inspection gates.
- Escalate domain-critical assumptions or resource/compute ceilings to **G2**;
  log reversible local defaults in `decisions.md`.
- Follow domain-specified audit persistence paths and hard exclusions.
