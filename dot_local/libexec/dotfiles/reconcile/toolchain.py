"""Toolchain domain: rattler cache, pixi, mise, sheldon, dotfiles-fetch, and pi packages."""

from __future__ import annotations

import contextlib
import datetime
import json
import os
from pathlib import Path
import shutil

from .common import DomainOutcome, ReconcileContext, resolve_tool, run_cmd


def _reconcile_pixi_cache(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> bool:
    pixi_cfg = ctx.config.get("pixi") or {}
    cache_dir_raw = str(pixi_cfg.get("cacheDir") or "").strip()
    if not cache_dir_raw:
        return True
    cache_dir = Path(cache_dir_raw)
    link = ctx.xdg_cache / "rattler"
    if link.is_symlink() and os.readlink(link) == cache_dir_raw:
        return True

    if ctx.dry_run:
        actions.append(f"pixi-cache: {link} -> {cache_dir_raw}")
        return True

    try:
        cache_dir.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        msg = f"pixi-cache: cannot create {cache_dir_raw} ({exc})"
        ctx.warn(msg)
        issues.append(msg)
        return False

    link.parent.mkdir(parents=True, exist_ok=True)
    if link.is_symlink():
        old = os.readlink(link)
        ctx.log(f"pixi-cache: repointing {link} from {old} to {cache_dir_raw}")
        link.unlink()
    elif link.is_dir():
        ts = datetime.datetime.now().strftime("%Y%m%d%H%M%S")
        aside = link.with_name(f"{link.name}.relocated-{ts}")
        link.rename(aside)
        ctx.log(f"pixi-cache: moved existing cache aside to {aside}")
    elif link.exists():
        msg = f"pixi-cache: {link} exists and is neither a directory nor a link"
        ctx.warn(msg)
        issues.append(msg)
        return False

    link.symlink_to(cache_dir_raw)
    actions.append(f"pixi-cache: {link} -> {cache_dir_raw}")
    ctx.log(f"pixi-cache: {link} -> {cache_dir_raw}")
    return True


def _reconcile_pixi(
    ctx: ReconcileContext,
    prev_digests: dict[str, str],
    prev_ok: bool,
    digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> tuple[bool, bool]:
    selection = ctx.config.get("selection") or {}
    packages = selection.get("packages") or []
    if not packages:
        return True, False

    pixi_home = Path(ctx.env.get("PIXI_HOME") or (ctx.home / ".pixi"))
    manifest = pixi_home / "manifests/pixi-global.toml"
    pixi_bin = resolve_tool("pixi", ctx.env, ctx.home)
    digest_changed = prev_digests.get("pixi_global") != digests.get("pixi_global")
    if pixi_bin and not digest_changed and prev_ok:
        return True, False

    if ctx.dry_run:
        actions.append("pixi global sync")
        return True, False

    if not pixi_bin:
        ctx.log("pixi: installing pixi bootstrap binary...")
        inst_env = {**ctx.env, "PIXI_NO_PATH_UPDATE": "1"}
        res = run_cmd(
            ["sh", "-c", "curl -fsSL https://pixi.sh/install.sh | sh"],
            env=inst_env,
            capture=not ctx.verbose,
        )
        if res.returncode != 0:
            msg = f"pixi bootstrap failed: {(res.stderr or res.stdout).strip()}"
            ctx.warn(msg)
            issues.append(msg)
            return False, False
        pixi_bin = resolve_tool("pixi", ctx.env, ctx.home)
        if not pixi_bin:
            msg = "pixi installation completed but binary not found on PATH"
            ctx.warn(msg)
            issues.append(msg)
            return False, False

    if not manifest.is_file():
        msg = f"pixi global manifest not found at {manifest}"
        ctx.warn(msg)
        issues.append(msg)
        return False, False

    manifest_text = manifest.read_text(encoding="utf-8")
    if (pixi_home / "bin/chezmoi").is_file() and "[envs.chezmoi]" not in manifest_text:
        msg = "refusing pixi global sync: chezmoi is installed via pixi but absent from manifest"
        ctx.warn(msg)
        issues.append(msg)
        return False, False

    ctx.log(f"pixi: syncing global tools from {manifest}")
    res = run_cmd([pixi_bin, "global", "sync"], env=ctx.env, capture=not ctx.verbose)
    if res.returncode != 0:
        msg = f"pixi global sync failed: {(res.stderr or res.stdout).strip()}"
        ctx.warn(msg)
        issues.append(msg)
        return False, False
    actions.append("pixi global sync")
    return True, True


def _reconcile_mise(
    ctx: ReconcileContext,
    prev_digests: dict[str, str],
    prev_ok: bool,
    digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> tuple[bool, bool]:
    selection = ctx.config.get("selection") or {}
    selected_mise = selection.get("mise") or []
    if not selected_mise:
        return True, False

    mise_bins = ctx.config.get("mise_bins") or {}
    shims_dir = ctx.home / ".local/share/mise/shims"
    missing_shims = [
        tool_id
        for tool_id in selected_mise
        if not (shims_dir / str(mise_bins.get(tool_id) or tool_id)).exists()
    ]
    digest_changed = prev_digests.get("mise_config") != digests.get("mise_config")
    if not digest_changed and not missing_shims and prev_ok:
        return True, False

    if ctx.dry_run:
        actions.append("mise install && prune && reshim")
        return True, False

    mise_bin = resolve_tool("mise", ctx.env, ctx.home)
    if not mise_bin:
        msg = "mise not found; retry after pixi installs mise"
        ctx.warn(f"mise: {msg}")
        issues.append(msg)
        return False, False

    mise_env = {**ctx.env, "MISE_YES": "1", "DOTFILES_RECONCILE_ACTIVE": "1"}
    if not mise_env.get("GITHUB_TOKEN") and not mise_env.get("GH_TOKEN"):
        gh = resolve_tool("gh", mise_env, ctx.home)
        if gh:
            tok = run_cmd([gh, "auth", "token"], env=mise_env, timeout=5)
            if tok.returncode == 0 and tok.stdout.strip():
                mise_env["GITHUB_TOKEN"] = tok.stdout.strip()

    ctx.log(f"mise: syncing tools from {ctx.xdg_config / 'mise/config.toml'}")
    res = run_cmd([mise_bin, "install"], env=mise_env, cwd=ctx.home, capture=not ctx.verbose)
    if res.returncode != 0:
        msg = f"mise install failed: {(res.stderr or res.stdout).strip()}"
        ctx.warn(msg)
        issues.append(msg)
        return False, False

    prune = run_cmd([mise_bin, "prune", "--yes"], env=mise_env, cwd=ctx.home, capture=not ctx.verbose)
    if prune.returncode != 0:
        ctx.warn("mise: warning: prune failed")

    missing_after = run_cmd(
        [mise_bin, "ls", "--global", "--missing", "--no-header"],
        env=mise_env,
        cwd=ctx.home,
    )
    if missing_after.returncode == 0 and missing_after.stdout.strip():
        retry = run_cmd([mise_bin, "install"], env=mise_env, cwd=ctx.home, capture=not ctx.verbose)
        if retry.returncode != 0:
            ctx.warn("mise: warning: post-prune install failed")

    reshim = run_cmd([mise_bin, "reshim"], env=mise_env, cwd=ctx.home, capture=not ctx.verbose)
    if reshim.returncode != 0:
        ctx.warn("mise: warning: reshim failed")

    actions.append("mise install && reshim")
    return True, True


def _reconcile_sheldon(
    ctx: ReconcileContext,
    prev_digests: dict[str, str],
    prev_ok: bool,
    digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> tuple[bool, bool]:
    selection = ctx.config.get("selection") or {}
    if "sheldon" not in (selection.get("mise") or []):
        return True, False

    lock_path = ctx.xdg_data / "sheldon/plugins.lock"
    digest_changed = prev_digests.get("sheldon_plugins") != digests.get("sheldon_plugins")
    if lock_path.is_file() and not digest_changed and prev_ok:
        return True, False

    if ctx.dry_run:
        actions.append("sheldon --non-interactive lock")
        return True, False

    sheldon_bin = resolve_tool("sheldon", ctx.env, ctx.home)
    if not sheldon_bin:
        msg = "sheldon not found; retry after mise installs sheldon"
        ctx.warn(f"sheldon: {msg}")
        issues.append(msg)
        return False, False

    ctx.log(f"sheldon: locking zsh plugins from {ctx.xdg_config / 'sheldon/plugins.toml'}")
    res = run_cmd(
        [sheldon_bin, "--non-interactive", "lock"],
        env=ctx.env,
        capture=not ctx.verbose,
    )
    if res.returncode != 0:
        msg = f"sheldon lock failed: {(res.stderr or res.stdout).strip()}"
        ctx.warn(msg)
        issues.append(msg)
        return False, False
    actions.append("sheldon lock")
    return True, True


def _cleanup_shadow_fetch_bins(ctx: ReconcileContext, actions: list[str]) -> None:
    """Remove stale symlinks in ~/.local/opt/dotfiles/bin once their replacement mise shim exists."""
    bin_dir = ctx.home / ".local/opt/dotfiles/bin"
    shims_dir = ctx.home / ".local/share/mise/shims"
    if not bin_dir.is_dir():
        return
    mise_bins = ctx.config.get("mise_bins") or {}
    selected_mise_bins = {str(v) for v in mise_bins.values()}
    selection = ctx.config.get("selection") or {}
    selected_downloads = set(selection.get("downloads") or [])
    for entry in sorted(bin_dir.iterdir()):
        if entry.name not in selected_mise_bins:
            continue
        if not (shims_dir / entry.name).exists():
            continue
        if entry.is_symlink():
            target = os.readlink(entry)
            # Only remove stale links pointing inside ~/.local/opt/dotfiles/<unselected-id>/...
            parts = Path(target).parts
            owner = parts[1] if len(parts) >= 2 and parts[0] == ".." else None
            if owner and owner not in selected_downloads:
                if ctx.dry_run:
                    actions.append(f"remove stale shadow symlink {entry}")
                else:
                    with contextlib.suppress(OSError):
                        entry.unlink()
                    actions.append(f"removed stale shadow symlink {entry.name}")


def _fetch_would_drop_uninstalled_mise_tools(ctx: ReconcileContext) -> list[str]:
    """Return migrated download IDs whose replacement mise shim is not yet installed."""
    lock_path = ctx.state_dir / "downloads.lock.json"
    if not lock_path.is_file():
        return []
    try:
        lock = json.loads(lock_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return []
    resources = lock.get("resources") if isinstance(lock, dict) else None
    if not isinstance(resources, dict):
        return []
    selection = ctx.config.get("selection") or {}
    selected_downloads = set(selection.get("downloads") or [])
    mise_bins = ctx.config.get("mise_bins") or {}
    shims_dir = ctx.home / ".local/share/mise/shims"
    blocked: list[str] = []
    for dl_id in resources:
        if dl_id in selected_downloads:
            continue
        if dl_id in mise_bins:
            bname = str(mise_bins[dl_id] or dl_id)
            if not (shims_dir / bname).exists():
                blocked.append(str(dl_id))
    return sorted(blocked)


def _reconcile_fetch(
    ctx: ReconcileContext,
    prev_digests: dict[str, str],
    prev_ok: bool,
    digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> tuple[bool, bool]:
    if ctx.no_externals:
        return True, False
    selection = ctx.config.get("selection") or {}
    downloads = selection.get("downloads") or []
    lock_path = ctx.state_dir / "downloads.lock.json"
    if not downloads and not lock_path.is_file():
        _cleanup_shadow_fetch_bins(ctx, actions)
        return True, False

    digest_changed = prev_digests.get("downloads") != digests.get("downloads")
    if not digest_changed and prev_ok:
        _cleanup_shadow_fetch_bins(ctx, actions)
        return True, False

    if ctx.dry_run:
        actions.append("dotfiles-fetch sync")
        return True, False

    fetch_bin = ctx.home / ".local/libexec/dotfiles/dotfiles-fetch"
    if not fetch_bin.is_file():
        msg = f"dotfiles-fetch not found at {fetch_bin}"
        ctx.warn(f"downloads: {msg}")
        issues.append(msg)
        return False, False

    fetch_env = {**ctx.env, "DOTFILES_RECONCILE_ACTIVE": "1"}
    res = run_cmd([shutil.which("python3") or "python3", str(fetch_bin), "sync"], env=fetch_env, capture=not ctx.verbose)
    _cleanup_shadow_fetch_bins(ctx, actions)
    if res.returncode != 0:
        msg = f"dotfiles-fetch sync failed: {(res.stderr or res.stdout).strip()}"
        ctx.warn(msg)
        issues.append(msg)
        return False, False
    actions.append("dotfiles-fetch sync")
    return True, True


def _reconcile_pi_packages(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> bool:
    if not ctx.has_bundle("dev"):
        return True
    wanted = [str(p) for p in (ctx.config.get("pi_packages") or []) if p]
    if not wanted:
        return True

    agent_dir = ctx.home / ".pi/agent"
    settings_path = agent_dir / "settings.json"
    pi_shim = ctx.home / ".local/share/mise/shims/pi"
    pi_bin = str(pi_shim) if (pi_shim.is_file() and os.access(pi_shim, os.X_OK)) else None

    try:
        settings = json.loads(settings_path.read_text(encoding="utf-8"))
        configured = settings["packages"]
        if not isinstance(configured, list):
            raise ValueError("packages must be an array")
    except (OSError, ValueError, KeyError, TypeError):
        ctx.warn("pi packages: settings unavailable or invalid, installation skipped")
        return True

    pending: list[str] = []
    for name in wanted:
        source = f"npm:{name}"
        if source not in configured:
            ctx.warn(f"pi packages: shared declaration absent for {name}, installation skipped")
            continue
        manifest = agent_dir / "npm/node_modules" / name / "package.json"
        try:
            installed = json.loads(manifest.read_text(encoding="utf-8"))
            if isinstance(installed, dict) and installed.get("name") == name:
                continue
        except (OSError, ValueError, AttributeError):
            pass
        pending.append(source)

    if not pending:
        return True

    if ctx.dry_run:
        for source in pending:
            actions.append(f"pi install {source}")
        return True

    if pi_bin is None or not (
        resolve_tool("node", ctx.env, ctx.home) and resolve_tool("npm", ctx.env, ctx.home)
    ):
        ctx.warn("pi packages: managed Pi or Node/npm missing, installation skipped")
        return False

    pi_env = {
        **ctx.env,
        "PI_CODING_AGENT_DIR": str(agent_dir),
        "PI_TELEMETRY": "0",
    }
    all_ok = True
    for source in pending:
        ctx.log(f"pi packages: installing {source}")
        try:
            res = run_cmd([pi_bin, "install", source], env=pi_env, cwd=ctx.home, timeout=180)
        except Exception as exc:
            msg = f"pi packages: installation failed for {source} ({exc})"
            ctx.warn(msg)
            issues.append(msg)
            all_ok = False
            continue
        if res.returncode != 0:
            msg = f"pi packages: installation failed for {source}"
            ctx.warn(msg)
            issues.append(msg)
            all_ok = False
        else:
            actions.append(f"pi install {source}")
    return all_ok


def reconcile_toolchain(ctx: ReconcileContext, prev_entry: dict | None = None) -> DomainOutcome:
    """Reconcile rattler cache, pixi, mise, sheldon, downloads, and pi packages."""
    prev_state = (prev_entry or {}).get("state") or {}
    prev_digests = prev_state.get("digests") if isinstance(prev_state.get("digests"), dict) else {}
    prev_ok = (prev_entry or {}).get("status") == "ok"
    digests = ctx.config.get("digests") or {}

    actions: list[str] = []
    issues: list[str] = []
    new_digests = dict(prev_digests)

    cache_ok = _reconcile_pixi_cache(ctx, actions, issues)
    pixi_ok, pixi_ran = _reconcile_pixi(ctx, prev_digests, prev_ok, digests, actions, issues)
    if pixi_ok and digests.get("pixi_global"):
        new_digests["pixi_global"] = digests["pixi_global"]

    mise_ok, mise_ran = _reconcile_mise(ctx, prev_digests, prev_ok, digests, actions, issues)
    if mise_ok and digests.get("mise_config"):
        new_digests["mise_config"] = digests["mise_config"]

    sheldon_ok, _ = _reconcile_sheldon(ctx, prev_digests, prev_ok, digests, actions, issues)
    if sheldon_ok and digests.get("sheldon_plugins"):
        new_digests["sheldon_plugins"] = digests["sheldon_plugins"]

    blocked_migrations = [] if mise_ok else _fetch_would_drop_uninstalled_mise_tools(ctx)
    if blocked_migrations:
        msg = f"downloads: deferred fetch sync until mise installs migrated tool(s): {', '.join(blocked_migrations)}"
        ctx.warn(msg)
        issues.append(msg)
        fetch_ok = False
    else:
        fetch_ok, _ = _reconcile_fetch(ctx, prev_digests, prev_ok, digests, actions, issues)
        if fetch_ok and not ctx.no_externals and digests.get("downloads"):
            new_digests["downloads"] = digests["downloads"]

    pi_ok = _reconcile_pi_packages(ctx, actions, issues)

    all_ok = cache_ok and pixi_ok and mise_ok and sheldon_ok and fetch_ok and pi_ok
    state_out = {"digests": new_digests}
    if not all_ok:
        return DomainOutcome(
            "toolchain",
            status="error",
            summary=f"{len(issues)} toolchain error(s)" if issues else "toolchain incomplete",
            reason="toolchain_sync_failed",
            retry_hint="Run `dotfiles reconcile --domain toolchain` or `dotfiles sync`",
            actions=actions,
            issues=issues,
            state=state_out,
        )
    summary = ", ".join(actions) if actions else "up to date"
    return DomainOutcome(
        "toolchain",
        status="ok",
        summary=summary,
        actions=actions,
        state=state_out,
    )
