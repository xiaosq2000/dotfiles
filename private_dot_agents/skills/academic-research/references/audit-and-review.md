# Adversarial Audit and Forensic Verification

Checked on 2026-12-02.

Store all audit briefs, reviewer reports, verification scripts, and JSON
outputs under `<code-repo>/reviews/YYYY-MM-DD-<stage>-audit/` indexed by
`<code-repo>/reviews/README.md`. Move superseded waves to
`<code-repo>/reviews/archive/`. Keep `<paper-repo>` Overleaf `main` untouched.

## Stage 1: Pre-sweep / post-seed-0 blind multi-model audit

Run before committing full multi-seed compute or right after the first seed
completes, to catch silent protocol, math-to-code, and baseline defects early.

### Procedure

1. **Freeze commits**: Record clean `CODE_SHA` and `PAPER_SHA` (`git_dirty == False`).
2. **Blind read-only fan-out**: Launch 3–4 independent read-only reviewer agents across diverse models or review angles. Keep reviewers **blind to internal bug lists or remediation drafts** so they do not anchor on known issues. Verify `git status` shows zero edits afterward.
3. **Audit scope**:
   - Math-to-code equivalence: objective reductions, normalization order, analytic Jacobians, unexpected `.detach()` calls, and schema mismatches across checkpoints.
   - Baseline fidelity: compare local adaptations directly against upstream author repositories.
   - Train–validation traps: augmentation mismatch during early stopping, step-0 checkpoint winners hiding collapse, pooled-env state leaks after validation.
   - Reward/termination gaming and telemetry bugs: freezing beating exploration, pre-clip vs. post-clip action logging, pre-action vs. post-step metrics.
   - Media/figure pipelines: stale v1 data reads, blank frames, mismatched checkpoint plots.
4. **Critical Sublation (`SYNTHESIS.md`)**: Never apply reviewer recommendations uncritically. Independently fact-check every claim against exact `file:line` in `CODE_SHA`, build a cross-reviewer agreement matrix, and partition every finding:

| Disposition | Criteria |
| --- | --- |
| **Adopt** | Fact-checked code, math, protocol, telemetry, or rendering defect; fair equalization of tuning budgets; honest narrowing of overclaimed prose. |
| **Reject / Defer** | Reviewer code-reading hallucination (cite exact refuting `file:line`), deadline scope creep beyond the paper's stated claim, or any suggestion that weakens a baseline. |

## Stage 2: Pre-submission independent forensic audit

Run before freezing final numbers and submitting, backed by executable check
scripts (`verify.py`, `check_splits.py`) committed in the audit directory.

| Audit pillar | Concrete verification |
| --- | --- |
| **Data & split forensics (`check_splits.py`)** | Verify raw dataset/checkpoint SHA-256 digests against `results/storage_manifest.json`. Check exact zero byte-level intersection across `train`, `val_select`, and `test_eval` at both state and `(state, action)` levels, confirm episode/trajectory clustering, and flag dev-exposed `test_eval` reuse across iterations. |
| **Shard-to-table recomputation** | Recompute every main and appendix table cell directly from raw shard JSONs using only the pre-declared `val_select` rule (`best_val_step` + tie-breakers). Verify unrounded-to-rounded formatting, `success + violation + other == 1.0`, declared hyperparameter grid membership, and cross-repo commit alignment (zero stale v1 numbers under v2 prose). |
| **Deterministic closed-loop replay (`verify.py`)** | Replay archived checkpoints from the exact generating checkout on paired initial states. Assert bit-exact initial observations across compared methods and trajectory match tolerances; compute paired tests (e.g., exact McNemar or paired bootstrap) while separating single-seed episode CIs from multi-seed training variance. |
| **Theorem counterexample forensics** | Probe every theorem and proposition on minimal analytic testbeds (e.g., $S^1$ wrap-around, rank-changing manifolds, finite-step discretization, action clipping) to confirm exact hypotheses and strip overclaims from prose and figure schematics. |
