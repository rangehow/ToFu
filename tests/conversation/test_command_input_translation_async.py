"""The turn command persists authored input; its attempt translates before use.

Owner rule 2026-11-26: a slow translator must never hold the browser's send
command. The command acknowledges authored text at once; the accepted
attempt's worker translates it before its first model request, so the model
still reads a stable translated prefix and later Turns see the settled
projection. The same owner rule covers a coordinator steer (delivered while a
reply runs): the send command only commits/enqueues it, and the running Turn
translates at its injection boundary.
"""

import pytest

from lib.conversation_sync import runtime

CONV = 'conv-command-input-translation-async'


@pytest.mark.unit
def test_turn_command_persists_the_authored_input(monkeypatch):
    seen = {}

    def build(payload, config, *, user_id, conv_id=None, translate_input=True):
        seen.update(translate_input=translate_input, user_id=user_id,
                    conv_id=conv_id, payload=payload)
        return {'content': payload['text']}

    monkeypatch.setattr(
        'lib.chat.turn_builder.build_user_msg_from_payload', build)

    built = runtime._build_user_message(
        {'text': '原文'}, {'autoTranslate': True}, 'conv-1', 7)

    assert built == {'content': '原文'}
    assert seen['translate_input'] is False
    assert (seen['user_id'], seen['conv_id']) == (7, 'conv-1')


@pytest.mark.unit
def test_turn_command_never_calls_the_translator(monkeypatch):
    def forbid(*_args, **_kwargs):
        raise AssertionError('the turn command waited on a translator')

    monkeypatch.setattr('lib.chat.turn_builder.auto_translate_user', forbid)

    built = runtime._build_user_message(
        {'text': '请帮我修复这个问题'},
        {'autoTranslate': True, 'translateSourceLang': 'zh'},
        CONV, 1)

    assert built['content'] == '请帮我修复这个问题'
    assert 'originalContent' not in built


@pytest.fixture()
def conversation_authority(flask_client):
    from tests._seed import delete_conversation, seed_conversation

    delete_conversation(CONV, user_id=1)
    seed_conversation(CONV, user_id=1, title='async input translation')
    try:
        yield
    finally:
        from lib.runtime.runtime_state_store import reset_for_test
        delete_conversation(CONV, user_id=1)
        reset_for_test()


@pytest.mark.api
@pytest.mark.auth_mode('open')
def test_post_turns_persists_authored_text_without_waiting_on_translation(
        flask_client, conversation_authority, monkeypatch):
    import lib.chat.turn_builder as turn_builder
    from tests.support.conversation_workers import observe_admissions
    from lib.turn_lifecycle import list_turns

    monkeypatch.setattr(
        turn_builder, 'auto_translate_user',
        lambda *args, **kwargs: pytest.fail('the turn command waited on a translator'))
    admissions = observe_admissions(monkeypatch)

    response = flask_client.post(f'/api/v4/conversations/{CONV}/turns', json={
        'commandId': 'cmd-async-input',
        'message': {'text': '请帮我修复这个问题'},
        'config': {'model': 'gpt-4o', 'autoTranslate': True},
    })

    assert response.status_code == 200, response.get_json()
    from lib.conversation_sync.dispatch_contract import (
        DEFERRED_INPUT_TRANSLATION_CONFIG_KEY,
    )
    assert admissions[0]['config'][DEFERRED_INPUT_TRANSLATION_CONFIG_KEY] is True
    authored = [turn for turn in list_turns(CONV, user_id=1)['turns']
                if turn['actor'] == 'human']
    assert authored[0]['projection']['content'] == '请帮我修复这个问题'
    assert 'originalContent' not in authored[0]['projection']
    assert '_translateFailed' not in authored[0]['projection']


@pytest.mark.api
@pytest.mark.auth_mode('open')
def test_client_cannot_assign_a_translation_obligation(
        flask_client, conversation_authority, monkeypatch):
    from lib.conversation_sync.dispatch_contract import (
        DEFERRED_INPUT_TRANSLATION_CONFIG_KEY,
    )
    from tests.support.conversation_workers import observe_admissions

    admissions = observe_admissions(monkeypatch)
    response = flask_client.post(f'/api/v4/conversations/{CONV}/turns', json={
        'commandId': 'cmd-forged-translation',
        'message': {'text': 'hello'},
        'config': {'model': 'gpt-4o',
                   DEFERRED_INPUT_TRANSLATION_CONFIG_KEY: True},
    })

    assert response.status_code == 200, response.get_json()
    assert DEFERRED_INPUT_TRANSLATION_CONFIG_KEY not in admissions[0]['config']
