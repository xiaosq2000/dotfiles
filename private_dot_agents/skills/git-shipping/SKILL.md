---
name: git-shipping
description: Draft commit messages, commit, push, create or remove worktrees, and open or merge pull requests in any Git repository. Use only for requested Git, worktree, or PR actions, never for automatic delivery.
---

# Git shipping

Treat `inspect`, `edit`, `commit`, `push`, `open` (PR), `merge`, and `cleanup`
(worktree removal or branch deletion) as distinct authorizations:

- Perform only the actions allowed by your assigned role and explicitly
  authorized in the current request or an explicit user-approved contract.
- Never push directly to or merge into a protected base or release branch (such
  as `main`, `master`, `dev`, or `release/*`) without explicit user approval for
  that target action.
- Follow repository-specific worktree, commit, check, and publication rules,
  including contract-approved integration-branch cadence. Repository rules
  may customize authorized mechanics or add stricter checks, never weaken user
  approvals, role limits, protected-branch gates, history-safety rules, or
  cleanup authorization.

## Commits

- Check `git status` and `git diff`, then stage by explicit path
  (`git add -- <paths>`, never `git add -A` or `git add .`) only the files of
  one small, focused, reversible logical change. Keep unrelated edits,
  untracked scratch files, worktrees, and secrets unstaged, and verify
  `git diff --staged` matches what was tested.
- Write `<type>(<scope>): <summary>` in Conventional Commits. Reuse a scope from
  `git log --oneline`, or leave it out for a change across the repository.
- Keep the summary imperative, 72 characters or fewer, with no period. Add a
  body only for a reason the diff does not show.
- Fold same-subject follow-up edits into an unpushed commit (`git commit --amend`)
  when local history stays clean; never rewrite or amend pushed commits.
- Let hooks run, and skip them only when the user asks. If a hook fails, fix
  the cause and commit again.

## Task worktrees

- Before writing, check `git rev-parse --show-toplevel`,
  `git worktree list --porcelain` and `git status --short --branch`.
  The first entry in the worktree list is the
  primary worktree (or a bare repository). Switching branches there is not
  isolation. Clean status does not prove ownership.
- Reuse a linked worktree only when assigned exclusively to this task.
  Otherwise, unless local setup is restricted, an edit request permits
  creating a task worktree, not committing, pushing or cleaning up:
  `git worktree add -b <task-branch> <new-path> <base-ref>`. Use a fresh
  path outside the checkout and a fresh branch per writer. Never force a
  collision. Stop if the base, ownership or visibility is unclear.
- Verify the new root and HEAD against the intended path and base. Anchor
  commands and file tools there, including tests that generate artifacts.
  Report the branch and path so the user can find uncommitted work.
- Serialize explicitly approved integration or deployment updates to the
  primary checkout. Recheck its branch, HEAD and clean status immediately
  before updating; stop on drift. Never move another checkout's branch ref.

## Cleanup

- Never auto-delete local or remote branches or remove worktrees, even when a
  PR is merged. Require explicit cleanup authorization naming the target
  worktree or branch scope.
- Before any authorized cleanup, verify all three gates:
  1. **Ownership**: the worktree or branch belongs to the current task or was
     explicitly named by the user for cleanup, and the current shell is outside
     `<worktree-path>`.
  2. **Clean state**: `git -C <worktree-path> status --porcelain` is empty and
     no merge, rebase, or bisect is in progress. Preserve dirty and untracked
     work; never force. If `git worktree remove` refuses, leave it intact and report.
  3. **Incorporation and squash ancestry**: do not rely on `git branch -d`
     alone, which can pass against an unmerged upstream tracking ref. Check
     incorporation against the updated `<target>` ref and distinguish regular
     ancestry from squash merges:
     - **Merge or fast-forward**: confirm
       `git merge-base --is-ancestor <branch> <target>`, then delete an
       authorized local branch with `git branch -d <branch>`.
     - **Squash merge**: `<target>` records a single new commit without
       `<branch>` as a parent, so commit ancestry is absent. Confirm the PR
       merged into `<target>` with `headRefOid` matching the exact `<branch>`
       tip SHA (no later commits) and no unincorporated changes.
       If `git branch -d <branch>` refuses, keep the local branch ref and report.
- Delete a remote branch (`git push <remote> --delete <branch>`) only when
  remote branch cleanup is explicitly authorized and its exact remote tip SHA
  is verified as incorporated into `<target>`.

## Push and PR

- Keep one PR to one small, focused, verified, reversible logical unit; split
  orthogonal changes into separate independently revertible PRs.
- Push a new branch (when authorized) with `git push -u origin <branch>` and
  follow-up commits with `git push`. Never rewrite history after push, rebase a
  published branch, or force-push.
- If the target branch moves, merge the updated target forward (`git merge <target-ref>`) or cut a fresh
  branch from the updated target, only as authorized, then reverify the
  composed tree with required checks before pushing, opening, or merging.
- Open the PR (when authorized) with `gh pr create` against the target branch
  (`--base <target>` for a non-default or integration branch; otherwise the
  repository default or `AGENTS.md` base branch) using a Conventional Commit
  title, a 1-2 sentence TL;DR, and concrete check and CI verification evidence.
  Follow `.github/PULL_REQUEST_TEMPLATE.md` when present.
- Before an authorized merge, wait for required remote CI checks to pass on the
  current PR head SHA (`gh pr checks <n> --watch`); if the target branch has no
  remote CI workflow configured, require the repository's full local
  verification gates to pass on the exact head tree instead (plus any required
  target-environment validation before merging into a protected base branch).
- Merge (when authorized) with `gh pr merge <n> --squash` (or the strategy
  specified by `AGENTS.md`), omitting `--delete-branch`.

Report the actions taken, branch and commit SHA, check and CI results, and PR
URL, merge state, or cleanup status.
