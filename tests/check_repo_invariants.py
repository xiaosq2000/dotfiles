#!/usr/bin/env python3
"""Offline static and schema invariants for the dotfiles repository.

Enforces structural, naming, encryption, system/, .chezmoidata/, skill, and
documentation-link contracts so rules live in executable checks rather than prose.
"""

from __future__ import annotations

import ast
import os
import re
import shutil
import subprocess
import sys

from pathlib import Path

from policy_data import effective_policy

if sys.version_info >= (3, 11):
    import tomllib
else:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]

APP_SRC = ROOT / "app/src"
RUNTIME = ROOT / "app/runtime"
RUNTIME_COMMANDS = {"dotfiles-reconcile", "dotfiles-fetch", "alma-server-sandbox", "machine"}
SHARED_PYTHON = {".chezmoitemplates/agent-reconcile.py", "app/package_release.py", "app/release.py", "app/sync_themes.py"}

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
        ["git", "ls-files", "-s", "-z"],
        cwd=ROOT,
        text=True,
    )
    items: list[tuple[str, str]] = []
    for line in out.split("\0"):
        if not line:
            continue
        meta, path = line.split("\t", 1)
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
        r"^\{\{-?\s*\$ageSt\s*:=\s*lstat\s+\(joinPath\s+\.chezmoi\.homeDir\s+\$ageId\)\s*-?\}\}$"
    )

    candidates: set[str] = set()
    for _mode, rel in tracked:
        if (
            rel.endswith(".tmpl")
            or rel == ".chezmoiignore"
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


# Split literals keep the guard subject to its own scan.
PERSONAL_NAME_RE = re.compile(
    r"im" r"rl|si" r"cc|work" r"station|um-" r"vpn|shu" r"qixiao|hui" r"kong|cap" r"ios|yc" r"68105"
    r"|university of " r"macau|um\.edu\.mo|um" r"pass|think" r"station|leg" r"ion|y90" r"00p"
    r"|iah" r"7h|sys-" r"420gp|ec42" r"04bf|bandwagon" r"host|sing-box-" r"manager"
    r"|nut" r"store|\bs" r"bc\b|china-" r"direct|gfw-" r"proxy|ai-" r"only|age1ke" r"4rf2"
    r"|mx " r"(?:master|anywhere)|10\.113\.|144\.34\.|161\.64\."
    r"|google-ai-" r"ultra|gemini-" r"4-(?:neon|carbon)|gpt-" r"6\.(?:2-sol|3-astra)"
    r"|council-" r"(?:astra|carbon)",
    re.IGNORECASE,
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


FORBIDDEN_TRACKED_MESH_PREFIXES = (
    ".config/dotfiles/mesh",
    ".config/dotfiles/mesh-relay",
    ".local/share/dotfiles/mesh",
    ".local/share/dotfiles/personal/mesh",
    ".local/state/dotfiles/mesh",
)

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
                name = name.removesuffix(suffix)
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


def _is_forbidden_target(rel: str, prefixes: tuple[str, ...]) -> bool:
    target = chezmoi_source_rel_to_target(rel)
    if target is None:
        return False
    return any(
        target == pref or target.startswith(pref + "/")
        for pref in prefixes
    )


def _is_forbidden_alma_target(rel: str) -> bool:
    return _is_forbidden_target(rel, FORBIDDEN_TRACKED_ALMA_PREFIXES)


AGE_MAGIC_HEADERS = (
    b"-----BEGIN AGE ENCRYPTED FILE-----\n",
    b"-----BEGIN AGE ENCRYPTED FILE-----\r\n",
    b"age-encryption.org/v1\n",
)


def check_encrypted_files_and_policy(tracked: list[tuple[str, str]], policy: dict) -> None:
    protected_dirs = tuple(policy["repo"]["protected_source_dirs"])
    for _mode, rel in tracked:
        name = Path(rel).name
        if name.lower().endswith(".age") or "encrypted_" in name:
            fail(f"{rel}: encrypted files belong in a private overlay")
        if rel.startswith(protected_dirs):
            fail(f"{rel}: protected source directories must stay empty in the public repo")
        if _is_forbidden_target(rel, FORBIDDEN_TRACKED_MESH_PREFIXES):
            fail(f"{rel}: mesh credentials and runtime state must never be tracked")
        if _is_forbidden_alma_target(rel):
            fail(f"{rel}: Alma runtime/operator state must never be tracked in this public repository")
        # Catch renamed ciphertext files by checking both index and working-tree headers.
        staged_head = subprocess.check_output(["git", "cat-file", "blob", f":{rel}"], cwd=ROOT)[:64]
        if staged_head.startswith(AGE_MAGIC_HEADERS):
            fail(f"{rel}: tracked index blob begins with an age ciphertext header")
        path = ROOT / rel
        if path.is_file() and not path.is_symlink():
            if path.read_bytes()[:64].startswith(AGE_MAGIC_HEADERS):
                fail(f"{rel}: working-tree file begins with an age ciphertext header")

    for path in ("private_dot_config/dotfiles/private_mesh/config",
                 "private_dot_config/dotfiles/mesh-relay/relay.toml",
                 "private_dot_config/dotfiles/private_mesh-relay/relay.toml",
                 "dot_local/share/dotfiles/mesh/file",
                 "dot_local/share/dotfiles/private_personal/mesh/manifest.toml",
                 "dot_local/state/dotfiles/mesh/enabled"):
        assert _is_forbidden_target(path, FORBIDDEN_TRACKED_MESH_PREFIXES)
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
    """Check engine entry points, shared Python helpers and profile scripts."""
    shellcheck_bin = shutil.which("shellcheck")
    modes = {rel: mode for mode, rel in tracked}
    for name in sorted(RUNTIME_COMMANDS):
        rel = f"app/runtime/{name}"
        if modes.get(rel) != "100755":
            fail(f"{rel}: must be tracked with git mode 100755")
        if (ROOT / rel).is_file():
            _lint_script_by_shebang(rel, ROOT / rel, shellcheck_bin)
    python_files = SHARED_PYTHON | {p.relative_to(ROOT).as_posix() for p in RUNTIME.rglob("*.py")}
    for rel in modes:
        if "__pycache__" in Path(rel).parts or rel.endswith((".pyc", ".pyo")):
            fail(f"{rel}: generated Python bytecode must not be tracked")
        if not rel.startswith(("dot_local/bin/", "dot_local/libexec/")):
            continue
        name = Path(rel).name
        if name.endswith(".py"):
            python_files.add(rel)
        elif name.startswith("executable_") and not name.endswith(".tmpl"):
            _lint_script_by_shebang(rel, ROOT / rel, shellcheck_bin)
    for rel in sorted(python_files):
        try:
            ast.parse((ROOT / rel).read_text(encoding="utf-8"), filename=rel)
        except SyntaxError as exc:
            fail(f"{rel}: python syntax error: {exc}")


def check_system_invariants(
    tracked: list[tuple[str, str]],
    bundles: dict,
) -> None:
    valid_roots = set(bundles)
    shellcheck_bin = shutil.which("shellcheck")

    for mode, rel in tracked:
        if not rel.startswith("system/"):
            continue
        parts = Path(rel).parts
        if len(parts) < 3:
            fail(f"{rel}: expected system/<bundle>/<target-path>")
            continue
        root_name = parts[1]
        if root_name not in valid_roots:
            fail(f"{rel}: system root {root_name!r} is not a bundle")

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
            resets = re.search(r"^\s*(?:ListenStream|ListenDatagram|ListenSequentialPacket)=\s*$", body, re.MULTILINE)
            if resets and (not dropin_name.startswith("z") or dropin_name <= "addresses.conf"):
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


def check_systemd_unit_compatibility(tracked: list[tuple[str, str]]) -> None:
    """All public units must work on systemd 249."""
    for _mode, rel in tracked:
        name = Path(rel).name
        if name.startswith("symlink_"):
            continue
        is_unit = (
            rel.startswith("private_dot_config/systemd/")
            or (rel.startswith("system/") and "/systemd/" in rel)
        )
        suffix = Path(rel.removesuffix(".tmpl")).suffix
        if not is_unit or suffix not in {".service", ".socket", ".timer", ".mount", ".swap", ".conf"}:
            continue

        text = (ROOT / rel).read_text(encoding="utf-8")
        check_raw_socket_families(rel, text)
        for lineno, raw in enumerate(text.splitlines(), start=1):
            stripped = raw.strip()
            if not stripped or stripped.startswith(("#", ";", "[")) or "=" not in stripped:
                continue
            key = stripped.split("=", 1)[0].strip()
            min_ver = SYSTEMD_POST_249_DIRECTIVES.get(key)
            if min_ver is not None:
                fail(
                    f"{rel}:{lineno}: systemd directive {key!r} requires systemd {min_ver}+ "
                    "(incompatible with systemd 249)"
                )


def check_raw_socket_families(rel: str, text: str) -> None:
    """Require a positive address-family allowlist, not a reset or a denylist."""
    lines = [line.strip() for line in text.splitlines() if not line.lstrip().startswith(("#", ";"))]
    section = ""
    grants_raw = set()
    allowlists: dict[str, list[str]] = {}
    for line in "\n".join(lines).replace("\\\n", " ").splitlines():
        if line.startswith("["):
            section = line
            continue
        key, _, value = line.partition("=")
        key, value = key.strip(), value.strip().upper()
        if key in ("CapabilityBoundingSet", "AmbientCapabilities") and re.search(r"\bCAP_NET_RAW\b", value):
            grants_raw.add(section)
        if key == "RestrictAddressFamilies":
            allowlists.setdefault(section, []).append(value)
    for section in grants_raw:
        values = allowlists.get(section, [])
        if not values or any("AF_PACKET" in v or not re.fullmatch(r"AF_\w+(?:\s+AF_\w+)*", v) for v in values):
            fail(f"{rel}: CAP_NET_RAW requires a RestrictAddressFamilies= allowlist without AF_PACKET")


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


def check_chezmoidata_invariants(profiles: dict, tools: dict, downloads: dict, vpns: dict) -> None:
    bundles = tools["bundles"]
    for retired in ("secrets", "vault"):
        if retired in bundles:
            fail(f"tools.toml: legacy trust bundle {retired!r} must be retired in favor of crypto/keyring")

    # Profile schema & semantic invariants.
    for p_name, spec in profiles.items():
        for forbidden in ("sudo", "virtual", "trust", "hardware_providers", "alma", "mesh", "docs", "hostnamePattern"):
            if forbidden in spec:
                fail(f"profiles.{p_name}: forbidden field {forbidden!r}")
        for b in spec.get("bundles", []):
            if b not in bundles:
                fail(f"profiles.{p_name}: unknown bundle {b!r}")
            if b in ("alma", "mesh", "mesh-relay"):
                fail(f"profiles.{p_name}: {b} bundle is only allowed on concrete hosts")
        if "manageSystem" in spec and not isinstance(spec["manageSystem"], bool):
            fail(f"profiles.{p_name}.manageSystem must be a boolean")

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
        zathura_file = ROOT / "private_dot_config/dotfiles/themes/packs" / slug / "zathura"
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

    zathurarc = (ROOT / "private_dot_config/zathura/zathurarc").read_text(encoding="utf-8")
    settings = [line.strip() for line in zathurarc.splitlines() if line.strip().startswith(("include ", "set recolor"))]
    if settings != ["include ../dotfiles/themes/current/zathura", "set recolor false", "set recolor-keephue true"]:
        fail(f"unexpected Zathura theme or recolor settings: {settings}")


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

                resolved = (path.parent / target_path).resolve()
                # Also accept executable_ source-tree name for deployed skill scripts.
                alt_exec = resolved.parent / f"executable_{resolved.name}"
                if not resolved.exists() and not alt_exec.exists():
                    fail(f"{rel}:{lineno}: broken relative markdown link {raw_target!r}")


def check_public_repo_independence(tracked: list[tuple[str, str]]) -> None:
    def scan(rel: str, content: str, source: str) -> None:
        if match := PERSONAL_NAME_RE.search(content):
            line = content.count("\n", 0, match.start()) + 1
            fail(f"{rel}:{line}: personal identifier in public source ({source})")

    for _, rel in tracked:
        if PERSONAL_NAME_RE.search(rel):
            fail(f"{rel}: personal identifier in tracked path")
        staged = subprocess.check_output(["git", "cat-file", "blob", f":{rel}"], cwd=ROOT)
        scan(rel, staged.decode("utf-8", errors="replace"), "index")
        path = ROOT / rel
        if path.is_symlink():
            scan(rel, os.readlink(path), "working tree")
        elif path.is_file():
            scan(rel, path.read_text(encoding="utf-8", errors="replace"), "working tree")

    if (ROOT / ".chezmoidata/machines.toml").exists():
        fail(".chezmoidata/machines.toml was replaced by .chezmoidata/profiles.toml")
    if (ROOT / ".chezmoidata/hosts.toml").exists():
        fail(".chezmoidata/hosts.toml belongs in a private overlay, never the public repo")
    for toml_path in sorted((ROOT / ".chezmoidata").glob("*.toml")):
        doc = tomllib.loads(toml_path.read_text(encoding="utf-8"))
        if "hosts" in doc or "machines" in doc:
            fail(f"{toml_path.relative_to(ROOT)}: concrete hosts/machines belong in a private overlay")
    data = tomllib.loads((ROOT / ".chezmoidata/profiles.toml").read_text())
    expected_profiles = {
        "minimal": ["core"],
        "server": ["core", "dev", "agents", "research"],
        "desktop": ["core", "dev", "agents", "research", "desktop", "cjk"],
        "container": [],
    }
    profiles = data.get("profiles", {})
    if set(data) != {"profiles"} or profiles.keys() != expected_profiles.keys():
        fail("profiles.toml must contain only the four public profiles")
    for name, spec in profiles.items():
        if spec.get("bundles") != expected_profiles.get(name):
            fail(f"profiles.{name}: unexpected public bundles {spec.get('bundles')!r}")
        if spec.get("manageSystem", False) != (name == "desktop"):
            fail(f"profiles.{name}: unexpected manageSystem setting")
        for forbidden in ("sudo", "virtual", "trust", "hardware_providers", "alma", "mesh"):
            if forbidden in spec:
                fail(f"profiles.{name}: forbidden legacy field {forbidden!r}")
    secrets = tomllib.loads((ROOT / ".chezmoidata/secrets.toml").read_text())
    if secrets.get("secrets", {}).get("ageRecipient") != "":
        fail("public ageRecipient must be empty")


def check_rust_module_boundaries() -> None:
    """Prevent circular or personal-module imports between Rust domains."""
    ssh_cfg = (APP_SRC / "ssh_config.rs").read_text(encoding="utf-8")
    for match in re.finditer(r"\b(?:crate|super)\s*::\s*([A-Za-z_][A-Za-z0-9_]*)", ssh_cfg):
        if match.group(1) != "process":
            fail(f"app/src/ssh_config.rs must only depend on crate::process, found crate::{match.group(1)}")
    forbidden = {
        "mesh": ("vpn", "network"),
        "vpn": ("network",),
        "herdr": ("network",),
        "wg": ("vpn",),
    }
    for module, dependencies in forbidden.items():
        source = (APP_SRC / f"{module}.rs").read_text(encoding="utf-8")
        for dep in dependencies:
            if re.search(rf"\b(?:crate|super)\s*::\s*(?:\{{[^;]*?\b)?{dep}\b", source):
                fail(f"app/src/{module}.rs must not import crate::{dep}")

    for path in [
        *(APP_SRC / "upgrade").rglob("*.rs"),
        *(APP_SRC / f"{name}.rs" for name in ("vpn", "wg", "mesh", "alma", "herdr", "network", "host", "hardware_providers", "infra", "overlay")),
    ]:
        rel = path.relative_to(ROOT).as_posix()
        if "crate::doctor" in path.read_text(encoding="utf-8"):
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
            window = "\n".join(lines[idx:]).split(";", 1)[0]
            header_ctx = "\n".join(lines[max(0, idx - 8) : idx + 1])
            is_passive = (
                '"-G"' in window
                or '"-O"' in window
                or "fn run_ssh_passive" in header_ctx
            )
            if is_passive:
                for guard in ('.env("DOTFILES_PASSIVE_PROBE", "1")', '.env("DOTFILES_VPN_AUTO", "0")'):
                    if guard not in window:
                        fail(f"{rel}:{idx + 1}: passive ssh -G/-O call missing {guard}")


def check_config_jail_classification(tracked: list[tuple[str, str]], policy: dict) -> None:
    """Require each config entry (including individual dotfiles targets) to be explicitly classified in policy.toml."""
    jail = policy["jail"]
    secrets = policy["secrets"]
    exposed = set(jail.get("home_ro_dirs") or []) | set(jail.get("home_ro_files") or [])
    masked = set(secrets.get("masked_dirs") or []) | set(secrets.get("masked_files") or [])
    unexposed = set(policy["repo"].get("unexposed_config_dirs") or [])

    if ".config/dotfiles" in exposed:
        fail("classify individual .config/dotfiles entries, not the whole directory")
    overlap = sorted(exposed & (unexposed | masked))
    if overlap:
        fail(f"policy.toml classifies config path(s) as both exposed and unexposed: {overlap}")

    deployed_top: set[str] = set()
    for _mode, rel in tracked:
        target = chezmoi_source_rel_to_target(rel)
        if target is None or not target.startswith(".config/"):
            continue
        parts = Path(target).parts
        if len(parts) >= 2:
            depth = 3 if parts[1] == "dotfiles" else 2
            deployed_top.add("/".join(parts[:depth]))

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


def check_reconcile_route_invariants(mise_catalog: dict) -> None:
    """Verify every reconcile_on_change mise tool is registered in MISE_ROUTES and stays unidirectional."""
    runtime_dir = str(RUNTIME)
    prev_dont_write = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    added_path = False
    if runtime_dir not in sys.path:
        sys.path.insert(0, runtime_dir)
        added_path = True
    try:
        from reconcile.cli import FETCH_ROUTES, MISE_ROUTES
        from reconcile.common import ALL_DOMAINS
    finally:
        sys.dont_write_bytecode = prev_dont_write
        if added_path and runtime_dir in sys.path:
            sys.path.remove(runtime_dir)

    forbidden_hook_domains = {"system", "toolchain", "secrets", "overlay"}

    for tool_id, spec in sorted(mise_catalog.items()):
        if not isinstance(spec, dict) or not spec.get("reconcile_on_change"):
            continue
        if tool_id not in MISE_ROUTES or not MISE_ROUTES[tool_id]:
            fail(f"mise.{tool_id}: reconcile_on_change=true tool is missing from reconcile/cli.py MISE_ROUTES")

    for table_name, table in (("MISE_ROUTES", MISE_ROUTES), ("FETCH_ROUTES", FETCH_ROUTES)):
        for tool_id, targets in sorted(table.items()):
            if not targets:
                fail(f"reconcile/cli.py {table_name}[{tool_id!r}] has no route targets")
            for domain, _sub_filter in targets:
                if domain not in ALL_DOMAINS:
                    fail(f"reconcile/cli.py {table_name}[{tool_id!r}] routes to unknown domain {domain!r}")
                if domain in forbidden_hook_domains:
                    fail(
                        f"reconcile/cli.py {table_name}[{tool_id!r}] must not route hook to {domain!r} "
                        f"(forbidden: {sorted(forbidden_hook_domains)})"
                    )


def run_generic_invariants(
    tracked: list[tuple[str, str]],
    policy: dict,
    profiles: dict,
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
    check_sandbox_wrapper_isolation(tracked, tools, downloads, mise_catalog)
    check_reconcile_route_invariants(mise_catalog)
    check_encrypted_files_and_policy(tracked, policy)
    check_config_jail_classification(tracked, policy)
    check_system_invariants(tracked, tools["bundles"])
    check_rust_module_boundaries()
    check_rust_remote_shell_snippets()
    check_public_repo_independence(tracked)
    check_systemd_unit_compatibility(tracked)
    check_rust_passive_ssh_calls()
    check_dot_local_scripts(tracked)
    check_chezmoidata_invariants(profiles, tools, downloads, vpns)
    check_skills_and_agent_links()
    check_markdown_links(tracked)


def main() -> int:
    tracked = tracked_files_with_modes()
    policy = effective_policy(ROOT)
    profiles = tomllib.loads((ROOT / ".chezmoidata/profiles.toml").read_text(encoding="utf-8"))["profiles"]
    tools = tomllib.loads((ROOT / ".chezmoidata/tools.toml").read_text(encoding="utf-8"))
    downloads = tomllib.loads((ROOT / ".chezmoidata/downloads.toml").read_text(encoding="utf-8"))
    mise_catalog = tomllib.loads((ROOT / ".chezmoidata/mise.toml").read_text(encoding="utf-8")).get("mise", {})
    vpns = tomllib.loads((ROOT / ".chezmoidata/network.toml").read_text(encoding="utf-8")).get("vpns", {})

    run_generic_invariants(tracked, policy, profiles, tools, downloads, mise_catalog, vpns)

    if ERRORS:
        for err in ERRORS:
            print(f"repo-invariants: {err}", file=sys.stderr)
        return 1
    print("Repository structural, naming, encryption, system/, schema, skill, and link invariants passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
