"""Provider payload must not carry harness-only tool metadata.

The task catalog keeps `decoded_result_schema` so the harness can decode and
project results. Providers never consume it: the native catalog path already
strips it before building a provider definition. The Python path must apply the
same boundary, otherwise every request pays for an internal contract.
"""
from lib.llm.body._build import build_body
from lib.tools.contracts import provider_tool_definitions
import pytest

from lib.tools.gateway import tool_schema_tokens

pytestmark = pytest.mark.unit


def _tool(with_internal):
    tool = {'type': 'function', 'function': {'name': 'record_working_fact',
                                             'description': 'Record a fact.',
                                             'parameters': {'type': 'object', 'properties': {}}}}
    if with_internal:
        tool['decoded_result_schema'] = {'type': 'object', 'properties': {'facts': {'type': 'array'}}}
    return tool


def test_provider_tool_definitions_drop_only_harness_metadata():
    original = [_tool(True), _tool(False)]
    cleaned = provider_tool_definitions(original)
    assert 'decoded_result_schema' not in cleaned[0]
    assert cleaned[0]['function'] == original[0]['function']
    assert cleaned[1] is original[1]
    assert 'decoded_result_schema' in original[0]


def test_provider_body_never_contains_decoded_result_schema():
    body = build_body('unit-model', [{'role': 'user', 'content': 'hi'}],
                      tools=[_tool(True)], stream=False)
    assert body['tools'] == [{'type': 'function', 'function': _tool(False)['function']}]


def test_schema_token_count_matches_provider_bytes():
    assert tool_schema_tokens([_tool(True)]) == tool_schema_tokens([_tool(False)])
