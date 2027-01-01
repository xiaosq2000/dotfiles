"""CLI entry point and trigger dispatcher for dotfiles-reconcile."""

from __future__ import annotations

import argparse
import json
import os
import sys
from collections.abc import Callable
from contextlib import nullcontext
from pathlib import Path
from typing import Any

from .common import (
    ALL_DOMAINS,
    ConfigError,
    DomainOutcome,
    ReconcileContext,
    build_env,
    load_config,
    validate_config,
    load_state,
    merge_itemized_domain_entry,
    node_lock,
    save_state,
    xdg_dir,
)
from .handoff import reconcile_companions
from .integrations import reconcile_integrations
from .overlay import prepare_overlay, reconcile_overlay
from .secrets import reconcile_secrets
from .skills import reconcile_skills
from .system import reconcile_system
from .toolchain import reconcile_toolchain
from .user_services import reconcile_user_services

HOOK_TRIGGERS = {"mise", "fetch"}

MISE_ROUTES: dict[str, tuple[tuple[str, frozenset[str] | None], ...]] = {
    "zotero-mcp-server": (("skills", None),),
    "herdr": (("integrations", frozenset({"herdr"})),),
    "pnpm": (("integrations", frozenset({"pnpm"})),),
    "dotfiles": (("user-services", frozenset({"wg", "mesh"})),),
}
FETCH_ROUTES: dict[str, tuple[tuple[str, frozenset[str] | None], ...]] = {
    "easytier": (("user-services", frozenset({"mesh-relay"})),),
    "alma-server": (("user-services", frozenset({"alma"})),),
}

_STATUS_SEVERITY = {"skipped": 0, "ok": 1, "deferred": 2, "error": 3}
_ITEMIZED_DOMAIN_META: dict[str, tuple[tuple[str, ...], str, str, str]] = {
    "integrations": (("pnpm", "herdr", "source_repo", "zotero"), "integration", "integration_failed", "Zotero setup deferred"),
    "user-services": (("refresh", "tunnels", "vpns", "wg", "mesh", "mesh-relay", "alma"), "service", "service_failed", "user services deferred"),
}
_DOMAIN_HANDLERS: dict[str, Callable[[ReconcileContext, dict[str, Any] | None, set[str] | None], DomainOutcome]] = {
    "secrets": lambda ctx, _prev, _sub: reconcile_secrets(ctx),
    "overlay": lambda ctx, _prev, _sub: reconcile_overlay(ctx),
    "system": lambda ctx, _prev, _sub: reconcile_system(ctx),
    "toolchain": lambda ctx, prev, _sub: reconcile_toolchain(ctx, prev_entry=prev),
    "skills": lambda ctx, _prev, _sub: reconcile_skills(ctx),
    "integrations": lambda ctx, prev, sub: reconcile_integrations(ctx, prev_entry=prev, only=sub),
    "user-services": lambda ctx, prev, sub: reconcile_user_services(ctx, prev_entry=prev, only=sub),
}


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="dotfiles reconcile",
        description="Idempotent runtime reconciler for toolchain, skills, integrations, user services, and / system files.",
    )
    trigger_group = parser.add_mutually_exclusive_group()
    trigger_group.add_argument(
        "--trigger",
        choices=("sync", "chezmoi", "upgrade", "mise", "fetch", "manual"),
        default=None,
        help="Invocation trigger (controls domain scoping and fail-open hook behavior)",
    )
    trigger_group.add_argument("--from-chezmoi", action="store_true", help="Alias for --trigger chezmoi")
    parser.add_argument("--domain", action="append", choices=(*ALL_DOMAINS, "companions"), help="Limit reconciliation to specific domain(s) (repeatable)")
    parser.add_argument("--tool", action="append", help="Tool id(s) for --trigger mise/fetch (repeatable or comma-separated)")
    parser.add_argument("--layers", help="Comma-separated upgrade layers for --trigger upgrade")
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
    tools = list(dict.fromkeys(part.strip() for raw in raw_tools for part in raw.split(",") if part.strip()))
    return tuple(tools) if tools else ("",)


def _requested_tools(ctx: ReconcileContext) -> tuple[str, ...]:
    return ctx.tools or ((ctx.tool,) if ctx.tool is not None else ())


def _merge_route_targets(
    allowed: dict[str, set[str] | None],
    targets: tuple[tuple[str, frozenset[str] | None], ...],
) -> None:
    for domain, sub_filter in targets:
        if domain not in allowed:
            allowed[domain] = None if sub_filter is None else set(sub_filter)
        elif (current := allowed[domain]) is None or sub_filter is None:
            allowed[domain] = None
        else:
            current.update(sub_filter)


def _plan_domains(ctx: ReconcileContext, explicit_domains: list[str] | None) -> list[tuple[str, set[str] | None]]:
    """Return ordered [(domain_name, sub_filter_or_None), ...] for effective_scope = allowed ∩ requested."""
    allowed: dict[str, set[str] | None] = {}

    if ctx.trigger == "mise":
        # Strictly unidirectional: never enter toolchain, system, or secrets from a mise hook.
        req_tools = _requested_tools(ctx)
        for targets in ([MISE_ROUTES[t] for t in req_tools if t in MISE_ROUTES] if req_tools else MISE_ROUTES.values()):
            _merge_route_targets(allowed, targets)
    elif ctx.trigger == "fetch":
        req_tools = _requested_tools(ctx)
        for targets in ([FETCH_ROUTES[t] for t in req_tools if t in FETCH_ROUTES] if req_tools else FETCH_ROUTES.values()):
            _merge_route_targets(allowed, targets)
    elif ctx.trigger == "upgrade":
        layers = ctx.layers or {"mise", "pixi", "fetch", "sheldon"}
        if "mise" in layers:
            for targets in MISE_ROUTES.values():
                _merge_route_targets(allowed, targets)
        if "fetch" in layers:
            for targets in FETCH_ROUTES.values():
                _merge_route_targets(allowed, targets)
    else:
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
    if meta := _ITEMIZED_DOMAIN_META.get(domain):
        all_items, error_noun, default_reason, default_deferred = meta
        return merge_itemized_domain_entry(
            domain,
            prev_entry,
            outcome,
            selected_items=sub_filter,
            all_items=all_items,
            error_noun=error_noun,
            default_error_reason=default_reason,
            default_deferred_summary=default_deferred,
        )
    new_entry = outcome.to_state_entry()
    if sub_filter is None or not isinstance(prev_entry, dict):
        return new_entry
    prev_status = str(prev_entry.get("status") or "")
    if prev_status in {"deferred", "error"} and _STATUS_SEVERITY.get(prev_status, 0) > _STATUS_SEVERITY.get(outcome.status, 0):
        merged = dict(prev_entry)
        if outcome.state is not None:
            merged["state"] = outcome.state
        return merged
    return new_entry


def _emit_empty_json(trigger: str) -> None:
    print(json.dumps({"status": "ok", "trigger": trigger, "domains": {}, "actions": []}, indent=2))


def _make_context(env: dict[str, str], cfg: dict[str, Any], trigger: str, **kwargs: Any) -> ReconcileContext:
    home = Path(env.get("HOME") or Path.home())
    return ReconcileContext(
        home=home,
        xdg_config=xdg_dir(env, "XDG_CONFIG_HOME", ".config", home),
        xdg_state=xdg_dir(env, "XDG_STATE_HOME", ".local/state", home),
        xdg_data=xdg_dir(env, "XDG_DATA_HOME", ".local/share", home),
        xdg_cache=xdg_dir(env, "XDG_CACHE_HOME", ".cache", home),
        env=env,
        config=cfg,
        trigger=trigger,
        **kwargs,
    )


def _run_skills_subcommand(argv: list[str]) -> int:
    args = _build_skills_parser().parse_args(argv)
    env = {**build_env(), "DOTFILES_RECONCILE_ACTIVE": "1"}
    home = Path(env.get("HOME") or Path.home())
    with nullcontext() if args.dry_run else node_lock(env, nonblocking=False):
        try:
            cfg = load_config(xdg_dir(env, "XDG_CONFIG_HOME", ".config", home), required=False)
        except ConfigError as exc:
            print(f"dotfiles-reconcile: {exc}", file=sys.stderr, flush=True)
            return 1
        ctx = _make_context(env, cfg, "skills-cli", dry_run=args.dry_run, verbose=args.verbose, prune=args.prune)
        outcome = reconcile_skills(ctx)
    return 0 if outcome.status != "error" else 1


def main(argv: list[str] | None = None) -> int:
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    if raw_argv[:1] == ["--prepare-overlay"] and len(raw_argv) >= 2:
        try:
            cfg = validate_config(json.load(sys.stdin), Path("<overlay>"))
            ctx = _make_context(dict(os.environ), cfg, "manual")
            print(json.dumps(prepare_overlay(ctx, raw_argv[1], raw_argv[2:])))
            return 0
        except (ValueError, OSError, KeyError) as exc:
            print(f"overlay: {exc}", file=sys.stderr)
            return 1
    if raw_argv and raw_argv[0] == "skills":
        return _run_skills_subcommand(raw_argv[1:])

    args = _build_parser().parse_args(raw_argv)
    trigger = "chezmoi" if args.from_chezmoi else (args.trigger or "manual")

    # Re-entrancy & batch short-circuit for narrow package-manager hooks (<1ms).
    if trigger in HOOK_TRIGGERS and (
        os.environ.get("DOTFILES_RECONCILE_ACTIVE") == "1"
        or os.environ.get("DOTFILES_UPGRADE_BATCH") == "1"
    ):
        if args.json:
            _emit_empty_json(trigger)
        return 0

    env = {**build_env(), "DOTFILES_RECONCILE_ACTIVE": "1"}
    home = Path(env.get("HOME") or Path.home())
    fail_open = trigger in HOOK_TRIGGERS
    lock = nullcontext(True) if args.dry_run else node_lock(env, nonblocking=fail_open)
    with lock as acquired:
        if not acquired:
            if args.json:
                _emit_empty_json(trigger)
            return 0
        try:
            cfg = load_config(
                xdg_dir(env, "XDG_CONFIG_HOME", ".config", home),
                Path(args.config) if args.config else None,
                required=True,
            )
        except ConfigError as exc:
            if args.json:
                print(json.dumps({"status": "error", "trigger": trigger, "domains": {}, "actions": [], "error": str(exc)}, indent=2))
            elif not args.quiet:
                print(f"dotfiles-reconcile: {exc}", file=sys.stderr, flush=True)
            return 0 if fail_open else 1

        tools = _parse_tools(args.tool)
        ctx = _make_context(
            env,
            cfg,
            trigger,
            dry_run=args.dry_run,
            quiet=args.quiet or args.json,
            verbose=args.verbose,
            no_sudo=args.no_sudo,
            no_initramfs=args.no_initramfs,
            no_externals=args.no_externals,
            prune=args.prune,
            tool=tools[0] if len(tools) == 1 else None,
            tools=tools,
            layers={p.strip().lower() for p in (args.layers or "").split(",") if p.strip()},
        )
        plan = _plan_domains(ctx, args.domain)
        if not plan:
            if args.json:
                _emit_empty_json(trigger)
            return 0

        outcomes: list[DomainOutcome] = []
        state = load_state(ctx.state_path)
        domains_state: dict[str, Any] = state.setdefault("domains", {})

        for domain, sub_filter in plan:
            if domain == "companions":
                try:
                    comp_outcomes = reconcile_companions(ctx)
                except Exception as exc:  # noqa: BLE001  # pragma: no cover - defensive hook isolation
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
                    active_keys = {o.domain for o in comp_outcomes}
                    if "companions" not in active_keys:
                        for stale in domains_state.keys() - active_keys:
                            if stale == "companions" or stale.startswith("companion:"):
                                del domains_state[stale]
                    for comp_outcome in comp_outcomes:
                        domains_state[comp_outcome.domain] = comp_outcome.to_state_entry()
                continue

            handler = _DOMAIN_HANDLERS.get(domain)
            if handler is None:
                continue
            prev_entry = domains_state.get(domain) if isinstance(domains_state.get(domain), dict) else None
            domain_crashed = False
            try:
                outcome = handler(ctx, prev_entry, sub_filter)
            except Exception as exc:  # noqa: BLE001  # pragma: no cover - defensive hook isolation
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
                domains_state[domain] = (
                    outcome.to_state_entry()
                    if domain_crashed
                    else _merge_domain_state_entry(domain, prev_entry, outcome, sub_filter)
                )

        if not ctx.dry_run:
            save_state(ctx.state_path, state)

    if args.json:
        overall = "error" if any(o.status == "error" for o in outcomes) else ("deferred" if any(o.status == "deferred" for o in outcomes) else "ok")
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

    return 0 if fail_open else (1 if any(o.status == "error" for o in outcomes) else 0)
