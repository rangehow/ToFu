"""Durable task-event format envelope — read-side refuse/validate helpers (pure-Rust backed)."""

from __future__ import annotations

from typing import Any

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call

EVENT_FORMAT_VERSION = 1
_ENVELOPE_KEY = 'v'
_IGNORABLE_KEY = 'ignorable'


class EventFormatError(ValueError):
    """A persisted event is newer than this reader and not marked ignorable."""


def _ev_call(op: str, payload: dict):
    try:
        return _rust_call(op, payload, sanitize=True, strict=False)
    except RustRpcError as exc:
        if exc.error_type == 'EventFormatError':
            raise EventFormatError(exc.message) from None
        raise


def execution_event_time_ms(payload: Any, fallback_ms: int) -> int:
    return int(_ev_call('ev_env.execution_event_time_ms', {
        'payload': payload, 'fallback_ms': int(fallback_ms),
    }))


def stamp_event_format_envelope(payload: Any) -> Any:
    if not isinstance(payload, dict):
        return payload
    return _ev_call('ev_env.stamp', {'payload': payload})


def without_event_format_envelope(payload: Any) -> Any:
    if not isinstance(payload, dict):
        return payload
    return _ev_call('ev_env.without', {'payload': payload})


def event_envelope_version(payload: Any) -> int:
    return int(_ev_call('ev_env.version', {'payload': payload}))


def event_is_ignorable(payload: Any) -> bool:
    return bool(_ev_call('ev_env.is_ignorable', {'payload': payload}))


def check_event_readable(payload: Any) -> str:
    return str(_ev_call('ev_env.check_readable', {'payload': payload}))


def validate_event_stream_readable(payloads: Any) -> list[Any]:
    return list(_ev_call('ev_env.validate_stream', {'payloads': list(payloads or [])}))


__all__ = [
    'EVENT_FORMAT_VERSION',
    'EventFormatError',
    'check_event_readable',
    'event_envelope_version',
    'event_is_ignorable',
    'execution_event_time_ms',
    'stamp_event_format_envelope',
    'without_event_format_envelope',
    'validate_event_stream_readable',
]
