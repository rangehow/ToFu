"""Canonical Typed-I/O diagnostic codes shared with Studio edits (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call

IO_SIDE_MAX_PORTS = 'io.side.max_ports'
IO_PORT_MISSING = 'io.port.missing'
IO_PORT_NAME_REQUIRED = 'io.port.name.required'
IO_PORT_NAME_DUPLICATE = 'io.port.name.duplicate'
IO_PRESET_MISSING = 'io.preset.missing'


def io_client_failure_codes() -> dict[str, str]:
    """Return detached codes for failures Studio can reject before saving."""
    return _rust_call('io.client_failure_codes', {})


__all__ = [
    'IO_PORT_MISSING', 'IO_PORT_NAME_DUPLICATE', 'IO_PORT_NAME_REQUIRED',
    'IO_PRESET_MISSING', 'IO_SIDE_MAX_PORTS', 'io_client_failure_codes',
]
