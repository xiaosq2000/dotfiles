#!/usr/bin/env bash
# The public source must not contain private overlay files, even as ciphertext.
# Read the whole index so partial staging and hook exclusions cannot hide them.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

exec python3 - <<'PY'
import os
import subprocess
import sys
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

policy = subprocess.check_output(["git", "cat-file", "blob", ":.chezmoidata/policy.toml"])
protected = tuple(tomllib.loads(policy.decode())["policy"]["repo"]["protected_source_dirs"])
failed = False
for rel in os.fsdecode(subprocess.check_output(["git", "ls-files", "-z"])).split("\0"):
    name = Path(rel).name
    if name.lower().endswith(".age") or "encrypted_" in name or rel.startswith(protected):
        print(f"{rel}: private overlay files must not be tracked in the public repo", file=sys.stderr)
        failed = True
sys.exit(failed)
PY
