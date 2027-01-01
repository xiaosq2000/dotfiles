---
name: academic-research
description: >-
  Design and audit empirical experiments, verify baselines fairly, run blind
  reviews, build figures and Beamer slides, and draft or ship LaTeX manuscripts
  with Overleaf-safe Git sync. Use for baselines, ablations, metric or proof
  audits, academic prose, figures, slides, or submissions.
---

# Academic Research

Load only the reference needed for the task; links are lookups, not required reading.

## Task router

- **Experiments, baselines, pilots, provenance**: [references/experiments.md](references/experiments.md)
- **Drafting, math, prose, citations**: [references/writing.md](references/writing.md)
- **Manuscript sync, builds, bundles**: [references/manuscript-ops.md](references/manuscript-ops.md), [scripts/audit-overleaf.py](scripts/audit-overleaf.py), [scripts/lint-manuscript.py](scripts/lint-manuscript.py)
- **Blind audits, table checks, counterexamples, cold review**: [references/audit-and-review.md](references/audit-and-review.md)
- **Themes, figures, Beamer slides**: [references/figures-and-slides.md](references/figures-and-slides.md), [resources/paper_theme.toml](resources/paper_theme.toml)

## Autonomy and boundaries

- **Bibliography**: Keep `.bib` files strictly read-only (never edit, overwrite, regenerate, or delete). Keep Zotero read-only by default; never modify it implicitly, and require explicit human confirmation before adding or upgrading items via `zotero-cli` or `zotero-pmlr`.
- **Autonomy**: Get prior human approval on critical design choices (fairness, splits, metrics, claims), before scaling compute, and before review fanout. Never auto-invoke `/shipyard`, launch unapproved sweeps, or rewrite human prose unasked.
- **Published manuscripts**: Never edit Overleaf-synced `main` during audits, enable Git LFS, or bypass the external-worktree `publish/<topic>` flow and natural-commit rules in `references/manuscript-ops.md` (overriding `git-shipping` defaults on published branches).
- **Compute and scope**: Run long jobs in persistent `herdr` panes or a cluster scheduler after resource checks. Check `nvidia-smi` for other GPU users and measure single-job host RAM and VRAM before scaling concurrency. Verify direct non-metered routing before large downloads. Keep project notation, filenames, schemas, and layout rules in repo instructions (e.g., `AGENTS.md`), not shared skills.
