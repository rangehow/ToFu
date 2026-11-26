"""Provider waits bound at the invocation boundary.

The streaming chat path already carries a task-owned ``provider_wait_scope``
(2026-11-26 round 179 fix). These specs cover the remaining wait sites: an
invocation that calls the dispatcher directly (research/paper engines, fallback,
non-stream compaction) has no such argument, and ``dispatch_chat``'s cooling
loop had no liveness beat at all. ``execute_invocation`` binds its task once
(``tasks_pkg.task_scope``) and the dispatch wait sites publish on it.

Every case proves the same three facts through the real dispatch code:
  * a quota/429 hold publishes ``_providerWait`` and the waiting task is not a
    worker_lost verdict (the ordinary dispatch clock is deliberately disabled
    so only the marker can explain the silence);
  * no model call is made while the provider window is closed;
  * the same dispatch resumes and succeeds when the window opens.
"""
from __future__ import annotations

from contextlib import contextmanager
import threading
import time

import pytest

pytestmark = pytest.mark.unit


@pytest.fixture()
def live_task(monkeypatch):
    """A real registered task in an isolated reaper registry."""
    from lib.agent_core.task_runtime import TaskRuntime
    from lib.tasks_pkg.manager import _maintenance

    runtime = TaskRuntime('chat', ttl=3600, push_channel=None)
    monkeypatch.setattr(_maintenance, 'chat_task_runtime', runtime, raising=True)
    task = runtime.create(user_id=1)
    task['status'] = 'running'
    task['convId'] = 'cv-provider-wait-scope'
    try:
        yield task
    finally:
        runtime.discard(task['id'])


def _reap():
    from lib.tasks_pkg.manager import reap_stuck_running_tasks
    return reap_stuck_running_tasks()


def _wait_until(predicate, timeout=5.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.001)
    return False


def _make_slot(model='qwen-plus', key='k0'):
    from lib.llm_dispatch.slot import Slot
    return Slot(key_name=key, api_key='sk-test-1234', model=model,
                capabilities={'text'})


class _QuotaCooldownDispatcher:
    """One slot that parks on its own quota cooldown, then becomes eligible."""

    def __init__(self, slot):
        self.slot = slot
        self.slots = [slot]

    def pick_and_reserve(self, **_kwargs):
        if self.slot.cooldown_until > time.time():
            return None
        self.slot.record_request()
        return self.slot

    def has_capable_slots(self, *_args, **_kwargs):
        return True

    def summarize_slots(self, *_args, **_kwargs):
        return 'quota-cooldown-fake'

    def note_shared_contention(self, _slot):
        pass

    def provider_hold(self, capability='text', **_kwargs):
        slot = self.slot
        now = time.time()
        if (slot.cooldown_until > now and slot.provider_retry_at > now
                and abs(slot.provider_retry_at - slot.cooldown_until) < 0.001):
            return {'until': slot.cooldown_until, 'providerNamed': True,
                    'reason': slot.cooldown_reason or 'quota',
                    'model': slot.model, 'provider': slot.provider_id,
                    'action': '', 'action_hint': ''}
        return None


class _PacedFakeDispatcher:
    """One slot on one provider pacing lane; no real provider or key."""

    def __init__(self, slot, lane):
        self._slot = slot
        self._lane = lane
        self.slots = [slot]

    def pick_and_reserve(self, **_kwargs):
        self._slot.record_request()
        return self._slot

    def has_capable_slots(self, *_args, **_kwargs):
        return True

    def summarize_slots(self, *_args, **_kwargs):
        return 'paced-fake'

    def pacing_lane(self, _slot):
        return self._lane


def _patch_key_stats(monkeypatch):
    for name, value in (
            ('lib.key_stats.is_key_enabled', lambda *a, **k: True),
            ('lib.key_stats.record_outcome', lambda *a, **k: None),
            ('lib.key_stats.record_rate_limit', lambda *a, **k: False)):
        monkeypatch.setattr(name, value)


def test_dispatch_chat_quota_hold_is_a_visible_wait_not_a_reap(
        live_task, monkeypatch):
    """A task-bound non-stream call publishes the hold, makes no model call
    while parked, survives the reaper on the marker alone, then resumes."""
    from lib.llm.llm_errors import RateLimitError
    from lib.llm_dispatch import _api_chat
    from lib.tasks_pkg.provider_wait import (
        live_provider_wait, provider_wait_snapshot,
    )
    from lib.tasks_pkg.task_scope import task_scope

    _patch_key_stats(monkeypatch)
    slot = _make_slot()
    dispatcher = _QuotaCooldownDispatcher(slot)
    monkeypatch.setattr(_api_chat, 'get_dispatcher', lambda: dispatcher)

    release = threading.Event()

    class _TimeProxy:
        def __getattr__(self, name):
            return getattr(time, name)

        @staticmethod
        def sleep(*_args, **_kwargs):
            release.wait()

    # Patch the module's time reference, not the process-wide time.sleep that
    # this test's own poll also uses.
    monkeypatch.setattr(_api_chat, 'time', _TimeProxy())

    # The marker, not the ordinary dispatch clock, must explain this silence.
    monkeypatch.setattr('lib.tasks_pkg.provider_wait.note_dispatch_wait',
                        lambda: None)

    calls = []

    def _chat(**_kwargs):
        calls.append(time.time())
        if len(calls) == 1:
            raise RateLimitError(
                'API HTTP 429: OpenCode Go usage limit reached (5-hour, '
                'resets in 1h). To keep going now, turn on Extra Usage.',
                status_code=429)
        return 'resumed', {'completion_tokens': 2}

    import lib.llm as llm_mod
    monkeypatch.setattr(llm_mod, 'chat', _chat)

    results, errors = [], []

    def _run():
        try:
            with task_scope(live_task):
                results.append(_api_chat.dispatch_chat(
                    [{'role': 'user', 'content': 'go'}], log_prefix='[pw-chat]'))
        except BaseException as exc:  # pragma: no cover - asserted below
            errors.append(exc)

    worker = threading.Thread(target=_run, daemon=True)
    worker.start()
    assert _wait_until(lambda: live_task.get('_providerWait') is not None), \
        'a task-bound non-stream wait must publish _providerWait'

    marker = live_provider_wait(live_task)
    assert marker is not None
    assert marker['reason'] == 'quota'
    assert marker['model'] == 'qwen-plus'
    assert marker['until'] - time.time() > 3000
    snapshot = provider_wait_snapshot(live_task)
    assert snapshot['requiresUserAction'] is True
    assert snapshot['secondsRemaining'] > 3000
    assert len(calls) == 1, 'only the rejected attempt may spend a model call'

    # Simulate the 30-minute sweep while the provider window is still closed.
    stale = time.time() - 4000
    live_task['_t_last_event'] = live_task['_dispatch_heartbeat'] = stale
    assert _reap() == 0, 'a quota hold is a wait, not a wedged worker'
    stored = live_task
    assert stored['status'] == 'running' and not stored.get('aborted')
    assert len(calls) == 1, 'waiting must never call the model'

    # The provider window opens (or the owner tops up): the same dispatch
    # resumes without a new task or retry loop.
    slot.cooldown_until = 0.0
    slot.provider_retry_at = 0.0
    slot.cooldown_reason = ''
    release.set()
    worker.join(5)
    assert not worker.is_alive(), 'dispatch did not resume after the reset'
    assert not errors, errors
    assert results and results[0][0] == 'resumed'
    assert len(calls) == 2, 'exactly the rejected attempt plus one resume'
    assert live_task.get('_providerWait') is None


def test_direct_stream_dispatch_uses_the_invocation_wait_scope(
        live_task, monkeypatch):
    """A direct ``dispatch_stream`` caller (no provider_wait_scope argument)
    publishes the hold through the invocation's task scope."""
    from lib.http_transport import provider_pacing
    from lib.http_transport.provider_pacing import ProviderPacer, RateSignals
    from lib.llm_dispatch import _api_stream
    from lib.tasks_pkg.provider_wait import live_provider_wait
    from lib.tasks_pkg.task_scope import task_scope

    lane = ('fake-provider', 'cred-1', 'qwen-plus')
    fake_now = [1000.0]
    pacer = ProviderPacer(clock=lambda: fake_now[0])
    seed = pacer.join(lane, window_s=60.0)
    assert seed.poll()[0] == 0
    seed.rejected(RateSignals(retry_after_s=3600.0))
    monkeypatch.setattr(provider_pacing, '_shared', pacer)

    slot = _make_slot()
    dispatcher = _PacedFakeDispatcher(slot, lane)
    monkeypatch.setattr(_api_stream, 'get_dispatcher', lambda: dispatcher)
    monkeypatch.setattr('lib.tasks_pkg.provider_wait.note_dispatch_wait',
                        lambda: None)

    calls = []

    def _stream(body, **_kwargs):
        calls.append(body)
        return 'resumed', 'stop', {'completion_tokens': 2}

    import lib.llm as llm_mod
    monkeypatch.setattr(llm_mod, 'stream_chat', _stream)

    results, errors = [], []

    def _run():
        try:
            with task_scope(live_task):
                results.append(_api_stream.dispatch_stream(
                    [{'role': 'user', 'content': 'go'}], log_prefix='[pw-direct]'))
        except BaseException as exc:  # pragma: no cover - asserted below
            errors.append(exc)

    worker = threading.Thread(target=_run, daemon=True)
    worker.start()
    assert _wait_until(lambda: live_task.get('_providerWait') is not None), \
        'a direct dispatch wait must bind to the invocation task'

    marker = live_provider_wait(live_task)
    assert marker is not None and marker['provider'] == 'fake-provider'
    assert marker['until'] - time.time() > 3000
    assert calls == [], 'the provider hold blocks before any model call'

    stale = time.time() - 4000
    live_task['_t_last_event'] = live_task['_dispatch_heartbeat'] = stale
    assert _reap() == 0, 'a provider hold is not a worker_lost wedge'
    assert calls == []

    fake_now[0] += 3601.0
    with pacer._lock:
        pacer._pump_locked(pacer._lanes[lane], fake_now[0])
    worker.join(5)
    assert not worker.is_alive(), 'dispatch did not resume after the reset'
    assert not errors, errors
    assert len(calls) == 1
    assert results and results[0][0] == 'resumed'
    assert live_task.get('_providerWait') is None


def test_execute_invocation_binds_the_task_scope(monkeypatch):
    """Every root/child body runs inside its task scope, which is what lets a
    direct dispatch caller publish the wait without a task argument."""
    from contextlib import nullcontext
    from lib.tasks_pkg import invocation
    from lib.tasks_pkg.task_scope import current_task

    seen = {}

    def _execute(task, *, policy):
        seen['task'] = current_task()

    monkeypatch.setattr(
        'lib.project_dispatch.admission.validate_task',
        lambda task, **kwargs: None)
    monkeypatch.setattr(
        'lib.tasks_pkg.orchestrator._run._execute_task_invocation', _execute)
    monkeypatch.setattr(
        'lib.llm_sanitize.context_sections.text_memo_scope',
        lambda: nullcontext())
    monkeypatch.setattr(
        'lib.runtime.loopback_relay.relay_session',
        lambda: nullcontext())
    monkeypatch.setattr(
        'lib.tool_results.credential_redaction.credential_redaction_scope',
        lambda **kwargs: nullcontext())

    task = {'id': 'invocation-scope', '_userId': 1, 'config': {}, 'messages': []}
    assert current_task() is None
    invocation.execute_invocation(
        task, policy=invocation.ROOT_INVOCATION_POLICY)
    assert seen['task'] is task
    assert current_task() is None


def test_stream_cooling_slot_publishes_the_provider_hold(live_task, monkeypatch):
    """The real dispatcher's provider_hold read feeds the stream cooldown wait:
    a slot parked by another request's quota window is our wait too."""
    from lib.llm_dispatch import _api_stream
    from lib.tasks_pkg.provider_wait import live_provider_wait
    from lib.tasks_pkg.task_scope import task_scope

    _patch_key_stats(monkeypatch)
    slot = _make_slot()
    hold = time.time() + 3600
    slot.cooldown_until = hold
    slot.cooldown_reason = 'quota'
    slot.provider_retry_at = hold
    dispatcher = _QuotaCooldownDispatcher(slot)
    monkeypatch.setattr(_api_stream, 'get_dispatcher', lambda: dispatcher)
    monkeypatch.setattr('lib.tasks_pkg.provider_wait.note_dispatch_wait',
                        lambda: None)

    release = threading.Event()

    class _TimeProxy:
        def __getattr__(self, name):
            return getattr(time, name)

        @staticmethod
        def sleep(*_args, **_kwargs):
            release.wait()

    import lib.llm_dispatch._api_stream_state as stream_state
    monkeypatch.setattr(stream_state, 'time', _TimeProxy())

    calls = []

    def _stream(body, **_kwargs):
        calls.append(body)
        return 'resumed', 'stop', {'completion_tokens': 2}

    import lib.llm as llm_mod
    monkeypatch.setattr(llm_mod, 'stream_chat', _stream)

    results, errors = [], []

    def _run():
        try:
            with task_scope(live_task):
                results.append(_api_stream.dispatch_stream(
                    [{'role': 'user', 'content': 'go'}],
                    log_prefix='[pw-cool]'))
        except BaseException as exc:  # pragma: no cover - asserted below
            errors.append(exc)

    worker = threading.Thread(target=_run, daemon=True)
    worker.start()
    assert _wait_until(lambda: live_task.get('_providerWait') is not None), \
        'a cooling provider-held slot must publish the wait'
    marker = live_provider_wait(live_task)
    assert marker is not None and marker['reason'] == 'quota'
    assert abs(marker['until'] - hold) < 1
    assert calls == []

    stale = time.time() - 4000
    live_task['_t_last_event'] = live_task['_dispatch_heartbeat'] = stale
    assert _reap() == 0
    assert calls == []

    slot.cooldown_until = 0.0
    slot.provider_retry_at = 0.0
    slot.cooldown_reason = ''
    release.set()
    worker.join(5)
    assert not worker.is_alive()
    assert not errors, errors
    assert len(calls) == 1
    assert results and results[0][0] == 'resumed'
    assert live_task.get('_providerWait') is None


def test_task_scope_abort_check_honors_the_owners_stop():
    from lib.tasks_pkg.task_scope import current_task_abort_check, task_scope

    task = {'id': 'abort-scope', 'status': 'running', 'aborted': False,
            'abort_event': threading.Event()}
    assert current_task_abort_check() is None
    with task_scope(task):
        check = current_task_abort_check()
        assert check is not None and check() is False
        task['abort_event'].set()
        assert check() is True
        task['abort_event'].clear()
        task['aborted'] = True
        assert check() is True


def test_task_scope_binds_only_live_tasks_and_restores_its_parent():
    from lib.tasks_pkg.provider_wait import (
        current_provider_wait_scope, live_provider_wait,
    )
    from lib.tasks_pkg.task_scope import current_task, task_scope

    before = current_task()
    task = {'id': 'scope-task', 'status': 'running'}
    with task_scope(task):
        assert current_task() is task
        publisher = current_provider_wait_scope()
        assert publisher is not None
        with publisher(60.0, reason='quota', cause={'model': 'm'},
                       announce=False):
            assert live_provider_wait(task) is not None
        assert live_provider_wait(task) is None
    assert current_task() is before

    terminal = {'id': 'scope-done', 'status': 'error'}
    with task_scope(terminal):
        assert current_provider_wait_scope() is None


def test_timed_subscription_quota_parks_instead_of_excluding_the_account():
    """A named reset is a wait: the only account stays capable and parked, so
    the same dispatch resumes at reset instead of failing the request."""
    from lib.model_routing.repository import OwnerBoundary
    from lib.llm.llm_errors import RateLimitError
    from lib.llm_dispatch._api_failures import DispatchFailurePolicy
    from lib.llm_dispatch._api_retry_state import DispatchRetryState
    from lib.model_routing.health import reset_owner_health_registries
    from lib.oauth.accounts import AccountBinding

    reset_owner_health_registries()
    try:
        def _slot(key):
            slot = _make_slot(model='gpt-6-astra', key=key)
            slot.oauth = 'codex'
            slot.routing_owner_user_id = 7
            slot.routing_tenant_id = ''
            slot.subscription_account = (
                AccountBinding(OwnerBoundary.create(7), 'codex',
                               'oa_' + 'a' * 32, 'oauth_' + 'a' * 32), None)
            slot.subscription_account_rotation = True
            return slot

        class _Dispatcher:
            def __init__(self, slot):
                self.slots = [slot]

            def note_shared_contention(self, _slot, **_kwargs):
                return 0.3

        timed_slot = _slot('k-timed')
        timed_state = DispatchRetryState(dispatcher=_Dispatcher(timed_slot))
        timed_policy = DispatchFailurePolicy(
            timed_state, _Dispatcher(timed_slot), capability='text',
            strict_model=True, max_429_attempts=None, owner_user_id=7,
            log_prefix='[t]')
        timed_slot.record_request()
        timed_policy.handle(
            RateLimitError('usage_limit_reached "resets_in_seconds": 900',
                           status_code=429), timed_slot, tag='[t]')
        assert timed_slot.cooldown_reason == 'quota'
        assert timed_slot.cooldown_until - time.time() > 800
        assert timed_slot.provider_retry_at == timed_slot.cooldown_until
        assert timed_slot.key_name not in timed_state.exclude_keys_durable
        assert timed_state.provider_retry_at > time.time() + 800

        untimed_slot = _slot('k-untimed')
        untimed_state = DispatchRetryState(dispatcher=_Dispatcher(untimed_slot))
        untimed_policy = DispatchFailurePolicy(
            untimed_state, _Dispatcher(untimed_slot), capability='text',
            strict_model=True, max_429_attempts=None, owner_user_id=7,
            log_prefix='[t]')
        untimed_slot.record_request()
        untimed_policy.handle(
            RateLimitError('usage_limit_reached', status_code=429),
            untimed_slot, tag='[t]')
        assert untimed_slot.key_name in untimed_state.exclude_keys_durable
    finally:
        reset_owner_health_registries()


def test_dispatcher_provider_hold_names_only_provider_named_resets(monkeypatch):
    from lib.llm_dispatch.dispatcher import LLMDispatcher

    monkeypatch.setattr('lib.key_stats.is_key_enabled', lambda *a, **k: True)
    quota = _make_slot(model='gpt-5-codex', key='k-quota')
    hold = time.time() + 3600
    quota.cooldown_until = hold
    quota.cooldown_reason = 'quota'
    quota.provider_retry_at = hold
    short = _make_slot(model='gpt-5-codex', key='k-short')
    short.cooldown_until = time.time() + 0.5
    short.cooldown_reason = 'rate_limit'

    dispatcher = LLMDispatcher()
    dispatcher.slots = [quota, short]
    dispatcher._initialized = True
    dispatcher.initialize = lambda: None

    found = dispatcher.provider_hold('text')
    assert found is not None and found['providerNamed'] is True
    assert found['model'] == 'gpt-5-codex' and found['reason'] == 'quota'
    assert abs(found['until'] - hold) < 1
    # Excluded by the caller (e.g. this request's failed credential) -> no
    # provider evidence to publish.
    assert dispatcher.provider_hold('text', exclude_keys={'k-quota'}) is None
    # A cooldown whose end is our own steering timing is not a provider hold.
    quota.provider_retry_at = 0.0
    assert dispatcher.provider_hold('text') is None
