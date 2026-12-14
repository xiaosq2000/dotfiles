"""Terminal rendering, ScanProgress, standalone fzf/numbered selector, and JSON reporting."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import threading
import time

from .model import (
    ALL_LAYERS,
    LayerProbe,
    LayerResult,
    PlanItem,
    UpgradeFilter,
    color_enabled,
    format_age,
    format_bytes,
    format_duration,
    hyperlink,
    visible_len,
)


def _c(code: str, text: str, enabled: bool) -> str:
    return f"\x1b[{code}m{text}\x1b[0m" if enabled else text


def _glyphs(stream=None) -> dict[str, str]:
    s = sys.stdout if stream is None else stream
    enc = getattr(s, "encoding", "") or ""
    if "utf" in enc.lower() and os.environ.get("DOTFILES_ASCII") != "1":
        return {
            "brand": "◆",
            "ok": "✓",
            "warn": "!",
            "err": "✗",
            "skip": "○",
            "arrow": "→",
            "dot": "·",
            "check": "☑",
            "box": "☐",
        }
    return {
        "brand": "*",
        "ok": "+",
        "warn": "!",
        "err": "x",
        "skip": "-",
        "arrow": "->",
        "dot": ".",
        "check": "[x]",
        "box": "[ ]",
    }


def _bump_badge(bump: str, color: bool) -> str:
    if not bump:
        return ""
    palette = {
        "major": "1;31",
        "minor": "33",
        "patch": "32",
        "git": "36",
        "new": "35",
        "pre": "35",
        "update": "2",
    }
    return _c(palette.get(bump, "2"), f"[{bump}]", color)


class ScanProgress:
    """Single-line concurrent scan progress bar on interactive TTY stderr."""

    FRAMES = ("⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏")

    def __init__(self, layers: list[str], enabled: bool = True, stream=None) -> None:
        self.layers = list(layers)
        self.stream = sys.stderr if stream is None else stream
        self.enabled = bool(enabled and self.stream.isatty())
        self.color = color_enabled(self.stream)
        self._lock = threading.Lock()
        self._state: dict[str, str] = {l: "scanning" for l in self.layers}
        self._detail: dict[str, str] = {}
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self._frame = 0
        self._last_len = 0

    def start(self) -> None:
        if not self.enabled:
            return
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()

    def set_detail(self, layer: str, detail: str) -> None:
        with self._lock:
            self._detail[layer] = detail

    def mark_done(self, layer: str, status: str) -> None:
        with self._lock:
            self._state[layer] = status
            self._detail.pop(layer, None)

    def _render_line(self) -> str:
        frame = self.FRAMES[self._frame % len(self.FRAMES)]
        parts: list[str] = []
        with self._lock:
            for layer in self.layers:
                st = self._state.get(layer, "scanning")
                if st == "scanning":
                    det = self._detail.get(layer, "")
                    short = f" {det[:22]}" if det else ""
                    parts.append(f"{_c('36', frame, self.color)} {layer}{_c('2', short, self.color)}")
                elif st == "ok":
                    parts.append(f"{_c('32', '✓', self.color)} {layer}")
                elif st == "warn":
                    parts.append(f"{_c('33', '!', self.color)} {layer}")
                elif st == "skipped":
                    parts.append(f"{_c('2', '○ ' + layer, self.color)}")
                else:
                    parts.append(f"{_c('31', '✗', self.color)} {layer}")
        return "  " + "   ".join(parts)

    def _loop(self) -> None:
        while not self._stop.is_set():
            line = self._render_line()
            cols = shutil.get_terminal_size((100, 24)).columns
            vis = visible_len(line)
            pad = max(0, self._last_len - vis)
            self._last_len = min(vis, cols)
            self.stream.write(f"\r{line}{' ' * pad}")
            self.stream.flush()
            self._frame += 1
            self._stop.wait(0.09)

    def finish(self) -> None:
        if not self.enabled:
            return
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=1.0)
        self.stream.write(f"\r{' ' * (self._last_len + 4)}\r")
        self.stream.flush()


def render_plan(
    probes: dict[str, LayerProbe],
    filt: UpgradeFilter,
    *,
    cache_age: float | None = None,
    proxy_warning: str | None = None,
    dry_run: bool = False,
    stream=None,
) -> None:
    out = sys.stdout if stream is None else stream
    color = color_enabled(out)
    g = _glyphs(out)

    scope_parts: list[str] = []
    if filt.raw_targets:
        scope_parts.append(" ".join(filt.raw_targets))
    else:
        scope_parts.append(", ".join(filt.layers))
    if filt.raw_excludes:
        scope_parts.append(f"excluding {', '.join(filt.raw_excludes)}")
    mode_tag = " (dry-run)" if dry_run else ""
    cache_tag = f"  {_c('2', f'(cached {int(cache_age)}s ago; --refresh to rescan)', color)}" if cache_age is not None else ""
    out.write(
        f"\n  {_c('36', g['brand'], color)} {_c('1', 'dotfiles upgrade' + mode_tag, color)}  "
        f"{_c('2', ' · '.join(scope_parts), color)}{cache_tag}\n"
    )
    for notice in filt.notices:
        out.write(f"  {_c('2', notice, color)}\n")
    if proxy_warning:
        out.write(f"  {_c('33', g['warn'] + ' ' + proxy_warning, color)}\n")

    selected_items: list[PlanItem] = []
    optional_items: list[PlanItem] = []
    held_items: list[PlanItem] = []
    failed_items: list[PlanItem] = []
    total_up_to_date = 0

    for layer in filt.layers:
        probe = probes.get(layer)
        if probe is None:
            continue
        total_up_to_date += probe.up_to_date_count
        for it in probe.items:
            if it.status == "failed":
                failed_items.append(it)
            elif it.is_held:
                held_items.append(it)
            elif it.default_selected:
                selected_items.append(it)
            else:
                optional_items.append(it)

    if selected_items:
        out.write("\n")
        for layer in filt.layers:
            layer_sel = [it for it in selected_items if it.layer == layer]
            if not layer_sel:
                continue
            probe = probes[layer]
            out.write(
                f"  {_c('1;36', layer, color)}  {_c('2', f'{len(layer_sel)} upgrade(s)  ({format_duration(probe.elapsed)})', color)}\n"
            )
            name_w = max(len(it.id) for it in layer_sel)
            old_w = max(len(it.old or "-") for it in layer_sel)
            for it in layer_sel:
                ver_new = it.new or "-"
                ver_display = hyperlink(it.release_url, ver_new, out) if it.release_url else ver_new
                badge = _bump_badge(it.bump, color)
                extras: list[str] = []
                if it.size_bytes and it.size_bytes > 0:
                    extras.append(format_bytes(it.size_bytes))
                age = format_age(it.published_at)
                if age:
                    extras.append(age)
                if it.note:
                    extras.append(it.note)
                extra_s = f"  {_c('2', ' · '.join(extras), color)}" if extras else ""
                out.write(
                    f"    {_c('1', it.id.ljust(name_w), color)}  "
                    f"{_c('2', (it.old or '-').ljust(old_w), color)} {_c('2', g['arrow'], color)} "
                    f"{_c('36', ver_display, color)}  {badge}{extra_s}\n"
                )
    else:
        out.write(f"\n  {_c('32', g['ok'], color)} {_c('1;32', 'Everything is up to date', color)}")
        if total_up_to_date:
            out.write(f"  {_c('2', f'({total_up_to_date} checked)', color)}")
        out.write("\n")

    if optional_items:
        out.write(f"\n  {_c('34', 'Rolling / optional (not auto-selected; use -i or --check-rolling):', color)}\n")
        for it in optional_items:
            note_s = f"  {_c('2', it.note, color)}" if it.note else ""
            out.write(f"    {_c('2', it.key, color)}  {_c('2', it.old or '-', color)}{note_s}\n")

    if held_items:
        out.write(f"\n  {_c('33', 'Held back (cooldown / pinned):', color)}\n")
        for it in held_items:
            ver_new = it.new or "-"
            ver_display = hyperlink(it.release_url, ver_new, out) if it.release_url else ver_new
            note_s = f"  {_c('2', it.note, color)}" if it.note else ""
            out.write(
                f"    {_c('33', it.key, color)}  {_c('2', it.old or '-', color)} "
                f"{_c('2', g['arrow'], color)} {_c('36', ver_display, color)}{note_s}\n"
            )

    if failed_items or any(probes[l].status == "error" for l in filt.layers if l in probes):
        out.write(f"\n  {_c('31', 'Probe warnings / failures:', color)}\n")
        for layer in filt.layers:
            probe = probes.get(layer)
            if probe and probe.status == "error":
                out.write(f"    {_c('31', g['err'] + ' ' + layer + ':', color)} {probe.summary or 'probe failed'}\n")
                if probe.error_output:
                    first = probe.error_output.splitlines()[0][:120]
                    out.write(f"      {_c('2', first, color)}\n")
        for it in failed_items:
            out.write(f"    {_c('33', g['warn'] + ' ' + it.key + ':', color)} {it.note or 'probe failed'}\n")

    # Summary line
    known_bytes = sum(it.size_bytes for it in selected_items if isinstance(it.size_bytes, int) and it.size_bytes > 0)
    summary_bits: list[str] = []
    if selected_items:
        summary_bits.append(f"{len(selected_items)} to upgrade")
    if known_bytes > 0:
        summary_bits.append(f"~{format_bytes(known_bytes)} known download")
    if held_items:
        summary_bits.append(f"{len(held_items)} held back")
    if total_up_to_date:
        summary_bits.append(f"{total_up_to_date} up to date")
    if summary_bits:
        out.write(f"\n  {_c('2', 'Summary: ' + ' · '.join(summary_bits), color)}\n")


def confirm_plan(
    selectable_count: int,
    *,
    has_held_selectable: bool = False,
    stream=None,
) -> str:
    """Apt-style confirmation prompt returning 'yes' | 'select' | 'no' | 'abort_noninteractive'."""
    out = sys.stdout if stream is None else stream
    if not sys.stdin.isatty():
        # Allow piped explicit answers (e.g. `printf 'y\n' | ...`), abort safely on empty EOF!
        try:
            raw = sys.stdin.readline()
        except OSError:
            return "abort_noninteractive"
        if not raw:
            return "abort_noninteractive"
        ans = raw.strip().lower()
        if ans in ("y", "yes"):
            return "yes"
        if ans in ("s", "select"):
            return "select"
        if ans in ("n", "no", "q", "quit"):
            return "no"
        return "abort_noninteractive"

    hint = "[Y/n/s/q]" if selectable_count > 0 else ("[s/q]" if has_held_selectable else "[n/q]")
    prompt = f"\n  Proceed with upgrade? {hint} "
    while True:
        try:
            out.write(prompt)
            out.flush()
            raw = sys.stdin.readline()
        except (KeyboardInterrupt, EOFError):
            out.write("\n")
            return "no"
        if not raw:
            return "no"
        ans = raw.strip().lower()
        if ans == "":
            return "yes" if selectable_count > 0 else "no"
        if ans in ("y", "yes"):
            return "yes" if selectable_count > 0 else "no"
        if ans in ("s", "select"):
            return "select"
        if ans in ("n", "no", "q", "quit"):
            return "no"
        out.write("  Please enter y (apply), s (select items), or n/q (cancel).\n")


def select_items_fallback(items: list[PlanItem], stream=None) -> list[PlanItem] | None:
    """Standalone interactive selector when invoked without the Rust Ratatui viewport.

    Uses `fzf --multi` on TTY if available; otherwise provides a clean numbered prompt
    with zero fragile raw `termios` cursor math. Returns None on cancel.
    """
    selectable = [it for it in items if it.is_selectable]
    if not selectable:
        return []

    out = sys.stdout if stream is None else stream
    fzf_bin = shutil.which("fzf")
    if fzf_bin and sys.stdin.isatty() and out.isatty():
        lines = []
        for idx, it in enumerate(selectable):
            tag = f" [{it.status}]" if it.status != "available" else ""
            mark = "*" if it.default_selected else " "
            lines.append(f"{idx}\t{mark} {it.key:<34} {it.old or '-':<14} -> {it.new or '-':<14}{tag}")
        proc = subprocess.run(
            [
                fzf_bin,
                "--multi",
                "--height=60%",
                "--reverse",
                "--delimiter=\t",
                "--with-nth=2..",
                "--header=TAB: toggle | ENTER: apply | ESC: cancel  (* = default eligible)",
            ],
            input="\n".join(lines) + "\n",
            text=True,
            capture_output=True,
            check=False,
        )
        if proc.returncode != 0:
            return None
        chosen: list[PlanItem] = []
        for line in proc.stdout.splitlines():
            head = line.split("\t", 1)[0].strip()
            if head.isdigit():
                i = int(head)
                if 0 <= i < len(selectable):
                    chosen.append(selectable[i])
        return chosen

    # Clean numbered fallback (works on non-TTY pipes and minimal terminals without fzf)
    selected = {i for i, it in enumerate(selectable) if it.default_selected}
    out.write("\n  Select items to upgrade:\n")
    for i, it in enumerate(selectable, start=1):
        mark = "x" if (i - 1) in selected else " "
        note = f" ({it.note})" if it.note else ""
        out.write(f"    {i:>2}. [{mark}] {it.key:<30} {it.old or '-'} -> {it.new or '-'}{note}\n")
    out.write("  Enter numbers to toggle (e.g. `1 3`), `a` (eligible), `n` (none), Enter (apply), or `q` (cancel):\n")
    while True:
        out.write("  select> ")
        out.flush()
        raw = sys.stdin.readline()
        if not raw:
            return None
        cmd = raw.strip().lower()
        if cmd in ("q", "quit", "cancel"):
            return None
        if cmd == "":
            return [selectable[i] for i in sorted(selected)]
        if cmd == "a":
            selected = {i for i, it in enumerate(selectable) if it.default_selected}
            out.write(f"  ({len(selected)} eligible selected)\n")
            continue
        if cmd == "n":
            selected.clear()
            out.write("  (0 selected)\n")
            continue
        toggled = False
        for tok in cmd.replace(",", " ").split():
            if tok.isdigit():
                idx = int(tok) - 1
                if 0 <= idx < len(selectable):
                    if idx in selected:
                        selected.remove(idx)
                    else:
                        selected.add(idx)
                    toggled = True
        if toggled:
            out.write(f"  ({len(selected)} selected)\n")
        else:
            out.write("  Unknown input; enter item numbers, Enter to apply, or q to cancel.\n")


def retry_command_for_failures(failed_keys: list[str]) -> str | None:
    if not failed_keys:
        return None
    uniq = sorted(set(failed_keys))
    return "dotfiles upgrade " + " ".join(uniq)


def render_apply_results(
    results: list[LayerResult],
    *,
    elapsed: float,
    stream=None,
) -> None:
    out = sys.stdout if stream is None else stream
    color = color_enabled(out)
    g = _glyphs(out)

    out.write("\n")
    all_failed: list[str] = []
    total_changes = 0
    for res in results:
        all_failed.extend(res.failed_keys)
        total_changes += len(res.changes)
        icon = (
            _c("32", g["ok"], color)
            if res.status == "ok"
            else _c("33", g["warn"], color)
            if res.status == "warn"
            else _c("2", g["skip"], color)
            if res.status == "skipped"
            else _c("31", g["err"], color)
        )
        detail = res.summary or (
            f"{len(res.changes)} updated" if res.changes else ("no changes" if res.status == "ok" else res.status)
        )
        out.write(
            f"  {icon} {_c('1', f'{res.layer:<10}', color)}  {detail}  "
            f"{_c('2', format_duration(res.elapsed), color)}\n"
        )
        for ch in res.changes:
            if ch.old and ch.new:
                out.write(
                    f"      {ch.name:<26} {_c('2', ch.old, color)} {_c('2', g['arrow'], color)} {_c('36', ch.new, color)}\n"
                )
            elif ch.new:
                out.write(f"      {ch.name:<26} {_c('32', '+ ' + ch.new, color)}\n")
            elif ch.old:
                out.write(f"      {ch.name:<26} {_c('31', '- ' + ch.old, color)}\n")
        for note in res.notes:
            out.write(f"      {_c('2', note, color)}\n")
        for sev, msg in res.issues:
            c_code = "31" if sev == "error" else "33"
            out.write(f"      {_c(c_code, g['warn'] + ' ' + msg, color)}\n")
        if res.status == "error" and res.error_output:
            for ln in res.error_output.splitlines()[:6]:
                out.write(f"      {_c('31', ln, color)}\n")

    out.write(
        f"\n  {_c('2', f'Completed in {format_duration(elapsed)} · {total_changes} change(s)', color)}\n"
    )
    retry = retry_command_for_failures(all_failed)
    if retry:
        out.write(f"  {_c('33', 'Retry failed:', color)} {retry}\n")


def build_json_report(
    *,
    mode: str,
    status: str,
    exit_code: int,
    filt: UpgradeFilter,
    probes: dict[str, LayerProbe],
    results: list[LayerResult],
    reconcile_result: LayerResult | None,
    doctor_result: LayerResult | None,
    proxy_warning: str | None,
    elapsed: float,
) -> dict:
    all_failed: list[str] = []
    for res in results:
        all_failed.extend(res.failed_keys)

    probes_json = {}
    for layer in ALL_LAYERS:
        p = probes.get(layer)
        if p is None:
            continue
        probes_json[layer] = {
            "status": p.status,
            "elapsed": round(p.elapsed, 3),
            "attempted": p.attempted_count,
            "up_to_date": p.up_to_date_count,
            "failed": p.failed_count,
            "summary": p.summary,
            "notes": p.notes,
            "error_output": p.error_output,
            "items": [it.to_dict() for it in p.items],
        }

    applied_json = [
        {
            "layer": r.layer,
            "status": r.status,
            "elapsed": round(r.elapsed, 3),
            "diff_available": r.diff_available,
            "failed_keys": r.failed_keys,
            "summary": r.summary,
            "notes": r.notes,
            "error_output": r.error_output,
            "changes": [
                {"name": c.name, "old": c.old, "new": c.new, "kind": c.kind, "note": c.note}
                for c in r.changes
            ],
        }
        for r in results
    ]

    def _pf_json(r: LayerResult | None) -> dict | None:
        if r is None:
            return None
        return {
            "status": r.status,
            "elapsed": round(r.elapsed, 3),
            "summary": r.summary,
            "notes": r.notes,
            "issues": [{"severity": s, "message": m} for s, m in r.issues],
            "error_output": r.error_output,
        }

    return {
        "schema_version": 2,
        "mode": mode,
        "status": status,
        "exit_code": exit_code,
        "elapsed": round(elapsed, 3),
        "filter": {
            "layers": filt.layers,
            "targets": filt.raw_targets,
            "excludes": filt.raw_excludes,
            "notices": filt.notices,
        },
        "proxy_warning": proxy_warning,
        "probes": probes_json,
        "results": applied_json,
        "reconcile": _pf_json(reconcile_result),
        "doctor": _pf_json(doctor_result),
        "retry_command": retry_command_for_failures(all_failed),
    }


def emit_ndjson(event: str, payload: dict | None = None, stream=None) -> None:
    out = sys.stdout if stream is None else stream
    record = {"event": event}
    if payload:
        record.update(payload)
    out.write(json.dumps(record, separators=(",", ":")) + "\n")
    out.flush()
