# Scientific Writing, Theory, and Prose Cadence

Checked on 2026-12-26.

Synthesizes Paul Graham (*Write Simply*, 2021), Princeton ZLab (*Writing Guide*), and empirical Stage-1 lessons.

## 1. Reader-first simplicity and drafting workflow

- **Write for the reader, not yourself (ZLab G.1; Paul Graham)**: Use ordinary words and clear sentences so ideas reach the reader with minimal friction. Difficult ideas never justify difficult prose, especially for non-native English readers. Writing simply also exposes weak reasoning immediately.
- **Ontology-first gate (freeze before prose)**: Before drafting, lock a 1-page ontology specifying **at most 1–3 core new terms** (ZLab G.1), plain standard terms for everything else, and a **zero-collision symbol budget**. Never coin compound noun phrases mid-paragraph.
- **Draft unconstrained, squeeze last (ZLab LA.2)**: Do not squeeze prose to fit a page limit during drafting. For conceptually or mathematically dense work, write a self-contained unconstrained exposition first (e.g., LuaLaTeX `notes/` with standalone TikZ figures and annotated equations reusable for journal or post-review web SVG export) to stress-test the ontology in prose; carve out and fit the page-bounded conference paper last.
- **Socratic gate & non-sycophantic co-drafting**: In human-in-the-loop writing, align foundational domain terms (e.g., environment vs. constraint vs. task vs. prior) and verify literature conventions and symbol collisions in Zotero before drafting. Never blindly echo an author's off-the-cuff phrasing; withhold prose polishing and ask 1–3 sharp questions whenever definitions overlap or causal steps jump.
- **Human-led voice and cutting passes (ZLab LLM.1; Paul Graham)**: Write core drafts fast, then spend editing time cutting (~20% of words without losing meaning, ZLab L.1). Do not let coding agents silently rewrite full human-crafted sections from scratch; prefer outline locks, paragraph-by-paragraph co-editing, and minimal diff suggestions that preserve human cadence.

## 2. Narrative architecture and paragraph discipline

- **Story with a conflict (ZLab G.3)**: Open `Abstract` and `Introduction` around a real tension every reviewer recognizes (two goals that seem incompatible, or a concrete failure of mainstream paradigms), then introduce the work as the resolution. Keep `Abstract` concise ($\le 18$ single-column lines; shorter is often better, ZLab S.3).
- **Explicit contributions (ZLab G.2)**: State the core contributions cleanly in 2–3 sentences across `Abstract` and `Introduction` and echo them in `Experiments`—do not leave readers guessing or parsing method descriptions disguised as contributions.
- **No method plumbing in `Introduction` (ZLab S.4)**: Keep `Abstract` and `Introduction` free of implementation details, hyperparameters, or specialized tools. If understanding a phrase in `Introduction` requires context not yet introduced, move it later.
- **Earn abstract nouns from concrete mechanisms**: Ground new tensions in a concrete physical or algorithmic example and plain mechanisms before naming umbrella abstractions. Never open with under-defined contrasts (e.g., *"geometry vs. measure"*) before the underlying objects are defined; introduce the abstract noun at the end of the passage as an earned summary or bridge.
- **One point per paragraph (ZLab S.1–S.2)**: Every paragraph must be summarizable in one short sentence; split multi-point paragraphs. Aim for 5–8 lines single-column (at most ~14 lines double-column, excluding citations), and merge stubs under 3 lines.
- **Causal chaining & claim-first experiments**: State causes before effects without mechanically repeating words across adjacent sentences. Open every experimental subsection and paragraph with the empirical takeaway or boundary finding, never `"Table X compares/shows/reports..."`.
- **No defensive audit-patch parentheticals**: Match claim scope rigorously to proved theorems and measured evidence without overclaiming (ZLab G.5). When an audit flags a caveat, fix the theorem hypothesis or place the boundary cleanly in `Limitations` or `Appendix`—never stuff defensive disclaimers into parentheticals inside `Abstract` or `Introduction`.
- **Related Work, Conclusion, and Appendix (ZLab S.8–S.12, AP.1–AP.6)**:
  - Place concise Related Work (2–3 `\paragraph{}` blocks, max 4) right before `Conclusion` by default to keep motivation $\to$ method flow unbroken, or right after `Introduction` only when readers genuinely need that background first.
  - Title the ending `Conclusion and Discussion` and go *beyond* the abstract (implications, limitations, failure cases, outlook).
  - Avoid lone subsections and subsubsections; apply identical prose, paragraph, and layout hygiene to the appendix, verifying all cross-references and updated numbers stay in sync.
- **Final deliverable only**: Write timelessly from first principles; never narrate discarded prototypes or past draft iterations.

## 3. Theory discipline and counterexample gate

- **Intuition $\to$ formalism $\to$ consequence**: Introduce each major formal object with one plain sentence of physical or conceptual intuition, state the cleanest possible math, and follow with one sentence connecting it back to why existing approaches break or what experiments test.
- **Estimator-agnostic `Definition`s**: Specify the invariance principle or abstract operator contract in a `Definition` without hard-coding one numerical filter or neural trick; instantiate the concrete estimator afterward.
- **Load-bearing `Theorem`s only**: Promote a claim to a `Theorem` only when it proves a non-trivial quantitative or structural guarantee. Credit borrowed results honestly as cited `Lemma`s rather than dressing them as new main theorems.
- **Minimal mathematical layer & zero-collision notation**: Introduce in the main text only the mathematical objects the algorithm or core insight operates on; defer proof-only scaffolding to the appendix. Enforce one canonical symbol per concept, use a consistent hat convention for estimated vs. exact quantities, and never overload universal letters (such as RL discount $\gamma$ or reward $r$).
- **Adversarial counterexample check**: Stress-test every theorem, proposition, and prose assertion against minimal analytic counterexamples before freezing text (e.g., non-closed support, conformal metric dependence, vanishing Lie brackets, compact wrap-around on $S^1$, rank-switching discontinuities, finite-step drift, boundary clipping).

## 4. Language, formatting, and citation verification

- **Cut words ruthlessly (ZLab L.1)**: Prefer `"X does..."` over `"X is a method that does..."`, and `"to"` over `"in order to"`.
- **Mix short and medium sentences freely (Paul Graham; ZLab L.4)**: Never force artificially long sentences. Avoid chaining `which`, `that`, `and`, or trailing `, -ing` participial clauses—start a new sentence instead. Avoid consecutive `A, B, or C` list enumerations and opening multi-citation bricks where one concrete example and 1–2 anchor citations carry the point cleanly.
- **Spare, high-contrast cadence**:
  - **Cut throat-clearing**: Drop wind-up announcements (*"To examine this mechanism, we write..."*, *"Two differences separate..."*); open directly with the claim, contrast, or definition.
  - **Pair setup with a short verdict**: Follow a 15–20 word setup sentence with a 4–8 word verdict to land a contrast or takeaway (*"When the goal changes at test time, distributions fitted to past demonstrations quickly go stale. The physical constraint does not."*).
  - **Prefer exact facts over dramatic modifiers**: Replace theatrical adjectives (*"unforgiving constraints"*, *"succeed remarkably"*) with exact physical or mathematical facts (*"a submanifold of measure zero"*), and never repeat in prose a list already shown in an adjacent figure or table.
- **Plain, specific academic English (ZLab L.2, L.5–L.10)**:
  - Avoid promotional self-praise (`novel`, `critical`, `great`) and AI clichés (`delve`, `underscore`, `groundbreaking`, `tapestry`, `myriad`).
  - Never assert `"commonly assumed"` or `"widely believed"` without an explicit citation.
  - Use consistent simple present tense per section, spell out contractions (`do not`, `is not`), define every abbreviation on first use, and distinguish `e.g.,` (for example) from `i.e.,` (that is).
- **Formatting restraint (ZLab F.1–F.7, LA.1)**: Keep formatting, hyphenation, and number precision (`81.2%` rather than `81.23%`) consistent; use bolding and capitalization sparingly; eliminate widow lines (1–3 words) and widow paragraphs via phrasing during final layout polish.
- **Clean published identifiers & verified citations (ZLab C.1–C.10)**: Strip raw code identifiers, JSON keys, and internal run IDs from prose, tables, and captions; manage method names via LaTeX macros. Cite only keys in the project `.bib`, use `\citet` vs. `\citep` accurately, and verify attributed claims/equations via `zotero-cli` rather than memory.

## 5. Automated lint gates

Aligned with [scripts/lint-manuscript.py](../scripts/lint-manuscript.py):

| Tier | Checks |
| --- | --- |
| **Default `ERROR`** | LaTeX/BibTeX errors, undefined refs/citations, `Overfull \hbox`; standalone appendix external-label parity; optional `pdfinfo` page budget (enable only during final submission fit); template tampering (`\vspace`, `\linespread`, margin overrides); prose em-dashes (`---`, `—`) and spaced en-dashes (` -- `); non-claim-first `"Table X compares/shows..."` in experiments; project-configured banned terms. |
| **Default `WARN`** (`--strict-style` upgrades to `ERROR`) | Inline `$` math in `Abstract`/`Introduction` (allow explicitly when rates/bounds are the headline result); bloated sentences (mean `> 26.0` words or individual prose sentence `> 38` words—short sentences are never penalized); contractions (`don't`, `isn't`) in prose; AI clichés (`delve`, `underscore`, `groundbreaking`, `tapestry`, `myriad`); trailing participial clauses (`..., making/enabling ...`) `>= 15%`; logical connector density `> 1.55` per 100 words. |
