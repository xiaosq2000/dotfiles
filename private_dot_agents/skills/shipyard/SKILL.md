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
  to `herdr`. Do not duplicate their mechanics here.
- **Safety**: never bypass `dotfiles jail`, credential isolation, or protected
  branch rules. Never silently skip Red-Team review; use the HITL relay pack
  when automated channels are blocked.
- **Templates**: read [references/prompts.md](references/prompts.md) before
  dispatching roles or writing the G3 handoff.

## Default Roster (Resolve Concrete Models via `AGENTS.md` or Phase 0)

| Role | Tool / model class | Owns | Boundary |
| --- | --- | --- | --- |
| **Orchestrator** | Primary agent (high-reasoning orchestrator) | Sole HITL owner; contract, DAG slicing, dispatch, sanity/unslop pass, fact-check verdicts, decision log, Git/PR/CI, G3 handoff | Direct edits only for tiny mechanical fixes (`<= 20` lines) |
| **Architect** | Independent read-only architect subagent | Design and full-series diff review via MIT Axiomatic Design | Strictly read-only |
| **Implementer** | `pi` (`<provider>/<model>:high`) | Code, tests, local gates, runtime proof, taste-decision reporting | Read-write in slice worktree; never push, merge, or release |
| **Red-Team** | `pi` (`<provider>/<model>:xhigh`) | Blind design-risk and per-PR diff review for real defects | Strictly read-only, fresh session per round; bound by Trust Boundary + Evidence Bar |

Keep concrete private/preferred model slugs in your private `AGENTS.md` overlay
or declare them in the Phase 0 contract; never hardcode unreleased or private
model identifiers in public repositories.

## Design Axioms (MIT Axiomatic Design)

Apply Nam Pyo Suh's two axioms to architecture review and PR slicing:

1. **Independence Axiom**: map each functional requirement to an orthogonal
   module, config, or interface so changing one leaves others untouched.
   Orthogonal file and interface boundaries define which slices can run in parallel.
2. **Information Axiom**: among independent designs, pick minimum complexity
   (fewest concepts, states, branches, and special cases). This governs both
   subtraction and human reviewability.

## Branch Topology & HITL Gates

Base branch defaults to `dev` (or the repository `AGENTS.md` base branch) and
stays lean — never merge into it without G3 approval.

- **Series (multi-PR)**: branch `feat/<topic>` from `<base>` and push it as the
  integration target. Run orthogonal slices concurrently in separate out-of-repo
  worktrees (`feat/<topic>-<nn>-<slug>`). Auto squash-merge passing slice PRs
  into `feat/<topic>` sequentially (rebase and re-verify on integration). After
  all slices land and pass full-series Architect review, open one final PR
  (`feat/<topic>` → `<base>`) for remote CI and stop at **G3**.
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

## `pi` Dispatch Channels (Auto-Detect, Fail-Closed)

1. **Direct `pi -p`** (when `pi --list-models` lists available models):
   - Implementer: `pi --model <provider>/<model>:high --no-session --no-mcp -p "@<brief>"`
   - Red-Team: `pi --model <provider>/<model>:xhigh --tools read,grep,find,ls --no-session --no-mcp -p "@<brief>"`
2. **Sibling `herdr` pane** (when `HERDR_ENV=1` and `herdr status` succeeds):
   split with `--no-focus`, launch `--kind pi` with the matching `--model` and
   read-only flags, and drive via `herdr`. Start a fresh read-only session per
   Red-Team round; never reuse the Implementer session.
3. **HITL Relay Pack** (when sandbox/credential isolation blocks 1 and 2):
   write self-contained brief, diff, and exact copy-paste command to
   `/tmp/<topic>-review/`, pause, and continue once the user returns the output.

## Phase 0: Contract Before Code (`<= 15` Lines)

Read repository `AGENTS.md` (and roadmap if present), then draft 6 items for **G1**:

1. **Goal**: one-sentence user-facing change or deletion.
2. **Mode & cadence**: `Series` or `Single-PR`; `interactive` (default) or
   `overnight`; `<base>` and `feat/<topic>` (if `Series`).
3. **Trust boundary**: explicit in-scope vs. out-of-scope threats (e.g.,
   single-operator local host does not defend against hostile same-UID processes
   or local `PATH` shadowing; public/credential boundaries stay fail-closed).
4. **Verification & runtime proof**: repo gates plus at least one real
   behavioral check (CLI run, dry-run diff, or integration probe).
5. **Readability sizing**: heuristic **net added prod LOC** (`added - deleted`,
   excluding tests, fixtures, and lockfiles): soft `~500`, review check `~800`.
   Governed by human reviewability — homogeneous/mechanical diffs may exceed with
   a 1-line rationale in the PR; small diffs mixing orthogonal concepts must
   still be split or simplified.
6. **Authorization & stop point**: default authorizes auto squash-merge into
   `feat/<topic>` and stops at **G3**; state explicitly if **G4** is included.

**Circuit breakers (G2)**:
- A slice exceeds 2 review-fix or CI-retry rounds, or still has a verified `P0`
  after 2 rounds.
- A fix alters public CLI, external schema, DB migration, or dependency policy
  outside plan, or crosses the trust boundary.
- Net prod LOC exceeds `~800` with genuinely tangled concepts that cannot be
  cleanly split or simplified.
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

## Phase 2: Parallel Slice Loop & Anti-Bloat Gate

Maintain `/tmp/<topic>-review/decisions.md` across all waves:
- Irreversible or cross-boundary choices hit **G2** (never guessed silently).
- Reversible local taste and design decisions not specified in the user's prompt
  are resolved by the Information Axiom (simplest option) and appended
  immediately with the other options considered.

Run wave by wave (parallel within each orthogonal wave, sequential on integration):

1. **Implement**: dispatch Implementer with spec, file scope, trust boundary,
   runtime proof command, and mandatory taste-decision reporting.
2. **Sanity & unslop (Orchestrator)**: verify `git diff --numstat`, net prod LOC
   and readability, local gates, and real runtime proof output; strip dead code,
   scope drift, and filler comments; append decisions to `decisions.md`.
3. **Blind Red-Team**: save clean diff + stripped brief (goal, trust boundary,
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
5. **Patch & integrate**: dispatch approved `Fix`/`Simplify` items only (or edit
   directly if `<= 20` lines). Re-run gates and runtime proof; re-review at most
   once if `P0` or semantics changed (max 2 rounds). Open PR per `git-shipping`,
   verify CI (or full local gates if `feat/<topic>` has no remote CI), and auto
   squash-merge Series slices into `feat/<topic>`.
6. **Series closing pass (`Series` only)**: run full gates + end-to-end proof on
   `feat/<topic>`, run **Architect** on `<base>...feat/<topic>` to strip cross-PR
   glue, then open the final PR targeting `<base>`.

## Phase 3: UAT Handoff & Release Gate (G3 → Optional G4)

1. Push every verifiable check into Phase 2 automated proof. Limit the Human UAT
   checklist (`<= 5` items; 0 commands for pure internal refactors) strictly to
   what agents cannot or must not test:
   - Privileged host operations (`sudo`), real host credentials, or irreversible
     external side effects.
   - Perceptual/ergonomic UX (TUI/GUI layout, keybindings, rendered figures/PDFs,
     CLI feel) or real hardware/network behavior.
   - Research inspection: W&B/TensorBoard training curves, rollout media,
     rendered paper figures/PDF pages, and multi-seed compute promotion.
   - Taste, scientific assumptions, and implicit trade-offs (Decision Log),
     critical `Reject`/`Simplify` audits, and trunk accountability.
2. Deliver the ROI-ordered G3 handoff via [references/prompts.md](references/prompts.md).
3. Merge into `<base>` only on explicit user approval; run **G4** only when in
   contract and after G3 sign-off.

## Research Repos (`academic-research` Overlay)

When invoked in a research `<code-repo>` or `<paper-repo>`, layer
`academic-research` rules automatically:

- **Proof & compute ceiling**: map Phase 2 runtime proof to `academic-research`
  Stage 1 CPU probes (nonzero grad, zero split intersection, schema/unit checks,
  headless render non-blank check) and Stage 2 (`5–10` min real-update pilot).
  When authorized in G1, `overnight` runs may advance through a Stage 3
  **single-seed pilot (`seed=0`)** inside a persistent `herdr` pane (after GPU
  and host-RAM checks) with live curves and rollout media. Never launch
  multi-seed Stage 4 sweeps without G3 human approval.
- **Scientific control**: record unprompted local hyperparameter, initialization,
  preprocessing, or plotting choices in `decisions.md`. Any change affecting
  baseline fairness, data splits, evaluation metrics, or theorem hypotheses
  triggers **G2** (never resolved silently).
- **Audit persistence**: keep routine engineering slice diffs in
  `/tmp/<topic>-review/`; archive Pre-GPU protocol/math-to-code or
  pre-submission audits under `<code-repo>/reviews/YYYY-MM-DD-<stage>-audit/`.
- **Hard exclusions**: never use `/shipyard` to autonomously rewrite
  human-authored manuscript prose or merge `<paper-repo>` `dev` directly into
  Overleaf `main` (use `academic-research` `publish/<topic>` allowlist sync).
