"""Private chezmoi sources. Check all owners before applying either tier."""

from __future__ import annotations

import contextlib
import json
import os
import shutil
import stat
import tempfile
from pathlib import Path
from typing import Any

from .common import (
    ConfigError, DomainOutcome, ReconcileContext, age_key, atomic_write_text, ensure_private_dir,
    format_cmd_failure, run_cmd,
)
from .secrets import _inspect_identity_path, _parse_relative_identity


def attachment(ctx: ReconcileContext, recorded: bool = False) -> str:
    state = ctx.state_dir / "overlay/state.json"
    try:
        if state.parent.is_symlink():
            raise ConfigError("unsafe overlay state directory")
        try:
            st = state.lstat()
        except FileNotFoundError:
            pass
        else:
            if not stat.S_ISREG(st.st_mode) or stat.S_IMODE(st.st_mode) not in (0o400, 0o600) or st.st_uid != os.getuid():
                raise ConfigError("unsafe overlay state")
            with os.fdopen(os.open(state, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)) as f:
                if not os.path.samestat(st, os.fstat(f.fileno())) or st.st_size > 1024 * 1024:
                    raise ConfigError("unsafe overlay state")
                data = json.load(f)
            if not isinstance(data, dict) or type(data.get("schema_version")) is not int or data["schema_version"] != 1 or type(data.get("attached")) is not bool:
                raise ConfigError("invalid overlay state")
            recorded |= data["attached"]
    except (ValueError, OSError) as exc:
        raise ConfigError(f"{state}: {exc}") from exc

    if ctx.env.get("DOTFILES_OVERLAY_OFFLINE") == "1":
        return "offline"
    try:
        try:
            ctx.private.lstat()
        except FileNotFoundError:
            return "offline" if recorded or ctx.config.get("overlay_attached") else "unattached"
        if ctx.private.is_symlink() or not os.access(ctx.private, os.R_OK | os.X_OK):
            return "offline"
        entries = {p.name for p in ctx.private.iterdir()}
        if not entries.intersection({".git", "data", "shared", "personal", "system"}):
            return "offline"
        if "data" in entries:
            data_dir = ctx.private / "data"
            if data_dir.is_symlink() or not os.access(data_dir, os.R_OK | os.X_OK):
                return "offline"
            list(data_dir.iterdir())
        return "available"
    except OSError:
        return "offline"


def _preview_db(source, dest):
    try:
        meta = source.lstat()
    except FileNotFoundError:
        return
    if not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1 or meta.st_uid != os.getuid():
        raise ConfigError("unsafe overlay database")
    with os.fdopen(os.open(source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as src:
        if not os.path.samestat(meta, os.fstat(src.fileno())):
            raise ConfigError("overlay database changed")
        with os.fdopen(os.open(dest, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as dst:
            shutil.copyfileobj(src, dst)


def _command(ctx, tier, directory):
    key = age_key(ctx.config, tier)
    identity = _parse_relative_identity(key["ageIdentity"])
    if not identity:
        raise ConfigError("invalid age identity")
    ensure_private_dir(directory)
    if directory.is_symlink():
        raise ConfigError("unsafe overlay directory")
    directory.chmod(0o700)
    cfg, db = directory / f"{tier}.toml", directory / f"{tier}.boltdb"
    if db.is_symlink() or (db.exists() and (not db.is_file() or db.stat().st_nlink != 1)):
        raise ConfigError("unsafe overlay database")
    if db.exists():
        db.chmod(0o600)
    data = dict(target=ctx.target, host=str(ctx.config.get("host") or ""), profile=str(ctx.config.get("profile") or ""),
                trust=ctx.trust, bundles=ctx.bundles, manageSystem=bool(ctx.config.get("manage_system")),
                wg=bool(ctx.config.get("wg")), alma=bool(ctx.config.get("alma") or ctx.has_bundle("alma")),
                tunnels=ctx.config.get("tunnels") or [], vpns=ctx.config.get("vpns") or [])
    text = ('umask = 0o022\nencryption = "age"\nuseBuiltinAge = true\n[age]\n'
            f'identity = {json.dumps(str(ctx.home.joinpath(*identity)), ensure_ascii=False)}\n'
            f'recipient = {json.dumps(key["ageRecipient"])}\n[data]\n')
    atomic_write_text(cfg, text + ''.join(f"{k} = {json.dumps(v, ensure_ascii=False)}\n" for k, v in data.items()))
    return ["chezmoi", "--source", str(ctx.private / tier), "--destination", str(ctx.home), "--config", str(cfg),
            "--persistent-state", str(db), "--less-interactive", "--error-on-conflict"]


def _managed(ctx, cmd, include="files,symlinks", *, tier=None):
    exclude = "externals" if include == "scripts" else "externals,scripts"
    result = run_cmd([*cmd, "--no-tty", "managed", f"--include={include}", "--path-style=relative", f"--exclude={exclude}", "-0"], ctx.env)
    if result.returncode:
        if tier == "personal":
            raise ConfigError("personal managed failed")
        raise ConfigError(format_cmd_failure("chezmoi managed failed", result))
    return {Path(p) for p in result.stdout.rstrip("\0").split("\0") if p}


def _check_source(root):
    for path in root.iterdir():
        name = path.name
        while name.startswith(("create_", "encrypted_", "private_", "readonly_", "empty_", "executable_", "external_")):
            name = name.partition("_")[2]
        if path.is_symlink() or name.startswith(("exact_", "remove_", "run_", "modify_", ".chezmoiremove",
                                                  ".chezmoiscripts", ".chezmoiexternal", ".chezmoiroot")):
            raise ConfigError(f"unsafe overlay source: {path}")
        if path.is_dir():
            _check_source(path)


# Mirror app/src/jail/policy.rs::default_policy() so omitted policy.json allowlists
# never silently under-approximate what agent-jail actually mounts.
_DEFAULT_HOME_RO_DIRS = (
    ".pixi",
    ".local/share/mise",
    ".local/opt/dotfiles",
    ".local/bin",
    ".local/libexec/dotfiles",
    ".local/texlive",
    ".local/share/sheldon",
    ".local/share/pnpm",
    ".local/share/uv/python",
    ".local/share/uv/tools",
    ".local/share/nvim",
    ".cargo/bin",
    ".rustup",
    ".config/btop",
    ".config/dotfiles/themes",
    ".config/fzf",
    ".config/git",
    ".config/lazygit",
    ".config/mise",
    ".config/nvim",
    ".config/pixi",
    ".config/tex-fmt",
    ".config/tmux",
    ".config/sheldon",
    ".config/starship",
    ".config/yazi",
    ".sh_utils",
    ".agents",
    ".terminfo",
)
_DEFAULT_HOME_RO_FILES = (
    ".bashrc",
    ".zshenv",
    ".zshrc",
    ".profile",
    ".gitconfig",
    ".latexmkrc",
    ".dircolors",
    ".config/starship.toml",
    ".config/dotfiles/env.sh",
    ".config/dotfiles/context.json",
    ".config/dotfiles/policy.json",
)
_DEFAULT_COMMON_RW_DIRS = (
    ".cache",
    ".local/share/pnpm/store",
    ".cargo/registry",
    ".cargo/git",
    ".npm",
)
_DEFAULT_SSH_PUBLIC_DIRS = ("config.d",)
_DEFAULT_SSH_PUBLIC_NAMES = (
    "config",
    "known_hosts",
    "known_hosts.old",
    "authorized_keys",
    "authorized_keys2",
)
_DEFAULT_GH_AGENT_DIR = ".config/gh-agent"
_DEFAULT_AGENTS = {
    "claude": {"rw_dirs": (".claude",), "rw_files": (), "own_auth_files": (".claude/.credentials.json",)},
    "codex": {"rw_dirs": (".codex",), "rw_files": (), "own_auth_files": (".codex/auth.json",)},
    "agy": {"rw_dirs": (".gemini",), "rw_files": (), "own_auth_files": ()},
    "pi": {"rw_dirs": (".pi",), "rw_files": (), "own_auth_files": (".pi/agent/auth.json",)},
}


def _policy_str_list(
    table: dict[str, Any],
    key: str,
    default: tuple[str, ...],
    *,
    inherit_when_empty: bool = False,
    absolute: bool = False,
) -> list[str]:
    if key not in table:
        return list(default)
    val = table[key]
    if not isinstance(val, list):
        raise ConfigError(f"personal overlay found invalid policy.json field {key!r} (expected list of strings)")
    for item in val:
        if not isinstance(item, str) or not item or "\0" in item or ".." in item.split("/"):
            raise ConfigError(f"personal overlay found invalid policy.json entry in {key!r}: {item!r}")
        if not absolute and item.startswith("/"):
            raise ConfigError(f"personal overlay found absolute path in relative policy.json field {key!r}: {item!r}")
    if inherit_when_empty and not val:
        return list(default)
    # Preserve exact literal paths (never .strip()) to match Rust policy.rs semantics.
    return list(val)


def _load_effective_policy(ctx: ReconcileContext, public_cmd: list[str] | None = None) -> dict[str, Any]:
    """Load deployed policy.json fail-closed (rendering policy.json.tmpl in memory only for pre-apply dry-runs)."""
    policy_path = ctx.xdg_config / "dotfiles/policy.json"
    if policy_path.is_symlink():
        raise ConfigError(f"personal overlay refuses symlinked policy.json at {policy_path}")
    raw_text: str | None = None
    if policy_path.is_file():
        try:
            raw_text = policy_path.read_text(encoding="utf-8")
        except OSError as exc:
            raise ConfigError(f"personal overlay cannot read policy.json at {policy_path}: {exc}") from exc
    elif ctx.dry_run and public_cmd is not None:
        tmpl = Path(ctx.config["source_dir"]) / "private_dot_config/dotfiles/policy.json.tmpl"
        if tmpl.is_file():
            res = run_cmd([*public_cmd, "--no-tty", "execute-template", "-f", str(tmpl)], ctx.env)
            if res.returncode != 0:
                raise ConfigError("personal overlay failed to preview policy.json")
            raw_text = res.stdout
    if raw_text is None:
        raise ConfigError(f"personal overlay requires a deployed policy.json at {policy_path}")
    try:
        loaded = json.loads(raw_text)
    except json.JSONDecodeError as exc:
        raise ConfigError(f"personal overlay cannot parse policy.json at {policy_path}: {exc}") from exc
    if not isinstance(loaded, dict) or not isinstance(loaded.get("secrets"), dict) or not isinstance(loaded.get("jail"), dict):
        raise ConfigError(f"personal overlay found malformed policy.json at {policy_path}")
    return loaded


def _personal_jail_exposed_zones(
    ctx: ReconcileContext, public_cmd: list[str] | None = None
) -> tuple[set[Path], set[Path], set[Path]]:
    """Return (exposed_dirs, unconditional_exposed, masked_paths) derived fail-closed from policy.json."""
    loaded = _load_effective_policy(ctx, public_cmd)
    home_real = ctx.home.resolve()
    exposed_dirs: set[Path] = set()
    unconditional_exposed: set[Path] = set()
    own_auth_files: set[Path] = set()
    masked: set[Path] = set()

    def _add_exposed(target_set: set[Path], path: Path, *, unconditional: bool = False) -> None:
        target_set.add(path)
        if unconditional:
            unconditional_exposed.add(path)
        try:
            real = path.resolve()
            if real.is_relative_to(home_real):
                mapped = ctx.home / real.relative_to(home_real)
                target_set.add(mapped)
                # Any symlink alias target (or unconditional file/SSH mount) can be read directly
                # via the mountpoint even if the destination itself appears in masked_dirs/masked_files.
                if unconditional or mapped != path:
                    unconditional_exposed.add(mapped)
        except OSError:
            pass

    _add_exposed(exposed_dirs, ctx.home / ".agents")

    sec = loaded["secrets"]
    for key in ("masked_dirs", "masked_files"):
        for rel in _policy_str_list(sec, key, ()):
            masked.add(ctx.home / rel)
    for d in _policy_str_list(sec, "ssh_public_dirs", _DEFAULT_SSH_PUBLIC_DIRS, inherit_when_empty=True):
        _add_exposed(exposed_dirs, ctx.home / ".ssh" / d, unconditional=True)
    for name in _policy_str_list(sec, "ssh_public_names", _DEFAULT_SSH_PUBLIC_NAMES, inherit_when_empty=True):
        _add_exposed(unconditional_exposed, ctx.home / ".ssh" / name, unconditional=True)
    ssh_dir = ctx.home / ".ssh"
    if ssh_dir.is_dir():
        with contextlib.suppress(OSError):
            for entry in ssh_dir.iterdir():
                if entry.name.endswith(".pub"):
                    _add_exposed(unconditional_exposed, entry, unconditional=True)

    jail = loaded["jail"]
    if "gh_agent_dir" in jail:
        gh_agent_dir = jail["gh_agent_dir"]
        if (
            not isinstance(gh_agent_dir, str)
            or not gh_agent_dir
            or "\0" in gh_agent_dir
            or gh_agent_dir.startswith("/")
            or ".." in gh_agent_dir.split("/")
        ):
            raise ConfigError("personal overlay found invalid policy.json field 'gh_agent_dir'")
        _add_exposed(exposed_dirs, ctx.home / gh_agent_dir)
    else:
        _add_exposed(exposed_dirs, ctx.home / _DEFAULT_GH_AGENT_DIR)

    for rel in _policy_str_list(jail, "home_ro_dirs", _DEFAULT_HOME_RO_DIRS):
        _add_exposed(exposed_dirs, ctx.home / rel)
    for rel in _policy_str_list(jail, "common_rw_dirs", _DEFAULT_COMMON_RW_DIRS):
        _add_exposed(exposed_dirs, ctx.home / rel)
    for rel in _policy_str_list(jail, "home_ro_files", _DEFAULT_HOME_RO_FILES):
        _add_exposed(unconditional_exposed, ctx.home / rel, unconditional=True)

    for raw in _policy_str_list(jail, "machine_rw_dirs", (), absolute=True):
        cand = (ctx.home / raw[2:]) if raw.startswith("~/") else Path(raw)
        cand_abs = Path(os.path.abspath(cand))
        if cand_abs.is_relative_to(ctx.home):
            exposed_dirs.add(cand_abs)
        # Always resolve symlinks (even home-local symlinks!) to match jail/plan.rs::canonicalize().
        cand_real = cand_abs.resolve()
        if cand_real.is_relative_to(home_real):
            mapped = ctx.home / cand_real.relative_to(home_real)
            exposed_dirs.add(mapped)
            if mapped != cand_abs:
                unconditional_exposed.add(mapped)

    if "agents" in jail:
        agents = jail["agents"]
        if not isinstance(agents, dict) or any(not isinstance(k, str) or not isinstance(v, dict) for k, v in agents.items()):
            raise ConfigError("personal overlay found invalid policy.json field 'agents'")
    else:
        agents = {}
    for default_spec in _DEFAULT_AGENTS.values():
        for rel in default_spec["rw_dirs"]:
            _add_exposed(exposed_dirs, ctx.home / rel)
        for rel in default_spec["own_auth_files"]:
            auth_path = ctx.home / rel
            own_auth_files.add(auth_path)
            _add_exposed(unconditional_exposed, auth_path, unconditional=True)
    for spec in agents.values():
        for rel in _policy_str_list(spec, "rw_dirs", ()):
            _add_exposed(exposed_dirs, ctx.home / rel)
        for rel in _policy_str_list(spec, "rw_files", ()):
            _add_exposed(unconditional_exposed, ctx.home / rel, unconditional=True)
        for rel in _policy_str_list(spec, "own_auth_files", ()):
            auth_path = ctx.home / rel
            own_auth_files.add(auth_path)
            _add_exposed(unconditional_exposed, auth_path, unconditional=True)
    # Agent own_auth_files are intentionally unmasked when that agent runs; never treat them as safe masks.
    masked -= own_auth_files
    return exposed_dirs, unconditional_exposed, masked


def _preflight(ctx, temp, adding=None, targets=(), *, personal_paths=None):
    public = ["chezmoi", "-S", ctx.config["source_dir"]]
    if ctx.dry_run and (config := ctx.env.get("DOTFILES_PREVIEW_CONFIG")):
        public.extend(["--config", config])
    if adding == "shared":
        public.extend(["--override-data", '{"overlay":{"shared":true}}'])
    claimed = _managed(ctx, public)
    protected = {ctx.home / ".secrets", ctx.private, ctx.state_dir, ctx.home / ".local/state/dotfiles"}
    for config in (ctx.xdg_config, ctx.home / ".config"):
        protected.update(config / p for p in ("chezmoi", "dotfiles/alma", "rbw", "sops"))
        protected.update(config / "dotfiles" / f for f in ("policy.json", "context.json", "reconcile.json", "fleet.json", "local.toml"))
    for data in (ctx.xdg_data, ctx.home / ".local/share"):
        protected.update(data / p for p in ("dotfiles-private", "dotfiles/wg", "dotfiles/alma", "rbw"))
    protected.update((ctx.xdg_cache / "rbw", ctx.home / ".cache/rbw"))
    protected.update(ctx.home / age_key(ctx.config, t)["ageIdentity"] for t in ("shared", "personal"))
    personal_zones: tuple[set[Path], set[Path], set[Path]] | None = None
    existing, directories = set(), set()
    for tier in ("shared", "personal"):
        root = ctx.private / tier
        if root.is_symlink():
            raise ConfigError("symlinked tier")
        leaves, dirs = set(), set()
        if root.exists():
            _check_source(root)
            cmd = _command(ctx, tier, temp)
            if _managed(ctx, cmd, "scripts", tier=tier):
                raise ConfigError(f"scripts forbidden in {tier} overlay")
            dirs = _managed(ctx, cmd, "dirs", tier=tier)
            leaves = _managed(ctx, cmd, tier=tier)
            if tier == "personal" and personal_paths is not None:
                personal_paths.update(map(str, leaves | dirs))
        elif tier != adding:
            continue
        if tier == adding:
            existing = leaves.copy()
            for target in targets:
                path = Path(target).absolute()
                if any(p.is_symlink() for p in path.parents if p.is_relative_to(ctx.home)):
                    raise ConfigError("symlinked target parent")
                path = Path(os.path.abspath(path))
                if path.is_symlink() or (path.exists() and not path.is_file()):
                    raise ConfigError("add individual regular files only")
                leaves.add(path.relative_to(ctx.home))
        if tier == "personal" and (leaves or dirs) and personal_zones is None:
            personal_zones = _personal_jail_exposed_zones(ctx, public)
        zones = {ctx.home / ".agents"} if tier == "personal" else {ctx.home / ".local/share/dotfiles/personal", ctx.xdg_data / "dotfiles/personal"}
        parents = directories | {p for leaf in claimed for p in leaf.parents}
        for leaf in leaves | dirs:
            path = ctx.home / leaf
            if (leaf.is_absolute() or ".." in leaf.parts or str(leaf).startswith(".ssh/id_")
                    or any(path.is_relative_to(p) or (leaf in leaves and p.is_relative_to(path)) for p in protected | zones)
                    or any(p.is_symlink() for p in path.parents if p != ctx.home and p.is_relative_to(ctx.home))):
                raise ConfigError(f"forbidden {tier} target: {leaf}")
            if tier == "personal" and personal_zones is not None:
                exposed_dirs, unconditional_exposed, masked_paths = personal_zones
                is_ssh_pub = len(leaf.parts) == 2 and leaf.parts[0] == ".ssh" and leaf.parts[1].endswith(".pub")
                is_masked = any(path == m or path.is_relative_to(m) for m in masked_paths)
                if (
                    is_ssh_pub
                    or any(path == u or path.is_relative_to(u) for u in unconditional_exposed)
                    or (not is_masked and any(path == d or path.is_relative_to(d) for d in exposed_dirs))
                ):
                    if leaf in leaves:
                        raise ConfigError(f"forbidden personal target exposed to agent-jail: {leaf}")
            if leaf in claimed or (leaf in leaves and leaf in parents) or claimed.intersection(leaf.parents):
                raise ConfigError(f"conflicting {tier} target: {leaf}")
        directories.update(dirs)
        claimed.update(leaves)
    return existing


def prepare_overlay(ctx, tier, targets):
    """Share native flags, ownership and tier config with interactive Rust callers."""
    if (ctx.env.get("DOTFILES_AGENT_JAIL") == "1" or attachment(ctx) != "available" or tier not in ("shared", "personal")
            or ctx.trust == "public" or (tier == "personal" and ctx.trust != tier)):
        raise ConfigError("private overlay unavailable or unauthorized")
    root = ctx.private / tier
    with tempfile.TemporaryDirectory() as tmp:
        managed = _preflight(ctx, Path(tmp), tier if targets else None, targets)
    if targets:
        root.mkdir(mode=0o700, exist_ok=True)
    return _command(ctx, tier, ctx.state_dir / "overlay")[1:], [str(ctx.home / path) for path in managed]


def reconcile_overlay(ctx: ReconcileContext) -> DomainOutcome:
    try:
        state = attachment(ctx)
        if ctx.trust == "public" or state == "unattached":
            return DomainOutcome("overlay", summary="not selected", reason="not_selected")
        if ctx.trigger == "chezmoi":
            return DomainOutcome("overlay", "deferred", "sync required", "sync_required", "Run dotfiles sync")
        if state == "offline":
            return DomainOutcome("overlay", "deferred", "overlay unavailable", "overlay_unavailable", "Run dotfiles sync")
        result = DomainOutcome("overlay", summary="up to date")
        ready = []
        for tier in ("shared", "personal") if ctx.trust == "personal" else ("shared",):
            root = ctx.private / tier
            if root.is_symlink():
                raise ConfigError("symlinked tier")
            if not root.exists() or not any(root.iterdir()):
                continue
            key = age_key(ctx.config, tier)
            parts = _parse_relative_identity(key["ageIdentity"])
            if not parts:
                raise ConfigError(f"invalid {tier} identity path")
            error, status = _inspect_identity_path(ctx, parts)
            if error:
                raise ConfigError(f"unsafe {tier} identity")
            if status == "present" and stat.S_IMODE(ctx.home.joinpath(*parts).lstat().st_mode) not in (0o600, 0o400):
                raise ConfigError(f"unsafe {tier} identity permissions")
            if not key["ageRecipient"] or status != "present":
                result = DomainOutcome("overlay", "deferred", f"{tier} key missing or unsafe", f"{tier}_key_missing", "Run dotfiles sync")
                continue
            ready.append(tier)
        with tempfile.TemporaryDirectory() as tmp:
            personal_paths: set[str] = set()
            _preflight(ctx, Path(tmp) / "scan", personal_paths=personal_paths)
            state_dir = ctx.state_dir / "overlay"
            for tier in ready:
                if ctx.dry_run:
                    db = f"{tier}.boltdb"
                    _preview_db(state_dir / db, Path(tmp) / db)
                cmd = _command(ctx, tier, Path(tmp) if ctx.dry_run else state_dir)
                personal = tier == "personal"
                actions = ["apply", "verify"]
                if ctx.dry_run:
                    actions = ["apply", "status"] if personal else ["apply"]
                for action in actions:
                    args = [*cmd, "--no-tty", action, "--exclude=externals,scripts"]
                    if ctx.dry_run and action == "apply":
                        args.append("--dry-run")
                        if not personal:
                            args.append("--verbose")
                    res = run_cmd(args, ctx.env)
                    if res.returncode:
                        if personal:
                            raise ConfigError(f"personal {action} failed (exit {res.returncode})")
                        raise ConfigError(format_cmd_failure(f"{tier} {action} failed", res))
                    # Even failed templates and successful dry-run diffs can contain
                    # plaintext. Only report status codes for preflighted paths.
                    if action == "status":
                        for line in res.stdout.splitlines():
                            if (line[2:3] == " " and all(c in " ADM" for c in line[:2])
                                    and line[3:] in personal_paths):
                                ctx.log(line)
                    elif ctx.dry_run and not personal and res.stdout.strip():
                        ctx.log(res.stdout.rstrip())
                result.actions.append(f"apply {tier}")
        return result
    except (OSError, ValueError) as exc:
        return DomainOutcome("overlay", "error", str(exc), "overlay_failed", issues=[str(exc)])
