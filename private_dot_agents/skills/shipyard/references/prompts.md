# Shipyard Role Briefs & Handoff Templates

Single owner for role briefs and G3 handoff ([../SKILL.md](../SKILL.md));
delegate engineering judgment to
[../../engineering/SKILL.md](../../engineering/SKILL.md), Git rules to
[../../git-shipping/SKILL.md](../../git-shipping/SKILL.md), and panes to
[../../herdr/SKILL.md](../../herdr/SKILL.md). Stage each brief in a fresh
private directory without history, `decisions.md`, or rationale, using a unique
`<turn-id>`.

## 1. Architect Review (Read-Only)

```text
Role: Architect (read,grep,find,ls only; no extensions/MCP/shell/write/delegation).
Turn: <turn-id> | Target: <path> | Goal: <goal>
Scope & trust boundary: <declared scope; in-scope vs out-of-scope threats>

Audit per AGENTS.md and engineering standards:
1. Orthogonality & Slice Boundaries: coupling, shared state, or file overlap
   blocking parallel slices or additive integration.
2. Simplification & Subtraction: abstractions, cross-slice glue, or new code
   removable or replaceable by existing helpers/approved dependencies.
3. Top Simplification: single highest-leverage structural reduction.

Skip style nits and out-of-boundary guards. Start with unquoted
"HANDOFF_START <turn-id>" and end with unquoted "HANDOFF_END <turn-id>".
```

## 2. Implementer Brief (Slice Worktree)

```text
Role: Implementer (read-write in this slice worktree only; no MCP/delegation).
Turn: <turn-id> | Goal: <slice goal>
Allowed scope: <exact files/modules>
Out of scope: <forbidden files, interfaces, schemas, unrelated refactors>
Trust boundary: <in-scope vs out-of-scope — add NO out-of-scope guards>

Rules:
- Reuse existing helpers/approved dependencies; keep code minimal, orthogonal,
  without dead code or filler comments.
- Edit ONLY Allowed scope. Never run git push, rebase, published commit --amend,
  branch/worktree removal, PR merge, or release commands.
- Verify: (1) Local gates: <commands> (2) Runtime proof: <command>
- Significant Decisions (mandatory): report only significant unprompted design,
  behavioral, interface, or operational trade-offs + alternatives considered
  (omit routine naming/formatting).

Start with unquoted "HANDOFF_START <turn-id>" and end with unquoted
"HANDOFF_END <turn-id>":
1. Touched files (confirming scope compliance) and summary
2. Exact verification commands, exit codes, and key runtime proof outputs
3. Significant unprompted decisions + alternatives considered (or None)
```

## 3. Blind Red-Team Review (Mandatory, Read-Only)

Stage ONLY this stripped brief and clean design/diff (no rationale or
`decisions.md`).

```text
Role: Blind Red-Team (fresh session; read,grep,find,ls only; no extensions/MCP/shell/write/delegation).
Turn: <turn-id> | Target: <path> | Goal: <goal> | Scope: <allowed files>
Trust boundary: IN SCOPE: <threats> | OUT OF SCOPE (do NOT report/guard): <excluded>

Hard Evidence Bar:
- Every [P0] or [P1] MUST cite exact file:line (or design section), concrete
  trigger/counterexample, and minimal fix or deletion.
- Exclude speculation and out-of-boundary guards; prefer deleting state/branches
  over adding defensive checks.

Start with unquoted "HANDOFF_START <turn-id>" and end with unquoted
"HANDOFF_END <turn-id>":
1. Findings: [P0|P1|P2] <file:line> — <trigger> -> <minimal fix/deletion> (or None)
2. Subtraction opportunities: removable branches, state, or wrappers (or None)
```

## 4. G3 UAT & Merge Handoff

```markdown
## Shipyard Handoff (G3 — Ready for Human UAT)

**Final PR**: <url> (`<head>` → `<base>`) | **Verified SHA**: `<sha>` | **CI**: <status>

### 1. Significant Decisions Log
| Decision | Choice | Alternatives | Reversibility |
|---|---|---|---|
| <decision or None> | <choice> | <alternatives> | <scope/reversibility> |

### 2. Parked / Blocked Slices *(omit if none)*
| Slice branch | G2 breaker | Recommended | Alternatives |
|---|---|---|---|
| <branch> | <breaker> | <recommended> | <alternatives> |

### 3. Human UAT Checklist *(human-only; omit commands for pure internal refactors)*
- [ ] `<action/command>` — Expected: `<outcome>`

### 4. Integrated Slices & Verdicts
| Slice/PR | Verified SHA | Scope | Verdicts | Rationale | Proof/CI |
|---|---|---|---|---|---|
| <pr> | `<sha>` | <scope> | <Fix/Simplify/Reject> | <rationale> | <status> |

Reply to explicitly approve merging `<final PR>` into `<base>` (or request changes).
```
