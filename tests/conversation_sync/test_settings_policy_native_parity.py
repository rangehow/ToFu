"""Single-path Rust public-settings filter tests."""
from __future__ import annotations

import pytest

from lib.conversation_sync import settings_policy

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('settings,expected', [
    ({}, {}),
    ({'theme': 'dark', 'model': 'x'}, {'theme': 'dark', 'model': 'x'}),
    ({'theme': 'dark', '_mcpWireDeclarations': {'secret': 1}, 'model': 'x'},
     {'theme': 'dark', 'model': 'x'}),
    ({'_portableImport': {'a': 1}, 'fontSize': 13}, {'fontSize': 13}),
    ({'_turnExecutionIdentity': {'private': 1}, 'language': 'zh'},
     {'_turnExecutionIdentity': {'private': 1}, 'language': 'zh'}),
])
def test_public_settings_rust(settings, expected):
    assert settings_policy.public_conversation_settings(settings) == expected


def test_defaults_filter_nested_settings_without_mutating_input():
    defaults = {'settings': {'theme': 'dark', '_mcpWireDeclarations': {'x': 1}},
                'model': 'm'}
    result = settings_policy.public_conversation_defaults(defaults)
    assert result == {'settings': {'theme': 'dark'}, 'model': 'm'}
    assert defaults['settings']['_mcpWireDeclarations'] == {'x': 1}
    malformed = {'settings': 'not-a-mapping'}
    assert settings_policy.public_conversation_defaults(malformed) == malformed
