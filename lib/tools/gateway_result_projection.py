"""Model-only execute_tools receipt projection (pure-Rust backed)."""
from __future__ import annotations

from lib.tools import _rust_bridge as _bridge
from lib.tools.result_projection_json import load_projection_json


def project_gateway_result(tool_name: str, text: str) -> str | None:
    """Return a compact text view or None (caller retains the exact source)."""
    if tool_name != 'execute_tools' or not isinstance(text, str):
        return None
    res = _bridge.call('project_gateway_result', {'tool_name': tool_name, 'text': text})
    return str(res) if res is not None else None


def gateway_result_children(text):
    """Child entries an execute_tools receipt shows the model, or None."""
    if not isinstance(text, str):
        return None
    raw_json = _bridge.call('gateway_result_children_json', {'text': text})
    if raw_json is None:
        return None
    try:
        return load_projection_json(str(raw_json))
    except (ValueError, TypeError, RecursionError, OverflowError):
        return None


__all__ = ['gateway_result_children', 'project_gateway_result']
