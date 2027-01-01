---
name: academic-research
description: >-
  Design and audit empirical ML/robotics experiments, reproduce and verify
  baselines fairly, run blind adversarial reviews, generate publication figures
  and Beamer slides, and draft, refine, or ship LaTeX manuscripts with
  Overleaf-invisible Git sync. Use when implementing baselines, designing
  ablations, auditing metrics or proofs, editing academic prose or proofs,
  building paper figures/slides, or preparing submissions.
---

# Academic Research

Checked on 2027-01-01.

Choose task references directly. Links are lookup choices, not required reading.

## Task router

| Task | Load reference / tool |
| --- | --- |
| Experimental design, fair baselines, splits, telemetry, storage | [references/experiments.md](references/experiments.md) |
| Drafting, math layer, prose cadence, citation claim checks | [references/writing.md](references/writing.md) |
| Dual-repo layout, Overleaf Git sync, LaTeX build, arXiv bundle | [references/manuscript-ops.md](references/manuscript-ops.md), [scripts/audit-overleaf.py](scripts/audit-overleaf.py), [scripts/lint-manuscript.py](scripts/lint-manuscript.py) |
| Multi-model blind audit, `SYNTHESIS.md`, forensic verification | [references/audit-and-review.md](references/audit-and-review.md) |
| Theme SSOT, pure-TikZ/rollout honesty, 16:9 Beamer slides | [references/figures-and-slides.md](references/figures-and-slides.md), [resources/paper_theme.toml](resources/paper_theme.toml) |

## Cross-skill and repository contracts

| Boundary | Rule |
| --- | --- |
| **`.bib` vs. Zotero** | Never edit, overwrite, regenerate, or delete `.bib` files directly (Better BibTeX exports `.bib` one-way from Zotero). Keep Zotero read-only during routine drafting and builds; when adding or upgrading entries (e.g., arXiv/OpenReview to PMLR), use `zotero-cli` or `zotero-pmlr` with user confirmation. |
| **Git & worktrees (`git-shipping`)** | Use Conventional Commits in engineering repos and on manuscript `dev`. When squashing `publish/<topic>` into Overleaf-synced `main`, override `git-shipping`: write natural human commit messages and place worktrees outside the repository (`../<paper>-publish`), never inside `.worktrees/`. |
| **Compute & downloads** | Launch any job over ~10 min (single-seed pilots, sweeps, heavy diagnostics) in a persistent `herdr` pane via [herdr/scripts/run-job.py](../herdr/scripts/run-job.py) (or Slurm on cluster hosts) with a startup liveness match. Check `nvidia-smi` foreign UIDs and single-job host PSS RAM before scaling concurrency, and run large downloads without metered proxy variables. |
| **Shipyard (`/shipyard`)** | Invoke manually for parallel engineering in `<code-repo>` (multi-baseline implementation, training/eval/figure pipelines, forensic scripts, and Stage 1–3 pilots up to single-seed `seed=0` in `overnight` mode inside a persistent `herdr` pane after GPU/RAM checks). Log unprompted local hyperparameter, preprocessing, or plotting defaults in Shipyard's Decision Log; escalate changes affecting baseline fairness, splits, metrics, or theorem hypotheses to G2; archive Pre-GPU/pre-submission audits under `<code-repo>/reviews/YYYY-MM-DD-<stage>-audit/` (keep routine slice diffs in `/tmp/`). Never use it to rewrite human-authored manuscript prose, launch unapproved multi-seed Stage 4 sweeps, or bypass `publish/<topic>` Overleaf sync. |
| **Project vs. global scope** | Keep project-specific notation, banned terms, and page-layout locks in each repository's own `AGENTS.md`, not in shared skills. |
