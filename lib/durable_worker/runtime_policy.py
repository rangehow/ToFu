"""Lazy reader for process composition, distinct from durable rule policy."""

from functools import lru_cache
from pathlib import Path
from types import MappingProxyType

from lib.error_envelope import _rust_bridge as _bridge


@lru_cache(maxsize=1)
def runtime_policy():
    path = Path(__file__).resolve().parents[2] / 'contracts/durable_worker_runtime_v1.json'
    value = _bridge.call('dw_load_runtime_policy', {'path': str(path)})
    value['claimWakeOperations'] = tuple(value['claimWakeOperations'])
    return MappingProxyType(value)
