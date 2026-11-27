"""A coordinator steer is translated at the running Turn's model boundary.

The browser's steer command commits/enqueues authored text and returns at
once; the running Turn's worker translates immediately before the model sees
it. Failure keeps the authored text and is carried on the delivered steer card.
"""

from __future__ import annotations

import pytest


@pytest.mark.unit
def test_steer_translation_happens_at_the_injection_boundary(monkeypatch):
    import lib.chat.turn_builder as turn_builder
    from lib.tasks_pkg.input_translation import translate_steer_items

    monkeypatch.setattr(
        turn_builder, 'auto_translate_user',
        lambda text, config, *, user_id, conv_id: (
            'Steer in English', text, 'translator-model', None))
    item = {'value': '插一句', '_user_msg': {'role': 'user', 'content': '插一句'}}
    task = {'convId': 'conv-steer', '_userId': 1,
            'config': {'autoTranslate': True}}

    translate_steer_items(task, [item])

    assert item['value'] == 'Steer in English'
    assert item['_user_msg']['content'] == 'Steer in English'
    assert item['_user_msg']['originalContent'] == '插一句'
    assert item['_user_msg']['_translateModel'] == 'translator-model'
    assert 'sendFailure' not in item


@pytest.mark.unit
def test_steer_translation_failure_keeps_authored_text_and_marks_the_card(monkeypatch):
    import lib.chat.turn_builder as turn_builder
    from lib.tasks_pkg.input_translation import translate_steer_items

    monkeypatch.setattr(
        turn_builder, 'auto_translate_user',
        lambda text, config, *, user_id, conv_id: (text, None, None, 'timed_out'))
    item = {'value': '插一句', '_user_msg': {'role': 'user', 'content': '插一句'}}
    task = {'convId': 'conv-steer', '_userId': 1,
            'config': {'autoTranslate': True}}

    translate_steer_items(task, [item])

    assert item['value'] == '插一句'
    assert item['_translateFailed'] == 'timed_out'
    assert item['_user_msg']['_translateFailed'] == 'timed_out'


@pytest.mark.unit
def test_delivered_steer_card_carries_the_translation_failure(monkeypatch):
    from lib.tasks_pkg.orchestrator import _deferred_inbox_flush as flush

    captured = []
    monkeypatch.setattr(
        flush, 'append_event', lambda task, event: captured.append(event))
    item = {
        'value': '插一句',
        'injectionId': 'cmd-steer',
        'blockId': 'injection:user-steer:cmd-steer',
        'steerAuthor': {'text': '插一句'},
        '_translateFailed': 'timed_out',
    }
    task = {'_steer_inject_pending': [item]}

    flush.flush_deferred_peer_and_steer(task, tid='task-steer', round_num=0)

    record = task['_userSteerInjects'][0]
    assert record['previews'][0]['text'] == '插一句'
    assert record['previews'][0]['sendFailure'] == {'reason': 'timed_out'}
    assert captured[0]['previews'][0]['sendFailure'] == {'reason': 'timed_out'}
