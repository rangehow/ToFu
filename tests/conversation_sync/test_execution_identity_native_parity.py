"""Native execution-identity helpers match their Python oracles exactly."""
from __future__ import annotations

import copy

import pytest

from lib.conversation_sync import execution_identity as identity

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(identity._native is None,
                       reason='native conversation-sync extension absent'),
]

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


@pytest.mark.parametrize('value', [
    {},
    {'model': 'm'},
    {KEY: {'attended': False}, '_turnOwnerUserId': 7, '_turnId': 't', 'model': 'm'},
    {'_turnPrincipalScopes': ['admin'], 'plain': 1, 7: 'non-string key'},
])
def test_public_fields_matches_python(value):
    before = copy.deepcopy(value)
    assert (identity.public_execution_fields(value)
            == identity._python_public_execution_fields(value))
    assert value == before


def test_public_fields_rejects_a_non_mapping_like_python():
    with pytest.raises(AttributeError):
        identity.public_execution_fields(None)
    with pytest.raises(AttributeError):
        identity._python_public_execution_fields(None)


def test_bind_matches_python_and_consumes_the_marker_once():
    issued = _issued()
    before = copy.deepcopy(issued)
    native = identity.bind_accepted_capabilities(issued, 'conv', 'turn', 'attempt')
    oracle = identity._python_bind_accepted_capabilities(
        issued, 'conv', 'turn', 'attempt')
    assert native == oracle
    assert native[KEY][BINDING] == dict(zip(FIELDS, ('conv', 'turn', 'attempt')))
    assert list(native) == list(oracle)
    assert list(native[KEY]) == list(oracle[KEY])
    assert issued == before
    assert identity.bind_accepted_capabilities(
        native, 'other', 'other', 'other') is native
    assert identity.bind_accepted_capabilities(
        oracle, 'other', 'other', 'other') is oracle


@pytest.mark.parametrize('config', [
    None,
    {'model': 'm'},
    {KEY: 'not-a-mapping'},
    {KEY: {'version': 1, 'attended': True}},
    {KEY: {'version': 1, 'attended': True, BINDING: {'conversationId': 'c'}}},
    {KEY: {'version': 1, 'attended': True, BINDING: None}, 9: 'non-string key'},
])
def test_bind_passthrough_matches_python(config):
    before = copy.deepcopy(config)
    expected = identity._python_bind_accepted_capabilities(
        config, 'conv', 'turn', 'attempt')
    actual = identity.bind_accepted_capabilities(config, 'conv', 'turn', 'attempt')
    assert actual == expected
    assert config == before


def test_bind_keeps_non_string_identity_values_like_python():
    issued = _issued()
    native = identity.bind_accepted_capabilities(issued, 1, None, ['x'])
    oracle = identity._python_bind_accepted_capabilities(issued, 1, None, ['x'])
    assert native == oracle
    assert native[KEY][BINDING] == dict(zip(FIELDS, (1, None, ['x'])))
