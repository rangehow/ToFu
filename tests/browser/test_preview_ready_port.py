"""Readiness probe's optional waiter stays compatible and call-owned, offline."""
import asyncio
from concurrent.futures import CancelledError, TimeoutError as FutureTimeout
from contextlib import asynccontextmanager
import threading

import pytest
import tofu_search
import tofu_search.fetch.playwright_pool as pool_module
from tofu_search.fetch.playwright_pool import PlaywrightPolicyRefusal, PlaywrightPool

from lib.agent_core.abort_signal import AbortSignal
from lib.llm.llm_errors import AbortedError
from tests.browser.test_preview_task_cancellation import preview_invocation  # noqa: F401

pytestmark = pytest.mark.unit


class _ImmediateCall:
    def __init__(self):
        self.timeouts = []
        self.joins = 0

    def result(self, timeout=None):
        self.timeouts.append(timeout)
        return True

    def cancel_and_join(self):
        self.joins += 1


class _Runtime:
    _thread = object()

    def __init__(self, call):
        self.call = call
        self.actions = []

    def submit(self, action):
        self.actions.append(action)
        return self.call


@pytest.fixture
def probe_pool(monkeypatch):
    monkeypatch.setattr(pool_module, 'HAS_PLAYWRIGHT', True)
    pool, call = PlaywrightPool(), _ImmediateCall()
    runtime = _Runtime(call)
    monkeypatch.setattr(pool, '_get_runtime', lambda: runtime)
    return pool, runtime, call


def test_default_readiness_still_uses_original_wait(probe_pool):
    pool, runtime, call = probe_pool
    assert pool.ensure_ready() is True
    assert call.timeouts == [15] and call.joins == 0
    assert len(runtime.actions) == 1 and pool._thread is runtime._thread


def test_readiness_can_borrow_its_exact_call_and_existing_deadline(probe_pool):
    pool, runtime, call = probe_pool
    seen = []
    assert pool.ensure_ready(wait_call=lambda owned, deadline: seen.append((owned, deadline)) or True)
    assert seen == [(call, 15)] and call.timeouts == [] and call.joins == 0
    assert len(runtime.actions) == 1 and pool._thread is runtime._thread


def test_readiness_custom_wait_keeps_timeout_and_policy_semantics(probe_pool):
    pool, _, call = probe_pool
    def timeout(_call, _deadline):
        raise FutureTimeout()
    assert pool.ensure_ready(wait_call=timeout) is False
    assert call.joins == 1
    def denied(_call, _deadline):
        raise PlaywrightPolicyRefusal('fake denied')
    with pytest.raises(PlaywrightPolicyRefusal):
        pool.ensure_ready(wait_call=denied)


@pytest.mark.parametrize('signal_type', [AbortSignal, threading.Event], ids=['signal', 'plain-event'])
def test_real_readiness_probe_is_cancelled_and_joined_by_task_stop(
    preview_invocation, monkeypatch, signal_type,
):
    from tofu_search.fetch._async_browser_runtime import AsyncBrowserRuntime

    invoke, _fake_pool, _, finalizations = preview_invocation
    monkeypatch.setattr(pool_module, 'HAS_PLAYWRIGHT', True)
    stop = signal_type()
    startup = threading.Event()
    release_requested = threading.Event()
    gates, calls, joins, outputs = [], [], [], []

    @asynccontextmanager
    async def fake_shared_resource():
        gate = asyncio.Event()
        gates.append(gate)
        if release_requested.is_set():
            gate.set()
        startup.set()
        await gate.wait()
        yield object()

    actual_runtime = AsyncBrowserRuntime(fake_shared_resource)

    class CallSpy:
        def __init__(self, actual):
            self.actual = actual
        def result(self, timeout=None):
            return self.actual.result(timeout)
        def done(self):
            return self.actual.done()
        def add_done_callback(self, callback):
            self.actual.add_done_callback(lambda _: callback(self))
        def cancel_and_join(self):
            joins.append(True)
            return self.actual.cancel_and_join()

    class RuntimeSpy:
        @property
        def _thread(self):
            return actual_runtime._thread
        def submit(self, action):
            call = CallSpy(actual_runtime.submit(action))
            calls.append(call)
            return call

    pool = PlaywrightPool()
    monkeypatch.setattr(pool, '_get_runtime', lambda: RuntimeSpy())
    monkeypatch.setattr(pool, 'submit_task', lambda *_: pytest.fail('cancelled probe must not render'))
    monkeypatch.setattr(tofu_search, 'get_playwright_pool', lambda: pool)

    def run():
        try:
            outputs.append(invoke(stop))
        except BaseException as error:
            outputs.append(error)

    worker = threading.Thread(target=run, name='fake-readiness-stop')
    worker.start()
    try:
        assert startup.wait(5)
        stop.set()
        worker.join(2)
        assert not worker.is_alive(), 'Stop did not wake the owned readiness probe'
        assert joins == [True] and calls[0].actual.done()
        with pytest.raises(CancelledError):
            calls[0].actual.result()
        assert actual_runtime.snapshot()['active_calls'] == 0
        assert len(outputs) == 1 and isinstance(outputs[0], AbortedError)
        assert finalizations == []
    finally:
        release_requested.set()
        for gate in gates:
            actual_runtime._loop.call_soon_threadsafe(gate.set)
        worker.join(5)
        actual_runtime.shutdown()
    assert not worker.is_alive()
    assert actual_runtime.snapshot() == {'active_calls': 0, 'owner_threads': 0}
