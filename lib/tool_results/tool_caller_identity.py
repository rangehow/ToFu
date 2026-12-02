"""Canonical validation for tool-call authority envelopes (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.tool_results import _rust_bridge as _bridge

# Parsed by packages/tofu-xtask/src/execution_and_tokens.rs — keep top-level int literal.
MAX_TOOL_CALLER_ID_CHARS = 512


def normalize_tool_caller(
    value: Any,
    *,
    require_program_identity: bool = True,
) -> tuple[dict[str, Any] | None, str | None]:
    if value is None:
        return None, None
    if not isinstance(value, Mapping):
        return None, 'caller must be an object'
    res = _bridge.call(
        'tr_normalize_tool_caller',
        {'value': dict(value), 'require_program_identity': bool(require_program_identity)},
        sanitize=True,
        strict=False,
    )
    return res.get('caller'), res.get('error')


def tool_caller_authority(caller: Mapping[str, Any]) -> tuple[str, str]:
    pair = _bridge.call(
        'tr_tool_caller_authority', {'caller': dict(caller)}, sanitize=True, strict=False
    )
    return str(pair[0]), str(pair[1])


__all__ = [
    'MAX_TOOL_CALLER_ID_CHARS',
    'normalize_tool_caller',
    'tool_caller_authority',
]
