# Scientific Writing, Theory, and Prose Cadence

Checked on 2026-12-02.

## 1. Two-stage clarity and abstraction

| Stage | Goal |
| --- | --- |
| **First AI draft** | Target ~70% first-read comprehension for a junior PhD student in the field. Build around one unified scientific principle and minimal formalization faithful to the code and proofs; reject decorative buzzwords. |
| **Human-in-the-loop deepening** | Refine paragraph by paragraph and sentence by sentence with the user; discuss structural cuts and figure trade-offs before editing. Adopt higher-level mathematical abstraction deliberately whenever it states the core idea more concisely and powerfully, accepting the trade-off in introductory readability. |

## 2. Narrative architecture and claim calibration

- **Mainstream anchor before niche routes**: Frame the `Abstract` around the central paradigm tension every reviewer in the field recognizes. Introduce specialized prior-work sub-branches in `Introduction` and `Preliminaries`, not in the opening setup of the `Abstract`.
- **Essence before means**: State the physical phenomenon, structural bottleneck, or unified invariance principle before the statistical estimator or neural architecture. Keep `Abstract` and `Introduction` free of low-level implementation plumbing.
- **Causal chaining**: State causes before effects, and connect each sentence's opening to the previous sentence's ending.
- **Detail placement**:
  - `Abstract` & `Introduction`: motivation, core mechanism, falsifiable hypotheses, compact contributions.
  - `Problem` & `Method`: complete algorithms, exact objectives, load-bearing definitions and theorems.
  - `Experiments`: claim-first findings, structured baseline taxonomy, single-variable ablations, honest failure boundaries and limitations.
- **Claim–evidence calibration**: Match claim scope to the exact conditions proved by theorems or measured across benchmarks. Distinguish continuous exact models from finite-step discretized algorithms, and physical feasibility sets from controller-induced equalities or safety inequalities. Place limitations in `Experiments` or `Limitations`, not as defensive disclaimers in `Abstract` or `Introduction`.
- **Claim-first experimental prose**: Open every experimental subsection and paragraph with the empirical takeaway or boundary finding, never `"Table X compares/shows/reports..."`.
- **Final deliverable only**: Write timelessly from first principles; never narrate past draft iterations or defend against discarded prototypes.

## 3. Theory discipline and counterexample gate

- **Estimator-agnostic `Definition`s**: Specify the invariance principle or abstract operator contract in a `Definition` without hard-coding one numerical filter or neural trick; instantiate the concrete estimator afterward.
- **Load-bearing `Theorem`s only**: Promote a claim to a `Theorem` only when it proves a non-trivial quantitative or structural guarantee. Never wrap textbook definitions, one-line identities, or heuristic local gating checks as standalone theorems.
- **Minimal mathematical layer**: Introduce in the main text only the mathematical objects the algorithm operates on. Defer higher-layer textbook scaffolding (e.g., extra connection or curvature machinery needed only inside a proof) to the appendix.
- **Adversarial counterexample check**: Stress-test every theorem, proposition, and prose assertion against minimal analytic counterexamples before freezing text (e.g., compact wrap-around such as $S^1$ breaking global pushforward KL equality under local injectivity, rank-switching discontinuities, finite-step discretization drift, boundary clipping).

## 4. Terminology, naming, and citation verification

- **Term introduction and consistency**: Bridge from familiar anchors into new terms with simple active clauses. Define every symbol, Greek letter, and abbreviation before first use across prose, captions, tables, and axes. Keep one canonical name and symbol per concept.
- **Semantic separation**: Distinguish nominal operating targets or priors from hard constraints or safety bounds. Never overload one word across algorithmic operations and physical feedback.
- **Clean published identifiers**: Strip raw code identifiers, debug qualifiers (`fixed ...`), JSON keys, `git_sha`, `ep_seed`, and internal run IDs (`Exp 1A`, `Arm`) from prose, tables, and captions. Manage method names via single LaTeX macros (`\ours`, `\oursfull`).
- **Baseline naming and titles**: Name baselines by recognizable literature lineage with parallel syntax exposing controlled factors (`Method (Ablation)` or `Method w/o X`). Prefer short, general titles over defensively qualified subtitles, and verify every section, theorem, and caption title matches its technical content.
- **Citation claim verification**: Cite only keys present in the project's `.bib` file (use `[TODO: cite ...]` if missing). Before attributing a specific mathematical assumption, algorithmic mechanism, or limitation to prior work, verify the exact passage or equation via `zotero-cli` (`search --mode citekey`, `read`, or reading notes) rather than relying on model memory.

## 5. Prose hygiene and cadence gates

Aligned with [scripts/lint-manuscript.py](../scripts/lint-manuscript.py):

| Tier | Checks |
| --- | --- |
| **Default `ERROR`** | Em-dashes (`---`, `—`) and spaced prose en-dashes (` -- `); paragraph-opening `"Table X compares/shows/reports..."` in experiments; emotional punctuation (`!`); unsubstantiated promotional adjectives; project-configured banned terms. |
| **Default `WARN`** (`--strict-style` upgrades to `ERROR`) | Inline `$` math in `Abstract`/`Introduction` (allow explicitly when rates or complexity bounds are the headline result); mean sentence length outside `[20.0, 26.5]` words; consecutive short pivot sentences (`<= 12` words; keep isolated short pivot sentences at conceptual turns); trailing participial clauses (`..., making/enabling ...`) `>= 15%`; logical connector density `> 1.55` per 100 words. |
