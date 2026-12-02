"""Schema for the bounded parent/Sidecar startup control channel.

Validation and encoding execute in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Mapping, Protocol

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.protocol import PROTOCOL_VERSION


STARTUP_PROGRESS_TYPE = 'storage.startup_progress'
STARTUP_READY_TYPE = 'storage.ready'
STARTUP_ERROR_TYPE = 'storage.error'
MAX_STARTUP_CONTROL_LINE_CHARS = 4096


class StartupProgressCallback(Protocol):
    """Explicit Sidecar callback for one bounded startup work observation."""

    def __call__(
        self,
        phase: str,
        completed_bytes: int,
        total_bytes: int,
        *,
        heartbeat: bool = False,
    ) -> None: ...


@dataclass(frozen=True)
class StartupProgress:
    phase: str
    completed_bytes: int
    total_bytes: int
    heartbeat: bool


def encode_startup_progress(
    phase: str,
    completed_bytes: int,
    total_bytes: int,
    *,
    heartbeat: bool = False,
) -> str:
    """Return one newline-free, size-bounded progress control envelope."""
    try:
        return str(_ops_call('storage.startup_control.encode', {
            'protocol': PROTOCOL_VERSION,
            'phase': phase,
            'completed_bytes': completed_bytes,
            'total_bytes': total_bytes,
            'heartbeat': heartbeat,
        }))
    except TypeError as exc:
        raise ValueError('invalid storage startup progress envelope') from exc


def parse_startup_progress(message: Mapping[str, Any]) -> StartupProgress | None:
    """Validate a progress envelope; return ``None`` for another type."""
    if not isinstance(message, Mapping):
        return None
    try:
        result = _ops_call('storage.startup_control.parse', {
            'protocol': PROTOCOL_VERSION,
            'message': dict(message),
        })
    except TypeError as exc:
        raise ValueError('invalid storage startup progress envelope') from exc
    if result is None:
        return None
    return StartupProgress(
        phase=str(result['phase']),
        completed_bytes=int(result['completed_bytes']),
        total_bytes=int(result['total_bytes']),
        heartbeat=bool(result['heartbeat']),
    )


__all__ = [
    'MAX_STARTUP_CONTROL_LINE_CHARS',
    'STARTUP_ERROR_TYPE',
    'STARTUP_PROGRESS_TYPE',
    'STARTUP_READY_TYPE',
    'StartupProgress',
    'StartupProgressCallback',
    'encode_startup_progress',
    'parse_startup_progress',
]
