---
description: Audit ML/robotics experiment fairness, baselines, splits, and artifact provenance
argument-hint: "[target run, script, or repo area]"
---
Load the `academic-research` skill and read its experiment reference before auditing `${1:-the current experiment code and recent run artifacts}`.

Verify:
1. **Baseline fairness**: equalized compute/tuning budgets, consistent evaluation protocol, no cherry-picked seeds or hyperparameters.
2. **Leakage & splits**: train/val/test separation, normalization/preprocessing fit only on train, no target leakage across time or episodes.
3. **Provenance & honesty**: artifacts stamped with `git_sha`, `git_dirty`, seeds, and hyperparameters; negative or mixed results reported accurately without hiding failure modes.
4. **Reversibility**: never delete run directories, checkpoints, or datasets; propose moving superseded artifacts aside if cleanup is needed.

Cite exact files, line numbers, metrics, and config keys for every finding.
