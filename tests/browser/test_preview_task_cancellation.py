"""Task-to-preview cancellation and result boundaries, without Chromium or network."""

import asyncio
import json
from concurrent.futures import CancelledError, ThreadPoolExecutor, TimeoutError as FutureTimeout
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

    def done(self):
        return not isinstance(self.value, FutureTimeout)

    def add_done_callback(self, callback):
        if self.done():
            callback(self)

    def cancel_and_join(self):
        self.joins += 1


class FakePool:
    def __init__(self, result):
        self.call = FakeCall(result)
        self.readies = 0
        self.submissions = []

    def ensure_ready(self, *, wait_call=None):
        self.readies += 1
        return True

    def submit_task(self, kind, payload):
        self.submissions.append((kind, payload))
        return self.call


@pytest.fixture
def preview_invocation(monkeypatch, tmp_path):
    import lib
    import lib.config_dir

    result = {'ok': True, 'screenshot': b'fake-jpeg', 'title': 'fake'}
    pool = FakePool(result)
    pool.policy_path = tmp_path / 'server_config.json'
    pool.policy_path.write_text(json.dumps({'search': {
        'skip_domains_schema': 2, 'skip_domains': []}}))
    monkeypatch.setattr(lib.config_dir, 'config_path', lambda _name: str(pool.policy_path))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {'search': {
        'skip_domains_schema': 2, 'skip_domains': []}})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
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

    def invoke(abort=None, *, owner=41, task=None, round_entry=None):
        if task is None:
            task = {'id': 'fake-task', '_userId': owner, 'abort_event': abort}
        if round_entry is None:
            round_entry = {}
        return task_browser._handle_browser_tool(
            task, {}, 'browser_preview_page', 'preview-call',
            {'url': 'https://example.test/page', 'wait_ms': 0},
            1, round_entry, {}, '', False)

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


def test_preview_typed_policy_error_keeps_priority_over_stop(preview_invocation, monkeypatch):
    invoke, pool, handlers, finalizations = preview_invocation
    abort = threading.Event()
    refusal = typed_tool_error(
        'browser_policy_unenforceable', retryable=False,
        message='Preview policy cannot be enforced.', next_action='Report the policy blocker.')

    def render(**kwargs):
        abort.set()
        return refusal

    monkeypatch.setattr(_preview, 'render_page_preview', render)
    _, output, _ = invoke(abort)
    assert output is refusal
    assert tool_result_error(output).code == 'browser_policy_unenforceable'
    assert len(handlers) == 1 and pool.submissions == []
    assert finalizations[0][1]['status'] == 'error'


def test_preview_handler_keeps_its_single_argument_contract(monkeypatch):
    seen = []
    monkeypatch.setattr(_preview, 'render_page_preview', lambda **kwargs: seen.append(kwargs) or 'ok')
    assert _preview._handle_preview_page({'path': 'a.html', '_projectPath': '/root'}) == 'ok'
    assert seen == [{'project_path': '/root', 'path': 'a.html', 'url': None,
                    'width': 1280, 'height': 800, 'full_page': False, 'wait_ms': 1500}]


def test_real_preview_policy_refusal_keeps_its_typed_result(preview_invocation):
    invoke, pool, handlers, finalizations = preview_invocation
    pool.policy_path.write_text(json.dumps({'search': {
        'skip_domains_schema': 2, 'skip_domains': ['blocked.example']}}))
    _, output, _ = invoke(threading.Event())
    error = tool_result_error(output)
    assert error.code == 'browser_policy_unenforceable' and not error.retryable
    assert len(handlers) == 1 and pool.readies == 0 and pool.submissions == []
    assert finalizations[0][1]['status'] == 'error'


def test_preexisting_stop_is_not_reported_as_a_policy_refusal(preview_invocation):
    invoke, pool, handlers, finalizations = preview_invocation
    pool.policy_path.write_text(json.dumps({'search': {
        'skip_domains_schema': 2, 'skip_domains': ['blocked.example']}}))
    abort = threading.Event()
    abort.set()
    with pytest.raises(AbortedError):
        invoke(abort)
    assert handlers == [] and pool.readies == 0 and pool.submissions == []
    assert finalizations == []


def test_policy_change_during_ready_refuses_before_browser_submission(preview_invocation, monkeypatch):
    invoke, pool, handlers, finalizations = preview_invocation

    def ready(*, wait_call=None):
        pool.readies += 1
        pool.policy_path.write_text(json.dumps({'search': {
            'skip_domains_schema': 2, 'skip_domains': ['blocked.example']}}))
        return True

    monkeypatch.setattr(pool, 'ensure_ready', ready)
    _, output, _ = invoke(threading.Event())
    assert tool_result_error(output).code == 'browser_policy_unenforceable'
    assert len(handlers) == pool.readies == 1 and pool.submissions == []
    assert finalizations[0][1]['status'] == 'error'


def test_concurrent_owners_keep_stop_policy_and_success_distinct(preview_invocation):
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config

    invoke, pool, handlers, finalizations = preview_invocation
    barrier = threading.Barrier(3)

    def run(owner, *, banned=False, stopped=False):
        abort = threading.Event()
        if stopped:
            abort.set()
        with bind_call_config(SearchConfig(skip_domains={'blocked.example'} if banned else set())):
            barrier.wait(5)
            try:
                return invoke(abort, owner=owner)[1]
            except AbortedError:
                return 'aborted'

    with ThreadPoolExecutor(max_workers=3) as executor:
        allowed = executor.submit(run, 41)
        blocked = executor.submit(run, 42, banned=True)
        stopped = executor.submit(run, 43, stopped=True)
        allowed, blocked, stopped = (future.result(5) for future in (allowed, blocked, stopped))

    assert allowed['__screenshot__'] is True
    assert tool_result_error(blocked).code == 'browser_policy_unenforceable'
    assert stopped == 'aborted'
    assert len(handlers) == 2 and pool.readies == len(pool.submissions) == 1
    assert sorted(item[0][0]['_userId'] for item in finalizations) == [41, 42]
    assert pool.call.joins == 0


def test_timeout_joins_owned_call_before_returning_error(preview_invocation, monkeypatch):
    invoke, pool, handlers, finalizations = preview_invocation
    pool.call.value = FutureTimeout()
    monkeypatch.setattr(preview, '_CALL_TIMEOUT_S', 0)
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

        def done(self):
            return self.actual.done()

        def add_done_callback(self, callback):
            self.actual.add_done_callback(lambda _: callback(self))

        def cancel_and_join(self):
            self.joins += 1
            return self.actual.cancel_and_join()

    def submit(kind, payload):
        assert kind == 'page_preview'
        call = TimedOutCall(runtime.submit(action, needs_resource=False))
        calls.append(call)
        assert entered.wait(5)
        return call

    monkeypatch.setattr(pool, 'submit_task', submit)
    monkeypatch.setattr(preview, '_CALL_TIMEOUT_S', 0)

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


def test_revoked_presentation_does_not_publish_late_preview(
    preview_invocation, monkeypatch,
):
    """A closed occurrence fence protects presentation, not call cleanup."""
    from lib.tasks_pkg.executor import _finalize
    from lib.tasks_pkg.tool_runtime import (
        close_tool_result_publication, context_for_task, unregister_context,
    )

    invoke, pool, _, _ = preview_invocation
    entered, release = threading.Event(), threading.Event()
    events, returned = [], []
    stop = threading.Event()
    task = {'id': 'fake-task', '_userId': 41, 'abort_event': stop}
    row = {'toolCallId': 'preview-call'}
    context = context_for_task(
        task, round_num=1, tool_call_id='preview-call',
        tool_name='browser_preview_page', round_entry=row)
    monkeypatch.setattr(task_browser, '_finalize_tool_round', _finalize._finalize_tool_round)
    monkeypatch.setattr(_finalize, 'append_event', lambda *args, **kwargs: events.append(args))

    def result(timeout=None):
        entered.set()
        assert release.wait(5)
        return {'ok': True, 'screenshot': b'late-fake'}

    monkeypatch.setattr(pool.call, 'result', result)

    def run():
        try:
            returned.append(invoke(task=task, round_entry=row))
        except BaseException as error:
            returned.append(error)

    worker = threading.Thread(target=run, name='fake-preview-presentation')
    worker.start()
    try:
        assert entered.wait(5)
        stop.set()
        # The pipeline normally owns this revocation; Stop alone is not tested
        # as equivalent to closing the presentation authority.
        close_tool_result_publication(
            task, round_num=1, tool_call_id='preview-call', round_entry=row,
            terminal_status='aborted')
        release.set()
        worker.join(5)
        assert not worker.is_alive() and len(returned) == 1
        assert events == [] and 'results' not in row and row['status'] == 'aborted'
        assert context.result_publication.closed
    finally:
        release.set()
        worker.join(5)
        unregister_context(context)


def test_browser_call_exception_does_not_publish_screenshot(preview_invocation):
    invoke, pool, handlers, finalizations = preview_invocation
    pool.call.value = RuntimeError('fake browser call failed')
    with pytest.raises(RuntimeError, match='fake browser call failed'):
        invoke(threading.Event())
    assert len(handlers) == len(pool.submissions) == 1
    assert finalizations == []
