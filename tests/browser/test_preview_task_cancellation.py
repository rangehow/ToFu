"""Task-to-preview cancellation and result boundaries, without Chromium or network."""

import asyncio
from concurrent.futures import CancelledError, TimeoutError as FutureTimeout
from contextlib import asynccontextmanager
import threading

import pytest
import tofu_search

from lib.browser import dispatch, preview
from lib.browser.handlers import _preview
from lib.llm.llm_errors import AbortedError
from lib.tasks_pkg.handlers import browser as task_browser
from lib.tools.result_envelope import ToolResultEnvelopeV2, tool_result_error, typed_tool_error

pytestmark = pytest.mark.unit


class FakeCall:
    def __init__(self, result):
        self.value = result
        self.result_calls = []
        self.joins = 0

    def result(self, timeout=None):
        self.result_calls.append(timeout)
        if isinstance(self.value, BaseException):
            raise self.value
        return self.value

    def cancel_and_join(self):
        self.joins += 1


class FakePool:
    def __init__(self, result):
        self.call = FakeCall(result)
        self.readies = 0
        self.submissions = []

    def ensure_ready(self):
        self.readies += 1
        return True

    def submit_task(self, kind, payload):
        self.submissions.append((kind, payload))
        return self.call


@pytest.fixture
def preview_invocation(monkeypatch):
    result = {'ok': True, 'screenshot': b'fake-jpeg', 'title': 'fake'}
    pool = FakePool(result)
    finalizations, handlers = [], []
    monkeypatch.setattr(preview, '_register_once', lambda: None)
    monkeypatch.setattr(tofu_search, 'get_playwright_pool', lambda: pool)
    monkeypatch.setattr(task_browser, '_finalize_tool_round',
                        lambda *args, **kwargs: finalizations.append((args, kwargs)))
    original_handler = dispatch.BROWSER_HANDLERS['browser_preview_page']

    def observe_handler(*args, **kwargs):
        handlers.append((args, kwargs))
        return original_handler(*args, **kwargs)

    monkeypatch.setitem(dispatch.BROWSER_HANDLERS, 'browser_preview_page', observe_handler)

    def invoke(abort=None, *, owner=41):
        task = {'id': 'fake-task', '_userId': owner, 'abort_event': abort}
        return task_browser._handle_browser_tool(
            task, {}, 'browser_preview_page', 'preview-call',
            {'url': 'https://example.test/page', 'wait_ms': 0},
            1, {}, {}, '', False)

    return invoke, pool, handlers, finalizations


def test_stopped_task_never_enters_preview_or_submits_browser_call(preview_invocation):
    invoke, pool, handlers, finalizations = preview_invocation
    abort = threading.Event()
    abort.set()
    try:
        output = invoke(abort)
    except AbortedError:
        pass
    else:
        pytest.fail('already-stopped preview returned instead of aborting: '
                    f'handler_calls={len(handlers)}, ready_calls={pool.readies}, '
                    f'submissions={len(pool.submissions)}, '
                    f'screenshot={isinstance(output[1], dict) and output[1].get("__screenshot__")}')
    assert handlers == []
    assert pool.readies == 0 and pool.submissions == []
    assert finalizations == []


@pytest.mark.parametrize('with_abort', [False, True])
def test_unstopped_preview_preserves_screenshot(preview_invocation, with_abort):
    invoke, pool, handlers, finalizations = preview_invocation
    _, output, source = invoke(threading.Event() if with_abort else None)
    assert output['__screenshot__'] is True
    assert output['dataUrl'].startswith('data:image/jpeg;base64,')
    assert source is False
    assert len(handlers) == len(pool.submissions) == len(finalizations) == 1
    assert finalizations[0][1]['status'] == 'done'
    assert pool.call.joins == 0


def test_owner_validation_still_precedes_preview(preview_invocation):
    invoke, pool, handlers, finalizations = preview_invocation
    abort = threading.Event()
    abort.set()
    _, output, _ = invoke(abort, owner='')
    assert tool_result_error(output).code == 'browser_owner_required'
    assert handlers == [] and pool.submissions == []
    assert finalizations[0][1]['status'] == 'error'


def test_preview_typed_policy_error_is_not_reclassified(preview_invocation, monkeypatch):
    invoke, pool, handlers, finalizations = preview_invocation
    refusal = typed_tool_error(
        'browser_policy_unenforceable', retryable=False,
        message='Preview policy cannot be enforced.', next_action='Report the policy blocker.')
    monkeypatch.setattr(_preview, 'render_page_preview', lambda **kwargs: refusal)
    _, output, _ = invoke(threading.Event())
    assert isinstance(output, ToolResultEnvelopeV2)
    assert output is refusal
    assert tool_result_error(output).code == 'browser_policy_unenforceable'
    assert len(handlers) == 1 and pool.submissions == []
    assert finalizations[0][1]['status'] == 'error'


def test_timeout_joins_owned_call_before_returning_error(preview_invocation):
    invoke, pool, handlers, finalizations = preview_invocation
    pool.call.value = FutureTimeout()
    _, output, _ = invoke(threading.Event())
    assert 'preview render timed out' in output
    assert pool.call.joins == 1
    assert len(handlers) == len(pool.submissions) == len(finalizations) == 1


def test_timeout_waits_for_real_browser_call_cleanup_before_publication(
    preview_invocation, monkeypatch,
):
    from tofu_search.fetch._async_browser_runtime import AsyncBrowserRuntime

    invoke, pool, _, finalizations = preview_invocation
    entered, closing, cleaned, release_requested = (threading.Event() for _ in range(4))
    release = []
    calls = []
    outputs = []

    @asynccontextmanager
    async def fake_resource():
        yield None

    runtime = AsyncBrowserRuntime(fake_resource)

    async def action(_resource):
        gate = asyncio.Event()
        release.append(gate)
        if release_requested.is_set():
            gate.set()
        entered.set()
        try:
            await asyncio.Event().wait()
        except asyncio.CancelledError:
            # Simulate a renderer trying to return late success after Stop.
            return {'ok': True, 'screenshot': b'late-success'}
        finally:
            closing.set()
            await gate.wait()
            cleaned.set()

    class TimedOutCall:
        def __init__(self, actual):
            self.actual = actual
            self.joins = 0

        def result(self, timeout=None):
            assert entered.wait(5)
            raise FutureTimeout()

        def cancel_and_join(self):
            self.joins += 1
            return self.actual.cancel_and_join()

    def submit(kind, payload):
        assert kind == 'page_preview'
        call = TimedOutCall(runtime.submit(action, needs_resource=False))
        calls.append(call)
        return call

    monkeypatch.setattr(pool, 'submit_task', submit)

    def run():
        try:
            outputs.append(invoke(threading.Event()))
        except BaseException as error:
            outputs.append(error)

    worker = threading.Thread(target=run, name='fake-preview-invocation')
    worker.start()
    try:
        assert closing.wait(5)
        assert calls[0].joins == 1
        assert worker.is_alive() and not calls[0].actual.done()
        assert not cleaned.is_set() and finalizations == [] and outputs == []
    finally:
        release_requested.set()
        if release:
            runtime._loop.call_soon_threadsafe(release[0].set)
        worker.join(5)
        runtime.shutdown()
    assert not worker.is_alive() and cleaned.is_set()
    assert calls[0].actual.done()
    with pytest.raises(CancelledError):
        calls[0].actual.result()
    assert len(outputs) == len(finalizations) == 1
    assert 'preview render timed out' in outputs[0][1]
    assert runtime.snapshot() == {'active_calls': 0, 'owner_threads': 0}


def test_browser_call_exception_does_not_publish_screenshot(preview_invocation):
    invoke, pool, handlers, finalizations = preview_invocation
    pool.call.value = RuntimeError('fake browser call failed')
    with pytest.raises(RuntimeError, match='fake browser call failed'):
        invoke(threading.Event())
    assert len(handlers) == len(pool.submissions) == 1
    assert finalizations == []
