"""lib/browser/preview.py — Server-side rendered page preview (Rust-backed planner & policy)."""

from __future__ import annotations

import asyncio as asyncio
import base64
from concurrent.futures import TimeoutError as FutureTimeout
from contextvars import Context
import inspect
import io
import mimetypes
import os
import stat
import threading
import time
from urllib.parse import quote, unquote, urlsplit

from lib.browser import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['render_page_preview']

_TASK_KIND, _VIRTUAL_ORIGIN, _POLICY_ERROR = 'page_preview', 'http://tofu-preview.invalid', 'browser_policy_unenforceable'
_CALL_TIMEOUT_S, _NAV_TIMEOUT_MS, _MAX_WAIT_MS = 45, 15_000, 15_000
_MAX_FILE_BYTES, _SHOT_MAX_BYTES = 32 * 1024 * 1024, 500 * 1024
_MAX_CONSOLE, _MAX_ERRORS, _MAX_FAILED, _TEXT_ITEM_CHARS = 50, 20, 20, 300
_registered, _register_lock = False, threading.Lock()


def _domain_seq(raw) -> tuple[bool, list[str]]:
    return (True, list(raw)) if isinstance(raw, (set, frozenset, list, tuple)) and all(isinstance(e, str) for e in raw) else (False, [])


def _operator_bans_active():
    import lib
    from lib.config_dir import config_path
    from lib.json_store import read_json
    from lib.search.saved_domain_lists import strict_saved_skip_domains
    from lib.search.search_runtime import prepare_search_dependency_import
    prepare_search_dependency_import()
    from tofu_search.config import get_config

    persisted = strict_saved_skip_domains(read_json(config_path('server_config.json'), default={}, strict=True))
    prior = strict_saved_skip_domains(lib._SAVED_CONFIG)
    host_ok, host_list = _domain_seq(lib.SKIP_DOMAINS)
    effective = get_config()
    scoped_ok, scoped_list = _domain_seq(effective.skip_domains if effective is not Context().run(get_config) else ())
    return bool(_rust_bridge.call('preview_check_operator_bans', {
        'persisted': list(persisted), 'prior': list(prior),
        'host_valid': host_ok, 'host': host_list, 'scoped_valid': scoped_ok, 'scoped': scoped_list,
    }))


def _passive_document(content):
    if not isinstance(content, bytes) or len(content) > _MAX_FILE_BYTES:
        return False
    return bool(_rust_bridge.call('preview_is_passive_document', {'content_b64': base64.b64encode(content).decode('ascii')}))


def _read_passive_file(root, entry):
    nofollow, directory = getattr(os, 'O_NOFOLLOW', None), getattr(os, 'O_DIRECTORY', None)
    parts = entry.split('/')
    if nofollow is None or directory is None or not parts or any(part in ('', '.', '..') for part in parts):
        return None
    fds = []
    try:
        flags = os.O_RDONLY | nofollow | getattr(os, 'O_NONBLOCK', 0)
        fds.append(os.open(root, flags | directory))
        for i, part in enumerate(parts):
            fds.append(os.open(part, flags | (directory if i < len(parts) - 1 else 0), dir_fd=fds[-1]))
        if not stat.S_ISREG(os.fstat(fds[-1]).st_mode):
            return None
        with os.fdopen(os.dup(fds[-1]), 'rb') as source:
            return source.read(_MAX_FILE_BYTES + 1)
    except (OSError, ValueError):
        return None
    finally:
        for fd in reversed(fds):
            os.close(fd)


def _preview_policy_problem(payload, *, capture_local):
    try:
        active = _operator_bans_active()
    except Exception as error:
        logger.warning('[Preview] operator policy unavailable: %s', type(error).__name__)
        return 'The current search.skip_domains policy could not be verified.'
    if not active:
        return None
    if payload.get('mode') == 'file':
        content = payload.get('offline_static_content')
        if content is None and capture_local:
            try:
                content = _read_passive_file(payload['web_root'], payload['entry'])
            except (KeyError, TypeError):
                content = None
            if _passive_document(content):
                payload['offline_static_content'] = content
        if _passive_document(content):
            return None
    return 'An operator search.skip_domains ban is active, but this preview cannot enforce it before every possible network request.'


def _typed_error_from_spec(spec: dict) -> str:
    from lib.tools.result_envelope import typed_tool_error
    return typed_tool_error(spec['code'], retryable=bool(spec['retryable']),
                            message=spec['message'], next_action=spec['next_action']).to_envelope_text()


def _policy_refusal(message):
    return _typed_error_from_spec(_rust_bridge.call('preview_policy_refusal_spec', {'message': str(message)}))


def _capped(lst, item, cap):
    if len(lst) < cap:
        lst.append(item)


def _resolve_virtual_root(web_root, url):
    path = unquote(urlsplit(url).path).lstrip('/') or 'index.html'
    root = os.path.realpath(web_root)
    cand = os.path.realpath(os.path.join(root, path))
    return cand if (cand == root or cand.startswith(root + os.sep)) and os.path.isfile(cand) else None


def _guess_mime(path):
    hit = _rust_bridge.call('preview_guess_mime', {'path': str(path or '')})
    return str(hit) if hit else (mimetypes.guess_type(path)[0] or 'application/octet-stream')


async def _await_browser_result(value):
    return await value if inspect.isawaitable(value) else value


def _virtual_host_fulfiller(web_root, blocked_external, missing, *, pinned_entry=None, pinned_content=None):
    from tofu_search.fetch.playwright_pool import bind_browser_blocking
    blocking = bind_browser_blocking()
    safe_headers = {'Cache-Control': 'no-store', 'X-Content-Type-Options': 'nosniff'}

    def read_response(url):
        target = _resolve_virtual_root(web_root, url)
        if target is None:
            return {'status': 404, 'body': 'not found', 'content_type': 'text/plain'}, True
        try:
            if os.path.getsize(target) > _MAX_FILE_BYTES:
                return {'status': 413, 'body': 'file too large for preview', 'content_type': 'text/plain'}, False
            with open(target, 'rb') as source:
                body = source.read()
        except OSError as error:
            logger.debug('[Preview] read failed for %s: %s', target, error)
            return {'status': 404, 'body': 'read error', 'content_type': 'text/plain'}, False
        return {'status': 200, 'body': body, 'content_type': _guess_mime(target), 'headers': safe_headers}, False

    async def fulfill(route):
        url = route.request.url or ''
        decision = _rust_bridge.call('preview_classify_virtual_request', {
            'url': url, 'method': route.request.method or '',
            'pinned_entry': pinned_entry, 'has_pinned_content': pinned_content is not None,
        })
        action = decision['action']
        if action == 'serve_pinned':
            await _await_browser_result(route.fulfill(status=200, body=pinned_content, content_type='text/html; charset=utf-8', headers=safe_headers))
        elif action == 'abort':
            await _await_browser_result(route.abort())
        elif action == 'abort_external':
            _capped(blocked_external, decision['clipped_url'], _MAX_FAILED)
            try:
                await _await_browser_result(route.abort())
            except Exception as error:
                logger.debug('[Preview] external abort failed (%s): %s', url[:80], error)
        elif action == 'fulfill':
            await _await_browser_result(route.fulfill(**decision['response']))
        else:
            response, absent = await blocking(read_response, url)
            if absent:
                _capped(missing, decision['clipped_url'], _MAX_FAILED)
            await _await_browser_result(route.fulfill(**response))
    return fulfill


async def _do_page_preview(browser, payload):
    problem = _preview_policy_problem(payload, capture_local=False)
    if problem:
        return {'ok': False, 'error_code': _POLICY_ERROR, 'error': problem}
    plan = _rust_bridge.call('preview_prepare_render_plan', {
        'payload': {k: (True if k == 'offline_static_content' and v is not None else v) for k, v in payload.items()},
    }, sanitize=True)
    mode, passive, wait_ms, timeout_ms = plan['mode'], plan['passive'], int(plan['wait_ms']), int(plan['timeout_ms'])
    console_msgs, page_errors, failed_reqs, blocked_external, missing = [], [], [], [], []
    context, t0 = None, time.time()
    try:
        from tofu_search.fetch.playwright_pool import close_browser_context, open_browser_context
        context = await open_browser_context(browser, **plan['context_kwargs'])
        page = await _await_browser_result(context.new_page())
        page.on('console', lambda m: _capped(console_msgs, {'type': m.type, 'text': m.text[:_TEXT_ITEM_CHARS]}, _MAX_CONSOLE))
        page.on('pageerror', lambda e: _capped(page_errors, str(e)[:_TEXT_ITEM_CHARS], _MAX_ERRORS))
        if mode == 'file':
            await _await_browser_result(page.route('**/*', _virtual_host_fulfiller(
                payload['web_root'], blocked_external, missing,
                pinned_entry=payload.get('entry') if passive else None,
                pinned_content=payload.get('offline_static_content') if passive else None)))
            target = _VIRTUAL_ORIGIN + '/' + quote(payload['entry'], safe='/')
        else:
            target = payload['url']
            page.on('requestfailed', lambda r: _capped(failed_reqs, {
                'url': (r.url or '')[:_TEXT_ITEM_CHARS],
                'error': ((r.failure or '') if isinstance(r.failure, str) else str(r.failure))[:_TEXT_ITEM_CHARS],
            }, _MAX_FAILED))
        nav_error = None
        try:
            await _await_browser_result(page.goto(target, timeout=timeout_ms, wait_until='domcontentloaded'))
        except Exception as e:
            nav_error = str(e)[:_TEXT_ITEM_CHARS]
            logger.info('[Preview] navigation issue for %s: %s', target[:100], nav_error)
            if passive:
                return {'ok': False, 'error_code': 'browser_preview_navigation_failed',
                        'error': 'The verified local document could not be rendered.'}
        if wait_ms:
            try:
                await _await_browser_result(page.wait_for_timeout(wait_ms))
            except Exception as e:
                logger.debug('[Preview] settle wait failed: %s', e)
        try:
            title = await _await_browser_result(page.title())
        except Exception as e:
            logger.debug('[Preview] title read failed: %s', e)
            title = ''
        shot = await _await_browser_result(page.screenshot(type='jpeg', quality=80, full_page=bool(plan['full_page'])))
        return {
            'ok': True, 'screenshot': shot, 'title': title, 'url': page.url,
            'console': console_msgs, 'page_errors': page_errors, 'failed_requests': failed_reqs,
            'missing_files': missing, 'blocked_external': blocked_external, 'nav_error': nav_error,
            'viewport': [plan['width'], plan['height']], 'elapsed_s': round(time.time() - t0, 2),
        }
    except Exception as e:
        logger.warning('[Preview] render failed: %s', e, exc_info=True)
        return {'ok': False, 'error': str(e)}
    finally:
        if context:
            try:
                await close_browser_context(context)
            except Exception as e:
                logger.debug('[Preview] context close failed: %s', e)


def _preview_pool_policy_guard(payload):
    return _preview_policy_problem(payload, capture_local=False) is None


def _register_once():
    global _registered
    if _registered:
        return
    with _register_lock:
        if _registered:
            return
        from lib.search.search_runtime import prepare_search_dependency_import
        prepare_search_dependency_import()
        from tofu_search import get_playwright_pool
        register = get_playwright_pool().register_async_task_kind
        try:
            supports_guard = 'policy_guard' in inspect.signature(register).parameters
        except (TypeError, ValueError):
            supports_guard = False
        register(_TASK_KIND, _do_page_preview, **({'policy_guard': _preview_pool_policy_guard} if supports_guard else {}))
        _registered = True


def _compress_shot(jpeg_bytes, full_page, *, force=False):
    if not force and len(jpeg_bytes) <= _SHOT_MAX_BYTES:
        return jpeg_bytes, False
    try:
        from PIL import Image
        img = Image.open(io.BytesIO(jpeg_bytes))
        max_h = 12000 if full_page else 3000
        w, h = img.size
        if h > max_h:
            img = img.resize((int(w * (max_h / h)), max_h), Image.LANCZOS)
        out = io.BytesIO()
        img.convert('RGB').save(out, format='JPEG', quality=70)
        return out.getvalue(), True
    except Exception as e:
        logger.warning('[Preview] recompress failed, using original: %s', e)
        return jpeg_bytes, False


def _build_report(payload_desc, res):
    safe_res = {k: v for k, v in (res or {}).items() if k != 'screenshot'}
    return str(_rust_bridge.call('preview_build_report', {'payload_desc': str(payload_desc or ''), 'res': safe_res}, sanitize=True))


def _raise_if_preview_cancelled(cancellation):
    if cancellation is not None and cancellation.is_set():
        from lib.llm.llm_errors import AbortedError
        raise AbortedError('Browser preview cancelled by its owner')


def _wait_preview_call(call, timeout, cancellation):
    if cancellation is None:
        return call.result(timeout=timeout)
    wake, subscription, join_started = threading.Event(), None, False
    try:
        call.add_done_callback(lambda _done: wake.set())
        subscribe = getattr(cancellation, 'subscribe_event', None)
        if callable(subscribe):
            subscription = subscribe(wake)
            wake.wait(timeout)
        else:
            from lib.browser.queue._dispatch import _wait_for_result
            _wait_for_result(wake, timeout, cancellation)
        if cancellation.is_set():
            join_started = True
            call.cancel_and_join()
            _raise_if_preview_cancelled(cancellation)
        if not call.done():
            raise FutureTimeout()
        result = call.result(timeout=0)
        if cancellation.is_set():
            join_started = True
            call.cancel_and_join()
            _raise_if_preview_cancelled(cancellation)
        return result
    except FutureTimeout:
        raise
    except BaseException as error:
        if not join_started and not call.done():
            try:
                call.cancel_and_join()
            except BaseException as cleanup_error:
                error.add_note('Preview call cleanup failed: ' + type(cleanup_error).__name__)
        raise
    finally:
        if subscription is not None:
            subscription.close()


def _wait_preview_readiness(call, timeout, cancellation):
    from lib.llm.llm_errors import AbortedError
    try:
        return _wait_preview_call(call, timeout, cancellation)
    except AbortedError:
        return None


def render_page_preview(*, project_path=None, path=None, url=None,
                        width=1280, height=800, full_page=False, wait_ms=1500, cancellation=None):
    _raise_if_preview_cancelled(cancellation)
    validated = _rust_bridge.call('preview_validate_input', {
        'has_path': bool(path), 'has_url': bool(url), 'has_project': bool(project_path),
        'url': url, 'width': int(width or 1280), 'height': int(height or 800),
        'full_page': bool(full_page), 'wait_ms': int(wait_ms or 0),
    })
    if not validated.get('ok'):
        return str(validated['error'])
    if path:
        from lib.project_mod.scanner import _safe_path
        try:
            abs_path = _safe_path(project_path, path)
        except ValueError as e:
            return f'Error: {e}'
        root, real_abs = os.path.realpath(project_path), os.path.realpath(abs_path)
        ft = _rust_bridge.call('preview_validate_file_target', {
            'path': path, 'root': root, 'abs_path': real_abs, 'is_file': os.path.isfile(real_abs), 'sep': os.sep,
        })
        if not ft.get('ok'):
            return str(ft['error'])
        payload, desc = dict(ft['payload']), path
    else:
        payload, desc = {'mode': 'url', 'url': url}, url
    payload.update(validated['base_payload'])
    problem = _preview_policy_problem(payload, capture_local=True)
    _raise_if_preview_cancelled(cancellation)
    if problem:
        return _policy_refusal(problem)
    try:
        _register_once()
    except Exception as e:
        logger.warning('[Preview] pool registration failed: %s', e)
        return f'Error: page preview requires tofu-search >= 0.12.0 (PlaywrightPool.register_async_task_kind): {e}'
    _raise_if_preview_cancelled(cancellation)
    try:
        from tofu_search import get_playwright_pool
        _pw_pool = get_playwright_pool()
    except Exception as e:
        logger.warning('[Preview] Playwright pool import failed: %s', e)
        return f'Error: Playwright pool unavailable: {e}'
    _raise_if_preview_cancelled(cancellation)
    ready = (_pw_pool.ensure_ready() if cancellation is None else
             _pw_pool.ensure_ready(wait_call=lambda call, timeout: _wait_preview_readiness(call, timeout, cancellation)))
    _raise_if_preview_cancelled(cancellation)
    if not ready:
        return 'Error: headless Chromium is not available on this server (binary missing or launch failed — see logs).'
    problem = _preview_policy_problem(payload, capture_local=True)
    _raise_if_preview_cancelled(cancellation)
    if problem:
        return _policy_refusal(problem)
    call = _pw_pool.submit_task(_TASK_KIND, payload)
    try:
        result = _wait_preview_call(call, _CALL_TIMEOUT_S, cancellation)
    except FutureTimeout:
        call.cancel_and_join()
        _raise_if_preview_cancelled(cancellation)
        return f'Error: preview render timed out ({_CALL_TIMEOUT_S}s): {desc}'
    _raise_if_preview_cancelled(cancellation)
    safe_res = ({k: v for k, v in result.items() if k != 'screenshot'} if isinstance(result, dict) else result)
    outcome = _rust_bridge.call('preview_classify_outcome', {
        'desc': desc, 'result': safe_res, 'full_page': bool(full_page),
        'width': payload['width'], 'height': payload['height'],
    }, sanitize=True)
    if outcome['kind'] == 'typed_error':
        return _typed_error_from_spec(outcome['spec'])
    if outcome['kind'] == 'error_text':
        return str(outcome['text'])
    shot, compressed = _compress_shot(result['screenshot'], bool(full_page))
    b64 = base64.b64encode(shot).decode('ascii')
    _raise_if_preview_cancelled(cancellation)
    return _rust_bridge.call('preview_build_screenshot_envelope', {
        'original_size': len(result['screenshot']), 'compressed_size': len(shot),
        'compression_applied': compressed, 'full_page': bool(full_page),
        'width': payload['width'], 'height': payload['height'], 'b64': b64, 'report': outcome['report'],
    })
