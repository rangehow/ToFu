"""Batch progress crosses the ordinary chat event and durable projection path."""
import json
import os

import pytest

from lib.agent_core.events import EventType, build_event
from lib.conversation_sync.repository import SidecarConversationSyncRepository
from lib.conversation_sync.service import ConversationSyncService
from lib.tasks_pkg import event_delivery
from lib.tasks_pkg.manager import _events as manager
from tests.turn_lifecycle.test_task_event_delivery import _discard, _task
from tests.turn_lifecycle.test_turn_event_carried_task_event import _stored_event

pytest_plugins = ('tests.turn_lifecycle.test_task_event_delivery',)
pytestmark = pytest.mark.unit


def _service(storage):
    return ConversationSyncService(SidecarConversationSyncRepository(
        client_factory=lambda write=False: storage.client))


def _assert_batch_rendered(round_, expected_counter=None, expected_failed=None):
    """Feed the real snapshot row into the standard turn-native rich slot.

    ``None`` asserts the terminal state: the live pill and failure chip are
    gone once the tool result settles the round.
    """
    from tests._jsdom import JS_DIR, run_harness
    script = r'''
const { setup } = require(process.env.JSDOM_HARNESS);
const { document, check, report } = setup({
  root: process.argv[3],
  html: '<!DOCTYPE html><body><div id="chatInner"></div></body>',
  targets: [process.argv[4], process.argv[2], process.argv[5]],
  globals: { _convRenderFingerprint: () => 0, conversations: [], activeStreams: new Map() },
});
const round = __ROUND__;
const node = document.createElement('div');
node.innerHTML = _renderToolSlot(round, [round]);
const pill = node.querySelector('.ptool-batch-progress');
const failure = node.querySelector('.ptool-batch-failed');
check('counter', __COUNTER__ === null ? !pill : pill?.textContent.includes(__COUNTER__));
check('failure', __FAILED__ === null ? !failure : failure?.textContent.includes(__FAILED__));
report();
'''.replace('__ROUND__', json.dumps(round_)).replace(
        '__COUNTER__', json.dumps(expected_counter)).replace('__FAILED__', json.dumps(expected_failed))
    run_harness(
        target_js=os.path.join(JS_DIR, 'ui', 'tool_rounds.js'), body_js=script,
        extra_targets=[os.path.join(JS_DIR, 'ui', 'streaming_swarm_panel.js'),
                       os.path.join(JS_DIR, 'ui', 'tool_rounds_rich.js')],
        expect_pass=2, label='batch progress standard tool slot')


def test_item_event_reaches_live_chat_snapshot_and_renderer(turn_service, storage, owner):
    created, task = _task(turn_service, storage, 'batch-progress')
    task['toolRounds'] = [{
        'roundNum': 1, 'toolCallId': 'call-a', 'toolName': 'web_search',
        'query': 'three searches', 'status': 'searching',
    }]
    try:
        manager.append_event(task, build_event(
            EventType.TOOL_START, roundNum=1, toolCallId='call-a',
            toolName='web_search', query='three searches'))
        event_delivery.flush_task_events(task)
        before = _service(storage).snapshot(task['convId'], 1)
        manager.append_event(task, build_event(
            EventType.TOOL_PROGRESS, roundNum=1, toolCallId='call-a',
            toolName='web_search', batchItem='synthetic-a', batchDone=1,
            batchTotal=3, batchOk=False))
        event_delivery.flush_task_events(task)
        raw = _stored_event(storage, task['id'], 1)['event']
        assert (raw['batchDone'], raw['batchTotal'], raw['batchOk']) == (1, 3, False)
        turn = turn_service.get_turn(task['convId'], created['turn']['turnId'], user_id=1)
        row = turn['projection']['toolRounds'][0]
        snapshot = _service(storage).snapshot(task['convId'], 1)
        browser_row = next(t for t in snapshot['turns'] if t['turnId'] == task['_turnId'])['projection']['toolRounds'][0]
        assert row == browser_row
        observed = (row.get('_batchDone'), row.get('_batchTotal'), row.get('_batchFailed'))
        assert observed == (1, 3, 1), f'raw frame 1/3 failed; projection counts {observed}'
        _assert_batch_rendered(browser_row, '1/3', '1 failed')

        # The counter keeps advancing while the batch is live; the one failed
        # ordinal stays counted as later items settle.
        manager.append_event(task, build_event(
            EventType.TOOL_PROGRESS, roundNum=1, toolCallId='call-a',
            toolName='web_search', batchItem='synthetic-b', batchDone=3,
            batchTotal=3, batchOk=True))
        event_delivery.flush_task_events(task)
        live = _service(storage).snapshot(task['convId'], 1)
        live_row = next(t for t in live['turns']
                        if t['turnId'] == task['_turnId'])['projection']['toolRounds'][0]
        assert (live_row['_batchDone'], live_row['_batchTotal'],
                live_row['_batchFailed']) == (3, 3, 1)
        _assert_batch_rendered(live_row, '3/3', '1 failed')

        # The terminal tool result owns the final row state and closes the
        # live counter instead of leaving a stale 3/3 pill behind.
        task['toolRounds'][0].update(status='done', results=[{'title': 'synthetic final'}])
        manager.append_event(task, build_event(
            EventType.TOOL_RESULT, roundNum=1, toolCallId='call-a',
            toolName='web_search', query='three searches',
            results=[{'title': 'synthetic final'}], status='done'))
        event_delivery.flush_task_events(task)
        settled = _service(storage).snapshot(task['convId'], 1)
        settled_row = next(t for t in settled['turns']
                           if t['turnId'] == task['_turnId'])['projection']['toolRounds'][0]
        assert settled_row['status'] == 'done'
        assert (settled_row['_batchDone'], settled_row['_batchTotal'],
                settled_row['_batchFailed']) == (3, 3, 1)
        _assert_batch_rendered(settled_row, None, None)

        # A late item receipt after settlement must not reopen the counter.
        manager.append_event(task, build_event(
            EventType.TOOL_PROGRESS, roundNum=1, toolCallId='call-a',
            toolName='web_search', batchItem='synthetic-late', batchDone=3,
            batchTotal=3, batchOk=False))
        event_delivery.flush_task_events(task)
        late = _service(storage).snapshot(task['convId'], 1)
        late_row = next(t for t in late['turns']
                        if t['turnId'] == task['_turnId'])['projection']['toolRounds'][0]
        assert late_row['status'] == 'done'
        assert (late_row['_batchDone'], late_row['_batchFailed']) == (3, 1)
        _assert_batch_rendered(late_row, None, None)

        replay = _service(storage).changes(
            task['convId'], 1,
            after=_service(storage).position_from_cursor(task['convId'], 1, before['cursor']),
            diagnostic_payload='none')
        assert replay['events']
    finally:
        _discard(task)


def _progress(ordinal, total, *, call='call-a', round_num=1, ok=None, item='synthetic-private-item'):
    fields = dict(roundNum=round_num, toolCallId=call, toolName='web_search',
                  detail=f'{ordinal}/{total} · {item}', batchItem=item,
                  batchDone=ordinal, batchTotal=total)
    if ok is not None:
        fields['batchOk'] = ok
    return build_event(EventType.TOOL_PROGRESS, **fields)


def _project(task, previous, event):
    from lib.turn_lifecycle import _task_projection
    return _task_projection(task, previous, event)


def _rows(projection):
    return projection['toolRounds']


def test_projection_uses_scoped_ordinals_not_items_and_never_regresses():
    task = {
        'id': 'task-a', '_attemptId': 'attempt-a', 'status': 'running',
        'content': '', 'thinking': '', 'config': {},
        'toolRounds': [
            {'roundNum': 1, 'toolCallId': 'call-a', 'status': 'searching'},
            {'roundNum': 1, 'toolCallId': 'call-b', 'status': 'searching'},
        ],
    }
    projection = _project(task, {}, build_event(EventType.ROUND_START, roundNum=1))
    for event in (
        _progress(3, 5, ok=True), _progress(1, 5, ok=False),
        _progress(1, 5, ok=False), _progress(2, 5, ok=False),
        _progress(1, 7, ok=False),  # conflicting total is not a new batch
        _progress(1, 2, call='call-b', ok=False),
        _progress(4, 5),  # legacy absence of batchOk is not success or failure
    ):
        projection = _project(task, projection, event)
    first, second = _rows(projection)
    assert (first['_batchDone'], first['_batchTotal'], first['_batchFailed']) == (4, 5, 2)
    assert (second['_batchDone'], second['_batchTotal'], second['_batchFailed']) == (1, 2, 1)
    assert 'synthetic-private-item' not in json.dumps(projection)
    # A future structural fold receives the executor's unchanged source rows.
    projection = _project(task, projection, build_event(EventType.ROUND_START, roundNum=2))
    assert (_rows(projection)[0]['_batchDone'], _rows(projection)[0]['_batchFailed']) == (4, 2)
    task['toolRounds'][0]['status'] = 'done'
    projection = _project(task, projection, build_event(EventType.ROUND_START, roundNum=3))
    settled = _rows(projection)[0]
    assert (settled['_batchDone'], settled['_batchFailed']) == (4, 2)
    assert '_batchFailedOrdinals' not in settled
    projection = _project(task, projection, _progress(5, 5, ok=False))
    assert (_rows(projection)[0]['_batchDone'], _rows(projection)[0]['_batchFailed']) == (4, 2)


def test_projection_requires_unambiguous_identity_and_no_legacy_outcome_inference():
    task = {
        'id': 'task-a', '_attemptId': 'attempt-a', 'status': 'running',
        'content': '', 'thinking': '', 'config': {},
        '_checkpointToolRounds': [{
            'roundNum': 1, 'toolCallId': 'call-a', 'attemptId': 'attempt-old',
            'taskId': 'task-old', 'status': 'searching', '_batchTotal': 8, '_batchDone': 6,
        }],
        'toolRounds': [{'roundNum': 1, 'toolCallId': 'call-a', 'status': 'searching'}],
    }
    projection = _project(task, {}, _progress(1, 3))
    old, current = _rows(projection)
    assert (old['_batchDone'], old['_batchTotal']) == (6, 8)
    assert (current['_batchDone'], current['_batchTotal']) == (1, 3)
    assert '_batchFailed' not in current
    foreign = _progress(2, 3, ok=False)
    foreign['attemptId'] = 'attempt-old'
    projection = _project(task, projection, foreign)
    assert '_batchFailed' not in _rows(projection)[1]
    task['toolRounds'].append({'roundNum': 1, 'toolCallId': 'other', 'status': 'searching'})
    ambiguous = _progress(2, 3, call='', ok=False)
    projection = _project(task, projection, ambiguous)
    assert all('_batchFailed' not in row for row in _rows(projection))
    task['aborted'] = True
    projection = _project(task, projection, _progress(2, 3, ok=False))
    assert _rows(projection)[1]['_batchDone'] == 1
    assert '_batchFailed' not in _rows(projection)[1]


def _sse_read(service, monkeypatch, conversation, cursor, count, *, header=False):
    """Read exact committed frames from the real chat SSE route, then disconnect."""
    import asyncio
    from urllib.parse import urlencode
    from quart import Quart, g
    from lib.api_keys import local_admin_context
    from lib.conversation_sync.broker import ConversationWakeBroker
    from routes import conversation_sync_v3 as routes

    broker = ConversationWakeBroker(owner_history_capacity=16)
    monkeypatch.setattr(routes, '_service', service)
    monkeypatch.setattr(routes, 'broker', broker)
    monkeypatch.setattr(routes, 'sse_response', lambda body, **kwargs: body)
    query = {'diagnosticPayload': 'none', 'after': cursor, 'cursorSource': 'snapshot'}
    headers = {'Last-Event-ID': cursor} if header else {}
    app = Quart(__name__)

    async def read():
        async with app.test_request_context(
                '/api/v4/conversations/' + conversation + '/events?' + urlencode(query),
                headers=headers):
            g.auth_ctx = local_admin_context()
            g.auth_ctx.user_id = 1
            g.rate_decision = None
            stream = await routes.conversation_sync_events(conversation)
            try:
                frames = [await asyncio.wait_for(anext(stream), 10) for _ in range(count)]
            finally:
                await stream.aclose()
        assert broker.snapshot()['active'] == 0
        parsed = []
        for frame in frames:
            fields = dict(line.split(': ', 1) for line in frame.strip().split('\n'))
            parsed.append((fields['id'], fields['event'], json.loads(fields['data'])))
        return parsed

    return asyncio.run(read())


def test_live_sse_cursor_reconnect_and_stop_preserve_batch_evidence(
        turn_service, storage, owner, monkeypatch):
    from lib.conversation_sync.service import ConversationSyncNotFound
    from lib.storage.errors import StorageError
    from lib.turn_projection_patch import apply_projection_patch
    from tests.turn_lifecycle.test_task_event_batch_delivery import SlowTurnAuthority

    created, task = _task(turn_service, storage, 'batch-reconnect')
    task['toolRounds'] = [{
        'roundNum': 1, 'toolCallId': 'call-a', 'toolName': 'web_search',
        'query': 'three searches', 'status': 'searching',
    }]
    try:
        manager.append_event(task, build_event(
            EventType.TOOL_START, roundNum=1, toolCallId='call-a',
            toolName='web_search', query='three searches'))
        event_delivery.flush_task_events(task)
        service = _service(storage)
        before = service.snapshot(task['convId'], 1)
        initial = next(t for t in before['turns'] if t['turnId'] == task['_turnId'])
        with pytest.raises((ConversationSyncNotFound, StorageError)) as denied:
            service.snapshot(task['convId'], 2)
        if isinstance(denied.value, StorageError):
            assert denied.value.code == 'database_forbidden'
            assert denied.value.message == 'authority_scope_mismatch'
        with pytest.raises(ValueError):
            service.position_from_cursor(task['convId'], 2, before['cursor'])

        # Hold the first commit so the real FIFO records the subsequent
        # structural progress frames through its record_batch path.
        authority = SlowTurnAuthority(storage, monkeypatch, hold='before_commit')
        try:
            manager.append_event(task, _progress(3, 3, ok=True))
            assert authority.held.wait(10)
            for event in (_progress(1, 3, ok=False), _progress(1, 3, ok=False),
                          _progress(2, 3, ok=False)):
                manager.append_event(task, event)
        finally:
            authority.release.set()
        event_delivery.flush_task_events(task)
        assert authority.commands('turn.event.record_batch')
        first = _sse_read(service, monkeypatch, task['convId'], before['cursor'], 1)
        rest = _sse_read(service, monkeypatch, task['convId'], first[0][0], 3, header=True)
        frames = first + rest
        assert [kind for _, kind, _ in frames] == ['attempt.event'] * 4
        projection = initial['projection']
        for _, _, change in frames:
            payload = change['payload']['event']['payload']
            assert 'event' not in payload  # standard lightweight browser replay
            projection = apply_projection_patch(projection, payload['projectionPatch'])
        fresh = service.snapshot(task['convId'], 1)
        live = next(t for t in fresh['turns'] if t['turnId'] == task['_turnId'])
        assert projection == live['projection']
        row = projection['toolRounds'][0]
        assert (row['_batchDone'], row['_batchTotal'], row['_batchFailed']) == (3, 3, 2)
        _assert_batch_rendered(row, '3/3', '2 failed')
        assert 'synthetic-private-item' not in json.dumps(projection)

        # The real Stop command ACK signals the registered live task before
        # settlement. A callback arriving in this window cannot add progress.
        stop = turn_service.abort_attempt(task['_attemptId'], user_id=1, withdraw_dispatch=False)
        assert stop['status'] == 'abort_signaled' and task.get('aborted')
        assert task['status'] == 'running'
        with pytest.raises(event_delivery.EventDeliveryCancelled):
            manager.append_event(task, _progress(3, 3, ok=False))
        event_delivery.flush_task_events(task)
        stopped = turn_service.get_turn(task['convId'], created['turn']['turnId'], user_id=1)
        assert stopped['projection'] == live['projection']
        task.update(status='aborted', finishReason='aborted', streamState='client_aborted')
        manager.append_event(task, build_event(
            EventType.ABORTED, status='aborted', finishReason='aborted'))
        settled = turn_service.get_turn(task['convId'], created['turn']['turnId'], user_id=1)
        assert settled['status'] == 'interrupted'
        assert '_batchFailedOrdinals' not in settled['projection']['toolRounds'][0]
        assert turn_service.record_task_event(task, _progress(3, 3, ok=False)) is False
        after = turn_service.get_turn(task['convId'], created['turn']['turnId'], user_id=1)
        assert after['projection'] == settled['projection']
    finally:
        _discard(task)


def test_many_out_of_order_failures_use_one_budgeted_patch_and_release_on_settlement():
    import orjson
    from lib.task_replay.persistence_projection import tool_round_payload_chars
    from lib.turn_lifecycle import _merge_batch_progress
    from lib.turn_projection_patch import build_projection_patch

    count = 20_000
    ordinals = list(range(2, count * 2 + 1, 2))
    encoded = orjson.dumps(ordinals).decode('ascii')
    row = {'roundNum': 1, 'toolCallId': 'call-a', 'attemptId': 'attempt-a',
           'taskId': 'task-a', 'status': 'searching', '_batchTotal': count * 2,
           '_batchDone': count * 2, '_batchFailed': count,
           '_batchFailedOrdinals': encoded}
    task = {'id': 'task-a', '_attemptId': 'attempt-a'}
    updated, = _merge_batch_progress([row], [row], task, _progress(1, count * 2, ok=False))
    assert updated['_batchFailed'] == count + 1
    assert orjson.loads(updated['_batchFailedOrdinals']) == [1, *ordinals]
    assert tool_round_payload_chars(updated) >= len(updated['_batchFailedOrdinals'])
    patch = build_projection_patch({'toolRounds': [row]}, {'toolRounds': [updated]},
                                   base_revision=1, target_revision=2)
    ordinal_ops = [op for op in patch['operations']
                   if '_batchFailedOrdinals' in op.get('path', [])]
    assert len(ordinal_ops) == 1 and ordinal_ops[0]['op'] == 'set'
    finished = {**row, 'status': 'done'}
    settled, = _merge_batch_progress([finished], [updated], task, {'type': 'tool_result'})
    assert settled['_batchFailed'] == count + 1 and '_batchFailedOrdinals' not in settled


def test_batch_item_survives_existing_oversize_probe_circuit(turn_service, storage, owner):
    created, task = _task(turn_service, storage, 'batch-circuit')
    task['toolRounds'] = [{'roundNum': 1, 'toolCallId': 'call-a',
                           'toolName': 'web_search', 'query': 'three searches',
                           'status': 'searching'}]
    try:
        manager.append_event(task, build_event(EventType.TOOL_START, roundNum=1,
                             toolCallId='call-a', toolName='web_search', query='three searches'))
        event_delivery.flush_task_events(task)
        task['_turnProjectionOversizeRetryAt'] = float('inf')
        manager.append_event(task, _progress(1, 3, ok=False))
        event_delivery.flush_task_events(task)
        turn = turn_service.get_turn(task['convId'], created['turn']['turnId'], user_id=1)
        row = turn['projection']['toolRounds'][0]
        assert (row.get('_batchDone'), row.get('_batchTotal'), row.get('_batchFailed')) == (1, 3, 1)
    finally:
        _discard(task)


def test_same_call_and_round_in_two_conversations_are_independent(turn_service, storage, owner):
    created_a, task_a = _task(turn_service, storage, 'batch-scope-a')
    created_b, task_b = _task(turn_service, storage, 'batch-scope-b')
    try:
        for task in (task_a, task_b):
            task['toolRounds'] = [{'roundNum': 1, 'toolCallId': 'call-a',
                                   'toolName': 'web_search', 'query': 'synthetic',
                                   'status': 'searching'}]
            manager.append_event(task, build_event(EventType.TOOL_START, roundNum=1,
                                 toolCallId='call-a', toolName='web_search', query='synthetic'))
            event_delivery.flush_task_events(task)
        manager.append_event(task_a, _progress(1, 3, ok=False))
        manager.append_event(task_b, _progress(2, 5, ok=True))
        event_delivery.flush_task_events(task_a)
        event_delivery.flush_task_events(task_b)
        a = turn_service.get_turn(task_a['convId'], created_a['turn']['turnId'], user_id=1)
        b = turn_service.get_turn(task_b['convId'], created_b['turn']['turnId'], user_id=1)
        a, b = a['projection']['toolRounds'][0], b['projection']['toolRounds'][0]
        assert (a['_batchDone'], a['_batchTotal'], a['_batchFailed']) == (1, 3, 1)
        assert (b['_batchDone'], b['_batchTotal']) == (2, 5)
        assert '_batchFailed' not in b
        with pytest.raises(ValueError):
            _service(storage).position_from_cursor(
                task_b['convId'], 1, _service(storage).snapshot(task_a['convId'], 1)['cursor'])
    finally:
        _discard(task_a)
        _discard(task_b)


def test_storage_frame_refusal_does_not_acknowledge_a_text_only_batch_projection(
        turn_service, storage, owner, monkeypatch):
    from lib.storage.errors import StorageError
    created, task = _task(turn_service, storage, 'batch-frame-refusal')
    task['toolRounds'] = [{'roundNum': 1, 'toolCallId': 'call-a', 'toolName': 'web_search',
                           'query': 'synthetic', 'status': 'searching'}]
    try:
        manager.append_event(task, build_event(EventType.TOOL_START, roundNum=1,
                             toolCallId='call-a', toolName='web_search', query='synthetic'))
        event_delivery.flush_task_events(task)
        before = turn_service.get_turn(task['convId'], created['turn']['turnId'], user_id=1)
        original = storage.client.command
        calls = []

        def refuse(operation, payload, *args, **kwargs):
            if operation == 'turn.event.record':
                calls.append(payload)
                raise StorageError('storage_payload_too_large', 'synthetic frame refusal')
            return original(operation, payload, *args, **kwargs)

        monkeypatch.setattr(storage.client, 'command', refuse)
        event = _progress(1, 3, ok=False)
        with pytest.raises(StorageError) as exc:
            turn_service.record_task_event(task, event, task_event={
                'task_id': task['id'], 'sequence': 1, 'event': event})
        assert exc.value.code == 'storage_payload_too_large' and len(calls) == 1
        after = turn_service.get_turn(task['convId'], created['turn']['turnId'], user_id=1)
        assert after['projection'] == before['projection'] and not task.get('aborted')
    finally:
        _discard(task)


def test_item_receipt_with_lifecycle_status_keeps_the_status_transition():
    from lib.turn_lifecycle import _frame_projection
    task = {'id': 'task-a', '_attemptId': 'attempt-a', 'status': 'running',
            'content': '', 'thinking': '', 'config': {},
            'toolRounds': [{'roundNum': 1, 'toolCallId': 'call-a', 'status': 'queued'}]}
    previous = _project(task, {}, build_event(EventType.TOOL_START, roundNum=1,
                        toolCallId='call-a', toolName='web_search', query='synthetic'))
    task['toolRounds'][0]['status'] = 'searching'
    event = _progress(1, 3, ok=False)
    event['status'] = 'searching'
    slim, _, projection = _frame_projection(task, previous, event, slim=False,
        oversize_circuit_open=False, segments_stable=True, actor='assistant')
    assert not slim
    row = projection['toolRounds'][0]
    assert (row['status'], row['_batchDone'], row['_batchFailed']) == ('searching', 1, 1)
    assert 'synthetic-private-item' not in json.dumps(projection)


def test_item_capture_shares_structural_graph_but_freezes_stop_per_frame():
    from lib.turn_lifecycle import capture_task_projection_source
    task = {'id': 'task-a', '_attemptId': 'attempt-a', 'status': 'running',
            'content': '', 'thinking': '', 'config': {}, 'aborted': False,
            'toolRounds': [{'roundNum': 1, 'toolCallId': 'call-a', 'status': 'searching'}]}
    start = build_event(EventType.TOOL_START, roundNum=1, toolCallId='call-a',
                        toolName='web_search', query='synthetic')
    before = capture_task_projection_source(task, start)
    first = capture_task_projection_source(task, _progress(1, 3, ok=False),
                                           previous_source=before)
    task['aborted'] = True
    late = capture_task_projection_source(task, _progress(2, 3, ok=False),
                                          previous_source=first)
    assert first['toolRounds'] is before['toolRounds'] is late['toolRounds']
    assert first['aborted'] is False and late['aborted'] is True


@pytest.mark.parametrize('storage', ['sqlite'], indirect=True)
def test_two_owners_with_identical_call_and_round_keep_independent_counts(
        turn_service, storage, owner):
    import uuid
    from lib.identity import PrincipalContext
    from lib.tasks_pkg.manager.runtime import chat_task_runtime

    created_a, task_a = _task(turn_service, storage, 'batch-owner-a')
    token = uuid.uuid4().hex[:10]
    conv_b, task_id_b = 'batch-owner-b-' + token, 'batch-task-b-' + token
    created_b = turn_service.create_turn_pair(
        conv_b, command_id='pair-' + token, input_projection={'content': 'q'},
        config={'model': 'test'}, user_id=2,
        conversation_defaults={'allowCreate': True, 'title': 'synthetic', 'settings': {}},
    )
    attempt_b = created_b['attempt']['attemptId']
    turn_service.bind_task(attempt_b, task_id_b, user_id=2)
    task_b = chat_task_runtime.create(user_id=2, task_id=task_id_b)
    task_b.update({
        '_attemptId': attempt_b, '_userId': 2, 'convId': conv_b,
        '_turnId': created_b['turn']['turnId'], 'status': 'running',
        '_principalContext': PrincipalContext.user(subject_id='test-user:2', owner_user_id=2).to_payload(),
        'content': '', 'thinking': '', 'config': {'model': 'test'},
    })
    try:
        for task in (task_a, task_b):
            task['toolRounds'] = [{'roundNum': 1, 'toolCallId': 'call-a',
                                   'toolName': 'web_search', 'query': 'synthetic',
                                   'status': 'searching'}]
            manager.append_event(task, build_event(EventType.TOOL_START, roundNum=1,
                                 toolCallId='call-a', toolName='web_search', query='synthetic'))
            event_delivery.flush_task_events(task)
        manager.append_event(task_a, _progress(1, 3, ok=False))
        manager.append_event(task_b, _progress(2, 5, ok=True))
        event_delivery.flush_task_events(task_a)
        event_delivery.flush_task_events(task_b)
        a = turn_service.get_turn(task_a['convId'], created_a['turn']['turnId'], user_id=1)
        b = turn_service.get_turn(conv_b, created_b['turn']['turnId'], user_id=2)
        a, b = a['projection']['toolRounds'][0], b['projection']['toolRounds'][0]
        assert (a['_batchDone'], a['_batchTotal'], a['_batchFailed']) == (1, 3, 1)
        assert (b['_batchDone'], b['_batchTotal']) == (2, 5) and '_batchFailed' not in b
        with pytest.raises(turn_service.LifecycleNotFound):
            turn_service.get_turn(conv_b, created_b['turn']['turnId'], user_id=1)
        with pytest.raises(turn_service.LifecycleNotFound):
            turn_service.get_turn(task_a['convId'], created_a['turn']['turnId'], user_id=2)
    finally:
        _discard(task_a)
        _discard(task_b)


def test_unambiguous_round_ordinal_can_address_a_legacy_call_without_id():
    task = {'id': 'task-a', '_attemptId': 'attempt-a', 'status': 'running',
            'content': '', 'thinking': '', 'config': {},
            'toolRounds': [{'roundNum': 3, 'status': 'searching'}]}
    projection = _project(task, {}, _progress(1, 2, call='', round_num=3, ok=False))
    row, = projection['toolRounds']
    assert (row['_batchDone'], row['_batchTotal'], row['_batchFailed']) == (1, 2, 1)


def test_late_status_bearing_item_never_reopens_a_finished_legacy_round():
    from lib.turn_lifecycle import _frame_projection
    task = {'id': 'task-a', '_attemptId': 'attempt-a', 'status': 'running',
            'content': '', 'thinking': '', 'config': {},
            'toolRounds': [{'roundNum': 1, 'toolCallId': 'call-a', 'status': 'done',
                            'results': [{'title': 'settled result'}]}]}
    previous = _project(task, {}, build_event(EventType.ROUND_START, roundNum=1))
    task['toolRounds'] = [{'roundNum': 1, 'toolCallId': 'call-a', 'status': 'searching'}]
    event = _progress(1, 3, ok=False)
    event['status'] = 'searching'
    _, _, projection = _frame_projection(task, previous, event, slim=False,
        oversize_circuit_open=False, segments_stable=True, actor='assistant')
    row = projection['toolRounds'][0]
    assert row['status'] == 'done' and row['results'] == [{'title': 'settled result'}]
    assert '_batchDone' not in row
    assert projection == previous  # no stale segment or timeline may be restored either
    direct = _project(task, previous, event)['toolRounds'][0]
    assert direct['status'] == 'done' and direct['results'] == [{'title': 'settled result'}]


def test_stopped_task_ignores_a_status_bearing_batch_frame():
    from lib.turn_lifecycle import _frame_projection
    task = {'id': 'task-a', '_attemptId': 'attempt-a', 'status': 'running',
            'content': '', 'thinking': '', 'config': {},
            'toolRounds': [{'roundNum': 1, 'toolCallId': 'call-a', 'status': 'queued'}]}
    previous = _project(task, {}, build_event(EventType.ROUND_START, roundNum=1))
    task.update(aborted=True, toolRounds=[{'roundNum': 1, 'toolCallId': 'call-a',
                                          'status': 'searching'}])
    event = _progress(1, 3, ok=False)
    event['status'] = 'searching'
    _, _, projection = _frame_projection(task, previous, event, slim=False,
        oversize_circuit_open=False, segments_stable=True, actor='assistant')
    assert projection == previous


def test_final_item_with_done_status_keeps_its_failure_before_round_settlement():
    from lib.turn_lifecycle import _frame_projection
    task = {'id': 'task-a', '_attemptId': 'attempt-a', 'status': 'running',
            'content': '', 'thinking': '', 'config': {},
            'toolRounds': [{'roundNum': 1, 'toolCallId': 'call-a', 'status': 'searching'}]}
    previous = _project(task, {}, _progress(1, 3, ok=False))
    task['toolRounds'][0].update(status='done', results=[{'title': 'settled'}])
    event = _progress(3, 3, ok=False)
    event['status'] = 'done'
    _, _, projection = _frame_projection(task, previous, event, slim=False,
        oversize_circuit_open=False, segments_stable=True, actor='assistant')
    row = projection['toolRounds'][0]
    assert (row['status'], row['_batchDone'], row['_batchFailed']) == ('done', 3, 2)
    assert row['results'] == [{'title': 'settled'}] and '_batchFailedOrdinals' not in row
