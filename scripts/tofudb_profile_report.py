"""Read content-free TofuDB request profiles; reconcile before attributing costs.

Accepts a system.metrics payload or conversation_concurrency JSON. Never adds
nested inclusive timers or interprets elapsed time as CPU/device time. The
profile contract and operating instructions live in STORAGE_PERFORMANCE_CHARTER.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

WAIT_STAGES = frozenset({
    "fifo_wait", "mutex_wait", "parallel_snapshot_wait", "wal_barrier_wait", "rotation_park",
    "entity_page_cache_read_wait", "entity_page_cache_write_wait", "block_pending_wait",
    "block_cache_wait", "block_history_source_wait", "rotation_prepare_wait", "rotation_install_wait",
})


def _call(op: str, payload: dict):
    root = str(Path(__file__).resolve().parents[1])
    if root not in sys.path:
        sys.path.insert(0, root)
    from tofu_db import _ops_rust_bridge
    return _ops_rust_bridge.call(f"scripts.tofudb_profile_report.{op}", payload)


def analyze(document: dict) -> dict: return _call("analyze", {"document": document})
def _integer(value): return _call("integer", {"value": value})
def _delta(left, right): return _call("delta", {"left": left, "right": right})
def _indexed(rows, key): return _call("indexed", {"rows": rows, "key": key})
def _profile_interval(before, after): return _call("profile_interval", {"before": before, "after": after})
def analyze_window(document: dict) -> dict: return _call("analyze_window", {"document": document})
def analyze_pipeline_window(document: dict) -> dict: return _call("analyze_pipeline_window", {"document": document})


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    parser.add_argument("--json", action="store_true")
    windows = parser.add_mutually_exclusive_group()
    windows.add_argument("--window", action="store_true", help="validate and subtract a matched caller window")
    windows.add_argument("--pipeline-window", action="store_true", help="require quiescent same-incarnation event-work snapshots")
    args = parser.parse_args()
    if args.report.stat().st_size > 64 * 1024 * 1024:
        parser.error("profile input exceeds 64 MiB")
    try:
        reader = analyze_pipeline_window if args.pipeline_window else analyze_window if args.window else analyze
        result = reader(json.loads(args.report.read_text()))
    except (ValueError, KeyError, TypeError) as error:
        parser.error(str(error))
    print(json.dumps(result, indent=2) if args.json else _call("format_report", {"result": result}))


if __name__ == "__main__":
    main()
