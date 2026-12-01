#!/usr/bin/env python3
"""Delegate TofuSQL catalog validation and rendering to ``tofu-xtask tofusql-catalog``."""
from __future__ import annotations

import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts.generated_rust import run_xtask_cli, run_xtask_stdout  # noqa: E402

SOURCE = ROOT / "contracts" / "tofusql_catalog_v1.json"
IR_SOURCE = ROOT / "contracts" / "tofudb_ir_v1.json"
OUTPUT = ROOT / "packages" / "tofu-db" / "src" / "generated_tofusql_catalog.rs"


def _load() -> dict:
    return json.loads(SOURCE.read_text(encoding="utf-8"))


def _render(document: dict) -> str:
    return run_xtask_stdout(
        "tofusql-catalog",
        args=("--document-stdin", "--emit-stdout"),
        root=ROOT,
        stdin=json.dumps(document, ensure_ascii=False),
    )


def main() -> int:
    return run_xtask_cli("tofusql-catalog", root=ROOT, description=__doc__)


if __name__ == "__main__":
    raise SystemExit(main())
