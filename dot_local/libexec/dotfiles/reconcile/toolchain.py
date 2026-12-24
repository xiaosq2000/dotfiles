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

from .common import DomainOutcome, ReconcileContext, cmd_err, resolve_tool, run_cmd
from .fonts import fonts_intact
from .handoff import verify_independent_replacement, verify_mise_replacement

_FETCH_OWNER_RE = re.compile(r"^[A-Za-z0-9._-]+$")


def _format_cmd_failure(prefix: str, res: subprocess.CompletedProcess[str]) -> str:
    detail = cmd_err(res)
    return f"{prefix}: {detail}" if detail else f"{prefix} (exit {res.returncode})"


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
    mise_allowed = (pixi_home / "bin/mise", pixi_home / "envs/mise") if mise_retained else ()
    for directory in dirs:
        if directory == shims:
            if verify_mise_replacement(
                "chezmoi",
                home=ctx.home,
                env=ctx.env,
                forbidden_roots=(pixi_home,),
                allowed_roots=mise_allowed,
            ):
                return True
            continue
        candidate = directory / "chezmoi"
        if verify_independent_replacement(candidate, (pixi_home,)):
            return True
    return False


def _pixi_would_drop_uninstalled_mise_tools(ctx: ReconcileContext) -> list[str]:
    pixi_home = Path(ctx.env.get("PIXI_HOME") or (ctx.home / ".pixi"))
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
        env = "huggingface_hub" if tool_id == "huggingface-hub" else tool_id
        if env in packages:
            continue
        name = str(mise_bins.get(tool_id) or tool_id)
        if not ((pixi_home / "envs" / env).is_dir() or (pixi_home / "bin" / name).is_file()):
            continue
        if not verify_mise_replacement(
            name,
            home=ctx.home,
            env=ctx.env,
            forbidden_roots=(pixi_home,),
            allowed_roots=allowed_roots,
        ):
            blocked.append(tool_id)
    return sorted(blocked)


def _pixi_missing_packages(ctx: ReconcileContext, pixi_home: Path, packages: list[str]) -> list[str]:
    """Return selected Pixi packages missing from Pixi-owned paths under pixi_home."""
    del ctx
    missing: list[str] = []
    for pkg in packages:
        bin_path = pixi_home / "bin" / pkg
        if pkg == "mise":
            if not (bin_path.is_file() and os.access(bin_path, os.X_OK)):
                missing.append("mise")
            continue
        if (bin_path.is_file() and os.access(bin_path, os.X_OK)) or (pixi_home / "envs" / pkg).is_dir():
            continue
        missing.append(pkg)
    return missing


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
    missing_pkgs = _pixi_missing_packages(ctx, pixi_home, packages)
    if pixi_bin and not digest_changed and not missing_pkgs and prev_ok:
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
            msg = _format_cmd_failure("pixi bootstrap failed", res)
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
        msg = _format_cmd_failure("pixi global sync failed", res)
        ctx.warn(msg)
        issues.append(msg)
        return False, False
    actions.append("pixi global sync")
    return True, True


def _github_env(ctx: ReconcileContext) -> dict[str, str]:
    env = {**ctx.env, "DOTFILES_RECONCILE_ACTIVE": "1"}
    if not env.get("GITHUB_TOKEN") and not env.get("GH_TOKEN"):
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
        msg = _format_cmd_failure("mise install failed", res)
        ctx.warn(msg)
        issues.append(msg)
        return False, False

    mise_ok = True

    prune = run_cmd([mise_bin, "prune", "--yes"], env=mise_env, cwd=ctx.home, capture=not ctx.verbose)
    if prune.returncode != 0:
        msg = _format_cmd_failure("mise prune failed", prune)
        ctx.warn(msg)
        issues.append(msg)
        mise_ok = False

    missing_after = run_cmd(
        [mise_bin, "ls", "--global", "--missing", "--no-header"],
        env=mise_env,
        cwd=ctx.home,
    )
    if missing_after.returncode != 0:
        msg = _format_cmd_failure("mise ls --missing failed", missing_after)
        ctx.warn(msg)
        issues.append(msg)
        mise_ok = False
    elif (missing_after.stdout or "").strip():
        retry = run_cmd([mise_bin, "install"], env=mise_env, cwd=ctx.home, capture=not ctx.verbose)
        if retry.returncode != 0:
            msg = _format_cmd_failure("mise post-prune install failed", retry)
            ctx.warn(msg)
            issues.append(msg)
            mise_ok = False

    reshim = run_cmd([mise_bin, "reshim"], env=mise_env, cwd=ctx.home, capture=not ctx.verbose)
    if reshim.returncode != 0:
        msg = _format_cmd_failure("mise reshim failed", reshim)
        ctx.warn(msg)
        issues.append(msg)
        mise_ok = False

    if not mise_ok:
        return False, True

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
        msg = _format_cmd_failure("sheldon lock failed", res)
        ctx.warn(msg)
        issues.append(msg)
        return False, False
    actions.append("sheldon lock")
    return True, True


def _cleanup_shadow_fetch_bins(ctx: ReconcileContext, actions: list[str]) -> None:
    """Remove stale symlinks in ~/.local/opt/dotfiles/bin once their replacement mise binary exists."""
    bin_dir = ctx.home / ".local/opt/dotfiles/bin"
    if not bin_dir.is_dir():
        return
    mise_bins = ctx.config.get("mise_bins") or {}
    selected_mise_bins = {str(v) for v in mise_bins.values()}
    selection = ctx.config.get("selection") or {}
    selected_downloads = set(selection.get("downloads") or [])
    fetch_root = ctx.home / ".local/opt/dotfiles"
    resolved_fetch_root = fetch_root.resolve()
    for entry in sorted(bin_dir.iterdir()):
        if entry.name not in selected_mise_bins:
            continue
        if not entry.is_symlink():
            continue
        target = os.readlink(entry)
        # Only remove stale links pointing inside ~/.local/opt/dotfiles/<unselected-id>/current/...
        parts = Path(target).parts
        if len(parts) < 4 or parts[0] != ".." or ".." in parts[1:] or parts[2] != "current":
            continue
        owner = parts[1]
        if owner in (".", "..") or not _FETCH_OWNER_RE.fullmatch(owner):
            continue
        if owner in selected_downloads:
            continue
        owner_root = fetch_root / owner
        try:
            resolved_owner_root = owner_root.resolve()
            resolved_target = (bin_dir / target).resolve()
        except OSError:
            continue
        if not resolved_owner_root.is_relative_to(resolved_fetch_root):
            continue
        if not resolved_target.is_relative_to(resolved_owner_root):
            continue
        if not verify_mise_replacement(
            entry.name,
            home=ctx.home,
            env=ctx.env,
            forbidden_roots=(fetch_root,),
        ):
            continue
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
    """Return migrated download IDs whose replacement mise binary is not yet installed."""
    mise_bins = ctx.config.get("mise_bins") or {}
    fetch_root = ctx.home / ".local/opt/dotfiles"
    blocked: list[str] = []
    locked = _download_resources(ctx.state_dir / "downloads.lock.json")
    selected = (ctx.config.get("selection") or {}).get("downloads") or []
    for dl_id in locked.keys() - set(selected):
        if dl_id in mise_bins:
            bname = str(mise_bins[dl_id] or dl_id)
            if not verify_mise_replacement(
                bname,
                home=ctx.home,
                env=ctx.env,
                forbidden_roots=(fetch_root,),
            ):
                blocked.append(str(dl_id))
    return sorted(blocked)


def _reconcile_fetch(
    ctx: ReconcileContext,
    prev_digests: dict[str, str],
    prev_ok: bool,
    digests: dict[str, str],
    actions: list[str],
    issues: list[str],
) -> tuple[bool, bool, bool]:
    selection = ctx.config.get("selection") or {}
    downloads = selection.get("downloads") or []
    lock_path = ctx.state_dir / "downloads.lock.json"
    pending_state = _fetch_pending(ctx, downloads) if (downloads or lock_path.is_file()) else False
    if not downloads and not lock_path.is_file():
        if not ctx.no_externals:
            _cleanup_shadow_fetch_bins(ctx, actions)
        return True, False, False

    digest_changed = prev_digests.get("downloads") != digests.get("downloads")
    has_work = bool(downloads and (digest_changed or not prev_ok or pending_state)) or pending_state
    if ctx.no_externals:
        return True, False, has_work

    if not digest_changed and prev_ok and not pending_state:
        _cleanup_shadow_fetch_bins(ctx, actions)
        return True, False, False

    if ctx.dry_run:
        actions.append("dotfiles-fetch sync")
        return True, False, False

    fetch_bin = ctx.home / ".local/libexec/dotfiles/dotfiles-fetch"
    if not fetch_bin.is_file():
        msg = f"dotfiles-fetch not found at {fetch_bin}"
        ctx.warn(f"downloads: {msg}")
        issues.append(msg)
        return False, False, False

    fetch_env = {**ctx.env, "DOTFILES_RECONCILE_ACTIVE": "1"}
    res = run_cmd([shutil.which("python3") or "python3", str(fetch_bin), "sync"], env=fetch_env, capture=not ctx.verbose)
    if res.returncode != 0:
        msg = _format_cmd_failure("dotfiles-fetch sync failed", res)
        ctx.warn(msg)
        issues.append(msg)
        return False, False, False
    _cleanup_shadow_fetch_bins(ctx, actions)
    actions.append("dotfiles-fetch sync")
    return True, True, False


def _prev_item_ok(prev_items: dict[str, Any], name: str, fallback_ok: bool) -> bool:
    entry = prev_items.get(name)
    if isinstance(entry, dict) and "ok" in entry:
        return bool(entry.get("ok"))
    return fallback_ok


def reconcile_toolchain(ctx: ReconcileContext, prev_entry: dict | None = None) -> DomainOutcome:
    """Reconcile rattler cache, pixi, mise, sheldon, and downloads."""
    prev_state = (prev_entry or {}).get("state") or {}
    stored = prev_state.get("digests")
    prev_digests = stored if isinstance(stored, dict) else {}
    stored_items = prev_state.get("items")
    prev_items = stored_items if isinstance(stored_items, dict) else {}
    prev_domain_ok = (prev_entry or {}).get("status") == "ok"
    digests = ctx.config.get("digests") or {}

    actions: list[str] = []
    issues: list[str] = []
    new_digests = dict(prev_digests)
    new_digests.pop("nvim_plugins", None)

    selection = ctx.config.get("selection") or {}
    packages = selection.get("packages") or []
    selected_mise = selection.get("mise") or []
    downloads = selection.get("downloads") or []
    has_sheldon = "sheldon" in selected_mise
    pixi_cfg = ctx.config.get("pixi") or {}
    has_pixi_cache = bool(str(pixi_cfg.get("cacheDir") or "").strip())
    lock_path = ctx.state_dir / "downloads.lock.json"
    has_fetch_cleanup = lock_path.is_file() and _fetch_pending(ctx, downloads)

    if not packages and not selected_mise and not downloads and not has_sheldon and not has_pixi_cache and not has_fetch_cleanup:
        if not ctx.no_externals:
            _cleanup_shadow_fetch_bins(ctx, actions)
        state_out = {"digests": new_digests, "items": {}}
        if actions:
            return DomainOutcome("toolchain", status="ok", summary=", ".join(actions), actions=actions, state=state_out)
        return DomainOutcome(
            "toolchain",
            status="ok",
            summary="no toolchain items selected",
            reason="not_selected",
            state=state_out,
        )

    prev_pixi_ok = _prev_item_ok(prev_items, "pixi", prev_domain_ok)
    prev_mise_ok = _prev_item_ok(prev_items, "mise", prev_domain_ok)
    prev_sheldon_ok = _prev_item_ok(prev_items, "sheldon", prev_domain_ok)
    prev_fetch_ok = _prev_item_ok(prev_items, "fetch", prev_domain_ok)

    pixi_home = Path(ctx.env.get("PIXI_HOME") or (ctx.home / ".pixi"))
    pixi_mise_missing = "mise" in packages and not (
        (pixi_home / "bin/mise").is_file() and os.access(pixi_home / "bin/mise", os.X_OK)
    )
    cache_ok = _reconcile_pixi_cache(ctx, actions, issues)
    if not pixi_mise_missing and resolve_tool("mise", ctx.env, ctx.home):
        mise_ok, _ = _reconcile_mise(ctx, prev_digests, prev_mise_ok, digests, actions, issues)
        blocked = [] if ctx.dry_run else _pixi_would_drop_uninstalled_mise_tools(ctx)
        if blocked:
            msg = f"deferred pixi global sync until mise installs migrated tool(s): {', '.join(blocked)}"
            ctx.warn(msg)
            issues.append(msg)
            pixi_ok = False
        else:
            pixi_ok, _ = _reconcile_pixi(ctx, prev_digests, prev_pixi_ok, digests, actions, issues)
    else:
        # Pixi bootstraps (or self-heals) mise before mise runs, but never runs
        # `pixi global sync` if doing so would drop migrated tools not yet installed by mise.
        blocked = [] if ctx.dry_run else _pixi_would_drop_uninstalled_mise_tools(ctx)
        if blocked:
            mise_ok, _ = _reconcile_mise(ctx, prev_digests, prev_mise_ok, digests, actions, issues)
            blocked = _pixi_would_drop_uninstalled_mise_tools(ctx)
            if blocked:
                msg = f"deferred pixi global sync until mise installs migrated tool(s): {', '.join(blocked)}"
                ctx.warn(msg)
                issues.append(msg)
                pixi_ok = False
            else:
                pixi_ok, _ = _reconcile_pixi(ctx, prev_digests, prev_pixi_ok, digests, actions, issues)
        else:
            pixi_ok, _ = _reconcile_pixi(ctx, prev_digests, prev_pixi_ok, digests, actions, issues)
            mise_ok, _ = _reconcile_mise(ctx, prev_digests, prev_mise_ok, digests, actions, issues)

    if pixi_ok and digests.get("pixi_global"):
        new_digests["pixi_global"] = digests["pixi_global"]
    if mise_ok and digests.get("mise_config"):
        new_digests["mise_config"] = digests["mise_config"]

    sheldon_ok, _ = _reconcile_sheldon(ctx, prev_digests, prev_sheldon_ok, digests, actions, issues)
    if sheldon_ok and digests.get("sheldon_plugins"):
        new_digests["sheldon_plugins"] = digests["sheldon_plugins"]

    fetch_deferred = False
    blocked_migrations = [] if (ctx.dry_run or ctx.no_externals) else _fetch_would_drop_uninstalled_mise_tools(ctx)
    if blocked_migrations:
        msg = f"downloads: deferred fetch sync until mise installs migrated tool(s): {', '.join(blocked_migrations)}"
        ctx.warn(msg)
        issues.append(msg)
        fetch_ok = False
    else:
        fetch_ok, _, fetch_deferred = _reconcile_fetch(ctx, prev_digests, prev_fetch_ok, digests, actions, issues)
        if fetch_ok and not fetch_deferred and not ctx.no_externals and digests.get("downloads"):
            new_digests["downloads"] = digests["downloads"]

    items_out: dict[str, dict[str, Any]] = {}
    if packages:
        items_out["pixi"] = {
            "ok": pixi_ok,
            "digest": str(new_digests.get("pixi_global") or ""),
        }
    if selected_mise:
        items_out["mise"] = {
            "ok": mise_ok,
            "digest": str(new_digests.get("mise_config") or ""),
        }
    if has_sheldon:
        items_out["sheldon"] = {
            "ok": sheldon_ok,
            "digest": str(new_digests.get("sheldon_plugins") or ""),
        }
    if downloads or has_fetch_cleanup:
        fetch_item: dict[str, Any] = {
            "ok": fetch_ok and not fetch_deferred,
            "digest": str(new_digests.get("downloads") or ""),
        }
        if fetch_deferred:
            fetch_item["status"] = "deferred"
            fetch_item["reason"] = "externals_disabled"
        elif not fetch_ok:
            fetch_item["status"] = "error"
        else:
            fetch_item["status"] = "ok"
        items_out["fetch"] = fetch_item

    all_ok = cache_ok and pixi_ok and mise_ok and sheldon_ok and fetch_ok
    state_out = prev_state if ctx.dry_run else {"digests": new_digests, "items": items_out}
    if not all_ok:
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
    summary = ", ".join(actions) if actions else "up to date"
    return DomainOutcome(
        "toolchain",
        status="ok",
        summary=summary,
        actions=actions,
        state=state_out,
    )
