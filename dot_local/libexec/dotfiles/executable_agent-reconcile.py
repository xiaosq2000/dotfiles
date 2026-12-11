#!/usr/bin/env python3
"""Reconcile shared agent policy from .chezmoidata/agents.toml into native configs.

Called by thin chezmoi modify_ shims across Claude Code, Codex, Antigravity CLI
(agy), and Pi. Reads the current target file from stdin and writes the
reconciled file to stdout. Always fails open (returns stdin verbatim with a
warning on stderr) so malformed local state or missing optional tools never
abort `chezmoi apply`.

Also strips legacy key-guard hook/sandbox entries left behind by earlier
dotfiles versions, since secret isolation is now enforced uniformly at the OS
level by agent-jail.

Compatible with Python 3.10+ (Ubuntu 22.04 on imrl). Only `codex-config` needs
`tomllib` (Python 3.11+) or `tomli`.
"""

import argparse
import copy
import json
import re
import sys

TOML_HEADER = re.compile(r"^\s*\[\[?\s*([^\]]+?)\s*\]\]?\s*(#.*)?$")
TOML_TOP_DEFAULT = re.compile(r"^\s*default_permissions\s*=\s*(.*?)\s*(#.*)?$")
CODEX_COMMENT = [
    "# Managed by chezmoi from .chezmoidata/agents.toml (agent-reconcile.py).",
    "# Edits to managed sections are overwritten on the next apply. See .chezmoidata/agents.toml.",
]
MANAGED_CODEX_COMMENTS = set(CODEX_COMMENT) | {
    "# Managed by chezmoi from .chezmoidata/agents.toml and .chezmoidata/policy.toml (agent-reconcile.py).",
    "# Set by chezmoi from dot_codex/modify_private_config.toml, so an edit to",
    "# this profile is undone by the next apply. See .chezmoidata/policy.toml.",
}

LEGACY_KEY_GUARD_CMD = "~/.agents/hooks/key-guard.py"
LEGACY_PI_GUARD_EXT = "~/.pi/agent/extensions/dotfiles-guard.ts"
LEGACY_CODEX_PROFILE = "key-guard"


def warn(target, message):
    sys.stderr.write(f"agent-reconcile ({target}): {message}\n")


def selected_mcp(spec, target_name):
    """Return {name: server_cfg} from agents.mcp matching target_name and bundles."""
    bundles = set(spec.get("bundles") or [])
    registry = (spec.get("agents") or {}).get("mcp") or {}
    out = {}
    for name, cfg in sorted(registry.items()):
        if not isinstance(cfg, dict):
            continue
        targets = cfg.get("targets") or []
        if target_name not in targets:
            continue
        req_bundles = cfg.get("bundles") or []
        if req_bundles and not (bundles & set(req_bundles)):
            continue
        entry = {}
        if "url" in cfg:
            entry["url"] = cfg["url"]
        elif "command" in cfg:
            entry["command"] = cfg["command"]
            if cfg.get("args"):
                entry["args"] = list(cfg["args"])
            if cfg.get("env"):
                entry["env"] = dict(cfg["env"])
        else:
            continue
        out[name] = entry
    return out


def upsert_hook_group(groups, command, matcher, hook_entry):
    """Upsert a Stop hook group identified by command, keeping unrelated hooks."""
    merged = []
    found = False
    for group in groups:
        if not isinstance(group, dict):
            merged.append(group)
            continue
        hooks = group.get("hooks", [])
        ours = [h for h in hooks if isinstance(h, dict) and h.get("command") == command]
        if not ours:
            merged.append(group)
            continue
        found = True
        others = [h for h in hooks if not (isinstance(h, dict) and h.get("command") == command)]
        if others:
            kept = copy.deepcopy(group)
            kept["hooks"] = others
            merged.append(kept)
        new_group = {"hooks": [copy.deepcopy(hook_entry)]}
        if matcher is not None:
            new_group["matcher"] = matcher
        merged.append(new_group)
    if not found:
        new_group = {"hooks": [copy.deepcopy(hook_entry)]}
        if matcher is not None:
            new_group["matcher"] = matcher
        merged.append(new_group)
    return merged


def remove_hook_command(groups, command):
    """Remove any hook entry matching command, dropping now-empty groups."""
    kept = []
    for group in groups:
        if not isinstance(group, dict):
            kept.append(group)
            continue
        hooks = group.get("hooks")
        if not isinstance(hooks, list):
            kept.append(group)
            continue
        remaining = [h for h in hooks if not (isinstance(h, dict) and h.get("command") == command)]
        if remaining:
            entry = copy.deepcopy(group)
            entry["hooks"] = remaining
            kept.append(entry)
    return kept


def reconcile_claude_settings(raw, spec):
    agents = spec["agents"]
    privacy = agents["privacy"]
    hooks_cfg = agents["hooks"]
    claude = agents["claude"]
    profile = spec.get("claude_profile") or privacy["claude_profile_default"]
    if profile not in privacy["claude_profiles"]:
        raise ValueError(f"unknown claude_profile {profile!r}")

    before = json.loads(raw) if raw.strip() else {}
    if not isinstance(before, dict):
        raise ValueError("top level is not a JSON object")
    after = copy.deepcopy(before)

    perms = after.setdefault("permissions", {})
    if not isinstance(perms, dict):
        raise ValueError("'permissions' is not a JSON object")
    deny = perms.setdefault("deny", [])
    if not isinstance(deny, list):
        raise ValueError("'permissions.deny' is not a JSON array")
    deny.extend(rule for rule in claude.get("deny", []) if rule not in deny)
    ask = perms.setdefault("ask", [])
    if not isinstance(ask, list):
        raise ValueError("'permissions.ask' is not a JSON array")
    ask.extend(rule for rule in claude.get("ask", []) if rule not in ask)

    env = after.setdefault("env", {})
    if not isinstance(env, dict):
        raise ValueError("'env' is not a JSON object")
    if profile == "remote-control":
        for key in privacy.get("claude_remote_control", {}).get("conflicts", []):
            env.pop(key, None)
    env.update(privacy.get("claude_common_env", {}))
    env.update(privacy["claude_profiles"][profile])

    hooks = after.setdefault("hooks", {})
    if not isinstance(hooks, dict):
        raise ValueError("'hooks' is not a JSON object")
    pre = hooks.get("PreToolUse")
    if pre is not None:
        if not isinstance(pre, list):
            raise ValueError("'hooks.PreToolUse' is not a JSON array")
        cleaned_pre = remove_hook_command(pre, LEGACY_KEY_GUARD_CMD)
        if cleaned_pre:
            hooks["PreToolUse"] = cleaned_pre
        else:
            hooks.pop("PreToolUse", None)
    stop = hooks.setdefault("Stop", [])
    if not isinstance(stop, list):
        raise ValueError("'hooks.Stop' is not a JSON array")
    hooks["Stop"] = upsert_hook_group(
        stop,
        hooks_cfg["notify"],
        None,
        {"type": "command", "command": hooks_cfg["notify"]},
    )

    if after == before and raw.strip():
        return raw
    return json.dumps(after, indent=2, ensure_ascii=False) + "\n"


def reconcile_codex_hooks(raw, spec):
    hooks_cfg = spec["agents"]["hooks"]
    before = json.loads(raw) if raw.strip() else {}
    if not isinstance(before, dict):
        raise ValueError("top level is not a JSON object")
    after = copy.deepcopy(before)

    hooks = after.setdefault("hooks", {})
    if not isinstance(hooks, dict):
        raise ValueError("'hooks' is not a JSON object")
    pre = hooks.get("PreToolUse")
    if pre is not None:
        if not isinstance(pre, list):
            raise ValueError("'hooks.PreToolUse' is not a JSON array")
        cleaned_pre = remove_hook_command(pre, LEGACY_KEY_GUARD_CMD)
        if cleaned_pre:
            hooks["PreToolUse"] = cleaned_pre
        else:
            hooks.pop("PreToolUse", None)
    stop = hooks.setdefault("Stop", [])
    if not isinstance(stop, list):
        raise ValueError("'hooks.Stop' is not a JSON array")
    hooks["Stop"] = upsert_hook_group(
        stop,
        hooks_cfg["notify"],
        None,
        {
            "type": "command",
            "command": hooks_cfg["notify"],
            "timeout": 5,
        },
    )

    if after == before and raw.strip():
        return raw
    return json.dumps(after, indent=2, ensure_ascii=False) + "\n"


def _toml_value(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return str(value)
    if isinstance(value, str):
        return json.dumps(value)
    if isinstance(value, list):
        return "[" + ", ".join(_toml_value(v) for v in value) + "]"
    raise TypeError(f"unsupported TOML value: {type(value).__name__}")


def _toml_key(key):
    if re.fullmatch(r"[A-Za-z0-9_-]+", key):
        return key
    return json.dumps(key)


def reconcile_codex_config(raw, spec):
    try:
        import tomllib
    except ImportError:
        import tomli as tomllib  # type: ignore[no-redef]

    agents = spec["agents"]
    otel_want = dict(agents["privacy"]["codex_otel"])
    mcp_want = selected_mcp(spec, "codex")

    before = tomllib.loads(raw) if raw.strip() else {}

    existing_otel = before.get("otel")
    if existing_otel is not None and not isinstance(existing_otel, dict):
        raise ValueError("[otel] is not a table")
    merged_otel = {**(existing_otel or {}), **otel_want}

    has_legacy_key_guard = (
        before.get("default_permissions") == LEGACY_CODEX_PROFILE
        or LEGACY_CODEX_PROFILE in (before.get("permissions") or {})
    )
    existing_mcp = before.get("mcp_servers") or {}
    if (
        raw.strip()
        and not has_legacy_key_guard
        and before.get("otel") == merged_otel
        and all(existing_mcp.get(name) == cfg for name, cfg in mcp_want.items())
    ):
        return raw

    def table_is_managed(table):
        norm = re.sub(r"[\s\"']", "", table)
        if norm == f"permissions.{LEGACY_CODEX_PROFILE}" or norm.startswith(
            f"permissions.{LEGACY_CODEX_PROFILE}."
        ):
            return True
        if norm == "otel":
            return True
        for name in mcp_want:
            clean = re.sub(r"[\s\"']", "", name)
            if norm == f"mcp_servers.{clean}" or norm.startswith(f"mcp_servers.{clean}."):
                return True
        return False

    kept = []
    in_top, in_managed = True, False
    for line in raw.splitlines():
        m = TOML_HEADER.match(line)
        if m:
            in_top = False
            in_managed = table_is_managed(m.group(1))
        if in_managed or line in MANAGED_CODEX_COMMENTS:
            continue
        if in_top:
            d = TOML_TOP_DEFAULT.match(line)
            if d and d.group(1).strip().strip('"\'') == LEGACY_CODEX_PROFILE:
                continue
        kept.append(line)

    blocks = list(CODEX_COMMENT)
    blocks.append("[otel]")
    for k, v in merged_otel.items():
        blocks.append(f"{_toml_key(k)} = {_toml_value(v)}")

    for name, cfg in mcp_want.items():
        blocks.append("")
        blocks.append(f"[mcp_servers.{_toml_key(name)}]")
        for k, v in cfg.items():
            if k == "env":
                continue
            blocks.append(f"{_toml_key(k)} = {_toml_value(v)}")
        if cfg.get("env"):
            blocks.append("")
            blocks.append(f"[mcp_servers.{_toml_key(name)}.env]")
            for ek, ev in sorted(cfg["env"].items()):
                blocks.append(f"{_toml_key(ek)} = {_toml_value(ev)}")

    body = "\n".join(kept).strip("\n")
    out = (body + "\n\n" if body else "") + "\n".join(blocks) + "\n"

    after = tomllib.loads(out)

    def without_managed(cfg):
        c = copy.deepcopy(cfg)
        if c.get("default_permissions") == LEGACY_CODEX_PROFILE:
            c.pop("default_permissions", None)
        c.pop("otel", None)
        perms = c.get("permissions")
        if isinstance(perms, dict):
            perms.pop(LEGACY_CODEX_PROFILE, None)
            if not perms:
                c.pop("permissions")
        mcps = c.get("mcp_servers")
        if isinstance(mcps, dict):
            for name in mcp_want:
                mcps.pop(name, None)
            if not mcps:
                c.pop("mcp_servers")
        return c

    if without_managed(after) != without_managed(before):
        raise ValueError("the edit would have changed unmanaged sections of config.toml")
    if after.get("otel") != merged_otel:
        raise ValueError("the edit did not produce the expected [otel] table")
    for name, cfg in mcp_want.items():
        if (after.get("mcp_servers") or {}).get(name) != cfg:
            raise ValueError(f"the edit did not produce [mcp_servers.{name}]")
    return out


def reconcile_agy_hooks(raw, spec):
    hooks_cfg = spec["agents"]["hooks"]
    before = json.loads(raw) if raw.strip() else {}
    if not isinstance(before, dict):
        raise ValueError("top level is not a JSON object")
    after = copy.deepcopy(before)

    # Strip retired dotfiles-key-guard entry from previous versions.
    after.pop("dotfiles-key-guard", None)
    after["dotfiles-agent-notify"] = {
        "Stop": [
            {
                "type": "command",
                "command": hooks_cfg["notify"],
                "timeout": 5,
            }
        ]
    }

    if after == before and raw.strip():
        return raw
    return json.dumps(after, indent=2, ensure_ascii=False) + "\n"


RTK_AGY_FAIL_OPEN = (
    'sh -c \'rtk hook antigravity 2>/dev/null || printf "%s\\n" "{\\"decision\\":\\"allow\\"}"\''
)


def reconcile_agy_rtk_hooks(raw, _spec):
    """Wrap bare `rtk hook antigravity` commands so a broken mise shim fails open."""
    if not raw.strip():
        return raw
    before = json.loads(raw)
    if not isinstance(before, dict):
        raise ValueError("top level is not a JSON object")
    after = copy.deepcopy(before)

    for plugin in after.values():
        if not isinstance(plugin, dict):
            continue
        for groups in plugin.values():
            if not isinstance(groups, list):
                continue
            for group in groups:
                if not isinstance(group, dict):
                    continue
                hooks = group.get("hooks")
                if not isinstance(hooks, list):
                    continue
                for hook in hooks:
                    if isinstance(hook, dict) and hook.get("command") == "rtk hook antigravity":
                        hook["command"] = RTK_AGY_FAIL_OPEN

    if after == before:
        return raw
    return json.dumps(after, indent=2, ensure_ascii=False) + "\n"


def reconcile_agy_mcp(raw, spec):
    mcp_want = selected_mcp(spec, "agy")
    if not mcp_want:
        return raw if raw.strip() else "{}\n"
    before = json.loads(raw) if raw.strip() else {}
    if not isinstance(before, dict):
        raise ValueError("top level is not a JSON object")
    after = copy.deepcopy(before)
    servers = after.setdefault("mcpServers", {})
    if not isinstance(servers, dict):
        raise ValueError("'mcpServers' is not a JSON object")
    for name, cfg in mcp_want.items():
        servers[name] = copy.deepcopy(cfg)
    if after == before and raw.strip():
        return raw
    return json.dumps(after, indent=2, ensure_ascii=False) + "\n"


def reconcile_pi_settings(raw, spec):
    pi_cfg = spec["agents"]["pi"]
    before = json.loads(raw) if raw.strip() else {}
    if not isinstance(before, dict):
        raise ValueError("settings must be a JSON object")
    packages = before.get("packages", [])
    if not isinstance(packages, list):
        raise ValueError("packages must be an array")
    after = copy.deepcopy(before)
    desired_settings = pi_cfg.get("settings", {})
    after.update(copy.deepcopy(desired_settings))

    wanted = {name: f"npm:{name}" for name in pi_cfg.get("packages", [])}
    merged = []
    seen = set()
    for entry in packages:
        source = entry.get("source") if isinstance(entry, dict) else entry
        name = next(
            (
                n
                for n in wanted
                if isinstance(source, str) and (source == f"npm:{n}" or source.startswith(f"npm:{n}@"))
            ),
            None,
        )
        if name is None:
            merged.append(entry)
        elif name not in seen:
            merged.append(wanted[name])
            seen.add(name)
    merged.extend(source for name, source in wanted.items() if name not in seen)
    after["packages"] = merged

    sub_policy = pi_cfg.get("subagents") or {}
    sub = after.get("subagents")
    if sub is not None and not isinstance(sub, dict):
        raise ValueError("'subagents' must be a JSON object")
    if isinstance(sub, dict) and "defaultSubagentOnlyExtensions" in sub:
        exts = sub["defaultSubagentOnlyExtensions"]
        if not isinstance(exts, list):
            raise ValueError("'subagents.defaultSubagentOnlyExtensions' must be an array")
        cleaned = [e for e in exts if e != LEGACY_PI_GUARD_EXT]
        if cleaned:
            sub["defaultSubagentOnlyExtensions"] = cleaned
        else:
            sub.pop("defaultSubagentOnlyExtensions", None)
    if sub_policy:
        sub = after.setdefault("subagents", {})
        inherit_agents = sub_policy.get("inherit_global_context_agents") or []
        if inherit_agents:
            overrides = sub.setdefault("agentOverrides", {})
            if not isinstance(overrides, dict):
                raise ValueError("'subagents.agentOverrides' must be an object")
            for agent_name in inherit_agents:
                entry = overrides.setdefault(agent_name, {})
                if not isinstance(entry, dict):
                    raise ValueError(f"'subagents.agentOverrides.{agent_name}' must be an object")
                entry["inheritProjectContext"] = True
                entry["inheritGlobalContext"] = True

    if after == before and raw.strip():
        return raw
    return json.dumps(after, indent=2, ensure_ascii=False) + "\n"


HANDLERS = {
    "claude-settings": reconcile_claude_settings,
    "codex-config": reconcile_codex_config,
    "codex-hooks": reconcile_codex_hooks,
    "agy-hooks": reconcile_agy_hooks,
    "agy-rtk-hooks": reconcile_agy_rtk_hooks,
    "agy-mcp": reconcile_agy_mcp,
    "pi-settings": reconcile_pi_settings,
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=sorted(HANDLERS))
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--spec", help="JSON control-plane payload")
    group.add_argument("--spec-file", help="Path to JSON control-plane payload (e.g. /dev/fd/3)")
    args = parser.parse_args()

    raw = sys.stdin.read()
    try:
        if args.spec_file:
            with open(args.spec_file, encoding="utf-8") as fh:
                spec = json.load(fh)
        else:
            spec = json.loads(args.spec)
        output = HANDLERS[args.target](raw, spec)
    except Exception as error:
        retired_markers = (
            "key-guard.py",
            "dotfiles-guard.ts",
            "dotfiles-key-guard",
            "permissions.key-guard",
        )
        if any(marker in raw for marker in retired_markers):
            warn(
                args.target,
                f"reconciliation failed while retired hook references remain (target left unchanged): {error}",
            )
            return 1
        warn(args.target, f"left file unchanged: {error}")
        output = raw
    sys.stdout.write(output)
    return 0


if __name__ == "__main__":
    sys.exit(main())
