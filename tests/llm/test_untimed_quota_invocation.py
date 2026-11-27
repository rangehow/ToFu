"""Untimed provider quota recovery through the actual invocation and dispatch.

The storage, task lifecycle, root loop, dispatcher and reaper are real.  The
only remote model transport is a synthetic in-process function: no external
provider, credential, or production database is used.  The test deliberately
uses no Retry-After, reset header or reset body field.
"""
from __future__ import annotations

import threading
import time
import uuid

import pytest

from tests.llm.test_llm_replay_scenarios import _install_replay_route, _make_task

pytest_plugins = ('tests._chat_sidecar',)
pytestmark = [pytest.mark.unit, pytest.mark.usefixtures('chat_sidecar')]


@pytest.fixture(autouse=True)
def _clear_dispatcher(monkeypatch, tmp_path):
    import lib.key_stats as key_stats
    from lib.llm_dispatch.factory import _default_factory
    from lib.model_routing.health import reset_owner_health_registries

    monkeypatch.setattr(key_stats, '_STATS_PATH', str(tmp_path / 'key_stats.json'))
    monkeypatch.setattr(_default_factory, '_instance', None)
    reset_owner_health_registries()
    yield
    reset_owner_health_registries()


def _wait_for(predicate, seconds=12):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.01)
    return False


@pytest.mark.parametrize('quota_kind', [
    'balance429', 'balance402', 'subscription', 'subscription-bound',
])
def test_untimed_quota_wait_recovers_in_same_invocation(monkeypatch, quota_kind):
    """A quota-limited turn remains visible and resumes without a human retry."""
    from lib.llm.llm_errors import RateLimitError
    from lib.llm.stream_result import ProviderStreamResult
    from lib.tasks_pkg.invocation import execute_invocation, ROOT_INVOCATION_POLICY
    from lib.tasks_pkg.manager import list_running_tasks, reap_stuck_running_tasks

    _install_replay_route()
    task = _make_task('cv-untimed-' + uuid.uuid4().hex[:10],
                      'Return a short acknowledgement.', None)
    task['config'].update(disableModelFallback=True, disableAutoTurnRetry=True)
    if quota_kind == 'subscription-bound':
        # Install a synthetic account binding on the fake configured slot.
        # No credential is read or sent by the fake transport. The non-bound
        # case exercises the other routing branch.
        from lib.model_routing.repository import OwnerBoundary
        from lib.oauth.accounts import AccountBinding
        from lib.llm_dispatch import get_dispatcher
        dispatcher = get_dispatcher()
        dispatcher.initialize()
        candidates = [item for item in dispatcher.slots
                      if item.routing_provider_id == 'replay-provider']
        assert len(candidates) == 1
        slot = candidates[0]
        slot.oauth = 'codex'
        slot.routing_owner_user_id = 1
        slot.subscription_account = (
            AccountBinding(OwnerBoundary.create(1), 'codex',
                           'oa_' + 'a' * 32, 'oauth_' + 'a' * 32), None)
        slot.subscription_account_rotation = True
    from tests.support.chat_tasks import isolated_reaper_registry
    reaper_registry = isolated_reaper_registry(monkeypatch)
    reaper_registry[task['id']] = task
    recovered = threading.Event()
    requests = []
    errors = []

    def synthetic_provider(body, *, on_content=None, **kwargs):
        requests.append({'recovered': recovered.is_set(), 'at': time.monotonic()})
        if not recovered.is_set():
            if quota_kind.startswith('balance'):
                status = 402 if quota_kind == 'balance402' else 429
                raise RateLimitError('insufficient_quota', status_code=status,
                                     is_quota=True)
            raise RateLimitError('usage_limit_reached', status_code=429,
                                 is_subscription_quota=True)
        if on_content:
            on_content('Quota recovered.')
        return ProviderStreamResult.from_legacy(
            {'role': 'assistant', 'content': 'Quota recovered.'}, 'stop',
            {'prompt_tokens': 12, 'completion_tokens': 3})

    monkeypatch.setattr('lib.llm.stream_chat', synthetic_provider)

    def run():
        try:
            execute_invocation(task, policy=ROOT_INVOCATION_POLICY)
        except BaseException as exc:
            errors.append(exc)

    worker = threading.Thread(target=run, daemon=True)
    worker.start()
    try:
        assert _wait_for(lambda: requests), 'provider was not reached'
        # Wait for the first rejection to either be published as a wait, or
        # for the actual invocation to settle.  One provider outcome cannot
        # be extrapolated into a synthetic five-hour wait.
        _wait_for(lambda: task.get('_providerWait') or not worker.is_alive(), 3)
        projection = [row for row in list_running_tasks(user_id=1)
                      if row.get('convId') == task.get('convId')]
        before_alive = worker.is_alive()
        before_status = task.get('status')
        before_error_kind = (task.get('error') or {}).get('kind')
        before_requests = len(requests)
        reaped = reap_stuck_running_tasks()
        # Simulate provider-side top-up without changing local credential,
        # restarting the application, or manually retrying the task.
        recovered.set()
        finished = _wait_for(lambda: not worker.is_alive(), 8)
        worker.join(0.2)
        print('OBSERVATION', quota_kind, 'before_status=', before_status,
              'before_alive=', before_alive, 'before_requests=', before_requests,
              'waitingFor=', bool(projection and projection[0].get('waitingFor')),
              'before_error=', before_error_kind, 'reaped=', reaped,
              'after_status=', task.get('status'), 'after_requests=', len(requests),
              'recovered_calls=', sum(item['recovered'] for item in requests),
              'rejected_usage=unreported')
        assert before_alive, 'untimed quota failed the original invocation'
        assert before_status == 'running'
        assert projection and projection[0].get('waitingFor'), \
            'owner must see provider quota waiting, not an ordinary busy task'
        waiting = projection[0]['waitingFor']
        assert 'reset time' in waiting['detail'] and 'until' not in waiting
        assert waiting.get('nextCheckAt') is not None
        assert waiting['requiresUserAction'] is False
        assert before_requests == 1 and len(requests) == 2
        assert reaped == 0
        assert finished, 'no automatic recovery'
        assert not errors
        assert task.get('status') == 'done', task.get('error')
        assert len(requests) > before_requests
        assert 'Quota recovered.' in task.get('content', '')
    finally:
        recovered.set()
        task['aborted'] = True
        event = task.get('abort_event')
        if event:
            event.set()
        worker.join(5)


def test_stop_terminates_untimed_subscription_retry(monkeypatch):
    """A user Stop still wins while the provider repeatedly returns 429."""
    from lib.llm.llm_errors import RateLimitError
    from lib.tasks_pkg.invocation import execute_invocation, ROOT_INVOCATION_POLICY
    from lib.tasks_pkg.manager import abort_running_tasks_for_conv

    _install_replay_route()
    task = _make_task('cv-quota-stop-' + uuid.uuid4().hex[:10],
                      'Return a short acknowledgement.', None)
    task['config'].update(disableModelFallback=True, disableAutoTurnRetry=True)
    calls, errors = [], []

    def synthetic_provider(body, **kwargs):
        calls.append(time.monotonic())
        raise RateLimitError('usage_limit_reached', status_code=429,
                             is_subscription_quota=True)

    monkeypatch.setattr('lib.llm.stream_chat', synthetic_provider)

    def run():
        try:
            execute_invocation(task, policy=ROOT_INVOCATION_POLICY)
        except BaseException as exc:
            errors.append(exc)

    worker = threading.Thread(target=run, daemon=True)
    worker.start()
    try:
        assert _wait_for(lambda: len(calls) >= 2), 'expected repeated 429'
        stopped = abort_running_tasks_for_conv(
            task['convId'], user_id=1, reason='user_abort')
        worker.join(8)
        after_stop = len(calls)
        assert stopped == 1
        assert not worker.is_alive(), 'Stop did not interrupt the wait'
        assert not errors
        assert task.get('aborted') is True
        time.sleep(0.2)
        assert len(calls) == after_stop, 'a stopped task called the provider again'
        print('STOP', 'status=', task.get('status'), 'requests=', after_stop,
              'aborted=', task.get('aborted'))
    finally:
        task['aborted'] = True
        event = task.get('abort_event')
        if event:
            event.set()
        worker.join(5)


def test_five_hour_provider_named_hold_with_real_invocation(monkeypatch):
    """A named five-hour window is the positive control, with fake lane time."""
    from lib.http_transport import provider_pacing
    from lib.http_transport.provider_pacing import ProviderPacer, RateSignals
    from lib.llm.stream_result import ProviderStreamResult
    from lib.llm_dispatch import get_dispatcher
    from lib.tasks_pkg.invocation import execute_invocation, ROOT_INVOCATION_POLICY
    from lib.tasks_pkg.manager import list_running_tasks, reap_stuck_running_tasks
    from tests.support.chat_tasks import isolated_reaper_registry

    _install_replay_route()
    dispatcher = get_dispatcher()
    lane = ('test-provider', 'test-credential', 'test-model')
    clock = [1000.0]
    pacer = ProviderPacer(clock=lambda: clock[0])
    seed = pacer.join(lane, window_s=60.0)
    assert seed.poll()[0] == 0
    seed.rejected(RateSignals(retry_after_s=5 * 3600.0))
    monkeypatch.setattr(provider_pacing, '_shared', pacer)
    monkeypatch.setattr(dispatcher, 'pacing_lane', lambda slot: lane)
    task = _make_task('cv-five-hour-' + uuid.uuid4().hex[:10],
                      'Return a short acknowledgement.', None)
    task['config'].update(disableModelFallback=True, disableAutoTurnRetry=True)
    reaper_registry = isolated_reaper_registry(monkeypatch)
    reaper_registry[task['id']] = task
    calls, errors = [], []

    def synthetic_provider(body, *, on_content=None, **kwargs):
        calls.append(clock[0])
        if on_content:
            on_content('Named window recovered.')
        return ProviderStreamResult.from_legacy(
            {'role': 'assistant', 'content': 'Named window recovered.'}, 'stop',
            {'prompt_tokens': 12, 'completion_tokens': 3})

    monkeypatch.setattr('lib.llm.stream_chat', synthetic_provider)

    def run():
        try:
            execute_invocation(task, policy=ROOT_INVOCATION_POLICY)
        except BaseException as exc:
            errors.append(exc)

    worker = threading.Thread(target=run, daemon=True)
    worker.start()
    try:
        assert _wait_for(lambda: task.get('_providerWait'))
        marker = task['_providerWait']
        assert marker['until'] - time.time() > 4 * 3600
        projection = [row for row in list_running_tasks(user_id=1)
                      if row.get('convId') == task.get('convId')]
        assert projection and projection[0]['waitingFor']['reason'] == 'quota'
        assert calls == []
        # Let the gate's own fake clock pass 30 minutes without opening it.
        clock[0] += 1801
        with pacer._lock:
            pacer._pump_locked(pacer._lanes[lane], clock[0])
        task['_t_last_event'] = task['_dispatch_heartbeat'] = time.time() - 1801
        assert reap_stuck_running_tasks() == 0
        assert calls == [] and worker.is_alive()
        clock[0] += 5 * 3600
        with pacer._lock:
            pacer._pump_locked(pacer._lanes[lane], clock[0])
        worker.join(8)
        assert not worker.is_alive()
        assert not errors
        assert task.get('status') == 'done', task.get('error')
        assert calls == [clock[0]]
        print('FIVE_HOUR', 'reaped=', 0, 'calls_while_waiting=', 0,
              'calls_after_open=', len(calls), 'status=', task.get('status'))
    finally:
        task['aborted'] = True
        event = task.get('abort_event')
        if event:
            event.set()
        with pacer._lock:
            clock[0] += 5 * 3600
            pacer._pump_locked(pacer._lanes[lane], clock[0])
        worker.join(5)


@pytest.mark.parametrize('kind', ['invalid401', 'permission403', 'unsupported'])
def test_non_quota_failures_do_not_become_quota_waits(monkeypatch, kind):
    """An invalid credential, forbidden model, or missing route is not quota."""
    from lib.llm.llm_errors import ModelRouteMissingError, PermissionError_
    from lib.tasks_pkg.invocation import execute_invocation, ROOT_INVOCATION_POLICY

    _install_replay_route()
    task = _make_task('cv-not-quota-' + uuid.uuid4().hex[:10],
                      'Return a short acknowledgement.', None)
    task['config'].update(disableModelFallback=True, disableAutoTurnRetry=True)
    calls = []

    def synthetic_provider(body, **kwargs):
        calls.append(kind)
        if kind == 'invalid401':
            raise PermissionError_('invalid credential', status_code=401)
        if kind == 'permission403':
            raise PermissionError_('model access forbidden', status_code=403)
        raise ModelRouteMissingError('unsupported model', status_code=404)

    monkeypatch.setattr('lib.llm.stream_chat', synthetic_provider)
    execute_invocation(task, policy=ROOT_INVOCATION_POLICY)
    assert task['status'] == 'error'
    assert (task.get('error') or {}).get('kind') not in ('quota', 'ratelimit')
    assert not task.get('_providerWait')
    assert calls == [kind]
    print('NON_QUOTA', kind, 'status=', task['status'],
          'kind=', task['error']['kind'], 'requests=', len(calls))


@pytest.mark.parametrize('provider_reset', [False, True], ids=['untimed', 'official-reset'])
def test_next_round_retains_completed_tool_through_wait_and_recovery(
        monkeypatch, tmp_path, provider_reset):
    """Real tool + unchanged model round; simulate the entire quota clock.

    Advance the clock at the blocking wait site (not the pick, reaper,
    result store, event projection, or tool). The separate Stop test uses
    the real blocking wait. Never turn an elapsed real-time sleep into a
    model retry assumption.
    """
    import json
    from lib.http_transport import provider_pacing
    from lib.http_transport.provider_pacing import ProviderPacer, RateSignals
    from lib.llm.llm_errors import RateLimitError
    from lib.llm.stream_result import ProviderStreamResult
    from lib.llm_dispatch import _api_contention, _quota_recovery, slot
    from lib.llm_dispatch._route_unavailable import ROUTE_UNAVAILABLE_BACKOFF_S
    from lib.tasks_pkg import provider_wait
    from lib.tasks_pkg.invocation import execute_invocation, ROOT_INVOCATION_POLICY
    from lib.tasks_pkg.manager import list_running_tasks, reap_stuck_running_tasks
    from lib.tasks_pkg.manager import _maintenance, _registry
    from tests.llm.test_llm_replay_scenarios import _durable_events
    from tests.support.chat_tasks import isolated_reaper_registry

    project = tmp_path / 'project'
    project.mkdir()
    marker_file = project / 'marker.txt'
    _install_replay_route()
    task = _make_task('cv-quota-next-' + uuid.uuid4().hex[:10],
                      'Append the marker once, then confirm.', project)
    task['config'].update(disableModelFallback=True, disableAutoTurnRetry=True)
    reaper_registry = isolated_reaper_registry(monkeypatch)
    reaper_registry[task['id']] = task
    calls, waits = [], []
    invocation_id = task['id']
    duration = 5 * 3600
    count_refusals = 1 if provider_reset else len(ROUTE_UNAVAILABLE_BACKOFF_S) + 1

    class Clock:
        now = time.time()

        def time(self):
            return self.now

        def __getattr__(self, name):
            return getattr(time, name)

    clock = Clock()
    for module in (_quota_recovery, _api_contention, provider_wait, _maintenance, _registry, slot):
        monkeypatch.setattr(module, 'time', clock)
    monkeypatch.setattr(provider_pacing, '_shared', ProviderPacer(clock=clock.time))

    def synthetic_provider(body, *, on_content=None, on_tool_call_ready=None, **kwargs):
        calls.append(clock.time())
        if len(calls) == 1:
            call = {
                'id': 'append-once', 'type': 'function',
                'function': {'name': 'write_file', 'arguments': json.dumps({
                    'description': 'Append the synthetic marker once',
                    'path': 'marker.txt', 'content': 'one append\n', 'append': True,
                })},
            }
            if on_tool_call_ready:
                on_tool_call_ready(call)
            return ProviderStreamResult.from_legacy(
                {'role': 'assistant', 'content': '', 'tool_calls': [call]}, 'tool_calls',
                {'prompt_tokens': 20, 'completion_tokens': 7})
        outputs = [row for row in body['messages'] if row['role'] == 'tool']
        assert [row['tool_call_id'] for row in outputs] == ['append-once']
        assert marker_file.read_text() == 'one append\n'
        if len(calls) <= count_refusals + 1:
            error = RateLimitError('synthetic subscription capacity', status_code=429,
                                   is_subscription_quota=True)
            if provider_reset:
                error.provider_rate_signals = RateSignals(retry_after_s=duration)
            raise error
        if on_content:
            on_content('The marker was appended once; the task resumed after the wait.')
        return ProviderStreamResult.from_legacy(
            {'role': 'assistant',
             'content': 'The marker was appended once; the task resumed after the wait.'}, 'stop',
            {'prompt_tokens': 28, 'completion_tokens': 4})

    def advance_wait(openings, seconds, *, state, abort_check, **kwargs):
        assert len(waits) < count_refusals, 'unexpected extra probe'
        assert not abort_check()
        waiting = next(row['waitingFor'] for row in list_running_tasks(user_id=1)
                       if row['taskId'] == invocation_id)
        assert ('until' in waiting) is provider_reset
        assert ('nextCheckAt' in waiting) is not provider_reset
        waits.append(seconds)
        if provider_reset:
            clock.now += 1801
        else:
            clock.now += seconds / 2
        task['_t_last_event'] = task['_dispatch_heartbeat'] = clock.now - 1801
        previous = len(calls)
        assert reap_stuck_running_tasks() == 0
        assert task['status'] == 'running' and not task.get('aborted')
        assert len(calls) == previous
        clock.now += seconds - (1801 if provider_reset else seconds / 2)
        return False

    monkeypatch.setattr('lib.llm.stream_chat', synthetic_provider)
    monkeypatch.setattr(_api_contention, '_await_gate_openings', advance_wait)
    execute_invocation(task, policy=ROOT_INVOCATION_POLICY)
    assert task.get('status') == 'done' and not task.get('error'), task.get('error')
    assert [row['toolName'] for row in task['toolRounds']] == ['write_file']
    assert marker_file.read_text() == 'one append\n'
    assert len(calls) == count_refusals + 2
    assert waits == ([duration] if provider_reset else
                     [*ROUTE_UNAVAILABLE_BACKOFF_S, ROUTE_UNAVAILABLE_BACKOFF_S[-1]])
    events = _durable_events(task)
    assert len([event for event in events if event['type'] == 'done']) == 1
    known_usage = [(row['tokensIn'], row['tokensOut']) for row in events if row['type'] == 'round_usage']
    assert known_usage == [(20, 7), (28, 4)]
    assert task['id'] == invocation_id
    assert not task.get('_providerWait')
    print('CHECKPOINT', 'named_reset=', provider_reset, 'waits=', waits,
          'requests=', len(calls), 'refusals=', count_refusals, 'tool_appends=1 reaped=0',
          'known_usage=', known_usage)
