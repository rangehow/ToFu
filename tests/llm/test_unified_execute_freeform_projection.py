"""The unified gateway advertises raw text only on a proven Responses route."""
from copy import deepcopy

import pytest

from lib.llm.tool_wire import mark_execute_freeform, project_tool_wire
from lib.llm.responses_outbound import openai_body_to_responses
from lib.tools.gateway import execute_schema

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('protocol,oauth,profile,expected', [
    ('responses', '', {'features': {'responses_custom_tool': 'supported'}}, True),
    ('responses', '', {'features': {'responses_custom_tool': 'unknown'}}, False),
    ('responses', '', {}, False),
    ('responses', '', None, False),
    ('openai', '', {'features': {'responses_custom_tool': 'supported'}}, False),
    ('responses', 'codex', {'features': {'responses_custom_tool': 'supported'}}, False),
])
def test_raw_tool_marker_requires_the_selected_route(protocol, oauth, profile, expected):
    original = [execute_schema(), {'type':'function', 'function': {'name':'other', 'parameters': {'type':'object'}}}]
    before = deepcopy(original)
    marked = mark_execute_freeform(original, inference_profile=profile, api_protocol=protocol, oauth=oauth)
    assert bool(marked[0]['function'].get('x-tofu-freeform')) is expected
    assert 'x-tofu-freeform' not in marked[1]['function']
    assert original == before


def test_final_model_wire_uses_native_freeform_when_declared_supported():
    profile = {'features': {'responses_custom_tool': 'supported'}}
    body = {'model':'unit', 'messages':[], 'tools':[execute_schema()],
            '_route_inference_profile':profile, '_programmatic_calling_mode':'off'}
    project_tool_wire(body, api_protocol='responses', inference_profile=profile)
    assert body['tools'][0]['function']['x-tofu-freeform'] is True
    provider, _ = openai_body_to_responses(body)
    assert provider['tools'][0]['type'] == 'custom'
    assert provider['tools'][0]['name'] == 'execute'
    assert 'parameters' not in provider['tools'][0]


def test_native_projection_can_narrow_a_supported_route_without_mutating_it():
    from lib.llm.route_features import native_route_tool_profile
    profile = {'features': {'responses_custom_tool': 'supported'}}
    narrowed = native_route_tool_profile(profile)
    assert mark_execute_freeform([execute_schema()], inference_profile=narrowed,
        api_protocol='responses', oauth='')[0]['function'].get('x-tofu-freeform') is None
    assert profile['features']['responses_custom_tool'] == 'supported'
