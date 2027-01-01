#!/usr/bin/env python3
"""Launch a long-running job in a persistent Herdr pane with live log capture.

Splits a background (`--no-focus`) Herdr pane, tees live stdout/stderr to a log
file with an exit sentinel, records pane metadata JSON, and optionally waits for
a startup liveness pattern (`--ready-match` / `--ready-regex`) before returning.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

DEFAULT_SENTINEL = "__HERDR_JOB_DONE__"


def _herdr_prefix(machine: str | None) -> list[str]:
    cmd = ["herdr"]
    if machine:
        cmd.extend(["--machine", machine])
    return cmd


def _run_herdr(args: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(args, text=True, capture_output=True, check=check)


def sanitize_name(raw: str) -> str:
    cleaned = re.sub(r"[^A-Za-z0-9._-]+", "-", raw.strip()).strip("-")
    return (cleaned or "herdr-job")[:48]


def build_wrapped_command(cmd_str: str, log_path: str, sentinel: str) -> str:
    log_parent = str(Path(log_path).parent)
    q_parent = shlex.quote(log_parent)
    q_log = shlex.quote(log_path)
    split_at = max(1, len(sentinel) // 2)
    q_head = shlex.quote(sentinel[:split_at])
    q_tail = shlex.quote(sentinel[split_at:])
    inner = (
        f"export PYTHONUNBUFFERED=1; "
        f"mkdir -p {q_parent}; "
        f"{{ {cmd_str}; }} 2>&1 | tee {q_log}; "
        f"rc=${{PIPESTATUS[0]}}; "
        f"printf 'EXIT_CODE=%s %s%s\\n' \"$rc\" {q_head} {q_tail} | tee -a {q_log}; "
        f"exit \"$rc\""
    )
    return f"bash -c {shlex.quote(inner)}"


def _parse_pane_id(stdout: str) -> str:
    data = json.loads(stdout)
    pane = data.get("result", {}).get("pane", {}) if isinstance(data, dict) else {}
    pane_id = pane.get("pane_id")
    if not isinstance(pane_id, str) or not pane_id:
        raise RuntimeError(f"herdr pane split returned unexpected JSON: {stdout.strip()}")
    return pane_id


def launch_job(
    *,
    command: str,
    log_path: str,
    name: str | None = None,
    meta_path: str | None = None,
    cwd: str | None = None,
    direction: str = "right",
    machine: str | None = None,
    pane: str | None = None,
    ready_match: str | None = None,
    ready_regex: str | None = None,
    ready_timeout: float = 180.0,
    tail_lines: int = 40,
    sentinel: str = DEFAULT_SENTINEL,
) -> tuple[int, dict[str, Any]]:
    if ready_match and ready_regex:
        raise ValueError("pass at most one of --ready-match or --ready-regex")
    if not machine and os.environ.get("HERDR_ENV") != "1":
        raise RuntimeError("local herdr sessions require HERDR_ENV=1 (or pass --machine <host>)")

    job_name = sanitize_name(name or Path(log_path).stem)
    prefix = _herdr_prefix(machine)

    split_cmd = [*prefix, "pane", "split"]
    if pane:
        split_cmd.extend(["--pane", pane])
    elif not machine:
        split_cmd.append("--current")
    split_cmd.extend(["--direction", direction, "--no-focus"])
    if cwd:
        split_cmd.extend(["--cwd", cwd])

    split_res = _run_herdr(split_cmd)
    pane_id = _parse_pane_id(split_res.stdout)
    _run_herdr([*prefix, "pane", "rename", pane_id, job_name])

    wrapped = build_wrapped_command(command, log_path, sentinel)
    _run_herdr([*prefix, "pane", "run", pane_id, wrapped])

    resolved_meta: str | None = None
    if not machine:
        log_file = Path(log_path)
        log_file.parent.mkdir(parents=True, exist_ok=True)
        meta_file = Path(meta_path) if meta_path else Path(f"{log_path}.pane.json")
        meta_file.parent.mkdir(parents=True, exist_ok=True)
        meta_payload = {
            "pane_id": pane_id,
            "name": job_name,
            "log": str(log_file),
            "sentinel": sentinel,
        }
        meta_file.write_text(json.dumps(meta_payload, indent=2) + "\n", encoding="utf-8")
        resolved_meta = str(meta_file)

    ready: bool | None = None
    if ready_match or ready_regex:
        wait_cmd = [*prefix, "pane", "wait-output", pane_id, "--source", "recent-unwrapped"]
        if ready_match:
            wait_cmd.extend(["--match", ready_match])
        else:
            wait_cmd.extend(["--regex", ready_regex or ""])
        wait_cmd.extend(["--timeout", str(max(1000, int(ready_timeout * 1000)))])
        wait_res = _run_herdr(wait_cmd, check=False)
        ready = wait_res.returncode == 0

    read_res = _run_herdr(
        [
            *prefix,
            "pane",
            "read",
            pane_id,
            "--source",
            "recent-unwrapped",
            "--ansi",
            "--lines",
            str(max(1, tail_lines)),
        ],
        check=False,
    )
    payload: dict[str, Any] = {
        "pane_id": pane_id,
        "name": job_name,
        "machine": machine,
        "log": log_path,
        "meta": resolved_meta,
        "sentinel": sentinel,
        "ready": ready,
        "tail": read_res.stdout.rstrip("\n"),
    }
    exit_code = 1 if ready is False else 0
    return exit_code, payload


def _run_selftest() -> int:
    with tempfile.TemporaryDirectory(prefix="herdr-run-job-test-") as tmp:
        root = Path(tmp)
        log_path = root / "out" / "real.log"
        wrapped = build_wrapped_command(
            "python3 -c 'print(\"step 1 ok\")'",
            str(log_path),
            DEFAULT_SENTINEL,
        )
        assert DEFAULT_SENTINEL not in wrapped, wrapped
        res = subprocess.run(wrapped, shell=True, text=True, capture_output=True, check=True)
        assert "step 1 ok" in res.stdout, res.stdout
        assert f"EXIT_CODE=0 {DEFAULT_SENTINEL}" in log_path.read_text(encoding="utf-8")

        fake_bin = root / "bin"
        fake_bin.mkdir()
        calls_file = root / "calls.jsonl"
        stub = fake_bin / "herdr"
        stub.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "args = sys.argv[1:]\n"
            "with Path(os.environ['STUB_CALLS']).open('a', encoding='utf-8') as f:\n"
            "    f.write(json.dumps(args) + '\\n')\n"
            "cmd = args[2:] if len(args) >= 2 and args[0] == '--machine' else args\n"
            "if cmd[:2] == ['pane', 'split']:\n"
            "    print(json.dumps({'result': {'pane': {'pane_id': 'w1:p9'}}}))\n"
            "elif cmd[:2] == ['pane', 'wait-output']:\n"
            "    sys.exit(int(os.environ.get('STUB_WAIT_RC', '0')))\n"
            "elif cmd[:2] == ['pane', 'read']:\n"
            "    print('step 1 live output')\n",
            encoding="utf-8",
        )
        stub.chmod(0o755)

        old_env = os.environ.copy()
        try:
            os.environ["PATH"] = f"{fake_bin}:{old_env.get('PATH', '')}"
            os.environ["HERDR_ENV"] = "1"
            os.environ["STUB_CALLS"] = str(calls_file)
            os.environ["STUB_WAIT_RC"] = "0"

            job_log = root / "logs" / "pilot.log"
            rc, data = launch_job(
                command="echo hello",
                log_path=str(job_log),
                name="pilot-s0",
                cwd=str(root),
                ready_match="step 1",
                ready_timeout=10,
            )
            assert rc == 0 and data["pane_id"] == "w1:p9" and data["ready"] is True, data
            meta = Path(data["meta"])
            meta_obj = json.loads(meta.read_text(encoding="utf-8"))
            assert meta.is_file() and meta_obj["pane_id"] == "w1:p9"

            os.environ["STUB_WAIT_RC"] = "1"
            rc_fail, data_fail = launch_job(
                command="echo silent",
                log_path=str(root / "logs" / "silent.log"),
                ready_match="never-appears",
                ready_timeout=5,
            )
            assert rc_fail == 1 and data_fail["ready"] is False, data_fail

            calls_file.unlink()
            os.environ.pop("HERDR_ENV", None)
            os.environ["STUB_WAIT_RC"] = "0"
            rc_remote, data_remote = launch_job(
                command="echo remote",
                log_path="/tmp/remote.log",
                machine="gpu-box",
                ready_regex="step [0-9]+",
            )
            assert rc_remote == 0 and data_remote["meta"] is None, data_remote
            recorded = [
                json.loads(line)
                for line in calls_file.read_text(encoding="utf-8").splitlines()
            ]
            assert recorded[0][:4] == ["--machine", "gpu-box", "pane", "split"], recorded[0]
            assert "--current" not in recorded[0], recorded[0]
        finally:
            os.environ.clear()
            os.environ.update(old_env)
    return 0


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--selftest", action="store_true", help="Run offline self-tests and exit.")
    parser.add_argument("--name", help="Pane label (defaults to sanitized log stem).")
    parser.add_argument("--log", help="Log file path for live tee capture.")
    parser.add_argument("--meta", help="Metadata JSON path (default: <log>.pane.json).")
    parser.add_argument(
        "--cwd",
        default=None,
        help="Working directory for the new pane (default: current dir).",
    )
    parser.add_argument("--direction", choices=("right", "down"), default="right")
    parser.add_argument("--machine", help="Target Herdr remote machine profile.")
    parser.add_argument("--pane", help="Explicit pane ID to split (local default: --current).")
    parser.add_argument(
        "--ready-match",
        help="Substring required in live pane output before returning.",
    )
    parser.add_argument(
        "--ready-regex",
        help="Regex required in live pane output before returning.",
    )
    parser.add_argument(
        "--ready-timeout",
        type=float,
        default=180.0,
        help="Liveness wait timeout in seconds.",
    )
    parser.add_argument(
        "--tail-lines",
        type=int,
        default=40,
        help="Number of tail lines returned in JSON.",
    )
    parser.add_argument("--sentinel", default=DEFAULT_SENTINEL, help="Completion sentinel token.")
    parser.add_argument(
        "--shell",
        action="store_true",
        help="Treat command argument as a single shell string.",
    )
    parser.add_argument(
        "command",
        nargs=argparse.REMAINDER,
        help="Command to run (precede with --).",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.selftest:
        return _run_selftest()

    cmd_parts = list(args.command)
    if cmd_parts and cmd_parts[0] == "--":
        cmd_parts = cmd_parts[1:]
    if not args.log or not cmd_parts:
        print("error: --log and a command after -- are required", file=sys.stderr)
        return 2

    cmd_str = " ".join(cmd_parts) if args.shell else shlex.join(cmd_parts)
    cwd = args.cwd if args.cwd is not None else (None if args.machine else os.getcwd())
    rc, payload = launch_job(
        command=cmd_str,
        log_path=args.log,
        name=args.name,
        meta_path=args.meta,
        cwd=cwd,
        direction=args.direction,
        machine=args.machine,
        pane=args.pane,
        ready_match=args.ready_match,
        ready_regex=args.ready_regex,
        ready_timeout=args.ready_timeout,
        tail_lines=args.tail_lines,
        sentinel=args.sentinel,
    )
    print(json.dumps(payload, indent=2))
    return rc


if __name__ == "__main__":
    raise SystemExit(main())
