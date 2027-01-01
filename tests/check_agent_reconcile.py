#!/usr/bin/env python3
"""Offline tests for the unified 4-agent control plane and agent-notify hook."""

import copy
import json
import os
import subprocess
import sys
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parents[1]
RECONCILE = ROOT / ".chezmoitemplates/agent-reconcile.py"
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


base_spec: dict = {
    "agents": AGENTS,
    "bundles": ["core", "dev", "desktop"],
    "claude_profile": "strict",
}

# Namespace order is lexical except for local. Only additive lists retain base entries.
overlay_spec = {"agents": {**AGENTS, "overlays": {
    "local": {
        "privacy": {"claude_profile_default": "remote-control"},
        "claude": {"deny": ["Read(local)"], "ask": []},
        "pi": {
            "packages": ["shared", "local"], "skills": ["extra"],
            "enabledModels": ["local"], "defaultTools": ["+read"], "selfUpdateCommand": [],
            "subagents": {
                "modelScope": {"allow": ["local"]},
                "agentOverrides": {"scout": {"model": "local"}},
                "agentOverridesByProvider": {"openai-codex": {"reviewer": {"model": "local"}}},
            },
        },
        "mcp": {"shared": {"command": "local-tool"}},
    },
    "personal": {
        "privacy": {"claude_profile_default": "strict"},
        "claude": {"deny": ["Read(personal)"], "ask": ["Read(extra)"]},
        "pi": {"packages": ["shared"], "skills": ["extra"], "enabledModels": ["personal"]},
        "mcp": {"shared": {"targets": ["pi"], "command": "shared-tool"}},
    },
    "a": {"claude": {"deny": ["Read(first)", "Read(personal)"]}},
}}}
claude = json.loads(run_reconcile("claude-settings", "", overlay_spec).stdout)
assert claude["env"]["DISABLE_AUTOUPDATER"] == "1"
assert claude["permissions"]["deny"] == [*AGENTS["claude"]["deny"], "Read(first)", "Read(personal)", "Read(local)"]
assert claude["permissions"]["ask"] == [*AGENTS["claude"]["ask"], "Read(extra)"]
strict = json.loads(run_reconcile("claude-settings", "", {**overlay_spec, "claude_profile": "strict"}).stdout)
assert strict["env"]["DISABLE_TELEMETRY"] == "1"
pi = json.loads(run_reconcile("pi-settings", json.dumps({"defaultTools": AGENTS["pi"]["defaultTools"]}), overlay_spec).stdout)
assert json.loads(run_reconcile("pi-settings", '{"defaultTools":[]}', overlay_spec).stdout)["defaultTools"] == []
toolkit_repo = "git:github.com/awoaCrim/pi-openai-toolkit"
toolkit_pin = AGENTS["pi"]["gitPackages"]["pi-openai-toolkit"]
toolkit_source = f"{toolkit_repo}@{toolkit_pin['commit']}" if "commit" in toolkit_pin else "npm:pi-openai-toolkit"
pi_wanted = [toolkit_source if name == "pi-openai-toolkit" else f"npm:{name}" for name in AGENTS["pi"]["packages"]]
assert pi["packages"] == [*pi_wanted, "npm:shared", "npm:local"]
assert pi["skills"] == [*AGENTS["pi"]["skills"], "extra"]
assert pi["enabledModels"] == ["local"] and pi["defaultTools"] == ["+read"] and pi["selfUpdateCommand"] == []
assert pi["subagents"]["modelScope"] == {"allow": ["local"]}
assert pi["subagents"]["agentOverrides"]["scout"] == {"model": "local"}
assert pi["subagents"]["agentOverridesByProvider"]["openai-codex"]["reviewer"] == {"model": "local"}
assert "worker" not in pi["subagents"]["agentOverrides"]
assert json.loads(run_reconcile("pi-mcp", "", overlay_spec).stdout)["mcpServers"]["shared"]["command"] == "local-tool"

assert run_reconcile("pi-settings", "", {"agents": {**AGENTS, "overlays": None}}).stdout == run_reconcile(
    "pi-settings", "", base_spec
).stdout
invalid = run_reconcile("pi-settings", "{}", {"agents": {**AGENTS, "overlays": {"local": []}}})
assert invalid.stdout == "{}" and "agents.overlays.local" in invalid.stderr

# 1. Claude settings: strict vs remote-control privacy, gh deny/ask, Stop notification and custom hooks.
claude_in = json.dumps({
    "theme": "dark",
    "env": {"CUSTOM_VAR": "keep", "DO_NOT_TRACK": "1"},
    "permissions": {"deny": ["Read(~/.custom)"]},
    "hooks": {
        "PreToolUse": [
            {"matcher": "Bash", "hooks": [{"type": "command", "command": "other-hook"}]},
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
claude_pre_cmds = [
    h["command"]
    for g in strict_out["hooks"].get("PreToolUse", [])
    for h in g["hooks"]
]
assert claude_pre_cmds == ["other-hook"], strict_out["hooks"]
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

# 2. Codex config: [otel] privacy, MCP injection, idempotency and local permissions.
codex_in = (
    'default_permissions = "local"\n'
    'model = "gpt-6.1"\n\n'
    '[otel]\n'
    'exporter = "otlp"\n'
    'custom_flag = true\n\n'
    '[permissions.local]\n'
    'description = "custom"\n'
    'extends = ":workspace"\n\n'
    '[permissions.local.filesystem]\n'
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
assert codex_parsed["default_permissions"] == "local"
assert codex_parsed["permissions"] == tomllib.loads(codex_in)["permissions"]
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

# 3. Codex hooks: preserves Herdr SessionStart and unrelated PreToolUse, adds Stop notify
codex_hooks_in = json.dumps({
    "hooks": {
        "PreToolUse": [
            {"matcher": "Bash", "hooks": [{"type": "command", "command": "custom-codex-hook"}]},
        ],
        "SessionStart": [{"hooks": [{"type": "command", "command": "bash herdr.sh"}]}],
    }
})
ch_res = run_reconcile("codex-hooks", codex_hooks_in, base_spec)
ch_out = json.loads(ch_res.stdout)
assert len(ch_out["hooks"]["PreToolUse"]) == 1
assert ch_out["hooks"]["PreToolUse"][0]["hooks"][0]["command"] == "custom-codex-hook"
assert len(ch_out["hooks"]["SessionStart"]) == 1
assert len(ch_out["hooks"]["Stop"]) == 1
assert run_reconcile("codex-hooks", ch_res.stdout, base_spec).stdout == ch_res.stdout

# 4. Antigravity CLI hooks & MCP: preserves Herdr hook, sets Stop notify
agy_hooks_in = json.dumps({
    "herdr": {"PreInvocation": [{"type": "command", "command": "bash herdr.sh", "timeout": 10}]},
})
ah_res = run_reconcile("agy-hooks", agy_hooks_in, base_spec)
ah_out = json.loads(ah_res.stdout)
assert "herdr" in ah_out
assert ah_out["dotfiles-agent-notify"]["Stop"][0]["command"] == AGENTS["hooks"]["notify"]
assert run_reconcile("agy-hooks", ah_res.stdout, base_spec).stdout == ah_res.stdout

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
#    deduplicates pinned specs, merges declarative runtime settings,
#    and preserves local model choices.
pi_first_name = AGENTS["pi"]["packages"][0]
pi_second_name = AGENTS["pi"]["packages"][1]
pi_local_pkg = {"source": "npm:local-only", "extensions": []}
pi_filtered_pkg = {"source": f"npm:{pi_second_name}@0.1.0", "skills": ["-disabled-skill"]}
pi_in = json.dumps({
    "deviceId": "dev-1",
    "theme": "local-theme",
    "defaultProvider": "example",
    "defaultModel": "model-a",
    "defaultThinkingLevel": "medium",
    "npmCommand": ["pnpm"],
    "defaultTools": ["+grep"],
    "skills": ["~/.custom-skills"],
    "notices": {"cacheWarming": True},
    "compaction": {
        "keepRecentTokens": 25000,
        "modelOverrides": {"custom/model": {"reserveTokens": 32000}},
    },
    "packages": [
        pi_local_pkg,
        f"npm:{pi_first_name}@old",
        {"source": f"npm:{pi_first_name}@dup", "extensions": []},
        f"npm:{pi_first_name}-extra",
        pi_filtered_pkg,
    ],
    "subagents": {
        "defaultSubagentOnlyExtensions": ["~/.pi/agent/extensions/custom.ts"],
        "agentOverrides": {
            "worker": {"inheritProjectContext": True, "inheritGlobalContext": False},
            "oracle": {"model": "example/model-b", "thinking": "high"},
            "reviewer": {"tools": ["read", "grep"]},
            "custom-role": {"model": "example/model-c"},
        },
    },
})
pi_res = run_reconcile("pi-settings", pi_in, base_spec)
pi_out = json.loads(pi_res.stdout)
assert pi_out["$schema"] == "https://pi.dev/schemas/settings.schema.json"
assert pi_out["defaultProvider"] == "example"
assert pi_out["defaultModel"] == "model-a"
assert pi_out["defaultThinkingLevel"] == "medium"
assert pi_out["theme"] == "local-theme"
assert pi_out["npmCommand"] == ["pnpm"]
assert pi_out["packages"] == [
    pi_local_pkg,
    pi_wanted[0],
    f"npm:{pi_first_name}-extra",
    {"source": pi_wanted[1], "skills": ["-disabled-skill"]},
    *pi_wanted[2:],
], pi_out["packages"]
assert pi_out["defaultTools"] == ["+grep", *AGENTS["pi"]["defaultTools"]], pi_out["defaultTools"]
assert pi_out["skills"] == ["~/.custom-skills", *AGENTS["pi"]["skills"]], pi_out["skills"]
assert pi_out["selfUpdateCommand"] == AGENTS["pi"]["selfUpdateCommand"]
assert "enabledModels" not in pi_out and "modelThinkingLevels" not in pi_out
assert pi_out["notices"]["cacheWarming"] is True
assert pi_out["notices"]["cacheMisses"] is True
assert pi_out["compaction"]["keepRecentTokens"] == 25000
assert pi_out["compaction"]["modelOverrides"]["custom/model"] == {"reserveTokens": 32000}
assert pi_out["subagents"]["defaultInheritGlobalContext"] is True
assert pi_out["subagents"]["defaultSubagentOnlyExtensions"] == ["~/.pi/agent/extensions/custom.ts"]
assert "modelScope" not in pi_out["subagents"]
assert pi_out["subagents"]["agentOverrides"] == json.loads(pi_in)["subagents"]["agentOverrides"]
assert "agentOverridesByProvider" not in pi_out["subagents"]
assert run_reconcile("pi-settings", pi_res.stdout, base_spec).stdout == pi_res.stdout
compact_pi = json.dumps(pi_out, separators=(",", ":"))
assert run_reconcile("pi-settings", compact_pi, base_spec).stdout == compact_pi

# A Git pin replaces npm in place, keeps resource filters, and can return to npm.
pin_spec = copy.deepcopy(base_spec)
pin = pin_spec["agents"]["pi"]["gitPackages"]["pi-openai-toolkit"]
pin["commit"] = "a" * 40
unrelated = f"{toolkit_repo}-extra@v1"
mixed = json.dumps({"packages": [
    {"source": "npm:pi-openai-toolkit", "extensions": []},
    f"{toolkit_repo}@old", unrelated, "npm:pi-openai-toolkit@1.0.0",
]})
pinned = run_reconcile("pi-settings", mixed, pin_spec).stdout
assert json.loads(pinned)["packages"] == [
    {"source": f"{toolkit_repo}@{'a' * 40}", "extensions": []}, unrelated, *pi_wanted[1:],
]
assert run_reconcile("pi-settings", pinned, pin_spec).stdout == pinned
pin["commit"] = "main"
invalid_pin = run_reconcile("pi-settings", pinned, pin_spec)
assert invalid_pin.stdout == pinned and "unchanged" in invalid_pin.stderr
del pin["commit"]
assert json.loads(run_reconcile("pi-settings", pinned, pin_spec).stdout)["packages"] == [
    {"source": "npm:pi-openai-toolkit", "extensions": []}, unrelated, *pi_wanted[1:],
]

# Explicit empty defaultTools opt-out and per-agent modelScope.agents are preserved.
pi_optout_in = json.dumps({
    "defaultTools": [],
    "subagents": {
        "modelScope": {
            "enforce": True,
            "agents": {"reviewer": {"allow": ["example/model-c"]}},
        }
    },
})
pi_optout_out = json.loads(run_reconcile("pi-settings", pi_optout_in, base_spec).stdout)
assert pi_optout_out["defaultTools"] == [], pi_optout_out["defaultTools"]
assert pi_optout_out["subagents"]["modelScope"]["agents"] == {"reviewer": {"allow": ["example/model-c"]}}
assert "allow" not in pi_optout_out["subagents"]["modelScope"]

# Empty input seeds shared declarative settings without forcing interactive model prefs.
pi_empty_out = json.loads(run_reconcile("pi-settings", "", base_spec).stdout)
for interactive_key in ("defaultProvider", "defaultModel", "defaultThinkingLevel"):
    assert interactive_key not in pi_empty_out, interactive_key
assert pi_empty_out["packages"] == pi_wanted
assert pi_empty_out["defaultTools"] == AGENTS["pi"]["defaultTools"]
assert pi_empty_out["skills"] == AGENTS["pi"]["skills"]
assert pi_empty_out["subagents"]["defaultInheritGlobalContext"] is True
assert pi_empty_out["subagents"] == {"defaultInheritGlobalContext": True}

# Invalid Pi settings fail open with a warning.
for bad_pi in ("invalid JSON\n", "[]\n", '{"packages":null}\n'):
    bad_pi_res = run_reconcile("pi-settings", bad_pi, base_spec)
    assert bad_pi_res.stdout == bad_pi and "unchanged" in bad_pi_res.stderr, bad_pi_res

# Pi MCP reconciliation: empty default includes schema, preserves local servers,
# and propagates Pi-specific exposure/description fields.
pi_mcp_empty = json.loads(run_reconcile("pi-mcp", "", base_spec).stdout)
assert pi_mcp_empty == {
    "$schema": "https://pi.dev/schemas/mcp.schema.json",
    "mcpServers": {},
}, pi_mcp_empty
pi_mcp_spec = copy.deepcopy(base_spec)
pi_mcp_spec["agents"]["mcp"] = {
    "docs": {
        "targets": ["pi"],
        "bundles": ["desktop"],
        "url": "https://example.com/mcp",
        "exposure": "codemode",
        "description": "Search project docs",
    },
    "skipped": {
        "targets": ["pi"],
        "bundles": ["nonexistent"],
        "command": "skip-bin",
    },
}
pi_mcp_in = json.dumps({
    "mcpServers": {
        "local-srv": {"command": "local-mcp"},
        "docs": {
            "url": "https://example.com/mcp",
            "enabled": False,
            "headers": {"X-Local": "keep-on-same-endpoint"},
        },
        "moved": {
            "url": "https://old.example.com/mcp",
            "headers": {"Authorization": "Bearer stale"},
        },
    }
})
pi_mcp_spec["agents"]["mcp"]["moved"] = {
    "targets": ["pi"],
    "bundles": ["desktop"],
    "url": "https://new.example.com/mcp",
}
pm_res = run_reconcile("pi-mcp", pi_mcp_in, pi_mcp_spec)
pm_out = json.loads(pm_res.stdout)
assert pm_out["$schema"] == "https://pi.dev/schemas/mcp.schema.json"
assert pm_out["mcpServers"]["local-srv"] == {"command": "local-mcp"}
assert pm_out["mcpServers"]["docs"] == {
    "url": "https://example.com/mcp",
    "enabled": False,
    "headers": {"X-Local": "keep-on-same-endpoint"},
    "exposure": "codemode",
    "description": "Search project docs",
}
# Endpoint change drops stale credentials/headers rather than carrying them over.
assert pm_out["mcpServers"]["moved"] == {"url": "https://new.example.com/mcp"}
assert "skipped" not in pm_out["mcpServers"]
assert run_reconcile("pi-mcp", pm_res.stdout, pi_mcp_spec).stdout == pm_res.stdout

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
