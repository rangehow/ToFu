"""Single-path Rust attempt-identity predicates."""
from __future__ import annotations

import pytest

from lib.conversation_sync import attempt_identity

pytestmark = pytest.mark.unit

ATTEMPT_CASES = [
    (None, False),
    ({}, False),
    ({'_turnId': 't', '_attemptId': 'a'}, True),
    ({'_turnId': ' t ', '_attemptId': 'a'}, True),
    ({'_turnId': '   ', '_attemptId': 'a'}, False),
    ({'_turnId': 't', '_attemptId': ''}, False),
    ({'_turnId': 't', '_attemptId': 'a', '_inline_messages': True}, False),
    ({'_turnId': 't', '_attemptId': 'a', '_vu_subtask': 1}, False),
    ({'_turnId': 7, '_attemptId': 8}, True),
]

PERSISTED_CASES = [
    (None, False),
    ({}, False),
    ({'turnId': 't', 'attemptId': 'a'}, True),
    ({'turnId': ' t ', 'attemptId': 'a'}, True),
    ({'turnId': 't', 'attemptId': ''}, False),
    ({'turnId': 't', 'attemptId': 'a', '_inline_messages': True}, True),
    ({'turnId': 't', 'attemptId': 'a', '_vu_subtask': 1}, True),
    ({'_turnId': 't', '_attemptId': 'a'}, False),
    ({'turnId': 7, 'attemptId': 8}, True),
]


@pytest.mark.parametrize('context,expected', ATTEMPT_CASES)
def test_attempt_identity_rust(context, expected):
    assert attempt_identity.is_conversation_attempt(context) is expected


@pytest.mark.parametrize('metadata,expected', PERSISTED_CASES)
def test_persisted_identity_rust(metadata, expected):
    assert attempt_identity.persisted_result_is_conversation_attempt(metadata) is expected
