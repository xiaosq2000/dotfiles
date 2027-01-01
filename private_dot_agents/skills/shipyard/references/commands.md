# Shipyard Command Cookbook

Concrete, verified CLI recipes for dispatching workers, exporting clean diffs,
running HITL relay packs, and integrating slices. Use these directly instead of
probing `--help` flags during execution.

Resolve `<impl-model>`, `<rt-model>`, and `<arch-model>` (e.g.,
`<provider>/<model>:high` or `:xhigh`) from user/repository `AGENTS.md` or the
Phase 0 contract.

## 1. Setup & Channel Probing

```bash
# Scratch directory for design drafts, clean diffs, briefs, and decision logs.
# Use a host-visible shared path (e.g., repo-local review/scratch dir) when
# dispatching host Herdr panes (Channel 2) or a Channel 3 relay pack across sandboxes.
REVIEW_DIR="/tmp/<topic>-review"
mkdir -p "$REVIEW_DIR"

# Detect repository default base branch (unless repository AGENTS.md specifies one)
ref=$(git symbolic-ref --short refs/remotes/origin/HEAD 2>/dev/null) \
  && echo "${ref#origin/}" \
  || gh repo view --json defaultBranchRef -q .defaultBranchRef.name

# Probe Channel 1: direct headless pi
command -v pi >/dev/null && pi --list-models

# Verify a specific model slug pattern
pi --list-models "<provider-or-model-pattern>"

# Probe Channel 2: Herdr sibling pane (only valid inside an active Herdr session)
test "${HERDR_ENV:-}" = 1 && herdr status --json
```

## 2. Channel 1 — Direct Headless `pi`

`pi` has no `--cwd` option; run it inside `(cd "$WORKTREE" && ...)` so it picks
up the slice worktree's files and repository `AGENTS.md`. Pass `--` before
`@file` arguments so paths are never misparsed as options.

```bash
# Implementer (read-write inside slice worktree, ephemeral, no MCP)
(
  set -euo pipefail
  cd "$WORKTREE"
  pi --model "<impl-model>" --no-session --no-mcp \
    -p -- "@$REVIEW_DIR/impl-<n>.md" \
    | tee "$REVIEW_DIR/impl-<n>.out.md"
)

# Red-Team blind diff review (strictly read-only, fresh ephemeral session, no MCP)
(
  set -euo pipefail
  cd "$WORKTREE"
  pi --model "<rt-model>" --tools read,grep,find,ls --no-session --no-mcp \
    -p -- "@$REVIEW_DIR/rt-<n>.md" "@$REVIEW_DIR/pr-<n>.diff" \
    | tee "$REVIEW_DIR/rt-<n>.out.md"
)

# Red-Team blind design review (Phase 1)
(
  set -euo pipefail
  cd "$REPO_ROOT"
  pi --model "<rt-model>" --tools read,grep,find,ls --no-session --no-mcp \
    -p -- "@$REVIEW_DIR/rt-design.md" "@$REVIEW_DIR/design.md" \
    | tee "$REVIEW_DIR/rt-design.out.md"
)

# Architect fallback via pi (when native read-only subagent is unavailable)
(
  set -euo pipefail
  cd "$REPO_ROOT"
  pi --model "<arch-model>" --tools read,grep,find,ls --no-session --no-mcp \
    -p -- "@$REVIEW_DIR/arch.md" "@$REVIEW_DIR/design.md" \
    | tee "$REVIEW_DIR/arch.out.md"
)
```

## 3. Channel 2 — Sibling `herdr` Pane (with `pi`)

Use when Channel 1 is unavailable and `HERDR_ENV=1`. Always pass `--no-focus` on
background splits and `--ansi` on passive reads; parse opaque pane IDs from the
JSON output. Refer to the `herdr` skill for full lifecycle and recovery rules.

```bash
# --- Implementer pane ---
# 1. Split a background pane rooted in the slice worktree (record returned pane_id)
herdr pane split --current --direction right --cwd "$WORKTREE" --no-focus

# 2. Launch interactive pi Implementer (pass pi flags after `--`)
herdr agent start "impl-<n>" --kind pi --pane "<pane-id>" -- \
  --model "<impl-model>" --no-session --no-mcp

# 3. Dispatch brief and wait for idle / done / blocked
herdr agent prompt "impl-<n>" \
  "Read and execute $REVIEW_DIR/impl-<n>.md" \
  --wait --timeout 300000

# 4. Inspect state and capture output passively
herdr agent get "impl-<n>"
herdr agent read "impl-<n>" --source recent-unwrapped --ansi --lines 200

# --- Red-Team pane (fresh read-only session per round; NEVER reuse Implementer) ---
herdr pane split --current --direction right --cwd "$WORKTREE" --no-focus
herdr agent start "rt-<n>-r1" --kind pi --pane "<rt-pane-id>" -- \
  --model "<rt-model>" --tools read,grep,find,ls --no-session --no-mcp
herdr agent prompt "rt-<n>-r1" \
  "Follow $REVIEW_DIR/rt-<n>.md to review $REVIEW_DIR/pr-<n>.diff" \
  --wait --timeout 300000
# Export the full verbatim report and read-file audit list via scripts/export-pi-report.py
python3 ~/.agents/skills/shipyard/scripts/export-pi-report.py \
  --pane "<rt-pane-id>" --out "$REVIEW_DIR/rt-<n>.out.md"

# --- Clean up only panes created by this Shipyard run ---
herdr pane close "<pane-id>"
```

See [../scripts/export-pi-report.py](../scripts/export-pi-report.py) for lossless Channel 2 `pi` capture.

## 4. Channel 3 — HITL Relay Pack

When sandbox or credential isolation blocks Channels 1 and 2, write the stripped
brief and clean diff to `$REVIEW_DIR/`, pause, and hand the user a copy-paste
command to run outside the sandbox:

```bash
# Copy-paste command for the human to run outside the sandbox (diff review)
(cd "$WORKTREE" && pi --model "<rt-model>" --tools read,grep,find,ls --no-session --no-mcp \
  -p -- "@$REVIEW_DIR/rt-<n>.md" "@$REVIEW_DIR/pr-<n>.diff")

# Copy-paste command for Phase 1 design review
(cd "$REPO_ROOT" && pi --model "<rt-model>" --tools read,grep,find,ls --no-session --no-mcp \
  -p -- "@$REVIEW_DIR/rt-design.md" "@$REVIEW_DIR/design.md")
```

## 5. Diff Export & Orchestrator Sanity Inspection

```bash
# Inspect slice status and changed files
git -C "$WORKTREE" status -sb
git -C "$WORKTREE" diff --stat "<target-branch>...HEAD"
git -C "$WORKTREE" diff --numstat "<target-branch>...HEAD"

# Export clean committed slice diff for Blind Red-Team (preferred)
git -C "$WORKTREE" diff "<target-branch>...HEAD" > "$REVIEW_DIR/pr-<n>.diff"

# Export uncommitted working-tree diff (when reviewing before commit)
git -C "$WORKTREE" diff HEAD > "$REVIEW_DIR/pr-<n>.diff"

# Export full-series diff for Architect closing pass
git diff "<base>...feat/<topic>" > "$REVIEW_DIR/series.diff"
git diff --stat "<base>...feat/<topic>"
```

## 6. Series Integration, Worktrees & PRs (`git-shipping` Aligned)

Follow repository `AGENTS.md` for worktree placement (`.worktrees/<slug>` by
default; outside the repository such as `../` or `/tmp` when required).

```bash
# Create and push Series integration branch from <base>
git fetch origin "<base>"
git branch "feat/<topic>" "origin/<base>"
git push -u origin "feat/<topic>"

# Create orthogonal slice worktree off integration branch
git worktree add "<worktree-path>" -b "feat/<topic>-<nn>-<slug>" "feat/<topic>"

# Rebase slice onto updated integration branch before merge
git -C "$WORKTREE" fetch origin "feat/<topic>"
git -C "$WORKTREE" rebase "origin/feat/<topic>"
git -C "$WORKTREE" push --force-with-lease -u origin "feat/<topic>-<nn>-<slug>"

# Push slice branch, open PR against integration branch, and watch CI
git -C "$WORKTREE" push -u origin "feat/<topic>-<nn>-<slug>"
gh pr create --base "feat/<topic>" --head "feat/<topic>-<nn>-<slug>" \
  --title "<type>(<scope>): <summary>" --body-file "$REVIEW_DIR/pr-<n>-body.md"
gh pr checks "<pr-num>" --watch

# Squash-merge slice PR into integration branch (omit --delete-branch while worktree exists)
gh pr merge "<pr-num>" --squash
git worktree remove "<worktree-path>"
git branch -D "feat/<topic>-<nn>-<slug>"
# If remote does not auto-delete merged head branches:
# git push origin --delete "feat/<topic>-<nn>-<slug>"

# Park a G2-blocked slice in overnight mode (never force-merge)
git -C "$WORKTREE" push -u origin "feat/<topic>-<nn>-<slug>"

# Open final PR into <base> and watch CI (STOP at G3 — never merge without approval)
git fetch origin "feat/<topic>" "<base>"
gh pr create --base "<base>" --head "feat/<topic>" \
  --title "<type>(<scope>): <summary>" --body-file "$REVIEW_DIR/final-pr-body.md"
gh pr checks "<final-pr-num>" --watch
```
