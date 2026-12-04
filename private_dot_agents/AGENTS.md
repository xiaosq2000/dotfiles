# Global agent preferences

Applies across all projects and machines (edit in `chezmoi source-path`, never `~`).

- **Knowledge placement**: project rules go in repo `AGENTS.md`, host facts in the `machines` skill, cross-project rules here. Keep permanent project artifacts and scripts repo-relative; keep temporary verification caches outside the repository (e.g., `/tmp`).
- **Metered downloads (`sbc`)**: unset proxy vars or confirm `sbc route` is direct (`ai-only` or `gfw-proxy`) before large downloads. If direct access fails, ask the user; never retry through the metered proxy.
- **Environments & CLIs**: invoke `pixi`, `uv`, `pnpm`, etc. as bare commands on `PATH`, never via hardcoded install or venv paths. Expose repeatable workflows as clean CLI or task entry points.
- **Reversibility & retention**: prefer reversible changes (disable over uninstall). Never delete datasets, run directories, checkpoints, or worktrees unasked; move superseded outputs aside (`runs/aside-<date>/`). Before building further on a long branch or research line, propose a clean-slate cut list and wait.
- **Commits & docs**: fold edits into an unpushed commit on the same subject; never rewrite pushed commits. State current facts concisely in tables/short sentences without historical narration or coined slang; date facts that can go stale.
- **Research**: evaluate fair baselines under equalized budgets, report negative results honestly, stamp artifacts with `git_sha`/`git_dirty`/hyperparameters, and load `academic-research` for experiments, audits, figures, or manuscripts.
