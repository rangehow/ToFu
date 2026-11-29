"""Provider-visible tool definitions serialize from their semantics, not their producer.

Tool schemas sit in the provider prompt-cache prefix. Two producers can build
the same tool with different dict key order (registry spec, headless caller,
``type`` repaired last, native catalog), and one callable name can appear more
than once. Either mismatch changes the cached prefix bytes and re-bills the
whole prompt, so the last common wire boundary now canonicalizes key order and
keeps one definition per provider name.

These tests pin the behaviour, not the implementation: identical semantics
must produce identical bytes, a canonical definition must keep its identity
(the hot-path row memo relies on it), and a duplicate name must not reach the
provider twice.
"""

from __future__ import annotations

import json

import pytest

from lib.tools.gateway import sanitize_wire_tools
from lib.tools.wire_schema import canonicalize_tool_definition

pytestmark = pytest.mark.unit


def _bytes(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':'))


def _definition(name='probe', *, top_order=('type', 'function'),
                function_order=('name', 'description', 'parameters')):
    values = {
        'type': 'function',
        'function': {
            'name': name,
            'description': 'Read a thing.',
            'parameters': {
                'type': 'object',
                'properties': {'path': {'type': 'string'}},
                'required': ['path'],
            },
        },
    }
    tool = {key: values[key] for key in top_order}
    tool['function'] = {key: values['function'][key] for key in function_order}
    return tool


def test_semantically_identical_shapes_serialize_identically():
    shapes = [
        _definition(top_order=('function', 'type')),
        _definition(function_order=('name', 'parameters', 'description')),
        _definition(),
    ]
    projected = [canonicalize_tool_definition(tool) for tool in shapes]
    assert _bytes(projected[0]) == _bytes(projected[1]) == _bytes(projected[2])


def test_canonical_definition_keeps_identity():
    tool = _definition()
    assert canonicalize_tool_definition(tool) is tool
    assert sanitize_wire_tools([tool]) is not None
    clean = [tool]
    assert sanitize_wire_tools(clean) is clean


def test_parameters_root_order_is_canonical_but_nested_order_is_untouched():
    tool = _definition()
    parameters = tool['function']['parameters']
    # A producer that adds additionalProperties first still serializes the
    # same way; the property schema itself (path) keeps its declaration order.
    reordered = {
        'type': 'object',
        'additionalProperties': False,
        'required': ['path'],
        'properties': {'path': {'type': 'string'}, 'z': {'type': 'string'}},
    }
    tool['function']['parameters'] = reordered
    projected = canonicalize_tool_definition(tool)
    assert list(projected['function']['parameters']) == [
        'type', 'properties', 'required', 'additionalProperties']
    assert list(projected['function']['parameters']['properties']) == ['path', 'z']


def test_duplicate_provider_name_reaches_the_wire_once():
    first = _definition('same')
    first['function']['description'] = 'First definition.'
    second = _definition('same')
    second['function']['description'] = 'Second definition.'
    wire = sanitize_wire_tools([first, second])
    assert len(wire) == 1
    assert wire[0]['function']['description'] == 'First definition.'


def test_invalid_then_valid_duplicate_name_keeps_the_valid_entry():
    invalid = {'type': 'function', 'function': {'name': 'same',
                                                'parameters': 'not-an-object'}}
    valid = _definition('same')
    wire = sanitize_wire_tools([invalid, valid])
    assert len(wire) == 1
    assert wire[0]['function']['description'] == 'Read a thing.'


def test_builtin_surface_has_unique_names_and_canonical_order():
    from lib.tools.registry import ToolContext, assemble_tool_list

    ctx = ToolContext(
        cfg={}, task_id='wire-schema-test', project_path='/tmp/wire-schema',
        project_enabled=True, search_mode='multi', search_enabled=True,
        fetch_enabled=True, code_exec_enabled=True, browser_enabled=True,
        desktop_enabled=False, messages=[], conv_id='wire-schema-test',
    )
    tools = assemble_tool_list(ctx)
    if isinstance(tools, tuple):
        tools = tools[0]
    wire = sanitize_wire_tools(tools)
    names = [tool['function']['name'] for tool in wire]
    assert len(names) == len(set(names))
    for tool in wire:
        assert list(tool) == ['type', 'function']
        assert list(tool['function'])[:2] == ['name', 'description']