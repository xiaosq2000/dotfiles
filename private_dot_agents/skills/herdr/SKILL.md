---
name: herdr
description: "Control Herdr, a terminal multiplexer for coding agents. Use when the user mentions Herdr, asks to inspect or control panes, tabs, workspaces, sibling terminals, or another running agent, or needs a persistent local or remote (--machine) pane for long-running jobs (builds, training, evaluations, downloads, watchers). Do not use for ordinary short commands or routine subagent delegation. Local session commands require HERDR_ENV=1."
---

# Herdr

Verify Herdr context before issuing local session commands; stop if the check fails (not required for `--machine` commands targeting a saved SSH profile):

```bash
test "${HERDR_ENV:-}" = 1
```

## Discovery and primitives

The installed `herdr` binary is the authority for flags. Never run bare `herdr` (launches TUI) or omit args on mutating subcommands (`herdr workspace create` executes immediately).

| Group | Purpose |
| --- | --- |
| `herdr workspace` / `tab` / `pane` / `worktree` | Layout topology, raw shell execution, output reading |
| `herdr agent` | Recognized coding agents inside panes (`idle`, `done`, `working`, `blocked`, `unknown`) |
| `herdr machine` | Saved SSH machine profiles (`--machine <label-or-id>` prefix) |
| `herdr status` / `session` / `notification` | Server status, sessions, notifications |

- IDs are opaque handles (`w1`, `w1:t1`, `w1:p1`) scoped to one server; always parse IDs from JSON output.
- Caller context env vars: `$HERDR_WORKSPACE_ID`, `$HERDR_TAB_ID`, `$HERDR_PANE_ID`. Prefer `--current` for the calling pane.
- After `pane move`, use `.result.move_result.pane.pane_id` or the live agent name (not `previous_pane_id`).
- Agent names match `[a-z][a-z0-9_-]{0,31}` and are unique per server; `agent start` requires an idle shell pane and never creates layout.

## Common workflows

**Inspect live state:**
```bash
herdr workspace list
herdr pane list --workspace "$HERDR_WORKSPACE_ID"
herdr agent list
```

**Start and prompt a sibling agent** (default: split current tab in `$PWD`, keep user focus):
```bash
herdr pane layout --pane "$HERDR_PANE_ID"   # wide -> right, tall -> down
herdr pane split --current --direction right --cwd "$PWD" --no-focus
herdr agent start reviewer --kind codex --pane <pane-id> [-- <agent-args...>]
herdr agent prompt reviewer "Review the diff and report actionable findings." --wait --timeout 120000
herdr agent get reviewer
herdr agent read reviewer --source recent-unwrapped --ansi --lines 120
```

- `--wait` waits for activity within 5s, then settles on `idle`, `done`, or `blocked`; use `--until blocked` only when waiting specifically for input prompts.
- Send UI keys with `herdr agent send-keys <name> esc` / `ctrl+c`. If `blocked`, inspect `agent get`/`agent read` and ask the user before answering.
- On timeout or `agent_prompt_stalled`, inspect state before retrying — do not blindly re-submit.

**Run a long-running job in a sibling pane** (preferred: splits a persistent `--no-focus` pane, tees live logs with an exit sentinel, records pane metadata JSON, and verifies startup liveness via `--ready-match` before returning):
```bash
python3 ~/.agents/skills/herdr/scripts/run-job.py \
  --name train-s0 --log runs/train.log --ready-match "step 1" -- \
  pixi run train
```
See [scripts/run-job.py](scripts/run-job.py) (supports `--machine <host>`, `--ready-regex`, `--ready-timeout`).

**Run an ad-hoc command in a sibling pane:**
```bash
herdr pane split --current --direction right --cwd "$PWD" --no-focus
herdr pane run <pane-id> "mise run check"
herdr pane wait-output <pane-id> --match "OK" --timeout 120000
herdr pane read <pane-id> --source recent-unwrapped --ansi --lines 120
```

| `--source` | Meaning |
| --- | --- |
| `visible` | Current viewport |
| `recent` | Recent output including soft wraps |
| `recent-unwrapped` | Soft wraps joined (default for logs/transcripts) |
| `detection` | Plain-text bottom buffer used for agent detection |

- Always pass `--ansi` with `--source recent` / `recent-unwrapped` for passive reads; omitting `--ansi` on an idle fullscreen TUI (e.g. Pi) triggers Herdr's active scroll-wheel harvester and scrolls the target pane.

**Remote SSH machine** (use `--machine <label-or-id>` consistently on discovery and actions; run `herdr machine list --json` for saved labels/IDs; do not combine with `--session`/`--remote`; never pass local pane IDs or `--current`):
```bash
herdr --machine <label-or-id> agent list
herdr --machine <label-or-id> agent prompt <name> "<prompt>" --wait --timeout 120000
```

## Safety rules

- Always pass `--no-focus` for background splits unless the user asked to switch focus.
- Do not close workspaces, tabs, panes, or sessions you did not create without explicit user instruction; never add `workspace close --group` to bypass `workspace_group_close_required`.
- Only add, remove, enable, or disable `herdr machine` profiles when asked; never run `herdr machine reconnect` or approve server replacement without user consent.
- Use `--trust-repository` only after user verification of the repo.
- Never run `herdr server stop` or kill the main Herdr process from an active session.
- Exit codes: `1` = JSON server error on stderr, `2` = CLI syntax error.
