#!/usr/bin/env python3
"""Losslessly export the final assistant report from an interactive `pi` pane.

Uses `pi`'s `/export <jsonl>` command into a temporary file co-located with
`--out` (so host panes can always write it even across sandboxed `/tmp`
boundaries), extracts the verbatim assistant text plus read-file audit list,
and removes the temporary export automatically.
"""

from __future__ import annotations

import argparse
import json
import os
import secrets
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


def parse_pi_jsonl(text: str) -> tuple[str, list[str]]:
    last_text: str | None = None
    files_read: set[str] = set()

    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        obj = json.loads(line)
        if not isinstance(obj, dict):
            continue
        msg = obj.get("message") if isinstance(obj.get("message"), dict) else obj
        if msg.get("role") != "assistant":
            continue

        content = msg.get("content")
        texts: list[str] = []
        if isinstance(content, str) and content.strip():
            texts.append(content)
        elif isinstance(content, list):
            for block in content:
                if not isinstance(block, dict):
                    continue
                btype = block.get("type")
                if btype == "text" and isinstance(block.get("text"), str) and block["text"].strip():
                    texts.append(block["text"])
                elif btype in ("toolCall", "tool_use"):
                    args = block.get("arguments") or block.get("input") or {}
                    if isinstance(args, dict):
                        for key in ("path", "file_path"):
                            val = args.get(key)
                            if isinstance(val, str) and val.strip():
                                files_read.add(val.strip())

        if texts:
            last_text = "\n\n".join(texts).strip()

    if not last_text:
        raise ValueError("no assistant text message found in exported JSONL")
    return last_text, sorted(files_read)


def _herdr_prefix(machine: str | None) -> list[str]:
    cmd = ["herdr"]
    if machine:
        cmd.extend(["--machine", machine])
    return cmd


def _wait_stable_jsonl(path: Path, timeout: float) -> str:
    deadline = time.monotonic() + max(0.5, timeout)
    last_size = -1
    stable_ticks = 0
    while time.monotonic() < deadline:
        if path.is_file():
            size = path.stat().st_size
            if size > 0 and size == last_size:
                stable_ticks += 1
                if stable_ticks >= 2:
                    text = path.read_text(encoding="utf-8")
                    # Ensure every non-empty line is complete JSON before returning.
                    try:
                        for raw in text.splitlines():
                            if raw.strip():
                                json.loads(raw)
                        return text
                    except json.JSONDecodeError:
                        stable_ticks = 0
            else:
                last_size = size
                stable_ticks = 0
        time.sleep(0.25)
    raise TimeoutError(f"timed out waiting for pi /export file: {path}")


def export_report(
    *,
    out_path: Path,
    pane: str | None = None,
    from_jsonl: Path | None = None,
    machine: str | None = None,
    timeout: float = 30.0,
) -> dict[str, Any]:
    out_path = out_path.resolve()
    out_path.parent.mkdir(parents=True, exist_ok=True)

    if from_jsonl is not None:
        raw_text = from_jsonl.read_text(encoding="utf-8")
    else:
        if not pane:
            raise ValueError("pass --pane <pane-id> or --from-jsonl <path>")
        tmp_jsonl = out_path.parent / f".pi-export-{os.getpid()}-{secrets.token_hex(4)}.jsonl"
        prefix = _herdr_prefix(machine)
        try:
            subprocess.run(
                [*prefix, "pane", "send-text", pane, f"/export {tmp_jsonl}"],
                text=True,
                capture_output=True,
                check=True,
            )
            subprocess.run(
                [*prefix, "pane", "send-keys", pane, "enter"],
                text=True,
                capture_output=True,
                check=True,
            )
            raw_text = _wait_stable_jsonl(tmp_jsonl, timeout=timeout)
        finally:
            tmp_jsonl.unlink(missing_ok=True)

    report_text, files_read = parse_pi_jsonl(raw_text)
    out_path.write_text(report_text + "\n", encoding="utf-8")
    return {
        "out": str(out_path),
        "chars": len(report_text),
        "files_read": files_read,
    }


def _run_selftest() -> int:
    sample_lines = [
        json.dumps({"type": "session", "id": "s1"}),
        json.dumps({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "toolCall", "name": "read", "arguments": {"path": "src/a.py"}},
                    {"type": "tool_use", "name": "read", "input": {"file_path": "src/b.py"}},
                ],
            },
        }),
        json.dumps({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "Intermediate note."}],
            },
        }),
        json.dumps({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "text",
                        "text": "# Findings\n\nVerified $\\|M M^\\top - P\\|_2 \\le \\epsilon$.",
                    },
                ],
            },
        }),
    ]
    sample_jsonl = "\n".join(sample_lines) + "\n"

    text, files = parse_pi_jsonl(sample_jsonl)
    assert "Verified $\\|M M^\\top - P\\|_2 \\le \\epsilon$." in text, text
    assert files == ["src/a.py", "src/b.py"], files

    with tempfile.TemporaryDirectory(prefix="export-pi-report-test-") as tmp:
        root = Path(tmp)
        in_jsonl = root / "sample.jsonl"
        in_jsonl.write_text(sample_jsonl, encoding="utf-8")
        out_md = root / "reports" / "offline.md"
        res_offline = export_report(out_path=out_md, from_jsonl=in_jsonl)
        assert out_md.read_text(encoding="utf-8").strip() == text
        assert res_offline["files_read"] == ["src/a.py", "src/b.py"]

        fake_bin = root / "bin"
        fake_bin.mkdir()
        stub = fake_bin / "herdr"
        stub.write_text(
            "#!/usr/bin/env python3\n"
            "import os, sys\n"
            "from pathlib import Path\n"
            "args = sys.argv[1:]\n"
            "if args[:2] == ['pane', 'send-text'] and args[3].startswith('/export '):\n"
            "    dst = Path(args[3].split(' ', 1)[1])\n"
            "    src_text = Path(os.environ['STUB_JSONL']).read_text(encoding='utf-8')\n"
            "    dst.write_text(src_text, encoding='utf-8')\n",
            encoding="utf-8",
        )
        stub.chmod(0o755)

        old_env = os.environ.copy()
        try:
            os.environ["PATH"] = f"{fake_bin}:{old_env.get('PATH', '')}"
            os.environ["STUB_JSONL"] = str(in_jsonl)
            live_out = root / "shared" / "live.md"
            res_live = export_report(out_path=live_out, pane="w1:p2", timeout=5.0)
            assert live_out.read_text(encoding="utf-8").strip() == text
            assert res_live["files_read"] == ["src/a.py", "src/b.py"]
            leftovers = list(live_out.parent.glob(".pi-export-*.jsonl"))
            assert not leftovers, leftovers
        finally:
            os.environ.clear()
            os.environ.update(old_env)
    return 0


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--selftest", action="store_true", help="Run offline self-tests and exit.")
    parser.add_argument("--pane", help="Herdr pane ID hosting the interactive pi session.")
    parser.add_argument(
        "--out",
        help="Destination Markdown path (in a host-visible shared directory).",
    )
    parser.add_argument(
        "--from-jsonl",
        help="Parse an already-exported pi JSONL file instead of driving herdr.",
    )
    parser.add_argument("--machine", help="Target Herdr remote machine profile.")
    parser.add_argument(
        "--timeout",
        type=float,
        default=30.0,
        help="Export wait timeout in seconds.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.selftest:
        return _run_selftest()
    if not args.out or (not args.pane and not args.from_jsonl):
        print("error: --out and either --pane or --from-jsonl are required", file=sys.stderr)
        return 2
    result = export_report(
        out_path=Path(args.out),
        pane=args.pane,
        from_jsonl=Path(args.from_jsonl) if args.from_jsonl else None,
        machine=args.machine,
        timeout=args.timeout,
    )
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
