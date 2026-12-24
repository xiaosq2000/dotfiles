"""Resolve additive policy lists for source-level checks and jail fixtures."""

from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib


def effective_policy(root: Path) -> dict:
    policy = tomllib.loads((root / ".chezmoidata/policy.toml").read_text())["policy"]
    for _, overlay in sorted(policy.pop("overlays", {}).items()):
        for section, fields in overlay.items():
            for field, extra in fields.items():
                base = policy[section][field]
                policy[section][field] = list(dict.fromkeys(base + extra))
    return policy
