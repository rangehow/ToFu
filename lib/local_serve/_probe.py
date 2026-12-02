"""lib/local_serve/_probe.py — Model-path inspection (Rust-backed) and hardware probing."""

from __future__ import annotations

import os
import shutil

from lib.cgroup_guard import mem_limit_bytes, mem_usage_bytes
from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call
from lib.runtime.runtime_paths import data_root

logger = get_logger(__name__)

__all__ = ['inspect_model_path', 'probe_hardware']

_NVIDIA_SMI_TIMEOUT = 5


def inspect_model_path(path: str) -> dict:
    """Inspect a user-supplied model path via pure Rust; never raises."""
    resolved = os.path.abspath(os.path.expanduser((path or '').strip()))
    return _rust_call('local_serve.inspect_model_path', {
        'raw_path': path or '',
        'resolved_path': resolved,
        'root_sep': os.path.abspath(os.sep),
    })


def _probe_gpus(timeout: float = _NVIDIA_SMI_TIMEOUT) -> list:
    return _rust_call('local_serve.probe_gpus', {'timeout': float(timeout)})


def _probe_ram() -> dict:
    limit = mem_limit_bytes()
    usage = mem_usage_bytes()
    if limit:
        return {'ram_total_bytes': limit,
                'ram_available_bytes': max(0, limit - (usage or 0)),
                'source': 'cgroup'}
    try:
        info = {}
        with open('/proc/meminfo', 'r', encoding='utf-8') as f:
            for line in f:
                key, _, rest = line.partition(':')
                info[key.strip()] = rest.strip()
        total = int(info.get('MemTotal', '0 kB').split()[0]) * 1024
        avail = int(info.get('MemAvailable', '0 kB').split()[0]) * 1024
        if total:
            return {'ram_total_bytes': total, 'ram_available_bytes': avail,
                    'source': 'procfs'}
    except (OSError, ValueError, IndexError) as e:
        logger.debug('[LocalServe] /proc/meminfo unreadable: %s', e)
    return {'ram_total_bytes': None, 'ram_available_bytes': None, 'source': 'unknown'}


def _allowed_cpu_count() -> int:
    try:
        return max(1, len(os.sched_getaffinity(0)))  # type: ignore[attr-defined]
    except (AttributeError, OSError):
        return max(1, os.cpu_count() or 1)


def probe_hardware(*, nvidia_timeout: float = _NVIDIA_SMI_TIMEOUT,
                   disk_path: str | None = None) -> dict:
    """One hardware snapshot; individual facets degrade to None/[] independently."""
    ram = _probe_ram()
    target = disk_path or data_root()
    disk = {'disk_free_bytes': None, 'disk_total_bytes': None}
    try:
        du = shutil.disk_usage(target)
        disk = {'disk_free_bytes': du.free, 'disk_total_bytes': du.total,
                'disk_path': target}
    except OSError as e:
        logger.debug('[LocalServe] disk_usage(%s) failed: %s', target, e)
    return {
        'gpus': _probe_gpus(nvidia_timeout),
        **ram,
        **disk,
        'cpu_count': _allowed_cpu_count(),
        'ollama_env': {'OLLAMA_NUM_PARALLEL': os.environ.get('OLLAMA_NUM_PARALLEL')},
    }
