# Experimental Rigor and Fair Baselines

Checked on 2027-01-01.

## 1. Principles

- **Elevate baselines, credit prior work**: Tune strong baselines toward their genuine best and give prior work full credit—strong baselines sharpen the value of our own contribution.
- **Holistic fairness with human judgment**: Fair comparison follows scientific principles, not dogmatic uniformity. When controlled variables conflict with a baseline's native regime (e.g., reward shift, encoder training, horizon), involve the human researcher and run both arms explicitly rather than handicapping a method.
- **Human-friendly observability**: Stream every pilot and full run continuously to a visual tracker (e.g., W&B—offline+sync on air-gapped nodes—or TensorBoard) with per-term losses/grads, system RAM/VRAM curves, and demo/rollout media so humans can inspect data and dynamics quickly, while keeping local immutable raw files (`metrics.jsonl`, `summary.json`, manifest) as SSOT for paper tables.

## 2. Staged workflow and deliverables

| Stage | Deliverable | Promotion gate |
| --- | --- | --- |
| **1. Spec & pre-GPU check** (`0` GPU) | Baseline fidelity note (paper + official repo) and isolated CPU checks | Runtime checks fail fast; task-only gradient nonzero; remind human if an independent audit is warranted before multi-hour runs |
| **2. Real-update pilot** (`5–10` min GPU) | Live-tracked pilot on real checkpoint/env (~100–250 updates), 4–8 demo/rollout previews, and resource profile (wall time, VRAM, host RAM slope) | Step-0 matches prior; loss terms balanced; post-update rollouts survive; runtime plumbing verified live (line-by-line log/tracker streaming, CLI-over-config precedence, core outputs saved before auxiliary benchmarks); `--mem`, worker recycling, and queue type sized from measurements |
| **3. Single-seed pilot** (`seed=0`) | Full-horizon live run (task curves, per-term losses/grads, resource curves, rollout media) | Baselines tuned to native best first; no step-0 winner masking collapse; human inspects curves/media, decides whether to scale to multi-seed, and is reminded whether a multi-agent review is needed |
| **4. Multi-seed confirmation** (`N×` runs) | Clean-`CODE_SHA` raw shards and verified manifest | Frozen configs, paired seeds/initial states, zero tuning on confirmation seeds |

## 3. Hard boundaries

- **Parity & upper bounds**: Equalize capacity, encodings, and update budgets when structurally compatible; name adapted variants explicitly. Run privileged/oracle references with identical backbones and wrappers.
- **Splits & selection**: Isolate episode/scene-clustered `train`, `val_select`, `test_eval`, and benchmark/OOD panels with zero hash intersection. Treat any inspected `test_eval` panel as dev evidence and hold out fresh confirmation seeds/panels. Select one `val_select` operating point per method via one pre-declared rule over clean a priori grids; keep ablations single-variable and tables grouped (*Pretrained Prior* / *Privileged Reference* / *Learned Baselines + Proposed*).
- **Metrics & physical honesty**: Evaluate closed-loop trajectories directly. Record post-clip actions and post-step outcomes (`success + violation + other == 1.0`, unfiltered `All` + tail quantiles, verified physical units, uniform `ddof=1` SD and 95% CIs), and gate selection and automated verdicts on worst-case per-instance feasibility across every compared baseline. Use scale-aware divergence aborts on bounded targets.
- **Fail-fast provenance & compute hygiene**: Stamp real `git_sha`, `git_dirty`, schema, and hyperparameters everywhere. Enforce trusted SHA-256, training-budget metadata, and `is_preflight == False` on all staged/auxiliary checkpoints at load and verification time. Persist metrics and checkpoints per arm before running crash-prone timing or stress probes so multi-hour jobs resume cleanly. Keep heavy artifacts outside git (`results/storage_manifest.json`) and use plain Git in Overleaf repos. Use preemptible queues for verified-resumable workloads; check foreign GPU UIDs, recycle leaking worker pools, and run downloads without metered proxy variables.
