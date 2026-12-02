"""Pure result/operation fingerprints shared by Python and native adapters (Rust-backed)."""

from __future__ import annotations

import hashlib
import json
from typing import Any, Iterable, Mapping

from lib.agent_core import _rust_bridge
from lib.tool_results.tool_round_status import FAILED_TOOL_ROUND_STATUSES

_FAILED_EXECUTION_STATUSES = FAILED_TOOL_ROUND_STATUSES | {'failed', 'cancelled'}


def _json_default_str(value: Any) -> Any:
    """Coerce non-JSON leaves with Python's `default=str` before sending to Rust."""
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, (list, tuple)):
        return [_json_default_str(item) for item in value]
    if isinstance(value, dict):
        if any(not isinstance(k, (str, int, float, bool)) and k is not None for k in value):
            raise TypeError('non-primitive dict key')
        return {str(k): _json_default_str(v) for k, v in value.items()}
    return str(value)


def tool_calls_signature(tool_calls: Iterable[Any]) -> str:
    """Ordered operation identity; provider correlation IDs carry no progress."""
    calls = [_json_default_str(c) for c in (tool_calls or ()) if isinstance(c, dict)]
    return str(_rust_bridge.call('progress_tool_calls_signature', {'tool_calls': calls}))


def visible_result_evidence(result: Any) -> str:
    try:
        coerced = _json_default_str(result)
        return str(_rust_bridge.call('progress_visible_result_evidence', {'result': coerced}, strict=True))
    except (TypeError, ValueError):
        return hashlib.sha256(repr(result).encode('utf-8', 'replace')).hexdigest()


def tool_result_evidence(call: dict, result: Any) -> str:
    """Bind visible content to its operation, independent of callback order."""
    try:
        return str(
            _rust_bridge.call(
                'progress_tool_result_evidence',
                {'call': _json_default_str(call), 'result': _json_default_str(result)},
                strict=True,
            )
        )
    except (TypeError, ValueError):
        return visible_result_evidence([call, result])


def counted_result_evidence(counts: Mapping[str, int]) -> tuple[str, ...]:
    """Keep repeated outcomes distinct in a ledger that accepts a set of IDs."""
    return tuple(_rust_bridge.call('progress_counted_result_evidence', {'counts': dict(counts)}))


def nonretryable_failure_signature(
    call: dict,
    result: Any,
    *,
    execution_status: str | None = None,
) -> str | None:
    """Fingerprint a classified failure via pure-Rust after honoring owned outcome facts."""
    from lib.tools.result_value import CapturedToolResult
    if execution_status is None:
        canonical = result if isinstance(result, CapturedToolResult) else getattr(result, 'canonical', None)
        if isinstance(canonical, CapturedToolResult):
            execution_status = canonical.execution_status
    if execution_status is not None and execution_status not in _FAILED_EXECUTION_STATUSES:
        return None
    from lib.tools.result_envelope import ToolResultEnvelopeV2, nonretryable_tool_error_code
    code = nonretryable_tool_error_code(result)
    if not code:
        return None
    function = call.get('function') or {}
    fn_name = function.get('name')
    arguments = function.get('arguments') or '{}'
    try:
        arguments = json.loads(arguments) if isinstance(arguments, str) else arguments
    except ValueError:
        pass
    from lib.tools.result_surfaces_generated import CONTRACT
    batch_field = CONTRACT['batchFailureArguments'].get(fn_name)
    payload: Any = None
    if code == 'tool_batch_failed' and batch_field:
        if fn_name == 'execute':
            from lib.tools.gateway import normalize_unified_execute_payload
            try:
                arguments = normalize_unified_execute_payload(arguments)
            except ValueError:
                return None
        try:
            payload = (
                result.to_dict()
                if isinstance(result, ToolResultEnvelopeV2)
                else json.loads(result)
                if isinstance(result, str)
                else result
            )
        except (TypeError, ValueError):
            from lib.tools.result_projection_text import load_text_field
            if not isinstance(result, str):
                return None
            payload = load_text_field(result, CONTRACT['errorProjectionText']['bodyField'])
    sig = _rust_bridge.call(
        'progress_nonretryable_failure_signature',
        {
            'code': code,
            'fn_name': fn_name,
            'arguments': _json_default_str(arguments),
            'batch_field': batch_field,
            'payload': _json_default_str(payload) if payload is not None else None,
        },
    )
    return str(sig) if sig is not None else None
