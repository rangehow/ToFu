"""Pure Typed-I/O authored-value and runtime-reference helpers (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def _coerce_list(value) -> list[str]:
    """Normalize a textarea/list field to non-empty string values."""
    return _rust_call('io.coerce_list', {'value': value})


def node_output_names(node: dict) -> list[str]:
    """Return declared output names or the legacy implicit text output."""
    return _rust_call('io.node_output_names', {'node': node})


def parse_io_ref(ref: str) -> tuple[str, str | None]:
    """Split ``node.output`` into its producer and optional output name."""
    res = _rust_call('io.parse_ref', {'ref': ref})
    return res['node_id'], res['output']


__all__ = ['_coerce_list', 'node_output_names', 'parse_io_ref']
