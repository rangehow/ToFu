"""Shared program admission, evidence and handoff contract (pure-Rust backed)."""
from __future__ import annotations

import json
from typing import Any, Callable

from lib.tools import _rust_bridge as _bridge

MAX_SOURCE_BYTES = 32 * 1024
MAX_TOOL_CALLS = 16
MAX_OUTPUT_BYTES = 1_048_576


class ProgramExecutionError(ValueError):
    def __init__(self, code: str, message: str, **detail: Any):
        super().__init__(message)
        self.code = code
        self.detail = detail

    def as_dict(self) -> dict[str, Any]:
        return {'code': self.code, 'message': str(self), **self.detail}


def catalog_search_arguments(args: list[Any]) -> list[Any]:
    """Adapt the local builtin without coercing or widening the search schema."""
    return list(_bridge.call('catalog_search_arguments', {'args': list(args)}, sanitize=True))


def observation_payload(reason: Any, data: Any) -> dict[str, Any]:
    return dict(_bridge.call('observation_payload', {'reason': reason, 'data': data}, sanitize=True))


def receipt_value(receipt: Any, observe: Callable[[Any, Any], None]) -> Any:
    if not isinstance(receipt, dict):
        raise ProgramExecutionError('type_error', 'tools.value expects a tool receipt')
    if receipt.get('status') != 'done':
        observe('tool_not_done', receipt)
    if receipt.get('output_truncated') is not False:
        observe('incomplete_tool_output', receipt)
    if 'output' not in receipt:
        observe('missing_tool_output', receipt)
    output = receipt['output']
    if isinstance(output, str):
        if len(output.encode('utf-8')) > MAX_OUTPUT_BYTES:
            raise ProgramExecutionError('input_limit', 'tools.value input exceeds 1 MiB')
        try:
            return json.loads(output)
        except json.JSONDecodeError:
            return output
    return output


def program_backend(run: dict[str, Any]) -> str:
    """Identify actual execution; preserve backend identity of historical runs."""
    return str(_bridge.call('program_backend', {'run': dict(run) if isinstance(run, dict) else {}}, sanitize=True))
