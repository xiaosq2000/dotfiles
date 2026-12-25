# Adversarial Audit and Forensic Verification

Checked on 2026-12-25.

Store all audit briefs, reviewer reports, verification scripts, and JSON
outputs under `<code-repo>/reviews/YYYY-MM-DD-<stage>-audit/` indexed by
`<code-repo>/reviews/README.md`. Move superseded waves to
`<code-repo>/reviews/archive/`. Keep `<paper-repo>` Overleaf `main` untouched.

## Stage 1: Pre-GPU / pre-sweep blind audit

Run when scheduled by the human before multi-hour GPU training or before scaling
to multi-seed sweeps, to catch silent protocol, math-to-code, and baseline
defects early.

### Procedure

1. **Freeze commits**: Record clean `CODE_SHA` and `PAPER_SHA` (`git_dirty == False`).
2. **Blind read-only fan-out**: Launch 3–4 independent read-only reviewer agents across diverse models or review angles in fresh sessions (ZLab LLM.3–LLM.4). Keep reviewers **blind to internal bug lists or remediation drafts** so they do not anchor on known issues. Verify `git status` shows zero edits afterward.
3. **Audit scope**:
   - Math-to-code equivalence & CPU probes: objective reductions, normalization order, analytic Jacobians, unexpected `.detach()` calls, isolated CPU probes (separate task-only gradient nonzero, auxiliary checkpoint/budget tampering), and schema mismatches across checkpoints.
   - Baseline fidelity: compare local adaptations directly against upstream author repositories.
   - Train–validation traps: augmentation mismatch during early stopping, step-0 checkpoint winners hiding collapse, pooled-env state leaks after validation.
   - Reward/termination gaming and telemetry bugs: freezing beating exploration, pre-clip vs. post-clip action logging, pre-action vs. post-step metrics.
   - Media/figure pipelines: stale v1 data reads, blank frames, mismatched checkpoint plots.
4. **Critical Sublation (`SYNTHESIS.md`)**: Never apply reviewer recommendations uncritically. Independently fact-check every claim against exact `file:line` in `CODE_SHA`, build a cross-reviewer agreement matrix, and partition every finding:

| Disposition | Criteria |
| --- | --- |
| **Adopt** | Fact-checked code, math, protocol, telemetry, or rendering defect; fair equalization of tuning budgets; honest narrowing of overclaimed prose. |
| **Reject / Defer** | Reviewer code-reading hallucination (cite exact refuting `file:line`), deadline scope creep beyond the paper's stated claim, over-defensive inline caveat bloat, or any suggestion that weakens a baseline. |

> **Anti-patchwork rule**: Never resolve an auditor's caveat by stuffing defensive parentheticals or semicolon chains into `Abstract` or `Introduction`. Fix the root theorem/protocol defect cleanly, or place honest scope boundaries in `Limitations` or `Appendix`.

## Stage 2: Pre-submission independent forensic audit

Run before freezing final numbers and submitting, backed by executable check
scripts (`verify.py`, `check_splits.py`) committed in the audit directory.

| Audit pillar | Concrete verification |
| --- | --- |
| **Data & split forensics (`check_splits.py`)** | Verify raw dataset/checkpoint SHA-256 digests against `results/storage_manifest.json`. Check exact zero byte-level intersection across `train`, `val_select`, and `test_eval` at both state and `(state, action)` levels, confirm episode/trajectory clustering, and flag dev-exposed `test_eval` reuse across iterations. |
| **Shard-to-table recomputation** | Recompute every main and appendix table cell directly from raw shard JSONs using only the pre-declared `val_select` rule (`best_val_step` + tie-breakers). Verify unrounded-to-rounded formatting, `success + violation + other == 1.0`, declared hyperparameter grid membership, and cross-repo commit alignment (zero stale v1 numbers under v2 prose). |
| **Deterministic closed-loop replay (`verify.py`)** | Replay archived checkpoints from the exact generating checkout on paired initial states. Assert bit-exact initial observations across compared methods and trajectory match tolerances; compute paired tests (e.g., exact McNemar or paired bootstrap) while separating single-seed episode CIs from multi-seed training variance. |
| **Theorem counterexample forensics** | Probe every theorem and proposition on minimal analytic testbeds (e.g., non-closed support, conformal metric dependence, vanishing Lie brackets, $S^1$ wrap-around, rank-changing manifolds, finite-step discretization, action clipping) to confirm exact hypotheses and strip overclaims from prose and figure schematics. |

## Stage 3: Mandatory early cold-reader blind PDF gate (5–7 days pre-deadline)

Auditors who have access to source code, `AGENTS.md`, or an unsubmitted appendix suffer an **insider blind spot** and miss gaps that real referees immediately flag. At least **5–7 days before submission**, run a strict zero-context blind peer review:

1. **Hard isolation**: Place *only* the compiled submission PDF, 250 DPI rendered page PNGs (`pages/page-*.png`), and an extracted text dump inside isolated temp directories—zero access to source code, `AGENTS.md`, git history, or any unsubmitted appendix.
2. **Independent multi-model panel**: Launch 3 diverse models in separate fresh sessions, blind to each other and to internal notes.
3. **Cold-reader verification checklist**:
   - Can a cold reader define every symbol, axis label, abbreviation, and ablation from the submitted PDF alone?
   - Are all key hyperparameters, training/inference budgets, and safety/violation metrics disclosed transparently inside the submitted PDF?
   - Does every figure/table pointer, numerical claim, and theorem statement hold without relying on hidden appendix context?
4. **Sublate and close P0/P1 gaps** before entering the final 48-hour layout polish window.
