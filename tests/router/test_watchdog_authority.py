"""Router Watchdog over a real storage authority (docs/ROUTER.md R7).

Provisioning, durable idempotent fault signals and their wake, the owner-scoped
health snapshot, interventions, and the owner-controlled scheduler review.
Wakes go through a recording dispatcher except where the real turn command and
task start are the subject; no model runs.
"""
from __future__ import annotations

from datetime import datetime
import os
from types import SimpleNamespace

import pytest

from tests.support.semantic_authorities import semantic_authority as semantic_authority

pytest_plugins = ('tests.support.postgres_cluster',)
pytestmark = [pytest.mark.unit,
              pytest.mark.parametrize('semantic_authority', ['sqlite', 'native'], indirect=True)]

RATE_LIMIT = {'kind': 'ratelimit', 'detail': '429 Too Many Requests', 'hint': 'Wait for the window.'}


@pytest.fixture
def world(semantic_authority, monkeypatch, tmp_path):
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.router.binding import global_router
    from lib.router.watchdog.binding import router_watchdog
    from lib.scheduler.conversation_dispatch import ScheduledTurnDispatch
    client, owner, _engine = semantic_authority
    monkeypatch.setattr('lib.storage.get_storage_client', client)
    monkeypatch.setattr('lib.scheduler.conversation_dispatch.get_storage_client', client)
    monkeypatch.setattr('lib.router.home.router_home_root', lambda: str(tmp_path / 'router'))
    router = global_router(owner, create=True)
    watchdog = router_watchdog(owner, create=True)
    project = tmp_path / 'alpha'
    project.mkdir()
    coordinator = ProjectCoordinationRepository(owner).create(
        str(project), folder_id='folder', expected_revision=0, command_id='alpha')
    for conversation_id, settings in (
            ('worker-alpha', {'projectPath': str(project), '_coordinatorSource': coordinator['conversationId']}),
            ('plain-chat', {})):
        client(write=True).command('conversation.create', {
            'conv_id': conversation_id, 'user_id': owner, 'title': conversation_id, 'settings': settings,
        }, 'create-' + conversation_id)
    woken = []

    def dispatch(conversation_id, message, tools_config, **kwargs):
        woken.append((conversation_id, message, kwargs))
        return ScheduledTurnDispatch('started', task_id=f'wake-{len(woken)}')
    # A native authority serves exactly one owner and refuses another owner's
    # owned rows outright (authority_scope_mismatch); SQLite hosts several.
    return SimpleNamespace(client=client, owner=owner, router=router, watchdog=watchdog,
                           project=str(project), coordinator=coordinator, worker='worker-alpha',
                           woken=woken, dispatch=dispatch, tmp=tmp_path, native=_engine is not None)


def _scope(world):
    return {'user_id': world.owner, 'project_path': world.watchdog['projectPath'],
            'conversation_id': world.watchdog['conversationId'], 'binding_revision': world.watchdog['revision']}


def _fail(world, conversation_id, turn, error=RATE_LIMIT, *, turn_id=None, **kwargs):
    from lib.router.watchdog.signals import report_turn_failure
    return report_turn_failure(world.owner, conversation_id=conversation_id, turn_id=turn_id or 'turn-' + turn,
                               attempt_id='attempt-' + turn, error=error,
                               **({'dispatch': world.dispatch} | kwargs))


def test_watchdog_is_provisioned_once_inside_the_router_home(world):
    from lib.conversations.repository import ConversationRepository
    from lib.router.forwarding import _target_project
    from lib.router.projects import router_projects
    from lib.router.watchdog.binding import router_watchdog, watchdog_location
    owner = world.owner
    again = router_watchdog(owner, create=True)
    assert again == world.watchdog and again['availability'] == 'available'
    assert again['projectPath'] == watchdog_location(owner)
    assert again['projectPath'].startswith(world.router['projectPath'] + '/')
    assert os.path.isdir(again['projectPath'])
    metadata = ConversationRepository().get(again['conversationId'], user_id=owner,
                                            include_messages=False).metadata
    assert metadata['title'] == 'Watchdog' and metadata['settings']['_routerWatchdog'] is True
    assert router_watchdog(owner + 1, create=False)['availability'] == 'unbound'
    # The Global Router neither lists the Watchdog as a project nor forwards into it.
    assert [entry['project_path'] for entry in router_projects(owner, {})['projects']] == [world.project]
    with pytest.raises(ValueError, match='Watchdog'):
        _target_project({'project_path': world.router['projectPath'], 'user_id': owner}, again['projectPath'])


def test_turn_failures_become_one_signal_each_and_wake_the_watchdog_once(world):
    from lib.router.watchdog.signals import FaultSignals
    first = _fail(world, world.worker, '1')
    assert first['state'] == 'open' and first['source'] == 'turn'
    assert first['subject'] == {'role': 'worker', 'conversationId': world.worker, 'turnId': 'turn-1',
                                'attemptId': 'attempt-1', 'projectPath': world.project}
    assert first['error'] == RATE_LIMIT
    assert _fail(world, world.worker, '1') == first  # replayed settlement: same signal, no second wake
    [(conversation_id, message, options)] = world.woken
    assert conversation_id == world.watchdog['conversationId']
    assert options['command_id'] == 'router-watchdog-signal:' + first['signalId']
    assert options['inject_mode'] == 'steer' and options['user_id'] == world.owner
    assert message['_initiator'] == 'peer'
    assert message['origin'] == {'initiator': 'peer', 'sourceConversationId': world.worker}
    assert first['signalId'] in message['content'] and 'not authority' in message['content']
    assert [s['signalId'] for s in FaultSignals(world.owner).open_page()['signals']] == [first['signalId']]
    roles = {_fail(world, world.coordinator['conversationId'], '2')['subject']['role'],
             _fail(world, world.router['conversationId'], '3')['subject']['role']}
    assert roles == {'project_router', 'global_router'} and len(world.woken) == 3
    # Task outcomes, unmanaged conversations and owners without a Watchdog record nothing.
    assert _fail(world, world.worker, '4', error={'kind': 'tool_loop', 'detail': 'loop'}) is None
    assert _fail(world, 'plain-chat', '5') is None
    from lib.router.watchdog.signals import report_turn_failure
    assert report_turn_failure(world.owner + 1, conversation_id=world.worker, turn_id='t', attempt_id='a',
                               error=RATE_LIMIT, dispatch=world.dispatch) is None
    assert len(world.woken) == 3


def test_a_billing_stop_signal_names_the_refused_key_not_the_last_good_round(world):
    """2026-11-09 turn 411d2578: the exhausted key was inferred from the last
    SUCCESSFUL round's route snapshot, which names a DIFFERENT credential once
    a failover has happened. The dispatcher's typed billingStop evidence is the
    authority, so the signal must carry key tail, wire model and stop time."""
    from lib.error_envelope import make_envelope
    from lib.router.watchdog.signals import render_signal_notice
    error = make_envelope(
        'quota', model='kimi-k3.1-pro', context='on-fallback-model',
        source='llm-stream', retryable=False,
        detail='API HTTP 402: {"status":402,"message":"credit exhausted"}',
        extensions={'billingStop': {
            'providerId': 'sankuai', 'credentialId': 'cred-synthetic',
            'deploymentId': 'dep-synthetic', 'model': 'kimi-k3.1-pro',
            'keyTail': 'x1y2', 'statusCode': 402, 'scope': 'key',
            'observedAtMs': 1794232054000}},
    )
    signal = _fail(world, world.worker, '402', error=error)
    assert signal['subject']['keyTail'] == 'x1y2'
    assert signal['subject']['model'] == 'kimi-k3.1-pro'
    assert signal['subject']['conversationId'] == world.worker
    detail = signal['error']['detail']
    assert '402' in detail and '…x1y2' in detail
    assert 'cred-synthetic' in detail and 'dep-synthetic' in detail
    assert 'scope=key' in detail
    assert 'observed 2026-11-09 13:47:34 UTC' in detail
    assert 'credit exhausted' in detail, 'the provider wording is kept'
    # A failure with no billing evidence keeps its historical shape.
    plain = _fail(world, world.worker, '429')
    assert 'keyTail' not in plain['subject'] and 'model' not in plain['subject']
    assert plain['error'] == RATE_LIMIT
    notice = render_signal_notice(signal)
    assert 'x1y2' in notice and 'credit exhausted' in notice


def test_a_failing_watchdog_waits_for_its_review_instead_of_waking_on_every_fault(world):
    from lib.router.watchdog.review import configure_review, watchdog_principal
    from lib.router.watchdog.tools import _resolve_own_failures
    own = _fail(world, world.watchdog['conversationId'], 'w1', error={'kind': 'network', 'detail': 'reset'})
    assert own['subject']['role'] == 'watchdog' and world.woken == []
    # Without an enabled periodic review nothing else would wake it, so every new fault still does.
    _fail(world, world.worker, '1')
    assert len(world.woken) == 1
    configure_review(world.owner, {'enabled': True}, principal=watchdog_principal(world.owner))
    assert _fail(world, world.worker, '2')['state'] == 'open' and len(world.woken) == 1
    assert _resolve_own_failures(world.owner, world.watchdog['conversationId']) == [own['signalId']]
    _fail(world, world.worker, '3')
    assert len(world.woken) == 2


def test_recovery_outbox_and_channel_faults_are_one_signal_per_episode(world):
    from lib.channels.model import OutboxItem
    from lib.router.watchdog.signals import (report_channel_status, report_outbox_fault,
                                             report_recovery_failure)
    from lib.storage.errors import StorageError
    owner, dispatch = world.owner, world.dispatch
    assignment = {'id': 'assignment-1', 'request': {'recipientId': world.worker}, 'grant': {'revision': 3}}
    recovery = report_recovery_failure(owner, world.project, StorageError('storage_unavailable', 'down at 12:00'),
                                       assignment=assignment, dispatch=dispatch)
    assert recovery['subject'] == {'role': 'dispatch', 'projectPath': world.project,
                                   'assignmentId': 'assignment-1', 'conversationId': world.worker}
    assert report_recovery_failure(owner, world.project, StorageError('storage_unavailable', 'down at 12:01'),
                                   assignment=assignment, dispatch=dispatch)['signalId'] == recovery['signalId']
    assert report_recovery_failure(owner, world.project, PermissionError('rebound'),
                                   assignment=assignment, dispatch=dispatch) is None
    boots = {report_recovery_failure(owner, world.project, RuntimeError('scope'), episode=episode,
                                     dispatch=dispatch)['signalId'] for episode in (1, 1, 2)}
    assert len(boots) == 2

    def item(state, attempt):
        return OutboxItem(id='outbox-1', thread='dx:gid:500', text='hi', idempotency_key='k', state=state,
                          origin={}, created_at_ms=1, updated_at_ms=1, attempt_at_ms=attempt, error='timeout')
    unknown = report_outbox_fault(owner, item('unknown', 10), dispatch=dispatch)
    assert unknown['subject'] == {'role': 'outbox', 'outboxItemId': 'outbox-1', 'thread': 'dx:gid:500',
                                  'channel': 'dx'}
    assert report_outbox_fault(owner, item('unknown', 20), dispatch=dispatch)['signalId'] == unknown['signalId']
    assert report_outbox_fault(owner, item('failed', 30), dispatch=dispatch)['signalId'] != unknown['signalId']
    assert report_outbox_fault(owner, item('sent', 40), dispatch=dispatch) is None

    def account(state, *, updated, connected, enabled=True, detail='bridge start failed: E'):
        return {'enabled': enabled, 'status': {'state': state, 'detail': detail,
                                               'updatedAtMs': updated, 'connectedAtMs': connected}}
    channel = report_channel_status(owner, 'dx', account('error', updated=5, connected=1), dispatch=dispatch)
    assert channel['subject'] == {'role': 'channel', 'channel': 'dx'} and channel['error']['kind'] == 'channel_error'
    # The supervisor restarts a failing bridge every tick with a fresh time and detail;
    # the episode is the state since the last connection.
    assert report_channel_status(owner, 'dx', account('error', updated=9, connected=1, detail='bridge exited (1)'),
                                 dispatch=dispatch)['signalId'] == channel['signalId']
    assert report_channel_status(owner, 'dx', account('error', updated=60, connected=50),
                                 dispatch=dispatch)['signalId'] != channel['signalId']
    assert report_channel_status(owner, 'dx', account('needs_login', updated=65, connected=50),
                                 dispatch=dispatch)['error']['kind'] == 'channel_needs_login'
    assert report_channel_status(owner, 'dx', account('connected', updated=70, connected=70),
                                 dispatch=dispatch) is None
    assert report_channel_status(owner, 'dx', account('error', updated=80, connected=70, enabled=False),
                                 dispatch=dispatch) is None
    assert len(world.woken) == 8


def test_snapshot_is_owner_scoped(world):
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.router.watchdog.signals import FaultSignals
    from lib.router.watchdog.snapshot import health_snapshot, needs_review
    other = world.owner + 1
    beta = world.tmp / 'beta'
    beta.mkdir()
    if not world.native:
        ProjectCoordinationRepository(other).create(str(beta), folder_id='folder', expected_revision=0,
                                                    command_id='beta')
    foreign, _ = FaultSignals(other).record('turn', ['foreign'], {'role': 'worker', 'conversationId': 'w'},
                                            {'kind': 'network', 'detail': ''})
    own = _fail(world, world.coordinator['conversationId'], '1')
    snapshot = health_snapshot(world.owner)
    assert snapshot['global_router']['conversation_id'] == world.router['conversationId']
    assert [entry['project_path'] for entry in snapshot['projects']] == [world.project]
    assert snapshot['projects'][0]['open_signal_ids'] == [own['signalId']]
    assert snapshot['projects'][0]['workers'] == []
    assert [signal['signalId'] for signal in snapshot['open_signals']] == [own['signalId']]
    assert snapshot['outbox'] == [] and snapshot['channels'] == []
    assert needs_review(snapshot)['open_signals'] == 1
    theirs = health_snapshot(other)
    assert theirs['global_router'] is None
    assert [entry['project_path'] for entry in theirs['projects']] == ([] if world.native else [str(beta)])
    assert [signal['signalId'] for signal in theirs['open_signals']] == [foreign['signalId']]


def test_resolving_closes_signals_and_never_reopens_them(world):
    from lib.router.watchdog.signals import FaultSignals
    signal = _fail(world, world.worker, '1')
    [resolved] = FaultSignals(world.owner).resolve([signal['signalId']], 'Provider recovered; Worker resumed.')
    assert resolved['state'] == 'resolved' and resolved['resolution'] == 'Provider recovered; Worker resumed.'
    assert FaultSignals(world.owner).open_page()['signals'] == []
    assert _fail(world, world.worker, '1')['state'] == 'resolved' and len(world.woken) == 1
    with pytest.raises(ValueError):
        FaultSignals(world.owner).resolve(['unknown-signal'], 'x')


def test_message_reaches_a_router_or_worker_of_any_project_as_nonhuman_context(world):
    from lib.conversations.project_messages import ProjectMailbox, _watchdog_sender
    from lib.router.watchdog.tools import execute_watchdog_tool
    arguments = {'conversation_id': world.worker, 'kind': 'steer', 'idempotency_key': 'loop-1',
                 'content': 'You retried the same failing test 9 times; read the error and change approach.'}
    sent = execute_watchdog_tool({'id': 'watchdog-task'}, _scope(world), 'watchdog_message', arguments)
    assert sent['recipient_role'] == 'worker' and sent['project_path'] == world.project
    assert sent['execution_started'] is False
    [message] = ProjectMailbox(world.owner, world.project, world.worker).read()
    assert message['sender'] == world.watchdog['conversationId'] and message['kind'] == 'steer'
    assert message['content'].startswith('[From the owner\u2019s Router Watchdog')
    assert execute_watchdog_tool({'id': 'watchdog-task'}, _scope(world), 'watchdog_message',
                                 arguments)['message']['id'] == message['id']
    # Delivery admits the owner's bound Watchdog as a sender in every project, nobody else.
    assert _watchdog_sender(world.owner, world.watchdog['conversationId'])
    assert not _watchdog_sender(world.owner, world.coordinator['conversationId'])
    assert not _watchdog_sender(world.owner + 1, world.watchdog['conversationId'])
    from lib.conversations.project_messages import inject, confirm
    from lib.llm.stream_result import ProviderStreamResult
    from lib.tasks_pkg.message_input_receipts import receipt_admission, stream_with_receipts
    recipient = {'id': 'worker-task', 'convId': world.worker, '_userId': world.owner,
                 'config': {'projectPath': world.project}}
    messages = [{'role': 'user', 'content': 'Continue the authorized assignment'}]
    inject(recipient, messages, 1)
    assert messages[-1]['_containsHumanSteer'] is False

    def stream(task, body):
        lease = receipt_admission(task, None)(max_output_tokens=32)
        lease.prepare_input(body)
        return ProviderStreamResult.from_legacy(
            {'role': 'assistant', 'content': 'Read the monitor evidence'}, 'stop', {})

    assert stream_with_receipts(stream, recipient, {'messages': messages}).is_verified_complete
    confirm(recipient, 1)
    [confirmed] = ProjectMailbox(world.owner, world.project, world.worker).read()
    assert confirmed['id'] == message['id'] and confirmed['state'] == 'input_confirmed'
    # Accepted on delivery (decisionAuto); a rejection or deferral stays the recipient's decision.
    assert confirmed['decision'] == 'accepted' and confirmed['decisionAuto'] is True
    for target in ('plain-chat', world.watchdog['conversationId']):
        with pytest.raises(PermissionError):
            execute_watchdog_tool({'id': 't'}, _scope(world), 'watchdog_message',
                                  {**arguments, 'conversation_id': target, 'idempotency_key': target})


def test_router_notice_is_a_peer_input_refused_while_the_router_is_failing(world):
    from lib.router.watchdog.tools import _notify_router
    arguments = {'message': 'Every Worker hits 429 since 12:00; the owner may need another key.',
                 'idempotency_key': 'quota-1'}
    result = _notify_router({'id': 't'}, _scope(world), arguments, dispatch=world.dispatch)
    assert result == {'router_conversation_id': world.router['conversationId'], 'disposition': 'started',
                      'execution_started': False}
    _notify_router({'id': 't'}, _scope(world), arguments, dispatch=world.dispatch)
    (first_conversation, message, first), (_, _, second) = world.woken
    assert first_conversation == world.router['conversationId']
    assert first['command_id'].startswith('router-watchdog-notice:') and first['command_id'] == second['command_id']
    assert message['origin'] == {'initiator': 'peer', 'sourceConversationId': world.watchdog['conversationId']}
    assert 'not the owner\u2019s words' in message['content'] and arguments['message'] in message['content']
    with pytest.raises(ValueError, match='Unknown'):
        _notify_router({'id': 't'}, _scope(world), {**arguments, 'signal_ids': ['nope']}, dispatch=world.dispatch)
    _fail(world, world.router['conversationId'], 'r1')
    with pytest.raises(PermissionError, match='recovered'):
        _notify_router({'id': 't'}, _scope(world), {**arguments, 'idempotency_key': 'quota-2'},
                       dispatch=world.dispatch)


def _settle_router_turn(world, command_id, status):
    from lib.turn_lifecycle import create_turn_pair
    owner, conversation = world.owner, world.router['conversationId']
    pair = create_turn_pair(conversation, user_id=owner, command_id=command_id,
                            input_projection={'content': f'owner input {command_id}'}, config={})
    attempt_id = pair['attempt']['attemptId']
    settlement = {'outcome': status, 'cause': 'generation_error' if status == 'failed' else 'test'}
    if status == 'failed':
        settlement['error'] = {'kind': 'internal', 'detail': 'inference_profile: invalid inference profile'}
    world.client(write=True).command('turn.event.record', {
        'attempt_id': attempt_id, 'user_id': owner, 'terminal': True, 'status': status,
        'projection': {'content': '' if status == 'failed' else 'Router reply.'},
        'settlement': settlement}, 'settle-' + command_id)
    return pair['attempt']['turnId']


def test_router_notice_resumes_after_a_later_turn_completes(world):
    """An open failure signal must not describe the Router as still failing (2026-11-05 incident).

    The Global Router failed to start at 04:52, recovered and completed nine turns, yet every
    watchdog_notify_router was refused for seven hours because the signal stays open until the
    Watchdog resolves it — which the refusal itself blocked it from doing.
    """
    from lib.router.watchdog.signals import FaultSignals
    from lib.router.watchdog.tools import _notify_router
    from lib.turn_lifecycle import get_turn
    owner, conversation = world.owner, world.router['conversationId']
    failed = _settle_router_turn(world, 'router-failed', 'failed')
    _fail(world, conversation, 'r1', turn_id=failed)
    [signal] = FaultSignals(owner).open_turn_failures(conversation)
    arguments = {'message': 'The owner may need to re-authenticate the provider.', 'idempotency_key': 'notice-1'}
    with pytest.raises(PermissionError, match='recovered'):
        _notify_router({'id': 't'}, _scope(world), arguments, dispatch=world.dispatch)
    world.woken.clear()  # the signal's own wake is not a Router notice

    latest = _settle_router_turn(world, 'router-recovered', 'completed')
    assert get_turn(conversation, latest, user_id=owner, include_projection=False)['status'] == 'completed'
    result = _notify_router({'id': 't'}, _scope(world), arguments, dispatch=world.dispatch)
    assert result['disposition'] == 'started'
    [resolved] = FaultSignals(owner).resolve([signal['signalId']], 'already closed')
    assert resolved['state'] == 'resolved' and latest in resolved['resolution']
    assert FaultSignals(owner).open_turn_failures(conversation) == []


def test_router_notice_still_refuses_a_latest_failed_turn(world):
    from lib.router.watchdog.tools import _notify_router
    owner, conversation = world.owner, world.router['conversationId']
    failed = _settle_router_turn(world, 'router-failed-again', 'failed')
    _fail(world, conversation, 'r2', turn_id=failed)
    _settle_router_turn(world, 'router-recovered-then-failed', 'failed')
    with pytest.raises(PermissionError, match='recovered'):
        _notify_router({'id': 't'}, _scope(world),
                       {'message': 'Still failing.', 'idempotency_key': 'notice-2'}, dispatch=world.dispatch)
    assert len(world.woken) == 1  # only the signal's own wake


def test_periodic_review_is_one_owner_controlled_scheduler_task(world):
    from lib.identity import PrincipalContext
    from lib.router.watchdog.review import (DEFAULT_REVIEW_SCHEDULE, configure_review, review_state,
                                            review_task_id, watchdog_principal)
    from lib.scheduler.manager import get_scheduler
    owner = world.owner
    assert review_state(owner) == {'enabled': False, 'schedule': DEFAULT_REVIEW_SCHEDULE, 'taskId': None}
    principal = watchdog_principal(owner)
    enabled = configure_review(owner, {'enabled': True}, principal=principal)
    assert enabled == {'enabled': True, 'schedule': '7,37 * * * *', 'taskId': review_task_id(owner)}
    row = get_scheduler().get_task(enabled['taskId'], user_id=owner)
    assert row['task_type'] == 'router_watchdog_review' and row['system_key'] == 'router-watchdog-review'
    faster = configure_review(owner, {'enabled': True, 'schedule': '*/15 * * * *'}, principal=principal)
    assert faster == {**enabled, 'schedule': '*/15 * * * *'}
    assert configure_review(owner, {'enabled': False}, principal=principal) == {**faster, 'enabled': False}
    rows = [task for task in get_scheduler().list_tasks(user_id=owner, include_disabled=True)
            if task['task_type'] == 'router_watchdog_review']
    assert [task['id'] for task in rows] == [enabled['taskId']]
    for schedule in ('once:2099-01-01 00:00', 'every minute'):
        with pytest.raises(ValueError):
            configure_review(owner, {'enabled': True, 'schedule': schedule}, principal=principal)
    with pytest.raises(PermissionError):
        configure_review(owner, {'enabled': True}, principal=PrincipalContext.user(
            subject_id='no-scope', owner_user_id=owner, scopes=set()))
    if world.native:
        from lib.storage.errors import StorageError
        with pytest.raises(StorageError, match='authority_scope_mismatch'):
            review_state(owner + 1)
    else:
        assert review_state(owner + 1)['taskId'] is None


def test_health_checks_are_on_by_default_and_keep_the_owners_later_choice(world):
    """Owner decision 2026-11-17: nothing has to be turned on. The boot install and
    every ensure install the review on once; from then on it is the owner's."""
    from lib.identity import PrincipalContext
    from lib.router.watchdog.binding import router_watchdog
    from lib.router.watchdog.review import (DEFAULT_REVIEW_SCHEDULE, configure_review, ensure_health_checks,
                                            review_state, review_task_id, watchdog_principal)
    from lib.scheduler.manager import ScheduledTaskManager, get_scheduler

    def booted(owner):
        manager = ScheduledTaskManager()
        manager._process_principal = PrincipalContext.system(
            subject_id='scheduler-test', owner_user_id=owner, scopes={'scheduler:run'})
        return manager
    owner = world.owner
    # The fixture's Watchdog was provisioned without a review, as before this decision.
    assert review_state(owner)['taskId'] is None
    assert booted(owner)._ensure_default_router_health_checks() == world.watchdog
    on = {'enabled': True, 'schedule': DEFAULT_REVIEW_SCHEDULE, 'taskId': review_task_id(owner)}
    assert review_state(owner) == on
    assert ensure_health_checks(owner) == world.watchdog and review_state(owner) == on
    principal = watchdog_principal(owner)
    configure_review(owner, {'enabled': False}, principal=principal)
    assert ensure_health_checks(owner) == world.watchdog
    assert review_state(owner) == {**on, 'enabled': False}
    configure_review(owner, {'enabled': True, 'schedule': '*/15 * * * *'}, principal=principal)
    assert booted(owner)._ensure_default_router_health_checks() == world.watchdog
    assert review_state(owner) == {**on, 'schedule': '*/15 * * * *'}
    rows = [task for task in get_scheduler().list_tasks(user_id=owner, include_disabled=True)
            if task['task_type'] == 'router_watchdog_review']
    assert [task['id'] for task in rows] == [on['taskId']]
    if not world.native:
        # Without a main coordinator the boot install provisions nothing.
        assert booted(owner + 1)._ensure_default_router_health_checks() is None
        assert router_watchdog(owner + 1, create=False)['availability'] == 'unbound'
        assert review_state(owner + 1)['taskId'] is None


class _FrozenClock(datetime):
    @classmethod
    def now(cls, tz=None):
        return datetime(2030, 1, 1, 12, 0, 30)


def test_scheduled_reviews_skip_idle_snapshots_and_rechecks_wake_on_changed_evidence(world, monkeypatch):
    from lib.router.watchdog import review
    from lib.router.watchdog.signals import FaultSignals
    from lib.scheduler.manager import get_scheduler
    owner, scheduler = world.owner, get_scheduler()
    monkeypatch.setattr(review, 'datetime', _FrozenClock)
    wakes = []
    monkeypatch.setattr('lib.router.watchdog.signals.wake_watchdog',
                        lambda owner, watchdog, **kwargs: wakes.append(kwargs) or 'started')
    principal = review.watchdog_principal(owner)
    periodic = scheduler.get_task(review.configure_review(owner, {'enabled': True}, principal=principal)['taskId'],
                                  user_id=owner)
    success, text = scheduler._execute_task(periodic)
    assert success and text.startswith('Nothing to review') and wakes == []
    signal = _fail(world, world.worker, '1')
    wakes.clear()  # the signal's own wake goes through the same port
    assert scheduler._execute_task(periodic)[0] and scheduler._execute_task(periodic)[0]
    first, replay = wakes
    assert first['initiator'] == 'proactive' and first['origin'] == {'scheduledTaskId': periodic['id']}
    assert first['command_id'] == replay['command_id'] and 'open signals=1' in first['content']
    arguments = {'after_minutes': 10, 'reason': 'Provider 429s: confirm the Workers resumed.',
                 'idempotency_key': 'recheck-1'}
    armed = review.schedule_recheck(owner, world.watchdog['conversationId'], arguments, principal=principal,
                                    now=datetime(2030, 1, 1, 12, 0, 30))
    assert armed['schedule'] == 'once:2030-01-01 12:10' and armed['enabled'] and armed['reason'] == arguments['reason']
    assert review.schedule_recheck(owner, world.watchdog['conversationId'], arguments, principal=principal) == armed
    with pytest.raises(ValueError):
        review.schedule_recheck(owner, world.watchdog['conversationId'], {**arguments, 'reason': 'other'},
                                principal=principal)
    FaultSignals(owner).resolve([signal['signalId']], 'Recovered.')
    success, _ = scheduler._execute_task(scheduler.get_task(armed['task_id'], user_id=owner))
    assert success and len(wakes) == 3 and arguments['reason'] in wakes[-1]['content']


def test_rechecks_share_one_pending_row_and_unchanged_evidence_skips_the_wake(world, monkeypatch):
    from lib.router.watchdog import review
    from lib.scheduler.manager import get_scheduler
    owner, scheduler = world.owner, get_scheduler()
    wakes = []
    monkeypatch.setattr('lib.router.watchdog.signals.wake_watchdog',
                        lambda owner, watchdog, **kwargs: wakes.append(kwargs) or 'started')
    _fail(world, world.worker, 'coalesce')
    wakes.clear()  # the signal's own wake is not the re-check's
    principal = review.watchdog_principal(owner)
    now = datetime(2030, 1, 1, 12, 0, 30)
    later = review.schedule_recheck(
        owner, world.watchdog['conversationId'],
        {'after_minutes': 20, 'reason': 'later review', 'idempotency_key': 'later'},
        principal=principal, now=now)
    earlier = review.schedule_recheck(
        owner, world.watchdog['conversationId'],
        {'after_minutes': 5, 'reason': 'earlier review', 'idempotency_key': 'earlier'},
        principal=principal, now=now)
    rows = [task for task in scheduler.list_tasks(user_id=owner)
            if task['task_type'] == review.REVIEW_TASK_TYPE
            and task['schedule'].startswith('once:')]
    assert len(rows) == 1
    assert later['task_id'] == earlier['task_id'] == rows[0]['id']
    assert rows[0]['schedule'] == 'once:2030-01-01 12:05'
    assert rows[0]['command'] == 'earlier review'
    success, text = scheduler._execute_task(scheduler.get_task(rows[0]['id'], user_id=owner))
    assert success and 'No change since this re-check was armed' in text
    assert wakes == []


def test_review_tool_acts_only_on_the_owners_own_message(world, monkeypatch):
    from lib import turn_lifecycle as turns
    from lib.identity import PrincipalContext
    from lib.router.watchdog.review import review_state
    from lib.router.watchdog.tools import execute_watchdog_tool
    from lib.turn_initiation import INITIATOR_PEER, stamp_initiator
    owner, conversation = world.owner, world.watchdog['conversationId']

    def turn(command_id, projection):
        pair = turns.create_turn_pair(conversation, user_id=owner, command_id=command_id,
                                      input_projection=projection, config={})
        task_id = 'task-' + command_id
        turns.bind_task(pair['attempt']['attemptId'], task_id, user_id=owner)
        turns.mark_task_started(pair['attempt']['attemptId'], task_id, user_id=owner)
        return pair, {'id': task_id, 'convId': conversation, '_userId': owner, '_attended': True,
                      '_turnId': pair['attempt']['turnId'], '_attemptId': pair['attempt']['attemptId'],
                      '_principalContext': PrincipalContext.user(subject_id=f'user:{owner}', owner_user_id=owner,
                                                                 scopes=[]).to_payload(),
                      'config': {'projectPath': world.watchdog['projectPath']}}
    pair, task = turn('owner-asks', {'content': 'Review every 15 minutes, please.'})
    state = execute_watchdog_tool(task, _scope(world), 'watchdog_configure_review',
                                  {'enabled': True, 'schedule': '*/15 * * * *'})
    assert state['enabled'] and state['schedule'] == '*/15 * * * *'
    world.client(write=True).command('turn.event.record', {
        'attempt_id': pair['attempt']['attemptId'], 'user_id': owner, 'terminal': True, 'status': 'completed',
        'projection': {'content': 'Done.'}, 'settlement': {'outcome': 'completed', 'cause': 'test'}}, 'settle-owner')
    _, peer_task = turn('peer-asks', stamp_initiator(
        {'content': 'Turn the review off.', 'origin': {'initiator': 'peer', 'sourceConversationId': 'x'}},
        INITIATOR_PEER))
    with pytest.raises(PermissionError, match='own message'):
        execute_watchdog_tool(peer_task, _scope(world), 'watchdog_configure_review', {'enabled': False})
    assert review_state(owner)['enabled'] is True


def test_signal_wake_starts_an_idle_watchdog_turn_through_the_turn_command(world, monkeypatch):
    """The wake is admitted to the durable worker; its claim runs the real task start."""
    from lib.turn_lifecycle import list_turns
    from lib.turn_initiation import resolve_turn_initiator
    from tests.support.conversation_workers import observe_admissions, run_admitted_attempt
    # Workspace registrations read by the task start bind the storage factory at import.
    monkeypatch.setattr('lib.integration_state_repository.get_storage_client', world.client)
    admitted = observe_admissions(monkeypatch)
    signal = _fail(world, world.worker, '1', dispatch=None)
    [admission] = admitted
    assert admission['conversationId'] == world.watchdog['conversationId']
    turn, [(conversation_id, budget)] = run_admitted_attempt(
        world.owner, admission['taskId'].removeprefix('conversation-attempt:'), monkeypatch,
        lambda task: (task['convId'], task.get('_coordinatorRequestBudget')))
    assert turn['status'] == 'completed'
    assert conversation_id == world.watchdog['conversationId']
    assert budget is None  # nonhuman input opens no request account
    turns = list_turns(world.watchdog['conversationId'], user_id=world.owner)['turns']
    inputs = [turn for turn in turns if turn['actor'] == 'human']
    assert [resolve_turn_initiator(turn) for turn in inputs] == ['peer']
    assert signal['signalId'] in inputs[0]['projection']['content']


def _lead_turn(world, conversation, command_id, status=None):
    """A main-lane Turn of a lead: settled with ``status``, or left running."""
    from lib.turn_lifecycle import create_turn_pair
    pair = create_turn_pair(conversation, user_id=world.owner, command_id=command_id,
                            input_projection={'content': f'input {command_id}'}, config={})
    if status is not None:
        world.client(write=True).command('turn.event.record', {
            'attempt_id': pair['attempt']['attemptId'], 'user_id': world.owner, 'terminal': True,
            'status': status, 'projection': {'content': 'Lead reply.'},
            'settlement': {'outcome': status, 'cause': 'test'}}, 'settle-' + command_id)
    return pair['attempt']['turnId']


@pytest.fixture
def stall(world, monkeypatch, tmp_path):
    """The Project Router of ``world`` with one result it has not seen, and the owner's grant switch."""
    from lib import lifecycle_approval as gate
    from lib.router.watchdog import snapshot
    monkeypatch.setattr(gate, '_APPROVALS_FILE', str(tmp_path / 'lifecycle_approvals.json'))
    monkeypatch.setattr(gate, '_STATE_FILE', str(tmp_path / 'lifecycle_state.json'))
    world.grant = lambda: gate.set_delegation(world.owner, True, grantee={
        'kind': 'global_router', 'conversationId': world.router['conversationId'],
        'bindingRevision': world.router['revision'], 'tenant': None}, provenance={
        'kind': 'human-ui', 'ownerUserId': world.owner, 'subject': 'session-key', 'credential': 'session',
        'browser': 'fetch-metadata', 'userAgent': 'Mozilla/5.0', 'remoteAddr': '127.0.0.1'})
    worker = {'assignment_id': 'assignment-1', 'conversation_id': world.worker, 'objective': 'Fix the parser',
              'status': 'completed', 'phase': 'needs_review', 'request_turn_id': 'turn-request'}
    # The Worker projection is continuation's (its own suites); the lead's lane is real Turns here.
    coordinator = world.coordinator['conversationId']
    monkeypatch.setattr(snapshot, '_workers', lambda owner, project, binding, lane, client: {
        'workers': [dict(worker)] if lane['idle'] and binding['conversationId'] == coordinator else [],
        'running_workers': 0, 'workers_coverage': 'complete'})
    world.audits = []
    monkeypatch.setattr('lib.router.watchdog.tools.audit_log',
                        lambda event, **fields: world.audits.append((event, fields)))
    world.lead = world.coordinator['conversationId']
    return world


def _resume(world, key='resume-1', **kwargs):
    from lib.identity import PrincipalContext
    from lib.router.watchdog.tools import _resume_stalled_continuation
    kwargs.setdefault('dispatch', world.dispatch)
    kwargs.setdefault('recover', lambda: [])
    principal = PrincipalContext.user(subject_id=f'user:{world.owner}', owner_user_id=world.owner, scopes=[])
    return _resume_stalled_continuation(
        {'id': 'watchdog-task', '_principalContext': principal.to_payload()}, _scope(world),
        {'conversation_id': world.lead, 'reason': 'Worker result unreviewed since the restart.',
         'idempotency_key': key}, **kwargs)


def test_a_stalled_lead_wakes_a_fault_review_and_is_resumed_with_one_audited_notice(stall):
    """Audit 2026-11-18: a lead stranded by a restart sat dead 197 min while its Workers waited."""
    from lib.router.watchdog.snapshot import health_snapshot, needs_review
    _lead_turn(stall, stall.lead, 'lead-done', 'completed')
    snapshot = health_snapshot(stall.owner)
    [project] = snapshot['projects']
    assert project['stalled'] is True and 'needs_review' in project['stall_reason']
    assert needs_review(snapshot)['stalled_leads'] == 1
    stall.grant()
    recoveries = []
    result = _resume(stall, recover=lambda: recoveries.append('pass') or ['deferred'])
    assert result['outcome'] == 'notice_started' and recoveries == ['pass']
    assert result['recovery'] == ['deferred'] and result['replayed'] is False
    [(conversation, message, sent)] = stall.woken
    assert conversation == stall.lead and sent['inject_mode'] == ''
    assert sent['command_id'] == result['command_id'] and message['origin'] == {
        'initiator': 'peer', 'sourceConversationId': stall.watchdog['conversationId']}
    assert stall.worker in message['content'] and 'delegation to every lead' in message['content']
    [(event, audit)] = stall.audits
    assert event == 'watchdog_resume_stalled_continuation'
    assert (audit['owner'], audit['lead'], audit['idempotency_key'], audit['outcome']) == (
        stall.owner, stall.lead, 'resume-1', 'notice_started')
    assert audit['watchdog_conversation_id'] == stall.watchdog['conversationId']
    assert audit['evidence']['workers'][0]['assignment_id'] == 'assignment-1'
    # A replay carries the same command id, so the turn command never starts a second Turn.
    _resume(stall)
    assert stall.woken[1][2]['command_id'] == sent['command_id']
    _resume(stall, key='resume-2')
    assert stall.woken[2][2]['command_id'] != sent['command_id']


def test_a_continuation_the_recovery_restarts_needs_no_notice(stall):
    _lead_turn(stall, stall.lead, 'lead-done', 'completed')
    stall.grant()
    result = _resume(stall, recover=lambda: [_lead_turn(stall, stall.lead, 'continuation-wake')] and ['accepted'])
    assert result['outcome'] == 'resumed_by_continuation' and result['recovery'] == ['accepted']
    assert stall.woken == [] and [fields['outcome'] for _, fields in stall.audits] == ['resumed_by_continuation']


def test_a_busy_or_unneeded_lead_is_not_stalled(stall):
    from lib.router.watchdog.snapshot import health_snapshot, needs_review
    stall.grant()
    _lead_turn(stall, stall.lead, 'lead-running')
    [project] = health_snapshot(stall.owner)['projects']
    assert 'stalled' not in project and project['workers'] == [] and project['lead_turn']['status'] != 'completed'
    assert needs_review(health_snapshot(stall.owner))['stalled_leads'] == 0
    result = _resume(stall, recover=lambda: pytest.fail('a running lead is never recovered'))
    assert result['outcome'] == 'not_stalled' and stall.woken == []
    assert [fields['outcome'] for _, fields in stall.audits] == ['not_stalled']


def test_a_lane_that_turns_busy_before_the_notice_is_not_steered(stall):
    from lib.scheduler.conversation_dispatch import ScheduledTurnDispatch
    _lead_turn(stall, stall.lead, 'lead-done', 'completed')
    stall.grant()
    result = _resume(stall, dispatch=lambda *args, **kwargs: ScheduledTurnDispatch('busy'))
    assert result['outcome'] == 'not_stalled' and result['disposition'] == 'busy'


def test_resume_needs_a_current_lead_under_the_standing_delegation(stall):
    _lead_turn(stall, stall.lead, 'lead-done', 'completed')
    for target in (stall.worker, 'plain-chat', stall.watchdog['conversationId']):
        stall.lead = target
        with pytest.raises(PermissionError, match='current leads'):
            _resume(stall, key='not-a-lead-' + target)
    assert stall.woken == []
    outcomes = [(fields['outcome'], fields['evidence'].get('code')) for _, fields in stall.audits]
    assert outcomes == [('refused', 'not_a_lead')] * 3


def test_stranded_board_backlog_marks_idle_lead_stalled_and_never_storms_after_watchdog_notice(
        world, monkeypatch, tmp_path):
    from lib import lifecycle_approval as gate
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.router.watchdog.snapshot import health_snapshot, needs_review
    from lib.turn_initiation import INITIATOR_PEER, stamp_initiator
    from lib.turn_lifecycle import create_turn_pair

    monkeypatch.setattr(gate, '_APPROVALS_FILE', str(tmp_path / 'lifecycle_approvals.json'))
    monkeypatch.setattr(gate, '_STATE_FILE', str(tmp_path / 'lifecycle_state.json'))
    gate.set_delegation(world.owner, True, grantee={
        'kind': 'global_router', 'conversationId': world.router['conversationId'],
        'bindingRevision': world.router['revision'], 'tenant': None}, provenance={
        'kind': 'human-ui', 'ownerUserId': world.owner, 'subject': 'session-key', 'credential': 'session',
        'browser': 'fetch-metadata', 'userAgent': 'Mozilla/5.0', 'remoteAddr': '127.0.0.1'})

    lead = world.coordinator['conversationId']
    world.lead = lead
    world.audits = []
    monkeypatch.setattr('lib.router.watchdog.tools.audit_log',
                        lambda event, **fields: world.audits.append((event, fields)))

    progress = CoordinatorTaskProgress(world.owner, world.project, notify=lambda: None, arm=lambda *a: None)
    scope = {'owner': world.owner, 'projectPath': world.project,
             'coordinatorId': lead, 'bindingRevision': world.coordinator['revision']}
    # Publish a board with 1 stalled in_progress (ready_to_dispatch), 1 ready pending, and 1 owner wait.
    published = progress.publish(scope, {'summary': 'Backlog awaiting parallel dispatch', 'tasks': [
        {'title': 'Build storage adapter', 'status': 'in_progress',
         'blocker': {'kind': 'next_action', 'action': 'Dispatch Worker for storage adapter'}},
        {'title': 'Audit benchmark matrix', 'status': 'pending',
         'blocker': {'kind': 'next_action', 'action': 'Dispatch Worker for benchmark matrix'}},
        {'title': 'Wait for owner choice', 'status': 'pending',
         'blocker': {'kind': 'needs_owner_decision', 'questionId': 'q-1', 'question': 'Ship now?'}},
    ]})
    key_stalled, key_ready, _ = published['taskKeys']
    _lead_turn(world, lead, 'lead-idle-human', 'completed')

    snap = health_snapshot(world.owner)
    [project] = snap['projects']
    bp = project['board_progress']
    assert bp['in_progress_total'] == 1 and bp['in_progress_active'] == 0
    assert bp['stalled_in_progress'] == 1 and bp['ready_to_dispatch_pending'] == 1
    assert [row['task_key'] for row in bp['actionable_tasks']] == [key_stalled, key_ready]
    assert project['stalled'] is True
    assert 'task board' in project['stall_reason']
    assert needs_review(snap)['stalled_leads'] == 1

    # Resume sends one audited notice naming both stranded board tasks.
    result = _resume(world, key='board-backlog-1')
    assert result['outcome'] == 'notice_started'
    [(conversation, message, _)] = world.woken
    assert conversation == lead
    assert 'Build storage adapter' in message['content'] and key_stalled in message['content']
    assert 'Audit benchmark matrix' in message['content'] and key_ready in message['content']
    assert 'board_task_keys' in message['content']

    # Once the lead runs and completes a Turn triggered by the Watchdog notice without starting
    # Workers, the next snapshot does NOT mark it stalled again (zero wake storms).
    pair = create_turn_pair(
        lead, user_id=world.owner, command_id='lead-watchdog-reply',
        input_projection=stamp_initiator({
            'content': message['content'],
            'origin': {'initiator': INITIATOR_PEER,
                       'sourceConversationId': world.watchdog['conversationId']},
        }, INITIATOR_PEER), config={})
    world.client(write=True).command('turn.event.record', {
        'attempt_id': pair['attempt']['attemptId'], 'user_id': world.owner, 'terminal': True,
        'status': 'completed', 'projection': {'content': 'Reviewed backlog.'},
        'settlement': {'outcome': 'completed', 'cause': 'test'}}, 'settle-lead-watchdog-reply')

    after = health_snapshot(world.owner)
    [project_after] = after['projects']
    assert 'stalled' not in project_after
    assert needs_review(after)['stalled_leads'] == 0

    # A board with only owner/external waits or unverified rows never triggers board stall.
    progress.publish(scope, {'summary': 'Only owner wait and unverified', 'tasks': [
        {'title': 'Wait for owner choice', 'status': 'pending',
         'blocker': {'kind': 'needs_owner_decision', 'questionId': 'q-1', 'question': 'Ship now?'}},
        {'title': 'Legacy unlinked row', 'status': 'in_progress'},
    ]})
    _lead_turn(world, lead, 'lead-idle-human-2', 'completed')
    quiet = health_snapshot(world.owner)
    [project_quiet] = quiet['projects']
    assert project_quiet['board_progress']['stalled_in_progress'] == 0
    assert project_quiet['board_progress']['ready_to_dispatch_pending'] == 0
    assert project_quiet['board_progress']['unverified_in_progress'] == 1
    assert 'stalled' not in project_quiet
    assert needs_review(quiet)['stalled_leads'] == 0
