# Experimental Rigor and Fair Baselines

Checked on 2026-12-21.

## 1. Baseline faithfulness and visual preview gate

Never treat a baseline or environment as verified merely because it runs without crashing.
Before launching multi-seed sweeps, pass all six checks:

| Check | Requirement |
| --- | --- |
| **Visual & data preview** | Export a compact preview (**4–8 trajectories or camera frames**, never the full dataset) of demonstrations, RGB observations, and closed-loop rollouts and inspect visually before burning GPU compute to catch floating objects, staged/unnatural trajectories, camera occlusion, or clipping artifacts early. |
| **Upstream parity** | Diff loss reduction (mean vs. sum), target/teacher update schedule, train vs. eval stochasticity, and feature scaling against official author code. Name adapted variants explicitly when exact parity is impossible. |
| **Input sensitivity** | In deterministic eval mode, perturb task-critical observations, goals, or constraints and verify nonzero output sensitivity. |
| **Scale & checkpoint sanity** | Confirm output magnitude and distribution match the prior without collapse. Inspect whether step-0 checkpoint winners mask downstream training collapse or reward gaming (e.g., freezing beating task completion when timeout penalty is miscalibrated). |
| **Known-solution & gradient** | Verify expected error on an analytic test case and check analytic Jacobians or gradients against `autograd` or finite differences. |
| **Symmetric upper bound** | Run privileged or oracle references with the exact same backbone architecture, feature encodings, privileged training inputs (e.g., critic inputs in actor-critic RL), control frequency, and eval wrapper. |

## 2. Splits, tuning, and anti-adaptive-overfitting

- **Three-way separation**: Strictly isolate `train`, `val_select` (checkpoint and hyperparameter selection, including step-0 evaluation), and `test_eval` (paired initial states and seeds across all methods, never offset by arm index).
- **Cluster-level splitting**: Split by trajectory, episode, or scene rather than correlated transitions, and verify byte- or hash-level zero intersection across splits.
- **Train–validation distribution parity**: When training applies data, state, or action augmentation, align the validation objective and distribution so early stopping does not revert to undertrained early steps. Reset or reactivate the correct scene view in pooled simulators after every validation pass.
- **Dev-exposed test hygiene**: Once a `test_eval` seed or scene panel has been inspected across iterations to diagnose bugs or refine methods, treat those numbers as development evidence and hold out fresh training seeds and uninspected test scenarios for final confirmation.
- **Equalized budgets**: Match model capacity, feature encodings, and total updates (`batch_size * steps`) across compared learned baselines; document unavoidable structural differences explicitly.
- **Symmetric tuning on a priori grids**: Sweep sensitive hyperparameters for both the proposed method and baselines over compact, clean round grids declared before running (e.g., `{0.1, 0.3, 1.0}`; `1.0x, 1.5x, 2.0x, 3.0x`). Keep grids and protocols uniform across benchmarks in the same paper.
- **Single operating point per baseline**: Select one validation-winning operating point per method via one pre-declared rule (e.g., highest success, breaking ties by lowest violation) applied consistently across all metrics—never pairing different settings for different columns. Keep full sweeps in the appendix.
- **Single-variable ablations**: Change one factor per ablation row. Assert in tests or logs that distinct arm names execute distinct code paths without hidden detach or temperature confounds.
- **Clean main-table taxonomy**: Group main comparison tables into distinct blocks when applicable: (1) *Without Finetuning / Pretrained Prior*, (2) *Privileged / Analytical Reference*, and (3) *Non-Oracle Learned Baselines + Proposed*.

## 3. Telemetry, metrics, and statistical hygiene

- **Post-clip and post-step fidelity**: Record actual executed actions (`u_exec` after clipping and scaling) in demonstrations, avoid bimodal symmetry cancellation in scripted demonstrators, and log post-step rather than pre-action terminal states.
- **Exhaustive outcome accounting**: Assert `success_rate + violation_rate + timeout_or_other_rate == 1.0`. Separate mutually-exclusive `primary_cause_rates` (summing to `violation_rate`) from concurrent `incident_rates` and non-terminating warnings.
- **Boundary unit tests on metrics**: Test geometric and summary metrics on extreme edge cases (zero variance, zero gradients, rank deflation, rank inflation).
- **Verified physical units**: Apply action scaling and `dt` before labeling physical quantities (`m/s`, `rad/s`, `N`). Never combine heterogeneous units into a single norm.
- **No oracle post-filtering or result gates**: Report unfiltered `All` metrics alongside tail quantiles (`p95`, `max`). Never filter evaluation draws with ground-truth labels or add win-rate/speedup `RuntimeError` assertions to benchmark scripts.
- **Uniform uncertainty reporting**: Use uniform sample SD (`ddof=1`), 95% Bootstrap or Wilson CIs, and explicit SD vs. SE plot labels. Distinguish single-policy episode binomial CIs from cross-training-seed variance.

## 4. Provenance, storage, and compute preflight

- **Honest provenance stamps**: Record real `git_sha`, `git_dirty`, per-stage `component_git_sha`, hardware, seed list, full hyperparameters, and operator/model schema version in every `summary.json` and checkpoint. Never hardcode constant stamps, and fail fast when loading checkpoints with incompatible schema versions.
- **Cross-machine storage manifest**: Keep heavy `.pt`, `.npz`, and raw datasets outside git under `$<PROJECT>_STORAGE_DIR`. Track canonical artifacts in a committed `results/storage_manifest.json` (`path`, `size_bytes`, `sha256`) with manifest/verify/mirror helpers.
- **Git LFS boundary**: Use Git LFS only in companion engineering repositories for compact tracked media or plots; never enable Git LFS in an Overleaf-synced manuscript repository.
- **Shared-server preflight**: Inspect `nvidia-smi` and foreign compute PIDs/UIDs before choosing GPUs. Measure single-job host PSS RAM before scaling concurrency, prefer shared simulator pools (`snapshot`/`restore`) over duplicate train/val/test pools, and launch long runs in persistent `herdr` panes (or Slurm) with metered proxy variables unset for downloads.
