"""Integrations domain: pnpm, herdr, Antigravity RTK hardening, source-repo hooks, and Zotero profile."""

from __future__ import annotations

import contextlib
import copy
import fcntl
import json
import os
import re
import subprocess
import tempfile
from configparser import ConfigParser
from configparser import Error as ConfigParserError
from fnmatch import fnmatchcase
from pathlib import Path
from typing import Any
from zipfile import BadZipFile, ZipFile

from .common import (
    DomainOutcome,
    ReconcileContext,
    atomic_write_text,
    resolve_tool,
    run_cmd,
    sha256_bytes,
    sha256_file,
)

RTK_RAW_CMD = "rtk hook antigravity"
RTK_SAFE_CMD = 'sh -c \'rtk hook antigravity 2>/dev/null || printf "%s\\n" "{\\"decision\\":\\"allow\\"}"\''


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


# Only retire files rendered by the Fetch and APT launchers, never local edits.
# Desktop hashes use the literal "$HOME" in place of the rendered home directory.
def _retire_zotero_launcher(ctx: ReconcileContext, actions: list[str]) -> None:
    launcher = ctx.home / ".local/libexec/dotfiles/zotero-launch"
    if launcher.is_symlink() or not launcher.is_file() or sha256_file(launcher) not in {
        "66ff13d76c901dd7e5b692393cd64250b98e786b78ff9e4b39053efdafd3cb89",
        "63636d36a97493ed25079fbd94d116827d7ab171429d4d157d154754078f682a",
    }:
        return
    root = Path(ctx.config.get("system_policy", {}).get("test_root_prefix") or "/")
    binary = root / "usr/bin/zotero"
    desktop = root / "usr/share/applications/zotero.desktop"
    if not (desktop.is_file() and os.access(desktop, os.R_OK) and binary.is_file() and os.access(binary, os.X_OK)):
        return
    status = run_cmd(["dpkg-query", "-W", "-f=${db:Status-Status}", "zotero"], env=ctx.env, timeout=10)
    if status.returncode != 0 or status.stdout.strip() != "installed":
        return

    apps = ctx.home / ".local/share/applications"
    old_id = "dotfiles-zotero.desktop"
    overrides = []
    for name, hashes in {
        "zotero.desktop": {"7d64b2a90eb72e5eeb03c8b0e2096a0a231674add41bc4a93843d5bb9202e9f5"},
        old_id: {
            "5bc0b753ffdf66dabbc831fddd0b27d326d526dbafdfa22d53d3e0233dd77705",
            "5b75e4fc8af711b2839b053a5cad1d4e79257872bbdc62725397aaf9a9543a51",
        },
    }.items():
        path = apps / name
        if path.is_symlink():
            return
        if path.is_file():
            data = path.read_bytes().replace(os.fsencode(ctx.home), b"$HOME")
            if sha256_bytes(data) not in hashes:
                return
            overrides.append(path)

    actions.append("hand Zotero desktop launch to the system package")
    if ctx.dry_run:
        return
    # Leave explicit user choices intact. An old desktop ID needs only a hidden alias.
    keep_alias = any(
        old_id in path.read_text(encoding="utf-8", errors="replace")
        for folder in (ctx.xdg_config, apps)
        for path in folder.glob("*mimeapps.list") if path.is_file()
    )
    for path in overrides:
        if path.name == old_id and keep_alias:
            atomic_write_text(path, "[Desktop Entry]\nType=Application\nName=Zotero\nNoDisplay=true\n"
                              "Exec=/usr/bin/zotero --url %u\nMimeType=x-scheme-handler/zotero;\n", mode=0o644)
        else:
            path.unlink()
    launcher.unlink()
    if overrides and (refresh := resolve_tool("update-desktop-database", ctx.env, ctx.home)):
        run_cmd([refresh, str(apps)], env=ctx.env, timeout=10)


def _zotero_profile(home: Path) -> Path:
    root = home / ".zotero/zotero"
    profiles = ConfigParser(interpolation=None)
    with (root / "profiles.ini").open(encoding="utf-8") as handle:
        profiles.read_file(handle)
    sections = [s for s in profiles.sections() if s.startswith("Profile")]
    defaults = [s for s in sections if profiles.getboolean(s, "Default", fallback=False)]
    choices = defaults or sections
    if len(choices) != 1:
        raise ValueError("cannot identify the default profile")
    section = choices[0]
    path = Path(profiles.get(section, "Path"))
    if profiles.getboolean(section, "IsRelative", fallback=True):
        if path.is_absolute() or ".." in path.parts or path == Path("."):
            raise ValueError("invalid relative profile path")
        path = root / path
    if not path.is_absolute() or not path.is_dir():
        raise ValueError("default profile directory does not exist")
    return path.resolve()


@contextlib.contextmanager
def _profile_lock(profile: Path):
    fd = os.open(profile / ".parentlock", os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "wb") as lock:
        fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def _download_plugin(ctx: ReconcileContext, plugin_id: str, spec: dict[str, str], path: Path) -> None:
    env = {**ctx.env, "GH_HOST": "github.com", "GH_PROMPT_DISABLED": "1", "GH_NO_UPDATE_NOTIFIER": "1"}

    def release(command: str, *args: str) -> str:
        result = run_cmd(["gh", "release", command, "--repo", spec["repo"], *args], env=env, cwd=ctx.home, timeout=120)
        if result.returncode:
            raise ValueError(f"gh release {command} failed; check network and `gh auth login`")
        return result.stdout

    info = json.loads(release("view", "--json", "tagName,assets"))
    matches = [a for a in info["assets"] if fnmatchcase(a["name"], spec["asset"])]
    if len(matches) != 1:
        raise ValueError("expected exactly one matching release asset")
    asset = matches[0]
    digest = asset.get("digest") or ""
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError("missing GitHub SHA-256")
    release("download", "--pattern", asset["name"], "--output", str(path), "--", info["tagName"])
    if digest != "sha256:" + sha256_file(path):
        raise ValueError("GitHub SHA-256 mismatch")
    with ZipFile(path) as package:
        manifest = json.loads(package.read("manifest.json"))
    app = manifest["applications"]["zotero"]
    if app["id"] != plugin_id or not manifest["version"] or not app["update_url"].startswith("https://"):
        raise ValueError("unexpected plugin ID or invalid update metadata")


def _installed_plugins(profile: Path, pending: set[str]) -> set[str]:
    extensions = profile / "extensions"
    if extensions.is_symlink():
        raise ValueError("refusing symlinked extensions directory")
    found = {key for key in pending if any(os.path.lexists(extensions / name) for name in (key, key + ".xpi"))}
    # A disabled or unpacked plugin may only be visible via Zotero's registry.
    registry = profile / "extensions.json"
    if found != pending and registry.is_file():
        addons = json.loads(registry.read_text(encoding="utf-8"))["addons"]
        found.update(pending.intersection(addon["id"] for addon in addons))
    return found


def _bootstrap_plugins(ctx: ReconcileContext, profile: Path, actions: list[str], issues: list[str]) -> None:
    specs = ctx.config.get("zotero_plugins", {})
    receipt = profile / ".dotfiles-bootstrap.json"
    if receipt.is_symlink():
        raise ValueError("refusing symlinked bootstrap record")
    records = json.loads(receipt.read_text(encoding="utf-8"))["plugins"] if receipt.exists() else []
    if not isinstance(records, list) or not all(isinstance(key, str) and key for key in records):
        raise ValueError("invalid Zotero bootstrap record")
    done = set(records)
    pending = specs.keys() - done
    if not pending:
        return  # No profile lock, plugin scans or network access after handoff.
    if any(not re.fullmatch(r"[A-Za-z0-9._+-]+@[A-Za-z0-9.-]+", key) for key in pending):
        raise ValueError("invalid Zotero plugin ID")

    def remember(ids: set[str]) -> None:
        done.update(ids)
        atomic_write_text(receipt, json.dumps({"plugins": sorted(done)}) + "\n")

    if ctx.dry_run:
        for key in sorted(pending - _installed_plugins(profile, pending)):
            if not ctx.no_externals:
                actions.append(f"bootstrap Zotero plugin {specs[key]['name']}")
        return

    with _profile_lock(profile):
        existing = _installed_plugins(profile, pending)
        if existing:
            remember(existing)
            actions.append(f"recorded {len(existing)} existing Zotero plugin(s)")
    if ctx.no_externals:
        return

    # Don't block a concurrent Zotero launch on network I/O. Recheck under
    # the lock, and publish without replacing even a racing manual install.
    for key in sorted(pending - existing):
        spec = specs[key]
        try:
            with tempfile.TemporaryDirectory(dir=profile, prefix=".dotfiles-xpi-") as tmp:
                package = Path(tmp) / "plugin.xpi"
                _download_plugin(ctx, key, spec, package)
                with _profile_lock(profile):
                    if not _installed_plugins(profile, {key}):
                        target = profile / "extensions" / f"{key}.xpi"
                        target.parent.mkdir(exist_ok=True)
                        os.link(package, target)
                        actions.append(f"installed {spec['name']}")
                        ctx.log(f"Zotero: enable {spec['name']} in Tools → Plugins")
                    remember({key})
        except BlockingIOError:
            raise
        except (OSError, subprocess.TimeoutExpired, ValueError, KeyError, TypeError, AttributeError, BadZipFile, RuntimeError) as exc:
            issues.append(f"Zotero plugin {key}: {exc}")


def _reconcile_zotero(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> str | None:
    try:
        _retire_zotero_launcher(ctx, actions)
    except (OSError, subprocess.TimeoutExpired) as exc:
        issues.append(f"Zotero desktop handoff: {exc}")

    try:
        profile = _zotero_profile(ctx.home)
    except (OSError, ConfigParserError, ValueError) as exc:
        issues.append(f"Zotero profile unavailable: {exc}")
        return "Open Zotero once, close it, then run `dotfiles sync`"

    shared = ctx.xdg_config / "dotfiles/zotero-user.js"
    user_js = profile / "user.js"
    try:
        if not shared.is_file():
            raise ValueError("shared Zotero preferences missing")
        if not (user_js.is_symlink() or user_js.exists()):
            if not ctx.dry_run:
                with _profile_lock(profile):
                    user_js.symlink_to(shared)
            actions.append(f"link {user_js} -> {shared}")
        elif not user_js.is_symlink() or user_js.resolve() != shared.resolve():
            ctx.warn(f"zotero setup: {user_js} already exists; left it unchanged")
        _bootstrap_plugins(ctx, profile, actions, issues)
    except BlockingIOError:
        return "Close Zotero and run `dotfiles sync`"
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as exc:
        issues.append(f"Zotero setup: {exc}")
    return None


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
    run_all = only is None
    if run_all or "pnpm" in only:
        _reconcile_pnpm(ctx, actions, issues)
    if run_all or "herdr" in only:
        _reconcile_herdr(ctx, actions, issues)
    if run_all or "rtk" in only:
        _reconcile_rtk_hooks(ctx, actions, issues)
    if run_all or "source_repo" in only:
        new_state["source_repo_digests"] = _reconcile_source_repo(ctx, prev_state, actions, issues)
    new_state.pop("zotero_status", None)
    new_state.pop("zotero_reason", None)
    if run_all and ctx.has_bundle("desktop"):
        before = len(issues)
        hint = _reconcile_zotero(ctx, actions, issues)
        for issue in issues[before:]:
            ctx.warn(issue)
        if hint or len(issues) != before:
            return DomainOutcome(
                "integrations", status="deferred", summary=hint or issues[before],
                retry_hint=hint or "Resolve the issue and run `dotfiles reconcile --domain integrations`",
                actions=actions, issues=issues, state=new_state,
            )
    elif not run_all and prev_entry and prev_entry.get("status") == "deferred":
        # A scoped mise hook cannot certify the rest of the integrations.
        return DomainOutcome(
            "integrations", status="deferred", summary=prev_entry.get("summary", ""),
            retry_hint=prev_entry.get("retry_hint"), actions=actions,
            issues=issues + prev_entry.get("issues", []), state=new_state,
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
