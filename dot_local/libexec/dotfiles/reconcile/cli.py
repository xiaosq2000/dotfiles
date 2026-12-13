"""CLI entry point and trigger dispatcher for dotfiles-reconcile."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import sys
from typing import Any

from .common import (
    ALL_DOMAINS,
    ConfigError,
    DomainOutcome,
    ReconcileContext,
    build_env,
    cleanup_legacy_markers,
    load_config,
    load_state,
    node_lock,
    save_state,
    xdg_dir,
)
from .integrations import reconcile_integrations
from .secrets import reconcile_secrets
from .skills import reconcile_skills
from .system import reconcile_system
from .toolchain import reconcile_toolchain
from .user_services import reconcile_user_services

HOOK_TRIGGERS = {"mise", "fetch", "zotero"}


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="dotfiles reconcile",
        description="Idempotent runtime reconciler for toolchain, skills, integrations, user services, and / system files.",
    )
    parser.add_argument(
        "--trigger",
        choices=("sync", "chezmoi", "upgrade", "mise", "fetch", "zotero", "manual"),
        default="manual",
        help="Invocation trigger (controls domain scoping and fail-open hook behavior)",
    )
    parser.add_argument(
        "--from-chezmoi",
        action="store_true",
        help="Alias for --trigger chezmoi",
    )
    parser.add_argument(
        "--domain",
        action="append",
        choices=ALL_DOMAINS,
        help="Limit reconciliation to specific domain(s) (repeatable)",
    )
    parser.add_argument(
        "--tool",
        help="Tool id for --trigger mise (zotero-mcp-server, herdr, pnpm, rtk, dotfiles-cli)",
    )
    parser.add_argument(
        "--layers",
        help="Comma-separated upgrade layers for --trigger upgrade",
    )
    parser.add_argument("--config", help="Override path to reconcile.json (for tests)")
    parser.add_argument("-n", "--dry-run", action="store_true", help="Report planned changes without modifying disk")
    parser.add_argument("-q", "--quiet", action="store_true", help="Suppress normal progress output")
    parser.add_argument("-v", "--verbose", action="store_true", help="Print detailed output")
    parser.add_argument("--json", action="store_true", help="Emit JSON summary")
    parser.add_argument("--no-sudo", action="store_true", help="Skip / system reconciliation")
    parser.add_argument("--no-initramfs", action="store_true", help="Skip initramfs rebuild")
    parser.add_argument("--no-externals", action="store_true", help="Skip dotfiles-fetch sync")
    parser.add_argument("--prune", action="store_true", default=True, help="Prune dangling agent skill symlinks")
    parser.add_argument("--no-prune", dest="prune", action="store_false", help="Do not prune dangling agent skill symlinks")
    return parser


def _build_skills_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="dotfiles agent skills",
        description="Sync packaged zotero-cli skill and link shared ~/.agents/skills across coding agents.",
    )
    parser.add_argument("--prune", action="store_true", help="Remove dangling links pointing into ~/.agents/skills")
    parser.add_argument("-n", "--dry-run", action="store_true", help="Report what would change without writing")
    parser.add_argument("-v", "--verbose", action="store_true", help="Show full skill list and per-agent details")
    return parser


def _plan_domains(ctx: ReconcileContext, explicit_domains: list[str] | None) -> list[tuple[str, set[str] | None]]:
    """Return ordered [(domain_name, sub_filter_or_None), ...] for this trigger."""
    if explicit_domains:
        chosen = set(explicit_domains)
        return [(d, None) for d in ALL_DOMAINS if d in chosen]

    if ctx.trigger == "mise":
        # Strictly unidirectional: never enter toolchain or system from a mise hook.
        if ctx.tool == "zotero-mcp-server":
            return [("skills", None)]
        if ctx.tool == "herdr":
            return [("integrations", {"herdr"})]
        if ctx.tool == "pnpm":
            return [("integrations", {"pnpm"})]
        if ctx.tool == "rtk":
            return [("integrations", {"rtk"})]
        if ctx.tool == "dotfiles-cli":
            return [("user-services", {"wg"})]
        return [("skills", None), ("integrations", {"pnpm", "herdr", "rtk"}), ("user-services", {"wg"})]

    if ctx.trigger == "fetch":
        return [("integrations", {"zotero"}), ("user-services", {"alma"})]

    if ctx.trigger == "zotero":
        return [("integrations", {"zotero"})]

    if ctx.trigger == "upgrade":
        # Reconcile downstream derived state after upgrade layers finish.
        plan: list[tuple[str, set[str] | None]] = []
        layers = ctx.layers or {"mise", "pixi", "fetch", "sheldon"}
        if "mise" in layers:
            plan.append(("skills", None))
        integ: set[str] = set()
        if "mise" in layers:
            integ.update({"pnpm", "herdr", "rtk"})
        if "fetch" in layers:
            integ.add("zotero")
        if integ:
            plan.append(("integrations", integ))
        usvc: set[str] = set()
        if "mise" in layers:
            usvc.add("wg")
        if "fetch" in layers:
            usvc.add("alma")
        if usvc:
            plan.append(("user-services", usvc))
        return plan

    # sync, chezmoi, manual: full top-down convergence.
    return [(d, None) for d in ALL_DOMAINS]


def _run_skills_subcommand(argv: list[str]) -> int:
    args = _build_skills_parser().parse_args(argv)
    env = build_env()
    home = Path(env.get("HOME") or Path.home())
    xdg_config = xdg_dir(env, "XDG_CONFIG_HOME", ".config", home)
    xdg_state = xdg_dir(env, "XDG_STATE_HOME", ".local/state", home)
    xdg_data = xdg_dir(env, "XDG_DATA_HOME", ".local/share", home)
    xdg_cache = xdg_dir(env, "XDG_CACHE_HOME", ".cache", home)
    try:
        cfg = load_config(xdg_config, required=False)
    except ConfigError as exc:
        print(f"dotfiles-reconcile: {exc}", file=sys.stderr, flush=True)
        return 1
    ctx = ReconcileContext(
        home=home,
        xdg_config=xdg_config,
        xdg_state=xdg_state,
        xdg_data=xdg_data,
        xdg_cache=xdg_cache,
        env=env,
        config=cfg,
        trigger="skills-cli",
        dry_run=args.dry_run,
        verbose=args.verbose,
        prune=args.prune,
    )
    with node_lock(env, nonblocking=False):
        outcome = reconcile_skills(ctx)
    return 0 if outcome.status != "error" else 1


def main(argv: list[str] | None = None) -> int:
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    if raw_argv and raw_argv[0] == "skills":
        return _run_skills_subcommand(raw_argv[1:])

    args = _build_parser().parse_args(raw_argv)
    trigger = "chezmoi" if args.from_chezmoi else args.trigger

    # Re-entrancy & batch short-circuit for narrow package-manager hooks (<1ms).
    if trigger in {"mise", "fetch"} and (
        os.environ.get("DOTFILES_RECONCILE_ACTIVE") == "1"
        or os.environ.get("DOTFILES_UPGRADE_BATCH") == "1"
    ):
        return 0

    env = build_env()
    home = Path(env.get("HOME") or Path.home())
    xdg_config = xdg_dir(env, "XDG_CONFIG_HOME", ".config", home)
    xdg_state = xdg_dir(env, "XDG_STATE_HOME", ".local/state", home)
    xdg_data = xdg_dir(env, "XDG_DATA_HOME", ".local/share", home)
    xdg_cache = xdg_dir(env, "XDG_CACHE_HOME", ".cache", home)
    config_override = Path(args.config) if args.config else None
    fail_open = trigger in HOOK_TRIGGERS
    try:
        cfg = load_config(xdg_config, config_override, required=True)
    except ConfigError as exc:
        if args.json:
            print(
                json.dumps(
                    {
                        "status": "error",
                        "trigger": trigger,
                        "domains": {},
                        "actions": [],
                        "error": str(exc),
                    },
                    indent=2,
                )
            )
        elif not args.quiet:
            print(f"dotfiles-reconcile: {exc}", file=sys.stderr, flush=True)
        return 0 if fail_open else 1

    layers = {p.strip().lower() for p in (args.layers or "").split(",") if p.strip()}
    ctx = ReconcileContext(
        home=home,
        xdg_config=xdg_config,
        xdg_state=xdg_state,
        xdg_data=xdg_data,
        xdg_cache=xdg_cache,
        env=env,
        config=cfg,
        trigger=trigger,
        dry_run=args.dry_run,
        quiet=args.quiet or args.json,
        verbose=args.verbose,
        no_sudo=args.no_sudo,
        no_initramfs=args.no_initramfs,
        no_externals=args.no_externals,
        prune=args.prune,
        tool=args.tool,
        layers=layers,
    )

    plan = _plan_domains(ctx, args.domain)
    if not plan:
        return 0

    outcomes: list[DomainOutcome] = []

    with node_lock(env, nonblocking=fail_open) as acquired:
        if not acquired:
            return 0
        state = load_state(ctx.state_path)
        domains_state: dict[str, Any] = state.setdefault("domains", {})

        for domain, sub_filter in plan:
            prev_entry = domains_state.get(domain) if isinstance(domains_state.get(domain), dict) else None
            try:
                if domain == "secrets":
                    outcome = reconcile_secrets(ctx)
                elif domain == "toolchain":
                    outcome = reconcile_toolchain(ctx, prev_entry=prev_entry)
                elif domain == "skills":
                    outcome = reconcile_skills(ctx)
                elif domain == "integrations":
                    outcome = reconcile_integrations(ctx, prev_entry=prev_entry, only=sub_filter)
                elif domain == "user-services":
                    outcome = reconcile_user_services(ctx, prev_entry=prev_entry, only=sub_filter)
                elif domain == "system":
                    outcome = reconcile_system(ctx)
                else:
                    continue
            except Exception as exc:  # pragma: no cover - defensive hook isolation
                outcome = DomainOutcome(
                    domain,
                    status="error",
                    summary=str(exc),
                    issues=[str(exc)],
                    state=(prev_entry or {}).get("state") if isinstance(prev_entry, dict) else None,
                )
                ctx.warn(f"{domain}: {exc}")

            outcomes.append(outcome)
            if not ctx.dry_run:
                domains_state[domain] = outcome.to_state_entry()

        if not ctx.dry_run:
            save_state(ctx.state_path, state)
            if trigger in {"sync", "chezmoi", "manual"} and args.domain is None:
                cleanup_legacy_markers(ctx.state_dir)

    if args.json:
        overall = "ok"
        if any(o.status == "error" for o in outcomes):
            overall = "error"
        elif any(o.status == "deferred" for o in outcomes):
            overall = "deferred"
        payload = {
            "status": overall,
            "trigger": trigger,
            "domains": {o.domain: o.to_state_entry() for o in outcomes},
            "actions": [a for o in outcomes for a in o.actions],
        }
        print(json.dumps(payload, indent=2))
    elif not args.quiet and (trigger in {"manual", "sync"} or args.verbose):
        for o in outcomes:
            if o.status == "skipped" and not args.verbose:
                continue
            if o.status in ("deferred", "error") or o.actions or args.verbose:
                prefix = {"ok": "ok", "deferred": "deferred", "error": "error", "skipped": "skip"}[o.status]
                print(f"  {prefix:<8} {o.domain:<14} {o.summary}", flush=True)

    if fail_open:
        return 0
    return 1 if any(o.status == "error" for o in outcomes) else 0
