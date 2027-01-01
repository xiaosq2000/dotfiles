# Blind Audit and Pre-Submission Verification

Store audit briefs, reviewer reports, synthesis, check scripts, and outputs under `<code-repo>/reviews/YYYY-MM-DD-<stage>-audit/` indexed in `<code-repo>/reviews/`, moving superseded waves to `<code-repo>/reviews/archive/`. Leave `<paper-repo>` Overleaf `main` untouched. Obtain explicit human authorization before any multi-agent review fanout.

## Stage 1: Pre-run and pre-scale blind audit

Run before expensive jobs or sweeps to catch math-to-code, protocol, and baseline defects.

1. **Freeze and isolate**: Record clean code and paper commits (`git_sha`, clean `git_dirty`). Run independent read-only reviewers in isolated fresh sessions, blind to each other and internal bug lists or draft fixes; confirm `git status` stays clean.
2. **Scope**:
   - *Math-to-code & probes*: reductions, normalization order, derivatives/gradients, stray detachment, isolated sanity probes, and budget/manifest tamper checks.
   - *Baseline fidelity*: local code checked directly against upstream author repositories.
   - *Selection & state traps*: train/eval mismatch, early checkpoints masking collapse, and state leaks across units, batches, or workers.
   - *Telemetry & figures*: objective gaming, logging timing bugs (e.g., pre- vs. post-clip actions in control), stale inputs, or mismatched plots.
3. **Verify blind findings**: Check every claim against exact `file:line` in the frozen commit, compare agreement, and classify:
   - **Adopt**: Verified code, math, protocol, logging, or figure defect; fair budget equalization; honest narrowing of unsupported claims.
   - **Reject / Defer**: Refuted reading error (cite `file:line`), out-of-scope expansion, inline caveat clutter, or anything weakening a baseline.
   - **Anti-patchwork rule**: Never patch defects with defensive caveats in Abstract or Introduction; fix the underlying code, theorem, or protocol, or place clean scope limits in Limitations or Appendix.

## Stage 2: Raw-table and counterexample verification

Before freezing numbers, run committed check scripts for:

- **Manifest and splits**: Validate dataset/checkpoint checksums and budget metadata against the manifest (refusing preflight artifacts), confirm zero overlap across independent-unit splits, and flag held-out sets reused after dev inspection.
- **Raw-to-table recomputation**: Recompute every main and appendix table cell from raw outputs via the frozen selection rule; verify rounding, partition sums, grid membership, and code-to-paper commit alignment (no stale numbers).
- **Reproducible replay**: Replay archived models from the generating commit under paired conditions, checking tolerances and separating within-run noise from cross-run variance.
- **Minimal counterexamples**: Probe theorems and propositions on minimal analytic or synthetic counterexamples (e.g., non-closed sets, discretization, clipping, or rank changes) to verify exact hypotheses and remove overclaims from prose and figures.

## Stage 3: Cold PDF-only reader gate

Before submission freeze (with time for substantive fixes and human authorization for fanout), run independent cold readers in isolated temp directories containing *only* the compiled submission PDF, rendered page images, and extracted text—no code, repo instructions, git history, or unsubmitted appendices.

Confirm from the PDF alone that every symbol, axis, abbreviation, ablation, budget, metric, figure/table pointer, numerical claim, and theorem holds without hidden context; verify findings and close substantive gaps before layout polish.
