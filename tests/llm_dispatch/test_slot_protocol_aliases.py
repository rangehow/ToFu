"""Route face spellings canonicalize before transport selects a wire adapter."""

from __future__ import annotations

import pytest

from lib.llm_dispatch.slot import Slot


pytestmark = pytest.mark.unit


def _slot(protocol):
    return Slot(
        key_name='synthetic',
        api_key='synthetic',
        model='synthetic-model',
        capabilities={'text'},
        protocol=protocol,
    )


@pytest.mark.parametrize('face, wire', [
    ('openai_chat', 'openai'),
    ('chat', 'openai'),
    ('openai_responses', 'responses'),
    ('anthropic_messages', 'anthropic'),
])
def test_slot_canonicalizes_route_face_protocol(face, wire):
    assert _slot(face).protocol == wire


def test_slot_keeps_unknown_protocol_for_fail_closed_preparation():
    assert _slot('response').protocol == 'response'
