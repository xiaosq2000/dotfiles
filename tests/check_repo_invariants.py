#!/usr/bin/env python3
"""Offline static and schema invariants for the dotfiles repository.

Enforces structural, naming, encryption, system/, .chezmoidata/, skill, and
documentation-link contracts so rules live in executable checks rather than prose.
"""

from __future__ import annotations

import ast
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

from policy_data import effective_policy

ROOT = Path(__file__).resolve().parents[1]

APP_SRC = ROOT / "app/src"

# Directories at repo root that are not chezmoi target source trees.
NON_CHEZMOI_TOP_DIRS = {
    ".git",
    ".github",
    ".ruff_cache",
    "app",
    "docs",
    "system",
    "tests",
}

# Chezmoi filename attribute order (from chezmoi's fileattr parser):
#   File: [create_|modify_|remove_|symlink_] [encrypted_] [private_] [readonly_] [empty_] [executable_] [dot_] <name>
#   Dir:  [remove_] [external_] [exact_] [private_] [readonly_] [dot_] <name>
FILE_KIND_PREFIXES = ("create_", "modify_", "remove_", "symlink_")
FILE_ATTR_ORDER = ("encrypted_", "private_", "readonly_", "empty_", "executable_", "dot_")
DIR_ATTR_ORDER = ("remove_", "external_", "exact_", "private_", "readonly_", "dot_")
ALL_CHEZMOI_PREFIXES = (
    "create_",
    "modify_",
    "remove_",
    "symlink_",
    "external_",
    "exact_",
    "encrypted_",
    "private_",
    "readonly_",
    "empty_",
    "executable_",
    "dot_",
)

FORBIDDEN_SYSTEM_RUNTIME_PATHS = {
    "/etc/udev/rules.d/61-dgpu-display-off.rules",
    "/var/lib/dotfiles/battery-full",
    "/var/lib/dotfiles/managed-system-files",
}

PORTABLE_SKILL_FRONTMATTER_KEYS = {
    "name",
    "description",
    "version",
    "disable-model-invocation",
}

REQUIRED_STARSHIP_KEYS = {
    "surface",
    "error",
    "warn",
    "accent",
    "lang",
    "vcs",
    "primary",
}

REQUIRED_FZF_KEYS = {
    "fg",
    "bg",
    "hl",
    "fgPlus",
    "bgPlus",
    "hlPlus",
    "border",
    "header",
    "gutter",
    "spinner",
    "info",
    "pointer",
    "marker",
    "prompt",
}

ERRORS: list[str] = []


def fail(msg: str) -> None:
    ERRORS.append(msg)


def tracked_files_with_modes() -> list[tuple[str, str]]:
    out = subprocess.check_output(
        ["git", "ls-files", "-s"],
        cwd=ROOT,
        text=True,
    )
    items: list[tuple[str, str]] = []
    for line in out.splitlines():
        if not line.strip():
            continue
        meta, path = line.split("\t", 1)
        if not (ROOT / path).exists():
            continue
        mode = meta.split()[0]
        items.append((mode, path))
    return items


FORBIDDEN_ROOT_SCRATCH_NAMES = {
    ".check-tmp",
    ".verification",
    ".tmp",
    ".pytest_cache",
    "tmp",
    "logs",
}

def check_no_nested_chezmoidata() -> None:
    """Nested worktrees, embedded .git dirs, and root scratch dirs pollute chezmoi/git."""
    for entry in sorted(ROOT.iterdir()):
        if entry.name in FORBIDDEN_ROOT_SCRATCH_NAMES or (entry.is_file() and entry.suffix == ".log"):
            fail(f"scratch or verification artifact left at repo root: {entry.name}")

    for dirpath, dirnames, _filenames in os.walk(ROOT):
        rel = Path(dirpath).relative_to(ROOT)
        if rel != Path(".") and ".git" in dirnames:
            fail(f"embedded/nested .git directory inside repo: {(rel / '.git').as_posix()}")
        # Do not descend into .git or Rust build artifacts.
        dirnames[:] = [d for d in dirnames if d not in {".git", "target", ".ruff_cache"}]
        if rel == Path("."):
            continue
        if ".chezmoidata" in dirnames:
            nested = (rel / ".chezmoidata").as_posix()
            fail(f"nested .chezmoidata directory inside source tree: {nested} (move worktrees beside repo or under /tmp)")


def _check_attr_sequence(component: str, *, is_dir: bool, full_path: str) -> None:
    rest = component
    seen: list[str] = []

    if not is_dir:
        for prefix in FILE_KIND_PREFIXES:
            if rest.startswith(prefix):
                seen.append(prefix)
                rest = rest[len(prefix):]
                break
        order = FILE_ATTR_ORDER
    else:
        order = DIR_ATTR_ORDER

    last_idx = -1
    while True:
        matched = None
        for prefix in ALL_CHEZMOI_PREFIXES:
            if rest.startswith(prefix):
                matched = prefix
                break
        if matched is None:
            break
        if matched in seen:
            fail(f"{full_path}: duplicate chezmoi prefix {matched!r} in {component!r}")
            return
        if matched not in order:
            fail(f"{full_path}: invalid chezmoi prefix order or kind {matched!r} after {seen} in {component!r}")
            return
        idx = order.index(matched)
        if idx <= last_idx:
            fail(
                f"{full_path}: out-of-order chezmoi prefixes in {component!r} "
                f"({matched!r} must precede {order[last_idx]!r})"
            )
            return
        last_idx = idx
        seen.append(matched)
        rest = rest[len(matched):]


def check_chezmoi_naming_and_scripts(tracked: list[tuple[str, str]]) -> None:
    checked_dirs: set[str] = set()

    for _mode, rel in tracked:
        parts = Path(rel).parts
        if not parts:
            continue
        top = parts[0]

        if top == ".chezmoiscripts":
            name = parts[-1]
            if not re.match(r"^run_onchange_(?:before|after)_[A-Za-z0-9._-]+$", name):
                fail(f"{rel}: .chezmoiscripts entry must use run_onchange_before_ or run_onchange_after_ prefix")
            continue

        if top in NON_CHEZMOI_TOP_DIRS or top.startswith("."):
            continue

        # Check directory components.
        for i in range(len(parts) - 1):
            d_rel = "/".join(parts[: i + 1])
            if d_rel in checked_dirs:
                continue
            checked_dirs.add(d_rel)
            _check_attr_sequence(parts[i], is_dir=True, full_path=d_rel)

        # Check file component.
        _check_attr_sequence(parts[-1], is_dir=False, full_path=rel)


def check_chezmoiscripts_surface() -> None:
    """Invariant 2: Plane 1 keeps at most 2 pure-static run_onchange_ scripts."""
    scripts_dir = ROOT / ".chezmoiscripts"
    if not scripts_dir.is_dir():
        fail(".chezmoiscripts directory missing")
        return
    scripts = sorted(p.name for p in scripts_dir.iterdir() if p.is_file() and not p.name.startswith("."))
    if len(scripts) > 2:
        fail(f".chezmoiscripts has {len(scripts)} scripts (max 2 allowed): {scripts}")
    for name in scripts:
        if not re.match(r"^run_onchange_(?:before|after)_[A-Za-z0-9._-]+$", name):
            fail(f".chezmoiscripts/{name}: must match ^run_onchange_(before|after)_ (no bare run_before_/run_after_)")
    for required in ("run_onchange_before_00-masked-dirs.sh.tmpl", "run_onchange_after_10-reconcile.sh.tmpl"):
        if required not in scripts:
            fail(f".chezmoiscripts/{required} missing")


def check_hermetic_chezmoi_templates(tracked: list[tuple[str, str]]) -> None:
    """Invariant 1: chezmoi templates must never probe $HOME runtime state (lookPath/output/stat)."""
    tmpl_comment_re = re.compile(r"\{\{-?\s*/\*.*?\*/\s*-?\}\}", re.DOTALL)
    tmpl_action_re = re.compile(r"\{\{.*?\}\}", re.DOTALL)
    age_ignore_allow = re.compile(
        r"^\{\{-?\s*if\s+not\s+\(stat\s+\(joinPath\s+\.chezmoi\.homeDir\s+\.secrets\.ageIdentity\)\)\s*-?\}\}$"
    )

    candidates: set[str] = set()
    for _mode, rel in tracked:
        if (
            rel.endswith(".tmpl")
            or rel in {".chezmoiignore", ".chezmoiexternal.toml"}
            or rel.startswith(".chezmoitemplates/")
        ):
            candidates.add(rel)
    scripts_dir = ROOT / ".chezmoiscripts"
    if scripts_dir.is_dir():
        for p in scripts_dir.iterdir():
            if p.is_file():
                candidates.add(p.relative_to(ROOT).as_posix())

    for rel in sorted(candidates):
        full = ROOT / rel
        if not full.is_file():
            continue
        text = tmpl_comment_re.sub("", full.read_text(encoding="utf-8", errors="replace"))
        for match in tmpl_action_re.finditer(text):
            action = match.group(0)
            if re.search(r"\blookPath\b", action):
                fail(f"{rel}: forbidden runtime lookPath probe in chezmoi template: {action.strip()}")
            if re.search(r"\boutput\b", action):
                fail(f"{rel}: forbidden runtime output probe in chezmoi template: {action.strip()}")
            if re.search(r"\b(?:stat|lstat|glob|include)\b", action) and any(
                tok in action for tok in (".chezmoi.homeDir", "XDG_", "$HOME")
            ):
                if rel == ".chezmoiignore" and age_ignore_allow.match(action.strip()):
                    continue
                fail(f"{rel}: forbidden $HOME/XDG filesystem probe in chezmoi template: {action.strip()}")


STATE_FILE_WRITERS: dict[str, tuple[str, ...]] = {
    "downloads.lock.json": ("dot_local/libexec/dotfiles/executable_dotfiles-fetch",),
    "reconcile-state.json": ("dot_local/libexec/dotfiles/reconcile/",),
    "zotero-deferred": ("dot_local/libexec/dotfiles/reconcile/",),
    "upgrade-pending.json": ("app/src/upgrade/state.rs",),
    "alma/enabled": ("app/src/alma.rs",),
}


RUST_TEST_ONLY_FILES = {
    "app/src/tui/render_tests.rs",
}

PERSONAL_NAME_RE = re.compile(
    r"\b(workstation|laptop|imrl|sicc|vps|university of macau|um-vpn|shuqixiao|huikong|capios)\b",
    re.IGNORECASE,
)

# Known legacy files under app/src/ and dot_local/libexec/dotfiles/ that still contain
# personal host, organization, or bundle names. Do not add new entries; remove entries
# as files are cleaned up or moved out during M1-M4.
LEGACY_PERSONAL_FILES = {
    "app/src/cli/hardware.rs",
    "app/src/host.rs",
    "app/src/network.rs",
    "app/src/tui/adapters.rs",
    "app/src/vpn.rs",
    "dot_local/libexec/dotfiles/executable_agent-jail",
    "dot_local/libexec/dotfiles/executable_agent-reconcile.py",
    "dot_local/libexec/dotfiles/executable_alma-server-sandbox",
    "dot_local/libexec/dotfiles/reconcile/common.py",
    "dot_local/libexec/dotfiles/reconcile/secrets.py",
    "dot_local/libexec/dotfiles/reconcile/system.py",
    "dot_local/libexec/dotfiles/reconcile/user_services.py",
}


def _scan_rust_item_end(text: str, start: int) -> int:
    """Return index just past the Rust `{ ... }` block or `;` item starting at/after `start`."""
    n = len(text)
    i = start
    depth = 0
    started = False
    while i < n:
        ch = text[i]
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            nl = text.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            cdepth = 1
            i += 2
            while i < n and cdepth > 0:
                if text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    cdepth += 1
                    i += 2
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    cdepth -= 1
                    i += 2
                else:
                    i += 1
            continue
        if ch in ("r", "b") and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            j = i + (2 if ch == "b" and i + 1 < n and text[i + 1] == "r" else 1 if ch == "r" else 0)
            if j > i:
                hashes = 0
                while j < n and text[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and text[j] == '"':
                    end_delim = '"' + "#" * hashes
                    end = text.find(end_delim, j + 1)
                    i = n if end == -1 else end + len(end_delim)
                    continue
        if ch == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                elif text[i] == '"':
                    i += 1
                    break
                else:
                    i += 1
            continue
        if ch == "'" and i + 1 < n:
            if text[i + 1] == "\\":
                end = text.find("'", i + 2)
                if end != -1 and end - i <= 10:
                    i = end + 1
                    continue
            elif i + 2 < n and text[i + 2] == "'":
                i += 3
                continue
        if ch == "{":
            depth += 1
            started = True
        elif ch == "}":
            depth -= 1
            if started and depth == 0:
                return i + 1
        elif ch == ";" and not started:
            return i + 1
        i += 1
    return n


def _strip_rust_test_blocks(text: str) -> str:
    """Blank every `#[cfg(test)]` item while preserving 1-based line numbers."""
    out: list[str] = []
    i = 0
    for m in re.finditer(r"#\[cfg\(test\)\]", text):
        if m.start() < i:
            continue
        out.append(text[i : m.start()])
        end = _scan_rust_item_end(text, m.end())
        out.append("\n" * text[m.start() : end].count("\n"))
        i = end
    out.append(text[i:])
    return "".join(out)


def _extract_rust_fn_body(text: str, fn_name: str) -> str | None:
    """Return the `{ ... }` body of Rust function `fn_name` without depending on neighboring items."""
    m = re.search(rf"\bfn\s+{re.escape(fn_name)}\b", text)
    if not m:
        return None
    end = _scan_rust_item_end(text, m.end())
    return text[m.start() : end]


def check_single_writer_state_files(tracked: list[tuple[str, str]]) -> None:
    """Invariant 3: Each runtime state file has a single authoritative writer module."""
    write_re = re.compile(
        r"\b(?:write_text|write_bytes|atomic_write_text|replace_file|save_state|fs::write|OpenOptions|"
        r"unlink|remove_file|os\.replace)\b|open\([^)]*['\"][wa]"
    )
    comment_re = re.compile(r"^\s*(?:#|//|--)")

    for _mode, rel in tracked:
        if (
            rel.startswith(("tests/", "docs/"))
            or rel.endswith((".md", ".age", ".toml", ".json"))
            or rel in RUST_TEST_ONLY_FILES
        ):
            continue
        full = ROOT / rel
        if not full.is_file():
            continue
        try:
            text = full.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        if rel.endswith(".rs"):
            text = _strip_rust_test_blocks(text)
        lines = text.splitlines()
        for fname, allowed_prefixes in STATE_FILE_WRITERS.items():
            if any(rel == pref or rel.startswith(pref) for pref in allowed_prefixes):
                continue
            for idx, line in enumerate(lines):
                if comment_re.match(line) or fname not in line:
                    continue
                window = "\n".join(lines[max(0, idx - 2) : min(len(lines), idx + 4)])
                if write_re.search(window):
                    fail(
                        f"{rel}:{idx + 1}: unauthorized write/delete of state file {fname!r} "
                        f"(single writer: {list(allowed_prefixes)})"
                    )


def check_sandbox_wrapper_isolation(
    tracked: list[tuple[str, str]],
    tools: dict,
    downloads: dict,
    mise_catalog: dict,
) -> None:
    """Invariant 4: Sandboxed wrappers in dot_local/bin/ must never expose raw bins in fetch/mise/pixi."""
    sandbox_cmds: set[str] = set()
    for _mode, rel in tracked:
        if not rel.startswith("dot_local/bin/executable_"):
            continue
        name = Path(rel).name.removeprefix("executable_")
        text = (ROOT / rel).read_text(encoding="utf-8", errors="replace")
        if any(tok in text for tok in ("-sandbox", "bwrap", "agent-jail")):
            sandbox_cmds.add(name)

    dl_catalog = downloads.get("downloads", {})
    dl_bins: set[str] = set()
    for dl_id, spec in dl_catalog.items():
        raw_bin = spec.get("bin") or []
        names = list(raw_bin.keys()) if isinstance(raw_bin, dict) else [Path(p).name for p in raw_bin]
        for bname in names:
            dl_bins.add(bname)
            if bname in sandbox_cmds:
                fail(
                    f"downloads.{dl_id}.bin exposes {bname!r} on PATH, bypassing sandbox wrapper dot_local/bin/executable_{bname}"
                )

    mise_bins: set[str] = set()
    for tool_id, spec in mise_catalog.items():
        bname = str(spec.get("bin") or tool_id)
        mise_bins.add(bname)
        if tool_id in sandbox_cmds or bname in sandbox_cmds:
            fail(f"mise.{tool_id} exposes sandbox-wrapped command {bname!r}")

    pkg_overrides = tools.get("packages") or {}
    for pkg_id, spec in pkg_overrides.items():
        exposed = [pkg_id, *(spec.get("exposed") or [])]
        for bname in exposed:
            if bname in sandbox_cmds:
                fail(f"tools.packages.{pkg_id} exposes sandbox-wrapped command {bname!r}")

    for bundle_name, bspec in (tools.get("bundles") or {}).items():
        for pkg_id in bspec.get("packages") or []:
            spec = pkg_overrides.get(pkg_id)
            exposed = (
                list(spec.get("exposed") or [])
                if isinstance(spec, dict) and "exposed" in spec
                else [pkg_id]
            )
            for bname in exposed:
                if bname in sandbox_cmds:
                    fail(
                        f"tools.bundles.{bundle_name}.packages.{pkg_id} exposes sandbox-wrapped command {bname!r}"
                    )

    overlap = sorted(dl_bins & mise_bins)
    if overlap:
        fail(f"command(s) declared in both downloads.toml and mise.toml (PATH shadow conflict): {overlap}")


FORBIDDEN_TRACKED_ALMA_PREFIXES = (
    ".local/share/dotfiles/alma",
    ".config/dotfiles/alma",
    ".local/state/dotfiles/alma",
)


def _normalize_chezmoi_component(comp: str, is_dir: bool) -> str:
    name = comp
    if not is_dir:
        while name.endswith((".tmpl", ".age")):
            for suffix in (".tmpl", ".age"):
                if name.endswith(suffix):
                    name = name[: -len(suffix)]
    prefixes = (
        ("remove_", "external_", "exact_", "private_", "readonly_", "literal_")
        if is_dir
        else (*ALL_CHEZMOI_PREFIXES, "literal_")
    )
    changed = True
    while changed:
        changed = False
        for pref in prefixes:
            if name.startswith(pref):
                if pref == "literal_":
                    return name[len(pref) :]
                if pref == "dot_":
                    return "." + name[len(pref) :]
                name = name[len(pref) :]
                changed = True
                break
    if name.startswith("dot_"):
        name = "." + name[len("dot_") :]
    return name


def chezmoi_source_rel_to_target(rel: str) -> str | None:
    parts = Path(rel).parts
    if not parts:
        return None
    if parts[0] in NON_CHEZMOI_TOP_DIRS or parts[0].startswith(".chezmoi"):
        return None
    norm = [
        _normalize_chezmoi_component(part, is_dir=(idx < len(parts) - 1))
        for idx, part in enumerate(parts)
    ]
    return "/".join(norm)


def _is_forbidden_alma_target(rel: str) -> bool:
    target = chezmoi_source_rel_to_target(rel)
    if target is None:
        return False
    return any(
        target == pref or target.startswith(pref + "/")
        for pref in FORBIDDEN_TRACKED_ALMA_PREFIXES
    )


def check_encrypted_files_and_policy(tracked: list[tuple[str, str]], policy: dict) -> None:
    protected_dirs = tuple(policy["repo"]["protected_source_dirs"])
    for _mode, rel in tracked:
        name = Path(rel).name
        is_enc_name = "encrypted_" in name or name.endswith(".age")
        in_protected = any(rel.startswith(d) for d in protected_dirs)

        if is_enc_name:
            if not name.startswith("encrypted_private_") or not name.endswith(".age"):
                fail(f"{rel}: encrypted file must be named encrypted_private_*.age")
            if not in_protected:
                fail(
                    f"{rel}: encrypted file sits outside policy.repo.protected_source_dirs "
                    f"({list(protected_dirs)})"
                )
            head = (ROOT / rel).read_bytes()[:34]
            if not (
                head.startswith(b"-----BEGIN AGE ENCRYPTED FILE-----")
                or head.startswith(b"age-encryption.org/v1")
            ):
                fail(f"{rel}: encrypted file does not start with an age header")
        elif in_protected:
            fail(f"{rel}: plaintext file under protected_source_dirs; use chezmoi add --encrypt")
        if _is_forbidden_alma_target(rel):
            fail(f"{rel}: Alma runtime/operator state must never be tracked in this public repository")

    # Self-check attribute normalization across arbitrary directory/file chezmoi prefixes.
    assert (
        chezmoi_source_rel_to_target(
            "private_dot_config/private_dotfiles/exact_private_alma/encrypted_private_relay.url.age"
        )
        == ".config/dotfiles/alma/relay.url"
    )
    assert _is_forbidden_alma_target(
        "private_dot_config/private_dotfiles/exact_private_alma/encrypted_private_relay.url.age"
    )
    assert (
        chezmoi_source_rel_to_target("dot_local/private_share/private_dotfiles/alma/state.json")
        == ".local/share/dotfiles/alma/state.json"
    )
    assert _is_forbidden_alma_target("dot_local/private_share/private_dotfiles/alma/state.json")
    assert _is_forbidden_alma_target("dot_local/private_state/dotfiles/alma/enabled")
    assert not _is_forbidden_alma_target("private_dot_config/systemd/user/alma-server.service")


def _lint_script_by_shebang(rel: str, full: Path, shellcheck_bin: str | None) -> None:
    first_line = full.read_text(encoding="utf-8", errors="replace").splitlines()[:1]
    shebang = first_line[0] if first_line else ""
    if "python" in shebang:
        try:
            ast.parse(full.read_text(encoding="utf-8"), filename=rel)
        except SyntaxError as exc:
            fail(f"{rel}: python syntax error: {exc}")
    elif shebang.startswith("#!") and ("sh" in shebang or "bash" in shebang):
        if "zsh" in shebang:
            return
        shell = "bash" if "bash" in shebang else "sh"
        res = subprocess.run([shell, "-n", str(full)], text=True, capture_output=True, check=False)
        if res.returncode != 0:
            fail(f"{rel}: {shell} -n failed: {res.stderr.strip()}")
        if shellcheck_bin:
            sc = subprocess.run(
                [shellcheck_bin, "--severity=warning", str(full)],
                text=True,
                capture_output=True,
                check=False,
            )
            if sc.returncode != 0:
                fail(f"{rel}: shellcheck failed:\n{(sc.stdout + sc.stderr).strip()}")


def check_dot_local_scripts(tracked: list[tuple[str, str]]) -> None:
    """Syntax-check and shellcheck every executable_* user script and reconcile module under dot_local/."""
    shellcheck_bin = shutil.which("shellcheck")
    for _mode, rel in tracked:
        if not rel.startswith(("dot_local/bin/", "dot_local/libexec/")):
            continue
        name = Path(rel).name
        if rel.startswith("dot_local/libexec/dotfiles/reconcile/") and name.endswith(".py"):
            try:
                ast.parse((ROOT / rel).read_text(encoding="utf-8"), filename=rel)
            except SyntaxError as exc:
                fail(f"{rel}: python syntax error: {exc}")
            continue
        if not name.startswith("executable_") or name.endswith(".tmpl"):
            continue
        _lint_script_by_shebang(rel, ROOT / rel, shellcheck_bin)


def check_system_invariants(
    tracked: list[tuple[str, str]],
    machines: dict,
    bundles: dict,
) -> None:
    valid_roots = set(machines) | set(bundles)
    shellcheck_bin = shutil.which("shellcheck")

    for mode, rel in tracked:
        if not rel.startswith("system/"):
            continue
        parts = Path(rel).parts
        if len(parts) < 3:
            fail(f"{rel}: expected system/<bundle-or-machine>/<target-path>")
            continue
        root_name = parts[1]
        if root_name not in valid_roots:
            fail(f"{rel}: system root {root_name!r} is neither a machine nor a bundle")

        dst = "/" + "/".join(parts[2:])
        if dst in FORBIDDEN_SYSTEM_RUNTIME_PATHS:
            fail(f"{rel}: runtime-rewritten state file {dst} must not be tracked under system/")

        if dst.startswith(("/usr/local/sbin/", "/usr/local/bin/")):
            fail(f"{rel}: internal root helpers belong under /usr/local/libexec/, not {dst}")

        for comp in parts[2:]:
            if comp.endswith(".tmpl"):
                fail(f"{rel}: chezmoi .tmpl suffix does not apply under system/")
            if any(comp.startswith(p) for p in ALL_CHEZMOI_PREFIXES):
                fail(f"{rel}: chezmoi attribute prefix in {comp!r} does not apply under system/")

        if mode not in {"100644", "100755"}:
            fail(f"{rel}: unexpected git mode {mode} under system/ (expected 100644 or 100755)")

        full = ROOT / rel
        st_mode = full.stat().st_mode
        if (st_mode & 0o004) == 0:
            fail(f"{rel}: file under system/ must be world-readable (mode {oct(st_mode & 0o777)})")

        if mode == "100755":
            _lint_script_by_shebang(rel, full, shellcheck_bin)

        # Systemd socket drop-ins overriding generator-managed ssh(d).socket must sort
        # lexically AFTER `/run/systemd/generator/ssh.socket.d/addresses.conf` (ASCII '9' < 'a').
        m_sock = re.match(r"^/etc/systemd/system/(?:ssh|sshd)\.socket\.d/([^/]+\.conf)$", dst)
        if m_sock:
            dropin_name = m_sock.group(1)
            body = full.read_text(encoding="utf-8", errors="replace")
            if re.search(r"^\s*(?:ListenStream|ListenDatagram|ListenSequentialPacket)=\s*$", body, re.MULTILINE):
                if not dropin_name.startswith("z") or dropin_name <= "addresses.conf":
                    fail(
                        f"{rel}: ssh socket reset drop-in {dropin_name!r} must start with 'z' "
                        "(e.g. zz-*.conf) so it sorts after sshd-socket-generator's addresses.conf"
                    )


SYSTEMD_POST_249_DIRECTIVES = {
    "ExitType": 250,
    "MemoryZSwapMax": 253,
    "OpenFile": 253,
    "RestartSteps": 254,
    "RestartMaxDelaySec": 254,
    "SurviveFinalKillSignal": 255,
    "PollLimitIntervalSec": 255,
    "PollLimitBurst": 255,
}


MODERN_SYSTEMD_254_HOSTS = {"workstation", "laptop"}


def _systemd_unit_target_hosts(rel: str, machines: dict) -> set[str]:
    if rel == "private_dot_config/systemd/user/wg.service":
        return {m for m, s in machines.items() if s.get("wg")}
    if rel == "private_dot_config/systemd/user/alma-server.service":
        return {m for m, s in machines.items() if s.get("alma")}
    if rel == "private_dot_config/systemd/user/ssh-tunnel@.service":
        return {m for m, s in machines.items() if s.get("tunnels")}
    if rel == "private_dot_config/systemd/user/vpn@.service":
        return {m for m, s in machines.items() if s.get("vpns")}
    if rel == "private_dot_config/systemd/user/refresh-rate-on-power.service":
        return {m for m, s in machines.items() if "laptop" in s.get("bundles", [])}
    if rel == "private_dot_config/systemd/user/wayland-xhost.service":
        return {m for m, s in machines.items() if "desktop" in s.get("bundles", [])}
    if rel.startswith("system/"):
        root = Path(rel).parts[1]
        return {
            m
            for m, s in machines.items()
            if s.get("manageSystem") and (m == root or root in s.get("bundles", []))
        }
    return set(machines)


def check_systemd_unit_compatibility(tracked: list[tuple[str, str]], machines: dict) -> None:
    """Reject systemd directives newer than 249 on units targeting Ubuntu 22.04 / non-254+ hosts."""
    for _mode, rel in tracked:
        name = Path(rel).name
        if name.startswith("symlink_"):
            continue
        is_unit = (
            rel.startswith("private_dot_config/systemd/")
            or (rel.startswith("system/") and "/systemd/" in rel)
        )
        if not is_unit or Path(rel).suffix not in {".service", ".socket", ".timer", ".conf"}:
            continue
        legacy_hosts = sorted(_systemd_unit_target_hosts(rel, machines) - MODERN_SYSTEMD_254_HOSTS)
        if not legacy_hosts:
            continue
        for lineno, raw in enumerate((ROOT / rel).read_text(encoding="utf-8").splitlines(), start=1):
            stripped = raw.strip()
            if not stripped or stripped.startswith(("#", ";", "[")) or "=" not in stripped:
                continue
            key = stripped.split("=", 1)[0].strip()
            min_ver = SYSTEMD_POST_249_DIRECTIVES.get(key)
            if min_ver is not None:
                fail(
                    f"{rel}:{lineno}: systemd directive {key!r} requires systemd {min_ver}+ "
                    f"(incompatible with systemd 249 baseline on {legacy_hosts})"
                )


def check_laptop_sshd_loopback_policy() -> None:
    """Semantically verify laptop sshd_config.d drop-ins via offline non-root `sshd -T`."""
    sshd_dropin = ROOT / "system/laptop/etc/ssh/sshd_config.d/10-dotfiles-loopback.conf"
    socket_dropin = ROOT / "system/laptop/etc/systemd/system/ssh.socket.d/zz-dotfiles-loopback.conf"
    if not sshd_dropin.is_file():
        fail(f"missing laptop loopback sshd policy: {sshd_dropin.relative_to(ROOT)}")
        return
    if not socket_dropin.is_file():
        fail(f"missing laptop loopback ssh.socket policy: {socket_dropin.relative_to(ROOT)}")
        return

    sshd_bin = shutil.which("sshd") or ("/usr/sbin/sshd" if Path("/usr/sbin/sshd").is_file() else None)
    keygen_bin = shutil.which("ssh-keygen")
    if not sshd_bin or not keygen_bin:
        return

    with tempfile.TemporaryDirectory(prefix="dotfiles-sshd-check-") as tmp:
        tdir = Path(tmp)
        host_key = tdir / "ssh_host_ed25519_key"
        subprocess.run(
            [keygen_bin, "-q", "-t", "ed25519", "-N", "", "-f", str(host_key)],
            check=True,
        )
        cfg = tdir / "sshd_config"
        cfg.write_text(
            f"Include {sshd_dropin.parent}/*.conf\n"
            "KbdInteractiveAuthentication no\n"
            "UsePAM yes\n"
            f"HostKey {host_key}\n"
            f"PidFile {tdir / 'sshd.pid'}\n",
            encoding="utf-8",
        )
        res = subprocess.run(
            [sshd_bin, "-T", "-f", str(cfg), "-C", "user=nobody,host=localhost,addr=127.0.0.1"],
            text=True,
            capture_output=True,
            check=False,
        )
        if res.returncode != 0:
            fail(f"laptop sshd_config.d failed `sshd -T`: {res.stderr.strip()}")
            return
        effective: dict[str, list[str]] = {}
        for line in res.stdout.splitlines():
            parts = line.strip().split(None, 1)
            if len(parts) == 2:
                effective.setdefault(parts[0].lower(), []).append(parts[1])
        expected = {
            "listenaddress": ["127.0.0.1:22", "100.64.0.3:22"],
            "port": ["22"],
            "addressfamily": ["inet"],
            "pubkeyauthentication": ["yes"],
            "authenticationmethods": ["publickey"],
            "passwordauthentication": ["no"],
            "kbdinteractiveauthentication": ["no"],
            "gssapiauthentication": ["no"],
            "hostbasedauthentication": ["no"],
            "permitrootlogin": ["no"],
            "allowusers": ["*@127.0.0.1", "*@100.64.0.0/24"],
        }
        for key, want in expected.items():
            got = effective.get(key)
            if got != want:
                fail(f"laptop sshd -T effective {key}={got!r}, expected {want!r}")


def _unescape_rust_string(raw: str) -> str:
    out: list[str] = []
    i = 0
    while i < len(raw):
        ch = raw[i]
        if ch == "\\" and i + 1 < len(raw):
            nxt = raw[i + 1]
            if nxt == '"':
                out.append('"')
            elif nxt == "\\":
                out.append("\\")
            elif nxt == "n":
                out.append("\n")
            elif nxt == "t":
                out.append("\t")
            else:
                out.append("\\" + nxt)
            i += 2
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def check_rust_remote_shell_snippets() -> None:
    """Syntax-check and shellcheck every `const REMOTE_*_SH*` POSIX script embedded in Rust app."""
    shellcheck_bin = shutil.which("shellcheck")
    pattern = re.compile(
        r'const\s+(REMOTE_[A-Z0-9_]+_SH(?:_TEMPLATE)?)\s*:\s*&str\s*=\s*"((?:\\.|[^"\\])*)"\s*;',
        re.DOTALL,
    )
    found = 0
    for rs_path in sorted(APP_SRC.rglob("*.rs")):
        rel = rs_path.relative_to(ROOT).as_posix()
        text = rs_path.read_text(encoding="utf-8")
        for match in pattern.finditer(text):
            found += 1
            const_name = match.group(1)
            script = _unescape_rust_string(match.group(2)).replace(
                "__DOTFILES_PATH_PREFIX__",
                'PATH="$HOME/.local/bin:$PATH"',
            )
            if re.search(r";\s*\[\s+-[fe]\s+[^\]]+\]\s*&&[^;|&\n]+;\s*done\b", script):
                fail(
                    f"{rel}:{const_name}: bare `[ -f/-e ... ] && ...; done` exits 1 when the last item is absent"
                )
            sh_res = subprocess.run(["sh", "-n"], input=script, text=True, capture_output=True, check=False)
            if sh_res.returncode != 0:
                fail(f"{rel}:{const_name}: sh -n failed: {sh_res.stderr.strip()}")
            if shellcheck_bin:
                sc = subprocess.run(
                    [shellcheck_bin, "-s", "sh", "--severity=warning", "-"],
                    input=script,
                    text=True,
                    capture_output=True,
                    check=False,
                )
                if sc.returncode != 0:
                    fail(f"{rel}:{const_name}: shellcheck failed:\n{(sc.stdout + sc.stderr).strip()}")
    if found < 3:
        fail(f"expected at least 3 REMOTE_*_SH constants in app/src/, found {found}")


def check_chezmoidata_invariants(machines: dict, tools: dict, downloads: dict, vpns: dict) -> None:
    bundles = tools["bundles"]

    # Machine schema & semantic invariants.
    for m_name, spec in machines.items():
        for b in spec.get("bundles", []):
            if b not in bundles:
                fail(f"machines.{m_name}: unknown bundle {b!r}")
        for v in spec.get("vpns", []):
            if v not in vpns:
                fail(f"machines.{m_name}: unknown vpn {v!r}")
        if "wg" in spec and not isinstance(spec["wg"], bool):
            fail(f"machines.{m_name}.wg must be a boolean")
        if "alma" in spec and not isinstance(spec["alma"], bool):
            fail(f"machines.{m_name}.alma must be a boolean")
        if spec.get("alma", False) and (not spec.get("manageSystem", False) or spec.get("virtual", False)):
            fail(
                f"machines.{m_name}: alma may only be enabled on personal single-user hosts "
                "with manageSystem=true (shared hosts expose 127.0.0.1:23001 across local UIDs)"
            )
        if "herdrMachines" in spec:
            hm = spec["herdrMachines"]
            if not isinstance(hm, list) or not all(isinstance(x, str) and x.strip() for x in hm):
                fail(f"machines.{m_name}.herdrMachines must be a list of non-empty machine names")
            else:
                if hm and "dev" not in spec.get("bundles", []):
                    fail(f"machines.{m_name}.herdrMachines requires the 'dev' bundle on {m_name}")
                if len(set(hm)) != len(hm):
                    fail(f"machines.{m_name}.herdrMachines contains duplicate entries: {hm!r}")
                for peer in hm:
                    if peer == m_name:
                        fail(f"machines.{m_name}.herdrMachines must not reference itself ({peer!r})")
                    elif peer not in machines:
                        fail(f"machines.{m_name}.herdrMachines references unknown machine {peer!r}")
                    else:
                        peer_spec = machines[peer]
                        if peer_spec.get("virtual", False):
                            fail(f"machines.{m_name}.herdrMachines must not reference virtual profile {peer!r}")
                        if "dev" not in peer_spec.get("bundles", []):
                            fail(f"machines.{m_name}.herdrMachines peer {peer!r} lacks the 'dev' bundle")
        pixi = spec.get("pixi", {})
        cache_dir = bool(pixi.get("cacheDir", "").strip())
        detached = bool(pixi.get("detachedEnvironments", "").strip())
        if cache_dir != detached:
            fail(
                f"machines.{m_name}.pixi: cacheDir and detachedEnvironments must be set together "
                "or both empty so rattler hardlinks stay on one filesystem"
            )
        docs_path = spec.get("docs", "").strip()
        if docs_path:
            stem = Path(docs_path).name
            expected = ROOT / "private_dot_agents/skills/private_machines/references" / f"encrypted_private_{stem}.age"
            if not expected.is_file():
                fail(f"machines.{m_name}.docs={docs_path!r} missing encrypted source {expected.relative_to(ROOT)}")

    # Downloads catalog & bundle references.
    dl_catalog = downloads.get("downloads", {})
    for b_name, b_spec in bundles.items():
        for dl_id in b_spec.get("downloads", []):
            if dl_id not in dl_catalog:
                fail(f"bundles.{b_name}: unknown download {dl_id!r}")
    for dl_id, dl_spec in dl_catalog.items():
        if "manifest" in dl_spec:
            fail(f"downloads.{dl_id}: legacy manifest source was retired; use mise or github/url")
        if not any(k in dl_spec for k in ("github", "url")):
            fail(f"downloads.{dl_id}: missing source (github or url)")
        if "extract" in dl_spec or "filename" in dl_spec:
            fail(f"downloads.{dl_id}: Fetch no longer supports extract/filename")
        if "verify" in dl_spec:
            verify_list = dl_spec["verify"]
            if not isinstance(verify_list, list) or not all(
                isinstance(p, str) and p.strip() and not p.startswith("/") and ".." not in Path(p).parts
                for p in verify_list
            ):
                fail(f"downloads.{dl_id}.verify must be a list of safe relative paths")

    # Theme files schema & zathura coverage.
    schemes: dict = {}
    themes: dict = {}
    for theme_file in sorted((ROOT / ".chezmoidata").glob("themes-*.toml")):
        data = tomllib.loads(theme_file.read_text(encoding="utf-8"))
        schemes.update(data.get("schemes", {}))
        themes.update(data.get("themes", {}))

    for slug, scheme in schemes.items():
        repo, name = scheme.get("nvimRepo"), scheme.get("nvimName")
        if not isinstance(repo, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9-]*/[A-Za-z0-9][A-Za-z0-9_.-]*", repo):
            fail(f"schemes.{slug}.nvimRepo must be owner/repo")
        if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", name):
            fail(f"schemes.{slug}.nvimName must be a plugin name")
    retired = ".config/nvim/lua/config/pack_specs.lua"
    if retired not in (ROOT / ".chezmoiremove").read_text(encoding="utf-8").splitlines():
        fail(f".chezmoiremove must remove {retired}")
    if not themes:
        fail("no themes defined in .chezmoidata/themes-*.toml")
    for slug, t_spec in themes.items():
        if t_spec.get("scheme") not in schemes:
            fail(f"themes.{slug}: unknown scheme {t_spec.get('scheme')!r}")
        if t_spec.get("appearance") not in {"light", "dark"}:
            fail(f"themes.{slug}: appearance must be 'light' or 'dark'")
        for field in ("btop", "kitty", "kittyName", "nvim", "zathura", "herdr"):
            if not isinstance(t_spec.get(field), str) or not t_spec[field].strip():
                fail(f"themes.{slug}: missing required string field {field!r}")
        zathura_file = ROOT / "private_dot_config/zathura" / str(t_spec.get("zathura", ""))
        if not zathura_file.is_file():
            fail(f"themes.{slug}: missing zathura theme file {zathura_file.relative_to(ROOT)}")
        elif re.search(r'^\s*set\s+recolor\s+"?true"?\b', zathura_file.read_text(encoding="utf-8"), re.MULTILINE):
            fail(f"{zathura_file.relative_to(ROOT)}: theme file must not enable recolor by default")
        starship = t_spec.get("starship", {})
        missing_ss = REQUIRED_STARSHIP_KEYS - set(starship)
        if missing_ss:
            fail(f"themes.{slug}.starship missing keys: {sorted(missing_ss)}")
        fzf = t_spec.get("fzf", {})
        missing_fzf = REQUIRED_FZF_KEYS - set(fzf)
        if missing_fzf:
            fail(f"themes.{slug}.fzf missing keys: {sorted(missing_fzf)}")

    # Ensure zathurarc.tmpl derives its theme from .theme rather than hard-coding a slug.
    zathurarc = (ROOT / "private_dot_config/zathura/zathurarc.tmpl").read_text(encoding="utf-8")
    for line in zathurarc.splitlines():
        stripped = line.strip()
        if stripped.startswith("include ") and "{{" not in stripped:
            fail(f"private_dot_config/zathura/zathurarc.tmpl hard-codes theme include: {stripped}")


def _parse_frontmatter(text: str) -> dict[str, str] | None:
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        return None
    end = None
    for i in range(1, len(lines)):
        if lines[i].strip() == "---":
            end = i
            break
    if end is None:
        return None
    fm: dict[str, str] = {}
    current_key: str | None = None
    for raw in lines[1:end]:
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        if not raw[0].isspace() and ":" in raw:
            k, v = raw.split(":", 1)
            current_key = k.strip()
            fm[current_key] = v.strip()
        elif current_key is not None:
            fm[current_key] = (fm[current_key] + " " + raw.strip()).strip()
    return fm


def check_skills_and_agent_links() -> None:
    skills_dir = ROOT / "private_dot_agents/skills"
    for child in sorted(p for p in skills_dir.iterdir() if p.is_dir()):
        skill_md = child / "SKILL.md"
        if not skill_md.is_file():
            fail(f"{child.relative_to(ROOT)}: skill directory missing SKILL.md")
            continue
        fm = _parse_frontmatter(skill_md.read_text(encoding="utf-8"))
        if fm is None:
            fail(f"{skill_md.relative_to(ROOT)}: missing YAML frontmatter")
            continue
        for req in ("name", "description"):
            if not fm.get(req):
                fail(f"{skill_md.relative_to(ROOT)}: frontmatter missing {req!r}")
        unknown = set(fm) - PORTABLE_SKILL_FRONTMATTER_KEYS
        if unknown:
            fail(f"{skill_md.relative_to(ROOT)}: non-portable frontmatter keys {sorted(unknown)}")

    # asd-ste100 explicit-only and MIT license preservation.
    ste_dir = skills_dir / "asd-ste100"
    if ste_dir.is_dir():
        if not (ste_dir / "LICENSE").is_file():
            fail("private_dot_agents/skills/asd-ste100/LICENSE missing")
        ste_fm = _parse_frontmatter((ste_dir / "SKILL.md").read_text(encoding="utf-8")) or {}
        if ste_fm.get("disable-model-invocation") != "true":
            fail("asd-ste100 SKILL.md must keep disable-model-invocation: true")
        openai_yaml = ste_dir / "agents/openai.yaml"
        if not openai_yaml.is_file() or "allow_implicit_invocation: false" not in openai_yaml.read_text(encoding="utf-8"):
            fail("asd-ste100 agents/openai.yaml must keep allow_implicit_invocation: false")

    # private_machines must stay private_ with encrypted references.
    if (skills_dir / "machines").exists():
        fail("machines skill directory must carry private_ prefix (private_machines)")
    pm_skill = skills_dir / "private_machines/SKILL.md"
    if pm_skill.is_file():
        text = pm_skill.read_text(encoding="utf-8")
        for target in re.findall(r"\]\((references/[^)#]+)\)", text):
            enc = skills_dir / "private_machines/references" / f"encrypted_private_{Path(target).name}.age"
            if not enc.is_file():
                fail(f"private_machines/SKILL.md links to {target!r} but {enc.relative_to(ROOT)} does not exist")

    # Global AGENTS.md symlink wiring for all four agents.
    expected_symlinks = {
        "private_dot_claude/symlink_CLAUDE.md": "../.agents/AGENTS.md",
        "private_dot_codex/symlink_AGENTS.md": "../.agents/AGENTS.md",
        "private_dot_gemini/symlink_AGENTS.md": "../.agents/AGENTS.md",
        "private_dot_pi/private_agent/symlink_AGENTS.md": "../../.agents/AGENTS.md",
    }
    for rel, expected_target in expected_symlinks.items():
        path = ROOT / rel
        if not path.is_file():
            fail(f"missing agent AGENTS.md symlink template: {rel}")
            continue
        actual = path.read_text(encoding="utf-8").strip()
        if actual != expected_target:
            fail(f"{rel}: expected symlink target {expected_target!r}, got {actual!r}")


def check_markdown_links(tracked: list[tuple[str, str]]) -> None:
    link_re = re.compile(r"(?<!!)\[[^\]]+\]\(([^)]+)\)")
    fence_re = re.compile(r"^\s*(?:```|~~~)")

    for _mode, rel in tracked:
        if not rel.endswith(".md"):
            continue
        # Vendored upstream examples/docs are not repo-local links.
        if rel.startswith("private_dot_agents/skills/asd-ste100/"):
            continue
        path = ROOT / rel
        in_fence = False
        for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
            if fence_re.match(line):
                in_fence = not in_fence
                continue
            if in_fence:
                continue
            for raw_target in link_re.findall(line):
                target = raw_target.strip().split()[0]
                if not target or target.startswith(("#", "http://", "https://", "mailto:")):
                    continue
                if "<" in target or ">" in target:
                    continue
                target_path = target.split("#", 1)[0]
                if not target_path:
                    continue
                # Deployed encrypted machine references are validated separately above.
                if rel == "private_dot_agents/skills/private_machines/SKILL.md" and target_path.startswith("references/"):
                    continue
                resolved = (path.parent / target_path).resolve()
                # Also accept executable_ source-tree name for deployed skill scripts.
                alt_exec = resolved.parent / f"executable_{resolved.name}"
                if not resolved.exists() and not alt_exec.exists():
                    fail(f"{rel}:{lineno}: broken relative markdown link {raw_target!r}")


def check_personal_fleet_chezmoidata(machines: dict) -> None:
    """Personal fleet trust boundaries for vps, imrl, and sicc."""
    vps = machines.get("vps", {})
    if "secrets" in vps.get("bundles", []):
        fail("machines.vps must never select the 'secrets' bundle")
    if "vault" in vps.get("bundles", []):
        fail("machines.vps must never select the 'vault' bundle")
    for shared_host in ("imrl", "sicc"):
        if "vault" in machines.get(shared_host, {}).get("bundles", []):
            fail(f"machines.{shared_host} is a shared host and must never select the personal 'vault' bundle")
    if vps.get("manageSystem", False):
        fail("machines.vps must not enable manageSystem")
    if vps.get("wg", False):
        fail("machines.vps must not enable wg")
    if vps.get("alma", False):
        fail("machines.vps must not enable alma")


def check_shared_code_independence() -> None:
    """Block new personal host, org, or account names in production Rust and runtime scripts."""
    sample_rust = (
        "fn prod() { let _ = '}'; }\n"
        "#[cfg(test)]\n"
        "fn helper() { let _ = \"workstation\"; }\n"
        "fn prod2() { let _ = r#\"ok\"#; }\n"
        "#[cfg(test)]\n"
        "mod tests { fn t() { let _ = \"sicc\"; } }\n"
    )
    stripped = _strip_rust_test_blocks(sample_rust)
    assert "workstation" not in stripped and "sicc" not in stripped
    assert "fn prod()" in stripped and "fn prod2()" in stripped
    assert len(stripped.splitlines()) == len(sample_rust.splitlines())
    extracted = _extract_rust_fn_body(sample_rust, "prod2")
    assert extracted is not None and "r#\"ok\"#" in extracted and "mod tests" not in extracted

    matched_files: set[str] = set()
    candidates: list[Path] = []
    for path in sorted(APP_SRC.rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        if rel not in RUST_TEST_ONLY_FILES:
            candidates.append(path)
    libexec = ROOT / "dot_local/libexec/dotfiles"
    if libexec.is_dir():
        for path in sorted(libexec.rglob("*")):
            if not path.is_file() or "__pycache__" in path.parts or path.suffix == ".pyc":
                continue
            candidates.append(path)

    for path in candidates:
        rel = path.relative_to(ROOT).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        if rel.endswith(".rs"):
            text = _strip_rust_test_blocks(text)
        match = PERSONAL_NAME_RE.search(text)
        if not match:
            continue
        matched_files.add(rel)
        if rel not in LEGACY_PERSONAL_FILES:
            lineno = text[: match.start()].count("\n") + 1
            fail(
                f"{rel}:{lineno}: personal host/org name {match.group()!r} in shared code "
                "(keep shared code free of personal names)"
            )

    for stale in sorted(LEGACY_PERSONAL_FILES - matched_files):
        fail(f"{stale}: no longer contains personal names; remove it from LEGACY_PERSONAL_FILES")


def check_rust_architecture_invariants() -> None:
    """Check module boundaries and lock ordering in Rust code without relying on neighbor order."""
    wg_path = APP_SRC / "wg.rs"
    wg_prod = _strip_rust_test_blocks(wg_path.read_text(encoding="utf-8"))
    if "crate::vpn" in wg_prod or 'Some("um")' in wg_prod:
        fail("app/src/wg.rs must not reference crate::vpn or hardcoded \"um\" profile")

    ensure_body = _extract_rust_fn_body(wg_prod, "cmd_ensure")
    if ensure_body is None:
        fail("app/src/wg.rs: could not locate fn cmd_ensure")
    else:
        for needle in ("underlay::ready", "underlay::ensure", "FileLock::acquire_blocking"):
            if needle not in ensure_body:
                fail(f"app/src/wg.rs: cmd_ensure missing expected step {needle!r}")
        if all(n in ensure_body for n in ("underlay::ready", "underlay::ensure", "FileLock::acquire_blocking")):
            if not (
                ensure_body.index("underlay::ready")
                < ensure_body.index("underlay::ensure")
                < ensure_body.index("FileLock::acquire_blocking")
            ):
                fail("app/src/wg.rs: cmd_ensure must run underlay::ready and underlay::ensure before FileLock::acquire_blocking")

    net_cli_prod = _strip_rust_test_blocks((APP_SRC / "cli/network.rs").read_text(encoding="utf-8"))
    mux_body = _extract_rust_fn_body(net_cli_prod, "cmd_mux")
    if mux_body is None:
        fail("app/src/cli/network.rs: could not locate fn cmd_mux")
    elif "current_report" in mux_body or "collect_mux()" not in mux_body:
        fail("app/src/cli/network.rs: cmd_mux must call collect_mux() and never current_report")

    for path in [
        *(APP_SRC / "upgrade").rglob("*.rs"),
        *(APP_SRC / f"{name}.rs" for name in ("vpn", "wg", "alma", "herdr", "network", "host", "keymap", "infra")),
    ]:
        rel = path.relative_to(ROOT).as_posix()
        if "crate::doctor" in _strip_rust_test_blocks(path.read_text(encoding="utf-8")):
            fail(f"{rel}: domain module must not import crate::doctor")


def check_rust_passive_ssh_calls() -> None:
    if not (APP_SRC / "main.rs").is_file():
        fail("missing app/src/main.rs: cannot check passive SSH calls")
    forbidden_re = re.compile(r'\b(?:run_capture|run_probe|run_command_with_timeout)\(\s*"ssh"')
    cmd_re = re.compile(r'Command::new\(\s*"ssh"\s*\)')
    for path in sorted(APP_SRC.rglob("*.rs")):
        rel = path.relative_to(ROOT)
        lines = path.read_text(encoding="utf-8").splitlines()
        for idx, line in enumerate(lines):
            if forbidden_re.search(line):
                fail(
                    f"{rel}:{idx + 1}: generic helper used for ssh (must set DOTFILES_VPN_AUTO=0 via passive helper)"
                )
            if not cmd_re.search(line):
                continue
            window = "\n".join(lines[idx : min(len(lines), idx + 14)])
            header_ctx = "\n".join(lines[max(0, idx - 8) : idx + 1])
            is_passive = (
                '"-G"' in window
                or '"-O"' in window
                or "fn run_ssh_passive" in header_ctx
            )
            if is_passive and '.env("DOTFILES_VPN_AUTO", "0")' not in window:
                fail(
                    f"{rel}:{idx + 1}: passive ssh -G/-O call missing .env(\"DOTFILES_VPN_AUTO\", \"0\")"
                )


def check_herdr_bin_path_validation(tracked: list[tuple[str, str]]) -> None:
    """Reject blind trust of HERDR_BIN_PATH (stale/deleted /proc/self/exe after upgrades)."""
    read_re = re.compile(
        r"\$HERDR_BIN_PATH\b"
        r"|\$\{HERDR_BIN_PATH\b"
        r"|\bvim\.env\.HERDR_BIN_PATH\b"
        r"|\bos\.getenv\(\s*[\"']HERDR_BIN_PATH[\"']"
        r"|\bos\.environ(?:\.get)?\s*[\[(]\s*[\"']HERDR_BIN_PATH[\"']"
        r"|\benv::var(?:_os)?\(\s*\"HERDR_BIN_PATH\"\s*\)"
    )
    blind_re = re.compile(
        r"\$\{HERDR_BIN_PATH:?-+\s*[^}\s]"
        r"|vim\.env\.HERDR_BIN_PATH\s+or\b"
        r"|os\.(?:environ\.get|getenv)\(\s*[\"']HERDR_BIN_PATH[\"'][^)]*\)\s+or\b"
    )
    liveness_re = re.compile(
        r"\[[^\]]*-x\s|test\s+-x\s|is_executable_file\b|vim\.fn\.executable\b"
        r"|os\.X_OK\b|resolve_herdr_bin\b|detect_stale_env_bin\b"
    )
    comment_re = re.compile(r"^\s*(?:#|--|//)")
    for _mode, rel in tracked:
        if (
            rel.startswith(("tests/", "docs/"))
            or rel.endswith((".md", ".age"))
            or rel in RUST_TEST_ONLY_FILES
        ):
            continue
        path = ROOT / rel
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        if "HERDR_BIN_PATH" not in text:
            continue
        if rel.endswith(".rs"):
            text = _strip_rust_test_blocks(text)
        lines = text.splitlines()
        for idx, line in enumerate(lines):
            if comment_re.match(line) or not read_re.search(line):
                continue
            if blind_re.search(line):
                fail(
                    f"{rel}:{idx + 1}: unvalidated HERDR_BIN_PATH fallback "
                    "(verify executable liveness and fall back to ~/.local/bin/herdr then PATH)"
                )
                continue
            window = "\n".join(lines[max(0, idx - 6) : min(len(lines), idx + 14)])
            if not liveness_re.search(window):
                fail(
                    f"{rel}:{idx + 1}: HERDR_BIN_PATH used without nearby executable liveness check"
                )


def check_config_jail_classification(tracked: list[tuple[str, str]], policy: dict) -> None:
    """Require every tracked ~/.config/<entry> to be explicitly classified in policy.toml."""
    jail = policy["jail"]
    secrets = policy["secrets"]
    exposed = set(jail.get("home_ro_dirs") or []) | set(jail.get("home_ro_files") or [])
    masked = set(secrets.get("masked_dirs") or []) | set(secrets.get("masked_files") or [])
    unexposed = set(policy["repo"].get("unexposed_config_dirs") or [])

    overlap = sorted(exposed & unexposed)
    if overlap:
        fail(f"policy.toml classifies config path(s) as both exposed and unexposed: {overlap}")

    deployed_top: set[str] = set()
    for _mode, rel in tracked:
        target = chezmoi_source_rel_to_target(rel)
        if target is None or not target.startswith(".config/"):
            continue
        parts = Path(target).parts
        if len(parts) >= 2:
            deployed_top.add(f".config/{parts[1]}")

    classified = exposed | masked | unexposed
    missing = sorted(deployed_top - classified)
    for entry in missing:
        fail(
            f"{entry}: deployed under private_dot_config/ but unclassified in .chezmoidata/policy.toml "
            "(add to policy.jail.home_ro_dirs/home_ro_files or policy.repo.unexposed_config_dirs)"
        )

    stale = sorted(p for p in unexposed if p not in deployed_top)
    for entry in stale:
        fail(f"policy.repo.unexposed_config_dirs lists non-deployed entry {entry!r}")


def check_herdr_passive_reads(tracked: list[tuple[str, str]]) -> None:
    """Prevent shell helpers and agent skills from calling non-`--ansi` `recent*` reads."""
    read_re = re.compile(r"\b(?:pane|agent)\s+read\b")
    recent_re = re.compile(r"--source(?:=|\s+)recent(?:-unwrapped)?\b")
    ansi_re = re.compile(r"(?:^|\s)--ansi(?:\s|$)")
    for _mode, rel in tracked:
        if not (
            rel.startswith("dot_local/libexec/dotfiles/")
            or rel.startswith("private_dot_agents/skills/")
        ):
            continue
        path = ROOT / rel
        if not path.is_file():
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        for idx, line in enumerate(text.splitlines(), start=1):
            stripped = line.lstrip()
            if stripped.startswith("#"):
                continue
            if read_re.search(line) and recent_re.search(line) and not ansi_re.search(line):
                fail(
                    f"{rel}:{idx}: Herdr `recent`/`recent-unwrapped` read must pass `--ansi` "
                    "(omitting `--ansi` triggers active alt-screen scroll harvesting)"
                )


def run_generic_invariants(
    tracked: list[tuple[str, str]],
    policy: dict,
    machines: dict,
    tools: dict,
    downloads: dict,
    mise_catalog: dict,
    vpns: dict,
) -> None:
    """Checks that apply to any valid dotfiles source tree and the shared engine."""
    check_no_nested_chezmoidata()
    check_chezmoi_naming_and_scripts(tracked)
    check_chezmoiscripts_surface()
    check_hermetic_chezmoi_templates(tracked)
    check_single_writer_state_files(tracked)
    check_sandbox_wrapper_isolation(tracked, tools, downloads, mise_catalog)
    check_encrypted_files_and_policy(tracked, policy)
    check_config_jail_classification(tracked, policy)
    check_system_invariants(tracked, machines, tools["bundles"])
    check_rust_architecture_invariants()
    check_rust_remote_shell_snippets()
    check_shared_code_independence()
    check_rust_passive_ssh_calls()
    check_herdr_bin_path_validation(tracked)
    check_herdr_passive_reads(tracked)
    check_dot_local_scripts(tracked)
    check_chezmoidata_invariants(machines, tools, downloads, vpns)
    check_skills_and_agent_links()
    check_markdown_links(tracked)


def run_personal_fleet_invariants(tracked: list[tuple[str, str]], machines: dict) -> None:
    """Regression checks specific to the maintainer's personal fleet."""
    check_systemd_unit_compatibility(tracked, machines)
    check_laptop_sshd_loopback_policy()
    check_personal_fleet_chezmoidata(machines)


def main() -> int:
    tracked = tracked_files_with_modes()
    policy = effective_policy(ROOT)
    machines = tomllib.loads((ROOT / ".chezmoidata/machines.toml").read_text(encoding="utf-8"))["machines"]
    tools = tomllib.loads((ROOT / ".chezmoidata/tools.toml").read_text(encoding="utf-8"))
    downloads = tomllib.loads((ROOT / ".chezmoidata/downloads.toml").read_text(encoding="utf-8"))
    mise_catalog = tomllib.loads((ROOT / ".chezmoidata/mise.toml").read_text(encoding="utf-8")).get("mise", {})
    vpns = tomllib.loads((ROOT / ".chezmoidata/vpns.toml").read_text(encoding="utf-8")).get("vpns", {})

    run_generic_invariants(tracked, policy, machines, tools, downloads, mise_catalog, vpns)
    run_personal_fleet_invariants(tracked, machines)

    if ERRORS:
        for err in ERRORS:
            print(f"repo-invariants: {err}", file=sys.stderr)
        return 1
    print("Repository structural, naming, encryption, system/, schema, skill, and link invariants passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
