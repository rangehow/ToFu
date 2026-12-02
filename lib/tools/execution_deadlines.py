"""Derive execution deadlines from model-visible bounded-wait parameters (pure-Rust backed)."""
from __future__ import annotations

import math
from collections.abc import Mapping

from lib.tools import _rust_bridge as _bridge

# Liveness budget for collecting a wait result and unwinding its handler.
TOOL_WAIT_COMPLETION_ALLOWANCE_MS = 60_000
# ``timeout_sec`` is the MCP servers' spelling (hope's watch_job/wait_for_job).
_WAIT_PARAMETERS = frozenset({'timeout_seconds', 'wait_s', 'timeout_sec'})


def _check_finite_wait_maxima(tool_schema) -> None:
    function = tool_schema.get('function', tool_schema) if isinstance(tool_schema, Mapping) else {}
    parameters = function.get('parameters', {}) if isinstance(function, Mapping) else {}
    properties = parameters.get('properties', {}) if isinstance(parameters, Mapping) else {}
    if not isinstance(properties, Mapping):
        return
    for name, parameter in properties.items():
        if name not in _WAIT_PARAMETERS or not isinstance(parameter, Mapping):
            continue
        if parameter.get('type') not in {'integer', 'number'}:
            continue
        maximum = parameter.get('maximum')
        if maximum is None:
            continue
        if (not isinstance(maximum, (int, float)) or isinstance(maximum, bool)
                or not math.isfinite(maximum)):
            raise ValueError(
                f'{function.get("name", "tool")} wait parameter {name} lacks a finite maximum'
            )


def declared_wait_seconds(tool_schema, *, arguments: Mapping | None = None) -> float | None:
    """Return this call's wait bound, or its worst case when arguments are omitted."""
    _check_finite_wait_maxima(tool_schema)
    res = _bridge.call(
        'declared_wait_seconds',
        {
            'tool_schema': dict(tool_schema) if isinstance(tool_schema, Mapping) else tool_schema,
            'arguments': dict(arguments) if isinstance(arguments, Mapping) else None,
        },
        sanitize=True,
    )
    return float(res) if res is not None else None


def wait_execution_timeout_ms(tool_schema, *, arguments: Mapping | None = None) -> int | None:
    """Cover the complete wait plus its completion path; snapshots stay ordinary calls."""
    _check_finite_wait_maxima(tool_schema)
    res = _bridge.call(
        'wait_execution_timeout_ms',
        {
            'tool_schema': dict(tool_schema) if isinstance(tool_schema, Mapping) else tool_schema,
            'arguments': dict(arguments) if isinstance(arguments, Mapping) else None,
        },
        sanitize=True,
    )
    return int(res) if res is not None else None
