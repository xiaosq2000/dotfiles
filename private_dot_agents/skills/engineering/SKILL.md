---
name: engineering
description: >-
  Playbooks for substantive software engineering tasks: investigation, code
  review, debugging, design, behavior-preserving refactoring, and
  implementation. Use when a request involves root-cause analysis, architectural
  or behavioral trade-offs, failure-path risk, or non-trivial verification; skip
  for trivial edits or direct lookups.
---

# Engineering

Load only the playbook matching the active intent. Links are selective lookups,
not obligatory reading; switch playbooks only if the user's goal changes.

## Intent router

| Intent | Default posture | Playbook |
| --- | --- | --- |
| **Investigation** — explain behavior, trace invariants, test feasibility | Read-only | [playbooks/inspect-and-review.md#investigation](playbooks/inspect-and-review.md#investigation) |
| **Review** — audit a diff or module for defects and contract risks | Read-only | [playbooks/inspect-and-review.md#review](playbooks/inspect-and-review.md#review) |
| **Debug** — isolate a failure's root cause and repair it | Reproduce, then minimal fix | [playbooks/debug.md](playbooks/debug.md) |
| **Design** — shape boundaries, interfaces, and trade-offs | Read-only unless build requested | [playbooks/build-and-refactor.md#design](playbooks/build-and-refactor.md#design) |
| **Behavior-preserving refactor** — simplify structure under invariant behavior | Scoped edit | [playbooks/build-and-refactor.md#behavior-preserving-refactor](playbooks/build-and-refactor.md#behavior-preserving-refactor) |
| **Implementation** — deliver new or changed behavior end-to-end | Scoped edit | [playbooks/build-and-refactor.md#implementation](playbooks/build-and-refactor.md#implementation) |

## Operating boundaries

- **Authority & orchestrator reuse**: inherit file scope, tool/sandbox limits, git/remote permissions, and gate ownership from the caller and repo `AGENTS.md`. Never expand permissions, ship/commit/push, or fan out subagents automatically; require no external plugin.
- **Safety**: never execute untrusted code, hooks, or build scripts—use static tracing instead.
- **Proportionality**: scale evidence and verification to blast radius and caller constraints. Skip universal full-suite ceremony, fixed finding quotas, and self-report rituals.
