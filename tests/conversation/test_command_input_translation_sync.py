"""The turn command persists a finished input; no later request rewrites it.

Owner rule: an earlier Turn's input is never rewritten once a model request has
read it, because the provider prefix cache would miss on every such change. The
command therefore translates an owed input inside the command, before the Turn
exists (``build_user_msg_from_payload(..., translate_input=True)``), instead of
deferring the translation to the accepted attempt.
"""

import pytest

from lib.conversation_sync import runtime


@pytest.mark.unit
def test_turn_command_builds_the_input_with_send_translation(monkeypatch):
    seen = {}

    def build(payload, config, *, user_id, conv_id=None, translate_input=True):
        seen.update(translate_input=translate_input, user_id=user_id,
                    conv_id=conv_id, payload=payload)
        return {'content': 'Translated', 'originalContent': payload['text']}

    monkeypatch.setattr(
        'lib.chat.turn_builder.build_user_msg_from_payload', build)

    built = runtime._build_user_message(
        {'text': '原文'}, {'autoTranslate': True}, 'conv-1', 7)

    assert built == {'content': 'Translated', 'originalContent': '原文'}
    assert seen['translate_input'] is True
    assert (seen['user_id'], seen['conv_id']) == (7, 'conv-1')