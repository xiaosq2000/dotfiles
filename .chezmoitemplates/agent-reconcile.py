# Invalid JSON field shapes are input validation failures, not caller type errors.
# ruff: noqa: TRY004
"""Reconcile shared agent policy from .chezmoidata/agents.toml into native configs.

Called by thin chezmoi modify_ shims across Claude Code, Codex, Antigravity CLI
(agy), and Pi. Reads the current target file from stdin and writes the
reconciled file to stdout. Always fails open (returns stdin verbatim with a
warning on stderr) so malformed local state or missing optional tools never
abort `chezmoi apply`.

Compatible with Python 3.10+ (e.g. Ubuntu 22.04). Only `codex-config` needs
`tomllib` (Python 3.11+) or `tomli`.
"""

import argparse
import copy
import json
import re
import sys

TOML_HEADER = re.compile(r"^\s*\[\[?\s*([^\]]+?)\s*\]\]?\s*(#.*)?$")
CODEX_COMMENT = [
    "# Managed by chezmoi from .chezmoidata/agents.toml (agent-reconcile.py).",
    "# Edits to managed sections are overwritten on the next apply. See .chezmoidata/agents.toml.",
]
PI_SETTINGS_SCHEMA = "https://pi.dev/schemas/settings.schema.json"
PI_MCP_SCHEMA = "https://pi.dev/schemas/mcp.schema.json"
PI_MCP_EXTRA_KEYS = ("exposure", "toolExposure", "description", "timeout", "protocol")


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
        if target_name == "pi":
            for extra_key in PI_MCP_EXTRA_KEYS:
                if extra_key in cfg:
                    entry[extra_key] = copy.deepcopy(cfg[extra_key])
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

    existing_mcp = before.get("mcp_servers") or {}
    if (
        raw.strip()
        and before.get("otel") == merged_otel
        and all(existing_mcp.get(name) == cfg for name, cfg in mcp_want.items())
    ):
        return raw

    def table_is_managed(table):
        norm = re.sub(r"[\s\"']", "", table)
        if norm == "otel":
            return True
        for name in mcp_want:
            clean = re.sub(r"[\s\"']", "", name)
            if norm == f"mcp_servers.{clean}" or norm.startswith(f"mcp_servers.{clean}."):
                return True
        return False

    kept = []
    in_managed = False
    for line in raw.splitlines():
        m = TOML_HEADER.match(line)
        if m:
            in_managed = table_is_managed(m.group(1))
        if in_managed or line in CODEX_COMMENT:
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
        c.pop("otel", None)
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


def _ensure_list_entries(target, field_name, entries):
    """Ensure every string in entries appears in target[field_name] without dropping local items."""
    if not entries:
        return
    existing = target.get(field_name)
    if existing is None:
        merged = []
    elif isinstance(existing, list):
        merged = list(existing)
    else:
        raise ValueError(f"'{field_name}' must be an array")
    for item in entries:
        if item not in merged:
            merged.append(item)
    target[field_name] = merged


def _deep_merge_dict(target, patch, path=""):
    """Recursively merge dict keys from patch into target, preserving unrelated local keys."""
    for key, value in patch.items():
        key_path = f"{path}.{key}" if path else key
        existing = target.get(key)
        if key_path in ("agents.claude.deny", "agents.claude.ask", "agents.pi.packages", "agents.pi.skills"):
            if not isinstance(value, list):
                raise ValueError(f"'{key_path}' must be an array")
            _ensure_list_entries(target, key, value)
        elif isinstance(value, dict) and key_path != "agents.pi.subagents.modelScope":
            if existing is None:
                target[key] = copy.deepcopy(value)
            elif isinstance(existing, dict):
                if key_path == "agents.pi.subagents.agentOverrides" or path == "agents.pi.subagents.agentOverridesByProvider":
                    _merge_role_overrides(existing, value, key_path)
                else:
                    _deep_merge_dict(existing, value, key_path)
            else:
                raise ValueError(f"'{key_path}' must be a JSON object")
        else:
            target[key] = copy.deepcopy(value)


def merge_agent_overlays(spec):
    agents = spec["agents"]
    overlays = agents.pop("overlays", None) or {}
    for name in sorted(overlays, key=lambda k: (k == "local", k)):
        overlay = overlays[name]
        if not isinstance(overlay, dict):
            raise ValueError(f"'agents.overlays.{name}' must be a JSON object")
        if "defaultTools" in overlay.get("pi", {}):
            spec["replace_default_tools"] = True
        _deep_merge_dict(agents, overlay, "agents")


def _merge_role_overrides(target, managed_roles, path):
    """Merge managed subagent role entries while dropping stale thinking when omitted."""
    for role, role_cfg in managed_roles.items():
        role_path = f"{path}.{role}"
        cur = target.get(role)
        if cur is None:
            merged = copy.deepcopy(role_cfg)
        elif isinstance(cur, dict):
            merged = copy.deepcopy(cur)
            if "thinking" not in role_cfg:
                merged.pop("thinking", None)
            _deep_merge_dict(merged, role_cfg, role_path)
        else:
            raise ValueError(f"'{role_path}' must be a JSON object")
        target[role] = merged


def reconcile_pi_settings(raw, spec):
    pi_cfg = spec["agents"]["pi"]
    before = json.loads(raw) if raw.strip() else {}
    if not isinstance(before, dict):
        raise ValueError("settings must be a JSON object")
    packages = before.get("packages", [])
    if not isinstance(packages, list):
        raise ValueError("packages must be an array")
    after: dict = copy.deepcopy(before)

    if "$schema" not in after:
        after = {"$schema": PI_SETTINGS_SCHEMA, **after}

    wanted = {name: f"npm:{name}" for name in pi_cfg.get("packages", [])}
    # Pi treats npm and Git as distinct installs. Keep the repository alias
    # even after a temporary pin is lifted so we never load both copies.
    git_names = {}
    for name, pin in pi_cfg.get("gitPackages", {}).items():
        repo = pin["repo"]
        if name not in wanted or not re.fullmatch(r"github\.com/[\w.-]+/[\w.-]+", repo):
            raise ValueError(f"invalid Git package: {name}")
        git_names[f"git:{repo}"] = name
        if "commit" in pin:
            if not re.fullmatch(r"[0-9a-f]{40}", pin["commit"]):
                raise ValueError(f"expected full Git commit for {name}")
            wanted[name] = f"git:{repo}@{pin['commit']}"

    merged = []
    seen = set()
    for entry in packages:
        source = entry.get("source") if isinstance(entry, dict) else entry
        name = None
        if isinstance(source, str):
            name = git_names.get(source.partition("@")[0])
            if name is None:
                name = next((n for n in wanted if source == f"npm:{n}" or source.startswith(f"npm:{n}@")), None)
        if name is None:
            merged.append(entry)
        elif name not in seen:
            if isinstance(entry, dict):
                normalized = copy.deepcopy(entry)
                normalized["source"] = wanted[name]
                merged.append(normalized)
            else:
                merged.append(wanted[name])
            seen.add(name)
    merged.extend(source for name, source in wanted.items() if name not in seen)
    after["packages"] = merged

    # Preserve explicit empty defaultTools opt-out ([] disables built-in tools;
    # adding "+codemode" would silently re-enable bash/edit/write).
    if after.get("defaultTools") != []:
        if spec.get("replace_default_tools"):
            after["defaultTools"] = list(pi_cfg["defaultTools"])
        else:
            _ensure_list_entries(after, "defaultTools", pi_cfg.get("defaultTools"))
    _ensure_list_entries(after, "skills", pi_cfg.get("skills") or [])
    for replace_key in ("selfUpdateCommand", "enabledModels"):
        if replace_key in pi_cfg:
            after[replace_key] = list(pi_cfg[replace_key])
    for merge_key in ("modelThinkingLevels", "notices", "compaction"):
        if pi_cfg.get(merge_key):
            _deep_merge_dict(after, {merge_key: pi_cfg[merge_key]})

    sub_policy = pi_cfg.get("subagents") or {}
    sub = after.get("subagents")
    if sub is not None and not isinstance(sub, dict):
        raise ValueError("'subagents' must be a JSON object")
    if "defaultInheritGlobalContext" in sub_policy:
        sub = after.setdefault("subagents", {})
        sub["defaultInheritGlobalContext"] = bool(sub_policy["defaultInheritGlobalContext"])

    if "modelScope" in sub_policy:
        sub = after.setdefault("subagents", {})
        existing_scope = sub.get("modelScope")
        if existing_scope is not None and not isinstance(existing_scope, dict):
            raise ValueError("'subagents.modelScope' must be a JSON object")
        merged_scope = copy.deepcopy(sub_policy["modelScope"])
        if isinstance(existing_scope, dict) and "agents" in existing_scope and "agents" not in merged_scope:
            merged_scope["agents"] = copy.deepcopy(existing_scope["agents"])
        sub["modelScope"] = merged_scope

    managed_overrides = sub_policy.get("agentOverrides") or {}
    if managed_overrides:
        sub = after.setdefault("subagents", {})
        overrides = sub.setdefault("agentOverrides", {})
        if not isinstance(overrides, dict):
            raise ValueError("'subagents.agentOverrides' must be a JSON object")
        _merge_role_overrides(overrides, managed_overrides, "subagents.agentOverrides")

    managed_by_provider = sub_policy.get("agentOverridesByProvider") or {}
    if managed_by_provider:
        sub = after.setdefault("subagents", {})
        by_prov = sub.setdefault("agentOverridesByProvider", {})
        if not isinstance(by_prov, dict):
            raise ValueError("'subagents.agentOverridesByProvider' must be a JSON object")
        for provider, roles in managed_by_provider.items():
            prov_map = by_prov.setdefault(provider, {})
            if not isinstance(prov_map, dict):
                raise ValueError(f"'subagents.agentOverridesByProvider.{provider}' must be a JSON object")
            _merge_role_overrides(prov_map, roles, f"subagents.agentOverridesByProvider.{provider}")

    if after == before and raw.strip():
        return raw
    return json.dumps(after, indent=2, ensure_ascii=False) + "\n"


def _same_mcp_endpoint(existing, managed):
    if not isinstance(existing, dict) or not isinstance(managed, dict):
        return False
    if "url" in managed or "url" in existing:
        return existing.get("url") == managed.get("url")
    return existing.get("command") == managed.get("command") and existing.get("args") == managed.get("args")


def reconcile_pi_mcp(raw, spec):
    mcp_want = selected_mcp(spec, "pi")
    if not mcp_want:
        if raw.strip():
            return raw
        return json.dumps({"$schema": PI_MCP_SCHEMA, "mcpServers": {}}, indent=2, ensure_ascii=False) + "\n"
    before = json.loads(raw) if raw.strip() else {}
    if not isinstance(before, dict):
        raise ValueError("top level is not a JSON object")
    after = copy.deepcopy(before)
    if "$schema" not in after:
        after = {"$schema": PI_MCP_SCHEMA, **after}
    servers = after.setdefault("mcpServers", {})
    if not isinstance(servers, dict):
        raise ValueError("'mcpServers' is not a JSON object")
    for name, cfg in mcp_want.items():
        existing = servers.get(name)
        if _same_mcp_endpoint(existing, cfg):
            merged = copy.deepcopy(existing)
            _deep_merge_dict(merged, cfg, f"mcpServers.{name}")
            servers[name] = merged
        else:
            servers[name] = copy.deepcopy(cfg)
    if after == before and raw.strip():
        return raw
    return json.dumps(after, indent=2, ensure_ascii=False) + "\n"


HANDLERS = {
    "claude-settings": reconcile_claude_settings,
    "codex-config": reconcile_codex_config,
    "codex-hooks": reconcile_codex_hooks,
    "agy-hooks": reconcile_agy_hooks,
    "agy-mcp": reconcile_agy_mcp,
    "pi-settings": reconcile_pi_settings,
    "pi-mcp": reconcile_pi_mcp,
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
        merge_agent_overlays(spec)
        output = HANDLERS[args.target](raw, spec)
    except Exception as error:  # noqa: BLE001 - preserve input on any modifier failure
        warn(args.target, f"left file unchanged: {error}")
        output = raw
    sys.stdout.write(output)
    return 0


if __name__ == "__main__":
    sys.exit(main())
