"""Controlled measurement: POST /turns no longer scales with translation time.

Run with ``-s`` to print the measured values. The same translator delay is used
for both arms: the pre-fix arm forces the old synchronous input build, the
post-fix arm runs the real command, and the worker-entry arm shows the delay
moved to the accepted attempt rather than disappearing.
"""

from __future__ import annotations

import time

import pytest

CONV_BEFORE = 'conv-turn-create-latency-before'
CONV_AFTER = 'conv-turn-create-latency-after'
DELAY_SECONDS = 2.0


@pytest.fixture()
def conversation_authority(flask_client):
    from tests._seed import delete_conversation, seed_conversation

    for conv_id in (CONV_BEFORE, CONV_AFTER):
        delete_conversation(conv_id, user_id=1)
        seed_conversation(conv_id, user_id=1, title='translation latency')
    try:
        yield
    finally:
        from lib.runtime.runtime_state_store import reset_for_test
        for conv_id in (CONV_BEFORE, CONV_AFTER):
            delete_conversation(conv_id, user_id=1)
        reset_for_test()


def _slow_translator(monkeypatch):
    import lib.chat.turn_builder as turn_builder

    def translate(text, config, *, user_id, conv_id):
        time.sleep(DELAY_SECONDS)
        return 'Translated input', text, 'translator-model', None

    monkeypatch.setattr(turn_builder, 'auto_translate_user', translate)


def _post(flask_client, conversation_id, command_id):
    started = time.monotonic()
    response = flask_client.post(f'/api/v4/conversations/{conversation_id}/turns', json={
        'commandId': command_id,
        'message': {'text': '请帮我修复这个问题'},
        'config': {'model': 'gpt-4o', 'autoTranslate': True},
    })
    elapsed = time.monotonic() - started
    assert response.status_code == 200, response.get_json()
    return elapsed, response.get_json()


@pytest.mark.api
@pytest.mark.auth_mode('open')
def test_post_turns_is_independent_of_translation_time(
        flask_client, conversation_authority, monkeypatch):
    from tests.support.conversation_workers import observe_admissions

    observe_admissions(monkeypatch)
    _slow_translator(monkeypatch)

    # Before: the command builds the input with translate_input=True, as the
    # pre-fix code did, so its response includes the translator delay.
    import lib.chat.turn_builder as turn_builder

    original_build = turn_builder.build_user_msg_from_payload

    def old_sync_build(payload, config, *, user_id, conv_id=None,
                       translate_input=True):
        return original_build(
            payload, config, user_id=user_id, conv_id=conv_id,
            translate_input=True)

    monkeypatch.setattr(
        turn_builder, 'build_user_msg_from_payload', old_sync_build)
    before, _ = _post(flask_client, CONV_BEFORE, 'cmd-latency-before')
    monkeypatch.setattr(
        turn_builder, 'build_user_msg_from_payload', original_build)

    after, body = _post(flask_client, CONV_AFTER, 'cmd-latency-after')
    print(f'\nPOST /turns before={before:.3f}s after={after:.3f}s '
          f'translator_delay={DELAY_SECONDS}s')

    # The old arm paid essentially the whole delay; the new arm cannot.
    assert before >= DELAY_SECONDS * 0.8
    assert after < DELAY_SECONDS / 2

    # The delay still exists, one layer later, on the accepted attempt's
    # worker; it is simply no longer on the browser's request.
    from lib.tasks_pkg.input_translation import prepare_accepted_input

    task = {
        'id': 'task-latency',
        'convId': CONV_AFTER,
        '_turnId': body['turn']['turnId'],
        '_userId': 1,
        'messages': [
            {'role': 'user', 'content': '请帮我修复这个问题',
             '_turnId': body['submittedTurn']['turnId']},
        ],
        'config': {'model': 'gpt-4o', 'autoTranslate': True,
                   '_deferredInputTranslation': True},
    }
    started = time.monotonic()
    prepare_accepted_input(task)
    worker_entry = time.monotonic() - started
    print(f'worker-entry translation={worker_entry:.3f}s')
    assert worker_entry >= DELAY_SECONDS * 0.8
    assert task['messages'][0]['content'] == 'Translated input'
