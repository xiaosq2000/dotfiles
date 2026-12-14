"""On-demand release notes / git changelog preview for upgrade plan items."""

from __future__ import annotations

import urllib.parse

from .adapters.sheldon import _plugin_dir
from .model import (
    GITHUB_RELEASE_URL_RE,
    PlanItem,
    TargetCatalog,
    format_age,
    format_bytes,
)
from .runner import github_release, run_cmd, which


def _github_repo_and_tag(item: PlanItem) -> tuple[str, str] | None:
    if item.release_url:
        m = GITHUB_RELEASE_URL_RE.match(item.release_url.strip())
        if m:
            return f"{m.group(1)}/{m.group(2)}", urllib.parse.unquote(m.group(3))
    if item.layer == "mise" and ":" in item.backend_id and item.new:
        prefix, rest = item.backend_id.split(":", 1)
        if prefix in ("github", "aqua", "ubi"):
            parts = rest.split("/")
            if len(parts) >= 2:
                return f"{parts[0]}/{parts[1]}", item.new
    return None


def _fetch_github_release_body(repo: str, tag: str, env: dict[str, str]) -> tuple[str, str] | None:
    result = github_release(repo, tag, env, timeout=5)
    if not result:
        return None
    candidate, data = result
    title = str(data.get("name") or data.get("tag_name") or candidate)
    body = str(data.get("body") or "").strip()
    return title, (body or "(release has no changelog text)")


def _sheldon_git_log(item: PlanItem, catalog: TargetCatalog, env: dict[str, str]) -> tuple[str, str] | None:
    git_bin = which("git", env)
    repo_dir = _plugin_dir(item.id, catalog, env)
    if not git_bin or repo_dir is None:
        return None
    rc, out, _ = run_cmd(
        [git_bin, "-C", str(repo_dir), "log", "--oneline", "-n", "12", "HEAD"],
        env,
        timeout=5.0,
    )
    lines = [f"Local HEAD: {item.old or '?'} -> Upstream: {item.new or '?'}"]
    if item.release_url:
        lines.append(f"Compare:    {item.release_url}")
    if rc == 0 and out.strip():
        lines.append("")
        lines.append("Recent local commits:")
        lines.extend(f"  {ln}" for ln in out.strip().splitlines()[:10])
    return f"{item.key} ({item.old or '?'} -> {item.new or '?'})", "\n".join(lines)


def fetch_item_changelog(
    item: PlanItem,
    catalog: TargetCatalog,
    env: dict[str, str],
    *,
    max_lines: int = 40,
) -> dict[str, str]:
    """Fetch a bounded, human-readable changelog or metadata summary for one PlanItem."""
    if item.layer == "sheldon":
        res = _sheldon_git_log(item, catalog, env)
        if res is not None:
            return {"key": item.key, "title": res[0], "body": res[1], "url": item.release_url or ""}

    gh_info = _github_repo_and_tag(item)
    if gh_info is not None:
        repo, tag = gh_info
        mode = (env.get("DOTFILES_UPGRADE_GITHUB_API") or "auto").strip().lower()
        if mode not in ("0", "off", "false", "no"):
            fetched = _fetch_github_release_body(repo, tag, env)
            if fetched is not None:
                title, body = fetched
                body_lines = body.splitlines()
                if len(body_lines) > max_lines:
                    body = "\n".join(body_lines[:max_lines]) + f"\n… ({len(body_lines) - max_lines} more lines)"
                return {
                    "key": item.key,
                    "title": f"{item.key} · {title}",
                    "body": body,
                    "url": item.release_url or f"https://github.com/{repo}/releases/tag/{tag}",
                }

    # Fallback metadata card (pixi conda-forge packages, direct URLs, offline mode)
    meta_lines = [
        f"Layer:    {item.layer} ({item.kind or 'item'})",
        f"Version:  {item.old or '-'} -> {item.new or '-'} ({item.status})",
    ]
    if item.size_bytes and item.size_bytes > 0:
        meta_lines.append(f"Size:     {format_bytes(item.size_bytes)}")
    age = format_age(item.published_at)
    if age:
        meta_lines.append(f"Released: {age} ({item.published_at})")
    if item.note:
        meta_lines.append(f"Note:     {item.note}")
    if item.release_url:
        meta_lines.append(f"URL:      {item.release_url}")
    return {
        "key": item.key,
        "title": f"{item.key} ({item.old or '-'} -> {item.new or '-'})",
        "body": "\n".join(meta_lines),
        "url": item.release_url or "",
    }
