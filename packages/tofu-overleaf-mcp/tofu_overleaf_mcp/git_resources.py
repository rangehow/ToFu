"""Launch observation and native limits for disposable Overleaf Git workers."""
from __future__ import annotations

from dataclasses import asdict, dataclass
import math
import os
import shutil
import tempfile

import psutil

from . import _ops_rust_bridge as _ops_bridge

MIB = 1024 * 1024


@dataclass(frozen=True)
class GitBudget:
    memory_bytes: int
    workspace_bytes: int
    cpu_count: int
    memory_capacity: int
    memory_available: int
    disk_free: int

    def report(self):
        return asdict(self)


def probe_budget(environment=None):
    environment = os.environ if environment is None else environment
    probe_ok, total, available, cpu_count, free = False, 0, 0, 1, None
    try:
        memory = psutil.virtual_memory()
        total, available = memory.total, memory.available
        cpu_count = max(1, len(psutil.Process().cpu_affinity()))
        probe_ok = True
    except (OSError, ValueError, AttributeError, psutil.Error):
        pass
    try:
        free = shutil.disk_usage(tempfile.gettempdir()).free
    except OSError:
        pass
    overrides = {key: environment.get('TOFU_OVERLEAF_GIT_' + key + '_MIB')
                 for key in ('MEMORY', 'WORKSPACE')}
    res = _ops_bridge.call('overleaf_mcp.git_compute_budget', {
        'probe_ok': probe_ok, 'memory_total': total, 'memory_available': available,
        'cpu_affinity_count': cpu_count, 'disk_free': free,
        'env_memory_mib': overrides['MEMORY'], 'env_workspace_mib': overrides['WORKSPACE'],
    })
    return GitBudget(**res)


def apply_native_limits(memory_bytes, seconds, file_bytes):
    """Allocation/file bounds supplement the parent's aggregate tree monitor."""
    if os.name == 'nt':
        return
    import resource
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    resource.setrlimit(resource.RLIMIT_AS, (memory_bytes * 2, memory_bytes * 2))
    cpu = max(1, math.ceil(seconds))
    resource.setrlimit(resource.RLIMIT_CPU, (cpu, cpu))
    resource.setrlimit(resource.RLIMIT_FSIZE, (file_bytes, file_bytes))
    if hasattr(os, 'sched_setaffinity'):
        os.sched_setaffinity(0, {min(os.sched_getaffinity(0))})
