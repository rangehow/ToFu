"""Bounded data-only conditions and JSON Pointer references (Rust-backed)."""

from __future__ import annotations

import math
from typing import Any

from lib.billing import _rust_bridge
from .contract import LIMITS
from .errors import AutomationError

MAX_JSON_DEPTH = LIMITS['jsonDepth']
MAX_JSON_NODES = LIMITS['jsonNodes']
_SAFE_INT_MAX = LIMITS['safeIntegerMax']
_MISSING = object()


def _py_json_guard(value: Any, max_depth: int, max_nodes: int) -> None:
    pending = [(value, 0)]
    nodes = 0
    while pending:
        item, depth = pending.pop()
        nodes += 1
        if depth > max_depth or nodes > max_nodes:
            raise AutomationError('automation_document_too_complex', 'JSON exceeds depth or node budget')
        if isinstance(item, dict):
            if any(not isinstance(k, str) for k in item):
                raise AutomationError('invalid_json', 'JSON object keys must be strings')
            pending.extend((v, depth + 1) for v in item.values())
        elif isinstance(item, list):
            pending.extend((v, depth + 1) for v in item)
        elif item is not None and type(item) not in (str, int, float, bool):
            raise AutomationError('invalid_json', 'Only JSON values are accepted')
        elif isinstance(item, float) and not math.isfinite(item):
            raise AutomationError('invalid_json', 'JSON numbers must be finite')
        elif type(item) is int and abs(item) > _SAFE_INT_MAX:
            raise AutomationError('invalid_json', 'JSON integers must round-trip exactly through browser clients')


def check_json_bounds(value: Any, *, max_depth: int = MAX_JSON_DEPTH, max_nodes: int = MAX_JSON_NODES) -> None:
    _py_json_guard(value, max_depth, max_nodes)
    _rust_bridge.call(
        'auto_check_json_bounds',
        {'value': value, 'max_depth': max_depth, 'max_nodes': max_nodes},
        strict=True,
    )


def resolve_source(source: dict, evidence: dict, *, missing_ok: bool = False) -> Any:
    if not isinstance(source, dict) or set(source) != {'from', 'pointer'}:
        raise AutomationError('invalid_source', 'Sources require from and pointer')
    try:
        res = _rust_bridge.call(
            'auto_resolve_source',
            {'source': source, 'evidence': evidence, 'missing_ok': missing_ok},
            strict=True,
        )
    except AutomationError:
        raise
    except (TypeError, ValueError) as exc:
        raise AutomationError('invalid_source', 'Invalid evidence source') from exc
    return res['value'] if res.get('found') else _MISSING


def resolve_arguments(arguments: Any, evidence: dict) -> Any:
    _py_json_guard(arguments, MAX_JSON_DEPTH, MAX_JSON_NODES)
    return _rust_bridge.call(
        'auto_resolve_arguments',
        {'arguments': arguments, 'evidence': evidence},
        strict=True,
    )


def evaluate_condition(condition: Any, evidence: dict) -> bool:
    _py_json_guard(condition, MAX_JSON_DEPTH, MAX_JSON_NODES)
    return bool(
        _rust_bridge.call(
            'auto_evaluate_condition',
            {'condition': condition, 'evidence': evidence},
            strict=True,
        )
    )
