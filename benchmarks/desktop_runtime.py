"""Offline desktop node runtime measurement driven against Rust ``tofu-node``.

Run ``python benchmarks/desktop_runtime.py --runs 20``. Measures cold invocation
latency of the compiled Rust ``tofu-node`` binary (``--host-key``) and reports
the active bridge v3 contract window limits. Does not contact any server or
start any tool execution.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import statistics
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from lib.desktop_wire import limit, protocol_version  # noqa: E402
from lib.desktop_wire.node_protocol import RustNodeBinaryError, node_command  # noqa: E402


def sample(runs: int, cmd: list[str]) -> dict:
    durations: list[float] = []
    host_key = ''
    for _ in range(runs):
        start = time.perf_counter()
        completed = subprocess.run(cmd, capture_output=True, text=True, check=True)
        durations.append(time.perf_counter() - start)
        host_key = completed.stdout.strip()
    return {
        'runs': runs,
        'host_key_len': len(host_key),
        'min_seconds': min(durations),
        'median_seconds': statistics.median(durations),
        'max_seconds': max(durations),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--runs', type=int, default=20)
    parser.add_argument('--binary', default=None, help='Explicit path to tofu-node binary')
    args = parser.parse_args()
    if not 1 <= args.runs <= 1000:
        parser.error('--runs must be in 1..1000')
    cmd = node_command('--simulate-host', 'bench-machine', 'bench-host', '0' * 64,
                       '--host-key', binary=args.binary)
    if cmd is None:
        raise RustNodeBinaryError(
            'Rust tofu-node binary not found; build packages/tofu-node or pass --binary.'
        )
    result = sample(args.runs, cmd)
    print(json.dumps({
        'schema': 2,
        'scope': 'offline Rust tofu-node cold host-key invocation',
        'binary': cmd[0],
        'protocol_version': protocol_version(),
        'command_batch_limit': limit('command_batch'),
        **result,
    }, indent=2))


if __name__ == '__main__':
    main()
