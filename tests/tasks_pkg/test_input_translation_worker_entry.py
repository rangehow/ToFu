"""The accepted attempt translates its human input at worker entry.

The HTTP command already returned with the authored text (see
``test_command_input_translation_async``). This owner spec covers the worker
side: translation happens before the runner reads the model view, the verdict
is durable (success or failure), the model view carries the translation, and
command failures never fail the Turn.
"""

from __future__ import annotations

import threading

import pytest

CONV = 'conv-input-translation-worker-entry'
SEPARATOR = '\n\n' + '═' * 50
TRANSLATION_OWED = '_deferredInputTranslation'


@pytest.fixture()
def conversation_authority(flask_client):
    from tests._seed import delete_conversation, seed_conversation

    delete_conversation(CONV, user_id=1)
    seed_conversation(CONV, user_id=1, title='worker-entry translation')
    try:
        yield
    finally:
        from lib.runtime.runtime_state_store import reset_for_test
        delete_conversation(CONV, user_id=1)
        reset_for_test()


def _create_pair(flask_client, monkeypatch, text='原文'):
    from tests.support.conversation_workers import observe_admissions

    observe_admissions(monkeypatch)
    response = flask_client.post(f'/api/v4/conversations/{CONV}/turns', json={
        'commandId': 'cmd-worker-entry',
        'message': {'text': text},
        'config': {'model': 'gpt-4o', 'autoTranslate': True},
    })
    assert response.status_code == 200, response.get_json()
    body = response.get_json()
    return body['submittedTurn']['turnId'], body['turn']['turnId']


def _task(input_turn_id, output_turn_id, content):
    return {
        'id': 'task-worker-entry',
        'convId': CONV,
        '_turnId': output_turn_id,
        '_userId': 1,
        'messages': [
            {'role': 'system', 'content': 'rules'},
            {'role': 'user', 'content': content, '_turnId': input_turn_id},
        ],
        'lastUserQuery': '',
        'config': {'model': 'gpt-4o', 'autoTranslate': True,
                   TRANSLATION_OWED: True},
    }


@pytest.mark.api
@pytest.mark.auth_mode('open')
def test_worker_entry_prepares_the_input_before_the_runner(monkeypatch):
    from lib.tasks_pkg import spawn

    order = []
    monkeypatch.setattr(
        spawn, '_mark_worker_started', lambda task, started, lock: True)
    monkeypatch.setattr(spawn, '_settle_unscheduled_workspace', lambda task: None)
    monkeypatch.setattr(
        'lib.tasks_pkg.input_translation.prepare_accepted_input',
        lambda task: order.append(('translate', task['id'])))
    run = spawn._owned_task_callable(
        lambda task: order.append(('runner', task['id'])),
        {'id': 'task-hook'}, threading.Event(), threading.Lock())

    assert run() is None
    assert order == [('translate', 'task-hook'), ('runner', 'task-hook')]


@pytest.mark.api
@pytest.mark.auth_mode('open')
def test_worker_entry_translates_the_input_before_the_runner(
        flask_client, conversation_authority, monkeypatch):
    import lib.chat.turn_builder as turn_builder
    from lib.tasks_pkg.input_translation import prepare_accepted_input
    from lib.turn_lifecycle import get_turn

    input_turn_id, output_turn_id = _create_pair(flask_client, monkeypatch)
    monkeypatch.setattr(
        turn_builder, 'auto_translate_user',
        lambda text, config, *, user_id, conv_id: (
            'Translated input', text, 'translator-model', None))
    task = _task(input_turn_id, output_turn_id, '原文')

    prepare_accepted_input(task)

    turn = get_turn(CONV, input_turn_id, user_id=1)
    projection = turn['projection']
    assert projection['content'] == 'Translated input'
    assert projection['originalContent'] == '原文'
    assert projection['translation']['status'] == 'completed'
    assert projection['translation']['model'] == 'translator-model'
    assert task['messages'][-1]['content'] == 'Translated input'
    assert task['lastUserQuery'] == 'Translated input'


@pytest.mark.api
@pytest.mark.auth_mode('open')
def test_worker_entry_keeps_authored_text_and_records_a_visible_failure(
        flask_client, conversation_authority, monkeypatch):
    import lib.chat.turn_builder as turn_builder
    from lib.tasks_pkg.input_translation import prepare_accepted_input
    from lib.turn_lifecycle import get_turn

    input_turn_id, output_turn_id = _create_pair(flask_client, monkeypatch)
    monkeypatch.setattr(
        turn_builder, 'auto_translate_user',
        lambda text, config, *, user_id, conv_id: (text, None, None, 'timed_out'))
    task = _task(input_turn_id, output_turn_id, '原文')

    prepare_accepted_input(task)

    turn = get_turn(CONV, input_turn_id, user_id=1)
    projection = turn['projection']
    assert projection['content'] == '原文'
    # The send-path failure verdict is ``sendFailure`` (the frontend's
    # ``translation.failed`` predicate), not the assistant-reply ``status``.
    assert projection['translation']['sendFailure']['reason'] == 'timed_out'
    assert task['messages'][-1]['content'] == '原文'


@pytest.mark.api
@pytest.mark.auth_mode('open')
def test_worker_entry_rewrites_only_the_authored_span(
        flask_client, conversation_authority, monkeypatch):
    import lib.chat.turn_builder as turn_builder
    from lib.tasks_pkg.input_translation import prepare_accepted_input

    input_turn_id, output_turn_id = _create_pair(flask_client, monkeypatch)
    monkeypatch.setattr(
        turn_builder, 'auto_translate_user',
        lambda text, config, *, user_id, conv_id: (
            'Translated', '原文', 'translator-model', None))
    quote = '[引用]\n原文\n[/引用]\n\n'
    document = SEPARATOR + '\nPDF Document: a.pdf\n原文'
    task = _task(input_turn_id, output_turn_id, quote + '原文' + document)

    prepare_accepted_input(task)

    assert task['messages'][-1]['content'] == quote + 'Translated' + document
    assert task['lastUserQuery'] == (quote + 'Translated' + document)[:500]


@pytest.mark.api
@pytest.mark.auth_mode('open')
def test_worker_entry_reuses_a_settled_verdict_without_translating_again(
        flask_client, conversation_authority, monkeypatch):
    import lib.chat.turn_builder as turn_builder
    from lib.tasks_pkg.input_translation import prepare_accepted_input

    input_turn_id, output_turn_id = _create_pair(flask_client, monkeypatch)
    monkeypatch.setattr(
        turn_builder, 'auto_translate_user',
        lambda *args, **kwargs: pytest.fail('a settled verdict was translated again'))
    # The API pair persisted authored text; settle it as if a prior attempt had
    # already translated it.
    from lib.translate.commit import record_input_translation_verdict

    record_input_translation_verdict(
        CONV, input_turn_id, authored_text='原文',
        translated_text='Translated', model='translator-model', user_id=1)
    task = _task(input_turn_id, output_turn_id, 'Translated')

    prepare_accepted_input(task)

    assert task['messages'][-1]['content'] == 'Translated'


@pytest.mark.api
@pytest.mark.auth_mode('open')
def test_input_verdict_first_wins_and_never_overwrites_an_edited_input(
        flask_client, conversation_authority, monkeypatch):
    from lib.translate.commit import record_input_translation_verdict
    from lib.turn_lifecycle import get_turn, update_turn_projection

    input_turn_id, _output_turn_id = _create_pair(flask_client, monkeypatch)
    first = record_input_translation_verdict(
        CONV, input_turn_id, authored_text='原文',
        translated_text='Translated', model='model-x', user_id=1)
    assert first['projection']['content'] == 'Translated'
    assert first['projection']['originalContent'] == '原文'

    for late in ({'translated_text': 'Other'}, {'failure_reason': 'timed_out'}):
        assert record_input_translation_verdict(
            CONV, input_turn_id, authored_text='原文', user_id=1, **late) == first

    edited = update_turn_projection(
        CONV, input_turn_id,
        projection={**first['projection'], 'content': '改过的请求'},
        expected_projection_revision=first['projectionRevision'],
        user_id=1)['turn']
    assert record_input_translation_verdict(
        CONV, input_turn_id, authored_text='原文',
        translated_text='Stale', user_id=1) == edited
    assert get_turn(CONV, input_turn_id, user_id=1)['projection']['content'] == '改过的请求'


@pytest.mark.unit
def test_rewrite_locates_the_input_after_steers_and_multimodal_text():
    from lib.tasks_pkg.input_translation import _carry

    image = {'type': 'image_url', 'image_url': {'url': 'data:image/png;base64,AA'}}
    task = {
        'id': 'task-multimodal',
        'messages': [
            {'role': 'user', 'content': [image, {'type': 'text', 'text': '原文'}],
             '_turnId': 'input'},
            {'role': 'user', 'content': '新的指示', '_containsHumanSteer': True},
            {'role': 'user', '_isMeta': True, 'content': 'context'},
        ],
        'lastUserQuery': '',
    }

    _carry(task, 'input', '<nt>原文</nt>', '<nt>原文</nt> kept')

    assert task['messages'][0]['content'] == [image, {'type': 'text', 'text': '原文 kept'}]
    assert task['messages'][1]['content'] == '新的指示'
    assert task['lastUserQuery'] == '原文 kept'


@pytest.mark.unit
def test_missing_input_in_the_model_view_keeps_it_and_reports(caplog):
    from lib.tasks_pkg.input_translation import _carry

    task = {'id': 'task-redacted', 'messages': [
        {'role': 'user', 'content': '[REDACTED BY HOOK]', '_turnId': 'input'}],
        'lastUserQuery': ''}

    with caplog.at_level('WARNING'):
        _carry(task, 'input', '原文', 'Translated')

    assert task['messages'][0]['content'] == '[REDACTED BY HOOK]'
    assert 'translated input not found' in caplog.text
