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
from .handoff import reconcile_companions
from .integrations import persisted_integrations_entry, reconcile_integrations
from .secrets import reconcile_secrets
from .skills import reconcile_skills
from .system import reconcile_system
from .toolchain import reconcile_toolchain
from .user_services import persisted_user_services_entry, reconcile_user_services

HOOK_TRIGGERS = {"mise", "fetch"}

MISE_ROUTES: dict[str, tuple[tuple[str, frozenset[str] | None], ...]] = {
    "zotero-mcp-server": (("skills", None),),
    "herdr": (("integrations", frozenset({"herdr"})),),
    "pnpm": (("integrations", frozenset({"pnpm"})),),
    "dotfiles": (("user-services", frozenset({"wg"})),),
}
FETCH_ROUTES: dict[str, tuple[tuple[str, frozenset[str] | None], ...]] = {
    "alma-server": (("user-services", frozenset({"alma"})),),
}

_STATUS_SEVERITY = {"skipped": 0, "ok": 1, "deferred": 2, "error": 3}


class _SingleTriggerAction(argparse.Action):
    """Reject repeated --trigger flags rather than letting a later flag widen scope."""

    def __call__(
        self,
        parser: argparse.ArgumentParser,
        namespace: argparse.Namespace,
        values: Any,
        option_string: str | None = None,
    ) -> None:
        if getattr(namespace, self.dest, None) is not None:
            parser.error(f"argument {option_string}: may only be specified once")
        setattr(namespace, self.dest, values)


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="dotfiles reconcile",
        description="Idempotent runtime reconciler for toolchain, skills, integrations, user services, and / system files.",
    )
    trigger_group = parser.add_mutually_exclusive_group()
    trigger_group.add_argument(
        "--trigger",
        action=_SingleTriggerAction,
        choices=("sync", "chezmoi", "upgrade", "mise", "fetch", "manual"),
        default=None,
        help="Invocation trigger (controls domain scoping and fail-open hook behavior)",
    )
    trigger_group.add_argument(
        "--from-chezmoi",
        action="store_true",
        help="Alias for --trigger chezmoi",
    )
    parser.add_argument(
        "--domain",
        action="append",
        choices=(*ALL_DOMAINS, "companions"),
        help="Limit reconciliation to specific domain(s) (repeatable)",
    )
    parser.add_argument(
        "--tool",
        action="append",
        help="Tool id(s) for --trigger mise/fetch (repeatable or comma-separated)",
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
    parser.add_argument("--no-externals", action="store_true", help="Skip Fetch sync and Zotero plugin downloads")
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


def _parse_tools(raw_tools: list[str] | None) -> tuple[str, ...]:
    if raw_tools is None:
        return ()
    tools: list[str] = []
    for raw in raw_tools:
        for part in raw.split(","):
            tok = part.strip()
            if tok and tok not in tools:
                tools.append(tok)
    return tuple(tools) if tools else ("",)


def _requested_tools(ctx: ReconcileContext) -> tuple[str, ...]:
    if ctx.tools:
        return ctx.tools
    if ctx.tool is not None:
        return (ctx.tool,)
    return ()


def _merge_route_targets(
    allowed: dict[str, set[str] | None],
    targets: tuple[tuple[str, frozenset[str] | None], ...],
) -> None:
    for domain, sub_filter in targets:
        if domain not in allowed:
            allowed[domain] = None if sub_filter is None else set(sub_filter)
        elif allowed[domain] is None or sub_filter is None:
            allowed[domain] = None
        else:
            allowed[domain].update(sub_filter)


def _plan_domains(ctx: ReconcileContext, explicit_domains: list[str] | None) -> list[tuple[str, set[str] | None]]:
    """Return ordered [(domain_name, sub_filter_or_None), ...] for effective_scope = allowed ∩ requested."""
    allowed: dict[str, set[str] | None] = {}

    if ctx.trigger == "mise":
        # Strictly unidirectional: never enter toolchain, system, or secrets from a mise hook.
        req_tools = _requested_tools(ctx)
        if req_tools:
            for tool_id in req_tools:
                targets = MISE_ROUTES.get(tool_id)
                if targets:
                    _merge_route_targets(allowed, targets)
        else:
            for targets in MISE_ROUTES.values():
                _merge_route_targets(allowed, targets)
    elif ctx.trigger == "fetch":
        req_tools = _requested_tools(ctx)
        if req_tools:
            for tool_id in req_tools:
                targets = FETCH_ROUTES.get(tool_id)
                if targets:
                    _merge_route_targets(allowed, targets)
        else:
            _merge_route_targets(allowed, FETCH_ROUTES["alma-server"])
    elif ctx.trigger == "upgrade":
        # Reconcile downstream derived state after upgrade layers finish.
        layers = ctx.layers or {"mise", "pixi", "fetch", "sheldon"}
        if "mise" in layers:
            for targets in MISE_ROUTES.values():
                _merge_route_targets(allowed, targets)
        if "fetch" in layers:
            for targets in FETCH_ROUTES.values():
                _merge_route_targets(allowed, targets)
    else:
        # sync, chezmoi, manual: full top-down convergence.
        allowed = {d: None for d in (*ALL_DOMAINS, "companions")}

    if explicit_domains:
        requested = set(explicit_domains)
        allowed = {d: sub for d, sub in allowed.items() if d in requested}

    return [(d, allowed[d]) for d in (*ALL_DOMAINS, "companions") if d in allowed]


def _merge_domain_state_entry(
    domain: str,
    prev_entry: dict[str, Any] | None,
    outcome: DomainOutcome,
    sub_filter: set[str] | None,
) -> dict[str, Any]:
    """Persist domain state without letting a narrow scoped run clear an unrelated deferral or error."""
    if domain == "integrations":
        return persisted_integrations_entry(outcome)
    if domain == "user-services":
        return persisted_user_services_entry(outcome, prev_entry, sub_filter)
    new_entry = outcome.to_state_entry()
    if sub_filter is None or not isinstance(prev_entry, dict):
        return new_entry
    prev_status = str(prev_entry.get("status") or "")
    if (
        prev_status in {"deferred", "error"}
        and _STATUS_SEVERITY.get(prev_status, 0) > _STATUS_SEVERITY.get(outcome.status, 0)
    ):
        merged = dict(prev_entry)
        if outcome.state is not None:
            merged["state"] = outcome.state
        return merged
    return new_entry


def _emit_empty_json(trigger: str) -> None:
    print(
        json.dumps(
            {
                "status": "ok",
                "trigger": trigger,
                "domains": {},
                "actions": [],
            },
            indent=2,
        )
    )


def _run_skills_subcommand(argv: list[str]) -> int:
    args = _build_skills_parser().parse_args(argv)
    env = build_env()
    env["DOTFILES_RECONCILE_ACTIVE"] = "1"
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
    trigger = "chezmoi" if args.from_chezmoi else (args.trigger or "manual")

    # Re-entrancy & batch short-circuit for narrow package-manager hooks (<1ms).
    if trigger in {"mise", "fetch"} and (
        os.environ.get("DOTFILES_RECONCILE_ACTIVE") == "1"
        or os.environ.get("DOTFILES_UPGRADE_BATCH") == "1"
    ):
        if args.json:
            _emit_empty_json(trigger)
        return 0

    env = build_env()
    env["DOTFILES_RECONCILE_ACTIVE"] = "1"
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
    tools = _parse_tools(args.tool)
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
        tool=tools[0] if len(tools) == 1 else None,
        tools=tools,
        layers=layers,
    )

    plan = _plan_domains(ctx, args.domain)
    if not plan:
        if args.json:
            _emit_empty_json(trigger)
        return 0

    outcomes: list[DomainOutcome] = []

    with node_lock(env, nonblocking=fail_open) as acquired:
        if not acquired:
            if args.json:
                _emit_empty_json(trigger)
            return 0
        state = load_state(ctx.state_path)
        domains_state: dict[str, Any] = state.setdefault("domains", {})

        for domain, sub_filter in plan:
            if domain == "companions":
                try:
                    comp_outcomes = reconcile_companions(ctx)
                except Exception as exc:  # pragma: no cover - defensive hook isolation
                    comp_outcomes = [
                        DomainOutcome(
                            "companions",
                            status="error",
                            summary=str(exc),
                            reason="unhandled_exception",
                            retry_hint="Resolve the issue and run `dotfiles sync`",
                            issues=[str(exc)],
                        )
                    ]
                    ctx.warn(f"companions: {exc}")
                outcomes.extend(comp_outcomes)
                if not ctx.dry_run:
                    active_comp_keys = {o.domain for o in comp_outcomes}
                    for stale_key in [
                        k
                        for k in list(domains_state)
                        if (k == "companions" or k.startswith("companion:")) and k not in active_comp_keys
                    ]:
                        domains_state.pop(stale_key, None)
                    for comp_outcome in comp_outcomes:
                        domains_state[comp_outcome.domain] = comp_outcome.to_state_entry()
                continue

            prev_entry = domains_state.get(domain) if isinstance(domains_state.get(domain), dict) else None
            domain_crashed = False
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
                domain_crashed = True
                prev_dom_state = (prev_entry or {}).get("state") if isinstance(prev_entry, dict) else None
                crash_state = dict(prev_dom_state) if isinstance(prev_dom_state, dict) else None
                if sub_filter and isinstance(crash_state, dict) and isinstance(crash_state.get("items"), dict):
                    crash_items = dict(crash_state["items"])
                    for item_key in sorted(sub_filter):
                        crash_items[item_key] = {
                            "status": "error",
                            "summary": str(exc),
                            "reason": "unhandled_exception",
                            "retry_hint": "Resolve the issue and run `dotfiles sync`",
                            "issues": [str(exc)],
                        }
                    crash_state["items"] = crash_items
                outcome = DomainOutcome(
                    domain,
                    status="error",
                    summary=str(exc),
                    reason="unhandled_exception",
                    retry_hint="Resolve the issue and run `dotfiles sync`",
                    issues=[str(exc)],
                    state=crash_state,
                )
                ctx.warn(f"{domain}: {exc}")

            outcomes.append(outcome)
            if not ctx.dry_run:
                if domain_crashed:
                    domains_state[domain] = outcome.to_state_entry()
                else:
                    domains_state[domain] = _merge_domain_state_entry(domain, prev_entry, outcome, sub_filter)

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
