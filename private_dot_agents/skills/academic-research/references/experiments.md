# Experimental Rigor and Fair Baselines

## 1. Fairness, approval, and observability

- **Baseline fidelity and budgets**: Verify baselines against both paper and upstream code, tune them to their genuine best, and name adapted variants explicitly. Equalize capacity and budgets where compatible; equal update steps may not equal compute, wall time, or data/interaction budgets. If controlled settings conflict with a baseline's native regime (e.g., horizon, frozen encoders, loss scaling), get human approval to run both native and matched arms rather than handicapping prior work. Include matched-backbone pretrained or oracle references where informative.
- **Human gates and negative results**: Get prior human approval on critical design choices (fairness trade-offs, split units, metrics, selection rules) and before scaling compute. Report negative, null, or baseline-favoring results honestly without post-hoc metric shopping.
- **Config precedence and live logging**: Enforce deterministic config precedence (e.g., defaults < config file < CLI overrides) and log the resolved config at startup. Stream losses, gradients, resource curves, and qualitative samples (e.g., predictions or rollouts) live to a tracker (offline-synced if air-gapped), keeping immutable local raw logs authoritative for tables.

## 2. Staged pilots (default for training workloads)

| Stage | Deliverable | Promotion gate |
| --- | --- | --- |
| **1. Spec & dry-run** | Paper/code fidelity check and isolated sanity probes | Fail-fast checks pass (e.g., nonzero task gradients); confirm whether blind audit is needed |
| **2. Real-update pilot** | Actual startup with real updates, eval, live logs, samples, and resource profile | Real startup verified (never command `echo` or config dumps); per-arm durable progress confirmed before concurrency, resume, or stress tests; memory, worker recycling, shared-host contention, and queue policy (preemptible only with verified resume) sized from measurements |
| **3. Full-horizon pilot** | Complete single run per arm with live curves and qualitative outputs | Native baselines verified; initial state matches any pretrained prior; early checkpoints do not mask collapse; human reviews outputs and approves scaling |
| **4. Scaled confirmation** | Paired replicates on clean commit with verified manifest | Frozen configs, paired initial conditions, zero tuning on confirmation runs |

## 3. Splits, metrics, and provenance

- **Independent-unit splits and selection**: Split training, validation, and held-out sets by independent unit (e.g., scene, episode, subject, or document) with zero overlap. Freeze one pre-declared validation selection rule over fixed grids before evaluation; keep ablations single-variable. Once inspected during development, a held-out set becomes dev evidence—new random seeds on reused evaluation data are not fresh confirmation.
- **Real behavior and meaningful statistics**: Measure target end-to-end behavior directly rather than proxies (e.g., closed-loop post-clip outcomes in control rather than offline loss). Report meaningful uncertainty matched to the sampling unit, separating within-run noise from cross-run variance, and use scale-aware divergence guards rather than fixed-score assertions.
- **Provenance and manifests**: Stamp every run and artifact with `git_sha`, `git_dirty`, and resolved hyperparameters. Track heavy artifacts outside git via a manifest; validate checksums and training-budget metadata on load and verification, and refuse preflight or smoke-test artifacts in real runs or tables.
