"""Single-path Rust execution-identity helpers."""
from __future__ import annotations

import copy

import pytest

from lib.conversation_sync import execution_identity as identity

pytestmark = pytest.mark.unit

KEY = identity.EXECUTION_IDENTITY_CONFIG_KEY
BINDING = identity._BINDING_FIELD
FIELDS = list(identity._BINDING_FIELDS)


def _issued():
    return {
        'model': 'synthetic',
        KEY: {
            'version': 1,
            'principal': {'kind': 'user'},
            'attended': True,
            'capabilities': ['schedule_manage.run.provider_probe_daily'],
            BINDING: None,
        },
    }


@pytest.mark.parametrize('value,expected', [
    ({}, {}),
    ({'model': 'm'}, {'model': 'm'}),
    ({KEY: {'attended': False}, '_turnOwnerUserId': 7, '_turnId': 't', 'model': 'm'}, {'model': 'm'}),
    ({'_turnPrincipalScopes': ['admin'], 'plain': 1, 7: 'non-string key'}, {'plain': 1, 7: 'non-string key'}),
])
def test_public_fields_rust(value, expected):
    before = copy.deepcopy(value)
    assert identity.public_execution_fields(value) == expected
    assert value == before


def test_public_fields_rejects_a_non_mapping():
    with pytest.raises(AttributeError):
        identity.public_execution_fields(None)


def test_bind_consumes_the_marker_once():
    issued = _issued()
    before = copy.deepcopy(issued)
    bound = identity.bind_accepted_capabilities(issued, 'conv', 'turn', 'attempt')
    assert bound[KEY][BINDING] == dict(zip(FIELDS, ('conv', 'turn', 'attempt')))
    assert list(bound) == list(issued)
    assert list(bound[KEY]) == list(issued[KEY])
    assert issued == before
    assert identity.bind_accepted_capabilities(bound, 'other', 'other', 'other') is bound


@pytest.mark.parametrize('config,should_bind', [
    (None, False),
    ({'model': 'm'}, False),
    ({KEY: 'not-a-mapping'}, False),
    ({KEY: {'version': 1, 'attended': True}}, False),
    ({KEY: {'version': 1, 'attended': True, BINDING: {'conversationId': 'c'}}}, False),
    ({KEY: {'version': 1, 'attended': True, BINDING: None}, 9: 'non-string key'}, True),
])
def test_bind_passthrough_rust(config, should_bind):
    before = copy.deepcopy(config)
    actual = identity.bind_accepted_capabilities(config, 'conv', 'turn', 'attempt')
    if should_bind:
        assert actual[KEY][BINDING] == dict(zip(FIELDS, ('conv', 'turn', 'attempt')))
        assert actual[9] == 'non-string key'
    else:
        assert actual == before
    assert config == before


def test_bind_keeps_non_string_identity_values():
    issued = _issued()
    bound = identity.bind_accepted_capabilities(issued, 1, None, ['x'])
    assert bound[KEY][BINDING] == dict(zip(FIELDS, (1, None, ['x'])))
