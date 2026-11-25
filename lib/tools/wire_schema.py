"""Canonical key order for provider-visible tool definitions.

Tool schemas are part of the provider prompt-cache prefix. Two producers can
emit the same tool with different dict key order — a registry spec, a headless
caller, a repaired entry whose ``type`` was appended last, or a native catalog
projection — so byte-identical semantics serialize differently and the
provider cannot reuse the cached prefix (the whole prompt is re-billed).

This module normalizes *key order only*, and only at the levels a producer
actually builds: the tool object, its ``function`` object, and a root
``parameters`` / ``input_schema`` object. Values, list order, the tool array
order, and every nested property schema are untouched, so it cannot change
what the model sees or which arguments validate. An already canonical
definition is returned by identity, keeping the per-row memo and prompt-cache
fast paths intact.
"""

from __future__ import annotations

__all__ = ['canonicalize_tool_definition']

# Structural keys first (deterministic role), then any unknown key sorted.
_TOOL_KEY_ORDER = (
    'type',
    'function',
    'name',
    'description',
    'input_schema',
    'parameters',
    'strict',
    'cache_control',
)
_FUNCTION_KEY_ORDER = ('name', 'description', 'parameters', 'strict')
# Root schema keywords. ``properties`` is a value map: its member order and
# every nested property schema keep the declaration order the producer chose.
_SCHEMA_ROOT_KEY_ORDER = (
    'type',
    'description',
    'title',
    'properties',
    'required',
    'additionalProperties',
    'patternProperties',
    'items',
    'anyOf',
    'oneOf',
    'allOf',
    'not',
    '$defs',
    '$ref',
)


def _ordered_keys(node: dict, order: tuple[str, ...]) -> list[str]:
    known = set(order)
    return ([key for key in order if key in node]
            + [key for key in sorted(node, key=str) if key not in known])


def _canonical_dict(node: dict, order: tuple[str, ...]) -> dict:
    """Return ``node`` itself when already canonical, else a reordered copy."""
    ordered = _ordered_keys(node, order)
    if ordered == list(node):
        return node
    return {key: node[key] for key in ordered}


def _canonical_schema(node: dict) -> dict:
    return _canonical_dict(node, _SCHEMA_ROOT_KEY_ORDER)


def _function_node(node: dict) -> dict:
    ordered = _ordered_keys(node, _FUNCTION_KEY_ORDER)
    if ordered == list(node):
        parameters = node.get('parameters')
        if type(parameters) is dict:
            projected = _canonical_schema(parameters)
            if projected is not parameters:
                return {**node, 'parameters': projected}
        return node
    out: dict = {}
    for key in ordered:
        value = node[key]
        if key == 'parameters' and type(value) is dict:
            value = _canonical_schema(value)
        out[key] = value
    return out


def _tool_node(node: dict) -> dict:
    ordered = _ordered_keys(node, _TOOL_KEY_ORDER)
    if ordered == list(node):
        # Key order already matches; only a root parameter schema can still
        # need its own canonical order.
        function = node.get('function')
        parameters = node.get('parameters')
        schema = node.get('input_schema')
        if type(function) is dict:
            projected = _function_node(function)
            if projected is not function:
                return {**node, 'function': projected}
        elif type(parameters) is dict:
            projected = _canonical_schema(parameters)
            if projected is not parameters:
                return {**node, 'parameters': projected}
        elif type(schema) is dict:
            projected = _canonical_schema(schema)
            if projected is not schema:
                return {**node, 'input_schema': projected}
        return node
    out: dict = {}
    for key in ordered:
        value = node[key]
        if key == 'function' and type(value) is dict:
            value = _function_node(value)
        elif key in ('parameters', 'input_schema') and type(value) is dict:
            value = _canonical_schema(value)
        out[key] = value
    return out


def canonicalize_tool_definition(tool):
    """Return a key-order-canonical tool, or ``tool`` itself when unchanged."""
    if type(tool) is not dict:
        return tool
    return _tool_node(tool)