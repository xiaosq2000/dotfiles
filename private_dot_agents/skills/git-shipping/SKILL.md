---
name: git-shipping
description: Draft commit messages, commit, push, create or remove worktrees, and open or merge pull requests in any Git repository.
---

# Git shipping

A repository's `AGENTS.md` overrides these defaults, including base branch,
scopes, checks, worktree location, and autonomous PR or merge cadence on
integration branches.

Unless repository `AGENTS.md` or an explicit user-approved session contract
grants autonomous shipping on a non-protected integration branch (such as
`feat/<topic>`), do only the steps the user asked for. Creating a branch does
not mean pushing it, and opening a PR does not mean merging it. Never push to
or merge into a protected base or release branch (such as `main` or `dev`)
without explicit approval.

## Commits

- Check `git status`, then stage by path only the files of one logical change.
- Write `<type>(<scope>): <summary>` in Conventional Commits. Reuse a scope from
  `git log --oneline`, or leave it out for a change across the repository.
- Keep the summary imperative, 72 characters or fewer, with no period. Add a
  body only for a reason the diff does not show.
- Fold same-subject follow-up edits into an unpushed commit (`git commit --amend`)
  when local history stays clean; never rewrite or amend pushed commits.
- Let hooks run, and skip them only when the user asks. If a hook fails, fix
  the cause and commit again.

## Worktrees

| Step | Command |
| --- | --- |
| Create | `git worktree add .worktrees/<topic> -b <type>/<topic> [<base-ref>]` |
| Remove | `git worktree remove .worktrees/<topic>`, then `git branch -d <type>/<topic>` |

- Place worktrees outside the repository (e.g., `../` or `/tmp`) when repo
  `AGENTS.md` requires it; otherwise check that `.gitignore` lists `.worktrees/`.
- Before removing a worktree, check for uncommitted and untracked files. Force
  removal only when git refuses because a submodule was initialized and
  `git status` in the worktree is clean.
- After a squash merge, remove the worktree first, verify the PR merged and the
  branch has no later commits, then delete the local branch with `git branch -D`.

## Push and PR

- Keep one PR to one verified, reversible logical unit: iterate on the topic
  branch until local checks, CI, and (for PRs targeting a protected base branch)
  target-environment validation pass, then squash-merge once. For slice PRs
  targeting a feature integration branch (`feat/<topic>`), rely on automated
  checks and runtime proof per slice, and run full target-environment UAT before
  merging `feat/<topic>` into the base branch.
- Split into separate PRs only when changes are orthogonal and should be
  independently revertible.
- Push a new branch with `git push -u origin <branch>`. When rebasing an
  unshared slice branch onto an updated integration branch, use
  `git push --force-with-lease`. Never force-push a shared or protected branch.
- Open the PR with `gh pr create` against the target branch (use
  `--base <target>` for a non-default or integration branch; otherwise the
  default branch or `AGENTS.md` base branch) using a Conventional Commit title,
  a 1-2 sentence TL;DR, and concrete verification results. Follow
  `.github/PULL_REQUEST_TEMPLATE.md` when present.
- Wait for required checks (`gh pr checks <n> --watch`) to pass before merging;
  if an integration branch has no remote CI workflow configured, require full
  local verification gates to pass instead.
- Merge by squash with `gh pr merge <n> --squash --delete-branch` (omit
  `--delete-branch` if the branch is checked out in a separate worktree).

Report the branch, the checks and their results, and the commit, PR URL or
merge state.
