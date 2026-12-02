#!/usr/bin/env python3
"""Delegate API v4 validation and rendering to ``tofu-xtask api-v4``."""
from __future__ import annotations

import json
import os
from pathlib import Path
import sys
from typing import Any

ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), '..'))
if ROOT not in sys.path:
    sys.path.insert(0, ROOT)

from scripts.generated_rust import run_xtask_cli, run_xtask_stdout  # noqa: E402

SOURCE = os.path.join(ROOT, 'contracts', 'api_v4.yaml')


def _load_contract() -> dict[str, Any]:
    return json.loads(
        run_xtask_stdout('api-v4', args=('--source', SOURCE, '--print-contract'), root=Path(ROOT))
    )


def main(argv: list[str] | None = None) -> int:
    return run_xtask_cli('api-v4', argv, root=Path(ROOT), description=__doc__)


if __name__ == '__main__':
    raise SystemExit(main())
