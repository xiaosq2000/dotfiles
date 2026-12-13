---
description: Review current git diff for correctness, regressions, tests, and hygiene
argument-hint: "[focus or base ref]"
---
Review the current repository diff (staged and unstaged, or against `${1:-HEAD}` if a ref is given).

Focus on:
1. **Correctness & edge cases**: subtle bugs, failure modes, invalid assumptions, error-handling gaps.
2. **Invariants & tests**: missing or weakened tests, broken contracts, silent behavior drift.
3. **Minimalism & security**: unnecessary churn, dead code, accidental secrets/credentials or overly broad permissions.

Report only concrete, evidence-backed findings with exact file paths and line references, ordered by severity. Do not edit files unless explicitly asked.
