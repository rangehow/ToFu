"""lib/browser/preview.py — Server-side rendered page preview.

Renders an HTML page (a project file or a URL) in the shared Playwright
pool's headless Chromium and returns a ``__screenshot__``-protocol dict:
the rendered screenshot PLUS a console / page-error / failed-request
report in ``_text_fallback`` (which doubles as the degradation text for
text-only models). This is the chrome-devtools-mcp use case — "let the
agent see what the page it wrote looks like when it runs" — riding our
existing pool instead of a raw ``--remote-debugging-port=9222`` port
(which Chrome 136+ refuses on the user's real profile anyway).

Two input modes:

* ``path`` — a project-relative HTML file. The page is served to Chromium
  over a virtual host (``http://tofu-preview.invalid/...``) fulfilled
  straight from the project root, so relative assets AND ES modules work
  (plain ``file://`` blocks module scripts via CORS). Page requests for
  external http(s) resources are aborted and counted. Page-level routes do
  not cover every network channel (for example a popup's first navigation),
  so this is not a general outbound security boundary.
* ``url`` — a real http(s) URL (e.g. the dev server the user just
  started). Rendered directly; failed requests are reported.

The pool-side work runs in :func:`_do_page_preview`, registered once as a
async task kind on the shared pool (tofu_search >= 0.12.0). All feature code
lives here; the pool only gained the generic registry.
"""

from __future__ import annotations

import asyncio as asyncio
import inspect
from concurrent.futures import TimeoutError as FutureTimeout
from contextvars import Context
import base64
import io
import mimetypes
import os
import re
import stat
import threading
import time
from urllib.parse import quote, unquote, urlsplit

from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['render_page_preview']

_TASK_KIND = 'page_preview'
# RFC 2606 .invalid — guaranteed to never resolve, so a fulfil miss can
# never turn into a real network lookup.
_VIRTUAL_ORIGIN = 'http://tofu-preview.invalid'

_CALL_TIMEOUT_S = 45          # caller-side wait for the pool worker
_NAV_TIMEOUT_MS = 15_000      # goto budget (domcontentloaded)
_MAX_WAIT_MS = 15_000         # settle-wait ceiling
_MAX_FILE_BYTES = 32 * 1024 * 1024  # virtual-host fulfilment cap
_MAX_CONSOLE = 50
_MAX_ERRORS = 20
_MAX_FAILED = 20
_TEXT_ITEM_CHARS = 300
_SHOT_MAX_BYTES = 500 * 1024  # JPEG recompress threshold (mirrors extension path)
_POLICY_ERROR = 'browser_policy_unenforceable'

# This deliberately small HTML language contains no attributes, scripting,
# stylesheets, embeds, URLs, or automatic navigations. It is an admission proof
# for a pinned local document, NOT a URL matcher or a network policy.
_PASSIVE_TAGS = frozenset('html head body title main section article header footer nav div span p '
    'h1 h2 h3 h4 h5 h6 b strong em i s pre code blockquote ul ol li dl dt dd '
    'table thead tbody tfoot tr th td caption br hr small sup sub mark abbr cite '
    'q samp kbd var details summary figure figcaption address bdi bdo wbr'.split())
_PASSIVE_MARKUP = re.compile(r'<(/?)([a-zA-Z][a-zA-Z0-9]*)(/?)>|<!doctype\s+html\s*>', re.I)

# Explicit MIME map for the extensions where a wrong Content-Type breaks
# the preview (ES modules are refused outright on a non-JS mime).
_MIME_OVERRIDES = {
    '.js': 'text/javascript', '.mjs': 'text/javascript',
    '.css': 'text/css', '.html': 'text/html', '.htm': 'text/html',
    '.json': 'application/json', '.svg': 'image/svg+xml',
    '.wasm': 'application/wasm', '.map': 'application/json',
}


# ══════════════════════════════════════════════════════════════════════
#  Pool worker side (runs on the dedicated Playwright thread)
# ══════════════════════════════════════════════════════════════════════

def _operator_bans_active():
    """Read the canonical saved operator ban and any stricter call binding.

    The API and execution hosts can have different in-memory snapshots. Read
    the shared saved setting each time, use its canonical migration parser, and
    preserve explicit host/call overrides without resurrecting a stale mirror
    after a ban is removed. Unavailable or malformed state is never empty.
    """
    import lib
    from lib.config_dir import config_path
    from lib.json_store import read_json
    from lib.search.saved_domain_lists import strict_saved_skip_domains
    from lib.search.search_runtime import prepare_search_dependency_import
    prepare_search_dependency_import()
    from tofu_search.config import get_config

    persisted = strict_saved_skip_domains(
        read_json(config_path('server_config.json'), default={}, strict=True))
    prior = strict_saved_skip_domains(lib._SAVED_CONFIG)
    host = lib.SKIP_DOMAINS
    if not isinstance(host, (set, frozenset, list, tuple)) or any(
            not isinstance(entry, str) for entry in host):
        raise ValueError('invalid host search.skip_domains policy')
    host = set(host)
    effective = get_config()
    # A fresh context reads the package global rather than the caller override.
    # Only the latter is extra authority; the global can be a stale mirror of
    # a removed persisted ban when the search bridge was never activated.
    scoped = effective.skip_domains if effective is not Context().run(get_config) else ()
    if not isinstance(scoped, (set, frozenset, list, tuple)) or any(
            not isinstance(entry, str) for entry in scoped):
        raise ValueError('invalid call-bound search.skip_domains policy')
    return bool(persisted or (host if host != prior else ()) or scoped)


def _passive_document(content):
    """Prove a bounded UTF-8 document contains only passive, attribute-free tags."""
    if not isinstance(content, bytes) or len(content) > _MAX_FILE_BYTES:
        return False
    try:
        text = content.decode('utf-8')
    except UnicodeDecodeError:
        return False
    if any(ord(char) < 32 and char not in '\t\n\r' or ord(char) == 127 for char in text):
        return False
    offset = 0
    while (offset := text.find('<', offset)) != -1:
        match = _PASSIVE_MARKUP.match(text, offset)
        if not match or (match.group(2) and match.group(2).lower() not in _PASSIVE_TAGS):
            return False
        offset = match.end()
    return True


def _read_passive_file(root, entry):
    """Read one regular file without following a swapped symlink below root."""
    nofollow = getattr(os, 'O_NOFOLLOW', None)
    directory = getattr(os, 'O_DIRECTORY', None)
    if nofollow is None or directory is None:
        return None
    parts = entry.split('/')
    if not parts or any(part in ('', '.', '..') for part in parts):
        return None
    fds = []
    try:
        flags = os.O_RDONLY | nofollow | getattr(os, 'O_NONBLOCK', 0)
        fds.append(os.open(root, flags | directory))
        for index, part in enumerate(parts):
            fds.append(os.open(part, flags | (directory if index < len(parts) - 1 else 0),
                               dir_fd=fds[-1]))
        if not stat.S_ISREG(os.fstat(fds[-1]).st_mode):
            return None
        with os.fdopen(os.dup(fds[-1]), 'rb') as source:
            return source.read(_MAX_FILE_BYTES + 1)
    except (OSError, ValueError):
        return None
    finally:
        for descriptor in reversed(fds):
            os.close(descriptor)


def _preview_policy_problem(payload, *, capture_local):
    """Refuse network-capable preview while an operator ban is effective."""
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
    return ('An operator search.skip_domains ban is active, but this preview '
            'cannot enforce it before every possible network request.')


def _policy_refusal(message):
    from lib.tools.result_envelope import typed_tool_error
    return typed_tool_error(
        _POLICY_ERROR, retryable=False, message=message,
        next_action=('Do not retry this preview through another network transport. '
                     'Use a verified passive local HTML file or an allowed source '
                     'through a tool that enforces the operator ban.')).to_envelope_text()


def _capped(lst, item, cap):
    if len(lst) < cap:
        lst.append(item)


def _resolve_virtual_root(web_root, url):
    """Map a virtual-host URL to a file under ``web_root`` (or None).

    Pure and Playwright-free so the traversal guard is unit-testable.
    ``realpath`` on BOTH sides collapses symlink escapes: a symlink inside
    the project that points outside resolves outside and is rejected.
    """
    path = unquote(urlsplit(url).path).lstrip('/')
    if not path:
        path = 'index.html'
    root = os.path.realpath(web_root)
    cand = os.path.realpath(os.path.join(root, path))
    if cand != root and not cand.startswith(root + os.sep):
        return None
    if not os.path.isfile(cand):
        return None
    return cand


def _guess_mime(path):
    ext = os.path.splitext(path)[1].lower()
    if ext in _MIME_OVERRIDES:
        return _MIME_OVERRIDES[ext]
    return mimetypes.guess_type(path)[0] or 'application/octet-stream'


async def _await_browser_result(value):
    return await value if inspect.isawaitable(value) else value


def _virtual_host_fulfiller(web_root, blocked_external, missing, *, pinned_entry=None, pinned_content=None):
    """Serve an offline project through helpers owned by the active browser call."""
    from tofu_search.fetch.playwright_pool import bind_browser_blocking
    blocking = bind_browser_blocking()
    def read_response(url, method):
        if method not in ('GET', 'HEAD'):
            return {'status':405, 'body':'method not allowed', 'content_type':'text/plain'}, False
        target = _resolve_virtual_root(web_root, url)
        if target is None:
            return {'status':404, 'body':'not found', 'content_type':'text/plain'}, True
        try:
            if os.path.getsize(target) > _MAX_FILE_BYTES:
                return {'status':413, 'body':'file too large for preview', 'content_type':'text/plain'}, False
            with open(target, 'rb') as source:
                body = source.read()
        except OSError as error:
            logger.debug('[Preview] read failed for %s: %s', target, error)
            return {'status':404, 'body':'read error', 'content_type':'text/plain'}, False
        return {'status':200, 'body':body, 'content_type':_guess_mime(target),
                'headers':{'Cache-Control':'no-store', 'X-Content-Type-Options':'nosniff'}}, False
    async def fulfill(route):
        url = route.request.url or ''
        if pinned_content is not None:
            # Only the exact inspected bytes can be served. A concurrent file
            # replacement, unexpected request, or popup gets no local authority.
            if url == _VIRTUAL_ORIGIN + '/' + quote(pinned_entry, safe='/') and route.request.method in ('GET', 'HEAD'):
                await _await_browser_result(route.fulfill(
                    status=200, body=pinned_content, content_type='text/html; charset=utf-8',
                    headers={'Cache-Control':'no-store', 'X-Content-Type-Options':'nosniff'}))
            else:
                await _await_browser_result(route.abort())
            return
        if not url.lower().startswith(_VIRTUAL_ORIGIN + '/'):
            _capped(blocked_external, url[:_TEXT_ITEM_CHARS], _MAX_FAILED)
            try:
                await _await_browser_result(route.abort())
            except Exception as error:
                logger.debug('[Preview] external abort failed (%s): %s', url[:80], error)
            return
        response, absent = await blocking(read_response, url, route.request.method)
        if absent:
            _capped(missing, url[:_TEXT_ITEM_CHARS], _MAX_FAILED)
        await _await_browser_result(route.fulfill(**response))
    return fulfill


async def _do_page_preview(browser, payload):
    """Render one page and harvest screenshot + console + errors.

    Runs on the owner loop as an independent async task kind. The caller
    timeout cancels and joins context/helper cleanup before returning.
    """
    problem = _preview_policy_problem(payload, capture_local=False)
    if problem:
        return {'ok': False, 'error_code': _POLICY_ERROR, 'error': problem}
    mode = payload.get('mode')
    passive = payload.get('offline_static_content') is not None
    width = int(payload.get('width') or 1280)
    height = int(payload.get('height') or 800)
    full_page = bool(payload.get('full_page'))
    wait_ms = max(0, min(int(payload.get('wait_ms', 1500)), _MAX_WAIT_MS))
    timeout_ms = int(payload.get('timeout_ms', _NAV_TIMEOUT_MS))

    console_msgs, page_errors, failed_reqs = [], [], []
    blocked_external, missing = [], []
    context = None
    t0 = time.time()
    try:
        from tofu_search.fetch.playwright_pool import open_browser_context, close_browser_context
        context = await open_browser_context(browser,
            viewport={'width': width, 'height': height},
            ignore_https_errors=True,
            java_script_enabled=not passive,
            **({'service_workers': 'block'} if passive else {}),
        )
        page = await _await_browser_result(context.new_page())
        page.on('console', lambda m: _capped(
            console_msgs, {'type': m.type, 'text': m.text[:_TEXT_ITEM_CHARS]},
            _MAX_CONSOLE))
        page.on('pageerror', lambda e: _capped(
            page_errors, str(e)[:_TEXT_ITEM_CHARS], _MAX_ERRORS))

        if mode == 'file':
            await _await_browser_result(page.route('**/*', _virtual_host_fulfiller(
                payload['web_root'], blocked_external, missing,
                pinned_entry=payload.get('entry') if passive else None,
                pinned_content=payload.get('offline_static_content') if passive else None)))
            target = _VIRTUAL_ORIGIN + '/' + quote(payload['entry'], safe='/')
        else:
            target = payload['url']
            page.on('requestfailed', lambda r: _capped(
                failed_reqs,
                {'url': (r.url or '')[:_TEXT_ITEM_CHARS],
                 'error': ((r.failure or '') if isinstance(r.failure, str)
                           else str(r.failure))[:_TEXT_ITEM_CHARS]},
                _MAX_FAILED))

        nav_error = None
        try:
            await _await_browser_result(page.goto(target, timeout=timeout_ms, wait_until='domcontentloaded'))
        except Exception as e:
            # A dead dev server / missing file still yields a screenshot of
            # the error page — exactly what the agent needs to see.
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
        shot = await _await_browser_result(page.screenshot(type='jpeg', quality=80, full_page=full_page))
        result = {
            'ok': True,
            'screenshot': shot,
            'title': title,
            'url': page.url,
            'console': console_msgs,
            'page_errors': page_errors,
            'failed_requests': failed_reqs,
            'missing_files': missing,
            'blocked_external': blocked_external,
            'nav_error': nav_error,
            'viewport': [width, height],
            'elapsed_s': round(time.time() - t0, 2),
        }
        logger.info('[Preview] rendered %s in %.1fs — %d console, %d errors, '
                    '%d missing, %d blocked-external, shot=%d bytes',
                    target[:100], time.time() - t0, len(console_msgs),
                    len(page_errors), len(missing), len(blocked_external),
                    len(shot))
        return result
    except Exception as e:
        logger.warning('[Preview] render failed: %s', e, exc_info=True)
        return {'ok': False, 'error': str(e)}
    finally:
        if context:
            try:
                await close_browser_context(context)
            except Exception as e:
                logger.debug('[Preview] context close failed: %s', e)


# ══════════════════════════════════════════════════════════════════════
#  Caller side (any thread)
# ══════════════════════════════════════════════════════════════════════

_registered = False
_register_lock = threading.Lock()


def _preview_pool_policy_guard(payload):
    """Pool-side pre-start guard for the production preview custom kind.

    This is the same host policy check used before submission. It permits the
    already-pinned passive local document under a ban and refuses URL/active
    payloads. It is intentionally synchronous; the pool calls it before
    acquiring any browser resource.
    """
    return _preview_policy_problem(payload, capture_local=False) is None


def _register_once():
    """Register the task kind on the shared pool exactly once.

    Raises on tofu_search < 0.6.1 (no ``register_task_kind``) — the caller
    converts that into a model-visible error string, so an older library
    degrades the FEATURE instead of crashing the task.
    """
    global _registered
    if _registered:
        return
    with _register_lock:
        if _registered:
            return
        from lib.search.search_runtime import prepare_search_dependency_import
        prepare_search_dependency_import()
        from tofu_search import get_playwright_pool
        _pw_pool = get_playwright_pool()
        register = _pw_pool.register_async_task_kind
        try:
            supports_guard = 'policy_guard' in inspect.signature(register).parameters
        except (TypeError, ValueError):
            supports_guard = False
        if supports_guard:
            register(_TASK_KIND, _do_page_preview,
                     policy_guard=_preview_pool_policy_guard)
        else:
            # Older package: its pool has no pre-start custom-kind guard. The
            # host still checks before registration, after readiness, and in
            # the worker; keep the feature compatible rather than failing it.
            register(_TASK_KIND, _do_page_preview)
        _registered = True


def _compress_shot(jpeg_bytes, full_page):
    """Mirror the extension screenshot budget: >500KB → downscale + q70."""
    if len(jpeg_bytes) <= _SHOT_MAX_BYTES:
        return jpeg_bytes, False
    try:
        from PIL import Image
        img = Image.open(io.BytesIO(jpeg_bytes))
        max_height = 12000 if full_page else 3000
        width, height = img.size
        if height > max_height:
            scale = max_height / height
            img = img.resize((int(width * scale), max_height), Image.LANCZOS)
        out = io.BytesIO()
        img.convert('RGB').save(out, format='JPEG', quality=70)
        return out.getvalue(), True
    except Exception as e:
        logger.warning('[Preview] recompress failed, using original: %s', e)
        return jpeg_bytes, False


def _build_report(payload_desc, res):
    """Assemble the model-facing text report (rides ``_text_fallback``)."""
    lines = [f'Page preview — {payload_desc}']
    lines.append(f'Final URL: {res.get("url", "")}    Title: {res.get("title", "")}')
    vw = res.get('viewport') or [0, 0]
    lines.append(f'Viewport: {vw[0]}x{vw[1]}'
                 + (', full page' if res.get('full_page') else '')
                 + f' (rendered in {res.get("elapsed_s", "?")}s)')
    if res.get('nav_error'):
        lines.append(f'NAVIGATION WARNING: {res["nav_error"]}')
    console = res.get('console') or []
    lines.append(f'Console messages: {len(console)}')
    for m in console[:8]:
        lines.append(f'  [{m.get("type", "log")}] {m.get("text", "")}')
    if len(console) > 8:
        lines.append(f'  … {len(console) - 8} more')
    errors = res.get('page_errors') or []
    lines.append(f'Uncaught page errors: {len(errors)}')
    for e in errors[:8]:
        lines.append(f'  {e}')
    if len(errors) > 8:
        lines.append(f'  … {len(errors) - 8} more')
    failed = res.get('failed_requests') or []
    missing = res.get('missing_files') or []
    blocked = res.get('blocked_external') or []
    if failed:
        lines.append(f'Failed requests: {len(failed)}')
        for r in failed[:8]:
            lines.append(f'  {r.get("url", "")} — {r.get("error", "")}')
    if missing:
        lines.append(f'Files the page asked for but the project does not have: {len(missing)}')
        for u in missing[:8]:
            lines.append(f'  {u}')
    if blocked:
        lines.append(f'External requests blocked (offline preview): {len(blocked)}')
        for u in blocked[:5]:
            lines.append(f'  {u}')
    lines.append('The rendered page is displayed above — analyze the screenshot visually.')
    return '\n'.join(lines)


def _raise_if_preview_cancelled(cancellation):
    if cancellation is not None and cancellation.is_set():
        from lib.llm.llm_errors import AbortedError
        raise AbortedError('Browser preview cancelled by its owner')


def _wait_preview_call(call, timeout, cancellation):
    """Wait for one owned call; Stop cancels and joins before unwinding."""
    if cancellation is None:
        return call.result(timeout=timeout)

    wake = threading.Event()
    subscription = None
    join_started = False
    try:
        call.add_done_callback(lambda _done: wake.set())
        subscribe = getattr(cancellation, 'subscribe_event', None)
        if callable(subscribe):
            subscription = subscribe(wake)
            wake.wait(timeout)
        else:
            # The extension wait already owns the legacy plain-Event cadence;
            # do not add another interval or a detached observer thread.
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
        # The caller owns the existing deadline and its timeout projection.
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
    # The pool retains its ordinary timeout/error mapping. Stop is projected
    # by the preview caller after the joined probe returns to ensure_ready.
    from lib.llm.llm_errors import AbortedError
    try:
        return _wait_preview_call(call, timeout, cancellation)
    except AbortedError:
        return None


def render_page_preview(*, project_path=None, path=None, url=None,
                        width=1280, height=800, full_page=False, wait_ms=1500,
                        cancellation=None):
    """Render a page preview. Returns a ``__screenshot__`` dict or an
    ``Error: …`` string (the tool-handler contract).

    Args:
        project_path: Workspace root used to resolve ``path``.
        path: Project-relative HTML file (mode 'file').
        url: http(s) URL to render directly (mode 'url').
        width/height: Viewport size.
        full_page: Capture the entire scrollable page.
        wait_ms: Extra settle time after domcontentloaded.
    """
    _raise_if_preview_cancelled(cancellation)
    if bool(path) == bool(url):
        return 'Error: exactly one of "path" or "url" is required.'

    if path:
        if not project_path:
            return 'Error: "path" mode requires an attached project.'
        from lib.project_mod.scanner import _safe_path
        try:
            abs_path = _safe_path(project_path, path)
        except ValueError as e:
            logger.debug('[Preview] path rejected by _safe_path: %s', e)
            return f'Error: {e}'
        # _safe_path guards the lexical path; the realpath pass below guards
        # the symlink case (root itself, or a symlink inside it, resolving
        # elsewhere) so the virtual host can never serve outside the root.
        root = os.path.realpath(project_path)
        abs_path = os.path.realpath(abs_path)
        if abs_path != root and not abs_path.startswith(root + os.sep):
            return f'Error: {path} resolves outside the project root.'
        if not os.path.isfile(abs_path):
            return f'Error: file not found: {path}'
        if os.path.splitext(abs_path)[1].lower() not in ('.html', '.htm'):
            return f'Error: {path} is not an HTML file — preview renders .html/.htm pages.'
        entry = os.path.relpath(abs_path, root).replace(os.sep, '/')
        payload = {
            'mode': 'file',
            'web_root': root,
            'entry': entry,
        }
        desc = path
    else:
        scheme = urlsplit(url).scheme.lower()
        if scheme not in ('http', 'https'):
            return f'Error: only http(s) URLs can be previewed, got: {url[:120]}'
        payload = {'mode': 'url', 'url': url}
        desc = url

    payload.update({
        'width': max(320, min(int(width or 1280), 3840)),
        'height': max(240, min(int(height or 800), 2160)),
        'full_page': bool(full_page),
        'wait_ms': max(0, min(int(wait_ms or 0), _MAX_WAIT_MS)),
        'timeout_ms': _NAV_TIMEOUT_MS,
    })

    problem = _preview_policy_problem(payload, capture_local=True)
    _raise_if_preview_cancelled(cancellation)
    if problem:
        return _policy_refusal(problem)

    try:
        _register_once()
    except Exception as e:
        logger.warning('[Preview] pool registration failed: %s', e)
        return (f'Error: page preview requires tofu-search >= 0.12.0 '
                f'(PlaywrightPool.register_async_task_kind): {e}')

    _raise_if_preview_cancelled(cancellation)
    try:
        from tofu_search import get_playwright_pool
        _pw_pool = get_playwright_pool()
    except Exception as e:
        logger.warning('[Preview] Playwright pool import failed: %s', e)
        return f'Error: Playwright pool unavailable: {e}'

    _raise_if_preview_cancelled(cancellation)
    if cancellation is None:
        ready = _pw_pool.ensure_ready()
    else:
        ready = _pw_pool.ensure_ready(
            wait_call=lambda call, timeout: _wait_preview_readiness(call, timeout, cancellation))
    _raise_if_preview_cancelled(cancellation)
    if not ready:
        return ('Error: headless Chromium is not available on this server '
                '(binary missing or launch failed — see logs).')

    # Settings may have changed during Chromium startup. The worker checks
    # again before context creation, using the copied caller SearchConfig.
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
        logger.warning('[Preview] render timeout for %s', desc[:100])
        return f'Error: preview render timed out ({_CALL_TIMEOUT_S}s): {desc}'

    _raise_if_preview_cancelled(cancellation)
    if not isinstance(result, dict) or not result.get('ok'):
        if isinstance(result, dict) and result.get('error_code') == _POLICY_ERROR:
            return _policy_refusal(result.get('error') or 'Preview policy could not be verified.')
        if isinstance(result, dict) and result.get('error_code') == 'browser_preview_navigation_failed':
            from lib.tools.result_envelope import typed_tool_error
            return typed_tool_error(
                'browser_preview_navigation_failed', retryable=True,
                message=result.get('error') or 'Local preview navigation failed.',
                next_action='Check the local file and preview runtime; no screenshot was accepted.',
            ).to_envelope_text()
        msg = (result or {}).get('error', 'render failed') if isinstance(result, dict) else 'render failed'
        return f'Error: preview failed for {desc}: {msg}'

    shot, compressed = _compress_shot(result['screenshot'], bool(full_page))
    b64 = base64.b64encode(shot).decode('ascii')
    result['full_page'] = bool(full_page)
    _raise_if_preview_cancelled(cancellation)
    return {
        '__screenshot__': True,
        'dataUrl': f'data:image/jpeg;base64,{b64}',
        'format': 'jpeg',
        'originalSize': len(result['screenshot']),
        'compressedSize': len(shot),
        'compressionApplied': compressed,
        'fullPage': bool(full_page),
        'width': payload['width'],
        'height': payload['height'],
        '_text_fallback': _build_report(desc, result),
    }
