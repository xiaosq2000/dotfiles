"""CLI parser and standalone command driver for `dotfiles upgrade`."""

from __future__ import annotations

import argparse
import json
import os
import sys
import time

from .catalog import (
    format_target_list_json,
    load_catalog,
    print_target_list,
    resolve_filters,
)
from .changelog import fetch_item_changelog
from .engine import (
    build_approved_ops,
    collect_plan_items,
    execute_approved_ops,
    recover_pending,
    run_ndjson_session,
    run_parallel_probe,
)
from .model import ALL_LAYERS, UpgradeFilter
from .postflight import run_doctor
from .render import (
    build_json_report,
    confirm_plan,
    render_apply_results,
    render_plan,
    select_items_fallback,
)
from .runner import build_env, check_metered_proxy


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="dotfiles upgrade",
        description=(
            "Upgrade local toolchains (mise, pixi, fetch, sheldon) with a "
            "two-phase probe -> plan -> approve -> apply -> reconcile -> doctor workflow."
        ),
    )
    parser.add_argument(
        "targets",
        nargs="*",
        help="Optional targets (`gh`, `kitty`, `layer:name`, `@group`). Omit to check all layers.",
    )
    parser.add_argument(
        "--recover", action="store_true", help="Retry pending reconciliation without probing or upgrading packages"
    )
    parser.add_argument(
        "-n", "--dry-run", action="store_true", help="Probe and display plan without making changes"
    )
    parser.add_argument(
        "-y", "--yes", action="store_true", help="Apply eligible updates without prompting (for automation)"
    )
    parser.add_argument(
        "-i", "--interactive", action="store_true", help="Open interactive multi-select picker before applying"
    )
    parser.add_argument(
        "--now", action="store_true", help="Bypass mise release-age cooldown for this run"
    )
    parser.add_argument(
        "--only",
        action="append",
        default=[],
        metavar="LAYERS",
        help=f"Limit to specific layers (comma-separated: {', '.join(ALL_LAYERS)})",
    )
    parser.add_argument(
        "-x",
        "--exclude",
        action="append",
        default=[],
        metavar="TARGET",
        help="Exclude a target or @group (repeatable or comma-separated)",
    )
    parser.add_argument(
        "--refresh", action="store_true", help="Bypass short-lived probe cache and rescan upstream"
    )
    parser.add_argument(
        "--check-rolling",
        action="store_true",
        help="Include untracked rolling-URL/git items in default upgrade selection",
    )
    parser.add_argument(
        "--changelog",
        metavar="TARGET",
        help="Show release notes or commit summary for one target and exit",
    )
    parser.add_argument(
        "--list-targets", action="store_true", help="List available targets and @groups and exit"
    )
    parser.add_argument(
        "--json", action="store_true", help="Emit single-document machine-readable JSON"
    )
    parser.add_argument(
        "-v", "--verbose", action="store_true", help="Stream full backend command output"
    )
    parser.add_argument(
        "--no-doctor", action="store_true", help="Skip post-upgrade `dotfiles doctor` verification"
    )
    parser.add_argument(
        "--protocol",
        choices=("text", "ndjson"),
        default="text",
        help=argparse.SUPPRESS,
    )
    return parser


def _parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = build_parser()
    # Support interspersed options & targets: `dotfiles upgrade gh -x @fonts kitty`
    return parser.parse_intermixed_args(argv)


def _validate_args(args: argparse.Namespace) -> str | None:
    if args.recover and (
        args.targets or args.only or args.exclude or args.interactive or args.yes or args.dry_run
        or args.refresh or args.check_rolling or args.now or args.no_doctor or args.list_targets
        or args.changelog is not None or args.protocol != "text"
    ):
        return "--recover only accepts --json or --verbose"
    if args.interactive and args.yes:
        return "conflicting flags: --interactive (-i) cannot be combined with --yes (-y)"
    if args.json and args.verbose:
        return "conflicting flags: --json cannot be combined with --verbose (-v)"
    if args.json and args.protocol == "ndjson":
        return "conflicting flags: --json cannot be combined with --protocol ndjson"
    if args.json and not (args.dry_run or args.yes or args.list_targets or args.changelog or args.recover):
        return "--json requires --dry-run, --yes, --list-targets, --changelog, or --recover"
    return None


def main(argv: list[str] | None = None) -> int:
    started = time.monotonic()
    args = _parse_args(argv)
    validation_err = _validate_args(args)
    if validation_err:
        sys.stderr.write(f"error: {validation_err}\n")
        return 2

    caller_env = dict(os.environ)
    if args.recover:
        layers, result = recover_pending(caller_env, verbose=args.verbose)
        status = result.status if result else "noop"
        code = int(status not in ("noop", "ok"))
        elapsed = time.monotonic() - started
        if args.json:
            report = build_json_report(
                mode="recover", status=status, exit_code=code, filt=UpgradeFilter(layers, {}, {}),
                probes={}, results=[], reconcile_result=result, doctor_result=None, proxy_warning=None, elapsed=elapsed,
            )
            print(json.dumps(report, indent=2))
        elif result:
            render_apply_results([result], elapsed=elapsed)
        else:
            print("No pending upgrade reconciliation.")
        return code

    try:
        catalog = load_catalog(caller_env)
    except ValueError as exc:
        sys.stderr.write(f"error: {exc}; run `dotfiles sync` to regenerate reconcile.json\n")
        return 2

    # 1. --list-targets (purely offline, zero network / gh calls)
    if args.list_targets:
        if args.json:
            sys.stdout.write(json.dumps(format_target_list_json(catalog), indent=2) + "\n")
        else:
            print_target_list(catalog)
        return 0

    # 2. --changelog <target>
    if args.changelog:
        try:
            filt = resolve_filters([args.changelog], [], args.only or None, catalog)
        except ValueError as exc:
            sys.stderr.write(f"error: {exc}\n")
            return 2
        probes, _ = run_parallel_probe(
            caller_env,
            catalog,
            filt,
            now_flag=args.now,
            check_rolling=True,
            refresh=args.refresh,
            show_progress=not args.json,
        )
        items = collect_plan_items(probes, filt.layers)
        if not items:
            payload = {"target": args.changelog, "status": "up_to_date", "title": args.changelog, "body": "Already up to date."}
            if args.json:
                sys.stdout.write(json.dumps(payload, indent=2) + "\n")
            else:
                sys.stdout.write(f"{args.changelog}: already up to date.\n")
            return 0
        info = fetch_item_changelog(items[0], catalog, build_env(caller_env, batch_mode=False))
        if args.json:
            sys.stdout.write(json.dumps(info, indent=2) + "\n")
        else:
            sys.stdout.write(f"\n{info['title']}\n{'-' * len(info['title'])}\n{info['body']}\n")
            if info.get("url"):
                sys.stdout.write(f"\nLink: {info['url']}\n")
        return 0

    # 3. Resolve target / @group / -x / --only filters
    try:
        filt = resolve_filters(args.targets, args.exclude, args.only or None, catalog)
    except ValueError as exc:
        sys.stderr.write(f"error: {exc}\n")
        return 2

    # 4. Bidirectional NDJSON protocol mode (driven by Rust Ratatui Viewport::Inline)
    if args.protocol == "ndjson":
        return run_ndjson_session(
            caller_env,
            catalog,
            filt,
            now_flag=args.now,
            check_rolling=args.check_rolling,
            refresh=args.refresh,
            dry_run=args.dry_run,
            yes_flag=args.yes,
            run_doctor_check=not args.no_doctor,
        )

    # 5. Standard CLI flow: Phase 1 parallel probe
    proxy_warning = check_metered_proxy(caller_env)
    probes, cache_age = run_parallel_probe(
        caller_env,
        catalog,
        filt,
        now_flag=args.now,
        check_rolling=args.check_rolling,
        refresh=args.refresh,
        show_progress=not args.json and not args.verbose,
    )
    all_items = collect_plan_items(probes, filt.layers)
    probed_by_key = {it.key: it for it in all_items}
    default_selected = [it for it in all_items if it.default_selected]
    selectable_items = [it for it in all_items if it.is_selectable]
    has_probe_error = any(probes[l].status == "error" for l in filt.layers if l in probes)

    # 6. Dry-run exit
    if args.dry_run:
        exit_code = 1 if has_probe_error else 0
        if args.json:
            rep = build_json_report(
                mode="dry_run",
                status="error" if exit_code else "ok",
                exit_code=exit_code,
                filt=filt,
                probes=probes,
                results=[],
                reconcile_result=None,
                doctor_result=None,
                proxy_warning=proxy_warning,
                elapsed=time.monotonic() - started,
            )
            sys.stdout.write(json.dumps(rep, indent=2) + "\n")
        else:
            render_plan(probes, filt, cache_age=cache_age, proxy_warning=proxy_warning, dry_run=True)
        return exit_code

    if not args.json:
        render_plan(probes, filt, cache_age=cache_age, proxy_warning=proxy_warning, dry_run=False)

    # 7. Approval & Selection
    chosen_items = list(default_selected)
    if args.interactive:
        picked = select_items_fallback(all_items)
        if picked is None:
            if not args.json:
                sys.stdout.write("  Cancelled.\n")
            return 0
        chosen_items = picked
    elif not args.yes:
        if not default_selected and not selectable_items:
            # Nothing eligible or selectable -> zero mutations; run read-only doctor only if requested
            doctor_res = None if args.no_doctor else run_doctor(caller_env)
            exit_code = 1 if (has_probe_error or (doctor_res and doctor_res.status == "error")) else 0
            if doctor_res is not None and not args.json:
                render_apply_results([doctor_res], elapsed=time.monotonic() - started)
            return exit_code
        decision = confirm_plan(
            len(default_selected),
            has_held_selectable=any(it.status == "cooldown" or it.status == "rolling" for it in selectable_items),
        )
        if decision == "abort_noninteractive":
            sys.stderr.write(
                "error: non-interactive stdin with pending upgrades; pass --yes to apply or --dry-run to inspect\n"
            )
            return 1
        if decision == "no":
            sys.stdout.write("  Cancelled.\n")
            return 0
        if decision == "select":
            picked = select_items_fallback(all_items)
            if picked is None:
                sys.stdout.write("  Cancelled.\n")
                return 0
            chosen_items = picked

    # 8. Nothing selected to apply -> zero mutations (never run mutating reconcile!)
    if not chosen_items:
        doctor_res = None if args.no_doctor else run_doctor(caller_env)
        exit_code = 1 if (has_probe_error or (doctor_res and doctor_res.status == "error")) else 0
        overall = "error" if exit_code else ("warn" if doctor_res and doctor_res.status == "warn" else "noop")
        if args.json:
            rep = build_json_report(
                mode="apply",
                status=overall,
                exit_code=exit_code,
                filt=filt,
                probes=probes,
                results=[],
                reconcile_result=None,
                doctor_result=doctor_res,
                proxy_warning=proxy_warning,
                elapsed=time.monotonic() - started,
            )
            sys.stdout.write(json.dumps(rep, indent=2) + "\n")
        else:
            if doctor_res is not None:
                render_apply_results([doctor_res], elapsed=time.monotonic() - started)
        return exit_code

    # 9. Phase 2 & 3: strictly approved apply + reconcile (mutations only) + doctor
    approved_ops = build_approved_ops(chosen_items, probed_by_key)
    results, reconcile_res, doctor_res, apply_exit = execute_approved_ops(
        caller_env,
        catalog,
        filt,
        probes,
        approved_ops,
        now_flag=args.now,
        verbose=args.verbose,
        run_doctor_check=not args.no_doctor,
    )
    exit_code = 1 if (apply_exit != 0 or has_probe_error) else 0
    overall = (
        "error"
        if exit_code
        else (
            "warn"
            if (doctor_res and doctor_res.status == "warn")
            or (reconcile_res and reconcile_res.status in ("warn", "deferred"))
            else "ok"
        )
    )

    if args.json:
        rep = build_json_report(
            mode="apply",
            status=overall,
            exit_code=exit_code,
            filt=filt,
            probes=probes,
            results=results,
            reconcile_result=reconcile_res,
            doctor_result=doctor_res,
            proxy_warning=proxy_warning,
            elapsed=time.monotonic() - started,
        )
        sys.stdout.write(json.dumps(rep, indent=2) + "\n")
    else:
        combined = list(results)
        if reconcile_res is not None:
            combined.append(reconcile_res)
        if doctor_res is not None:
            combined.append(doctor_res)
        render_apply_results(combined, elapsed=time.monotonic() - started)
    return exit_code
