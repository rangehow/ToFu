"""Canonical key order for provider-visible tool definitions (pure-Rust backed)."""

from __future__ import annotations

from lib.tools import _rust_bridge as _bridge

__all__ = ['canonicalize_tool_definition']


def _skeleton_schema(node: dict) -> dict:
    return {k: None for k in node}


def _skeleton_function(node: dict) -> dict:
    return {
        k: (_skeleton_schema(v) if k == 'parameters' and type(v) is dict else None)
        for k, v in node.items()
    }


def _skeleton_tool(node: dict) -> dict:
    out: dict = {}
    for k, v in node.items():
        if k == 'function' and type(v) is dict:
            out[k] = _skeleton_function(v)
        elif k in ('parameters', 'input_schema') and type(v) is dict:
            out[k] = _skeleton_schema(v)
        else:
            out[k] = None
    return out


def _apply_order(original: dict, template: dict, *, level: int) -> dict:
    out: dict = {}
    for k in template:
        v = original[k]
        if level == 0 and k == 'function' and type(v) is dict and isinstance(template[k], dict):
            v = _apply_order(v, template[k], level=1)
        elif (
            ((level == 0 and k in ('parameters', 'input_schema')) or (level == 1 and k == 'parameters'))
            and type(v) is dict
            and isinstance(template[k], dict)
        ):
            v = _apply_order(v, template[k], level=2)
        out[k] = v
    return out


def canonicalize_tool_definition(tool):
    """Return a key-order-canonical tool, or ``tool`` itself when unchanged."""
    if type(tool) is not dict:
        return tool
    res = _bridge.call('canonicalize_tool_definition', {'tool': _skeleton_tool(tool)})
    if not res.get('changed'):
        return tool
    return _apply_order(tool, res['tool'], level=0)
