"""Detect a tool name that is the literal concatenation of REAL tool names (pure-Rust backed)."""

from __future__ import annotations

from lib.tool_results import _rust_bridge as _bridge


def split_concatenated_tool_name(
    name: str, known: set[str] | None
) -> list[str] | None:
    if not name or not known or name in known:
        return None
    res = _bridge.call(
        'tir_split_concatenated_tool_name',
        {'name': str(name), 'known': list(known)},
    )
    return list(res) if isinstance(res, list) else None
