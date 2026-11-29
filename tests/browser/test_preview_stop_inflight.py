"""Stop must physically join preview calls on the real task adapter path.

All browser resources, task data, and network targets here are in-memory fakes.
"""
import asyncio
from concurrent.futures import CancelledError, Future
from contextlib import asynccontextmanager
import threading

import pytest

from lib.agent_core.abort_signal import AbortSignal
from lib.browser import preview
from lib.llm.llm_errors import AbortedError
from tests.browser.test_preview_task_cancellation import preview_invocation  # noqa: F401

pytestmark = pytest.mark.unit


def _threaded_invoke(invoke, stop):
    output = []
    finished = threading.Event()

    def run():
        try:
            output.append(invoke(stop))
        except BaseException as error:
            output.append(error)
        finally:
            finished.set()

    worker = threading.Thread(target=run, name='fake-preview-stop-test')
    worker.start()
    return worker, finished, output


@pytest.mark.parametrize('signal_type', [AbortSignal, threading.Event], ids=['signal', 'plain-event'])
def test_stop_before_ready_prevents_pool_start(preview_invocation, monkeypatch, signal_type):
    invoke, pool, _, finalizations = preview_invocation
    stop = signal_type()
    monkeypatch.setattr(preview, '_register_once', stop.set)
    with pytest.raises(AbortedError):
        invoke(stop)
    assert pool.readies == 0 and pool.submissions == [] and finalizations == []


class _ReadyCall:
    """A readiness probe whose cancellation owns a separately gated cleanup."""
    def __init__(self):
        self.waiting = threading.Event()
        self.cancelling = threading.Event()
        self.release = threading.Event()
        self.joined = threading.Event()
        self.future = Future()

    def result(self, timeout=None):
        self.waiting.set()
        return self.future.result(timeout)

    def done(self):
        return self.future.done()

    def add_done_callback(self, callback):
        self.future.add_done_callback(lambda _: callback(self))

    def cancel_and_join(self):
        self.cancelling.set()
        assert self.release.wait(5), 'test did not release readiness cleanup'
        if not self.future.done():
            self.future.set_exception(CancelledError())
        self.joined.set()


@pytest.mark.parametrize('signal_type', [AbortSignal, threading.Event], ids=['signal', 'plain-event'])
def test_stop_during_ready_cancels_and_joins_its_probe(preview_invocation, monkeypatch, signal_type):
    invoke, pool, _, finalizations = preview_invocation
    stop = signal_type()
    probe = _ReadyCall()

    def ready(*, wait_call=None):
        pool.readies += 1
        probe.waiting.set()
        return wait_call(probe, 15) if wait_call else probe.result(timeout=5)

    monkeypatch.setattr(pool, 'ensure_ready', ready)
    worker, finished, output = _threaded_invoke(invoke, stop)
    try:
        assert probe.waiting.wait(5)
        stop.set()
        assert probe.cancelling.wait(1), 'Stop did not signal the owned readiness call'
        assert not finished.is_set() and not probe.joined.is_set()
    finally:
        probe.release.set()
        if not probe.future.done() and not probe.cancelling.is_set():
            probe.future.set_result(True)
        worker.join(5)
    assert not worker.is_alive() and probe.joined.is_set()
    assert len(output) == 1 and isinstance(output[0], AbortedError)
    assert pool.submissions == [] and finalizations == []


@pytest.mark.parametrize('signal_type', [AbortSignal, threading.Event], ids=['signal', 'plain-event'])
@pytest.mark.parametrize('late_failure', [False, True], ids=['late-success', 'cleanup-failure'])
def test_stop_during_render_joins_actual_browser_call_before_return(
    preview_invocation, monkeypatch, signal_type, late_failure,
):
    from tofu_search.fetch._async_browser_runtime import AsyncBrowserRuntime

    invoke, pool, _, finalizations = preview_invocation
    stop = signal_type()
    entered, closing, cleaned = (threading.Event() for _ in range(3))
    release_requested = threading.Event()
    gates, calls, join_entries = [], [], []

    @asynccontextmanager
    async def fake_resource():
        yield None

    runtime = AsyncBrowserRuntime(fake_resource)

    async def action(_resource):
        live, cleanup = asyncio.Event(), asyncio.Event()
        gates.extend([live, cleanup])
        if release_requested.is_set():
            live.set()
            cleanup.set()
        entered.set()
        try:
            try:
                await live.wait()
            except asyncio.CancelledError:
                if late_failure:
                    raise RuntimeError('fake cleanup failure after stop')
                return {'ok': True, 'screenshot': b'late-success'}
            return {'ok': True, 'screenshot': b'not-cancelled'}
        finally:
            closing.set()
            await cleanup.wait()
            cleaned.set()

    class SpyCall:
        def __init__(self, actual):
            self.actual = actual

        def result(self, timeout=None):
            return self.actual.result(timeout)

        def done(self):
            return self.actual.done()

        def add_done_callback(self, callback):
            self.actual.add_done_callback(lambda _: callback(self))

        def cancel_and_join(self):
            join_entries.append(True)
            return self.actual.cancel_and_join()

    def submit(kind, payload):
        call = SpyCall(runtime.submit(action, needs_resource=False))
        calls.append(call)
        return call

    monkeypatch.setattr(pool, 'submit_task', submit)
    worker, finished, output = _threaded_invoke(invoke, stop)
    try:
        assert entered.wait(5)
        stop.set()
        assert closing.wait(1), 'Stop did not signal the owned render call'
        assert join_entries == [True]
        assert not calls[0].actual.done() and not finished.is_set()
        assert finalizations == []
    finally:
        release_requested.set()
        for gate in gates:
            runtime._loop.call_soon_threadsafe(gate.set)
        worker.join(5)
        runtime.shutdown()
    assert not worker.is_alive() and cleaned.is_set() and calls[0].actual.done()
    assert len(output) == 1 and isinstance(output[0], AbortedError)
    assert finalizations == []
    assert runtime.snapshot() == {'active_calls': 0, 'owner_threads': 0}


@pytest.mark.parametrize('signal_type', [AbortSignal, threading.Event], ids=['signal', 'plain-event'])
def test_stop_racing_completed_call_never_publishes_success(
    preview_invocation, monkeypatch, signal_type,
):
    invoke, pool, _, finalizations = preview_invocation
    stop = signal_type()

    class RacingCall:
        joins = 0

        def done(self):
            return True

        def add_done_callback(self, callback):
            callback(self)

        def result(self, timeout=None):
            stop.set()
            return {'ok': True, 'screenshot': b'racing-success'}

        def cancel_and_join(self):
            self.joins += 1

    call = RacingCall()
    monkeypatch.setattr(pool, 'submit_task', lambda *_args: call)
    with pytest.raises(AbortedError):
        invoke(stop)
    assert call.joins == 1 and finalizations == []


def test_stopping_one_owner_joins_only_its_call(preview_invocation, monkeypatch):
    from tofu_search.fetch._async_browser_runtime import AsyncBrowserRuntime

    invoke, pool, _, finalizations = preview_invocation
    stops = [AbortSignal(), AbortSignal()]
    entered = [threading.Event(), threading.Event()]
    closing = [threading.Event(), threading.Event()]
    gates, calls, joins, outputs = {}, [], [], {}
    release_requested = threading.Event()

    @asynccontextmanager
    async def fake_resource():
        yield None

    runtime = AsyncBrowserRuntime(fake_resource)

    async def action(index):
        live, cleanup = asyncio.Event(), asyncio.Event()
        gates[index] = (live, cleanup)
        if release_requested.is_set():
            live.set()
            cleanup.set()
        entered[index].set()
        try:
            try:
                await live.wait()
            except asyncio.CancelledError:
                return {'ok': True, 'screenshot': b'late-cancelled-owner'}
            return {'ok': True, 'screenshot': b'healthy-owner'}
        finally:
            closing[index].set()
            await cleanup.wait()

    class SpyCall:
        def __init__(self, actual, index):
            self.actual, self.index = actual, index
        def result(self, timeout=None):
            return self.actual.result(timeout)
        def done(self):
            return self.actual.done()
        def add_done_callback(self, callback):
            self.actual.add_done_callback(lambda _: callback(self))
        def cancel_and_join(self):
            joins.append(self.index)
            return self.actual.cancel_and_join()

    def submit(_kind, _payload):
        index = len(calls)
        async def owned(_resource):
            return await action(index)
        call = SpyCall(runtime.submit(owned, needs_resource=False), index)
        calls.append(call)
        return call

    monkeypatch.setattr(pool, 'submit_task', submit)

    def run(index):
        try:
            outputs[index] = invoke(stops[index], owner=41 + index)
        except BaseException as error:
            outputs[index] = error

    workers = [threading.Thread(target=run, args=(index,)) for index in range(2)]
    try:
        workers[0].start()
        assert entered[0].wait(5)
        workers[1].start()
        assert entered[1].wait(5)
        stops[0].set()
        assert closing[0].wait(2) and joins == [0]
        assert not calls[0].actual.done() and workers[0].is_alive()
        runtime._loop.call_soon_threadsafe(gates[1][0].set)
        runtime._loop.call_soon_threadsafe(gates[1][1].set)
        workers[1].join(5)
        assert not workers[1].is_alive()
        assert outputs[1][1]['__screenshot__'] is True
        assert not calls[0].actual.done() and joins == [0]
        assert [item[0][0]['_userId'] for item in finalizations] == [42]
        runtime._loop.call_soon_threadsafe(gates[0][1].set)
        workers[0].join(5)
        assert not workers[0].is_alive() and isinstance(outputs[0], AbortedError)
        assert calls[0].actual.done() and calls[1].actual.done()
    finally:
        release_requested.set()
        for live, cleanup in list(gates.values()):
            runtime._loop.call_soon_threadsafe(live.set)
            runtime._loop.call_soon_threadsafe(cleanup.set)
        for worker in workers:
            if worker.ident is not None:
                worker.join(5)
        runtime.shutdown()
    assert runtime.snapshot() == {'active_calls': 0, 'owner_threads': 0}


def test_wait_registration_failure_joins_call_before_propagating_error(preview_invocation, monkeypatch):
    invoke, pool, _, finalizations = preview_invocation
    stop = AbortSignal()
    closing, release, joined = (threading.Event() for _ in range(3))

    class BrokenCall:
        def add_done_callback(self, _callback):
            raise RuntimeError('fake callback registration failed')
        def done(self):
            return joined.is_set()
        def cancel_and_join(self):
            closing.set()
            assert release.wait(5)
            joined.set()

    monkeypatch.setattr(pool, 'submit_task', lambda *_: BrokenCall())
    worker, finished, output = _threaded_invoke(invoke, stop)
    try:
        assert closing.wait(5)
        assert not finished.is_set() and not joined.is_set()
    finally:
        release.set()
        worker.join(5)
    assert not worker.is_alive() and joined.is_set()
    assert len(output) == 1 and isinstance(output[0], RuntimeError)
    assert str(output[0]) == 'fake callback registration failed'
    assert finalizations == []


def test_real_completed_failure_racing_stop_keeps_its_error(preview_invocation, monkeypatch):
    invoke, pool, _, finalizations = preview_invocation
    stop = AbortSignal()

    class FailedCall:
        def done(self):
            return True
        def add_done_callback(self, callback):
            callback(self)
        def result(self, timeout=None):
            stop.set()
            raise RuntimeError('fake renderer failed before stop')
        def cancel_and_join(self):
            raise RuntimeError('fake renderer failed before stop')

    monkeypatch.setattr(pool, 'submit_task', lambda *_: FailedCall())
    with pytest.raises(RuntimeError, match='fake renderer failed before stop'):
        invoke(stop)
    assert finalizations == []
