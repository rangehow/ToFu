"""A provider quota hold is a first-class wait, not a model call or a wedge.

Executable specification for ``tasks_pkg.provider_wait`` at its real wait site
(``_wait_for_paced_send``): a 429 whose provider body names a reset parks the
slot for that window; the dispatch blocks on the pacing lane's own signal, the
task publishes ``_providerWait`` (so the reaper explains instead of reaping),
and when the provider window opens the SAME dispatch resumes and succeeds.
While the task waits, no model/transport call is made.
"""
from __future__ import annotations

from contextlib import contextmanager
import threading
import time

import pytest

pytestmark = pytest.mark.unit


def _make_slot(model='qwen-plus', key='k0'):
    from lib.llm_dispatch.slot import Slot
    return Slot(key_name=key, api_key='sk-test-1234', model=model,
                capabilities={'text'})


class _PacedFakeDispatcher:
    """One slot on one provider pacing lane; no real provider or key."""

    def __init__(self, slot, lane):
        self._slot = slot
        self._lane = lane
        self.slots = [slot]
        self.picks = 0

    def pick_and_reserve(self, **_kwargs):
        self.picks += 1
        self._slot.record_request()
        return self._slot

    def has_capable_slots(self, *_args, **_kwargs):
        return True

    def summarize_slots(self, *_args, **_kwargs):
        return 'paced-fake'

    def pacing_lane(self, _slot):
        return self._lane


def _task():
    """A registered live task: phase publication needs a real event owner."""
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    task = chat_task_runtime.create(user_id=1)
    task['status'] = 'running'
    return task


def test_provider_hold_waits_without_a_model_call_then_resumes(monkeypatch):
    """429 + provider reset -> waiting -> the same dispatch resumes and succeeds."""
    from lib.http_transport import provider_pacing
    from lib.http_transport.provider_pacing import ProviderPacer, RateSignals
    from lib.llm_dispatch import _api_stream

    lane = ('fake-provider', 'cred-1', 'qwen-plus')
    fake_now = [1000.0]
    pacer = ProviderPacer(clock=lambda: fake_now[0])

    # Arm the lane exactly as a refused send would: the provider named a
    # three-hour reset. The next send on this lane must wait it out.
    seed = pacer.join(lane, window_s=60.0)
    assert seed.poll()[0] == 0
    seed.rejected(RateSignals(retry_after_s=10800.0))
    monkeypatch.setattr(provider_pacing, '_shared', pacer)

    slot = _make_slot()
    dispatcher = _PacedFakeDispatcher(slot, lane)
    monkeypatch.setattr(_api_stream, 'get_dispatcher', lambda: dispatcher)

    import lib.llm as llm_mod
    calls = []

    def _stream(body, **_kwargs):
        calls.append(body)
        return 'resumed', 'stop', {'completion_tokens': 2}

    monkeypatch.setattr(llm_mod, 'stream_chat', _stream)

    task = _task()
    waiting = threading.Event()

    @contextmanager
    def _scope(seconds, *, reason='', cause=None, announce=True):
        from lib.tasks_pkg.provider_wait import provider_wait
        with provider_wait(
                task, seconds, reason=reason, model='qwen-plus',
                provider='fake-provider', announce=announce):
            waiting.set()
            yield

    results, errors = [], []

    def _run():
        try:
            results.append(_api_stream.dispatch_stream(
                [{'role': 'user', 'content': 'go'}],
                log_prefix='[pw]', provider_wait_scope=_scope))
        except BaseException as exc:  # pragma: no cover - asserted below
            errors.append(exc)

    worker = threading.Thread(target=_run, daemon=True)
    worker.start()
    assert waiting.wait(5), 'dispatch never entered the provider wait'

    marker = task.get('_providerWait')
    assert marker is not None, 'a provider hold must publish the waiting state'
    assert marker['reason'] == 'quota'
    assert marker['until'] - time.time() > 3000
    # Cost assertion: while the task waits on the provider's own signal, it
    # makes no transport/model call and spends no token.
    assert calls == []
    assert worker.is_alive()
    events = [e for e in task['events'] if e.get('type') == 'phase']
    assert events and events[-1]['detailKey'] == 'stream.phase.waitingQuotaReset'
    assert events[-1]['detailArgs']['until']
    assert 'no action is needed' in events[-1]['detail']

    # The provider window opens: advance the lane's own clock and wake it.
    fake_now[0] += 10801.0
    with pacer._lock:
        pacer._pump_locked(pacer._lanes[lane], fake_now[0])
    worker.join(5)
    assert not worker.is_alive(), 'dispatch did not resume after the provider reset'
    assert not errors, errors
    assert len(calls) == 1, 'the resumed dispatch must make exactly one model call'
    assert results and results[0][0] == 'resumed'
    assert task.get('_providerWait') is None, 'the wait marker clears on resume'


def test_short_provider_hold_sets_the_state_without_phase_spam():
    """A brief hold is still a wait; it just does not need a long-wait frame."""
    from lib.tasks_pkg.provider_wait import (
        PROVIDER_WAIT_KEY, live_provider_wait, provider_wait,
    )
    task = _task()
    with provider_wait(task, 2.0, reason='rate_limit', model='m'):
        assert live_provider_wait(task) is not None
        assert not [e for e in task['events'] if e.get('type') == 'phase']
    assert task.get(PROVIDER_WAIT_KEY) is None


class _CooldownFakeDispatcher:
    """One slot that parks on the provider's reset and then becomes eligible."""

    def __init__(self, slot):
        self.slot = slot
        self.slots = [slot]

    def pick_and_reserve(self, **_kwargs):
        if self.slot.cooldown_until > time.time():
            return None
        self.slot.record_request()
        return self.slot

    def has_capable_slots(self, *_args, **_kwargs):
        # A cooling slot is still capable; that is the all-slots-cooling wait.
        return True

    def summarize_slots(self, *_args, **_kwargs):
        return 'cooldown-fake'

    def note_shared_contention(self, _slot):
        pass

    def dominant_cooldown_cause(self, _capability='text', **_kwargs):
        return 'quota' if self.slot.cooldown_reason == 'quota' else ''

    def cooling_cause_summary(self, *_args, **_kwargs):
        return {'quota'} if self.slot.cooldown_reason == 'quota' else set()


def test_opencode_go_429_parks_then_waits_and_resumes(monkeypatch):
    """The incident path: prose 429 reset -> slot parked -> waiting HUD
    (reset clock + recharge hint) -> the same dispatch resumes and succeeds."""
    from lib.llm_dispatch import _api_stream
    from lib.llm.llm_errors import RateLimitError

    slot = _make_slot()
    dispatcher = _CooldownFakeDispatcher(slot)
    monkeypatch.setattr(_api_stream, 'get_dispatcher', lambda: dispatcher)
    monkeypatch.setattr('lib.llm_dispatch._api_stream.time.sleep',
                        lambda *_a, **_k: None)
    for name, value in (
            ('lib.key_stats.is_key_enabled', lambda *a, **k: True),
            ('lib.key_stats.record_outcome', lambda *a, **k: None),
            ('lib.key_stats.record_rate_limit', lambda *a, **k: False)):
        monkeypatch.setattr(name, value)

    calls = []

    def _stream(body, **_kwargs):
        calls.append(body)
        if len(calls) == 1:
            raise RateLimitError(
                'API HTTP 429: OpenCode Go usage limit reached (5-hour, '
                'resets in 3h 21m). To keep going now, turn on Extra Usage '
                'or upgrade to Go Plus.',
                status_code=429)
        return 'resumed', 'stop', {'completion_tokens': 2}

    import lib.llm as llm_mod
    monkeypatch.setattr(llm_mod, 'stream_chat', _stream)

    waits = []
    calls_at_first_wait = []

    def _on_waiting(*, status=None, elapsed=None, slot=None):
        # The dispatch swallows an observer exception, so assert AFTER the
        # dispatch instead of leaving a failed assertion to look like a hang.
        waits.append(status)
        calls_at_first_wait.append(len(calls))
        if len(waits) == 1:
            # The provider window opens (or the owner tops up): the same
            # dispatch continues; no new task, retry loop or model route.
            dispatcher.slot.cooldown_until = 0.0
            dispatcher.slot.cooldown_reason = ''

    msg, finish, _usage = _api_stream.dispatch_stream(
        [{'role': 'user', 'content': 'go'}], log_prefix='[t]',
        on_waiting=_on_waiting)

    assert (msg, finish) == ('resumed', 'stop')
    assert len(calls) == 2, 'the parked window must not make extra model calls'
    assert calls_at_first_wait[0] == 1, 'waiting must not make a model call'
    assert waits and waits[0].cooldown_cause == 'quota'
    assert waits[0].cooldown_until > time.time() + 3 * 3600
    assert waits[0].requires_user_action is True

    # The HUD frame names the reset clock and the recharge/upgrade action.
    from lib.tasks_pkg.manager._stream import _waiting_phase_fields
    _phase, key, detail, args = _waiting_phase_fields(
        waits[0], 'waiting_slot', label='qwen-plus', secs=42, idle_secs=42)
    assert key == 'stream.phase.waitingQuotaResetAction'
    assert args['until']
    assert 'resume sooner' in detail


def test_quota_wait_phase_names_reset_and_action():
    """The HUD frame names the provider reset and whether the user can act."""
    import json
    import os
    from lib.llm_dispatch._api_errors import DispatchWaitStatus
    from lib.tasks_pkg.manager._stream import _waiting_phase_fields

    until = time.time() + 3600
    base = DispatchWaitStatus(
        kind='waiting_slot', request_elapsed_s=42,
        cooldown_cause='quota', cooldown_until=until)
    phase, key, detail, args = _waiting_phase_fields(
        base, 'waiting_slot', label='deepseek-v4.1-flash', secs=42, idle_secs=42)
    assert phase == 'waiting_model'
    assert key == 'stream.phase.waitingQuotaReset'
    assert args['until'] and args['elapsed'] == 42
    assert 'no action is needed' in detail

    action = DispatchWaitStatus(
        kind='waiting_slot', request_elapsed_s=42, cooldown_cause='quota',
        cooldown_until=until, requires_user_action=True)
    _phase, key, detail, args = _waiting_phase_fields(
        action, 'waiting_slot', label='deepseek-v4.1-flash', secs=42, idle_secs=42)
    assert key == 'stream.phase.waitingQuotaResetAction'
    assert 'resume sooner' in detail and args['until']

    # The per-slice wait tick must read the SAME provider deadline, not
    # replace it with a generic "waiting" frame.
    from lib.llm_dispatch._api_retry_state import DispatchRetryState
    state = DispatchRetryState()
    state.provider_wait_until = until
    tick = state.wait_status(cooldown_cause='rate_limit')
    assert tick.cooldown_until == until
    _phase, tick_key, tick_detail, tick_args = _waiting_phase_fields(
        tick, 'waiting_slot', label='deepseek-v4.1-flash', secs=42, idle_secs=42)
    assert tick_key in ('stream.phase.waitingQuotaReset',
                        'stream.phase.waitingQuotaResetAction')
    assert tick_args['until'] == args['until']

    root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    for locale in ('zh', 'en'):
        with open(os.path.join(root, 'frontend', 'src', 'i18n', 'locales',
                               f'{locale}.json'), encoding='utf-8') as handle:
            data = json.load(handle)
        for candidate in ('stream.phase.waitingQuotaReset',
                          'stream.phase.waitingQuotaResetAction'):
            text = data[candidate]
            assert '{model}' in text and '{elapsed}' in text and '{until}' in text


def test_quota_wait_phase_keeps_a_multi_day_provider_reset():
    """A weekly provider window is shown with its date, not truncated to a day."""
    from lib.llm_dispatch._api_errors import DispatchWaitStatus
    from lib.tasks_pkg.manager._stream import _waiting_phase_fields

    until = time.time() + 5 * 86400
    status = DispatchWaitStatus(
        kind='waiting_slot', request_elapsed_s=42,
        cooldown_cause='quota', cooldown_until=until)
    _phase, key, _detail, args = _waiting_phase_fields(
        status, 'waiting_slot', label='gpt-6.1-terra', secs=42, idle_secs=42)
    assert key == 'stream.phase.waitingQuotaReset'
    # Across days the HUD names the date; "HH:MM" alone would be ambiguous.
    assert len(args['until']) == 11 and args['until'][2] == '-'


def test_provider_wait_snapshot_names_the_deadline_and_action():
    from lib.tasks_pkg.provider_wait import provider_wait, provider_wait_snapshot
    task = _task()
    with provider_wait(task, 7200.0, reason='quota', model='deepseek-v4.1-flash',
                       provider='opencode_go', action='recharge',
                       action_hint='turn on Extra Usage or upgrade'):
        snapshot = provider_wait_snapshot(task)
    assert snapshot['model'] == 'deepseek-v4.1-flash'
    assert snapshot['reason'] == 'quota'
    assert snapshot['requiresUserAction'] is True
    assert 7100 < snapshot['secondsRemaining'] <= 7200
    assert 'Extra Usage' in snapshot['detail']


class _Clock:
    """The wait's own wall clock: only this test advances it."""

    def __init__(self, now):
        self.now = now

    def time(self):
        return self.now


class _ClockTime:
    """A module-shaped clock with fake ``time()`` and the real helpers."""

    def __init__(self, clock):
        self._clock = clock

    def time(self):
        return self._clock.now

    def __getattr__(self, name):
        return getattr(time, name)


@pytest.fixture()
def provider_clock(monkeypatch):
    """Make the provider wait, its phase frame and the reaper share one clock."""
    import lib.tasks_pkg.manager._events as task_events
    import lib.tasks_pkg.manager._maintenance as maintenance
    import lib.tasks_pkg.provider_wait as provider_wait

    clock = _Clock(1_700_000_000.0)
    fake = _ClockTime(clock)
    monkeypatch.setattr(provider_wait, 'time', fake)
    monkeypatch.setattr(maintenance, 'time', fake)
    monkeypatch.setattr(task_events, 'time', fake)
    return clock


def test_429_reset_three_hours_out_waits_through_reaper_threshold_and_resumes(
        monkeypatch, provider_clock):
    """429 + 3 h reset: cross the silence threshold without a lost worker,
    keep the wait visible, then resume the SAME invocation at the reset.

    The reaper and the provider-wait marker read one injected wall clock, so
    advancing it past ``TOFU_STUCK_TASK_MAX_SILENT_SECS`` is deterministic.
    Every model/transport call is faked: only the wait, its publication and
    the liveness verdict are real.
    """
    from lib.http_transport import provider_pacing
    from lib.http_transport.provider_pacing import ProviderPacer, RateSignals
    from lib.llm_dispatch import _api_stream
    from lib.tasks_pkg.manager import _maintenance
    from lib.tasks_pkg.provider_wait import (
        live_provider_wait, provider_wait, provider_wait_snapshot,
    )
    from tests.support.chat_tasks import (
        chat_task_registry, isolated_reaper_registry,
    )

    monkeypatch.setenv('TOFU_STUCK_TASK_MAX_SILENT_SECS', '1800')
    lane = ('fake-provider', 'cred-1', 'qwen-plus')
    fake_now = provider_clock
    pacer = ProviderPacer(clock=fake_now.time)

    # The provider's answer: a 429 whose reset is three hours out.
    seed = pacer.join(lane, window_s=60.0)
    assert seed.poll()[0] == 0
    seed.rejected(RateSignals(retry_after_s=3 * 3600.0))
    monkeypatch.setattr(provider_pacing, '_shared', pacer)

    slot = _make_slot()
    dispatcher = _PacedFakeDispatcher(slot, lane)
    monkeypatch.setattr(_api_stream, 'get_dispatcher', lambda: dispatcher)

    import lib.llm as llm_mod
    calls = []

    def _stream(body, **_kwargs):
        calls.append(body)
        return 'resumed', 'stop', {'completion_tokens': 2}

    monkeypatch.setattr(llm_mod, 'stream_chat', _stream)

    task = _task()
    # Both liveness clocks are already past the ordinary silence bound when
    # the 429 arrives, exactly like a long-running turn.
    task.update(created_at=fake_now.now - 400,
                _t_last_event=fake_now.now - 400,
                _dispatch_heartbeat=fake_now.now - 400)
    task_id = task['id']
    reaper_tasks = isolated_reaper_registry(monkeypatch)
    monkeypatch.setattr(_maintenance, '_finalize_reaped_stuck_task',
                        lambda _task: None, raising=True)
    waiting = threading.Event()
    results, errors = [], []

    @contextmanager
    def _scope(seconds, *, reason='', cause=None, announce=True):
        cause = cause if isinstance(cause, dict) else {}
        with provider_wait(
                task, seconds, reason=cause.get('reason') or reason,
                model='qwen-plus', provider='fake-provider',
                announce=announce):
            waiting.set()
            yield

    def _run():
        try:
            results.append(_api_stream.dispatch_stream(
                [{'role': 'user', 'content': 'go'}],
                log_prefix='[pw-clock]', provider_wait_scope=_scope))
        except BaseException as exc:  # pragma: no cover - asserted below
            errors.append(exc)

    reaper_tasks[task_id] = task
    worker = threading.Thread(target=_run, daemon=True)
    try:
        worker.start()
        assert waiting.wait(5), 'dispatch never entered the provider wait'
        marker = live_provider_wait(task, fake_now.now)
        assert marker is not None, 'the 429 wait must publish _providerWait'
        assert marker['until'] == fake_now.now + 3 * 3600

        # Cross the reaper's ordinary no-progress threshold while the provider
        # reset is still hours away: the worker is waiting, not lost.
        fake_now.now += 1900
        from lib.tasks_pkg.liveness import judge
        unwaited = dict(task)
        unwaited.pop('_providerWait', None)
        unwaited.pop('_livenessExplainedAt', None)
        assert judge(unwaited, fake_now.now, 1800).state == 'wedged', \
            'the same clocks must cross the ordinary no-progress bound'
        assert _maintenance.reap_stuck_running_tasks() == 0
        assert task['status'] == 'running' and not task.get('aborted')
        assert '_abort_reason' not in task and task.get('error') is None

        # The same state is user-visible: the phase frame names the wait and
        # the public snapshot carries the reason, reset clock and remaining time.
        phase = [event for event in task['events']
                 if event.get('detailKey') == 'stream.phase.waitingQuotaReset']
        assert phase, 'the provider wait must publish a visible phase frame'
        assert phase[-1]['detailArgs']['until']
        assert task['phase']['detailKey'] == 'stream.phase.waitingQuotaReset'
        assert task['phase']['detailArgs']['until']
        snapshot = provider_wait_snapshot(task, fake_now.now)
        assert snapshot is not None
        assert snapshot['reason'] == 'quota'
        assert snapshot['model'] == 'qwen-plus'
        assert snapshot['until'] == marker['until']
        assert 8800 < snapshot['secondsRemaining'] <= 9000

        # Repeated maintenance ticks across the remaining hours keep the same
        # verdict: a live provider deadline is not a one-sweep pardon.
        for _ in range(3):
            fake_now.now += 1800
            assert _maintenance.reap_stuck_running_tasks() == 0
            assert task['status'] == 'running' and not task.get('aborted')

        # Reach the provider's own reset: the blocked dispatch continues in
        # place. No new task, no re-dispatch, exactly one model call.
        fake_now.now = marker['until'] + 1
        with pacer._lock:
            pacer._pump_locked(pacer._lanes[lane], fake_now.now)
        worker.join(5)
        assert not worker.is_alive(), 'dispatch did not resume at the reset'
        assert not errors, errors
        assert len(calls) == 1, 'resuming must not make more than one call'
        assert results and results[0][0] == 'resumed'
        assert task.get('_providerWait') is None
        assert provider_wait_snapshot(task, fake_now.now) is None
        assert chat_task_registry.get(task_id) is task
        assert list(reaper_tasks) == [task_id], 'the wait must not re-dispatch'
        # The resumed dispatch refreshed its own clock: the same worker is
        # live again, not merely un-reaped for the rest of the old window.
        assert _maintenance.reap_stuck_running_tasks() == 0
    finally:
        worker.join(5)
        chat_task_registry.pop(task_id, None)
        reaper_tasks.pop(task_id, None)
