#!/usr/bin/env python3
"""Deterministic LaTeX manuscript lint gate.

Default ERROR tier (exit 1):
  - LaTeX/BibTeX compilation errors, undefined refs/citations, Overfull \\hbox
  - External label parity between main.aux and standalone companion appendices
  - Optional pdfinfo page-budget enforcement (--exact-pages / --max-pages)
  - Desk-reject template tampering (\\vspace, \\linespread, margin overrides)
  - Em-dashes (--- / Unicode em-dash) and spaced prose en-dashes ( -- )
  - Non-claim-first experimental paragraph openings ("Table X compares/shows...")
  - Project-configured banned terms or regexes

Default WARN tier (exit 0 unless --strict-style):
  - Inline math ($) in Abstract / Introduction
  - Opening prose simplicity (Paul Graham / ZLab): bloated sentence length
    (mean > 26.0 words or individual sentence > 38 words; short sentences are
    never penalized), trailing participial clauses, logical connector density,
    prose contractions, and AI-cliche buzzwords
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tempfile
import tomllib
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

COMMENT_STRIP_RE = re.compile(r"(?<!\\)%.*$")
OVERFULL_HBOX_RE = re.compile(
    r"Overfull \\hbox \((\d+(?:\.\d+)?)pt too wide\)"
)
UNDEF_REF_RE = re.compile(
    r"Warning: (?:Reference|Citation)\b"
    r"|There were undefined references"
    r"|There were multiply-defined labels"
    r"|Label\(s\) may have changed"
)
NEWLABEL_RE = re.compile(r"\\newlabel\{([^}]+)\}\{\{([^}]*)\}")
CURRENTLABEL_RE = re.compile(
    r"\\def\\@currentlabel\{([^}]+)\}\\label\{([^}]+)\}"
)

TEMPLATE_TAMPER_RE = re.compile(
    r"\\(vspace|vskip|addvspace|enlargethispage|linespread|baselinestretch"
    r"|geometry)\b"
    r"|\\(clubpenalty|widowpenalty)\s*=\s*10000\b"
    r"|(?:\\(?:setlength|addtolength)\s*\{?\s*|^\s*)"
    r"\\(textfloatsep|dbltextfloatsep|floatsep|dblfloatsep|abovecaptionskip"
    r"|belowcaptionskip|abovedisplayskip|belowdisplayskip|columnsep"
    r"|topmargin|textheight|textwidth)\b"
)

SKIP_PROSE_ENV_RE = re.compile(
    r"\\begin\{(tikzpicture|tabular\*?|tblr|longtblr|equation\*?|align\*?"
    r"|gather\*?|multline\*?|verbatim|lstlisting)\}.*?"
    r"\\end\{\1\}",
    re.DOTALL,
)
DISPLAY_MATH_RE = re.compile(r"\\\[.*?\\\]|\$\$.*?\$\$", re.DOTALL)
INLINE_MATH_RE = re.compile(r"(?<!\\)\$[^$\n]+\$")
PROSE_DASH_RE = re.compile(r"---|—|\s--\s")

FLOAT_ENV_RE = re.compile(
    r"\\begin\{(figure\*?|table\*?)\}.*?\\end\{\1\}",
    re.DOTALL,
)
TABLE_OPENER_RE = re.compile(
    r"^\s*(?:Table|Tables|Fig\.|Figure|Figures)(?:~|\s)+\\ref\{[^}]+\}"
    r"(?:\s+and\s+(?:Table|Fig\.|Figure)(?:~|\s)+\\ref\{[^}]+\}[a-z]?)?"
    r"\s+(?:compares|compare|reports|report|shows|show|lists|list"
    r"|summarizes|summarize|isolates|isolate)\b"
)
CONNECTOR_RE = re.compile(
    r"\b(however|therefore|thus|moreover|furthermore|consequently"
    r"|nevertheless|nonetheless|accordingly|specifically|in particular"
    r"|in contrast|conversely|instead)\b",
    re.IGNORECASE,
)
PARTICIPIAL_TAIL_RE = re.compile(r",\s+[a-z]+ing\b[^.;:]*[.?!]$")
CONTRACTION_RE = re.compile(
    r"\b(?:don't|doesn't|didn't|isn't|aren't|wasn't|weren't|can't|couldn't"
    r"|won't|wouldn't|shouldn't|haven't|hasn't|hadn't|it's|that's|there's"
    r"|we're|they're|you're|let's)\b",
    re.IGNORECASE,
)
AI_CLICHE_RE = re.compile(
    r"\b(?:delve|delves|delving|underscore|underscores|underscoring"
    r"|groundbreaking|game-changing|revolutionary|tapestry|myriad)\b",
    re.IGNORECASE,
)


@dataclass
class Finding:
    severity: str
    rule: str
    path: str
    message: str


def _preserve_newlines(match: re.Match[str]) -> str:
    return "\n" * match.group(0).count("\n")


def _resolve_path(root: Path, raw: str | Path) -> Path:
    p = Path(raw)
    return p if p.is_absolute() else (root / p)


def _rel_label(root: Path, path: Path) -> str:
    try:
        return path.resolve().relative_to(root.resolve()).as_posix()
    except ValueError:
        return str(path)


def _check_log_file(
    root: Path,
    log_path: Path,
    allow_overfull_pt: float,
    findings: list[Finding],
) -> None:
    rel = _rel_label(root, log_path)
    text = log_path.read_text(encoding="utf-8", errors="ignore")
    for lineno, line in enumerate(text.splitlines(), 1):
        if line.startswith("! "):
            findings.append(
                Finding("ERROR", "latex_error", f"{rel}:{lineno}", line.strip())
            )
        if UNDEF_REF_RE.search(line):
            findings.append(
                Finding(
                    "ERROR",
                    "undefined_ref",
                    f"{rel}:{lineno}",
                    line.strip(),
                )
            )
        m = OVERFULL_HBOX_RE.search(line)
        if m and float(m.group(1)) > allow_overfull_pt:
            findings.append(
                Finding(
                    "ERROR",
                    "overfull_hbox",
                    f"{rel}:{lineno}",
                    line.strip(),
                )
            )

    blg_path = log_path.with_suffix(".blg")
    if blg_path.exists():
        blg_rel = _rel_label(root, blg_path)
        blg_text = blg_path.read_text(encoding="utf-8", errors="ignore")
        for lineno, line in enumerate(blg_text.splitlines(), 1):
            if re.search(r"There (?:was|were) \d+ error message", line):
                findings.append(
                    Finding(
                        "ERROR",
                        "latex_error",
                        f"{blg_rel}:{lineno}",
                        line.strip(),
                    )
                )


def _check_external_labels(
    root: Path,
    main_aux: Path,
    standalone_paths: list[Path],
    findings: list[Finding],
) -> None:
    if not main_aux.exists() or not standalone_paths:
        return
    aux_text = main_aux.read_text(encoding="utf-8", errors="ignore")
    main_labels = dict(NEWLABEL_RE.findall(aux_text))
    for st_path in standalone_paths:
        if not st_path.exists():
            continue
        rel = _rel_label(root, st_path)
        for lineno, raw_line in enumerate(
            st_path.read_text(encoding="utf-8", errors="ignore").splitlines(),
            1,
        ):
            code = COMMENT_STRIP_RE.sub("", raw_line)
            for expected_val, key in CURRENTLABEL_RE.findall(code):
                if key not in main_labels:
                    findings.append(
                        Finding(
                            "ERROR",
                            "external_label_mismatch",
                            f"{rel}:{lineno}",
                            f"External label {key!r} is absent from main.aux",
                        )
                    )
                elif main_labels[key] != expected_val:
                    findings.append(
                        Finding(
                            "ERROR",
                            "external_label_mismatch",
                            f"{rel}:{lineno}",
                            f"Label {key!r} has {expected_val!r} but main.aux "
                            f"has {main_labels[key]!r}",
                        )
                    )


def _check_page_budget(
    root: Path,
    pdf_path: Path,
    exact_pages: int | None,
    max_pages: int | None,
    findings: list[Finding],
) -> None:
    if exact_pages is None and max_pages is None:
        return
    rel = _rel_label(root, pdf_path)
    if not pdf_path.exists():
        findings.append(
            Finding(
                "ERROR",
                "page_budget",
                rel,
                "PDF not found for page-budget check",
            )
        )
        return
    try:
        info = subprocess.check_output(["pdfinfo", str(pdf_path)], text=True)
    except (OSError, subprocess.CalledProcessError) as exc:
        findings.append(
            Finding("ERROR", "page_budget", rel, f"pdfinfo failed: {exc}")
        )
        return
    m = re.search(r"^Pages:\s+(\d+)$", info, re.MULTILINE)
    if not m:
        findings.append(
            Finding(
                "ERROR",
                "page_budget",
                rel,
                "Could not parse Pages field from pdfinfo output",
            )
        )
        return
    pages = int(m.group(1))
    if exact_pages is not None and pages != exact_pages:
        findings.append(
            Finding(
                "ERROR",
                "page_budget",
                rel,
                f"Expected exactly {exact_pages} pages, got {pages}",
            )
        )
    if max_pages is not None and pages > max_pages:
        findings.append(
            Finding(
                "ERROR",
                "page_budget",
                rel,
                f"Page count {pages} exceeds max {max_pages}",
            )
        )


def _check_template_tamper(
    root: Path,
    tex_files: list[Path],
    findings: list[Finding],
) -> None:
    for path in tex_files:
        if not path.exists():
            continue
        rel = _rel_label(root, path)
        for lineno, raw_line in enumerate(
            path.read_text(encoding="utf-8", errors="ignore").splitlines(),
            1,
        ):
            code = COMMENT_STRIP_RE.sub("", raw_line)
            m = TEMPLATE_TAMPER_RE.search(code)
            if m:
                cmd = next(g for g in m.groups() if g)
                findings.append(
                    Finding(
                        "ERROR",
                        "template_tamper",
                        f"{rel}:{lineno}",
                        f"Banned template-modifying command \\{cmd}",
                    )
                )


def _strip_non_prose(text: str) -> str:
    stripped = "\n".join(
        COMMENT_STRIP_RE.sub("", line) for line in text.splitlines()
    )
    stripped = SKIP_PROSE_ENV_RE.sub(_preserve_newlines, stripped)
    stripped = DISPLAY_MATH_RE.sub(_preserve_newlines, stripped)
    stripped = INLINE_MATH_RE.sub("", stripped)
    return stripped


def _check_prose_dashes(
    root: Path,
    prose_files: list[Path],
    findings: list[Finding],
) -> None:
    for path in prose_files:
        if not path.exists():
            continue
        rel = _rel_label(root, path)
        cleaned = _strip_non_prose(
            path.read_text(encoding="utf-8", errors="ignore")
        )
        for lineno, line in enumerate(cleaned.splitlines(), 1):
            m = PROSE_DASH_RE.search(line)
            if m:
                findings.append(
                    Finding(
                        "ERROR",
                        "prose_dash",
                        f"{rel}:{lineno}",
                        f"Banned prose dash {m.group(0)!r}",
                    )
                )


def _check_table_openers(
    root: Path,
    experiment_files: list[Path],
    findings: list[Finding],
) -> None:
    for path in experiment_files:
        if not path.exists():
            continue
        rel = _rel_label(root, path)
        for lineno, raw_line in enumerate(
            path.read_text(encoding="utf-8", errors="ignore").splitlines(),
            1,
        ):
            code = COMMENT_STRIP_RE.sub("", raw_line)
            if TABLE_OPENER_RE.search(code):
                findings.append(
                    Finding(
                        "ERROR",
                        "table_opener",
                        f"{rel}:{lineno}",
                        "Open experimental paragraphs with a claim, not "
                        "'Table/Fig X compares/shows...'",
                    )
                )


def _check_banned_patterns(
    root: Path,
    tex_files: list[Path],
    patterns: list[re.Pattern[str]],
    findings: list[Finding],
) -> None:
    if not patterns:
        return
    for path in tex_files:
        if not path.exists():
            continue
        rel = _rel_label(root, path)
        for lineno, raw_line in enumerate(
            path.read_text(encoding="utf-8", errors="ignore").splitlines(),
            1,
        ):
            code = COMMENT_STRIP_RE.sub("", raw_line)
            for pat in patterns:
                m = pat.search(code)
                if m:
                    findings.append(
                        Finding(
                            "ERROR",
                            "banned_term",
                            f"{rel}:{lineno}",
                            f"Matched banned pattern {m.group(0)!r}",
                        )
                    )


def _extract_prose_sentences(text: str) -> list[str]:
    cleaned_body = FLOAT_ENV_RE.sub("", text)
    sents: list[str] = []
    for raw_line in cleaned_body.splitlines():
        line = COMMENT_STRIP_RE.sub("", raw_line).strip()
        if not line:
            continue
        if line.startswith((
            "\\section",
            "\\subsection",
            "\\subsubsection",
            "\\label",
            "\\begin",
            "\\end",
            "\\paragraph",
        )):
            continue
        line = re.sub(r"^\\item\s*(?:\[[^\]]*\])?\s*", "", line)
        clean = re.sub(r"\\cite[a-zA-Z]*\*?(?:\[[^\]]*\])*\{[^}]*\}", "", line)
        clean = re.sub(r"\\[a-zA-Z]+\*?\{([^}]*)\}", r"\1", clean)
        clean = re.sub(r"\\[a-zA-Z]+", "", clean)
        clean = re.sub(r"[{}\\~]", " ", clean)
        clean = re.sub(r"\s+", " ", clean).strip()
        if clean:
            sents.append(clean)
    return sents


def _check_opening_style(
    root: Path,
    opening_files: list[Path],
    findings: list[Finding],
) -> None:
    for path in opening_files:
        if not path.exists():
            continue
        rel = _rel_label(root, path)
        raw = path.read_text(encoding="utf-8", errors="ignore")
        body = FLOAT_ENV_RE.sub("", raw)
        no_comments = "\n".join(
            COMMENT_STRIP_RE.sub("", line) for line in body.splitlines()
        )
        if re.search(r"(?<!\\)\$", no_comments):
            findings.append(
                Finding(
                    "WARN",
                    "inline_math_opening",
                    rel,
                    "Inline math '$' found in Abstract/Introduction",
                )
            )
        sents = _extract_prose_sentences(raw)
        if len(sents) < 4:
            continue
        words = [w for s in sents for w in s.split()]
        if not words:
            continue
        mean_w = len(words) / len(sents)
        if mean_w > 26.0:
            findings.append(
                Finding(
                    "WARN",
                    "long_sentence_bloat",
                    rel,
                    f"Mean sentence length {mean_w:.1f} words > 26.0 "
                    "(split complex sentences)",
                )
            )
        long_sents = [len(s.split()) for s in sents if len(s.split()) > 38]
        if long_sents:
            findings.append(
                Finding(
                    "WARN",
                    "long_sentence_bloat",
                    rel,
                    f"Found {len(long_sents)} sentence(s) > 38 words "
                    f"(max {max(long_sents)})",
                )
            )
        plain_prose = _strip_non_prose(body)
        if CONTRACTION_RE.search(plain_prose):
            m = CONTRACTION_RE.search(plain_prose)
            findings.append(
                Finding(
                    "WARN",
                    "contraction_in_prose",
                    rel,
                    f"Contraction '{m.group(0)}' in academic prose (ZLab L.8)",
                )
            )
        if AI_CLICHE_RE.search(plain_prose):
            m = AI_CLICHE_RE.search(plain_prose)
            findings.append(
                Finding(
                    "WARN",
                    "ai_cliche_word",
                    rel,
                    f"AI-cliche or hype word '{m.group(0)}' (ZLab L.2/L.6)",
                )
            )
        part_ratio = sum(
            bool(PARTICIPIAL_TAIL_RE.search(s)) for s in sents
        ) / len(sents)
        if part_ratio >= 0.15:
            findings.append(
                Finding(
                    "WARN",
                    "participial_tail_ratio",
                    rel,
                    f"Participial tail ratio {part_ratio:.2f} >= 0.15",
                )
            )
        conn_rate = (
            100.0
            * sum(len(CONNECTOR_RE.findall(s)) for s in sents)
            / len(words)
        )
        if conn_rate > 1.55:
            findings.append(
                Finding(
                    "WARN",
                    "connector_density",
                    rel,
                    f"Logical connector rate {conn_rate:.2f}/100w > 1.55",
                )
            )


def lint_manuscript(
    root: Path,
    *,
    main_tex: Path,
    log_paths: list[Path],
    main_aux: Path | None,
    standalone_paths: list[Path],
    pdf_path: Path | None,
    exact_pages: int | None,
    max_pages: int | None,
    allow_overfull_pt: float,
    opening_files: list[Path],
    experiment_files: list[Path],
    banned_patterns: list[re.Pattern[str]],
) -> list[Finding]:
    findings: list[Finding] = []

    for lp in log_paths:
        if lp.exists():
            _check_log_file(root, lp, allow_overfull_pt, findings)

    if main_aux is not None:
        _check_external_labels(root, main_aux, standalone_paths, findings)

    if pdf_path is not None:
        _check_page_budget(root, pdf_path, exact_pages, max_pages, findings)

    sections_dir = root / "sections"
    section_tex = sorted(sections_dir.glob("*.tex")) if sections_dir.is_dir() else []

    tamper_targets: list[Path] = []
    seen: set[Path] = set()
    for candidate in [
        main_tex,
        root / "macros.tex",
        *section_tex,
        *opening_files,
        *experiment_files,
        *standalone_paths,
    ]:
        res = candidate.resolve()
        if candidate.exists() and res not in seen:
            seen.add(res)
            tamper_targets.append(candidate)

    prose_targets: list[Path] = []
    seen_prose: set[Path] = set()
    for candidate in [*section_tex, *opening_files, *experiment_files]:
        res = candidate.resolve()
        if candidate.exists() and res not in seen_prose:
            seen_prose.add(res)
            prose_targets.append(candidate)

    _check_template_tamper(root, tamper_targets, findings)
    _check_prose_dashes(root, prose_targets, findings)
    _check_table_openers(root, experiment_files, findings)
    _check_banned_patterns(root, prose_targets, banned_patterns, findings)
    _check_opening_style(root, opening_files, findings)

    return findings


def _load_config(config_path: Path | None) -> dict[str, Any]:
    if config_path is None:
        return {}
    return tomllib.loads(config_path.read_text(encoding="utf-8"))


def _run_selftest() -> int:
    with tempfile.TemporaryDirectory(prefix="lint-manuscript-test-") as tmp:
        base = Path(tmp)

        # 1. Clean fixture: 0 ERROR, 0 WARN.
        clean = base / "clean"
        (clean / "sections").mkdir(parents=True)
        (clean / "build").mkdir(parents=True)
        (clean / "main.tex").write_text(
            "\\documentclass{article}\n"
            "\\usepackage{microtype}\n"
            "\\begin{document}\n"
            "\\input{sections/abstract}\n"
            "\\input{sections/experiments}\n"
            "\\end{document}\n",
            encoding="utf-8",
        )
        (clean / "sections" / "abstract.tex").write_text(
            "Robots must adapt pretrained policies to faster speeds and new "
            "obstacles.\n"
            "Every new action must still obey physical contact limits.\n"
            "Existing imitation priors entangle physics with demonstrator "
            "preferences.\n"
            "We separate local action geometry from preferences so online "
            "updates stay feasible across four control domains.\n",
            encoding="utf-8",
        )
        (clean / "sections" / "experiments.tex").write_text(
            "Geometric separation outperforms all non-oracle baselines across "
            "all four control benchmarks (Table~\\ref{tab:main}).\n"
            "Numeric speed ratios span 1--3 across every test suite.\n",
            encoding="utf-8",
        )
        (clean / "build" / "main.log").write_text(
            "Output written on main.pdf (6 pages).\n",
            encoding="utf-8",
        )
        (clean / "build" / "main.aux").write_text(
            "\\newlabel{thm:main}{{1}{3}}\n",
            encoding="utf-8",
        )
        (clean / "appendix_materials.tex").write_text(
            "\\makeatletter\n"
            "\\def\\@currentlabel{1}\\label{thm:main}\n"
            "\\makeatother\n",
            encoding="utf-8",
        )
        clean_findings = lint_manuscript(
            clean,
            main_tex=clean / "main.tex",
            log_paths=[clean / "build" / "main.log"],
            main_aux=clean / "build" / "main.aux",
            standalone_paths=[clean / "appendix_materials.tex"],
            pdf_path=None,
            exact_pages=None,
            max_pages=None,
            allow_overfull_pt=0.0,
            opening_files=[clean / "sections" / "abstract.tex"],
            experiment_files=[clean / "sections" / "experiments.tex"],
            banned_patterns=[],
        )
        assert clean_findings == [], f"Unexpected clean findings: {clean_findings}"

        # 2. Hard ERROR fixture: catches every tier-1 rule.
        bad = base / "bad"
        (bad / "sections").mkdir(parents=True)
        (bad / "build").mkdir(parents=True)
        (bad / "main.tex").write_text(
            "\\documentclass{article}\n"
            "\\vspace{-2mm}\n"
            "\\setlength{\\textfloatsep}{4pt}\n"
            "\\begin{document}\\end{document}\n",
            encoding="utf-8",
        )
        (bad / "sections" / "experiments.tex").write_text(
            "Table~\\ref{tab:1} compares our method against baselines.\n"
            "This clause uses an em-dash---which is forbidden.\n"
            "Internal code token forbidden_jargon appears here.\n",
            encoding="utf-8",
        )
        (bad / "build" / "main.log").write_text(
            "! Undefined control sequence.\n"
            "LaTeX Warning: Reference `sec:missing' on page 1 undefined.\n"
            "Overfull \\hbox (6.38pt too wide) in paragraph at lines 10--12\n",
            encoding="utf-8",
        )
        (bad / "build" / "main.aux").write_text(
            "\\newlabel{thm:main}{{2}{3}}\n",
            encoding="utf-8",
        )
        (bad / "appendix_materials.tex").write_text(
            "\\def\\@currentlabel{1}\\label{thm:main}\n"
            "\\def\\@currentlabel{3}\\label{thm:stale}\n",
            encoding="utf-8",
        )
        bad_findings = lint_manuscript(
            bad,
            main_tex=bad / "main.tex",
            log_paths=[bad / "build" / "main.log"],
            main_aux=bad / "build" / "main.aux",
            standalone_paths=[bad / "appendix_materials.tex"],
            pdf_path=None,
            exact_pages=None,
            max_pages=None,
            allow_overfull_pt=0.0,
            opening_files=[],
            experiment_files=[bad / "sections" / "experiments.tex"],
            banned_patterns=[re.compile(r"\bforbidden_jargon\b", re.IGNORECASE)],
        )
        bad_rules = {f.rule for f in bad_findings if f.severity == "ERROR"}
        expected_err = {
            "latex_error",
            "undefined_ref",
            "overfull_hbox",
            "external_label_mismatch",
            "template_tamper",
            "prose_dash",
            "table_opener",
            "banned_term",
        }
        missing = expected_err - bad_rules
        assert not missing, f"Missing ERROR rules: {missing} (got {bad_rules})"

        # 3. Tier-2 WARN fixture: exit 0 by default, exit 1 with --strict-style.
        warn_dir = base / "warn"
        (warn_dir / "sections").mkdir(parents=True)
        (warn_dir / "main.tex").write_text(
            "\\documentclass{article}\n\\begin{document}\\end{document}\n",
            encoding="utf-8",
        )
        (warn_dir / "sections" / "abstract.tex").write_text(
            "We delve into $O(n)$ bounds because we don't want drift.\n"
            "This intentionally sprawling sentence keeps stacking extra "
            "subordinate clauses, defensive caveats, redundant qualifiers, and "
            "unnecessary jargon well past forty words so that the simplicity "
            "gate reliably flags bloated academic prose that forces every "
            "reader to work far harder than necessary to understand one simple "
            "scientific idea.\n"
            "However, this adds a clause, making it trail.\n"
            "Moreover, this adds another, enabling extra drift.\n",
            encoding="utf-8",
        )
        res_default = subprocess.run(
            [sys.executable, str(Path(__file__).resolve()), "--root", str(warn_dir), "--json"],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res_default.returncode == 0, f"Expected exit 0: {res_default.stdout}"
        payload = json.loads(res_default.stdout)
        warn_rules = {f["rule"] for f in payload["findings"] if f["severity"] == "WARN"}
        assert {
            "inline_math_opening",
            "long_sentence_bloat",
            "contraction_in_prose",
            "ai_cliche_word",
            "participial_tail_ratio",
            "connector_density",
        }.issubset(warn_rules), f"Missing WARN rules: {warn_rules}"

        res_strict = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).resolve()),
                "--root",
                str(warn_dir),
                "--strict-style",
                "--json",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        assert res_strict.returncode == 1, f"Expected exit 1 under --strict-style: {res_strict.stdout}"

    print("PASS: lint-manuscript.py selftest passed.")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Run deterministic LaTeX log, template, and style lint gates."
    )
    parser.add_argument("--root", type=Path, default=Path("."))
    parser.add_argument("--config", type=Path, default=None)
    parser.add_argument("--main-tex", type=str, default="main.tex")
    parser.add_argument("--log", type=str, default=None)
    parser.add_argument("--aux-log", action="append", default=[])
    parser.add_argument("--main-aux", type=str, default=None)
    parser.add_argument("--standalone-tex", action="append", default=[])
    parser.add_argument("--pdf", type=str, default=None)
    parser.add_argument("--exact-pages", type=int, default=None)
    parser.add_argument("--max-pages", type=int, default=None)
    parser.add_argument("--allow-overfull-pt", type=float, default=None)
    parser.add_argument("--opening-tex", action="append", default=[])
    parser.add_argument("--experiments-tex", action="append", default=[])
    parser.add_argument("--banned-regex", action="append", default=[])
    parser.add_argument(
        "--strict-style",
        action="store_true",
        help="Promote WARN prose style findings to non-zero exit status.",
    )
    parser.add_argument("--json", action="store_true", dest="as_json")
    parser.add_argument("--selftest", action="store_true")
    args = parser.parse_args()

    if args.selftest:
        return _run_selftest()

    root = args.root.resolve()
    cfg_path = _resolve_path(root, args.config) if args.config else None
    cfg = _load_config(cfg_path)

    main_tex = _resolve_path(root, args.main_tex)
    log_raws = [args.log] if args.log else []
    if not log_raws and (root / "build" / "main.log").exists():
        log_raws.append("build/main.log")
    log_raws.extend(cfg.get("aux_logs", []))
    log_raws.extend(args.aux_log)
    log_paths = [_resolve_path(root, p) for p in log_raws]

    main_aux_raw = args.main_aux or (
        "build/main.aux" if (root / "build" / "main.aux").exists() else None
    )
    main_aux = _resolve_path(root, main_aux_raw) if main_aux_raw else None

    standalone_raws = list(cfg.get("standalone_tex", [])) + list(args.standalone_tex)
    if not standalone_raws and (root / "appendix_materials.tex").exists():
        standalone_raws.append("appendix_materials.tex")
    standalone_paths = [_resolve_path(root, p) for p in standalone_raws]

    exact_pages = (
        args.exact_pages if args.exact_pages is not None else cfg.get("exact_pages")
    )
    max_pages = (
        args.max_pages if args.max_pages is not None else cfg.get("max_pages")
    )
    pdf_raw = args.pdf or (
        "build/main.pdf" if (exact_pages is not None or max_pages is not None) else None
    )
    pdf_path = _resolve_path(root, pdf_raw) if pdf_raw else None

    allow_overfull = (
        args.allow_overfull_pt
        if args.allow_overfull_pt is not None
        else float(cfg.get("allow_overfull_pt", 0.0))
    )

    opening_raws = list(cfg.get("opening_tex", [])) + list(args.opening_tex)
    if not opening_raws:
        for default_name in ("sections/abstract.tex", "sections/introduction.tex"):
            if (root / default_name).exists():
                opening_raws.append(default_name)
    opening_files = [_resolve_path(root, p) for p in opening_raws]

    exp_raws = list(cfg.get("experiments_tex", [])) + list(args.experiments_tex)
    if not exp_raws and (root / "sections" / "experiments.tex").exists():
        exp_raws.append("sections/experiments.tex")
    experiment_files = [_resolve_path(root, p) for p in exp_raws]

    banned_patterns: list[re.Pattern[str]] = []
    for term in cfg.get("banned_terms", []):
        banned_patterns.append(
            re.compile(rf"\b{re.escape(str(term))}\b", re.IGNORECASE)
        )
    for pat in list(cfg.get("banned_regex", [])) + list(args.banned_regex):
        banned_patterns.append(re.compile(str(pat), re.IGNORECASE))

    strict_style = bool(args.strict_style or cfg.get("strict_style", False))

    findings = lint_manuscript(
        root,
        main_tex=main_tex,
        log_paths=log_paths,
        main_aux=main_aux,
        standalone_paths=standalone_paths,
        pdf_path=pdf_path,
        exact_pages=exact_pages,
        max_pages=max_pages,
        allow_overfull_pt=allow_overfull,
        opening_files=opening_files,
        experiment_files=experiment_files,
        banned_patterns=banned_patterns,
    )
    errors = [f for f in findings if f.severity == "ERROR"]
    warnings = [f for f in findings if f.severity == "WARN"]
    ok = len(errors) == 0 and (not strict_style or len(warnings) == 0)

    if args.as_json:
        print(
            json.dumps(
                {
                    "ok": ok,
                    "errors": len(errors),
                    "warnings": len(warnings),
                    "findings": [asdict(f) for f in findings],
                },
                indent=2,
            )
        )
    else:
        for f in findings:
            print(f"[{f.severity}] {f.rule} {f.path}: {f.message}")
        status = "PASS" if ok else "FAIL"
        print(
            f"{status}: lint-manuscript found {len(errors)} error(s), "
            f"{len(warnings)} warning(s)."
        )
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
