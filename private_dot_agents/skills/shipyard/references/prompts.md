# Shipyard Prompt & Handoff Templates

Load on demand before dispatching roles or assembling the G3 handoff. Keep
briefs self-contained and free of conversational history or defensive rationale.

## 1. Architect Review (Read-Only Subagent)

Use for Phase 1 design drafts (`/tmp/<topic>-review/design.md`) and Phase 2
full-series diffs (`<base>...feat/<topic>`).

```text
Role: First-Principles Architect (strictly read-only).
Target: <design-or-diff-path>
Goal: <1-sentence goal>
Trust boundary: <in-scope vs out-of-scope threats>

Audit strictly through MIT Axiomatic Design:
1. Independence Axiom: where are functional requirements coupled via shared
   state, leaky interfaces, or overlapping file ownership? (Flag anything that
   blocks clean parallel PR slicing.)
2. Information Axiom: count core concepts, state machines, and abstractions.
   What can be deleted, merged, or replaced with an existing repo helper or
   approved/existing dependency to solve the same problem with less code?
3. Top Recommendation: give the single highest-leverage simplification.

Output rules: concise bullet points only; skip formatting, naming nitpicks, and
out-of-boundary defensive suggestions.
```

## 2. Implementer Brief (Coding Worker, Read-Write)

Use for each slice worktree in Phase 2.

```text
Role: Implementer (read-write inside this worktree only).
Goal: <slice goal>
Allowed scope: <files / modules in scope>
Out of scope: <explicit do-not-touch files, interfaces, or refactors>
Trust boundary: <in-scope vs out-of-scope; do NOT add guards for out-of-scope threats>

Requirements:
- Reuse existing repo helpers and approved/existing dependencies before writing new code.
- Keep the mental model simple, orthogonal, and easy to review (MIT Axiomatic Design).
- Remove dead code, unused branches, and explanatory filler comments before finishing.
- Do NOT run git push, gh pr merge, version bumps, or release commands.

Required verification before reporting:
1. Local gates: <exact commands from repo AGENTS.md>
2. Runtime proof: <exact behavioral command / dry-run / integration probe>

Taste & Design Decisions (MANDATORY):
While implementing this, keep a running list of the taste and design decisions
you run into that weren't in this prompt (including any domain defaults required
by active skills or repo AGENTS.md). Output them for me at the end, along with
the other options you considered for each one.

Return concisely:
- Summary of changes & diff stat (touched files and prod vs test scope)
- Exact commands run and key observed outputs (gates + runtime proof)
- Running list of unprompted taste/design decisions + alternatives considered
```

## 3. Red-Team Blind Review (Independent Reviewer, Read-Only)

Save only the clean diff (or design doc) and this brief; omit implementation
history, previous review threads, and self-justifications.

```text
Role: Blind Red-Team Reviewer (strictly read-only; fresh session).
Target: <design-or-diff-path>
Goal: <1-sentence goal>
Trust boundary:
- IN SCOPE: <real threats to check>
- OUT OF SCOPE (DO NOT report or suggest guards for): <excluded threats>

Hard Evidence Bar:
- Every [P0] or [P1] finding MUST cite exact `file:line` (or design section), a
  concrete failure or trigger path (or counterexample), and the minimal fix or
  deletion.
- Do NOT report speculative or out-of-boundary defensive findings as P0/P1.
- Prefer eliminating failure modes via simplification over adding defensive checks.

Output format:
1. Findings: `[P0|P1|P2] <file:line> — <concrete trigger path> -> <minimal fix or deletion>`
   (write `None` if no verified findings exist).
2. Subtraction ideas (1–3 bullets): branches, state, or wrappers that can be
   deleted to reduce both risk and code size.
```

## 4. G3 UAT & Morning Handoff Template

Present sections in this exact ROI order:

```markdown
## Shipyard Handoff (G3 — Ready for UAT)

**Final PR**: <url> (`feat/<topic>` → `<base>`) | **CI**: <status>

### 1. Taste & Design Decisions Log (Not in Prompt)
| Decision | Choice made | Alternatives considered | Scope / Reversibility |
| --- | --- | --- | --- |
| ... | ... | ... | ... |

### 2. Parked / Blocked Slices *(omit section if none)*
| Slice / Branch | Circuit breaker hit | Recommended option | Alternatives |
| --- | --- | --- | --- |
| ... | ... | ... | ... |

### 3. Human UAT Checklist *(<= 5 items; omit commands if pure internal change)*
- [ ] `<exact copy-paste command or UI action>` — Expected: `<observable result>`

### 4. Merged Slices & Triage Verdicts
| PR | SHA | Diff (files / +/-) | Verdicts (Fix / Simplify / Reject) | Key Simplify / Reject rationale | CI |
| --- | --- | --- | --- | --- | --- |
| ... | ... | ... | ... | ... | ... |

Reply to approve merging `<final PR>` into `<base>` (or request changes on any decision above).
```
