"""Toolchain domain: rattler cache, pixi, mise, sheldon, and dotfiles-fetch."""

from __future__ import annotations

import contextlib
import datetime
import json
import os
import re
import shutil
import subprocess
from pathlib import Path
from typing import Any

from .common import (
    DomainOutcome,
    ReconcileContext,
    format_cmd_failure,
    resolve_tool,
    run_checked,
    run_cmd,
)
from .fonts import fonts_intact
from .handoff import verify_independent_replacement, verify_mise_replacement

_FETCH_OWNER_RE = re.compile(r"^[A-Za-z0-9._-]+$")


def _reconcile_pixi_cache(ctx: ReconcileContext, cache_dir_raw: object, actions: list[str], issues: list[str]) -> bool:
    if not isinstance(cache_dir_raw, str):
        issues.append("pixi.cacheDir must be a string")
        return False
    if not cache_dir_raw:
        return True
    cache_dir = Path(cache_dir_raw)
    if not cache_dir.is_absolute() or not cache_dir.name or ".." in cache_dir_raw or "\x00" in cache_dir_raw:
        issues.append("pixi.cacheDir must be a non-root absolute path without .. or NUL")
        return False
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
        ctx.log(f"pixi-cache: repointing {link} from {os.readlink(link)} to {cache_dir_raw}")
        link.unlink()
    elif link.is_dir():
        aside = link.with_name(f"{link.name}.relocated-{datetime.datetime.now().strftime('%Y%m%d%H%M%S')}")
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


def _has_chezmoi_replacement(ctx: ReconcileContext, pixi_home: Path, *, mise_retained: bool) -> bool:
    shims = ctx.home / ".local/share/mise/shims"
    dirs = [shims, ctx.home / ".local/bin", *(Path(p) for p in ctx.env.get("PATH", "").split(os.pathsep) if p)]
    mise_allowed = (pixi_home / "bin/mise", pixi_home / "envs/mise") if mise_retained else ()
    for directory in dirs:
        if directory == shims:
            if verify_mise_replacement("chezmoi", home=ctx.home, env=ctx.env, forbidden_roots=(pixi_home,), allowed_roots=mise_allowed):
                return True
        elif verify_independent_replacement(directory / "chezmoi", (pixi_home,)):
            return True
    return False


def _pixi_would_drop_uninstalled_mise_tools(ctx: ReconcileContext) -> list[str]:
    pixi_home = ctx.pixi_home
    selection = ctx.config.get("selection") or {}
    packages = selection.get("packages") or []
    if not packages:
        return []
    manifest = pixi_home / "manifests/pixi-global.toml"
    mise_retained = "mise" in packages and (
        not manifest.is_file() or "[envs.mise]" in manifest.read_text(encoding="utf-8", errors="replace")
    )
    allowed_roots = (pixi_home / "bin/mise", pixi_home / "envs/mise") if mise_retained else ()
    mise_bins = ctx.config.get("mise_bins") or {}
    blocked = []
    for tool_id in selection.get("mise") or []:
        env_name = "huggingface_hub" if tool_id == "huggingface-hub" else tool_id
        if env_name in packages:
            continue
        name = str(mise_bins.get(tool_id) or tool_id)
        if not ((pixi_home / "envs" / env_name).is_dir() or (pixi_home / "bin" / name).is_file()):
            continue
        if not verify_mise_replacement(name, home=ctx.home, env=ctx.env, forbidden_roots=(pixi_home,), allowed_roots=allowed_roots):
            blocked.append(tool_id)
    return sorted(blocked)


def _pixi_missing_packages(pixi_home: Path, packages: list[str]) -> list[str]:
    """Return selected Pixi packages missing from Pixi-owned paths under pixi_home."""
    missing: list[str] = []
    for pkg in packages:
        bin_path = pixi_home / "bin" / pkg
        bin_ok = bin_path.is_file() and os.access(bin_path, os.X_OK)
        if pkg == "mise":
            if not bin_ok:
                missing.append("mise")
        elif not bin_ok and not (pixi_home / "envs" / pkg).is_dir():
            missing.append(pkg)
    return missing


def _reconcile_pixi(
    ctx: ReconcileContext,
    prev_digests: dict[str, str],
    prev_ok: bool,
    digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> bool:
    packages = (ctx.config.get("selection") or {}).get("packages") or []
    if not packages:
        return True

    pixi_home = ctx.pixi_home
    manifest = pixi_home / "manifests/pixi-global.toml"
    pixi_bin = resolve_tool("pixi", ctx.env, ctx.home)
    if pixi_bin and prev_digests.get("pixi_global") == digests.get("pixi_global") and not _pixi_missing_packages(pixi_home, packages) and prev_ok:
        return True
    if ctx.dry_run:
        actions.append("pixi global sync")
        return True

    if not pixi_bin:
        ctx.log("pixi: installing pixi bootstrap binary...")
        if not run_checked(
            ctx,
            ["sh", "-c", "curl -fsSL https://pixi.sh/install.sh | sh"],
            "pixi bootstrap failed",
            issues,
            env={**ctx.env, "PIXI_NO_PATH_UPDATE": "1"},
            capture=not ctx.verbose,
        ):
            return False
        pixi_bin = resolve_tool("pixi", ctx.env, ctx.home)
        if not pixi_bin:
            msg = "pixi installation completed but binary not found on PATH"
            ctx.warn(msg)
            issues.append(msg)
            return False

    if not manifest.is_file():
        msg = f"pixi global manifest not found at {manifest}"
        ctx.warn(msg)
        issues.append(msg)
        return False

    manifest_text = manifest.read_text(encoding="utf-8")
    if (
        (pixi_home / "bin/chezmoi").is_file()
        and "[envs.chezmoi]" not in manifest_text
        and not _has_chezmoi_replacement(ctx, pixi_home, mise_retained="[envs.mise]" in manifest_text)
    ):
        msg = "refusing pixi global sync: no replacement for pixi's chezmoi"
        ctx.warn(msg)
        issues.append(msg)
        return False

    ctx.log(f"pixi: syncing global tools from {manifest}")
    if not run_checked(ctx, [pixi_bin, "global", "sync"], "pixi global sync failed", issues, capture=not ctx.verbose):
        return False
    actions.append("pixi global sync")
    return True


def _github_env(ctx: ReconcileContext) -> dict[str, str]:
    env = {**ctx.env, "DOTFILES_RECONCILE_ACTIVE": "1"}
    if not env.get("GITHUB_TOKEN") and not env.get("GH_TOKEN") and (gh := resolve_tool("gh", env, ctx.home)):
        with contextlib.suppress(OSError, subprocess.TimeoutExpired):
            tok = run_cmd([gh, "auth", "token"], env=env, timeout=5)
            if tok.returncode == 0 and tok.stdout.strip():
                env["GITHUB_TOKEN"] = tok.stdout.strip()
    return env


def _running_from_superseded_mise_install(ctx: ReconcileContext) -> bool:
    runtime_dir = Path(__file__).resolve().parents[1]
    if not runtime_dir.is_relative_to((ctx.xdg_data / "mise/installs").resolve()):
        return False
    try:
        running_ver = (runtime_dir / "RUNTIME_VERSION").read_text(encoding="utf-8").strip()
    except OSError:
        return True
    target_ver = str(ctx.config.get("dotfiles_version") or "").strip()
    return not target_ver or running_ver != target_ver


def _reconcile_mise(
    ctx: ReconcileContext,
    prev_digests: dict[str, str],
    prev_ok: bool,
    digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> bool:
    selected_mise = (ctx.config.get("selection") or {}).get("mise") or []
    if not selected_mise:
        return True

    mise_bins = ctx.config.get("mise_bins") or {}
    shims_dir = ctx.home / ".local/share/mise/shims"
    missing_shims = [tid for tid in selected_mise if not (shims_dir / str(mise_bins.get(tid) or tid)).exists()]
    if prev_digests.get("mise_config") == digests.get("mise_config") and not missing_shims and prev_ok:
        return True
    defer_prune = _running_from_superseded_mise_install(ctx)
    if ctx.dry_run:
        actions.append("mise install && reshim" if defer_prune else "mise install && prune && reshim")
        return True

    mise_bin = resolve_tool("mise", ctx.env, ctx.home)
    if not mise_bin:
        msg = "mise not found; retry after pixi installs mise"
        ctx.warn(f"mise: {msg}")
        issues.append(msg)
        return False

    mise_env = {**_github_env(ctx), "MISE_YES": "1"}
    ctx.log(f"mise: syncing tools from {ctx.xdg_config / 'mise/config.toml'}")

    def _run_mise(args: list[str], label: str) -> bool:
        return run_checked(ctx, [mise_bin, *args], label, issues, cwd=ctx.home, env=mise_env, capture=not ctx.verbose)

    old_umask = os.umask(0o022)
    try:
        if not _run_mise(["install"], "mise install failed"):
            return False

        if defer_prune:
            ctx.log("mise: deferring prune while upgrading running dotfiles runtime")
            mise_ok = True
        else:
            mise_ok = _run_mise(["prune", "--yes"], "mise prune failed")
        missing_after = run_cmd([mise_bin, "ls", "--global", "--missing", "--no-header"], env=mise_env, cwd=ctx.home)
        if missing_after.returncode != 0:
            msg = format_cmd_failure("mise ls --missing failed", missing_after)
            ctx.warn(msg)
            issues.append(msg)
            mise_ok = False
        elif (missing_after.stdout or "").strip():
            mise_ok = _run_mise(["install"], "mise retry install failed") and mise_ok

        mise_ok = _run_mise(["reshim"], "mise reshim failed") and mise_ok
    finally:
        os.umask(old_umask)
    if not mise_ok:
        return False
    actions.append("mise install && reshim")
    return True


def _reconcile_sheldon(
    ctx: ReconcileContext,
    prev_digests: dict[str, str],
    prev_ok: bool,
    digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> bool:
    if "sheldon" not in ((ctx.config.get("selection") or {}).get("mise") or []):
        return True
    if (ctx.xdg_data / "sheldon/plugins.lock").is_file() and prev_digests.get("sheldon_plugins") == digests.get("sheldon_plugins") and prev_ok:
        return True
    if ctx.dry_run:
        actions.append("sheldon --non-interactive lock")
        return True

    sheldon_bin = resolve_tool("sheldon", ctx.env, ctx.home)
    if not sheldon_bin:
        msg = "sheldon not found; retry after mise installs sheldon"
        ctx.warn(f"sheldon: {msg}")
        issues.append(msg)
        return False

    ctx.log(f"sheldon: locking zsh plugins from {ctx.xdg_config / 'sheldon/plugins.toml'}")
    if not run_checked(ctx, [sheldon_bin, "--non-interactive", "lock"], "sheldon lock failed", issues, capture=not ctx.verbose):
        return False
    actions.append("sheldon lock")
    return True


def _cleanup_shadow_fetch_bins(ctx: ReconcileContext, actions: list[str]) -> None:
    """Remove stale symlinks in ~/.local/opt/dotfiles/bin once their replacement mise binary exists."""
    bin_dir = ctx.home / ".local/opt/dotfiles/bin"
    if not bin_dir.is_dir():
        return
    selected_mise_bins = {str(v) for v in (ctx.config.get("mise_bins") or {}).values()}
    selected_downloads = set((ctx.config.get("selection") or {}).get("downloads") or [])
    fetch_root = ctx.home / ".local/opt/dotfiles"
    resolved_fetch_root = fetch_root.resolve()
    for entry in sorted(bin_dir.iterdir()):
        if entry.name not in selected_mise_bins or not entry.is_symlink():
            continue
        target = os.readlink(entry)
        # Only remove stale links pointing inside ~/.local/opt/dotfiles/<unselected-id>/current/...
        parts = Path(target).parts
        if len(parts) < 4 or parts[0] != ".." or ".." in parts[1:] or parts[2] != "current":
            continue
        owner = parts[1]
        if owner in (".", "..") or not _FETCH_OWNER_RE.fullmatch(owner) or owner in selected_downloads:
            continue
        try:
            resolved_owner_root = (fetch_root / owner).resolve()
            resolved_target = (bin_dir / target).resolve()
        except OSError:
            continue
        if not (resolved_owner_root.is_relative_to(resolved_fetch_root) and resolved_target.is_relative_to(resolved_owner_root)):
            continue
        if not verify_mise_replacement(entry.name, home=ctx.home, env=ctx.env, forbidden_roots=(fetch_root,)):
            continue
        if ctx.dry_run:
            actions.append(f"remove stale shadow symlink {entry}")
        else:
            with contextlib.suppress(OSError):
                entry.unlink()
            actions.append(f"removed stale shadow symlink {entry.name}")


def _download_resources(path: Path) -> dict[str, Any]:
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
    manifest = _download_resources(ctx.xdg_config / "dotfiles/downloads.json")
    fonts = ctx.xdg_data / "fonts/dotfiles"
    return any(not fonts_intact(fonts / name, locked.get(name, {}).get("font_files")) for name, spec in manifest.items() if "fonts" in spec)


def _fetch_would_drop_uninstalled_mise_tools(ctx: ReconcileContext) -> list[str]:
    """Return migrated download IDs whose replacement mise binary is not yet installed."""
    mise_bins = ctx.config.get("mise_bins") or {}
    fetch_root = ctx.home / ".local/opt/dotfiles"
    locked = _download_resources(ctx.state_dir / "downloads.lock.json")
    selected = (ctx.config.get("selection") or {}).get("downloads") or []
    return sorted(
        str(dl_id)
        for dl_id in locked.keys() - set(selected)
        if dl_id in mise_bins
        and not verify_mise_replacement(str(mise_bins[dl_id] or dl_id), home=ctx.home, env=ctx.env, forbidden_roots=(fetch_root,))
    )


def _reconcile_fetch(
    ctx: ReconcileContext,
    prev_digests: dict[str, str],
    prev_ok: bool,
    digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> tuple[bool, bool]:
    downloads = (ctx.config.get("selection") or {}).get("downloads") or []
    lock_path = ctx.state_dir / "downloads.lock.json"
    pending_state = _fetch_pending(ctx, downloads) if (downloads or lock_path.is_file()) else False
    if not downloads and not lock_path.is_file():
        if not ctx.no_externals:
            _cleanup_shadow_fetch_bins(ctx, actions)
        return True, False

    digest_changed = prev_digests.get("downloads") != digests.get("downloads")
    has_work = bool(downloads and (digest_changed or not prev_ok or pending_state)) or pending_state
    if ctx.no_externals:
        return True, has_work
    if not digest_changed and prev_ok and not pending_state:
        _cleanup_shadow_fetch_bins(ctx, actions)
        return True, False
    if ctx.dry_run:
        actions.append("dotfiles-fetch sync")
        return True, False

    fetch_bin = Path(__file__).resolve().parents[1] / "dotfiles-fetch"
    if not fetch_bin.is_file():
        msg = f"dotfiles-fetch not found at {fetch_bin}"
        ctx.warn(f"downloads: {msg}")
        issues.append(msg)
        return False, False

    if not run_checked(
        ctx,
        [shutil.which("python3") or "python3", str(fetch_bin), "sync"],
        "dotfiles-fetch sync failed",
        issues,
        env={**ctx.env, "DOTFILES_RECONCILE_ACTIVE": "1"},
        capture=not ctx.verbose,
    ):
        return False, False
    _cleanup_shadow_fetch_bins(ctx, actions)
    actions.append("dotfiles-fetch sync")
    return True, False


def _prev_item_ok(prev_items: dict[str, Any], name: str, fallback_ok: bool) -> bool:
    entry = prev_items.get(name)
    return bool(entry.get("ok")) if isinstance(entry, dict) and "ok" in entry else fallback_ok


def reconcile_toolchain(ctx: ReconcileContext, prev_entry: dict[str, Any] | None = None) -> DomainOutcome:
    """Reconcile rattler cache, pixi, mise, sheldon, and downloads."""
    prev_state = (prev_entry or {}).get("state") or {}
    prev_digests = prev_state["digests"] if isinstance(prev_state.get("digests"), dict) else {}
    prev_items = prev_state["items"] if isinstance(prev_state.get("items"), dict) else {}
    prev_domain_ok = (prev_entry or {}).get("status") == "ok"
    digests = ctx.config.get("digests") or {}

    actions: list[str] = []
    issues: list[str] = []
    new_digests = dict(prev_digests)

    selection = ctx.config.get("selection") or {}
    packages = selection.get("packages") or []
    selected_mise = selection.get("mise") or []
    downloads = selection.get("downloads") or []
    has_sheldon = "sheldon" in selected_mise
    cache_dir = (ctx.config.get("pixi") or {}).get("cacheDir", "")
    has_fetch_cleanup = (ctx.state_dir / "downloads.lock.json").is_file() and _fetch_pending(ctx, downloads)

    if not (packages or selected_mise or downloads or has_sheldon or cache_dir != "" or has_fetch_cleanup):
        if not ctx.no_externals:
            _cleanup_shadow_fetch_bins(ctx, actions)
        state_out = {"digests": new_digests, "items": {}}
        if actions:
            return DomainOutcome("toolchain", status="ok", summary=", ".join(actions), actions=actions, state=state_out)
        return DomainOutcome("toolchain", status="ok", summary="no toolchain items selected", reason="not_selected", state=state_out)

    prev_pixi_ok = _prev_item_ok(prev_items, "pixi", prev_domain_ok)
    prev_mise_ok = _prev_item_ok(prev_items, "mise", prev_domain_ok)
    prev_sheldon_ok = _prev_item_ok(prev_items, "sheldon", prev_domain_ok)
    prev_fetch_ok = _prev_item_ok(prev_items, "fetch", prev_domain_ok)

    def _run_pixi_guarded() -> bool:
        blocked = [] if ctx.dry_run else _pixi_would_drop_uninstalled_mise_tools(ctx)
        if blocked:
            msg = f"deferred pixi global sync until mise installs migrated tool(s): {', '.join(blocked)}"
            ctx.warn(msg)
            issues.append(msg)
            return False
        return _reconcile_pixi(ctx, prev_digests, prev_pixi_ok, digests, actions, issues)

    pixi_mise_missing = "mise" in packages and not ((ctx.pixi_home / "bin/mise").is_file() and os.access(ctx.pixi_home / "bin/mise", os.X_OK))
    cache_ok = _reconcile_pixi_cache(ctx, cache_dir, actions, issues)
    if (not pixi_mise_missing and resolve_tool("mise", ctx.env, ctx.home)) or (not ctx.dry_run and _pixi_would_drop_uninstalled_mise_tools(ctx)):
        mise_ok = _reconcile_mise(ctx, prev_digests, prev_mise_ok, digests, actions, issues)
        pixi_ok = _run_pixi_guarded()
    else:
        pixi_ok = _reconcile_pixi(ctx, prev_digests, prev_pixi_ok, digests, actions, issues)
        mise_ok = _reconcile_mise(ctx, prev_digests, prev_mise_ok, digests, actions, issues)

    sheldon_ok = _reconcile_sheldon(ctx, prev_digests, prev_sheldon_ok, digests, actions, issues)
    for ok_flag, dkey in ((pixi_ok, "pixi_global"), (mise_ok, "mise_config"), (sheldon_ok, "sheldon_plugins")):
        if ok_flag and digests.get(dkey):
            new_digests[dkey] = digests[dkey]

    fetch_deferred = False
    blocked_migrations = [] if (ctx.dry_run or ctx.no_externals) else _fetch_would_drop_uninstalled_mise_tools(ctx)
    if blocked_migrations:
        msg = f"downloads: deferred fetch sync until mise installs migrated tool(s): {', '.join(blocked_migrations)}"
        ctx.warn(msg)
        issues.append(msg)
        fetch_ok = False
    else:
        fetch_ok, fetch_deferred = _reconcile_fetch(ctx, prev_digests, prev_fetch_ok, digests, actions, issues)
        if fetch_ok and not fetch_deferred and not ctx.no_externals and digests.get("downloads"):
            new_digests["downloads"] = digests["downloads"]

    items_out: dict[str, dict[str, Any]] = {
        name: {"ok": ok_flag, "digest": str(new_digests.get(dkey) or "")}
        for name, present, ok_flag, dkey in (
            ("pixi", bool(packages), pixi_ok, "pixi_global"),
            ("mise", bool(selected_mise), mise_ok, "mise_config"),
            ("sheldon", has_sheldon, sheldon_ok, "sheldon_plugins"),
        )
        if present
    }
    if downloads or has_fetch_cleanup:
        fetch_item: dict[str, Any] = {
            "ok": fetch_ok and not fetch_deferred,
            "digest": str(new_digests.get("downloads") or ""),
            "status": "deferred" if fetch_deferred else ("ok" if fetch_ok else "error"),
        }
        if fetch_deferred:
            fetch_item["reason"] = "externals_disabled"
        items_out["fetch"] = fetch_item

    state_out = prev_state if ctx.dry_run else {"digests": new_digests, "items": items_out}
    if not (cache_ok and pixi_ok and mise_ok and sheldon_ok and fetch_ok):
        return DomainOutcome(
            "toolchain",
            status="error",
            summary=f"{len(issues)} toolchain error(s)" if issues else "toolchain incomplete",
            reason="toolchain_sync_failed",
            retry_hint="Run `dotfiles sync`",
            actions=actions,
            issues=issues,
            state=state_out,
        )
    if fetch_deferred:
        return DomainOutcome(
            "toolchain",
            status="deferred",
            summary="downloads deferred (--no-externals)",
            reason="externals_disabled",
            retry_hint="Run `dotfiles sync` without `--no-externals`",
            actions=actions,
            issues=issues,
            state=state_out,
        )
    return DomainOutcome("toolchain", status="ok", summary=", ".join(actions) if actions else "up to date", actions=actions, state=state_out)
