#!/usr/bin/env python3
"""Delegate task-event delivery contract rendering to ``tofu-xtask task-event-delivery``."""
from __future__ import annotations

from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.generated_rust import run_xtask_cli, run_xtask_json  # noqa: E402


def generated_outputs(root: Path = ROOT) -> dict[Path, str]:
    payload = run_xtask_json("task-event-delivery", root=root)
    return {root / relative: text for relative, text in payload.items()}


def main() -> int:
    return run_xtask_cli("task-event-delivery", root=ROOT, description=__doc__)


if __name__ == "__main__":
    raise SystemExit(main())
