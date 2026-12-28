"""Skills domain: sync packaged zotero-cli skill and link shared agent skills."""

from __future__ import annotations

import filecmp
import os
import shutil
from pathlib import Path

from .common import DomainOutcome, ReconcileContext, resolve_tool, run_cmd


def _resolve_zotero_mcp_python(ctx: ReconcileContext) -> str | None:
    mise_bin = resolve_tool("mise", ctx.env, ctx.home)
    zotero_bin: str | None = None
    if mise_bin:
        res = run_cmd([mise_bin, "which", "zotero-mcp"], env=ctx.env, cwd=ctx.home, timeout=10)
        if res.returncode == 0 and res.stdout.strip():
            zotero_bin = res.stdout.strip()
    if not zotero_bin:
        zotero_bin = resolve_tool("zotero-mcp", ctx.env, ctx.home)
    if not zotero_bin:
        return None

    real_bin = Path(os.path.realpath(zotero_bin))
    for name in ("python", "python3"):
        cand = real_bin.parent / name
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)

    try:
        first_line = real_bin.read_text(encoding="utf-8", errors="replace").splitlines()[0]
    except (OSError, IndexError):
        return None
    if first_line.startswith("#!"):
        cand_str = first_line[2:].strip().split()[0]
        cand = Path(cand_str)
        if cand.name != "env" and cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    return None


def _has_agents_selected(ctx: ReconcileContext) -> bool:
    selection = ctx.config.get("selection")
    if isinstance(selection, dict) and isinstance(selection.get("mise"), list):
        return bool({"claude-code", "codex", "agy", "pi"} & set(selection["mise"]))
    return ctx.has_bundle("agents")


def _has_zotero_mcp_selected(ctx: ReconcileContext) -> bool:
    selection = ctx.config.get("selection")
    if isinstance(selection, dict) and isinstance(selection.get("mise"), list):
        return "zotero-mcp-server" in selection["mise"]
    return ctx.has_bundle("desktop")


def _sync_zotero_cli_skill(ctx: ReconcileContext, actions: list[str], warnings: list[str]) -> None:
    """Copy packaged zotero_mcp/skills/zotero-cli into ~/.agents/skills/zotero-cli."""
    if ctx.config and not (_has_zotero_mcp_selected(ctx) and _has_agents_selected(ctx)):
        return

    py = _resolve_zotero_mcp_python(ctx)
    if not py:
        return

    probe = run_cmd(
        [
            py,
            "-I",
            "-c",
            "import pathlib, zotero_mcp; print(pathlib.Path(zotero_mcp.__file__).resolve().parent / 'skills' / 'zotero-cli')",
        ],
        env=ctx.env,
        cwd=Path("/"),
        timeout=10,
    )
    if probe.returncode != 0 or not probe.stdout.strip():
        warnings.append(f"zotero-mcp skill: cannot locate zotero_mcp package ({probe.stderr.strip()})")
        return

    src = Path(probe.stdout.strip())
    if not (src / "SKILL.md").is_file():
        warnings.append(f"zotero-mcp skill: packaged skill missing under {src}")
        return

    skills_root = Path(ctx.env.get("AGENT_SKILLS_ROOT") or (ctx.home / ".agents/skills"))
    dst = skills_root / "zotero-cli"
    changed = not dst.is_dir()
    if not changed:
        src_files = {p.relative_to(src) for p in src.rglob("*") if p.is_file()}
        dst_files = {p.relative_to(dst) for p in dst.rglob("*") if p.is_file()}
        if src_files != dst_files or any(
            not filecmp.cmp(src / rel, dst / rel, shallow=False) for rel in src_files
        ):
            changed = True

    if not changed:
        return

    if ctx.dry_run:
        actions.append(f"sync    zotero-cli skill -> {dst}")
        return

    if dst.exists() or dst.is_symlink():
        if dst.is_symlink() or dst.is_file():
            dst.unlink()
        else:
            shutil.rmtree(dst)
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copytree(src, dst)
    actions.append(f"synced  zotero-cli skill -> {dst}")


def _link_target(agent_dir: Path, skill_path: Path) -> str:
    try:
        return os.path.relpath(str(skill_path), str(agent_dir))
    except ValueError:
        return str(skill_path)


def reconcile_skills(ctx: ReconcileContext) -> DomainOutcome:
    """Sync packaged zotero-cli skill and symlink ~/.agents/skills/* across agents."""
    if ctx.config and not _has_agents_selected(ctx):
        return DomainOutcome("skills", status="ok", summary="agents bundle not selected", reason="not_selected")

    actions: list[str] = []
    warnings: list[str] = []
    notes: list[str] = []

    _sync_zotero_cli_skill(ctx, actions, warnings)

    skills_root_raw = ctx.env.get("AGENT_SKILLS_ROOT") or str(ctx.home / ".agents/skills")
    raw_root = Path(skills_root_raw)
    if not raw_root.exists() and not raw_root.is_symlink():
        summary = "no skills directory"
        if ctx.trigger == "skills-cli" or ctx.verbose:
            ctx.log(f"agent skills  {summary} ({raw_root})")
        return DomainOutcome("skills", status="ok", summary=summary, reason="not_selected", actions=actions, issues=warnings)
    skills_root = Path(os.path.realpath(skills_root_raw))
    if not skills_root.is_dir():
        msg = f"canonical skills path is not a directory: {raw_root}"
        ctx.warn(f"agent skills: {msg}")
        return DomainOutcome("skills", status="error", summary=msg, actions=actions, issues=[*warnings, msg])

    skills: list[str] = []
    for candidate in sorted(skills_root.iterdir()):
        if not candidate.is_dir():
            continue
        if (candidate / "SKILL.md").is_file():
            skills.append(candidate.name)
        else:
            warnings.append(f"{candidate.name} has no SKILL.md, skipping")

    if not skills:
        ctx.warn(f"agent skills: no skills found in {skills_root}")
        return DomainOutcome("skills", status="ok", summary="no skills found", reason="not_selected", issues=warnings)

    claude_dir = Path(ctx.env.get("CLAUDE_CONFIG_DIR") or (ctx.home / ".claude")) / "skills"
    codex_dir = Path(ctx.env.get("CODEX_HOME") or (ctx.home / ".codex")) / "skills"
    agy_dir = Path(ctx.env.get("GEMINI_CONFIG_DIR") or (ctx.home / ".gemini/config")) / "skills"

    # When running with an agents bundle config, link all three symlink-based agents
    # unconditionally so pass-1 bootstrap never depends on binary install order.
    # In standalone CLI mode without config, follow installed binaries cleanly.
    agents_managed = bool(ctx.config and _has_agents_selected(ctx))
    targets: list[tuple[str, Path]] = []
    if agents_managed or resolve_tool("claude", ctx.env, ctx.home):
        targets.append(("claude", claude_dir))
    else:
        notes.append("claude not installed, skipping")

    if agents_managed or resolve_tool("codex", ctx.env, ctx.home):
        targets.append(("codex", codex_dir))
    else:
        notes.append("codex not installed, skipping")

    if agents_managed or resolve_tool("pi", ctx.env, ctx.home):
        notes.append(f"pi reads {skills_root} natively, no links needed")
    else:
        notes.append("pi not installed, skipping")

    if agents_managed or resolve_tool("agy", ctx.env, ctx.home) or resolve_tool("antigravity", ctx.env, ctx.home):
        targets.append(("agy", agy_dir))
    else:
        notes.append("agy not installed, skipping")

    linked = 0
    updated = 0
    skipped = 0
    pruned = 0
    conflicts = 0

    for agent, agent_dir in targets:
        if not agent_dir.is_dir():
            if ctx.dry_run:
                actions.append(f"mkdir   {agent_dir}")
            else:
                agent_dir.mkdir(parents=True, exist_ok=True)

        for name in skills:
            link = agent_dir / name
            want = _link_target(agent_dir, skills_root / name)
            if link.is_symlink():
                have = os.readlink(link)
                if have == want:
                    skipped += 1
                    continue
                if ctx.dry_run:
                    actions.append(f"relink  {agent}/{name} ({have} -> {want})")
                else:
                    link.unlink()
                    link.symlink_to(want)
                    actions.append(f"relinked  {agent}/{name}")
                updated += 1
            elif link.exists():
                warnings.append(
                    f"{agent}/{name} is a real path, not a link; move or delete {link}, then rerun"
                )
                conflicts += 1
            else:
                if ctx.dry_run:
                    actions.append(f"link    {agent}/{name} -> {want}")
                else:
                    link.symlink_to(want)
                    actions.append(f"linked    {agent}/{name}")
                linked += 1

        if ctx.prune and agent_dir.is_dir():
            for entry in sorted(agent_dir.iterdir()):
                if not entry.is_symlink():
                    continue
                resolved = Path(os.path.realpath(entry))
                try:
                    resolved.relative_to(skills_root)
                except ValueError:
                    continue
                if entry.exists():
                    continue
                if ctx.dry_run:
                    actions.append(f"prune   dangling {agent}/{entry.name}")
                else:
                    entry.unlink()
                    actions.append(f"pruned    dangling {agent}/{entry.name}")
                pruned += 1

    total_links = linked + updated + skipped

    if conflicts > 0:
        summary = f"{conflicts} conflict(s)"
        ctx.warn(f"agent skills: {summary}")
        for line in actions:
            ctx.log(f"  | {line}")
        for w in warnings:
            ctx.warn(f"  | {w}")
        return DomainOutcome("skills", status="error", summary=summary, actions=actions, issues=warnings)

    if ctx.dry_run:
        summary = f"{len(skills)} skills · {len(actions)} pending"
        ctx.log(f"agent skills (dry-run)  {summary}")
        for line in actions:
            ctx.log(f"  | {line}")
        for w in warnings:
            ctx.warn(f"  | {w}")
        if ctx.verbose:
            ctx.log(f"  | skills: {' '.join(skills)}")
            for n in notes:
                ctx.log(f"  | {n}")
        return DomainOutcome("skills", status="ok", summary=summary, actions=actions, issues=warnings)

    if ctx.verbose or actions or warnings:
        parts = []
        if linked:
            parts.append(f"+{linked} linked")
        if updated:
            parts.append(f"{updated} relinked")
        if pruned:
            parts.append(f"-{pruned} pruned")
        extra = f" ({' '.join(parts)})" if parts else ""
        summary = f"{len(skills)} skills · {total_links} linked{extra}"
        ctx.log(f"agent skills  {summary}")
        for line in actions:
            ctx.log(f"  | {line}")
        for w in warnings:
            ctx.warn(f"  | {w}")
        if ctx.verbose:
            ctx.log(f"  | root: {skills_root}")
            ctx.log(f"  | skills: {' '.join(skills)}")
            for n in notes:
                ctx.log(f"  | {n}")
    else:
        summary = f"{len(skills)} skills · {total_links} links ok"
        if ctx.trigger == "skills-cli":
            ctx.log(f"agent skills  {summary}")

    return DomainOutcome("skills", status="ok", summary=summary, actions=actions, issues=warnings)
