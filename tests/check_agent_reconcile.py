#!/usr/bin/env python3
"""Offline tests for the unified 4-agent control plane and agent-notify hook."""

import copy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
RECONCILE = ROOT / "dot_local/libexec/dotfiles/executable_agent-reconcile.py"
RUNTIME_RECONCILE = ROOT / "dot_local/libexec/dotfiles/executable_dotfiles-reconcile"
NOTIFY = ROOT / "private_dot_agents/hooks/executable_agent-notify.py"
AGENTS = tomllib.loads((ROOT / ".chezmoidata/agents.toml").read_text())["agents"]


def run_reconcile(target, raw, spec):
    cmd = [sys.executable, str(RECONCILE), target, "--spec", json.dumps(spec)]
    return subprocess.run(
        cmd,
        input=raw,
        text=True,
        capture_output=True,
        check=True,
    )


base_spec = {
    "agents": AGENTS,
    "bundles": ["core", "dev", "desktop"],
    "claude_profile": "strict",
}

# 1. Claude settings: strict vs remote-control privacy, gh deny/ask, Stop hook,
#    and automatic cleanup of retired key-guard.py PreToolUse hook.
claude_in = json.dumps({
    "theme": "dark",
    "env": {"CUSTOM_VAR": "keep", "DO_NOT_TRACK": "1"},
    "permissions": {"deny": ["Read(~/.custom)"]},
    "hooks": {
        "PreToolUse": [
            {"matcher": "Bash", "hooks": [{"type": "command", "command": "other-hook"}]},
            {"matcher": "Bash|Read", "hooks": [{"type": "command", "command": "~/.agents/hooks/key-guard.py"}]},
        ]
    },
})
res = run_reconcile("claude-settings", claude_in, base_spec)
strict_out = json.loads(res.stdout)
assert strict_out["theme"] == "dark"
assert strict_out["env"]["CUSTOM_VAR"] == "keep"
assert strict_out["env"]["DISABLE_TELEMETRY"] == "1"
assert strict_out["env"]["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"] == "1"
assert "Read(~/.custom)" in strict_out["permissions"]["deny"]
assert "Bash(gh repo delete:*)" in strict_out["permissions"]["deny"]
assert "Bash(gh api:*)" in strict_out["permissions"]["ask"]
assert all(
    h["command"] != "~/.agents/hooks/key-guard.py"
    for g in strict_out["hooks"].get("PreToolUse", [])
    for h in g["hooks"]
), strict_out["hooks"]
assert any(
    h["command"] == "other-hook"
    for g in strict_out["hooks"]["PreToolUse"]
    for h in g["hooks"]
)
assert any(
    h["command"] == AGENTS["hooks"]["notify"]
    for g in strict_out["hooks"]["Stop"]
    for h in g["hooks"]
)
# Idempotency: unchanged input returned byte-for-byte
assert run_reconcile("claude-settings", res.stdout, base_spec).stdout == res.stdout

# Remote-control profile strips conflicting telemetry vars and disables autoupdater
rc_spec = {**base_spec, "claude_profile": "remote-control"}
rc_out = json.loads(run_reconcile("claude-settings", res.stdout, rc_spec).stdout)
for conflict in ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "DISABLE_TELEMETRY", "DO_NOT_TRACK", "DISABLE_GROWTHBOOK"):
    assert conflict not in rc_out["env"], conflict
assert rc_out["env"]["DISABLE_AUTOUPDATER"] == "1"
assert rc_out["env"]["DISABLE_ERROR_REPORTING"] == "1"

# 2. Codex config: [otel] privacy, MCP injection, idempotency, and automatic
#    migration stripping legacy default_permissions = "key-guard" + [permissions.key-guard].
codex_in = (
    'default_permissions = "key-guard"\n'
    'model = "gpt-6.1"\n\n'
    '[otel]\n'
    'exporter = "otlp"\n'
    'custom_flag = true\n\n'
    '[permissions.key-guard]\n'
    'description = "legacy"\n'
    'extends = ":workspace"\n\n'
    '[permissions.key-guard.filesystem]\n'
    '"~/.secrets" = "deny"\n\n'
    '[projects."/tmp/demo"]\n'
    'trust_level = "trusted"\n'
)
mcp_spec = copy.deepcopy(base_spec)
mcp_spec["agents"]["mcp"] = {
    "demo": {
        "targets": ["codex", "agy"],
        "bundles": ["desktop"],
        "command": "demo-mcp",
        "args": ["--readonly"],
        "env": {"MODE": "safe"},
    },
    "skipped": {
        "targets": ["codex", "agy"],
        "bundles": ["nonexistent"],
        "command": "should-not-appear",
    },
}
codex_res = run_reconcile("codex-config", codex_in, mcp_spec)
codex_parsed = tomllib.loads(codex_res.stdout)
assert codex_parsed["model"] == "gpt-6.1"
assert "default_permissions" not in codex_parsed
assert "permissions" not in codex_parsed
assert codex_parsed["otel"]["exporter"] == "none"
assert codex_parsed["otel"]["log_user_prompt"] is False
assert codex_parsed["otel"]["custom_flag"] is True
assert codex_parsed["projects"]["/tmp/demo"]["trust_level"] == "trusted"
assert codex_parsed["mcp_servers"]["demo"] == {
    "command": "demo-mcp",
    "args": ["--readonly"],
    "env": {"MODE": "safe"},
}
assert "skipped" not in codex_parsed["mcp_servers"]
assert run_reconcile("codex-config", codex_res.stdout, mcp_spec).stdout == codex_res.stdout

# 3. Codex hooks: preserves Herdr SessionStart and RTK PreToolUse, strips retired key-guard, adds Stop notify
codex_hooks_in = json.dumps({
    "hooks": {
        "PreToolUse": [
            {"matcher": "Bash", "hooks": [{"type": "command", "command": "rtk hook codex"}]},
            {"matcher": "Bash|mcp__.*", "hooks": [{"type": "command", "command": "~/.agents/hooks/key-guard.py"}]},
        ],
        "SessionStart": [{"hooks": [{"type": "command", "command": "bash herdr.sh"}]}],
    }
})
ch_res = run_reconcile("codex-hooks", codex_hooks_in, base_spec)
ch_out = json.loads(ch_res.stdout)
assert len(ch_out["hooks"]["PreToolUse"]) == 1
assert ch_out["hooks"]["PreToolUse"][0]["hooks"][0]["command"] == "rtk hook codex"
assert len(ch_out["hooks"]["SessionStart"]) == 1
assert len(ch_out["hooks"]["Stop"]) == 1
assert run_reconcile("codex-hooks", ch_res.stdout, base_spec).stdout == ch_res.stdout

# 4. Antigravity CLI hooks & MCP: preserves Herdr hook, strips legacy dotfiles-key-guard, sets Stop notify
agy_hooks_in = json.dumps({
    "herdr": {"PreInvocation": [{"type": "command", "command": "bash herdr.sh", "timeout": 10}]},
    "dotfiles-key-guard": {"PreToolUse": [{"matcher": "run_command", "hooks": [{"type": "command", "command": "~/.agents/hooks/key-guard.py"}]}]},
})
ah_res = run_reconcile("agy-hooks", agy_hooks_in, base_spec)
ah_out = json.loads(ah_res.stdout)
assert "herdr" in ah_out
assert "dotfiles-key-guard" not in ah_out
assert ah_out["dotfiles-agent-notify"]["Stop"][0]["command"] == AGENTS["hooks"]["notify"]
assert run_reconcile("agy-hooks", ah_res.stdout, base_spec).stdout == ah_res.stdout

# Antigravity RTK plugin hook is wrapped fail-open by dotfiles-reconcile (integrations domain)
# without chezmoi touching ~/.gemini/config/plugins/rtk/hooks.json when RTK is absent.
with tempfile.TemporaryDirectory(prefix="dotfiles-rtk-hook-") as rtk_tmp:
    rtk_home = Path(rtk_tmp)
    rtk_hooks = rtk_home / ".gemini/config/plugins/rtk/hooks.json"
    rtk_hooks.parent.mkdir(parents=True)
    rtk_hooks.write_text(
        json.dumps(
            {
                "rtk-rewrite": {
                    "enabled": True,
                    "PreToolUse": [
                        {
                            "matcher": "run_command",
                            "hooks": [{"type": "command", "command": "rtk hook antigravity", "timeout": 10}],
                        }
                    ],
                }
            }
        ),
        encoding="utf-8",
    )
    rtk_cfg = rtk_home / "reconcile.json"
    rtk_cfg.write_text(
        json.dumps({"schema_version": 1, "machine": "workstation", "bundles": ["dev"]}),
        encoding="utf-8",
    )
    rtk_env = {
        "HOME": str(rtk_home),
        "XDG_CONFIG_HOME": str(rtk_home / ".config"),
        "XDG_STATE_HOME": str(rtk_home / ".local/state"),
        "XDG_DATA_HOME": str(rtk_home / ".local/share"),
        "PATH": "/usr/bin:/bin",
    }
    subprocess.run(
        [sys.executable, "-B", str(RUNTIME_RECONCILE), "--domain", "integrations", "--config", str(rtk_cfg)],
        env=rtk_env,
        check=True,
        capture_output=True,
        text=True,
    )
    first_rtk = rtk_hooks.read_text(encoding="utf-8")
    rtk_out = json.loads(first_rtk)
    rtk_cmd = rtk_out["rtk-rewrite"]["PreToolUse"][0]["hooks"][0]["command"]
    assert rtk_cmd != "rtk hook antigravity" and "rtk hook antigravity" in rtk_cmd, rtk_cmd
    # Idempotency on second run
    subprocess.run(
        [sys.executable, "-B", str(RUNTIME_RECONCILE), "--domain", "integrations", "--config", str(rtk_cfg)],
        env=rtk_env,
        check=True,
        capture_output=True,
        text=True,
    )
    assert rtk_hooks.read_text(encoding="utf-8") == first_rtk
    fallback = subprocess.run(
        ["sh", "-c", rtk_cmd],
        env={"PATH": "/usr/bin:/bin"},
        text=True,
        capture_output=True,
        check=True,
    )
    assert json.loads(fallback.stdout) == {"decision": "allow"}, fallback
    assert fallback.stderr == "", fallback

# Empty MCP config stays valid JSON object when no managed servers apply
assert run_reconcile("agy-mcp", "", base_spec).stdout == "{}\n"
assert run_reconcile("agy-mcp", "{}\n", base_spec).stdout == "{}\n"
agy_mcp_in = json.dumps({"mcpServers": {"local-tool": {"command": "local-bin"}}})
am_res = run_reconcile("agy-mcp", agy_mcp_in, mcp_spec)
am_out = json.loads(am_res.stdout)
assert am_out["mcpServers"]["local-tool"] == {"command": "local-bin"}
assert am_out["mcpServers"]["demo"]["command"] == "demo-mcp"
assert "skipped" not in am_out["mcpServers"]
assert run_reconcile("agy-mcp", am_res.stdout, mcp_spec).stdout == am_res.stdout

# 5. Pi settings: preserves interactive model/thinking prefs and local/object packages,
#    deduplicates pinned specs, sets defaultInheritGlobalContext, and cleans legacy overrides.
pi_wanted = [f"npm:{name}" for name in AGENTS["pi"]["packages"]]
pi_first_name = AGENTS["pi"]["packages"][0]
pi_second_name = AGENTS["pi"]["packages"][1]
pi_local_pkg = {"source": "npm:local-only", "extensions": []}
pi_filtered_pkg = {"source": f"npm:{pi_second_name}@0.1.0", "skills": ["-disabled-skill"]}
pi_in = json.dumps({
    "deviceId": "dev-1",
    "theme": "local-theme",
    "defaultProvider": "google-ai-ultra",
    "defaultModel": "gemini-4-neon",
    "defaultThinkingLevel": "medium",
    "npmCommand": ["pnpm"],
    "packages": [
        pi_local_pkg,
        f"npm:{pi_first_name}@old",
        {"source": f"npm:{pi_first_name}@dup", "extensions": []},
        f"npm:{pi_first_name}-extra",
        pi_filtered_pkg,
    ],
    "subagents": {
        "defaultSubagentOnlyExtensions": ["~/.pi/agent/extensions/dotfiles-guard.ts", "~/.pi/agent/extensions/custom.ts"],
        "agentOverrides": {
            "scout": {"inheritProjectContext": True, "inheritGlobalContext": True},
            "worker": {"inheritProjectContext": True, "inheritGlobalContext": False},
            "reviewer": {"model": "custom/model", "inheritProjectContext": True, "inheritGlobalContext": True},
        },
    },
})
pi_res = run_reconcile("pi-settings", pi_in, base_spec)
pi_out = json.loads(pi_res.stdout)
assert pi_out["defaultProvider"] == "google-ai-ultra"
assert pi_out["defaultModel"] == "gemini-4-neon"
assert pi_out["defaultThinkingLevel"] == "medium"
assert pi_out["theme"] == "local-theme"
assert pi_out["npmCommand"] == ["pnpm"]
assert pi_out["packages"] == [
    pi_local_pkg,
    f"npm:{pi_first_name}",
    f"npm:{pi_first_name}-extra",
    {"source": f"npm:{pi_second_name}", "skills": ["-disabled-skill"]},
    *[src for src in pi_wanted if src not in {f"npm:{pi_first_name}", f"npm:{pi_second_name}"}],
], pi_out["packages"]
assert pi_out["subagents"]["defaultInheritGlobalContext"] is True
assert pi_out["subagents"]["defaultSubagentOnlyExtensions"] == ["~/.pi/agent/extensions/custom.ts"]
assert "scout" not in pi_out["subagents"]["agentOverrides"]
assert pi_out["subagents"]["agentOverrides"]["worker"] == {
    "inheritProjectContext": True,
    "inheritGlobalContext": False,
}
assert pi_out["subagents"]["agentOverrides"]["reviewer"] == {"model": "custom/model"}
assert run_reconcile("pi-settings", pi_res.stdout, base_spec).stdout == pi_res.stdout
compact_pi = json.dumps(pi_out, separators=(",", ":"))
assert run_reconcile("pi-settings", compact_pi, base_spec).stdout == compact_pi

# Pure legacy agentOverrides (no custom overrides) are dropped completely.
pi_legacy_only = json.dumps({
    "packages": pi_wanted,
    "subagents": {
        "agentOverrides": {
            "scout": {"inheritProjectContext": True, "inheritGlobalContext": True},
            "delegate": {"inheritProjectContext": True, "inheritGlobalContext": True},
        }
    },
})
pi_legacy_out = json.loads(run_reconcile("pi-settings", pi_legacy_only, base_spec).stdout)
assert pi_legacy_out["subagents"] == {"defaultInheritGlobalContext": True}, pi_legacy_out

# Empty input seeds shared packages and subagent global context without forcing model settings.
pi_empty_out = json.loads(run_reconcile("pi-settings", "", base_spec).stdout)
assert pi_empty_out == {
    "packages": pi_wanted,
    "subagents": {"defaultInheritGlobalContext": True},
}, pi_empty_out

# Invalid Pi settings fail open with a warning.
for bad_pi in ("invalid JSON\n", "[]\n", '{"packages":null}\n'):
    bad_pi_res = run_reconcile("pi-settings", bad_pi, base_spec)
    assert bad_pi_res.stdout == bad_pi and "unchanged" in bad_pi_res.stderr, bad_pi_res

# 6. agent-notify.py contract: agy Stop ALWAYS prints `{}` and exits 0; Claude/Codex silent exit 0
quiet_env = {**os.environ, "DOTFILES_AGENT_NOTIFY": "0"}
agy_stop = subprocess.run(
    [sys.executable, str(NOTIFY)],
    input=json.dumps({"hookEventName": "Stop", "conversationId": "c1", "terminationReason": "NO_TOOL_CALL", "fullyIdle": True}),
    env=quiet_env,
    text=True,
    capture_output=True,
    check=True,
)
assert json.loads(agy_stop.stdout) == {}
claude_stop = subprocess.run(
    [sys.executable, str(NOTIFY)],
    input=json.dumps({"stop_hook_active": False, "cwd": "/tmp/demo"}),
    env=quiet_env,
    text=True,
    capture_output=True,
    check=True,
)
assert claude_stop.stdout == ""

# Malformed config containing a retired hook reference must fail non-zero rather
# than returning exit 0 while .chezmoiremove retires legacy hooks; unrelated
# malformed configs still leave the file unchanged with a stderr warning.
bad_retired = subprocess.run(
    [sys.executable, str(RECONCILE), "claude-settings", "--spec", json.dumps(base_spec)],
    input='{"hooks": "~/.agents/hooks/key-guard.py" BROKEN',
    text=True,
    capture_output=True,
    check=False,
)
assert bad_retired.returncode != 0 and "retired hook references remain" in bad_retired.stderr, bad_retired
assert bad_retired.stdout == "", bad_retired
bad_plain = subprocess.run(
    [sys.executable, str(RECONCILE), "claude-settings", "--spec", json.dumps(base_spec)],
    input="{not valid json",
    text=True,
    capture_output=True,
    check=False,
)
assert bad_plain.returncode == 0 and bad_plain.stdout == "{not valid json" and "unchanged" in bad_plain.stderr, bad_plain

# Pi dotfiles-notify.ts spawns agent-notify.py with stdio: "ignore" (/dev/null);
# verify it returns immediately without hanging on stdin, even when notify-send fails.
pi_notify = subprocess.run(
    [sys.executable, str(NOTIFY), "--agent", "Pi", "--body", "Ready in demo"],
    stdin=subprocess.DEVNULL,
    env={"HOME": os.environ["HOME"], "PATH": "/nonexistent", "TERM": "dumb"},
    text=True,
    capture_output=True,
    timeout=1.5,
    check=True,
)
assert pi_notify.stdout == "", pi_notify
notify_ext = (ROOT / "private_dot_pi/private_agent/extensions/dotfiles-notify.ts").read_text(encoding="utf-8")
assert 'stdio: "ignore"' in notify_ext and "detached: true" not in notify_ext, notify_ext

print("ok       Agent control plane: Claude, Codex, agy, Pi reconciliation and agent-notify pass")
