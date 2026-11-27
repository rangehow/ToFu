"""Real tool pipeline + preview, with in-memory task, browser and media ports."""
import asyncio
import base64
import json
import threading
from contextlib import asynccontextmanager
from types import SimpleNamespace

import pytest
import tofu_search

from lib.agent_core.abort_signal import AbortSignal
from lib.browser import preview
from lib.tasks_pkg.handlers import browser as task_browser
from lib.tasks_pkg.tool_dispatch.api import execute_tool_pipeline
from lib.tasks_pkg.tool_display import _build_tool_round_entry
from tests.tasks_pkg.test_tool_outcome_finality import observations, task_for  # noqa: F401

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('mode', ['normal-control', 'stop-in-flight', 'stop-after-dispatch'])
def test_preview_stop_withholds_image_from_pipeline_channels(mode, observations, monkeypatch, tmp_path):
    stopped = mode == 'stop-in-flight'
    after_dispatch = mode == 'stop-after-dispatch'
    import lib
    import lib.config_dir
    import lib.tasks_pkg.coordinator_policy as coordinator_policy
    import lib.tasks_pkg.mcp_result_media as media
    import lib.tasks_pkg.tool_dispatch._pipeline as pipeline
    import lib.tool_results.credential_redaction as redaction
    from tofu_search.fetch._async_browser_runtime import AsyncBrowserRuntime

    events, _audits = observations
    policy = tmp_path / 'server_config.json'
    policy.write_text(json.dumps({'search': {'skip_domains_schema': 2, 'skip_domains': []}}))
    monkeypatch.setattr(lib.config_dir, 'config_path', lambda _name: str(policy))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {'search': {
        'skip_domains_schema': 2, 'skip_domains': []}})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    monkeypatch.setattr(preview, '_register_once', lambda: None)
    monkeypatch.setattr(coordinator_policy, 'conversation_project_path', lambda *_a, **_k: None)
    monkeypatch.setattr(redaction, 'known_credential_redactor',
                        lambda **_kw: redaction.KnownCredentialRedactor.build([]))
    monkeypatch.setattr(pipeline, 'model_supports_vision', lambda _model: True)

    marker = b'preview-stop-image-canary'
    encoded = base64.b64encode(marker).decode('ascii')
    media_writes = []

    def fake_capture(task, captured, *, source_tool, tool_call_id, reference_field):
        media_writes.append(list(captured.image_contents))
        task.setdefault(reference_field, []).append({
            'sourceOrdinal': 0, 'toolCallId': tool_call_id,
            'sourceTool': source_tool, 'attachmentId': 'fake-preview-media'})

    monkeypatch.setattr(media, 'capture_mcp_result_images', fake_capture)
    entered, closing, cleaned = (threading.Event() for _ in range(3))
    release_requested = threading.Event()
    gates, calls, join_count = [], [], []

    @asynccontextmanager
    async def fake_resource():
        yield None

    runtime = AsyncBrowserRuntime(fake_resource)

    async def render(_resource):
        cleanup_gate = asyncio.Event()
        gates.append(cleanup_gate)
        if release_requested.is_set():
            cleanup_gate.set()
        entered.set()
        try:
            if stopped:
                try:
                    await asyncio.Event().wait()
                except asyncio.CancelledError:
                    # Even a coroutine that tries to produce late pixels must
                    # not escape its BrowserCall cancellation boundary.
                    return {'ok': True, 'screenshot': marker, 'title': 'fake'}
            return {'ok': True, 'screenshot': marker, 'title': 'fake'}
        finally:
            closing.set()
            if stopped:
                await cleanup_gate.wait()
            cleaned.set()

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
            join_count.append(True)
            return self.actual.cancel_and_join()

    class Pool:
        def ensure_ready(self, *, wait_call=None):
            return True
        def submit_task(self, kind, payload):
            assert kind == 'page_preview'
            call = CallSpy(runtime.submit(render, needs_resource=False))
            calls.append(call)
            return call

    monkeypatch.setattr(tofu_search, 'get_playwright_pool', lambda: Pool())
    handler_calls, handler_receipts = [], []

    def handler(*args):
        handler_calls.append(args)
        receipt = task_browser._handle_browser_tool(*args)
        handler_receipts.append(receipt)
        return receipt

    if after_dispatch:
        import lib.browser.dispatch as browser_dispatch
        dispatch_call = browser_dispatch.execute_browser_tool

        def stop_after_dispatch(*args, **kwargs):
            result = dispatch_call(*args, **kwargs)
            if isinstance(result, dict) and result.get('__screenshot__'):
                # The renderer has returned; Stop arrives before this handler's
                # presentation boundary, so neither path may publish pixels.
                task['aborted'] = True
                task['abort_event'].set()
            return result

        monkeypatch.setattr(browser_dispatch, 'execute_browser_tool', stop_after_dispatch)
    task = task_for(handler, mode='legacy', name='browser_preview_page')
    task['abort_event'] = AbortSignal()
    arguments = {'url': 'https://example.test/fake'}
    _, row, _ = _build_tool_round_entry(
        'browser_preview_page', arguments, 'preview-call', json.dumps(arguments), 1, False)
    row['llmRound'] = 0
    task['toolRounds'] = [row]
    call = {'id': 'preview-call', 'type': 'function', 'function': {
        'name': 'browser_preview_page', 'arguments': json.dumps(arguments)}}
    messages, captured, failures = [], [], []

    def run_pipeline():
        try:
            execute_tool_pipeline(
                task, [(call, 'browser_preview_page', 'preview-call', arguments, 1, row, None)],
                cfg={'autoApply': True}, project_path=None, project_enabled=False,
                tool_list=[], messages=messages, all_search_results_text=[],
                round_num=0, model='fake-vision',
                internal_result_sink=SimpleNamespace(
                    capture=lambda call_id, value: captured.append(value)))
        except BaseException as error:
            failures.append(error)

    worker = threading.Thread(target=run_pipeline, name='fake-preview-real-pipeline')
    worker.start()
    try:
        assert entered.wait(5), 'real task handler never entered the fake render'
        if stopped:
            task['aborted'] = True
            task['abort_event'].set()
            assert closing.wait(2), 'Stop did not reach BrowserCall cleanup'
            assert join_count == [True] and worker.is_alive()
            assert not calls[0].actual.done() and not cleaned.is_set()
            assert media_writes == []
            assert encoded not in json.dumps(events, default=str)
    finally:
        release_requested.set()
        for gate in gates:
            runtime._loop.call_soon_threadsafe(gate.set)
        worker.join(5)
        runtime.shutdown()
    assert not worker.is_alive() and not failures and cleaned.is_set()
    assert len(handler_calls) == 1
    returned = handler_receipts[0][1] if handler_receipts else None
    if stopped:
        assert handler_receipts == [], 'in-flight Stop must abort before a receipt returns'
    else:
        assert len(handler_receipts) == 1
    assert calls[0].actual.done()
    assert runtime.snapshot() == {'active_calls': 0, 'owner_threads': 0}

    channels = json.dumps({'row': row, 'messages': messages, 'events': events,
                           'media': media_writes,
                           'captured': [value.manifest() for value in captured]}, default=str)
    if stopped or after_dispatch:
        assert join_count == ([True] if stopped else []) and media_writes == []
        assert encoded not in channels and 'imageDataUris' not in channels
        if after_dispatch:
            assert isinstance(returned, str) and 'Task aborted' in returned
            assert not isinstance(returned, dict)
        assert not task.get('_activeToolContexts')
    else:
        assert join_count == [] and len(media_writes) == 1
        assert isinstance(returned, dict) and returned['__screenshot__'] is True
        assert encoded in channels and 'imageDataUris' in channels
        assert any(event.get('type') == 'tool_result' for event in events)
        assert any(event.get('type') == 'tool_complete' for event in events)
