#!/usr/bin/env python3
"""Delegate resource-policy validation and rendering to ``tofu-xtask resource-policy``."""
from __future__ import annotations

import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.generated_rust import run_xtask_cli, run_xtask_stdout  # noqa: E402


def generate(document: dict | None = None) -> str:
    if document is None:
        return run_xtask_stdout("resource-policy", args=("--emit-stdout",), root=ROOT, error_cls=SystemExit)
    return run_xtask_stdout(
        "resource-policy",
        args=("--document-stdin", "--emit-stdout"),
        root=ROOT,
        stdin=json.dumps(document, ensure_ascii=False),
        error_cls=SystemExit,
    )


def main() -> int:
    return run_xtask_cli("resource-policy", root=ROOT, description=__doc__)


if __name__ == "__main__":
    raise SystemExit(main())
