---
description: Check LaTeX manuscript/notes for notation consistency, math clarity, citations, and build warnings
argument-hint: "[file or directory]"
---
Load the `academic-research` skill and inspect `${1:-the LaTeX source in the current workspace}`.

Check:
1. **Notation & math consistency**: conflicting symbols, undefined variables, dimension/domain mismatches, theorem/proof assumptions aligned with statements.
2. **References & citations**: undefined `\ref`/`\eqref`/`\cite`, broken labels, duplicate labels. Treat `.bib` files as strictly read-only (Better BibTeX exports them one-way from Zotero).
3. **Build & lint hygiene**: run existing build or manuscript lint scripts if available; flag LaTeX errors, unresolved references, and severe overfull boxes.

List concrete issues with exact file paths and line numbers, and ask before making non-trivial edits to prose or notation.
