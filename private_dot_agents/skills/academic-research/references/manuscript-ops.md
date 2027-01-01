# Manuscript Repository, Overleaf Sync, and LaTeX Operations

Checked on 2026-12-02.

## 1. Dual-repository companion layout

| Repository | Owns | Never stores |
| --- | --- | --- |
| **Engineering repo (`<code-repo>`)** | Source code, benchmark & plotting scripts, `configs/paper_theme.toml`, `results/` (compact summaries + `storage_manifest.json`), `reviews/`, and `slides/`. | Overleaf sync remotes. |
| **Manuscript repo (`<paper-repo>`)** | LaTeX manuscript sources (`main.tex`, `macros.tex`, `sections/`), manuscript-referenced figures, `.bib`, and venue style files; local drafting docs only on `dev`. | Git LFS pointers, heavy checkpoints, datasets, videos, or `slides/`. |

## 2. Overleaf-invisible three-branch workflow

Coauthors on Overleaf must see a clean, natural, human-edited project on `main`
with zero trace of local Git/AI tooling and zero disrupted builds or comments.

| Branch | Role |
| --- | --- |
| `dev` | Active local drafting and AI collaboration: manuscript edits, `AGENTS.md`, `README.md`, revision plans, evidence ledgers, candidate galleries, and standalone companion appendices. |
| `main` | Clean Overleaf-synced branch shared with coauthors: accepted `.tex` sources, manuscript-referenced figures, `.bib`, and required venue style files only. Exclude all dotfiles, build outputs, `AGENTS.md`, `README.md`, `docs/`, and internal files. |
| `publish/<topic>` | Branched from updated `main`. Receives accepted manuscript files from `dev` by explicit path allowlist, passes stealth and compile gates, then merges into `main` via PR. Never merge `dev` directly into `main`. |
| `archive/v*` | Optional frozen snapshot of a prior submission stage or major revision. |

### External worktree sync procedure

Avoid switching `dev <-> main` inside a single working tree where
`.git/info/exclude` masks untracked or internal files:

1. Pull Overleaf changes into GitHub/local `main` first (Overleaf GitHub sync is manual; resolve remote changes before preparing a push).
2. Create an external sibling worktree off updated `main`:
   `git worktree add ../<paper>-publish -b publish/<topic> main`
3. Transfer accepted manuscript files explicitly from `dev`:
   `git restore --source=dev -- main.tex macros.tex sections/ figures/`
4. Strip any internal generator headers (`% Auto-generated from ../...`), `% TODO(agent)` notes, or raw identifiers; leave untouched coauthor paragraphs unformatted so diffs stay surgical.
5. Run both deterministic gates in the publish worktree:
   - `scripts/audit-overleaf.py --root .` (or `--git-ref publish/<topic>`)
   - `scripts/lint-manuscript.py --root . --log build/main.log`
6. Push `publish/<topic>` and squash-merge into `main` only when authorized, using natural human commit messages (overriding `git-shipping` Conventional Commits on `main`). Never force-push `main` or an Overleaf remote, and coordinate pushes during active coauthor review.
7. Sync coauthor edits from `main` back into `dev` via explicit file copy or manuscript-only commit. Leave `../<paper>-publish` in place unless the user explicitly authorizes worktree removal.

## 3. LaTeX authoring, build, and desk-reject template lock

- **Sentence-per-line formatting**: Put each prose sentence on one source line with blank lines between paragraphs (preserving clean sentence-granularity diffs against Overleaf coauthors). Disable fixed-width wrapping; preserve equation, `tabularray`/`booktabs`, and TikZ blocks.
- **Overleaf toolchain parity**: Target standard `pdflatex` + `bibtex` with `\usepackage{microtype}` and zero `--shell-escape` packages (no `minted`, `svg`, or TikZ `externalize`). Compile locally via:
  `latexmk -pdf -interaction=nonstopmode -halt-on-error -outdir=build main.tex`
- **Paths and figure weights**: Use lowercase ASCII filenames without spaces and root-relative paths (`figures/...`, never `../...`). Rasterize dense scatter/heatmap internals inside vector PDFs (`rasterized=True` at 300 DPI) and keep individual figures under `1-2 MB` (well below Overleaf's `50 MB` limit).
- **Table restraint**: Keep one method per row (no slash-packed rows), one best-tuned operating point per swept baseline, minimal in-plot text boxes, and uniform symbols across panels and prose.
- **Desk-reject template-integrity ban**: Strictly prohibit `\vspace`, `\vskip`, `\addvspace`, `\enlargethispage`, `\linespread`, `\baselinestretch`, `\geometry`, `\clubpenalty=10000`, `\widowpenalty=10000`, and manual `\setlength`/`\addtolength` overrides on float, caption, display, or page dimensions (`\textfloatsep`, `\abovecaptionskip`, `\columnsep`, `\textwidth`, etc.).
- **Conditional standalone companion appendix**: Only when a venue counts any PDF appendix toward the strict main-text page budget or requires a separate supplementary PDF, toggle `\includeappendixfalse` in `main.tex`, compile a standalone companion `.tex` kept off `main`, and verify external label parity (`\def\@currentlabel{...}\label{...}` or `xr`) against `build/main.aux`. For single-PDF venues (e.g., NeurIPS, ICML, ICLR, CoRL), keep the appendix inside `main.tex` after `\bibliography`.

## 4. Overleaf `main` vs. submission archive (`arXiv` / camera-ready)

| Artifact | Overleaf `main` | arXiv / camera-ready source bundle |
| --- | --- | --- |
| `.bbl` file | **Exclude** (Overleaf runs `latexmk` / `bibtex` natively). | **Include** exact compiled `main.bbl` (arXiv does not run BibTeX). |
| `.tex` comments | Keep only clean human comments; strip AI/internal notes. | Strip `%` comments (`latexpand --empty-comments`) so internal notes never ship publicly. |
| Unused files | Only manuscript-referenced files; zero dotfiles or build artifacts. | Prune unreferenced figures/macros and verify a clean standalone build in a temp directory. |

## 5. Evidence ledger and final pre-submission verification

- **Evidence ledger on `dev`**: Maintain a repo-local ledger mapping every reported number 1-to-1 to exact `summary.json` keys and `git_sha`.
- **Deterministic lint gate**: Run [scripts/lint-manuscript.py](../scripts/lint-manuscript.py) to verify zero LaTeX/BibTeX errors, undefined references/citations, multiply-defined labels, or `Overfull \hbox`, template-integrity compliance, conditional `main.aux` label parity, and exact `pdfinfo` page count.
- **Page-by-page visual check**: Render pages to PNG (`pdftoppm -png -r 150 build/main.pdf build/page`) and inspect every page visually for clipping, overlap, or layout drift before delivery.
