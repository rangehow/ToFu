"""The native attempt-identity predicates match their Python oracle."""
from __future__ import annotations

import pytest

from lib.conversation_sync import attempt_identity

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(attempt_identity._native is None,
                       reason='native conversation-sync extension absent'),
]

CONTEXTS = [
    None,
    {},
    {'_turnId': 't', '_attemptId': 'a'},
    {'_turnId': ' t ', '_attemptId': 'a'},
    {'_turnId': 't', '_attemptId': ''},
    {'_turnId': 't', '_attemptId': 'a', '_inline_messages': True},
    {'_turnId': 't', '_attemptId': 'a', '_vu_subtask': 1},
    {'_turnId': 7, '_attemptId': 8},
]


@pytest.mark.parametrize('context', CONTEXTS)
def test_attempt_identity_matches_python(context):
    assert (attempt_identity.is_conversation_attempt(context)
            == attempt_identity._python_is_conversation_attempt(context))


@pytest.mark.parametrize('metadata', CONTEXTS)
def test_persisted_identity_matches_python(metadata):
    assert (attempt_identity.persisted_result_is_conversation_attempt(metadata)
            == attempt_identity._python_persisted_result_is_conversation_attempt(metadata))
