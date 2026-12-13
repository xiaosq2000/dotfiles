"""Integrations domain: pnpm, herdr, Antigravity RTK hardening, source-repo hooks, and Zotero profile."""

from __future__ import annotations

from configparser import ConfigParser, Error as ConfigParserError
import contextlib
import copy
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
from typing import Any
from zipfile import BadZipFile, ZipFile

from .common import DomainOutcome, ReconcileContext, atomic_write_text, resolve_tool, run_cmd, sha256_file

RTK_RAW_CMD = "rtk hook antigravity"
RTK_SAFE_CMD = 'sh -c \'rtk hook antigravity 2>/dev/null || printf "%s\\n" "{\\"decision\\":\\"allow\\"}"\''
MAX_ZOTERO_BACKUPS = 5


def _reconcile_pnpm(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> None:
    if not ctx.has_bundle("dev"):
        return
    pnpm = resolve_tool("pnpm", ctx.env, ctx.home)
    if not pnpm:
        return

    pnpm_home = Path(ctx.env.get("PNPM_HOME") or (ctx.xdg_data / "pnpm"))
    bin_dir = pnpm_home / "bin"
    env = dict(ctx.env)
    env["PNPM_HOME"] = str(pnpm_home)
    path_parts = [p for p in env.get("PATH", "").split(os.pathsep) if p]
    if str(bin_dir) not in path_parts:
        env["PATH"] = os.pathsep.join([str(bin_dir), *path_parts])

    if not ctx.dry_run:
        bin_dir.mkdir(parents=True, exist_ok=True)

    cur_bin = run_cmd([pnpm, "config", "get", "global-bin-dir"], env=env, timeout=10)
    if cur_bin.returncode != 0 or cur_bin.stdout.strip() != str(bin_dir):
        if ctx.dry_run:
            actions.append(f"pnpm global-bin-dir -> {bin_dir}")
        else:
            res = run_cmd([pnpm, "config", "set", "global-bin-dir", str(bin_dir)], env=env, timeout=10)
            if res.returncode == 0:
                actions.append(f"pnpm global-bin-dir -> {bin_dir}")
            else:
                issues.append("pnpm: could not set global-bin-dir")

    root_res = run_cmd([pnpm, "root", "--global"], env=env, timeout=10)
    global_root = root_res.stdout.strip() if root_res.returncode == 0 else ""
    if global_root:
        ws_path = Path(global_root) / "pnpm-workspace.yaml"
        want_ws = "nodeLinker: hoisted\n"
        cur_ws = ""
        if ws_path.is_file():
            with contextlib.suppress(OSError):
                cur_ws = ws_path.read_text(encoding="utf-8")
        if cur_ws != want_ws:
            if ctx.dry_run:
                actions.append(f"write {ws_path} (hoisted)")
            else:
                ws_path.parent.mkdir(parents=True, exist_ok=True)
                ws_path.write_text(want_ws, encoding="utf-8")
                actions.append(f"pnpm hoisted store at {global_root}")


def _herdr_registry_matches(registry_path: Path, plugin_dir: Path, manifest: dict[str, Any]) -> bool:
    if not registry_path.is_file() or not manifest:
        return False
    try:
        entries = json.loads(registry_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return False
    if not isinstance(entries, list):
        return False
    manifest_path = str(plugin_dir / "herdr-plugin.toml")
    want_id = str(manifest.get("id") or "")
    want_ver = str(manifest.get("version") or "")
    want_actions = manifest.get("actions") or []
    want_panes = manifest.get("panes") or []
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        if (
            entry.get("plugin_id") == want_id
            and entry.get("plugin_root") == str(plugin_dir)
            and entry.get("manifest_path") == manifest_path
            and entry.get("version") == want_ver
            and entry.get("enabled") is True
        ):
            got_actions = entry.get("actions") or []
            if len(got_actions) != len(want_actions):
                continue
            all_match = True
            for want in want_actions:
                if not any(
                    isinstance(got, dict)
                    and got.get("id") == want.get("id")
                    and got.get("contexts") == want.get("contexts")
                    and got.get("command") == want.get("command")
                    for got in got_actions
                ):
                    all_match = False
                    break
            got_panes = entry.get("panes") or []
            if all_match and len(got_panes) != len(want_panes):
                all_match = False
            if all_match:
                for want in want_panes:
                    if not any(
                        isinstance(got, dict)
                        and got.get("id") == want.get("id")
                        and got.get("placement") == want.get("placement")
                        and got.get("command") == want.get("command")
                        for got in got_panes
                    ):
                        all_match = False
                        break
            if all_match:
                return True
    return False


def _reconcile_herdr(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> None:
    if not ctx.has_bundle("dev"):
        return

    # 1. Maintain ~/.local/bin/herdr pointing directly at the active mise herdr binary.
    mise_bin = resolve_tool("mise", ctx.env, ctx.home)
    real_herdr: Path | None = None
    if mise_bin:
        res = run_cmd([mise_bin, "which", "herdr"], env=ctx.env, cwd=ctx.home, timeout=10)
        if res.returncode == 0 and res.stdout.strip():
            cand = Path(os.path.realpath(res.stdout.strip()))
            if cand.is_file() and os.access(cand, os.X_OK):
                real_herdr = cand
    if real_herdr is not None:
        local_link = ctx.home / ".local/bin/herdr"
        try:
            want_target = os.path.relpath(str(real_herdr), str(local_link.parent))
        except ValueError:
            want_target = str(real_herdr)
        if not (local_link.is_symlink() and os.readlink(local_link) == want_target):
            if local_link.exists() and not local_link.is_symlink():
                issues.append(f"herdr: {local_link} is a real file, refusing to replace")
            elif ctx.dry_run:
                actions.append(f"link {local_link} -> {want_target}")
            else:
                local_link.parent.mkdir(parents=True, exist_ok=True)
                if local_link.is_symlink():
                    local_link.unlink()
                local_link.symlink_to(want_target)
                actions.append(f"linked ~/.local/bin/herdr -> {want_target}")

    # 2. Ensure the local Herdr navigation plugin matches herdr-plugin.toml.
    plugin_dir = ctx.home / ".local/libexec/dotfiles/herdr-nav-plugin"
    manifest_file = plugin_dir / "herdr-plugin.toml"
    manifest = ctx.config.get("herdr_plugin_manifest") or {}
    registry = ctx.xdg_config / "herdr/plugins.json"
    herdr_bin = str(real_herdr) if real_herdr else resolve_tool("herdr", ctx.env, ctx.home)
    if not herdr_bin or not manifest_file.is_file():
        return
    if _herdr_registry_matches(registry, plugin_dir, manifest):
        return

    if ctx.dry_run:
        actions.append(f"herdr plugin link {plugin_dir}")
        return

    res = run_cmd([herdr_bin, "plugin", "link", str(plugin_dir)], env=ctx.env, timeout=15)
    if res.returncode != 0:
        msg = f"herdr plugin link failed: {(res.stderr or res.stdout).strip()}"
        ctx.warn(msg)
        issues.append(msg)
    else:
        actions.append("linked herdr navigation plugin")


def _reconcile_rtk_pi_extension(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> None:
    """Install or update ~/.pi/agent/extensions/rtk.ts via `rtk init` when rtk and Pi are present."""
    rtk_bin = resolve_tool("rtk", ctx.env, ctx.home)
    if not rtk_bin:
        return
    pi_agent_dir = ctx.home / ".pi/agent"
    if not pi_agent_dir.is_dir() and not resolve_tool("pi", ctx.env, ctx.home):
        return

    cmd = [rtk_bin, "init", "-g", "--agent", "pi", "--hook-only", "--auto-patch"]
    if ctx.dry_run:
        cmd.append("--dry-run")
    try:
        res = run_cmd(cmd, env=ctx.env, timeout=15)
    except (subprocess.TimeoutExpired, OSError) as exc:
        msg = f"rtk pi extension: {exc}"
        ctx.warn(msg)
        issues.append(msg)
        return
    if res.returncode != 0:
        msg = f"rtk pi extension: {(res.stderr or res.stdout).strip() or f'exit {res.returncode}'}"
        ctx.warn(msg)
        issues.append(msg)
        return

    out = (res.stdout or "").lower()
    if ctx.dry_run:
        if out.strip() and "nothing written" not in out and "already up to date" not in out:
            actions.append("sync ~/.pi/agent/extensions/rtk.ts")
    elif "already up to date" not in out:
        actions.append("synced ~/.pi/agent/extensions/rtk.ts")


def _reconcile_rtk_hooks(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> None:
    """Reconcile Pi RTK extension and wrap bare Antigravity RTK hook entries fail-open."""
    if not ctx.has_bundle("dev"):
        return
    _reconcile_rtk_pi_extension(ctx, actions, issues)
    gemini_dir = Path(ctx.env.get("GEMINI_CONFIG_DIR") or (ctx.home / ".gemini/config"))
    hooks_path = gemini_dir / "plugins/rtk/hooks.json"
    if not hooks_path.is_file():
        return
    try:
        raw = hooks_path.read_text(encoding="utf-8")
        before = json.loads(raw)
    except (OSError, json.JSONDecodeError) as exc:
        issues.append(f"rtk hooks: invalid JSON in {hooks_path} ({exc})")
        return
    if not isinstance(before, dict):
        return

    after = copy.deepcopy(before)
    changed = False
    for plugin in after.values():
        if not isinstance(plugin, dict):
            continue
        for groups in plugin.values():
            if not isinstance(groups, list):
                continue
            for group in groups:
                if not isinstance(group, dict):
                    continue
                entries = group.get("hooks")
                if not isinstance(entries, list):
                    continue
                for hook in entries:
                    if isinstance(hook, dict) and hook.get("command") == RTK_RAW_CMD:
                        hook["command"] = RTK_SAFE_CMD
                        changed = True

    if not changed:
        return
    if ctx.dry_run:
        actions.append(f"harden {hooks_path} fail-open")
        return
    atomic_write_text(hooks_path, json.dumps(after, indent=2, ensure_ascii=False) + "\n", mode=0o600)
    actions.append("hardened Antigravity RTK hook fail-open")


def _reconcile_source_repo(
    ctx: ReconcileContext,
    prev_state: dict[str, Any],
    actions: list[str],
    issues: list[str],
) -> dict[str, str]:
    """Configure git diff.age.textconv, pre-commit hooks, and pre-push secret hook."""
    src_raw = str(ctx.config.get("working_tree") or ctx.config.get("source_dir") or "").strip()
    out_digests = dict(prev_state.get("source_repo_digests") or {})
    if not src_raw:
        return out_digests
    src = Path(src_raw)
    git_bin = resolve_tool("git", ctx.env, ctx.home)
    if not git_bin or not src.is_dir():
        return out_digests

    check_git = run_cmd([git_bin, "-C", str(src), "rev-parse", "--git-dir"], env=ctx.env, timeout=10)
    if check_git.returncode != 0:
        return out_digests

    secrets = ctx.config.get("secrets") or {}
    identity_rel = str(secrets.get("ageIdentity") or ".config/chezmoi/key.txt")
    identity = ctx.home / identity_rel
    chezmoi_exe = str(ctx.config.get("chezmoi_executable") or resolve_tool("chezmoi", ctx.env, ctx.home) or "chezmoi")
    want_textconv = f"{chezmoi_exe} decrypt"

    cur_tc = run_cmd([git_bin, "-C", str(src), "config", "--get", "diff.age.textconv"], env=ctx.env, timeout=10)
    if identity.is_file():
        if cur_tc.stdout.strip() != want_textconv:
            if ctx.dry_run:
                actions.append("git config diff.age.textconv")
            else:
                res = run_cmd(
                    [git_bin, "-C", str(src), "config", "diff.age.textconv", want_textconv],
                    env=ctx.env,
                    timeout=10,
                )
                if res.returncode == 0:
                    actions.append("configured git diff.age.textconv")
                else:
                    ctx.warn(f"source-repo: could not set diff.age.textconv in {src}")
    elif cur_tc.returncode == 0 and cur_tc.stdout.strip():
        if not ctx.dry_run:
            run_cmd([git_bin, "-C", str(src), "config", "--unset", "diff.age.textconv"], env=ctx.env, timeout=10)

    # Pre-commit hooks
    pre_commit = resolve_tool("pre-commit", ctx.env, ctx.home)
    digests = ctx.config.get("digests") or {}
    want_pc_digest = str(digests.get("pre_commit_config") or "")
    hook_path_res = run_cmd([git_bin, "-C", str(src), "rev-parse", "--git-path", "hooks/pre-commit"], env=ctx.env, timeout=10)
    pc_hook = Path(hook_path_res.stdout.strip()) if hook_path_res.returncode == 0 else src / ".git/hooks/pre-commit"
    if not pc_hook.is_absolute():
        pc_hook = src / pc_hook
    if pre_commit and (not pc_hook.is_file() or out_digests.get("pre_commit_config") != want_pc_digest):
        if ctx.dry_run:
            actions.append("pre-commit install")
        else:
            res = run_cmd([pre_commit, "install"], env=ctx.env, cwd=src, timeout=30)
            if res.returncode == 0:
                out_digests["pre_commit_config"] = want_pc_digest
                actions.append("installed pre-commit hooks")
            else:
                ctx.warn(f"source-repo: pre-commit install failed in {src}")

    # Pre-push secret hook symlink
    pp_res = run_cmd([git_bin, "-C", str(src), "rev-parse", "--git-path", "hooks/pre-push"], env=ctx.env, timeout=10)
    pp_hook = Path(pp_res.stdout.strip()) if pp_res.returncode == 0 else src / ".git/hooks/pre-push"
    if not pp_hook.is_absolute():
        pp_hook = src / pp_hook
    target = src / ".github/scripts/check-secrets.py"
    if target.is_file():
        if pp_hook.is_symlink() and os.readlink(pp_hook) == str(target):
            pass
        elif pp_hook.exists() or pp_hook.is_symlink():
            ctx.warn("source-repo: an unrelated pre-push hook exists; leaving it unchanged")
        elif ctx.dry_run:
            actions.append(f"link {pp_hook} -> {target}")
        else:
            try:
                pp_hook.parent.mkdir(parents=True, exist_ok=True)
                pp_hook.symlink_to(target)
                actions.append("installed pre-push secret hook")
            except OSError as exc:
                ctx.warn(f"source-repo: could not install pre-push hook ({exc})")
    return out_digests


def _parse_plugin_version(value: Any) -> tuple[int, ...]:
    if not isinstance(value, str) or not re.fullmatch(r"[0-9]+(?:\.[0-9]+)*", value):
        raise ValueError("invalid plugin version")
    return tuple(map(int, value.split(".")))


def _plugin_metadata(source: Path, expected_id: str) -> tuple[tuple[int, ...], str]:
    with ZipFile(source) as package:
        manifest = json.loads(package.read("manifest.json"))
    if manifest["applications"]["zotero"]["id"] != expected_id:
        raise ValueError("unexpected plugin ID")
    ver_str = manifest["version"]
    return _parse_plugin_version(ver_str), ver_str


def _prune_zotero_backups(backup_dir: Path) -> None:
    backups = sorted(
        (p for p in backup_dir.glob("*.xpi") if p.is_file() and not p.is_symlink()),
        key=lambda p: p.stat().st_mtime,
        reverse=True,
    )
    for stale in backups[MAX_ZOTERO_BACKUPS:]:
        stale.unlink(missing_ok=True)


def _reconcile_zotero(
    ctx: ReconcileContext,
    actions: list[str],
    issues: list[str],
) -> tuple[str | None, str | None]:
    """Reconcile Zotero user.js symlink and downloaded .xpi plugins without blocking."""
    if not ctx.has_bundle("desktop"):
        return None, None

    zotero_root = ctx.home / ".zotero/zotero"
    shared = ctx.xdg_config / "dotfiles/zotero-user.js"
    plugins = [
        (
            "better-bibtex@iris-advies.com",
            "Better BibTeX",
            ctx.home / ".local/opt/dotfiles/better-bibtex/current/better-bibtex.xpi",
            True,
        ),
        (
            "extra-meta@dotfiles.local",
            "Extra Meta",
            ctx.home / ".local/opt/dotfiles/extra-meta/current/extra-meta.xpi",
            False,
        ),
        (
            "arxiv@allanchain.github.com",
            "arXiv Workflow",
            ctx.home / ".local/opt/dotfiles/arxiv-workflow/current/arxiv-workflow.xpi",
            True,
        ),
    ]

    profiles = ConfigParser(interpolation=None)
    try:
        with (zotero_root / "profiles.ini").open(encoding="utf-8") as handle:
            profiles.read_file(handle)
        sections = [s for s in profiles.sections() if s.startswith("Profile")]
        defaults = [s for s in sections if profiles.getboolean(s, "Default", fallback=False)]
        if len(defaults) == 1:
            section = defaults[0]
        elif not defaults and len(sections) == 1:
            section = sections[0]
        else:
            raise ValueError("cannot identify the default profile")
        profile = Path(profiles.get(section, "Path"))
        if profiles.getboolean(section, "IsRelative", fallback=True):
            profile = zotero_root / profile
        if not profile.is_dir():
            raise ValueError("default profile directory does not exist")
    except (OSError, ConfigParserError, ValueError) as exc:
        msg = f"zotero setup: profile unavailable ({exc}); open Zotero once then run `dotfiles reconcile`"
        ctx.warn(msg)
        if not ctx.dry_run:
            with contextlib.suppress(OSError):
                atomic_write_text(ctx.zotero_deferred_path, f"no_profile\n", mode=0o600)
        return "no_profile", "Open Zotero once, close it, and run `dotfiles reconcile`"

    deferred_reason: str | None = None
    retry_hint: str | None = None

    # 1. Shared user.js symlink
    if not shared.is_file():
        ctx.warn("zotero setup: shared preferences missing; retry with `dotfiles sync`")
        deferred_reason = "missing_prefs"
        retry_hint = "Run `dotfiles sync`"
    else:
        user_js = profile / "user.js"
        try:
            if user_js.is_symlink() and user_js.resolve() == shared.resolve():
                pass
            elif user_js.exists() or user_js.is_symlink():
                ctx.warn(f"zotero setup: {user_js} already exists; left it unchanged")
            elif ctx.dry_run:
                actions.append(f"link {user_js} -> {shared}")
            else:
                user_js.symlink_to(shared)
                actions.append(f"linked {user_js}")
                ctx.log(f"zotero setup: linked {user_js}; restart Zotero to load it")
        except OSError as exc:
            ctx.warn(f"zotero setup: cannot link {user_js} ({exc})")
            deferred_reason = "link_failed"
            retry_hint = "Run `dotfiles reconcile --domain integrations`"

    # 2. Plugins
    def addon_status(plugin_id: str, name: str, check_updates: bool) -> None:
        try:
            addons = json.loads((profile / "extensions.json").read_text(encoding="utf-8"))["addons"]
            addon = next((e for e in addons if e.get("id") == plugin_id), None)
            if addon and not addon.get("active"):
                ctx.warn(f"zotero setup: enable {name} in Zotero if the plugin is disabled")
            if check_updates and addon and str(addon.get("applyBackgroundUpdates")) != "0":
                ctx.warn(f"zotero setup: set automatic updates to Off for {name} in Zotero")
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            pass

    for plugin_id, name, source, check_updates in plugins:
        if not source.is_file():
            ctx.warn(f"zotero setup: {name} package missing; run `dotfiles fetch sync`")
            deferred_reason = deferred_reason or "plugin_missing"
            retry_hint = retry_hint or "Run `dotfiles fetch sync && dotfiles reconcile`"
            continue
        try:
            actual_ver, ver_str = _plugin_metadata(source, plugin_id)
            wanted = sha256_file(source)
            target = profile / "extensions" / f"{plugin_id}.xpi"
            if target.is_symlink():
                ctx.warn(f"zotero setup: {target} is a symlink; left it unchanged")
                continue
            if target.exists() and sha256_file(target) == wanted:
                addon_status(plugin_id, name, check_updates)
                continue
            if ctx.dry_run:
                actions.append(f"install Zotero plugin {name} {ver_str}")
                continue
            with (profile / ".parentlock").open("a") as lock:
                try:
                    fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    msg = f"zotero setup: close Zotero to install {name} {ver_str} (auto-applies on next Zotero launch)"
                    ctx.warn(msg)
                    issues.append(msg)
                    deferred_reason = "profile_locked"
                    retry_hint = "Close Zotero (next launch applies automatically) or run `dotfiles reconcile`"
                    continue
                if target.is_symlink():
                    ctx.warn(f"zotero setup: {target} is a symlink; left it unchanged")
                    continue
                if target.exists():
                    if _plugin_metadata(target, plugin_id)[0] > actual_ver:
                        ctx.warn(f"zotero setup: installed {name} is newer than the pin; downgrade skipped")
                        continue
                    old_hash = sha256_file(target)
                    backup_dir = ctx.state_dir / "zotero-plugins"
                    backup = backup_dir / f"{old_hash}.xpi"
                    backup_dir.mkdir(parents=True, exist_ok=True)
                    if backup.exists() and sha256_file(backup) != old_hash:
                        raise ValueError("existing plugin backup has an unexpected hash")
                    if not backup.exists():
                        shutil.copy2(target, backup)
                    if sha256_file(backup) != old_hash:
                        raise ValueError("plugin backup verification failed")
                    _prune_zotero_backups(backup_dir)
                target.parent.mkdir(parents=True, exist_ok=True)
                fd, tmp_name = tempfile.mkstemp(prefix=f".{plugin_id}-", dir=str(target.parent))
                os.close(fd)
                try:
                    shutil.copy2(source, tmp_name)
                    os.chmod(tmp_name, 0o644)
                    if sha256_file(Path(tmp_name)) != wanted:
                        raise ValueError("plugin copy verification failed")
                    os.replace(tmp_name, target)
                finally:
                    Path(tmp_name).unlink(missing_ok=True)
            actions.append(f"installed {name} {ver_str}")
            ctx.log(f"zotero setup: installed {name} {ver_str}; start Zotero to load it")
            if check_updates:
                ctx.log(f"zotero setup: enable {name} in Zotero's plugin manager and set its automatic updates to Off")
            else:
                ctx.log(f"zotero setup: enable {name} in Zotero's plugin manager if disabled")
        except (OSError, ValueError, KeyError, TypeError, BadZipFile) as exc:
            msg = f"zotero setup: {name} installation skipped ({exc})"
            ctx.warn(msg)
            issues.append(msg)
            deferred_reason = deferred_reason or "install_failed"
            retry_hint = retry_hint or "Fix or re-fetch Zotero plugin package and run `dotfiles reconcile --domain integrations`"

    if not ctx.dry_run:
        if deferred_reason:
            with contextlib.suppress(OSError):
                atomic_write_text(
                    ctx.zotero_deferred_path,
                    f"{deferred_reason}:{time.time_ns()}\n",
                    mode=0o600,
                )
        else:
            ctx.zotero_deferred_path.unlink(missing_ok=True)

    return deferred_reason, retry_hint


def reconcile_integrations(
    ctx: ReconcileContext,
    prev_entry: dict[str, Any] | None = None,
    only: set[str] | None = None,
) -> DomainOutcome:
    """Reconcile pnpm, herdr, Antigravity RTK hook, source repo, and Zotero profile."""
    prev_state = (prev_entry or {}).get("state") or {}
    actions: list[str] = []
    issues: list[str] = []
    new_state = dict(prev_state)
    deferred_reason: str | None = None
    retry_hint: str | None = None

    run_all = only is None
    if run_all or "pnpm" in only:
        _reconcile_pnpm(ctx, actions, issues)
    if run_all or "herdr" in only:
        _reconcile_herdr(ctx, actions, issues)
    if run_all or "rtk" in only:
        _reconcile_rtk_hooks(ctx, actions, issues)
    if run_all or "source_repo" in only:
        new_state["source_repo_digests"] = _reconcile_source_repo(ctx, prev_state, actions, issues)
    if run_all or "zotero" in only:
        deferred_reason, retry_hint = _reconcile_zotero(ctx, actions, issues)
        if deferred_reason:
            new_state["zotero_status"] = "deferred"
            new_state["zotero_reason"] = deferred_reason
        else:
            new_state["zotero_status"] = "ok"
            new_state.pop("zotero_reason", None)
    elif prev_state.get("zotero_status") == "deferred":
        deferred_reason = str(prev_state.get("zotero_reason") or "profile_locked")
        retry_hint = "Close Zotero (next launch applies automatically) or run `dotfiles reconcile`"

    if deferred_reason:
        return DomainOutcome(
            "integrations",
            status="deferred",
            summary=f"zotero deferred ({deferred_reason})",
            reason=deferred_reason,
            retry_hint=retry_hint,
            actions=actions,
            issues=issues,
            state=new_state,
        )
    summary = ", ".join(actions) if actions else "up to date"
    return DomainOutcome(
        "integrations",
        status="ok",
        summary=summary,
        actions=actions,
        issues=issues,
        state=new_state,
    )
