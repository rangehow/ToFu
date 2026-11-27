"""Provider recovery owns one cancellable probe, not a reopened credential."""
from __future__ import annotations

import multiprocessing
import time
from types import SimpleNamespace

import pytest

from lib.llm_dispatch._quota_recovery import QuotaRecovery, QuotaRequest
from lib.llm_dispatch.slot import Slot

pytestmark = pytest.mark.unit


def _slot(owner=1, *, key='request-handle', model='wire'):
    return Slot(key_name=key, api_key='synthetic-key', model=model,
                capabilities={'text'}, routing_owner_user_id=owner,
                routing_provider_id='fixture', route_credential_id='fixture-credential')


def _request(recovery, owner=1):
    return QuotaRequest(owner, recovery, {})


@pytest.fixture
def health_store(monkeypatch, tmp_path):
    import lib.key_stats as stats

    path = str(tmp_path / 'key_stats.json')
    monkeypatch.setattr(stats, '_STATS_PATH', path)
    return path


def _stop(slot, receipt='old-stop', *, retry_at=1):
    from lib.key_stats import mark_key_exhausted

    mark_key_exhausted(slot.key_stats_provider_id(), slot.key_stats_key_name(),
                       recovery={'receipt': receipt, 'retry_at': retry_at,
                                 'provider_named': False, 'step': 0})


def _try_in_process(path, channel):
    import lib.key_stats as stats

    stats._STATS_PATH = path
    recovery = QuotaRecovery()
    slot = _slot(key='other-process-handle')
    request = _request(recovery)
    chosen = recovery.reserve(request, (slot,))
    if chosen is not None:
        chosen.release()
        request.settle()
    channel.send(chosen is not None)
    channel.close()


def test_billing_probe_single_flight_across_dispatchers_and_processes(health_store):
    from lib.key_stats import is_key_enabled
    from lib.oauth.identity_flight import fcntl

    if fcntl is None:
        pytest.skip('kernel single-flight requires flock')
    leader, follower = QuotaRecovery(), QuotaRecovery()
    slot, sibling = _slot(), _slot(key='second-request-handle')
    _stop(slot)
    request = _request(leader)
    assert leader.reserve(request, (slot,)) is slot
    try:
        assert follower.reserve(_request(follower), (sibling,)) is None
        assert follower.waiting(_request(follower), (sibling,)).seconds > 0
        context = multiprocessing.get_context('spawn')
        receiver, sender = context.Pipe(duplex=False)
        child = context.Process(target=_try_in_process, args=(health_store, sender))
        child.start()
        sender.close()
        try:
            assert receiver.poll(10), 'child did not report its claim verdict'
            assert receiver.recv() is False
            child.join(10)
            assert child.exitcode == 0
        finally:
            receiver.close()
            if child.is_alive():
                child.terminate()
                child.join(5)
            child.close()
        assert not is_key_enabled(slot.key_stats_provider_id(), slot.key_stats_key_name())
    finally:
        slot.release()
        request.settle(served=True)
    assert is_key_enabled(slot.key_stats_provider_id(), slot.key_stats_key_name())
    assert follower.waiting(_request(follower), (sibling,)) is None
    print('SINGLE_FLIGHT across processes: one leader; followers never sent a probe')


def test_newer_rejection_and_explicit_off_win_against_late_success(health_store):
    from lib.key_stats import is_key_enabled, set_key_override
    from lib.key_stats.quota_recovery import recovery_admission
    from lib.llm.llm_errors import ModelAdmissionRefused

    recovery = QuotaRecovery()
    slot = _slot()
    provider, key = slot.key_stats_provider_id(), slot.key_stats_key_name()
    _stop(slot)
    request = _request(recovery)
    assert recovery.reserve(request, (slot,)) is slot
    _stop(slot, 'new-stop', retry_at=time.time() + 3600)
    set_key_override(provider, key, False)
    with pytest.raises(ModelAdmissionRefused):
        request.check_probe(slot)
    slot.release()
    request.settle(served=True)
    allowed, (stop,) = recovery_admission(provider, key, slot.model, fresh=True)
    assert not allowed and stop.receipt == 'new-stop'
    assert not is_key_enabled(provider, key)
    assert recovery.reserve(_request(recovery), (slot,)) is None
    assert recovery.waiting(_request(recovery), (slot,)) is None


def test_owners_do_not_share_pins_or_quota_holds(health_store):
    recovery = QuotaRecovery()
    a, b = _slot(1), _slot(2)
    _stop(a)
    assert recovery.waiting(_request(recovery, 2), (a, b)) is None
    assert recovery.waiting(_request(recovery, 1), (a, b)) is not None
    assert recovery.reserve(_request(recovery, 2), (a, b)) is None
    _stop(b, 'second-owner-stop')
    first, second = _request(recovery, 1), _request(recovery, 2)
    assert recovery.reserve(first, (a, b)) is a
    assert recovery.reserve(second, (a, b)) is b
    a.release()
    first.settle(served=True)
    b.release()
    second.settle()
    from lib.key_stats.quota_recovery import recovery_admission
    assert recovery_admission(a.key_stats_provider_id(), a.key_stats_key_name(), a.model)[1] == ()
    stops = recovery_admission(b.key_stats_provider_id(), b.key_stats_key_name(), b.model)[1]
    assert [stop.receipt for stop in stops] == ['second-owner-stop']


def test_stop_wins_after_probe_reserved_but_before_send(health_store):
    from lib.llm import AbortedError
    from lib.llm_dispatch._api_retry_state import DispatchRetryState

    recovery = QuotaRecovery()
    slot = _slot()
    _stop(slot)
    state = DispatchRetryState()
    state.quota = _request(recovery)
    assert recovery.reserve(state.quota, (slot,)) is slot
    with pytest.raises(AbortedError):
        state.check_quota_probe(slot, lambda: True)
    assert slot.inflight == 0
    assert state.quota.probe is None
    assert recovery.waiting(_request(recovery), (slot,)).seconds > 0


def test_restart_reconstructs_same_billing_deadline_not_a_fresh_rejection(health_store):
    seconds = 5 * 3600
    slot = _slot()
    clock_before = time.time()
    _stop(slot, retry_at=clock_before + seconds)
    fresh = QuotaRecovery()
    request = _request(fresh)
    assert fresh.reserve(request, (slot,)) is None
    wait = fresh.waiting(request, (slot,))
    assert seconds - 5 < wait.seconds <= seconds
    assert wait.provider_named is False  # stored next check, not a vendor reset


def test_account_reset_cannot_be_bypassed_by_a_due_model_hold(health_store, monkeypatch):
    from lib.llm_dispatch import _quota_recovery
    from lib.llm_dispatch._route_unavailable import ROUTE_UNAVAILABLE_BACKOFF_S

    now = [time.time()]
    monkeypatch.setattr(_quota_recovery, 'time', SimpleNamespace(time=lambda: now[0]))
    recovery, slot = QuotaRecovery(), _slot()
    recovery.reject(slot, billing=False, account_wide=False, subscription=False, seconds=0)
    now[0] += ROUTE_UNAVAILABLE_BACKOFF_S[0]
    first = _request(recovery)
    assert recovery.reserve(first, (slot,)) is slot
    recovery.reject(slot, billing=False, account_wide=False, subscription=True, seconds=18000)
    slot.release()
    first.settle()
    now[0] += ROUTE_UNAVAILABLE_BACKOFF_S[0]
    follower = _request(recovery)
    assert recovery.reserve(follower, (slot,)) is None
    waiting = recovery.waiting(follower, (slot,))
    assert waiting.provider_named and waiting.seconds == 18000 - ROUTE_UNAVAILABLE_BACKOFF_S[0]
    now[0] += waiting.seconds
    assert recovery.reserve(follower, (slot,)) is slot
    slot.release()
    follower.settle(served=True)
    assert not recovery.blocks(slot)


def test_headerless_account_429_does_not_block_a_sibling_generation(health_store):
    recovery = QuotaRecovery()
    a, b = _slot(key='binding-a'), _slot(key='binding-b')
    for slot, account_id in ((a, 'account-a'), (b, 'account-b')):
        slot.oauth = 'codex'
        slot.subscription_account = SimpleNamespace(account_id=account_id)
    recovery.reject(a, billing=False, account_wide=False, subscription=False, seconds=0)
    assert recovery.blocks(a)
    assert not recovery.blocks(b)


def test_later_legacy_refusal_with_same_message_is_not_erased(health_store, monkeypatch):
    from lib.key_stats import mark_key_exhausted
    from lib.key_stats.quota_recovery import recovery_admission
    from lib.llm_dispatch import _quota_recovery

    now = [time.time()]
    monkeypatch.setattr(_quota_recovery, 'time', SimpleNamespace(time=lambda: now[0]))
    recovery, slot = QuotaRecovery(), _slot()
    provider, credential = slot.key_stats_provider_id(), slot.key_stats_key_name()
    mark_key_exhausted(provider, credential, 'same refusal', model=slot.model)
    request = _request(recovery)
    now[0] += recovery.waiting(request, (slot,)).seconds
    assert recovery.reserve(request, (slot,)) is slot
    _, (before,) = recovery_admission(provider, credential, slot.model, fresh=True)
    mark_key_exhausted(provider, credential, 'same refusal', model=slot.model)
    slot.release()
    request.settle(served=True)
    _, (after,) = recovery_admission(provider, credential, slot.model, fresh=True)
    assert after.receipt != before.receipt


@pytest.fixture
def owned_dispatch(monkeypatch, health_store):
    from lib.llm_dispatch import api
    from lib.llm_dispatch.dispatcher import LLMDispatcher

    dispatcher = LLMDispatcher()
    monkeypatch.setattr(dispatcher, 'initialize', lambda: None)
    monkeypatch.setattr(api, 'get_dispatcher', lambda: dispatcher)
    return dispatcher


def test_stop_after_probe_send_returns_the_slot_and_flight(owned_dispatch, monkeypatch):
    from lib.agent_core.abort_signal import AbortSignal
    from lib.llm.stream_result import ProviderStreamResult
    from lib.llm_dispatch import api, _quota_recovery
    from lib.tasks_pkg.task_scope import task_scope

    now = [time.time()]
    monkeypatch.setattr(_quota_recovery, 'time', SimpleNamespace(time=lambda: now[0]))
    slot = _slot()
    owned_dispatch.slots = [slot]
    _stop(slot)
    stop = AbortSignal()
    calls = []

    def provider(body, **kwargs):
        calls.append(body['model'])
        stop.set()
        return ProviderStreamResult.from_legacy({'role': 'assistant', 'content': ''}, 'aborted', {})

    monkeypatch.setattr('lib.llm.stream_chat', provider)
    with task_scope({'id': 'probe-stop', '_userId': 1, 'status': 'running', 'abort_event': stop}):
        result = api.dispatch_stream([{'role': 'user', 'content': 'synthetic'}], owner_user_id=1)
    assert result.state.value == 'client_aborted'
    assert calls == [slot.model] and slot.inflight == 0
    recovery = owned_dispatch.quota_recovery
    request = _request(recovery)
    now[0] += recovery.waiting(request, (slot,)).seconds
    assert recovery.reserve(request, (slot,)) is slot
    slot.release()
    request.settle()


def test_preexisting_quota_wait_does_not_mask_payload_rejection(owned_dispatch, monkeypatch):
    from lib.llm.llm_errors import BadRequestError
    from lib.llm_dispatch import api
    from lib.tasks_pkg.task_scope import task_scope

    held, other = _slot(key='held', model='held'), _slot(key='other', model='rejecting')
    owned_dispatch.slots = [held, other]
    owned_dispatch.quota_recovery.reject(
        held, billing=False, account_wide=False, subscription=False, seconds=18000)
    rejection = BadRequestError('synthetic deterministic body validation')
    calls = []

    def provider(body, **kwargs):
        calls.append(body['model'])
        raise rejection

    monkeypatch.setattr('lib.llm.stream_chat', provider)
    monkeypatch.setattr(owned_dispatch, 'quota_wait',
                        lambda *a, **kw: pytest.fail('payload rejection entered quota wait'))
    with task_scope({'id': 'payload-test', '_userId': 1, 'status': 'running'}):
        with pytest.raises(BadRequestError) as error:
            api.dispatch_stream([{'role': 'user', 'content': 'synthetic'}], owner_user_id=1)
    assert error.value is rejection and calls == [other.model]


def test_five_hour_hold_does_not_shadow_sooner_sibling_and_old_pickers(owned_dispatch):
    held, other = _slot(key='held'), _slot(key='other')
    other.route_credential_id = 'other-credential'
    owned_dispatch.slots = [held, other]
    recovery = owned_dispatch.quota_recovery
    recovery.reject(held, billing=False, account_wide=False, subscription=False, seconds=18000)
    assert owned_dispatch.pick_top_n(reserve=False) == [other]
    assert owned_dispatch.pick_best_slots() == [other]
    assert owned_dispatch.pick_key_for_model(held.model)[2] is other
    other.cooldown_until = time.time() + 30
    request = _request(recovery)
    assert owned_dispatch.pick_and_reserve(prefer_model=held.model, strict_model=True,
                                           quota=request) is None
    wait = owned_dispatch.quota_wait(request, 'text', prefer_model=held.model, strict_model=True,
                                     exclude_models=None, exclude_keys=None, exclude_pairs=None)
    assert wait.provider_named and wait.seconds > 17000
    assert 0 < wait.sleep_seconds <= 30


def test_model_billing_reset_survives_midnight_and_dispatcher_recreation(health_store, monkeypatch):
    import lib.key_stats as stats

    slot = _slot()
    provider, credential = slot.key_stats_provider_id(), slot.key_stats_key_name()
    day = ['2026-11-26']
    monkeypatch.setattr(stats, '_today', lambda: day[0])
    until = time.time() + 18000
    stats.mark_key_exhausted(provider, credential, model=slot.model,
                            recovery={'receipt': 'named', 'retry_at': until,
                                      'provider_named': True, 'step': 0})
    stats.mark_key_exhausted(provider, credential, model='legacy-model')
    day[0] = '2026-11-27'
    recovery = QuotaRecovery()
    request = _request(recovery)
    assert recovery.reserve(request, (slot,)) is None
    wait = recovery.waiting(request, (slot,))
    assert wait.provider_named and wait.reset_at == until
    assert stats.is_key_enabled(provider, credential, model='legacy-model')


def test_five_hours_without_reset_measures_shared_probe_cadence(health_store, monkeypatch):
    from lib.llm_dispatch import _quota_recovery
    from lib.llm_dispatch._route_unavailable import ROUTE_UNAVAILABLE_BACKOFF_S

    start = time.time()
    now = [start]
    monkeypatch.setattr(_quota_recovery, 'time', SimpleNamespace(time=lambda: now[0]))
    recovery, slot = QuotaRecovery(), _slot()
    sibling = _slot(key='same-credential-another-handle')
    first, follower = _request(recovery), _request(recovery)
    reopen_at = start + 5 * 3600
    refused, served = 1, 0
    recovery.reject(slot, billing=False, account_wide=False, subscription=True, seconds=0)
    while not served:
        before = now[0]
        wait = recovery.waiting(first, (slot,))
        assert wait is not None and not wait.provider_named
        now[0] += wait.seconds
        assert now[0] > before
        assert recovery.reserve(first, (slot,)) is slot
        assert recovery.reserve(follower, (sibling,)) is None
        if now[0] < reopen_at:
            refused += 1
            recovery.reject(slot, billing=False, account_wide=False, subscription=True, seconds=0)
        else:
            served += 1
        slot.release()
        first.settle(served=bool(served))
    schedule = ROUTE_UNAVAILABLE_BACKOFF_S
    assert refused == len(schedule) + int((reopen_at - start - sum(schedule)) // schedule[-1]) + 1
    assert served == 1 and not recovery.blocks(sibling)
    print('FIVE_HOUR_UNTIMED', 'refusals=', refused, 'served=', served,
          'follower_probes=0', 'elapsed_s=', now[0] - start)


@pytest.mark.parametrize('mode', ['sync', 'async'])
def test_a_changed_sibling_wakes_the_waiter_without_waiting_for_all(mode):
    import asyncio
    from lib.agent_core.abort_signal import AbortSignal
    from lib.llm_dispatch._api_contention import _await_gate_openings, _await_gate_openings_async
    from lib.llm_dispatch._api_retry_state import DispatchRetryState

    left, right = AbortSignal(), AbortSignal()
    right.set()
    if mode == 'sync':
        woke = _await_gate_openings((left, right), 2, state=DispatchRetryState(),
                                    abort_check=None, any_open=True)
    else:
        woke = asyncio.run(_await_gate_openings_async(
            (left, right), 2, state=DispatchRetryState(), abort_check=None, any_open=True))
    assert woke and not left.is_set()


def test_a_shorter_billing_refusal_does_not_shorten_committed_reset(health_store):
    from lib.key_stats import mark_key_exhausted
    from lib.key_stats.quota_recovery import recovery_admission

    slot = _slot()
    provider, credential = slot.key_stats_provider_id(), slot.key_stats_key_name()
    now = time.time()
    mark_key_exhausted(provider, credential, model=slot.model,
                       recovery={'receipt': 'earlier', 'retry_at': now + 18000,
                                 'provider_named': True, 'step': 0})
    mark_key_exhausted(provider, credential, model=slot.model)
    _, (latest,) = recovery_admission(provider, credential, slot.model, fresh=True)
    assert latest.receipt != 'earlier' and latest.provider_named
    assert latest.retry_at == now + 18000


def test_all_models_unavailable_repicks_the_first_eligible_recovered_model(owned_dispatch, monkeypatch):
    from lib.llm import llm_errors
    from lib.llm_dispatch import api, _api_contention, _quota_recovery, slot as slot_module
    from lib.tasks_pkg.task_scope import task_scope

    now = [time.time()]
    clock = SimpleNamespace(time=lambda: now[0], monotonic=time.monotonic)
    for module in (_quota_recovery, _api_contention, slot_module):
        monkeypatch.setattr(module, 'time', clock)
    a, b = _slot(model='model-a'), _slot(model='model-b')
    b.route_credential_id = 'other-credential'
    owned_dispatch.slots = [a, b]
    calls, delays = [], []

    def provider(messages, *, model, **kwargs):
        calls.append(model)
        if model == a.model or len(calls) <= 2:
            raise llm_errors.RateLimitError('synthetic limit', status_code=429,
                                            retry_after_s=18000 if model == a.model else None)
        return 'Recovered', {'prompt_tokens': 5, 'completion_tokens': 1}

    def advance(openings, seconds, **kwargs):
        assert len(calls) == 2 and not delays
        delays.append(seconds)
        now[0] += seconds
        return False

    monkeypatch.setattr('lib.llm.chat', provider)
    monkeypatch.setattr(_api_contention, '_await_gate_openings', advance)
    with task_scope({'id': 'all-held', '_userId': 1, 'status': 'running'}):
        content, usage = api.dispatch_chat([{'role': 'user', 'content': 'synthetic'}], owner_user_id=1)
    assert content == 'Recovered' and usage['completion_tokens'] == 1
    # The scores may pick either lane first. Recovery must choose the
    # short hold after both original attempts have been refused.
    assert set(calls[:2]) == {a.model, b.model} and calls[2:] == [b.model]
    assert 0 < delays[0] < 18000 and owned_dispatch.quota_recovery.blocks(a)


def test_a_named_hold_exempts_only_the_real_wait_until_earlier_sibling_check(monkeypatch):
    from lib.agent_core.abort_signal import AbortSignal
    from lib.llm_dispatch import _api_contention, _quota_recovery
    from lib.llm_dispatch._api_retry_state import DispatchRetryState
    from lib.tasks_pkg import provider_wait
    from lib.tasks_pkg.liveness import judge

    now = time.time()
    reset_at = now + 18000
    monkeypatch.setattr(provider_wait, 'time', SimpleNamespace(
        time=lambda: now, localtime=time.localtime, strftime=time.strftime))
    task = {'id': 'earlier-check', 'status': 'running', 'created_at': now}
    state = DispatchRetryState(provider_wait_scope=provider_wait.provider_wait_publisher(task))
    state.quota = _request(QuotaRecovery())
    wait = _quota_recovery.QuotaWait(18000, True, 'model', 'provider', '', 'quota',
                                     AbortSignal(), reset_at=reset_at, repick_in=5)
    with _api_contention._quota_wait_scope(state, wait):
        assert judge(task, now + 4, 1800, commands=[]).reason == 'provider'
        view = provider_wait.provider_wait_snapshot(task, now)
        assert view['until'] == reset_at and view['nextCheckAt'] == now + 5
        assert judge(task, now + 1801, 1800, commands=[]).state == 'wedged'
    assert provider_wait.provider_wait_snapshot(task, now) is None


def test_two_async_task_requests_share_one_probe_and_wake_on_success(owned_dispatch, monkeypatch):
    import asyncio

    from lib.agent_core.abort_signal import AbortSignal
    from lib.llm.stream_result import ProviderStreamResult
    from lib.llm_dispatch import api
    from lib.tasks_pkg.provider_wait import provider_wait_snapshot
    from lib.tasks_pkg.task_scope import current_task, task_scope

    slot = _slot()
    owned_dispatch.slots = [slot]
    _stop(slot)

    async def exercise():
        provider_entered, recovered = asyncio.Event(), asyncio.Event()
        calls = []
        tasks = {key: {'id': key, '_userId': 1, 'status': 'running',
                       'abort_event': AbortSignal()} for key in ('first', 'second')}

        async def provider(body, **kwargs):
            key = current_task()['id']
            calls.append(key)
            provider_entered.set()
            await recovered.wait()
            return ProviderStreamResult.from_legacy(
                {'role': 'assistant', 'content': key}, 'stop', {'completion_tokens': 1})

        async def request(key):
            with task_scope(tasks[key]):
                return await api.async_dispatch_stream(
                    [{'role': 'user', 'content': key}], owner_user_id=1)

        monkeypatch.setattr('lib.llm.astream.async_stream_chat', provider)
        async with asyncio.TaskGroup() as group:
            first = group.create_task(request('first'))
            await provider_entered.wait()
            second = group.create_task(request('second'))
            while not provider_wait_snapshot(tasks['second']):
                await asyncio.sleep(0.01)
            assert calls == ['first'], 'follower sent a duplicate probe'
            recovered.set()
        assert calls == ['first', 'second'], 'each request should run once after recovery'
        assert first.result().is_verified_complete and second.result().is_verified_complete
        assert slot.inflight == 0
        assert all(provider_wait_snapshot(task) is None for task in tasks.values())
        print('ASYNC_FOLLOWER probes=1 follower_probes=0 completed=2')

    async def bounded():
        await asyncio.wait_for(exercise(), timeout=10)

    asyncio.run(bounded())
    assert current_task() is None, 'a completed waiter left an invocation identity behind'


@pytest.mark.parametrize('entry', ['single', 'parallel', 'batch'])
def test_standalone_legacy_calls_do_not_take_task_quota_probes(owned_dispatch, monkeypatch, entry):
    from lib.llm_dispatch import api
    from lib.llm_dispatch._api_errors import DispatchNoCapableSlot

    slot = _slot()
    owned_dispatch.slots = [slot]
    _stop(slot)
    monkeypatch.setattr('lib.llm.chat', lambda **kwargs: pytest.fail('no task probe authority'))
    prompt = [{'role': 'user', 'content': 'synthetic'}]
    if entry == 'single':
        with pytest.raises(DispatchNoCapableSlot):
            api.smart_chat(prompt, owner_user_id=1)
    elif entry == 'parallel':
        results = api.dispatch_parallel([{'messages': prompt}, {'messages': prompt}], owner_user_id=1)
        assert all(content is None and usage.get('error') for content, usage in results)
    else:
        results = api.smart_chat_batch([prompt, prompt], owner_user_id=1)
        assert all(content.startswith('[Error] ') and not usage for content, usage in results)
    assert slot.inflight == 0
