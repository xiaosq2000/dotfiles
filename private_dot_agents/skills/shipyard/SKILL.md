---
name: shipyard
description: >-
  Manual-only HITL shipping coordinator with role isolation, fan-out slice DAGs,
  mandatory blind red-team review, significant-decision logging, and UAT/release
  gates. Use ONLY on explicit /shipyard, $shipyard, /skill:shipyard, or explicit
  user request. Do not auto-invoke.
disable-model-invocation: true
---

# Shipyard

Manual-only, human-gated coordination workflow: **Contract & Pre-G1 Review →
Fan-Out Slice Loop → Serial Additive Integration → G3 UAT (→ Optional G4
Release)**.

## Single-Owner Delegation

Never duplicate delegated mechanics:
- **Shipyard (`SKILL.md`)**: coordination, role isolation, G1–G4 human boundaries,
  fail-closed channels, fan-out DAG, review triage, decisions, and UAT scope.
- **[references/prompts.md](references/prompts.md)** &
  **[references/commands.md](references/commands.md)**: role briefs/G3 template
  and private staging, worker dispatch, scope check, and serial integration CLI
  recipes.
- **[../engineering/SKILL.md](../engineering/SKILL.md)**: orthogonality,
  simplicity, subtraction, reuse, code hygiene, and verification rigor.
- **[../git-shipping/SKILL.md](../git-shipping/SKILL.md)** &
  **[../herdr/SKILL.md](../herdr/SKILL.md)**: Git/worktree/PR/CI mechanics and
  multiplexer pane control.
- **Repo & domain**: `AGENTS.md` and user-activated domain skills supply
  verification commands, hard constraints, and domain human sign-offs.

## Roles & Least-Authority Isolation

Resolve models/tools from `AGENTS.md` or the Phase 0 contract.

| Role | Single owner of | Least-authority boundary |
|---|---|---|
| **Orchestrator** | HITL gates, contract, DAG, private staging, dispatch, scope/hygiene checks, fact-check verdicts, `decisions.md`, Git/PR/CI, handoffs | No repo edits before G1; post-G1 edits limited to tiny mechanical fixes (no feature coding) |
| **Architect** | Slice orthogonality & simplification ([../engineering/SKILL.md](../engineering/SKILL.md)) | Read tools only (`read,grep,find,ls`); no write/edit/shell, extensions, MCP, or delegation |
| **Implementer** | Slice code, tests, local gates, runtime proof, significant-decision report | Read-write in assigned slice worktree & declared scope only; no MCP/delegation; never push, merge, remove worktrees/branches, or release |
| **Red-Team** | Mandatory blind failure-mode & diff defect review | Read tools only (`read,grep,find,ls`); fresh session/round; no extensions/MCP/shell/delegation; zero rationale |

- **Mandatory Blind Red-Team**: required in every topology and cadence; **never skipped**, even on CLI, model, quota, Herdr, or
  sandbox failure.
- **Private channel-specific staging**: never use arbitrary shared paths
  (`/tmp/<topic>-review`), never share full session JSON, and keep Orchestrator
  state (`decisions.md`, raw outputs) invisible to workers and reviewers. Create
  fresh `0700` `mktemp -d` directories per dispatch visible only to intended
  participants; never assume `/tmp` crosses jails and never weaken sandbox,
  mount, or credential restrictions.

## Topologies, Gates (G1–G4) & Channels

`<base>` comes from `AGENTS.md` or remote `HEAD`. Preserve Git safety
([../git-shipping/SKILL.md](../git-shipping/SKILL.md)): no repo edits before **G1**,
explicit human approval for `<base>` merge (**G3**) and release (**G4**), and no
rewriting published history or automatic branch/worktree removal.

- **`Series`**: push `feat/<topic>` from `<base>`, run disjoint-scope slice
  worktrees (`feat/<topic>-<nn>-<slug>`) in parallel DAG waves, integrate
  serially and additively into `feat/<topic>`, then open one final PR
  (`feat/<topic>` → `<base>`) stopping at **G3**.
- **`Single-PR`**: one branch off `<base>` with explicit scope → PR targeting
  `<base>` stopping at **G3** (skip Phase 1 **Architect** only when the design
  path is uniquely determined).

| Gate | Trigger | Deliverable | Human boundary |
|---|---|---|---|
| **G1 Pre-Edit** | Before edits or implementation dispatch | Contract, pre-G1 review, slice DAG | Approve scope, trust boundary, cadence, DAG |
| **G2 Breaker** | Circuit breaker fires | Concise facts + options (recommended first) | Decide now (`interactive`) or at G3 (`overnight`) |
| **G3 UAT & Merge** | Final PR → `<base>` passes proof & CI | ROI handoff ([references/prompts.md](references/prompts.md)) | Run UAT; explicitly approve `<base>` merge |
| **G4 Release** *(opt)* | Post-G3 (only if in G1 contract) | Release PR/plan + green CI | Explicitly approve release merge/tag/publish |

Run autonomously between gates. Dispatch via
[references/commands.md](references/commands.md) in fail-closed order:
1. **Headless `pi` (primary)**: one fresh `--no-session --no-mcp -p` run per
   brief; capture final text in a fresh Orchestrator-private file (no session
   JSON). Non-zero exit **or** missing current-turn `HANDOFF_START`/`HANDOFF_END`
   markers blocks even with output.
2. **Interactive `herdr` fallback**: fresh pane and `pi` session per brief/round
   ([../herdr/SKILL.md](../herdr/SKILL.md)). Never trust terminal tail: require
   clean completion status (`herdr agent get`) plus verified complete current-turn
   `HANDOFF_START`..`HANDOFF_END` handoff, else reject and use HITL.
3. **HITL Relay Pack**: stage stripped packet in a fresh host-visible private
   directory (do not assume jailed `/tmp` reaches host), pause (`interactive`)
   or park at **G2** (`overnight`), and resume only from verified output.

## Phases

### Phase 0: Contract & Breakers

Read `AGENTS.md` (read-only) and draft the **G1** contract: (1) **Goal**; (2)
**Topology & cadence** (`Series` or `Single-PR`; `interactive` default or
`overnight`; `<base>` and `feat/<topic>`); (3) **Trust boundary** (in-scope vs.
out-of-scope threats—no speculative guards); (4) **Verification & runtime
proof** (repo gates + real behavioral execution); (5) **Explicit scope &
fan-out DAG** (disjoint file/interface ownership per wave, independently
revertible); (6) **Authorization** (serial additive integration into
`feat/<topic>`, stopping at **G3**, plus **G4** only if contracted).

**G2 breakers**: a third review-fix or CI-retry round would be needed, or a verified `P0` remains
after round 2; out-of-scope file/interface/schema/dependency edit,
trust-boundary breach, or hard repo/domain violation; colliding/tangled scopes;
or blocked verification/Blind Red-Team (credentials, sandbox, outage, unverified
handoff).

**Cadence**: `interactive` pauses immediately on G2/HITL. `overnight` parks any
G2-blocked slice intact on its branch (never merging unreviewed code, guessing
irreversible choices, or skipping Red-Team), skips DAG dependents, continues
independent waves, and surfaces parked slices at **G3**.

### Phase 1: Pre-G1 Review & DAG

Resolve ambiguity in one concise turn. Stage a rationale-free design draft in separate private
packets and run **Architect** + **Blind Red-Team** in parallel (only Architect may be skipped for a uniquely determined single-PR design). Finalize the
disjoint-scope wave DAG and **stop at G1**.

### Phase 2: Slice Loop & Serial Additive Integration

Keep Orchestrator-private `decisions.md`: escalate irreversible/cross-boundary
choices to **G2**; resolve reversible choices toward minimal complexity
([../engineering/SKILL.md](../engineering/SKILL.md)) and log **significant
decisions only** (real behavioral, interface, or operational alternatives—no
routine conventions or numeric busywork).

Run wave by wave (parallel within a wave; dependent waves branch from
`feat/<topic>` after upstream integration + reverification):
1. **Implement**: dispatch Implementer in slice worktree with goal,
   allowed/out-of-scope paths, trust boundary, proof commands, and
   significant-decision reporting.
2. **Scope, hygiene & proof**: verify `git diff --name-only` stays in scope,
   strip dead code/drift ([../engineering/SKILL.md](../engineering/SKILL.md)),
   verify gates + runtime proof, and update `decisions.md`.
3. **Mandatory Blind Red-Team**: stage clean diff + stripped brief (zero
   rationale or `decisions.md`) in a fresh private packet; run a fresh read-only
   Red-Team session.
4. **Fact-check & verdicts**: verify `P0`/`P1` findings against code (never
   forward raw output) and assign **`Fix`** (verified defect), **`Simplify`**
   (delete state or branches instead of adding guards), or **`Reject`** (out-of-boundary, no concrete trigger, or
   guard cost > risk; log rationale, add no guard).
5. **Additive patch & serial integration**: commit `Fix`/`Simplify` forward only
   (no rebase, published amend, or force-push), re-verify scope + gates + proof,
   and run at most one fresh Blind Red-Team re-review if a `P0` was fixed or
   semantics changed (**max 2 rounds**, else **G2**). In `Single-PR`, open the PR and stop at G3 after verification. In `Series`, merge
   `origin/feat/<topic>` forward if advanced and re-run proof, confirm remote
   and PR head SHAs match expected SHA, merge serially into `feat/<topic>`
   keeping worktrees/branches intact, and reverify `feat/<topic>`.
6. **Series closing (`Series` only)**: run end-to-end gates + proof on
   `feat/<topic>`, run **Architect** on `<base>...feat/<topic>` to strip
   cross-slice glue (plus Blind Red-Team on any behavioral closing fix), open
   final PR → `<base>`, and stop at **G3**.

### Phase 3: G3 UAT & Optional G4 Release

Automate verifiable checks in Phase 2. Restrict G3 Human UAT strictly to
human-only boundaries: live credentials, privileged/irreversible external
actions, perceptual UX/visual/hardware checks, active domain-skill human
sign-offs, and review of significant decisions, `Simplify`/`Reject` trade-offs,
and `<base>` accountability (no commands for pure internal refactors). Deliver
G3 handoff ([references/prompts.md](references/prompts.md)); merge into `<base>`
only on explicit human approval, and run **G4** only if contracted at G1 with
separate explicit human approval.
