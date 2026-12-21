"""Extract shell functions and `if ... fi` blocks by structure rather than neighbor comments."""

from __future__ import annotations

import re

_IF_OPEN_RE = re.compile(r"(?:^|[;&|]\s*)if\s+")
_FI_CLOSE_RE = re.compile(r"(?:^|[;\s])fi(?:\s*(?:[;|&]|#.*|$))")


def _strip_shell_comment(line: str) -> str:
    """Drop an unquoted `# ...` comment tail from one shell line."""
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if ch == "\\" and not in_single:
            escaped = True
            continue
        if ch == "'" and not in_double:
            in_single = not in_single
        elif ch == '"' and not in_single:
            in_double = not in_double
        elif ch == "#" and not in_single and not in_double:
            if idx == 0 or line[idx - 1].isspace() or line[idx - 1] in ";(":
                return line[:idx]
    return line


def extract_shell_function(text: str, name: str) -> str:
    """Return the full definition of `name() { ... }` matched by indentation and brace nesting."""
    header_re = re.compile(rf"^(?P<indent>[ \t]*)(?:function[ \t]+)?{re.escape(name)}[ \t]*\(\)[ \t]*\{{")
    lines = text.splitlines(keepends=True)
    for start, line in enumerate(lines):
        m = header_re.match(line)
        if not m:
            continue
        indent = m.group("indent")
        # Single-line function definition.
        stripped = _strip_shell_comment(line).rstrip()
        if stripped.endswith("}"):
            return line
        close_re = re.compile(rf"^{re.escape(indent)}\}}[ \t]*(?:#.*)?$")
        for end in range(start + 1, len(lines)):
            if close_re.match(lines[end].rstrip("\r\n")):
                return "".join(lines[start : end + 1])
        raise ValueError(f"unterminated shell function {name!r}")
    raise ValueError(f"shell function {name!r} not found")


def extract_shell_if_block(text: str, header: str) -> str:
    """Return the `if ... fi` block starting at a line whose stripped text matches `header`."""
    lines = text.splitlines(keepends=True)
    target = header.strip()
    for start, line in enumerate(lines):
        if line.strip() != target:
            continue
        depth = 0
        for end in range(start, len(lines)):
            code = _strip_shell_comment(lines[end]).strip()
            if not code:
                continue
            opens = len(_IF_OPEN_RE.findall(code))
            closes = len(_FI_CLOSE_RE.findall(code))
            depth += opens - closes
            if depth == 0:
                return "".join(lines[start : end + 1])
            if depth < 0:
                raise ValueError(f"unbalanced fi while scanning {header!r}")
        raise ValueError(f"unterminated if block {header!r}")
    raise ValueError(f"if block header {header!r} not found")


def selftest() -> None:
    sample = (
        "# comment mentioning if and fi\n"
        "outer() {\n"
        "    if true; then\n"
        "        if false; then echo ok; fi # inline comment with if\n"
        "    fi\n"
        "}\n"
        "if has demo; then\n"
        "    if has sub; then run_sub; fi\n"
        "    if [[ -n $X ]]; then\n"
        "        echo nested\n"
        "    fi\n"
        "fi\n"
        "# trailing section\n"
    )
    fn = extract_shell_function(sample, "outer")
    assert fn.startswith("outer() {\n") and fn.endswith("}\n"), fn
    blk = extract_shell_if_block(sample, "if has demo; then")
    assert blk.startswith("if has demo; then\n") and blk.endswith("fi\n"), blk
    assert "# trailing section" not in blk, blk
