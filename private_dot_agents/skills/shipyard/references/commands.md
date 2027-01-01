# Shipyard Command Recipes

Single owner for staging, worker dispatch, scope checks, and serial additive
integration ([../SKILL.md](../SKILL.md), [prompts.md](prompts.md)). Delegate
verification rigor to
[../../engineering/SKILL.md](../../engineering/SKILL.md), Git/PR mechanics to
[../../git-shipping/SKILL.md](../../git-shipping/SKILL.md), and pane control to
[../../herdr/SKILL.md](../../herdr/SKILL.md). Resolve `$IMPL_MODEL`,
`$RT_MODEL`, and `$ARCH_MODEL` from `AGENTS.md` or contract.

## 1. Private Per-Channel Staging & Probing

Keep `$ORCH_DIR` Orchestrator-only. Set `$CH_BASE` to a `0700` private parent
outside `$WORKTREE` visible only to Orchestrator and the active channel
participant (for cross-jail Herdr/HITL, use an untracked private directory on
the shared workspace/host mount—never assume `/tmp` crosses jails or weaken
sandbox flags).

Use these Bash snippets one step at a time with `set -euo pipefail`; stop on any failure. Verify visibility and permissions first: `0700` alone does not isolate processes running as the same user.

```bash
ORCH_DIR="$(umask 077 && mktemp -d "${TMPDIR:-/tmp}/shipyard-orch.XXXXXX")"
(umask 077 && touch "$ORCH_DIR/decisions.md")
test -d "$CH_BASE"

ref=$(git symbolic-ref --short refs/remotes/origin/HEAD 2>/dev/null) \
  && echo "${ref#origin/}" \
  || gh repo view --json defaultBranchRef -q .defaultBranchRef.name

command -v pi >/dev/null && pi --list-models
if test "${HERDR_ENV:-}" = 1; then herdr status --json; fi
```

## 2. Channel 1 — Fresh Headless `pi` (Primary)

For each dispatch, create a new packet, set a unique `TURN_ID`, and stage only the relevant brief and inputs. Pick **one** role below. Check exit status, both markers and substantive contents before accepting a report. Markers alone do not prove completion.

```bash
PKT_DIR="$(umask 077 && mktemp -d "$CH_BASE/pkt.XXXXXX")"
OUT_FILE="$(umask 077 && mktemp "$ORCH_DIR/out.XXXXXX.md")"
```

```bash

# Implementer (ephemeral, no session JSON; blocks on nonzero or incomplete envelope)
(cd "$WORKTREE" && pi --model "$IMPL_MODEL" --no-session --no-mcp --no-extensions \
  -p -- "@$PKT_DIR/brief.md") >"$OUT_FILE" \
  && awk -v s="HANDOFF_START $TURN_ID" -v e="HANDOFF_END $TURN_ID" \
       '{sub(/\r$/,"")} $0==s{f=1} $0==e&&f{ok=1;exit} END{exit !ok}' "$OUT_FILE" || exit 1
```

```bash
# Blind Red-Team (read-only; use $REPO_ROOT + design.md in Phase 1, or $ARCH_MODEL for Architect)
(cd "$WORKTREE" && pi --model "$RT_MODEL" --tools read,grep,find,ls \
  --no-session --no-mcp --no-extensions -p -- "@$PKT_DIR/rt-brief.md" "@$PKT_DIR/target.diff") >"$OUT_FILE" \
  && awk -v s="HANDOFF_START $TURN_ID" -v e="HANDOFF_END $TURN_ID" \
       '{sub(/\r$/,"")} $0==s{f=1} $0==e&&f{ok=1;exit} END{exit !ok}' "$OUT_FILE" || exit 1
```

## 3. Channel 2 — Interactive `herdr` Fallback

Fresh pane/session per brief/round; require clean completion status via `herdr agent get` plus
complete current-turn `HANDOFF_START`..`HANDOFF_END` capture (never terminal
tail), else use Channel 3. Do not close a pane while a turn or capture is unresolved.

```bash
test "${HERDR_ENV:-}" = 1
herdr pane split --current --direction right --cwd "$WORKTREE" --no-focus
# Set PANE_ID from the split response, not from the calling pane.
herdr agent start "rt-$ROUND_ID" --kind pi --pane "$PANE_ID" -- \
  --model "$RT_MODEL" --tools read,grep,find,ls --no-session --no-mcp --no-extensions
herdr agent prompt "rt-$ROUND_ID" \
  "Follow $PKT_DIR/rt-brief.md to review $PKT_DIR/target.diff" --wait --timeout 300000
herdr agent get "rt-$ROUND_ID"
```

## 4. Channel 3 — HITL Relay Pack

```bash
RELAY_DIR="$(umask 077 && mktemp -d "$HOST_VISIBLE_BASE/relay.XXXXXX")"
# Stage stripped rt-brief.md + target.diff in $RELAY_DIR; verify envelope on returned output:
(cd "$WORKTREE" && pi --model "$RT_MODEL" --tools read,grep,find,ls \
  --no-session --no-mcp --no-extensions -p -- "@$RELAY_DIR/rt-brief.md" "@$RELAY_DIR/target.diff")
```

## 5. Explicit Scope Check & Diff Export

```bash
git -C "$WORKTREE" status -sb
# Commit only approved paths before exporting a committed diff.
git -C "$WORKTREE" diff --name-only "$TARGET_REF...HEAD"
git -C "$WORKTREE" diff "$TARGET_REF...HEAD" >"$PKT_DIR/target.diff"
git diff "origin/$BASE_BRANCH...origin/feat/$TOPIC" >"$PKT_DIR/series.diff"
```

## 6. Worktrees & Serial Additive Integration

Keep published history and worktrees intact. Use a clean slice worktree and verify the PR target immediately before merging.

```bash
git fetch origin "$BASE_BRANCH"
git branch "feat/$TOPIC" "origin/$BASE_BRANCH"
git push -u origin "feat/$TOPIC"
git worktree add "$INTEG_WT" "feat/$TOPIC"
git worktree add "$SLICE_WT" -b "feat/$TOPIC-$NN-$SLUG" "origin/feat/$TOPIC"

# Additive sync if feat/$TOPIC advanced (re-verify scope + gates + proof after merge)
git -C "$SLICE_WT" fetch origin "feat/$TOPIC"
if ! git -C "$SLICE_WT" merge-base --is-ancestor "origin/feat/$TOPIC" HEAD; then
  git -C "$SLICE_WT" merge --no-edit "origin/feat/$TOPIC"
fi
EXPECTED_SHA="$(git -C "$SLICE_WT" rev-parse HEAD)"
# Stop until scope, gates and proof pass on EXPECTED_SHA.
git -C "$SLICE_WT" push -u origin "feat/$TOPIC-$NN-$SLUG"

# Compare expected SHA, merge slice PR keeping branch/worktree, and reverify feat/$TOPIC
gh pr create --base "feat/$TOPIC" --head "feat/$TOPIC-$NN-$SLUG" \
  --title "<type>(<scope>): <summary>" --body-file "$BODY_FILE"
gh pr checks "$PR_NUM" --watch
test "$(git -C "$SLICE_WT" rev-parse "origin/feat/$TOPIC-$NN-$SLUG")" = "$EXPECTED_SHA"
test "$(gh pr view "$PR_NUM" --json headRefOid -q .headRefOid)" = "$EXPECTED_SHA"
test "$(gh pr view "$PR_NUM" --json baseRefName -q .baseRefName)" = "feat/$TOPIC"
gh pr merge "$PR_NUM" --squash --match-head-commit "$EXPECTED_SHA"

git -C "$INTEG_WT" fetch origin "feat/$TOPIC"
git -C "$INTEG_WT" merge --ff-only "origin/feat/$TOPIC"
# Re-run gates + runtime proof in $INTEG_WT (overnight G2 park: push slice branch, skip merge)

# Final PR -> <base> (STOP at G3; require explicit human approval to merge)
gh pr create --base "$BASE_BRANCH" --head "feat/$TOPIC" \
  --title "<type>(<scope>): <summary>" --body-file "$FINAL_BODY_FILE"
gh pr checks "$FINAL_PR_NUM" --watch
```
