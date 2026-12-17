"""Toolchain domain: rattler cache, pixi, mise, sheldon, Neovim plugins, and dotfiles-fetch."""

from __future__ import annotations

import contextlib
import datetime
import json
import os
import shutil
import subprocess
from pathlib import Path

from .common import DomainOutcome, ReconcileContext, resolve_tool, run_cmd
from .fonts import fonts_intact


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


def _has_chezmoi_replacement(
    ctx: ReconcileContext,
    pixi_home: Path,
    *,
    mise_retained: bool,
) -> bool:
    shims = ctx.home / ".local/share/mise/shims"
    dirs = [shims, ctx.home / ".local/bin"]
    dirs.extend(Path(p) for p in ctx.env.get("PATH", "").split(os.pathsep) if p)
    root = pixi_home.resolve()
    for directory in dirs:
        candidate = directory / "chezmoi"
        if not candidate.is_file() or not os.access(candidate, os.X_OK):
            continue
        if directory.resolve().is_relative_to(root):
            continue
        target = candidate.resolve()
        if not target.is_relative_to(root):
            return True
        if (
            mise_retained
            and directory == shims
            and (target == root / "bin/mise" or target.is_relative_to(root / "envs/mise"))
        ):
            return True
    return False


def _pixi_would_drop_uninstalled_mise_tools(ctx: ReconcileContext) -> list[str]:
    pixi_home = Path(ctx.env.get("PIXI_HOME") or (ctx.home / ".pixi"))
    selection = ctx.config.get("selection") or {}
    packages = selection.get("packages") or []
    if not packages:
        return []
    mise_bins = ctx.config.get("mise_bins") or {}
    shims = ctx.home / ".local/share/mise/shims"
    blocked = []
    for tool_id in selection.get("mise") or []:
        env = "huggingface_hub" if tool_id == "huggingface-hub" else tool_id
        if env in packages:
            continue
        name = mise_bins.get(tool_id) or tool_id
        if (shims / name).is_file() and os.access(shims / name, os.X_OK):
            continue
        if (pixi_home / "envs" / env).is_dir() or (pixi_home / "bin" / name).is_file():
            blocked.append(tool_id)
    return sorted(blocked)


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
    if (
        (pixi_home / "bin/chezmoi").is_file()
        and "[envs.chezmoi]" not in manifest_text
        and not _has_chezmoi_replacement(
            ctx,
            pixi_home,
            mise_retained="[envs.mise]" in manifest_text,
        )
    ):
        msg = "refusing pixi global sync: no replacement for pixi's chezmoi"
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


def _github_env(ctx: ReconcileContext, *, offline: bool = False) -> dict[str, str]:
    env = {**ctx.env, "DOTFILES_RECONCILE_ACTIVE": "1"}
    if not offline and not env.get("GITHUB_TOKEN") and not env.get("GH_TOKEN"):
        gh = resolve_tool("gh", env, ctx.home)
        if gh:
            with contextlib.suppress(OSError, subprocess.TimeoutExpired):
                tok = run_cmd([gh, "auth", "token"], env=env, timeout=5)
                if tok.returncode == 0 and tok.stdout.strip():
                    env["GITHUB_TOKEN"] = tok.stdout.strip()
    return env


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

    mise_env = {**_github_env(ctx), "MISE_YES": "1"}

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


def _reconcile_nvim(
    ctx: ReconcileContext,
    prev_digests: dict[str, str],
    prev_ok: bool,
    digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> tuple[bool, bool]:
    """Return success and whether this pass can advance the plugin digest."""
    selection = ctx.config.get("selection") or {}
    declared = set(ctx.config.get("nvim_plugins") or [])
    if "neovim" not in (selection.get("mise") or []) or not declared:
        return True, False

    opt_dir = ctx.xdg_data / "nvim/site/pack/core/opt"
    lock_path = ctx.xdg_state / "nvim/nvim-pack-lock.json"
    installed = {p.name for p in opt_dir.iterdir() if p.is_dir()} if opt_dir.is_dir() else set()
    missing = sorted(declared - installed)
    stale = sorted(installed - declared)
    digest_changed = prev_digests.get("nvim_plugins") != digests.get("nvim_plugins")
    if not stale and lock_path.is_file() and not digest_changed:
        if ctx.no_externals or (prev_ok and not missing):
            return True, False

    action = "nvim pack reconcile"
    if missing or stale:
        action += f" ({len(missing)} missing, {len(stale)} stale)"
    if ctx.dry_run:
        actions.append(action)
        return True, False

    def fail(msg: str) -> tuple[bool, bool]:
        ctx.warn(msg)
        issues.append(msg)
        return False, False

    nvim_bin = resolve_tool("nvim", ctx.env, ctx.home)
    if not nvim_bin:
        return fail("nvim not found; retry after mise installs neovim")
    specs = ctx.xdg_config / "nvim/lua/config/pack_specs.lua"
    if not specs.is_file():
        return fail(f"Neovim plugin manifest missing at {specs}; run dotfiles sync")

    env = _github_env(ctx, offline=ctx.no_externals)
    env["NVIM_APPNAME"] = "nvim"
    # :qa! alone exits zero on Lua errors. PackChanged callback failures
    # can also bypass xpcall and only set v:errmsg.
    lua = (
        "lua if vim.fn.has('nvim-0.13') == 0 then "
        "local v = vim.version and vim.version(); "
        "local found = v and string.format('%d.%d.%d', v.major, v.minor, v.patch) or 'unknown'; "
        "io.stderr:write(string.format("
        "'Neovim >= 0.13 required (found %s); run `dotfiles upgrade neovim` then `dotfiles sync`\\n', found)); "
        "vim.cmd('cq 2') end "
        "local ok, err = xpcall(function() "
        f"require('config.pack').reconcile({{ no_externals = {str(ctx.no_externals).lower()} }}) "
        "if vim.v.errmsg ~= '' then error(vim.v.errmsg) end "
        "end, debug.traceback); "
        "if not ok then io.stderr:write(tostring(err), '\\n'); vim.cmd('cq 1') end"
    )
    ctx.log(action)
    try:
        res = run_cmd(
            [nvim_bin, "--headless", "-i", "NONE", "-u", "NONE", "-c", lua, "-c", "qa!"],
            env=env, cwd=ctx.home, timeout=600,
        )
    except subprocess.TimeoutExpired:
        return fail("nvim pack reconcile timed out after 600 seconds")
    if res.returncode != 0:
        detail = (res.stderr or res.stdout).strip()
        if res.returncode == 2:
            return fail(detail)
        return fail(f"nvim pack reconcile failed (exit {res.returncode}): {detail}")
    actions.append(action)
    return True, not (ctx.no_externals and missing)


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


def _download_resources(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return {}
    resources = data.get("resources") if isinstance(data, dict) else None
    return resources if isinstance(resources, dict) else {}


def _fetch_pending(ctx: ReconcileContext, downloads: list[str]) -> bool:
    locked = _download_resources(ctx.state_dir / "downloads.lock.json")
    if locked.keys() - set(downloads):
        return True  # A deferred APT handoff still needs cleanup.
    # Manifest digests cannot detect missing weights or pre-inventory locks.
    manifest = _download_resources(ctx.xdg_config / "dotfiles/downloads.json")
    fonts = ctx.xdg_data / "fonts/dotfiles"
    return any(
        not fonts_intact(fonts / name, locked.get(name, {}).get("font_files"))
        for name, spec in manifest.items() if "fonts" in spec
    )


def _fetch_would_drop_uninstalled_mise_tools(ctx: ReconcileContext) -> list[str]:
    """Return migrated download IDs whose replacement mise shim is not yet installed."""
    mise_bins = ctx.config.get("mise_bins") or {}
    shims_dir = ctx.home / ".local/share/mise/shims"
    blocked: list[str] = []
    locked = _download_resources(ctx.state_dir / "downloads.lock.json")
    selected = (ctx.config.get("selection") or {}).get("downloads") or []
    for dl_id in locked.keys() - set(selected):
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
    if not digest_changed and prev_ok and not _fetch_pending(ctx, downloads):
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


def reconcile_toolchain(ctx: ReconcileContext, prev_entry: dict | None = None) -> DomainOutcome:
    """Reconcile rattler cache, pixi, mise, sheldon, Neovim plugins, and downloads."""
    prev_state = (prev_entry or {}).get("state") or {}
    stored = prev_state.get("digests")
    prev_digests = stored if isinstance(stored, dict) else {}
    prev_ok = (prev_entry or {}).get("status") == "ok"
    digests = ctx.config.get("digests") or {}

    actions: list[str] = []
    issues: list[str] = []
    new_digests = dict(prev_digests)

    cache_ok = _reconcile_pixi_cache(ctx, actions, issues)
    args = (ctx, prev_digests, prev_ok, digests, actions, issues)
    if resolve_tool("mise", ctx.env, ctx.home):
        mise_ok, _ = _reconcile_mise(*args)
        blocked = [] if ctx.dry_run else _pixi_would_drop_uninstalled_mise_tools(ctx)
        if blocked:
            msg = f"deferred pixi global sync until mise installs migrated tool(s): {', '.join(blocked)}"
            ctx.warn(msg)
            issues.append(msg)
            pixi_ok = False
        else:
            pixi_ok, _ = _reconcile_pixi(*args)
    else:
        # Pixi bootstraps mise on fresh hosts.
        pixi_ok, _ = _reconcile_pixi(*args)
        mise_ok, _ = _reconcile_mise(*args)

    if pixi_ok and digests.get("pixi_global"):
        new_digests["pixi_global"] = digests["pixi_global"]
    if mise_ok and digests.get("mise_config"):
        new_digests["mise_config"] = digests["mise_config"]

    sheldon_ok, _ = _reconcile_sheldon(*args)
    if sheldon_ok and digests.get("sheldon_plugins"):
        new_digests["sheldon_plugins"] = digests["sheldon_plugins"]

    nvim_ok, nvim_synced = _reconcile_nvim(*args)
    if nvim_ok and nvim_synced and digests.get("nvim_plugins"):
        new_digests["nvim_plugins"] = digests["nvim_plugins"]

    blocked_migrations = [] if mise_ok else _fetch_would_drop_uninstalled_mise_tools(ctx)
    if blocked_migrations:
        msg = f"downloads: deferred fetch sync until mise installs migrated tool(s): {', '.join(blocked_migrations)}"
        ctx.warn(msg)
        issues.append(msg)
        fetch_ok = False
    else:
        fetch_ok, _ = _reconcile_fetch(*args)
        if fetch_ok and not ctx.no_externals and digests.get("downloads"):
            new_digests["downloads"] = digests["downloads"]

    all_ok = cache_ok and pixi_ok and mise_ok and sheldon_ok and nvim_ok and fetch_ok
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
