"""Resolve the binary used for app integration tests."""

import os
import shutil
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def find_app():
    override = os.environ.get("DOTFILES_APP_BIN")
    if override:
        path = Path(override)
        assert path.is_file() and os.access(path, os.X_OK), (
            f"DOTFILES_APP_BIN not executable: {path}"
        )
        return str(path)
    for candidate in (
        ROOT / "app/target/release/dotfiles",
        ROOT / "app/target/debug/dotfiles",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    found = shutil.which("dotfiles")
    assert found, (
        "Rust `dotfiles` binary not found (run `cargo build --manifest-path app/Cargo.toml` or install via mise)"
    )
    return found
