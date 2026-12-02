"""tests/browser/test_browser_page_preview.py — server-side page preview tool.

Covers lib/browser/preview.py (arg validation, virtual-host fulfilment,
traversal guards, report shaping) and its wiring (dispatch table, tool
schema gate, trusted-input annotation helper). No real Chromium — the
pool is faked behind ``register_task_kind`` / ``_task_q``.
"""

from contextlib import asynccontextmanager
import os
import sys
import types

import pytest

pytestmark = pytest.mark.unit

import lib.browser.preview as pv
from lib.browser.dispatch import BROWSER_HANDLERS, normalize_browser_args
from lib.browser.handlers._interact import _trusted_suffix
from lib.tools.browser import BROWSER_TOOL_NAMES, PAGE_PREVIEW_TOOL_NAMES


@asynccontextmanager
async def _fake_resource():
    yield None


def _owned_render(browser, payload):
    from tofu_search.fetch._async_browser_runtime import AsyncBrowserRuntime
    runtime = AsyncBrowserRuntime(_fake_resource)
    async def render(_): return await pv._do_page_preview(browser, payload)
    try: return runtime.submit(render, needs_resource=False).result(5)
    finally: runtime.shutdown()


def _owned_fulfiller(root, blocked, missing):
    def invoke(route):
        from tofu_search.fetch._async_browser_runtime import AsyncBrowserRuntime
        runtime = AsyncBrowserRuntime(_fake_resource)
        async def fulfill(_):
            await pv._virtual_host_fulfiller(root, blocked, missing)(route)
        try: return runtime.submit(fulfill, needs_resource=False).result(5)
        finally: runtime.shutdown()
    return invoke


# ── arg validation ──────────────────────────────────────────────────

def test_requires_exactly_one_of_path_and_url():
    assert pv.render_page_preview(project_path='/tmp').startswith('Error:')
    both = pv.render_page_preview(project_path='/tmp', path='a.html',
                                  url='http://x.test/')
    assert both.startswith('Error:')


def test_path_mode_requires_a_project():
    out = pv.render_page_preview(project_path=None, path='a.html')
    assert 'requires an attached project' in out


def test_url_mode_rejects_non_http_schemes():
    for bad in ('file:///etc/passwd', 'ftp://x', 'chrome://settings'):
        out = pv.render_page_preview(url=bad)
        assert out.startswith('Error:'), bad


def test_path_mode_rejects_non_html_and_missing(tmp_path):
    (tmp_path / 'notes.txt').write_text('hi')
    out = pv.render_page_preview(project_path=str(tmp_path), path='notes.txt')
    assert 'not an HTML file' in out
    out = pv.render_page_preview(project_path=str(tmp_path), path='gone.html')
    assert 'not found' in out


def test_path_mode_rejects_traversal(tmp_path):
    out = pv.render_page_preview(project_path=str(tmp_path),
                                 path='../../etc/passwd.html')
    assert out.startswith('Error:')


# ── virtual-host fulfilment (pure / fake-route level) ───────────────

def test_resolve_virtual_root_serves_only_inside_the_root(tmp_path):
    (tmp_path / 'ok.css').write_text('body{}')
    got = pv._resolve_virtual_root(str(tmp_path), 'http://tofu-preview.invalid/ok.css')
    assert got and got.endswith('ok.css')
    assert pv._resolve_virtual_root(
        str(tmp_path), 'http://tofu-preview.invalid/../../etc/passwd') is None
    assert pv._resolve_virtual_root(
        str(tmp_path), 'http://tofu-preview.invalid/missing.js') is None


def test_resolve_virtual_root_rejects_symlink_escape(tmp_path):
    outside = tmp_path / 'outside'
    outside.mkdir()
    (outside / 'secret.html').write_text('<h1>x</h1>')
    root = tmp_path / 'root'
    root.mkdir()
    os.symlink(str(outside / 'secret.html'), str(root / 'link.html'))
    assert pv._resolve_virtual_root(
        str(root), 'http://tofu-preview.invalid/link.html') is None


class _FakeRoute:
    def __init__(self, url, method='GET'):
        self.request = types.SimpleNamespace(url=url, method=method)
        self.outcome = None
        self.kwargs = None

    def fulfill(self, **kwargs):
        self.outcome = 'fulfill'
        self.kwargs = kwargs

    def abort(self):
        self.outcome = 'abort'


def test_virtual_host_fulfiller_serves_files_with_js_mime(tmp_path):
    (tmp_path / 'app.js').write_text('console.log(1)')
    blocked, missing = [], []
    fulfill = _owned_fulfiller(str(tmp_path), blocked, missing)
    route = _FakeRoute('http://tofu-preview.invalid/app.js')
    fulfill(route)
    assert route.outcome == 'fulfill'
    assert route.kwargs['status'] == 200
    # ES modules die on a non-JS Content-Type — this is the load-bearing bit.
    assert route.kwargs['content_type'] == 'text/javascript'
    assert b'console.log' in route.kwargs['body']


def test_virtual_host_fulfiller_404s_missing_and_aborts_external(tmp_path):
    blocked, missing = [], []
    fulfill = _owned_fulfiller(str(tmp_path), blocked, missing)
    r404 = _FakeRoute('http://tofu-preview.invalid/nope.css')
    fulfill(r404)
    assert r404.kwargs['status'] == 404 and len(missing) == 1
    ext = _FakeRoute('https://cdn.example.com/lib.js')
    fulfill(ext)
    assert ext.outcome == 'abort' and blocked == ['https://cdn.example.com/lib.js']
    post = _FakeRoute('http://tofu-preview.invalid/app.js', method='POST')
    fulfill(post)
    assert post.kwargs['status'] == 405


# ── pool-side render (faked browser, real _do_page_preview) ─────────

class _FakePage:
    def __init__(self):
        self.listeners = {}
        self.routed = None
        self.url = 'http://tofu-preview.invalid/index.html'

    def on(self, event, cb):
        self.listeners[event] = cb

    def route(self, pattern, handler):
        self.routed = (pattern, handler)

    def goto(self, target, timeout, wait_until):
        self.goto_target = target

    def wait_for_timeout(self, ms):
        self.waited = ms

    def title(self):
        return 'Demo'

    def screenshot(self, **kwargs):
        self.shot_kwargs = kwargs
        return b'\xff\xd8\xff' + b'0' * 128  # tiny stand-in JPEG


class _FakeContext:
    def __init__(self, page):
        self.page = page
        self.closed = False

    def new_page(self):
        return self.page

    def close(self):
        self.closed = True


class _FakeBrowser:
    def __init__(self, page):
        self.page = page
        self.ctx_kwargs = None

    def new_context(self, **kwargs):
        self.ctx_kwargs = kwargs
        self.ctx = _FakeContext(self.page)
        return self.ctx


def test_do_page_preview_file_mode(tmp_path):
    (tmp_path / 'index.html').write_text('<h1>hi</h1>')
    page = _FakePage()
    browser = _FakeBrowser(page)
    res = _owned_render(browser, {
        'mode': 'file', 'web_root': str(tmp_path), 'entry': 'index.html',
        'width': 1000, 'height': 700, 'full_page': False, 'wait_ms': 5,
    })
    assert res['ok'] is True
    assert res['title'] == 'Demo'
    # virtual host installed + navigated to the entry under it
    assert page.routed is not None and page.routed[0] == '**/*'
    assert page.goto_target == 'http://tofu-preview.invalid/index.html'
    assert browser.ctx_kwargs['viewport'] == {'width': 1000, 'height': 700}
    assert browser.ctx_kwargs['java_script_enabled'] is True
    assert browser.ctx.closed is True
    # listeners wired
    assert 'console' in page.listeners and 'pageerror' in page.listeners
    # console capture flows into the result
    page.listeners  # noqa — captured above
    assert isinstance(res['console'], list)


def test_do_page_preview_url_mode_tracks_failed_requests():
    page = _FakePage()
    browser = _FakeBrowser(page)
    res = _owned_render(browser, {
        'mode': 'url', 'url': 'http://127.0.0.1:9/dead',
        'width': 800, 'height': 600, 'wait_ms': 0,
    })
    assert res['ok'] is True
    assert page.routed is None  # url mode never installs the virtual host
    assert 'requestfailed' in page.listeners


def test_do_page_preview_nav_error_still_screenshots():
    page = _FakePage()

    def _boom(target, timeout, wait_until):
        raise RuntimeError('net::ERR_CONNECTION_REFUSED')

    page.goto = _boom
    browser = _FakeBrowser(page)
    res = _owned_render(browser, {
        'mode': 'url', 'url': 'http://127.0.0.1:9/dead', 'wait_ms': 0,
    })
    assert res['ok'] is True
    assert 'ERR_CONNECTION_REFUSED' in res['nav_error']
    assert res['screenshot']  # the error page IS the useful output


# ── caller-side shaping (fake pool module) ──────────────────────────

class _FakeTaskQ:
    def __init__(self, pool):
        self._pool = pool

    def put(self, item):
        (kind, payload), result_q = item
        result_q.put(self._pool.canned)


class _FakePool:
    def __init__(self, canned, ready=True):
        self.canned = canned
        self._ready = ready
        self.kinds = {}
        import queue
        self._task_q = _FakeTaskQ(self)
        self._q = queue  # keep flake quiet about the local import

    def register_async_task_kind(self, kind, handler, *, policy_guard=None):
        self.kinds[kind] = handler
        self.policy_guards = getattr(self, 'policy_guards', {})
        self.policy_guards[kind] = policy_guard

    def submit_task(self, kind, payload):
        from concurrent.futures import Future
        future = Future()
        future.set_result(self.canned)
        return future

    def ensure_ready(self):
        return self._ready


@pytest.fixture
def fake_pool_module(monkeypatch):
    """Install a fake tofu_search.fetch.playwright_pool with a canned pool."""

    def _install(canned, ready=True):
        pool = _FakePool(canned, ready=ready)
        mod = types.ModuleType('tofu_search.fetch.playwright_pool')
        mod._pw_pool = pool
        monkeypatch.setitem(sys.modules,
                            'tofu_search.fetch.playwright_pool', mod)
        monkeypatch.setattr(pv, '_registered', False)
        return pool

    return _install


def _ok_result():
    return {
        'ok': True, 'screenshot': b'\xff\xd8\xff' + b'1' * 256,
        'title': 'T', 'url': 'http://tofu-preview.invalid/index.html',
        'console': [{'type': 'error', 'text': 'boom'}],
        'page_errors': ['ReferenceError: x is not defined'],
        'failed_requests': [], 'missing_files': [], 'blocked_external': [],
        'nav_error': None, 'viewport': [1280, 800], 'elapsed_s': 0.3,
    }


def test_register_once_wires_the_preview_policy_guard(fake_pool_module):
    pool = fake_pool_module(_ok_result())
    pv._register_once()
    assert pool.policy_guards['page_preview'] is pv._preview_pool_policy_guard


def test_register_once_falls_back_for_older_pool_without_guard(fake_pool_module):
    pool = fake_pool_module(_ok_result())
    seen = []
    pool.register_async_task_kind = lambda kind, handler: seen.append((kind, handler))
    pv._register_once()
    assert seen == [('page_preview', pv._do_page_preview)]


def test_render_returns_screenshot_dict_with_report(fake_pool_module):
    fake_pool_module(_ok_result())
    out = pv.render_page_preview(url='http://127.0.0.1:8080/')
    assert isinstance(out, dict) and out.get('__screenshot__') is True
    assert out['dataUrl'].startswith('data:image/jpeg;base64,')
    text = out['_text_fallback']
    assert '[error] boom' in text
    assert 'ReferenceError: x is not defined' in text
    assert 'analyze the screenshot visually' in text


def test_render_reports_pool_unavailable(fake_pool_module):
    fake_pool_module(_ok_result(), ready=False)
    out = pv.render_page_preview(url='http://127.0.0.1:8080/')
    assert out.startswith('Error:') and 'Chromium' in out


def test_render_reports_worker_error(fake_pool_module):
    fake_pool_module({'ok': False, 'error': 'target crashed'})
    out = pv.render_page_preview(url='http://127.0.0.1:8080/')
    assert 'target crashed' in out


def test_report_lists_missing_and_blocked():
    res = _ok_result()
    res['missing_files'] = ['http://tofu-preview.invalid/a.png']
    res['blocked_external'] = ['https://cdn.example.com/x.js']
    text = pv._build_report('index.html', res)
    assert 'does not have' in text and 'a.png' in text
    assert 'blocked' in text and 'cdn.example.com' in text


# ── wiring ──────────────────────────────────────────────────────────

def test_dispatch_table_maps_preview_to_a_local_handler():
    assert 'browser_preview_page' in BROWSER_HANDLERS
    from lib.browser.handlers import _handle_preview_page
    assert BROWSER_HANDLERS['browser_preview_page'] is _handle_preview_page


def test_preview_is_not_in_the_extension_tool_family():
    assert 'browser_preview_page' in PAGE_PREVIEW_TOOL_NAMES
    assert 'browser_preview_page' not in BROWSER_TOOL_NAMES


def test_preview_schema_gate_follows_project_attachment():
    from lib.tools.registry._build import _build_page_preview
    ctx_on = types.SimpleNamespace(project_ready=True, tid='t1')
    ctx_off = types.SimpleNamespace(project_ready=False, tid='t2')
    assert [t['function']['name'] for t in _build_page_preview(ctx_on)] == [
        'browser_preview_page']
    assert _build_page_preview(ctx_off) == []


def test_arg_normalization_covers_preview_keys():
    out = normalize_browser_args({'full_page': True, 'wait_ms': 3000,
                                  'path': 'a.html'})
    assert out['fullPage'] is True and out['waitMs'] == 3000
    assert 'full_page' not in out and 'wait_ms' not in out


# ── trusted-input annotation (server side of the 4.6.0 contract) ────

def test_trusted_suffix_annotation():
    assert _trusted_suffix({'trusted': True}) == ' [trusted CDP input]'
    assert 'synthetic fallback' in _trusted_suffix(
        {'trusted': False, 'fallbackReason': 'devtools attached'})
    assert _trusted_suffix({}) == ''  # pre-4.6.0 extension


# ── operator-ban admission (no browser is started by these unit tests) ──

def test_preview_pool_guard_keeps_pinned_passive_local_under_ban(monkeypatch, tmp_path):
    import lib
    import lib.config_dir
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config

    store = tmp_path / 'server_config.json'
    store.write_text('{"search": {"skip_domains_schema": 2, "skip_domains": []}}')
    monkeypatch.setattr(lib.config_dir, 'config_path', lambda _name: str(store))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    with bind_call_config(SearchConfig(skip_domains={'blocked.example'})):
        assert pv._preview_pool_policy_guard({
            'mode': 'file',
            'offline_static_content': b'<!doctype html><title>local</title><h1>safe</h1>',
        })
        assert not pv._preview_pool_policy_guard({
            'mode': 'url', 'url': 'https://blocked.example/'})
    with bind_call_config(SearchConfig(skip_domains=set())):
        assert pv._preview_pool_policy_guard({
            'mode': 'url', 'url': 'https://allowed.example/'})


def test_operator_ban_refuses_url_before_pool_start(monkeypatch, fake_pool_module):
    import lib
    from lib.tools.result_envelope import tool_result_error
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    pool = fake_pool_module(_ok_result())
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'example.invalid/private'})
    pool.ensure_ready = lambda: pytest.fail('ban must be checked before pool startup')
    with bind_call_config(SearchConfig(skip_domains=set())):
        result = pv.render_page_preview(url='http://127.0.0.1:9/allowed')
    error = tool_result_error(result)
    assert error and error.code == 'browser_policy_unenforceable' and not error.retryable


def test_ban_file_admission_is_pinned_safe_static_content(monkeypatch, fake_pool_module, tmp_path):
    import lib
    from lib.tools.result_envelope import tool_result_error
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    pool = fake_pool_module(_ok_result())
    submitted = []
    original = pool.submit_task
    pool.submit_task = lambda kind, payload: (submitted.append(dict(payload)) or original(kind, payload))
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'example.invalid'})
    (tmp_path / 'plain.html').write_text('<!doctype html><title>local</title><h1>Hi</h1>')
    (tmp_path / 'script.html').write_text('<script>window.open("http://127.0.0.1:9/")</script>')
    with bind_call_config(SearchConfig(skip_domains=set())):
        local = pv.render_page_preview(project_path=str(tmp_path), path='plain.html')
        refused = pv.render_page_preview(project_path=str(tmp_path), path='script.html')
    assert local.get('__screenshot__')
    assert submitted[0]['offline_static_content'] == b'<!doctype html><title>local</title><h1>Hi</h1>'
    assert len(submitted) == 1
    error = tool_result_error(refused)
    assert error and error.code == 'browser_policy_unenforceable'


def test_missing_host_policy_refuses_instead_of_assuming_empty(monkeypatch, fake_pool_module):
    import lib
    from lib.tools.result_envelope import tool_result_error
    pool = fake_pool_module(_ok_result())
    monkeypatch.delattr(lib, 'SKIP_DOMAINS')
    pool.ensure_ready = lambda: pytest.fail('unknown policy must fail before pool startup')
    error = tool_result_error(pv.render_page_preview(url='http://127.0.0.1:9/'))
    assert error and error.code == 'browser_policy_unenforceable'


def test_policy_is_rechecked_after_pool_start(monkeypatch, fake_pool_module):
    import lib
    from lib.tools.result_envelope import tool_result_error
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    pool = fake_pool_module(_ok_result())
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    def change_policy():
        monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'example.invalid'})
        return True
    pool.ensure_ready = change_policy
    pool.submit_task = lambda *_: pytest.fail('policy changed before submission')
    with bind_call_config(SearchConfig(skip_domains=set())):
        error = tool_result_error(pv.render_page_preview(url='http://127.0.0.1:9/'))
    assert error and error.code == 'browser_policy_unenforceable'


def test_operator_ban_change_and_independent_call_config(monkeypatch, fake_pool_module):
    import lib
    from concurrent.futures import ThreadPoolExecutor
    from threading import Barrier
    from lib.tools.result_envelope import tool_result_error
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    fake_pool_module(_ok_result())
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    barrier = Barrier(2)
    def call(entries):
        with bind_call_config(SearchConfig(skip_domains=entries)):
            barrier.wait(timeout=5)
            return pv.render_page_preview(url='http://127.0.0.1:9/')
    with ThreadPoolExecutor(max_workers=2) as executor:
        blocked = executor.submit(call, {'example.invalid'})
        allowed = executor.submit(call, set())
        assert tool_result_error(blocked.result()).code == 'browser_policy_unenforceable'
        assert allowed.result().get('__screenshot__')
    with bind_call_config(SearchConfig(skip_domains=set())):
        monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'example.invalid'})
        assert tool_result_error(pv.render_page_preview(url='http://127.0.0.1:9/'))
        monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
        assert pv.render_page_preview(url='http://127.0.0.1:9/').get('__screenshot__')


def test_worker_rechecks_policy_before_creating_context(monkeypatch):
    import lib
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'example.invalid'})
    browser = _FakeBrowser(_FakePage())
    with bind_call_config(SearchConfig(skip_domains=set())):
        result = _owned_render(browser, {'mode': 'url', 'url': 'http://127.0.0.1:9/'})
    assert result['ok'] is False and result['error_code'] == 'browser_policy_unenforceable'
    assert browser.ctx_kwargs is None


@pytest.mark.parametrize('document', [
    b'<script>alert(1)</script>', b'<ScRiPt>alert(1)</sCriPt>',
    b'<img src="http://127.0.0.1:9/x">', b'<a href="/x">x</a>',
    b'<meta http-equiv="refresh" content="0;url=http://127.0.0.1:9/">',
    b'<base href="http://127.0.0.1:9/">', b'<style>@import "http://127.0.0.1:9/";</style>',
    b'<svg><image href="http://127.0.0.1:9/" /></svg>',
    b'<math><mi>x</mi></math>', b'<template><script>x</script></template>',
    b'<iframe srcdoc="x"></iframe>', b'<p onload=alert(1)>x</p>',
    b'<script\x00>window.open("http://127.0.0.1:9/")</script>',
    b'<p>oops <not-closed', b'<p><script src="./child.js"></script></p>',
    b'\xff\xfe<\x00p\x00>\x00x\x00',
])
def test_passive_local_proof_rejects_active_ambiguous_or_non_utf8_markup(document):
    assert not pv._passive_document(document)


@pytest.mark.parametrize('document', [
    b'<!DOCTYPE html><TITLE>LOCAL</TITLE><p>safe &lt;script&gt; &amp; text</p>',
    '<html><body><h1>离线</h1><p>hello</p></body></html>'.encode(),
])
def test_passive_local_proof_accepts_only_inert_text(document):
    assert pv._passive_document(document)


def test_preview_preserves_call_binding_across_authenticated_dispatches(monkeypatch, fake_pool_module):
    import lib
    from concurrent.futures import ThreadPoolExecutor
    from threading import Barrier
    from lib.browser.dispatch import execute_browser_tool
    from lib.tools.result_envelope import tool_result_error
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    fake_pool_module(_ok_result())
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    barrier = Barrier(2)
    def call(owner, entries):
        with bind_call_config(SearchConfig(skip_domains=entries)):
            barrier.wait(timeout=5)
            return execute_browser_tool('browser_preview_page',
                {'url': 'http://127.0.0.1:9/'}, owner_user_id=owner)
    with ThreadPoolExecutor(max_workers=2) as executor:
        blocked = executor.submit(call, '1', {'example.invalid'})
        allowed = executor.submit(call, '2', set())
        assert tool_result_error(blocked.result()).code == 'browser_policy_unenforceable'
        assert allowed.result().get('__screenshot__')


def test_preview_timeout_cancels_and_joins_owned_call(monkeypatch, fake_pool_module):
    import lib
    from concurrent.futures import TimeoutError
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    pool = fake_pool_module(_ok_result())
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    class Call:
        joined = False
        def result(self, timeout):
            raise TimeoutError()
        def cancel_and_join(self):
            self.joined = True
    call = Call()
    pool.submit_task = lambda *_: call
    with bind_call_config(SearchConfig(skip_domains=set())):
        result = pv.render_page_preview(url='http://127.0.0.1:9/')
    assert 'timed out' in result and call.joined


def test_cancelled_preview_joins_context_cleanup(monkeypatch):
    import asyncio
    import lib
    import threading
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    from tofu_search.fetch._async_browser_runtime import AsyncBrowserRuntime
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    entered = threading.Event()
    page = _FakePage()
    async def blocked_goto(*_args, **_kwargs):
        entered.set()
        await asyncio.Event().wait()
    page.goto = blocked_goto
    browser = _FakeBrowser(page)
    runtime = AsyncBrowserRuntime(_fake_resource)
    async def render(_):
        return await pv._do_page_preview(browser, {'mode': 'url', 'url': 'http://127.0.0.1:9/'})
    try:
        with bind_call_config(SearchConfig(skip_domains=set())):
            call = runtime.submit(render, needs_resource=False)
        assert entered.wait(5)
        call.cancel_and_join()
        assert browser.ctx.closed and call.done()
        assert runtime.snapshot()['active_calls'] == 0
    finally:
        runtime.shutdown()


def test_passive_navigation_failure_does_not_publish_screenshot(monkeypatch):
    import lib
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'example.invalid'})
    page = _FakePage()
    def fail(*_args, **_kwargs):
        raise RuntimeError('navigation failed')
    page.goto = fail
    browser = _FakeBrowser(page)
    with bind_call_config(SearchConfig(skip_domains=set())):
        result = _owned_render(browser, {'mode': 'file', 'web_root': '.', 'entry': 'index.html',
                                        'offline_static_content': b'<p>passive</p>'})
    assert result['ok'] is False and result['error_code'] == 'browser_preview_navigation_failed'
    assert browser.ctx.closed


def test_passive_file_read_refuses_symlink_replacement(tmp_path):
    root = tmp_path / 'root'
    root.mkdir()
    outside = tmp_path / 'outside'
    outside.mkdir()
    (outside / 'index.html').write_text('<p>outside</p>')
    (root / 'file.html').symlink_to(outside / 'index.html')
    (root / 'dir').symlink_to(outside, target_is_directory=True)
    assert pv._read_passive_file(str(root), 'file.html') is None
    assert pv._read_passive_file(str(root), 'dir/index.html') is None


def test_preview_reads_persisted_ban_changes_and_refuses_bad_store(monkeypatch, fake_pool_module, tmp_path):
    import json
    import lib
    import lib.config_dir
    from lib.tools.result_envelope import tool_result_error
    from tofu_search import SearchConfig
    from tofu_search.config import bind_call_config
    pool = fake_pool_module(_ok_result())
    store = tmp_path / 'server_config.json'
    monkeypatch.setattr(lib.config_dir, 'config_path', lambda _name: str(store))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {'search': {'skip_domains': [], 'skip_domains_schema': 2}})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    with bind_call_config(SearchConfig(skip_domains=set())):
        store.write_text(json.dumps({'search': {'skip_domains': ['persisted.invalid'], 'skip_domains_schema': 2}}))
        error = tool_result_error(pv.render_page_preview(url='http://127.0.0.1:9/'))
        assert error and error.code == 'browser_policy_unenforceable'
        store.write_text(json.dumps({'search': {'skip_domains': [], 'skip_domains_schema': 2}}))
        assert pv.render_page_preview(url='http://127.0.0.1:9/').get('__screenshot__')
        store.write_text('{broken')
        pool.ensure_ready = lambda: pytest.fail('unreadable policy must refuse before pool startup')
        error = tool_result_error(pv.render_page_preview(url='http://127.0.0.1:9/'))
        assert error and error.code == 'browser_policy_unenforceable'
        store.write_text(json.dumps({'search': {'skip_domains': 'not-a-list'}}))
        error = tool_result_error(pv.render_page_preview(url='http://127.0.0.1:9/'))
        assert error and error.code == 'browser_policy_unenforceable'


def test_removed_saved_ban_does_not_resurrect_stale_mirrors(monkeypatch, fake_pool_module, tmp_path):
    import json
    import lib
    import lib.config_dir
    import tofu_search.config as config
    from lib.tools.result_envelope import tool_result_error
    pool = fake_pool_module(_ok_result())
    store = tmp_path / 'server_config.json'
    store.write_text(json.dumps({'search': {'skip_domains': [], 'skip_domains_schema': 2}}))
    monkeypatch.setattr(lib.config_dir, 'config_path', lambda _name: str(store))
    monkeypatch.setattr(lib, '_SAVED_CONFIG', {'search': {'skip_domains': ['stale.invalid'], 'skip_domains_schema': 2}})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'stale.invalid'})
    monkeypatch.setattr(config, '_global_config', config.SearchConfig(skip_domains={'stale.invalid'}))
    assert pv.render_page_preview(url='http://127.0.0.1:9/').get('__screenshot__')
    with config.bind_call_config(config.SearchConfig(skip_domains={'stricter.invalid'})):
        pool.ensure_ready = lambda: pytest.fail('bound ban must refuse before pool startup')
        error = tool_result_error(pv.render_page_preview(url='http://127.0.0.1:9/'))
    assert error and error.code == 'browser_policy_unenforceable'
