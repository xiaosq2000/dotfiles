# Scientific Writing, Theory, and Prose Cadence

Synthesizes Paul Graham (*Write Simply*, 2021), Princeton ZLab (*Writing Guide*), and empirical Stage-1 lessons.

## 1. Hard boundaries

- **Human-led voice & no implicit rewrites**: Never silently rewrite human-authored manuscript sections from scratch. Align on an ontology or outline first, ask sharp questions whenever definitions overlap or causal steps jump, and co-edit via surgical diffs or paragraph-level drafts that preserve human cadence.
- **Truthful claim scope & no claims by naming**: Match every claim in `Abstract`, `Introduction`, formal statements, and captions strictly to proved hypotheses and measured evidence, including negative or boundary results. Never smuggle unproved properties into method, metric, or baseline names (for example, never call an equal-step run `"compute-matched"` when per-step cost differs). When an audit uncovers a caveat, tighten the theorem hypothesis or state the scope boundary cleanly in `Limitations` or `Appendix`—never stuff defensive audit-patch parentheticals into `Abstract` or `Introduction`.
- **Ontology, terminology & cross-field verification**: Use standard terms and maintain a zero-collision symbol budget (one canonical symbol per concept, consistent estimator hat notation, no overloading standard domain symbols). Retain mathematically load-bearing terms; verify theorem hypotheses and standard meanings across adjacent fields and in Zotero so borrowed terms are never silently redefined.
- **Clean identifiers & verified citations**: Strip internal labels, version tags, raw code identifiers, JSON keys, and run IDs from prose, tables, and captions; manage method names via LaTeX macros. Cite only keys in the project `.bib`, use `\citet` vs. `\citep` accurately, never write `"commonly assumed"` or `"widely believed"` without an explicit citation, and verify attributed claims and equations via `zotero-cli` rather than memory.

## 2. Defaults: narrative architecture, theory, and cadence

- **Reader-first simplicity; draft unconstrained, squeeze last**: Use ordinary words and direct sentences so ideas reach readers—including non-native English readers—with minimal friction. Do not compress prose to a page limit while drafting; establish conceptual clarity first, cut excess words during editing, and fit layout last. Write timelessly from first principles without narrating discarded prototypes.
- **Narrative architecture**:
  - *Story with a conflict*: Open `Abstract` and `Introduction` around a concrete tension or paradigm failure every reviewer recognizes, then present the work as its resolution. Keep `Abstract` compact and self-contained.
  - *Explicit contributions & clean `Introduction`*: State core contributions cleanly in 2–3 sentences across `Abstract` and `Introduction` and echo them in `Experiments`. Keep implementation plumbing, tuning grids, and unintroduced notation out of `Introduction`.
  - *Mechanism before abstraction*: Ground tensions in a concrete physical, statistical, or algorithmic mechanism before introducing an umbrella abstract noun as an earned summary.
  - *Paragraph & section discipline*: Keep one clear point per paragraph (split multi-topic walls, merge 1–2 line stubs) and avoid lone subsections. Open experimental subsections and paragraphs with the empirical finding or boundary takeaway, never `"Table X compares"` or `"Table X shows"`. Place concise thematic `Related Work` (`\paragraph{}` blocks) before the concluding section by default to preserve motivation-to-method flow, or after `Introduction` when background is prerequisite. Go beyond repeating the abstract in the concluding section (implications, limitations, failure cases, outlook), and apply identical prose and cross-reference discipline to the appendix.
- **Theory discipline**:
  - *Intuition $\to$ formalism $\to$ consequence*: Introduce each major formal object with one plain sentence of intuition, minimal notation in the main text (deferring proof scaffolding to the appendix), and one sentence linking it to why prior approaches fail or what experiments test.
  - *Estimator-agnostic `Definition`s & load-bearing `Theorem`s*: Separate the structural invariance or operator contract in a `Definition` from any specific numerical or neural estimator. Reserve `Theorem` for non-trivial quantitative or structural guarantees; credit borrowed results as cited `Lemma`s.
  - *Adversarial counterexample check*: Stress-test every formal claim and prose gloss against minimal analytic edge cases (violated regularity or closure assumptions, degeneracy, finite-sample/discretization drift, clipping or projection boundaries) before freezing prose.
- **Spare, high-contrast prose cadence** (editorial standards reviewed by humans/agents):
  - Cut throat-clearing wind-ups (*"To examine this mechanism, we write"*) and wordy constructions (`"X computes Y"` over `"X is a method that computes Y"`, `"to"` over `"in order to"`).
  - Mix short and medium sentences freely; split chained `which`/`that`/`and` or trailing `, -ing` participial clauses.
  - Replace dramatic modifiers (*"succeed remarkably"*), promotional adjectives (`novel`, `critical`, `great`), and AI clichés (`delve`, `underscore`, `groundbreaking`, `tapestry`, `myriad`) with exact quantitative or mathematical facts, and avoid repeating adjacent figure/table lists in prose.
  - Keep tense consistent within each section, spell out contractions (`do not`, `is not`), define abbreviations on first use, distinguish `e.g.,` from `i.e.,`, use uniform numeric precision (`81.2%` rather than `81.23%`), restrain bolding/capitalization, and resolve widow lines during final layout polish.

## 3. Task-specific examples

- **Conceptually or mathematically dense work**: Draft a self-contained unconstrained exposition first (for example, LuaLaTeX `notes/` with standalone TikZ schematics and annotated derivations) to stress-test definitions and proofs before carving out a page-bounded conference paper.
- **Geometric, dynamical, or constrained domains**: Probe theorem hypotheses explicitly against non-closed support, conformal metric rescaling, vanishing vector-field brackets, periodic wrap-around on $S^1$, rank-switching manifolds, finite-step integration drift, and action clipping.

## 4. Automated lint gates vs. editorial review

See [scripts/lint-manuscript.py](../scripts/lint-manuscript.py) (broader narrative, mathematical, and citation checks above are editorial standards, not automated regex gates).
