"""The native public-settings filter matches its Python oracle."""
from __future__ import annotations

import pytest

from lib.conversation_sync import settings_policy

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(settings_policy._native is None,
                       reason='native conversation-sync extension absent'),
]


@pytest.mark.parametrize('settings', [
    {},
    {'theme': 'dark', 'model': 'x'},
    {'theme': 'dark', '_mcpWireDeclarations': {'secret': 1}, 'model': 'x'},
    {'_portableImport': {'a': 1}, 'fontSize': 13},
    {'_turnExecutionIdentity': {'private': 1}, 'language': 'zh'},
])
def test_public_settings_matches_python(settings):
    assert (settings_policy.public_conversation_settings(settings)
            == settings_policy._python_public_conversation_settings(settings))


def test_defaults_filter_nested_settings_without_mutating_input():
    defaults = {'settings': {'theme': 'dark', '_mcpWireDeclarations': {'x': 1}},
                'model': 'm'}
    result = settings_policy.public_conversation_defaults(defaults)
    assert result == {'settings': {'theme': 'dark'}, 'model': 'm'}
    assert defaults['settings']['_mcpWireDeclarations'] == {'x': 1}
    malformed = {'settings': 'not-a-mapping'}
    assert settings_policy.public_conversation_defaults(malformed) == malformed
