#!/usr/bin/env python3
"""Deterministic Overleaf stealth and branch hygiene auditor.

Audits either a working directory (--root) or a Git tree (--git-ref) to ensure
an Overleaf-synced branch (main or publish/<topic>) contains no dotfiles,
internal agent/doc clutter, Git LFS pointers, --shell-escape packages, parent
directory traversals, leaked provenance markers, or oversized files.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tempfile
from dataclasses import asdict, dataclass
from pathlib import Path

LFS_PREFIX = b"version https://git-lfs.github.com/spec/v1"
INTERNAL_FILENAMES = frozenset({"AGENTS.md", "CLAUDE.md", "GEMINI.md"})
INTERNAL_TOP_DIRS = frozenset({"docs", "slides", "reviews", "build"})
BUILD_ARTIFACT_EXTS = frozenset({
    ".aux",
    ".bbl",
    ".blg",
    ".fdb_latexmk",
    ".fls",
    ".log",
    ".out",
    ".nav",
    ".snm",
    ".toc",
    ".bcf",
    ".run.xml",
    ".js",
})
TEXT_SCAN_EXTS = frozenset({".tex", ".bib", ".sty", ".cls"})
DEFAULT_UPPERCASE_EXTS = frozenset({".bib", ".cls", ".sty", ".bst"})

COMMENT_STRIP_RE = re.compile(r"(?<!\\)%.*$")
PATH_CMD_RE = re.compile(
    r"\\(?:input|include|includegraphics|bibliography|addbibresource)"
    r"(?![A-Za-z])\s*(?:\[[^\]]*\])?\s*\{([^}]*)\}"
)
USEPKG_RE = re.compile(
    r"\\usepackage(?![A-Za-z])\s*(?:\[[^\]]*\])?\s*\{([^}]*)\}"
)
TIKZLIB_RE = re.compile(r"\\usetikzlibrary(?![A-Za-z])\s*\{([^}]*)\}")
STEALTH_LEAK_RE = re.compile(
    r"TODO\s*\(\s*agent\s*\)|FIXME\s*\(\s*agent\s*\)"
    r"|Auto-generated\s+from\s+\.\./"
    r"|\b(?:git_sha|git_dirty|ep_seed)\b"
    r"|summary\.json",
    re.IGNORECASE,
)


@dataclass
class Finding:
    severity: str
    rule: str
    path: str
    message: str


def _iter_fs_entries(root: Path) -> list[tuple[str, int, Path]]:
    entries: list[tuple[str, int, Path]] = []
    for path in sorted(root.rglob("*")):
        rel_parts = path.relative_to(root).parts
        if ".git" in rel_parts:
            continue
        if path.is_file() or path.is_symlink():
            rel = path.relative_to(root).as_posix()
            try:
                size = path.stat().st_size
            except OSError:
                size = 0
            entries.append((rel, size, path))
    return entries


def _iter_git_entries(
    repo: Path,
    git_ref: str,
) -> list[tuple[str, int, str]]:
    raw = subprocess.check_output(
        ["git", "-C", str(repo), "ls-tree", "-r", "-l", "-z", git_ref],
    )
    entries: list[tuple[str, int, str]] = []
    for record in raw.split(b"\x00"):
        if not record:
            continue
        meta, path_bytes = record.split(b"\t", 1)
        fields = meta.decode("utf-8").split()
        obj_type = fields[1]
        if obj_type != "blob":
            continue
        oid = fields[2]
        size = int(fields[3]) if fields[3] != "-" else 0
        rel = path_bytes.decode("utf-8", errors="surrogateescape")
        entries.append((rel, size, oid))
    return entries


def _read_git_blob(repo: Path, oid: str) -> bytes:
    return subprocess.check_output(
        ["git", "-C", str(repo), "cat-file", "blob", oid],
    )


def _check_text_content(
    rel: str,
    text: str,
    findings: list[Finding],
) -> None:
    is_tex_like = Path(rel).suffix.lower() in {".tex", ".sty", ".cls"}
    for lineno, raw_line in enumerate(text.splitlines(), 1):
        leak = STEALTH_LEAK_RE.search(raw_line)
        if leak:
            findings.append(
                Finding(
                    "ERROR",
                    "stealth_leak",
                    f"{rel}:{lineno}",
                    f"Internal marker {leak.group(0)!r} found",
                )
            )
        if not is_tex_like:
            continue
        code_line = COMMENT_STRIP_RE.sub("", raw_line)
        for m in PATH_CMD_RE.finditer(code_line):
            arg = m.group(1).strip()
            if arg == ".." or "../" in arg or "..\\" in arg:
                findings.append(
                    Finding(
                        "ERROR",
                        "parent_path",
                        f"{rel}:{lineno}",
                        f"Parent-directory traversal {arg!r} is forbidden",
                    )
                )
        for m in USEPKG_RE.finditer(code_line):
            pkgs = [p.strip() for p in m.group(1).split(",")]
            for pkg in pkgs:
                if pkg in {"minted", "svg"}:
                    findings.append(
                        Finding(
                            "ERROR",
                            "shell_escape_pkg",
                            f"{rel}:{lineno}",
                            f"Package {pkg!r} requires --shell-escape",
                        )
                    )
        for m in TIKZLIB_RE.finditer(code_line):
            libs = [lib.strip() for lib in m.group(1).split(",")]
            if "external" in libs:
                findings.append(
                    Finding(
                        "ERROR",
                        "shell_escape_pkg",
                        f"{rel}:{lineno}",
                        "TikZ library 'external' requires --shell-escape",
                    )
                )


def audit_tree(
    root: Path,
    *,
    git_ref: str | None = None,
    allow_readme: bool = False,
    allow_uppercase_exts: frozenset[str] = DEFAULT_UPPERCASE_EXTS,
    warn_mb: float = 2.0,
    max_mb: float = 45.0,
) -> list[Finding]:
    findings: list[Finding] = []
    warn_bytes = int(warn_mb * 1024 * 1024)
    max_bytes = int(max_mb * 1024 * 1024)

    if git_ref:
        raw_entries = [
            (rel, size, oid, None)
            for rel, size, oid in _iter_git_entries(root, git_ref)
        ]
    else:
        raw_entries = [
            (rel, size, None, fs_path)
            for rel, size, fs_path in _iter_fs_entries(root)
        ]

    for rel, size, oid, fs_path in raw_entries:
        parts = rel.split("/")
        basename = parts[-1]
        lower_rel = rel.lower()
        suffix = Path(rel).suffix.lower()

        if any(part.startswith(".") for part in parts):
            findings.append(
                Finding(
                    "ERROR",
                    "dotfile",
                    rel,
                    "Dotfiles must stay off Overleaf branches",
                )
            )

        is_internal_name = basename in INTERNAL_FILENAMES or (
            basename == "README.md" and not allow_readme
        )
        is_internal_dir = len(parts) > 1 and parts[0] in INTERNAL_TOP_DIRS
        is_build_ext = (
            suffix in BUILD_ARTIFACT_EXTS
            or lower_rel.endswith(".synctex.gz")
            or lower_rel.endswith(".run.xml")
        )
        is_root_pdf = len(parts) == 1 and suffix == ".pdf"

        if is_internal_name or is_internal_dir or is_build_ext or is_root_pdf:
            findings.append(
                Finding(
                    "ERROR",
                    "internal_path",
                    rel,
                    "Internal documentation or build output on Overleaf branch",
                )
            )

        has_non_ascii = any(ord(ch) >= 128 for ch in rel)
        has_whitespace = any(ch.isspace() for ch in rel)
        has_upper = any("A" <= ch <= "Z" for ch in rel)
        skip_upper = (
            suffix in allow_uppercase_exts
            or basename in INTERNAL_FILENAMES
            or basename == "README.md"
        )
        if has_non_ascii or has_whitespace or (has_upper and not skip_upper):
            findings.append(
                Finding(
                    "ERROR",
                    "bad_filename",
                    rel,
                    "Use lowercase ASCII filenames without spaces",
                )
            )

        if size > max_bytes:
            findings.append(
                Finding(
                    "ERROR",
                    "oversized_file_error",
                    rel,
                    f"File size {size / (1024 * 1024):.2f} MB exceeds "
                    f"{max_mb:.1f} MB limit",
                )
            )
        elif size > warn_bytes:
            findings.append(
                Finding(
                    "WARN",
                    "oversized_file_warn",
                    rel,
                    f"File size {size / (1024 * 1024):.2f} MB exceeds "
                    f"{warn_mb:.1f} MB warning threshold",
                )
            )

        # Read prefix for LFS check and full content for TeX/BibTeX scan.
        data: bytes | None = None
        if oid is not None:
            if size <= max_bytes or suffix in TEXT_SCAN_EXTS:
                data = _read_git_blob(root, oid)
        elif fs_path is not None and fs_path.is_file():
            try:
                if suffix in TEXT_SCAN_EXTS:
                    data = fs_path.read_bytes()
                else:
                    with fs_path.open("rb") as fh:
                        data = fh.read(128)
            except OSError:
                data = None

        if data is not None:
            if data.startswith(LFS_PREFIX):
                findings.append(
                    Finding(
                        "ERROR",
                        "git_lfs_pointer",
                        rel,
                        "Git LFS pointers break Overleaf compilation",
                    )
                )
            elif suffix in TEXT_SCAN_EXTS:
                text = data.decode("utf-8", errors="replace")
                _check_text_content(rel, text, findings)

    return findings


def _run_selftest() -> int:
    with tempfile.TemporaryDirectory(prefix="audit-overleaf-test-") as tmp:
        base = Path(tmp)

        # 1. Clean Overleaf-ready directory passes with zero findings.
        clean = base / "clean"
        (clean / "sections").mkdir(parents=True)
        (clean / "figures").mkdir(parents=True)
        (clean / "main.tex").write_text(
            "\\documentclass{article}\n"
            "\\usepackage{graphicx}\n"
            "\\begin{document}\n"
            "\\input{sections/intro}\n"
            "\\includegraphics{figures/fig1.pdf}\n"
            "\\bibliography{Refs}\n"
            "\\end{document}\n",
            encoding="utf-8",
        )
        (clean / "sections" / "intro.tex").write_text(
            "We study safe control on curved manifolds.\n",
            encoding="utf-8",
        )
        (clean / "figures" / "fig1.pdf").write_bytes(b"%PDF-1.4\n")
        (clean / "Refs.bib").write_text(
            "@article{demo2026, title={Demo}}\n",
            encoding="utf-8",
        )
        clean_findings = audit_tree(clean)
        assert clean_findings == [], f"Unexpected clean findings: {clean_findings}"

        # 2. Dirty directory triggers every hard rule cleanly.
        dirty = base / "dirty"
        (dirty / "docs").mkdir(parents=True)
        (dirty / "figures").mkdir(parents=True)
        (dirty / "sections").mkdir(parents=True)
        (dirty / ".gitignore").write_text("build/\n", encoding="utf-8")
        (dirty / "AGENTS.md").write_text("# internal\n", encoding="utf-8")
        (dirty / "main.bbl").write_text("\\begin{thebibliography}\n", encoding="utf-8")
        (dirty / "main.pdf").write_bytes(b"%PDF-1.4\n")
        (dirty / "docs" / "notes.md").write_text("notes\n", encoding="utf-8")
        (dirty / "figures" / "Bad Name.png").write_bytes(b"\x89PNG\r\n")
        (dirty / "figures" / "lfs_plot.pdf").write_text(
            "version https://git-lfs.github.com/spec/v1\n"
            "oid sha256:0000\n"
            "size 1234\n",
            encoding="utf-8",
        )
        (dirty / "sections" / "bad.tex").write_text(
            "% Auto-generated from ../code/export.py\n"
            "% TODO(agent): remove before merge\n"
            "\\usepackage{minted}\n"
            "\\usetikzlibrary{external}\n"
            "\\includegraphics{../code/out.pdf}\n"
            "Provenance: git_sha = deadbeef.\n",
            encoding="utf-8",
        )
        dirty_rules = {f.rule for f in audit_tree(dirty)}
        expected = {
            "dotfile",
            "internal_path",
            "bad_filename",
            "git_lfs_pointer",
            "parent_path",
            "shell_escape_pkg",
            "stealth_leak",
        }
        missing = expected - dirty_rules
        assert not missing, f"Missing expected rules: {missing} (got {dirty_rules})"

        # 3. Size thresholds emit WARN and ERROR accurately.
        sized = base / "sized"
        (sized / "figures").mkdir(parents=True)
        (sized / "figures" / "mid.bin").write_bytes(b"x" * 2048)
        (sized / "figures" / "big.bin").write_bytes(b"x" * 16384)
        size_findings = audit_tree(sized, warn_mb=0.001, max_mb=0.01)
        size_rules = {f.rule for f in size_findings}
        assert size_rules == {"oversized_file_warn", "oversized_file_error"}, (
            f"Unexpected size rules: {size_rules}"
        )

        # 4. --git-ref mode audits a committed branch tree directly.
        repo = base / "gitrepo"
        repo.mkdir()
        subprocess.run(
            ["git", "-C", str(repo), "init", "-q"],
            check=True,
        )
        subprocess.run(
            ["git", "-C", str(repo), "config", "user.email", "test@example.invalid"],
            check=True,
        )
        subprocess.run(
            ["git", "-C", str(repo), "config", "user.name", "Test User"],
            check=True,
        )
        (repo / "main.tex").write_text("\\documentclass{article}\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(repo), "add", "main.tex"], check=True)
        subprocess.run(
            ["git", "-C", str(repo), "commit", "-q", "-m", "clean init"],
            check=True,
        )
        assert audit_tree(repo, git_ref="HEAD") == []

        (repo / ".latexmkrc").write_text("$pdf_mode = 1;\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(repo), "add", ".latexmkrc"], check=True)
        subprocess.run(
            ["git", "-C", str(repo), "commit", "-q", "-m", "add dotfile"],
            check=True,
        )
        git_rules = {f.rule for f in audit_tree(repo, git_ref="HEAD")}
        assert "dotfile" in git_rules, f"Expected dotfile via --git-ref: {git_rules}"

    print("PASS: audit-overleaf.py selftest passed.")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Audit an Overleaf branch or directory for stealth and build hygiene."
    )
    parser.add_argument("--root", type=Path, default=Path("."))
    parser.add_argument(
        "--git-ref",
        type=str,
        default=None,
        help="Audit a Git branch/tag/commit tree instead of the working directory.",
    )
    parser.add_argument(
        "--allow-readme",
        action="store_true",
        help="Allow README.md on the audited branch.",
    )
    parser.add_argument(
        "--allow-uppercase-ext",
        type=str,
        default=",".join(sorted(DEFAULT_UPPERCASE_EXTS)),
        help="Comma-separated extensions exempt from lowercase filename checks.",
    )
    parser.add_argument("--warn-mb", type=float, default=2.0)
    parser.add_argument("--max-mb", type=float, default=45.0)
    parser.add_argument(
        "--strict",
        action="store_true",
        help="Exit non-zero on WARN findings as well as ERROR findings.",
    )
    parser.add_argument("--json", action="store_true", dest="as_json")
    parser.add_argument("--selftest", action="store_true")
    args = parser.parse_args()

    if args.selftest:
        return _run_selftest()

    allow_exts = frozenset(
        ext.strip().lower()
        for ext in args.allow_uppercase_ext.split(",")
        if ext.strip()
    )
    findings = audit_tree(
        args.root.resolve(),
        git_ref=args.git_ref,
        allow_readme=args.allow_readme,
        allow_uppercase_exts=allow_exts,
        warn_mb=args.warn_mb,
        max_mb=args.max_mb,
    )
    errors = [f for f in findings if f.severity == "ERROR"]
    warnings = [f for f in findings if f.severity == "WARN"]
    ok = len(errors) == 0 and (not args.strict or len(warnings) == 0)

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
            f"{status}: audit-overleaf found {len(errors)} error(s), "
            f"{len(warnings)} warning(s)."
        )
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
