"""Canonical metadata helpers for tool calls refused before execution (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Iterable, Mapping, MutableMapping
from typing import Any

from lib.tool_results import _rust_bridge as _bridge

REJECTION_FIELD = 'rejection'
LEGACY_REJECTION_FIELD = '_rejected'
LEGACY_RESULT_REJECTION_FIELD = 'rejected'
UNAVAILABLE_TOOL_REJECTION_KIND = 'hallucinated'


def tool_rejection_descriptor(source: Any) -> dict[str, Any] | None:
    if not isinstance(source, Mapping):
        return None
    res = _bridge.call(
        'tr_rejection_descriptor', {'source': source}, sanitize=True, strict=False
    )
    return dict(res) if isinstance(res, dict) else None


def stamp_tool_rejection(
    target: MutableMapping[str, Any] | None,
    descriptor: Mapping[str, Any],
    *,
    tool_name: str = '',
    reason: str = '',
    retryable: bool | None = None,
    legacy_result_alias: bool = False,
) -> dict[str, Any]:
    normalized = _bridge.call(
        'tr_stamp_rejection',
        {
            'descriptor': dict(descriptor),
            'tool_name': str(tool_name or ''),
            'reason': str(reason or ''),
            'retryable': retryable,
        },
        sanitize=True,
        strict=False,
    )
    if target is not None:
        target[REJECTION_FIELD] = normalized
        target[LEGACY_REJECTION_FIELD] = normalized
        if legacy_result_alias:
            target[LEGACY_RESULT_REJECTION_FIELD] = normalized
    return normalized


def rejection_tool_name(
    round_entry: Mapping[str, Any], descriptor: Mapping[str, Any]
) -> str:
    return str(
        _bridge.call(
            'tr_rejection_tool_name',
            {'round_entry': dict(round_entry), 'descriptor': dict(descriptor)},
            sanitize=True,
            strict=False,
        )
    )


def rejection_reason(
    round_entry: Mapping[str, Any], descriptor: Mapping[str, Any]
) -> str:
    return str(
        _bridge.call(
            'tr_rejection_reason',
            {'round_entry': dict(round_entry), 'descriptor': dict(descriptor)},
            sanitize=True,
            strict=False,
        )
    )


def is_unavailable_tool_rejection(source: Any) -> bool:
    if not isinstance(source, Mapping):
        return False
    return bool(
        _bridge.call(
            'tr_is_unavailable_rejection',
            {'source': source},
            sanitize=True,
            strict=False,
        )
    )


def terminal_tool_rejection(
    tool_rounds: Iterable[Any],
) -> tuple[Mapping[str, Any] | None, dict[str, Any] | None]:
    rounds = list(tool_rounds or ())
    if not rounds:
        return None, None
    res = _bridge.call(
        'tr_terminal_rejection', {'tool_rounds': rounds}, sanitize=True, strict=False
    )
    idx = res.get('index')
    desc = res.get('descriptor')
    if idx is None or not isinstance(desc, dict):
        return None, None
    return rounds[int(idx)], desc
