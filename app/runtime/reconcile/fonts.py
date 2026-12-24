"""Metadata-only font checks shared by Fetch and the Reconcile fast path."""

import os
import stat
from pathlib import Path


def font_sizes(directory: Path) -> dict[str, int]:
    """Only regular, nonempty files in the flat family directory count."""
    if directory.is_symlink():
        return {}
    sizes = {}
    try:
        with os.scandir(directory) as files:
            for file in files:
                info = file.stat(follow_symlinks=False)
                if stat.S_ISREG(info.st_mode) and info.st_size:
                    sizes[file.name] = info.st_size
    except (FileNotFoundError, NotADirectoryError):
        return {}
    return sizes


def fonts_intact(directory: Path, expected: object) -> bool:
    # Compare basenames, never open paths supplied by the lock. Ignore extra files.
    if not isinstance(expected, dict) or not expected:
        return False
    actual = font_sizes(directory)
    return all(type(size) is int and actual.get(name) == size for name, size in expected.items())
