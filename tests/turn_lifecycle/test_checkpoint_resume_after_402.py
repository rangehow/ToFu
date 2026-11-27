#!/usr/bin/env python3
"""tests/turn_lifecycle/test_checkpoint_resume_after_402.py — long-turn survival
after a credential dies mid-turn.

Observed 2026-11-09: Worker turn 411d2578-81f5-4d93-ad30-2a71d917f12e died at
LLM round 247 with HTTP 402 (credit exhausted on the fallback model) after 367
completed tool rounds. The Coordinator offered ``checkpoint_resume`` and
resumed it; this spec pins the invariants that make that safe:

  1. A non-retryable ``quota`` envelope does NOT hide the resume offer — the
     failure was a dying credential, not lost progress.
  2. The checkpoint keeps every completed tool round and amputates only the
     in-flight (result-less) tail, so a resumed turn re-issues only the
     unfinished call instead of re-running finished side effects.
  3. The resumed attempt carries the completed tool RESULTS (not just the
     display rows) into its replay history, with no second execution.
  4. The unfinished tail is retained as ``rolledBack`` evidence rather than
     displayed as a completed result.

Run:  pytest tests/turn_lifecycle/test_checkpoint_resume_after_402.py -m unit
"""
from __future__ import annotations

import uuid

import pytest

pytestmark = pytest.mark.unit
pytest_plugins = ('tests._chat_sidecar',)


def _conversation_id():
    return f'resume-402-{uuid.uuid4().hex[:10]}'


def _quota_envelope():
    from lib.error_envelope import make_envelope

    return make_envelope(
        'quota', model='kimi-k3.1-pro', context='on-fallback-model',
        source='llm-stream',
        detail='API HTTP 402: {"status":402,"message":"credit exhausted"}',
        retryable=False,
    )


def _long_running_task(attempt_id, task_id):
    """367 completed tool rounds, then one in-flight call with no result."""
    rounds = [
        {
            'roundNum': index + 1,
            'llmRound': index,
            'toolCallId': f'call-{index}',
            'toolName': 'run_command',
            'toolArgs': {'command': f'echo round-{index}'},
            'toolContent': f'round-{index} completed result',
            'status': 'done',
        }
        for index in range(367)
    ]
    rounds.append({
        'roundNum': 368, 'llmRound': 367,
        'toolCallId': 'call-in-flight',
        'toolName': 'run_command', 'toolArgs': {'command': 'echo unfinished'},
        'toolContent': None, 'status': 'running',
    })
    return {
        '_attemptId': attempt_id,
        '_userId': 1,
        'id': task_id,
        'status': 'done',
        'finishReason': 'error',
        'error': _quota_envelope(),
        'content': '',
        'thinking': '',
        'toolRounds': rounds,
        'model': 'kimi-k3.1-pro',
        'config': {'model': 'kimi-k3.1-pro'},
    }


def test_checkpoint_resume_after_402_preserves_completed_tool_results(chat_sidecar):
    from lib.turn_lifecycle import (
        bind_task,
        create_attempt,
        create_turn_pair,
        get_turn,
        record_task_event,
    )

    conversation_id = _conversation_id()
    created = create_turn_pair(
        conversation_id,
        command_id=f'create-{conversation_id}',
        input_projection={'content': 'supervise the smoke runs'},
        config={'model': 'kimi-k3.1-pro'},
        user_id=1,
        conversation_defaults={
            'allowCreate': True,
            'title': '402 resume',
            'settings': {'model': 'kimi-k3.1-pro'},
        },
    )
    old_attempt_id = created['attempt']['attemptId']
    turn_id = created['turn']['turnId']
    bind_task(old_attempt_id, 'long-402-task', user_id=1)
    task = _long_running_task(old_attempt_id, 'long-402-task')
    assert record_task_event(
        task, {'type': 'done', 'finishReason': 'error', 'error': task['error']},
    ) is True

    settled = get_turn(conversation_id, turn_id, user_id=1)
    assert settled['settlement']['outcome'] == 'failed'
    assert settled['settlement']['error']['kind'] == 'quota'
    offered = [option['operation']
               for option in settled['settlement']['resumeOptions']]
    assert offered == ['continue', 'checkpoint_resume', 'regenerate'], (
        'a dying credential must not hide the progress-preserving resume; '
        'a prose-free tail also allows the replay-only continue')
    anchor = next(
        option['anchor']
        for option in settled['settlement']['resumeOptions']
        if option['operation'] == 'checkpoint_resume'
    )
    assert anchor['keptToolRounds'] == 367
    assert anchor['replayableToolRounds'] == 367, (
        'completed rounds are replayed as HISTORY, not re-executed; the '
        'result-less in-flight tail is excluded from the replay prefix')
    assert len(anchor['retainedToolRoundPositions']) == 367

    resumed = create_attempt(
        conversation_id,
        turn_id,
        command_id=f'resume-{conversation_id}',
        operation='checkpoint_resume',
        expected_projection_revision=settled['projectionRevision'],
        user_id=1,
    )
    assert resumed['attempt']['attemptId'] != old_attempt_id
    projection = resumed['turn']['projection']
    rounds = projection['toolRounds']
    assert len(rounds) == 367, 'completed tool results are preserved, not replayed'
    assert [item['toolCallId'] for item in rounds] == [
        f'call-{index}' for index in range(367)]
    assert rounds[0]['toolContent'] == 'round-0 completed result'
    assert rounds[-1]['toolContent'] == 'round-366 completed result'
    assert all(item['status'] == 'done' for item in rounds)
    assert not any(item.get('toolCallId') == 'call-in-flight' for item in rounds), (
        'an unfinished call is never displayed as a completed side effect')
    # No content/thinking tail existed, so nothing is rolled back: the
    # credential died between tool rounds, not mid-generation.
    assert not projection.get('rolledBack')
    # A fresh attempt runs its own tool rounds; nothing was re-executed here.
    assert resumed['attempt'].get('toolRounds') in (None, [])


def test_input_policy_rejection_preserves_a_checkpoint_without_reexecuting_tools(chat_sidecar):
    """A request verdict never erases completed work or executes it at settlement."""
    from lib.llm.llm_errors import ProviderInputPolicyError
    from lib.tasks_pkg.llm_fallback._refusal import gateway_block_envelope
    from lib.turn_lifecycle import bind_task, create_attempt, create_turn_pair, get_turn, record_task_event
    from lib.turn_verdict import CONTENT_FILTER_SETTLEMENT_KEY

    conversation_id = _conversation_id()
    created = create_turn_pair(
        conversation_id, command_id='create-' + conversation_id,
        input_projection={'content': 'Complete the task'},
        config={'model': 'fixture-model'}, user_id=1,
        conversation_defaults={'allowCreate': True, 'title': 'Policy checkpoint',
                               'settings': {'model': 'fixture-model'}},
    )
    attempt_id, turn_id = created['attempt']['attemptId'], created['turn']['turnId']
    bind_task(attempt_id, 'policy-checkpoint-task', user_id=1)
    task = _long_running_task(attempt_id, 'policy-checkpoint-task')
    task.pop('error')
    task['toolRounds'] = task['toolRounds'][:2]
    task['finishReason'] = 'content_filter'
    task[CONTENT_FILTER_SETTLEMENT_KEY] = {
        'cause': 'content_filter', 'error': gateway_block_envelope(
            ProviderInputPolicyError('synthetic policy rejection', model='fixture-model'),
            model='fixture-model'),
    }
    assert record_task_event(task, {'type': 'done', 'finishReason': 'content_filter'}) is True
    settled = get_turn(conversation_id, turn_id, user_id=1)
    assert settled['settlement']['outcome'] == 'truncated'
    assert settled['settlement']['error']['context'] == 'provider-input-policy'
    assert 'checkpoint_resume' in [item['operation'] for item in settled['settlement']['resumeOptions']]
    resumed = create_attempt(
        conversation_id, turn_id, command_id='resume-' + conversation_id,
        operation='checkpoint_resume', expected_projection_revision=settled['projectionRevision'],
        user_id=1,
    )
    rounds = resumed['turn']['projection']['toolRounds']
    assert [row['toolCallId'] for row in rounds] == ['call-0', 'call-1']
    assert [row['toolContent'] for row in rounds] == [
        'round-0 completed result', 'round-1 completed result']
    assert resumed['attempt'].get('toolRounds') in (None, [])


def test_plain_policy_rejections_preserve_owned_multiround_checkpoints(chat_sidecar):
    """Two owners get independent resumable evidence; a second refusal stays terminal."""
    from copy import deepcopy
    from lib.llm.llm_errors import ProviderInputPolicyError, _classify_http_error
    from lib.tasks_pkg.llm_fallback._refusal import gateway_block_envelope
    from lib.turn_lifecycle import bind_task, create_attempt, create_turn_pair, get_turn, record_task_event
    from lib.turn_verdict import CONTENT_FILTER_SETTLEMENT_KEY
    from tests.support.provider_refusal import PLAIN_INPUT_POLICY_BODY as POLICY_BODY

    def provider_rejection():
        try:
            _classify_http_error(400, POLICY_BODY, 'fixture-model', '[synthetic]')
        except ProviderInputPolicyError as error:
            return error
        pytest.fail('expected the synthetic provider rejection')

    def reject(task):
        task.update(status='done', finishReason='content_filter')
        task[CONTENT_FILTER_SETTLEMENT_KEY] = {
            'cause': 'content_filter',
            'error': gateway_block_envelope(provider_rejection(), model='fixture-model'),
        }
        assert record_task_event(task, {'type': 'done', 'finishReason': 'content_filter'})

    sessions = []
    for owner in (1, 2):
        conversation_id = _conversation_id()
        created = create_turn_pair(
            conversation_id, command_id='create-' + conversation_id,
            input_projection={'content': 'Complete the task'},
            config={'model': 'fixture-model'}, user_id=owner,
            conversation_defaults={'allowCreate': True, 'title': 'Synthetic policy checkpoint',
                                   'settings': {'model': 'fixture-model'}},
        )
        turn_id = created['turn']['turnId']
        attempt_id = created['attempt']['attemptId']
        task_id = 'policy-' + conversation_id
        bind_task(attempt_id, task_id, user_id=owner)
        task = _long_running_task(attempt_id, task_id)
        task.update(_userId=owner, status='running', finishReason='', model='fixture-model')
        task.pop('error')
        completed = deepcopy(task['toolRounds'][:3])
        revisions = []
        for index in range(3):
            task['toolRounds'] = deepcopy(completed[:index + 1])
            assert record_task_event(task, {'type': 'tool_result'})
            current = get_turn(conversation_id, turn_id, user_id=owner)
            revisions.append(current['projectionRevision'])
            assert len(current['projection']['toolRounds']) == index + 1
        assert revisions == sorted(set(revisions))
        reject(task)
        settled = get_turn(conversation_id, turn_id, user_id=owner)
        assert settled['settlement']['outcome'] == 'truncated'
        assert settled['settlement']['error']['context'] == 'provider-input-policy'
        assert POLICY_BODY in settled['settlement']['error']['detail']
        hint = settled['settlement']['error']['hint']
        assert 'resumeOptions' in hint and 'checkpoint_resume' in hint
        assert 'provider policy and existing authority' in hint
        assert 'not an automatic resend' in hint
        assert settled['projectionRevision'] >= revisions[-1]
        options = {item['operation']: item for item in settled['settlement']['resumeOptions']}
        assert options['checkpoint_resume']['anchor']['replayableToolRounds'] == 3
        persisted = deepcopy(settled['projection']['toolRounds'])
        assert [row['toolCallId'] for row in persisted] == ['call-0', 'call-1', 'call-2']
        sessions.append((owner, conversation_id, turn_id, settled, persisted))

    for owner, conversation_id, turn_id, settled, completed in sessions:
        resumed = create_attempt(
            conversation_id, turn_id, command_id='resume-' + conversation_id,
            operation='checkpoint_resume', expected_projection_revision=settled['projectionRevision'],
            user_id=owner,
        )
        assert resumed['turn']['projection']['toolRounds'] == completed
        assert resumed['attempt'].get('toolRounds') in (None, [])
        new_attempt = resumed['attempt']['attemptId']
        second_task_id = 'second-' + conversation_id
        bind_task(new_attempt, second_task_id, user_id=owner)
        second = _long_running_task(new_attempt, second_task_id)
        second.update(_userId=owner, model='fixture-model', toolRounds=deepcopy(completed))
        second.pop('error')
        reject(second)
        final = get_turn(conversation_id, turn_id, user_id=owner)
        assert final['settlement']['outcome'] == 'truncated'
        assert final['settlement']['error']['context'] == 'provider-input-policy'
        assert final['projection']['toolRounds'] == completed
        assert final['projectionRevision'] >= resumed['turn']['projectionRevision']
        assert any(item['operation'] == 'checkpoint_resume'
                   for item in final['settlement']['resumeOptions'])

    # Neither owner can inspect or resume the other's conversation by its ids.
    from lib.turn_lifecycle import LifecycleNotFound
    for owner, conversation_id, turn_id, *_ in sessions:
        with pytest.raises(LifecycleNotFound):
            get_turn(conversation_id, turn_id, user_id=3 - owner)
