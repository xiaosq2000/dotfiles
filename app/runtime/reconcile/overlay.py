"""Private chezmoi sources. Check all owners before applying either tier."""

import json
import os
import shutil
import stat
import tempfile
from pathlib import Path

from .common import ConfigError, DomainOutcome, ReconcileContext, age_key, atomic_write_text, format_cmd_failure, run_cmd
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
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    if directory.is_symlink():
        raise ConfigError("unsafe overlay directory")
    directory.chmod(0o700)
    cfg, db = directory / f"{tier}.toml", directory / f"{tier}.boltdb"
    if db.is_symlink() or (db.exists() and (not db.is_file() or db.stat().st_nlink != 1)):
        raise ConfigError("unsafe overlay database")
    if db.exists():
        db.chmod(0o600)
    data = dict(machine=ctx.machine, trust=ctx.trust, bundles=ctx.bundles, sudo=bool(ctx.config.get("sudo")),
                manageSystem=bool(ctx.config.get("manage_system")), wg=bool(ctx.config.get("wg")),
                alma=bool(ctx.config.get("alma")), tunnels=ctx.config.get("tunnels") or [], vpns=ctx.config.get("vpns") or [])
    text = ('umask = 0o022\nencryption = "age"\nuseBuiltinAge = true\n[age]\n'
            f'identity = {json.dumps(str(ctx.home.joinpath(*identity)), ensure_ascii=False)}\n'
            f'recipient = {json.dumps(key["ageRecipient"])}\n[data]\n')
    atomic_write_text(cfg, text + ''.join(f"{k} = {json.dumps(v, ensure_ascii=False)}\n" for k, v in data.items()))
    return ["chezmoi", "--source", str(ctx.private / tier), "--destination", str(ctx.home), "--config", str(cfg),
            "--persistent-state", str(db), "--less-interactive", "--error-on-conflict"]


def _managed(ctx, cmd, include="files,symlinks"):
    exclude = "externals" if include == "scripts" else "externals,scripts"
    result = run_cmd([*cmd, "--no-tty", "managed", f"--include={include}", "--path-style=relative", f"--exclude={exclude}", "-0"], ctx.env)
    if result.returncode:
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


def _preflight(ctx, temp, adding=None, targets=()):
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
    existing, directories = set(), set()
    for tier in ("shared", "personal"):
        root = ctx.private / tier
        if root.is_symlink():
            raise ConfigError("symlinked tier")
        leaves, dirs = set(), set()
        if root.exists():
            _check_source(root)
            cmd = _command(ctx, tier, temp)
            if _managed(ctx, cmd, "scripts"):
                raise ConfigError(f"scripts forbidden in {tier} overlay")
            dirs = _managed(ctx, cmd, "dirs")
            leaves = _managed(ctx, cmd)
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
        zones = {ctx.home / ".agents"} if tier == "personal" else {ctx.home / ".local/share/dotfiles/personal", ctx.xdg_data / "dotfiles/personal"}
        parents = directories | {p for leaf in claimed for p in leaf.parents}
        for leaf in leaves | dirs:
            path = ctx.home / leaf
            if (leaf.is_absolute() or ".." in leaf.parts or str(leaf).startswith(".ssh/id_")
                    or any(path.is_relative_to(p) or (leaf in leaves and p.is_relative_to(path)) for p in protected | zones)
                    or any(p.is_symlink() for p in path.parents if p != ctx.home and p.is_relative_to(ctx.home))):
                raise ConfigError(f"forbidden {tier} target: {leaf}")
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
            _preflight(ctx, Path(tmp) / "scan")
            state_dir = ctx.state_dir / "overlay"
            for tier in ready:
                if ctx.dry_run:
                    db = f"{tier}.boltdb"
                    _preview_db(state_dir / db, Path(tmp) / db)
                cmd = _command(ctx, tier, Path(tmp) if ctx.dry_run else state_dir)
                for action in (["apply"] if ctx.dry_run else ["apply", "verify"]):
                    args = [*cmd, "--no-tty", action, "--exclude=externals,scripts"]
                    if ctx.dry_run:
                        args.extend(["--dry-run", "--verbose"])
                    res = run_cmd(args, ctx.env)
                    if res.returncode:
                        raise ConfigError(format_cmd_failure(f"{tier} {action} failed", res))
                    if ctx.dry_run and res.stdout.strip():
                        ctx.log(res.stdout.rstrip())
                result.actions.append(f"apply {tier}")
        return result
    except (OSError, ValueError) as exc:
        return DomainOutcome("overlay", "error", str(exc), "overlay_failed", issues=[str(exc)])
