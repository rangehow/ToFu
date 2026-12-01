"""Thin shim delegating Wasmtime native library repair to Rust ``tofu repair``.

Wave 7A retired the 165-line Python download/build/lock/publish flow into
``packages/tofu-cli/src/runtime_repair.rs``.
"""
from __future__ import annotations

import os
from pathlib import Path
import re
import sys

from .runtime import run_tofu

WASMTIME_VERSION = '49.0.0'
SOURCE_SHA256 = '5d5af18b1f21e354186a51958ac2e2a02f186c06df7ff606511542b5d5449459'
SOURCE_URL = f'https://codeload.github.com/bytecodealliance/wasmtime/tar.gz/refs/tags/v{WASMTIME_VERSION}'
MAX_ARCHIVE_BYTES = 64 * 1024 * 1024
MAX_SOURCE_BYTES = 256 * 1024 * 1024
BUILD_TIMEOUT = 1800


def _compute_build_jobs(environment: dict[str, str] | None = None) -> int:
    """Compute Cargo build parallelism from the launch-time resource probe."""
    from runtime_guards import probe_system_resources
    capacity = probe_system_resources(dict(os.environ if environment is None else environment))
    return max(1, min(capacity.effective_cpu_count,
                      (capacity.effective_memory_available_mb or 1024) // 1024))


def repair_javascript_runtime(detail: str, *, root: Path, emit=None) -> tuple[bool, str]:
    """Rebuild only recognized Linux glibc loader failures via Rust ``tofu repair``."""
    if sys.platform != 'linux' or not re.search(r'GLIBC_\d+\.\d+[^\n]*not found', detail):
        return False, detail
    jobs = _compute_build_jobs()
    res = run_tofu(
        [
            'repair', '--repair', '--project', str(root),
            '--python', sys.executable, '--jobs', str(jobs),
        ],
        base_dir=root,
    )
    output = (res.stdout if res.returncode == 0 else (res.stderr or res.stdout)).strip()
    if emit and output:
        for line in output.splitlines():
            emit(line)
    return res.returncode == 0, output or detail
