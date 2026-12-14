#!/usr/bin/env python3
"""dotfiles upgrade — thin executable shim delegating to the `upgrade` package."""

from __future__ import annotations

import contextlib
from pathlib import Path
import sys

_HERE = Path(__file__).resolve().parent
if str(_HERE) not in sys.path:
    sys.path.insert(0, str(_HERE))

from upgrade.cli import main  # noqa: E402

if __name__ == "__main__":
    with contextlib.suppress(KeyboardInterrupt):
        sys.exit(main())
    sys.exit(130)
