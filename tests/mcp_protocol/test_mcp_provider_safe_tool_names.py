"""MCP tool names reach providers inside their function-name contract.

Problem: the namespaced name ``mcp__{server}__{tool}`` copied the server's raw
tool name. Kingsoft Docs (金山文档) names 574 of its 630 tools with dots
(``sheet.get_range_data``), and Anthropic and OpenAI both reject any function
name outside ``^[a-zA-Z0-9_-]{1,64}$`` — one such definition 400s the whole
request, and a model call using the dotted name is dropped as malformed.
Decision: the namespaced name is provider-safe (unsafe characters become ``_``,
an over-long tool part is shortened with a digest), while the index keeps the
server's raw tool name for dispatch, per-tool disabling and display search.
"""

import re

import pytest

from lib.mcp.types import (
    PROVIDER_TOOL_NAME_MAX,
    make_namespaced_name,
    namespaced_tool_names,
)

pytestmark = pytest.mark.unit

PROVIDER_NAME = re.compile(r'^[a-zA-Z0-9_-]{1,64}$')


def test_dotted_tool_name_becomes_provider_safe():
    name = make_namespaced_name('kdocs', 'sheet.get_range_data')
    assert name == 'mcp__kdocs__sheet_get_range_data'
    assert PROVIDER_NAME.fullmatch(name)


@pytest.mark.parametrize(('server', 'tool', 'expected'), [
    ('srv', 'read_doc', 'mcp__srv__read_doc'),
    ('hope', 'hope_login', 'mcp__hope__login'),
    ('amap-maps', 'maps-geo', 'mcp__amap-maps__maps-geo'),
])
def test_names_already_inside_the_contract_are_unchanged(server, tool, expected):
    assert make_namespaced_name(server, tool) == expected


def test_overlong_tool_part_is_shortened_with_a_stable_distinct_digest():
    long_a = 'x' * 70 + '.a'
    long_b = 'x' * 70 + '.b'
    name_a = make_namespaced_name('srv', long_a)
    assert len(name_a) == PROVIDER_TOOL_NAME_MAX
    assert PROVIDER_NAME.fullmatch(name_a)
    assert name_a.startswith('mcp__srv__')
    assert name_a == make_namespaced_name('srv', long_a)
    assert name_a != make_namespaced_name('srv', long_b)


def test_sanitizing_collision_keeps_the_exact_name_and_suffixes_the_rewrite():
    names = namespaced_tool_names('srv', ['a_b', 'a.b'])
    assert names['a_b'] == 'mcp__srv__a_b'
    assert names['a.b'] != names['a_b']
    assert names['a.b'].startswith('mcp__srv__a_b_')
    assert all(PROVIDER_NAME.fullmatch(value) for value in names.values())
    # Input order never changes which spelling keeps the plain name.
    assert namespaced_tool_names('srv', ['a.b', 'a_b']) == names
