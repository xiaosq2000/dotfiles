"""Integrations domain: pnpm, herdr, source-repo hooks, and Zotero profile."""

from __future__ import annotations

import contextlib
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
    cmd_err,
    resolve_tool,
    run_cmd,
    sha256_bytes,
    sha256_file,
)


def _tool_selection_state(ctx: ReconcileContext, tool_id: str) -> tuple[bool, bool]:
    """Return (should_run, strictly_selected) for a mise-managed integration tool."""
    selection = ctx.config.get("selection")
    if isinstance(selection, dict) and isinstance(selection.get("mise"), list):
        selected = tool_id in selection["mise"]
        return selected, selected
    # Minimal synthetic configs without `selection` only run opportunistically on dev hosts.
    return ctx.has_bundle("dev"), False


def _reconcile_pnpm(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> bool:
    should_run, strictly_selected = _tool_selection_state(ctx, "pnpm")
    if not should_run:
        return False
    pnpm = resolve_tool("pnpm", ctx.env, ctx.home)
    if not pnpm:
        if strictly_selected:
            issues.append("pnpm: selected in mise catalog but executable not found")
            return True
        return False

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
    if cur_bin.returncode != 0 or (cur_bin.stdout or "").strip() != str(bin_dir):
        if ctx.dry_run:
            actions.append(f"pnpm global-bin-dir -> {bin_dir}")
        else:
            res = run_cmd([pnpm, "config", "set", "global-bin-dir", str(bin_dir)], env=env, timeout=10)
            if res.returncode == 0:
                actions.append(f"pnpm global-bin-dir -> {bin_dir}")
            else:
                detail = cmd_err(res)
                msg = f"pnpm: could not set global-bin-dir: {detail}" if detail else f"pnpm: could not set global-bin-dir (exit {res.returncode})"
                issues.append(msg)

    root_res = run_cmd([pnpm, "root", "--global"], env=env, timeout=10)
    global_root = (root_res.stdout or "").strip() if root_res.returncode == 0 else ""
    if root_res.returncode != 0 or not global_root:
        detail = cmd_err(root_res)
        msg = f"pnpm: `pnpm root --global` failed (exit {root_res.returncode})"
        if detail:
            msg = f"{msg}: {detail}"
        issues.append(msg)
        return True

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
            try:
                ws_path.parent.mkdir(parents=True, exist_ok=True)
                ws_path.write_text(want_ws, encoding="utf-8")
                actions.append(f"pnpm hoisted store at {global_root}")
            except OSError as exc:
                issues.append(f"pnpm: could not write {ws_path}: {exc}")
    return True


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


def _reconcile_herdr(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> bool:
    should_run, strictly_selected = _tool_selection_state(ctx, "herdr")
    if not should_run:
        return False

    manifest = ctx.config.get("herdr_plugin_manifest") or {}
    plugin_dir = ctx.home / ".local/libexec/dotfiles/herdr-nav-plugin"
    manifest_file = plugin_dir / "herdr-plugin.toml"

    applied = False
    # 1. Maintain ~/.local/bin/herdr pointing directly at the active mise herdr binary.
    mise_bin = resolve_tool("mise", ctx.env, ctx.home)
    real_herdr: Path | None = None
    mise_which_err = ""
    if mise_bin:
        res = run_cmd([mise_bin, "which", "herdr"], env=ctx.env, cwd=ctx.home, timeout=10)
        if res.returncode == 0 and (res.stdout or "").strip():
            cand = Path(os.path.realpath((res.stdout or "").strip()))
            if cand.is_file() and os.access(cand, os.X_OK):
                real_herdr = cand
            elif strictly_selected:
                mise_which_err = f"mise which herdr returned non-executable path {cand}"
        elif strictly_selected:
            detail = cmd_err(res)
            mise_which_err = f"mise which herdr failed (exit {res.returncode})" + (f": {detail}" if detail else "")

    if real_herdr is not None:
        applied = True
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

    fallback_herdr = resolve_tool("herdr", ctx.env, ctx.home)
    shims_dir = ctx.home / ".local/share/mise/shims"
    broken_local_shim = bool(
        strictly_selected
        and mise_bin
        and real_herdr is None
        and fallback_herdr
        and Path(fallback_herdr).parent == shims_dir
    )
    herdr_bin = str(real_herdr) if real_herdr else fallback_herdr
    if not herdr_bin or broken_local_shim:
        if strictly_selected:
            msg = f"herdr: {mise_which_err}" if mise_which_err else "herdr: selected in mise catalog but executable not found"
            issues.append(msg)
            return True
        return applied

    # 2. Ensure the local Herdr navigation plugin matches herdr-plugin.toml.
    if "herdr_plugin_manifest" in ctx.config and not manifest:
        return applied or strictly_selected
    registry = ctx.xdg_config / "herdr/plugins.json"
    if not manifest_file.is_file():
        return applied or strictly_selected
    applied = True
    if _herdr_registry_matches(registry, plugin_dir, manifest):
        return applied

    if ctx.dry_run:
        actions.append(f"herdr plugin link {plugin_dir}")
        return applied

    res = run_cmd([herdr_bin, "plugin", "link", str(plugin_dir)], env=ctx.env, timeout=15)
    if res.returncode != 0:
        detail = cmd_err(res)
        msg = f"herdr plugin link failed: {detail}" if detail else f"herdr plugin link failed (exit {res.returncode})"
        issues.append(msg)
    else:
        actions.append("linked herdr navigation plugin")
    return applied


def _reconcile_source_repo(
    ctx: ReconcileContext,
    prev_state: dict[str, Any],
    actions: list[str],
    issues: list[str],
) -> tuple[dict[str, str], bool]:
    """Configure git diff.age.textconv, pre-commit hooks, and pre-push secret hook."""
    src_raw = str(ctx.config.get("working_tree") or ctx.config.get("source_dir") or "").strip()
    out_digests = dict(prev_state.get("source_repo_digests") or {})
    if not src_raw:
        return out_digests, False
    src = Path(src_raw)
    git_bin = resolve_tool("git", ctx.env, ctx.home)
    if not git_bin or not src.is_dir():
        return out_digests, False

    check_git = run_cmd([git_bin, "-C", str(src), "rev-parse", "--git-dir"], env=ctx.env, timeout=10)
    if check_git.returncode != 0:
        return out_digests, False

    applied = False
    secrets = ctx.config.get("secrets") or {}
    identity_rel = str(secrets.get("ageIdentity") or ".config/chezmoi/key.txt")
    identity = ctx.home / identity_rel
    chezmoi_exe = resolve_tool("chezmoi", ctx.env, ctx.home) or "chezmoi"
    want_textconv = f"{chezmoi_exe} decrypt"

    cur_tc = run_cmd([git_bin, "-C", str(src), "config", "--local", "--get", "diff.age.textconv"], env=ctx.env, timeout=10)
    if cur_tc.returncode not in (0, 1):
        applied = True
        detail = cmd_err(cur_tc)
        msg = f"source-repo: could not read local diff.age.textconv in {src}"
        if detail:
            msg = f"{msg}: {detail}"
        issues.append(msg)
    elif identity.is_file():
        applied = True
        if cur_tc.returncode != 0 or (cur_tc.stdout or "").strip() != want_textconv:
            if ctx.dry_run:
                actions.append("git config diff.age.textconv")
            else:
                res = run_cmd(
                    [git_bin, "-C", str(src), "config", "--local", "diff.age.textconv", want_textconv],
                    env=ctx.env,
                    timeout=10,
                )
                if res.returncode == 0:
                    actions.append("configured git diff.age.textconv")
                else:
                    detail = cmd_err(res)
                    msg = f"source-repo: could not set diff.age.textconv in {src}"
                    if detail:
                        msg = f"{msg}: {detail}"
                    issues.append(msg)
    elif cur_tc.returncode == 0 and (cur_tc.stdout or "").strip():
        applied = True
        if ctx.dry_run:
            actions.append("git config --unset diff.age.textconv")
        else:
            res = run_cmd(
                [git_bin, "-C", str(src), "config", "--local", "--unset", "diff.age.textconv"],
                env=ctx.env,
                timeout=10,
            )
            if res.returncode == 0:
                actions.append("unset git diff.age.textconv")
            else:
                detail = cmd_err(res)
                msg = f"source-repo: could not unset diff.age.textconv in {src}"
                if detail:
                    msg = f"{msg}: {detail}"
                issues.append(msg)

    # Pre-commit hooks
    pre_commit = resolve_tool("pre-commit", ctx.env, ctx.home)
    pre_commit_cfg = src / ".pre-commit-config.yaml"
    digests = ctx.config.get("digests") or {}
    want_pc_digest = str(digests.get("pre_commit_config") or "")
    hook_path_res = run_cmd([git_bin, "-C", str(src), "rev-parse", "--git-path", "hooks/pre-commit"], env=ctx.env, timeout=10)
    pc_hook = Path((hook_path_res.stdout or "").strip()) if hook_path_res.returncode == 0 else src / ".git/hooks/pre-commit"
    if not pc_hook.is_absolute():
        pc_hook = src / pc_hook
    if pre_commit and pre_commit_cfg.is_file():
        applied = True
        if not pc_hook.is_file() or out_digests.get("pre_commit_config") != want_pc_digest:
            if ctx.dry_run:
                actions.append("pre-commit install")
            else:
                res = run_cmd([pre_commit, "install"], env=ctx.env, cwd=src, timeout=30)
                if res.returncode == 0:
                    out_digests["pre_commit_config"] = want_pc_digest
                    actions.append("installed pre-commit hooks")
                else:
                    detail = cmd_err(res)
                    msg = f"source-repo: pre-commit install failed in {src}"
                    if detail:
                        msg = f"{msg}: {detail}"
                    issues.append(msg)

    # Pre-push secret hook symlink
    pp_res = run_cmd([git_bin, "-C", str(src), "rev-parse", "--git-path", "hooks/pre-push"], env=ctx.env, timeout=10)
    pp_hook = Path((pp_res.stdout or "").strip()) if pp_res.returncode == 0 else src / ".git/hooks/pre-push"
    if not pp_hook.is_absolute():
        pp_hook = src / pp_hook
    target = src / ".github/scripts/check-secrets.py"
    if target.is_file():
        applied = True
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
                issues.append(f"source-repo: could not install pre-push hook ({exc})")
    return out_digests, applied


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


def _bootstrap_plugins(ctx: ReconcileContext, profile: Path, actions: list[str], issues: list[str]) -> bool:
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
        return False  # No profile lock, plugin scans or network access after handoff.
    if any(not re.fullmatch(r"[A-Za-z0-9._+-]+@[A-Za-z0-9.-]+", key) for key in pending):
        raise ValueError("invalid Zotero plugin ID")

    def remember(ids: set[str]) -> None:
        done.update(ids)
        atomic_write_text(receipt, json.dumps({"plugins": sorted(done)}) + "\n")

    if ctx.dry_run:
        for key in sorted(pending - _installed_plugins(profile, pending)):
            if not ctx.no_externals:
                actions.append(f"bootstrap Zotero plugin {specs[key]['name']}")
        return False

    with _profile_lock(profile):
        existing = _installed_plugins(profile, pending)
        if existing:
            remember(existing)
            actions.append(f"recorded {len(existing)} existing Zotero plugin(s)")
    remaining = pending - existing
    if ctx.no_externals:
        return bool(remaining)

    # Don't block a concurrent Zotero launch on network I/O. Recheck under
    # the lock, and publish without replacing even a racing manual install.
    for key in sorted(remaining):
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
    return False


def _reconcile_zotero(ctx: ReconcileContext, actions: list[str], issues: list[str]) -> tuple[str | None, str | None, str | None]:
    before = len(issues)
    try:
        _retire_zotero_launcher(ctx, actions)
    except (OSError, subprocess.TimeoutExpired) as exc:
        issues.append(f"Zotero desktop handoff: {exc}")

    try:
        profile = _zotero_profile(ctx.home)
    except (OSError, ConfigParserError, ValueError) as exc:
        issues.append(f"Zotero profile unavailable: {exc}")
        return (
            "zotero_profile_missing",
            "Zotero profile unavailable",
            "Open Zotero once, close it, then run `dotfiles sync`",
        )

    shared = ctx.xdg_config / "dotfiles/zotero-user.js"
    user_js = profile / "user.js"
    externals_skipped = False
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
        externals_skipped = _bootstrap_plugins(ctx, profile, actions, issues)
    except BlockingIOError:
        return ("zotero_locked", "Zotero is running", "Close Zotero and run `dotfiles sync`")
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as exc:
        issues.append(f"Zotero setup: {exc}")

    if len(issues) != before:
        return ("zotero_plugin_failed", issues[before], "Resolve the issue and run `dotfiles sync`")
    if externals_skipped:
        return (
            "zotero_externals_skipped",
            "Zotero plugins skipped (--no-externals)",
            "Run `dotfiles sync` without `--no-externals`",
        )
    return (None, None, None)


def persisted_integrations_entry(outcome: DomainOutcome) -> dict[str, Any]:
    """Derive persisted reconcile-state.json entry from merged per-item integration states."""
    state = outcome.state if isinstance(outcome.state, dict) else {}
    items = state.get("items")
    if not isinstance(items, dict):
        return outcome.to_state_entry()

    order = ("pnpm", "herdr", "source_repo", "zotero")
    ordered_items = [items[k] for k in order if isinstance(items.get(k), dict)] + [
        v for k, v in items.items() if k not in order and isinstance(v, dict)
    ]

    error_items = [it for it in ordered_items if it.get("status") == "error"]
    deferred_items = [it for it in ordered_items if it.get("status") == "deferred"]

    if error_items:
        all_issues: list[str] = []
        for it in (*error_items, *deferred_items):
            for iss in it.get("issues") or []:
                if isinstance(iss, str) and iss not in all_issues:
                    all_issues.append(iss)
        first = error_items[0]
        summary = (
            str(first.get("summary") or "integration failed")
            if len(error_items) == 1
            else f"{len(error_items)} integration error(s)"
        )
        return {
            "status": "error",
            "summary": summary,
            "reason": str(first.get("reason") or "integration_failed"),
            "retry_hint": str(first.get("retry_hint") or "Resolve the issue and run `dotfiles sync`"),
            "issues": all_issues,
            "state": state,
        }

    if deferred_items:
        all_issues = []
        for it in deferred_items:
            for iss in it.get("issues") or []:
                if isinstance(iss, str) and iss not in all_issues:
                    all_issues.append(iss)
        first = deferred_items[0]
        entry: dict[str, Any] = {
            "status": "deferred",
            "summary": str(first.get("summary") or "Zotero setup deferred"),
            "issues": all_issues,
            "state": state,
        }
        if first.get("reason"):
            entry["reason"] = str(first["reason"])
        if first.get("retry_hint"):
            entry["retry_hint"] = str(first["retry_hint"])
        return entry

    if ordered_items:
        return {
            "status": "ok",
            "summary": outcome.summary or "up to date",
            "issues": [],
            "state": state,
        }

    return outcome.to_state_entry()


def _error_item_record(item_issues: list[str]) -> dict[str, Any]:
    return {
        "status": "error",
        "summary": item_issues[0] if len(item_issues) == 1 else f"{len(item_issues)} error(s)",
        "reason": "integration_failed",
        "retry_hint": "Resolve the issue and run `dotfiles sync`",
        "issues": list(item_issues),
    }


def reconcile_integrations(
    ctx: ReconcileContext,
    prev_entry: dict[str, Any] | None = None,
    only: set[str] | None = None,
) -> DomainOutcome:
    """Reconcile pnpm, herdr, source repo, and Zotero profile."""
    prev_state = (prev_entry or {}).get("state") or {}
    actions: list[str] = []
    fatal_issues: list[str] = []
    zotero_issues: list[str] = []
    new_state = dict(prev_state)
    new_state.pop("zotero_status", None)
    new_state.pop("zotero_reason", None)
    raw_prev_items = prev_state.get("items")
    items: dict[str, dict[str, Any]] = (
        {str(k): dict(v) for k, v in raw_prev_items.items() if isinstance(v, dict)}
        if isinstance(raw_prev_items, dict)
        else {}
    )
    run_all = only is None
    if (
        not run_all
        and not items
        and isinstance(prev_entry, dict)
        and prev_entry.get("status") == "deferred"
    ):
        # Preserve legacy pre-items deferred state (e.g. Zotero) across scoped runs.
        items["zotero"] = {
            "status": "deferred",
            "summary": str(prev_entry.get("summary") or "Zotero setup deferred"),
            "reason": str(prev_entry.get("reason") or "zotero_deferred"),
            "retry_hint": str(prev_entry.get("retry_hint") or "Run `dotfiles sync`"),
            "issues": list(prev_entry.get("issues") or []),
        }

    applied = False

    if run_all or "pnpm" in only:
        pnpm_issues: list[str] = []
        pnpm_applied = _reconcile_pnpm(ctx, actions, pnpm_issues)
        if pnpm_issues:
            applied = True
            fatal_issues.extend(pnpm_issues)
            items["pnpm"] = _error_item_record(pnpm_issues)
        elif pnpm_applied:
            applied = True
            items["pnpm"] = {"status": "ok"}
        else:
            items.pop("pnpm", None)

    if run_all or "herdr" in only:
        herdr_issues: list[str] = []
        herdr_applied = _reconcile_herdr(ctx, actions, herdr_issues)
        if herdr_issues:
            applied = True
            fatal_issues.extend(herdr_issues)
            items["herdr"] = _error_item_record(herdr_issues)
        elif herdr_applied:
            applied = True
            items["herdr"] = {"status": "ok"}
        else:
            items.pop("herdr", None)

    if run_all or "source_repo" in only:
        sr_issues: list[str] = []
        sr_digests, sr_applied = _reconcile_source_repo(ctx, prev_state, actions, sr_issues)
        new_state["source_repo_digests"] = sr_digests
        if sr_issues:
            applied = True
            fatal_issues.extend(sr_issues)
            items["source_repo"] = _error_item_record(sr_issues)
        elif sr_applied:
            applied = True
            items["source_repo"] = {"status": "ok"}
        else:
            items.pop("source_repo", None)

    zotero_reason: str | None = None
    zotero_summary: str | None = None
    zotero_hint: str | None = None
    if run_all:
        if ctx.has_bundle("desktop"):
            applied = True
            zotero_reason, zotero_summary, zotero_hint = _reconcile_zotero(ctx, actions, zotero_issues)
            for issue in zotero_issues:
                ctx.warn(issue)
            if zotero_reason is not None:
                items["zotero"] = {
                    "status": "deferred",
                    "summary": zotero_summary or "Zotero setup deferred",
                    "reason": zotero_reason,
                    "retry_hint": zotero_hint or "Resolve the issue and run `dotfiles sync`",
                    "issues": list(zotero_issues),
                }
            else:
                items["zotero"] = {"status": "ok"}
        else:
            items.pop("zotero", None)

    new_state["items"] = items

    if fatal_issues:
        for issue in fatal_issues:
            ctx.warn(issue)
        return DomainOutcome(
            "integrations",
            status="error",
            summary=fatal_issues[0] if len(fatal_issues) == 1 else f"{len(fatal_issues)} integration error(s)",
            reason="integration_failed",
            retry_hint="Resolve the issue and run `dotfiles sync`",
            actions=actions,
            issues=[*fatal_issues, *zotero_issues],
            state=new_state,
        )

    if zotero_reason is not None:
        return DomainOutcome(
            "integrations",
            status="deferred",
            summary=zotero_summary or "Zotero setup deferred",
            reason=zotero_reason,
            retry_hint=zotero_hint or "Resolve the issue and run `dotfiles sync`",
            actions=actions,
            issues=zotero_issues,
            state=new_state,
        )

    if not applied and not actions:
        return DomainOutcome(
            "integrations",
            status="ok",
            summary="up to date",
            reason="not_selected",
            actions=actions,
            issues=[],
            state=new_state,
        )

    summary = ", ".join(actions) if actions else "up to date"
    return DomainOutcome(
        "integrations",
        status="ok",
        summary=summary,
        actions=actions,
        issues=[],
        state=new_state,
    )
