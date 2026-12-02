# Figures, Theme SSOT, Rollout Media, and Companion Slides

Checked on 2026-12-02.

## 1. Visual single source of truth (`configs/paper_theme.toml`)

- Copy [resources/paper_theme.toml](../resources/paper_theme.toml) into `<code-repo>/configs/paper_theme.toml` to centralize paper title, `\ours`, `\oursfull`, active semantic palette, typography preset, and 1:1 venue column widths:

| Venue preset | Single-column width | Full-width span |
| --- | ---: | ---: |
| `ieee_two_col` (`IEEEtran` / RSS / ICRA / RA-L) | `8.84 cm` | `18.14 cm` |
| `neurips` | `6.75 cm` | `13.97 cm` |
| `icml` | `8.25 cm` | `17.15 cm` |
| `cvpr` | `8.30 cm` | `17.46 cm` |

- **Double-blind naming hygiene**: Keep palette names and keys institution- and project-neutral (e.g., `crimson_navy`, `ours`, `oracle`, `baseline_1..4`) so supplementary code releases never leak author affiliations.
- **Overleaf-clean macro export**: Generate `<paper-repo>/macros.tex` from `configs/paper_theme.toml` without emitting internal relative-path comments (`% Auto-generated from ../...`).
- **Bidirectional label sync**: Mirror any manual TikZ or figure label edit made in `<paper-repo>/figures/` back into the `<code-repo>` generator script immediately so regeneration never reverts notation.
- **Lightweight vector exports**: Export pure-TikZ or Matplotlib vector PDFs at exact 1:1 target widths; rasterize only dense scatter or heatmap interiors (`rasterized=True`, 300 DPI) to keep each PDF under `1-2 MB`.
- **TikZ standalone `\cite` guard**: Define fallback citation macros (`\providecommand{\cite}[2][]{[\detokenize{#2}]}`, plus `\citep`/`\citet` when using `natbib`) **only** inside a standalone wrapper `.tex` or `\ifstandalone` block—never inside a shared `.tikz`/`.tex` file `\input` by `main.tex`.

## 2. Qualitative rollout and diagnostic figure honesty

- **Same state, same version, same scale**: Render qualitative comparisons from the exact validation-selected checkpoints reported in main tables, using identical initial states and uniform coordinate scales across methods. Disclose any dimensionality-reduction or per-axis scaling explicitly.
- **Telemetry-faithful markers**: Plot terminal success, violation, and timeout markers strictly from recorded rollout telemetry—never hardcoded by method name. Audit post-success settle or dwell tails for hidden constraint violations, and disclose rollout seed selection criteria in captions or appendix.
- **Headless render sanity gate**: Assert nonzero file size and non-blank pixel variance (`std(rgb) > threshold`) on every exported PNG or MP4 frame to catch headless EGL/PBR camera occlusions or lighting blowouts automatically.

## 3. Companion presentation slides (`<code-repo>/slides/`)

- Keep `slides/` inside `<code-repo>` (never in Overleaf `<paper-repo>`), reading `<paper-repo>/*.bib` read-only via BibLaTeX. Move superseded decks to `slides/aside-YYYY-MM-DD/`.
- **Three-mode 16:9 LuaLaTeX Beamer structure** sharing one frame body via `\notemode`:

| Entry point | `\notemode` | Output |
| --- | :---: | --- |
| `main.tex` | `0` | 16:9 animated presentation with linked H.264 `yuv420p` videos (`videos/*.mp4`) and `*_poster.png` fallbacks. |
| `main_handout.tex` | `2` | 16:9 static handout PDF (`build/main_handout.pdf`) with overlays collapsed. |
| `main_notes.tex` | `1` | 32:9 side-by-side slide + speaker notes PDF, paired with standalone timed `speaker_notes.md`. |

- **Portable sharing bundle**: Export a self-contained `.zip` placing the compiled presentation PDF beside flat, sequentially numbered `yuv420p` MP4 files (`01_*.mp4`, `02_*.mp4`, ...) with relative links so external video playback works reliably across Linux, macOS, and Windows PDF viewers.
