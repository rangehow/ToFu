#!/usr/bin/env python3
"""``python3 scripts/git_land.py ...`` — the command spelling in AGENTS.md.

The CLI owner is ``lib.project_mod.branch_landing``. This wrapper is kept so
the documented command works in every checkout; detached queue work imports
the tracked module directly, so an exported tree without this file can still
land branches.

Contract: docs/modules/project_integration.md, "Landing worktree branches".
"""
from __future__ import annotations

import sys
from pathlib import Path

# Direct CLI execution must find the same shared owners as imports do.
if __package__ in (None, ''):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from lib.project_mod.branch_landing import main  # noqa: E402 - after the path setup above

if __name__ == '__main__':
    raise SystemExit(main())
