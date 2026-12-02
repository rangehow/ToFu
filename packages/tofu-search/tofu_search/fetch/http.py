"""tofu_search.fetch.http — HTTP request execution and browser/Playwright fallbacks."""

import threading
import time
from dataclasses import dataclass
from urllib.parse import urlparse

import requests as _requests_mod

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.config import get_config
from tofu_search.fetch.http_response import read_response_body
from tofu_search.fetch.request_budget import RequestBudgetExceeded, request_budget, request_timeout
from tofu_search.fetch.utils import (
    _HAS_LEGACY_SSL,
    _fetch_cache,
    _is_bot_extracted_text,
    _session,
    _session_legacy_ssl,
    _session_no_ssl,
)
from tofu_search.log import get_logger
from tofu_search.providers import get_browser_provider

logger = get_logger(__name__)
_BROWSER_TIMEOUT = 15

__all__ = [
    'HttpError', 'do_request', 'try_playwright_fallback', 'try_authenticated_fetch',
    'try_browser_fetch', 'try_browser_fetch_outcome', 'BrowserFetchResult',
    'normalize_browser_result',
]


@dataclass(frozen=True)
class BrowserFetchResult:
    kind: str = 'unavailable'
    text: str | None = None
    http_status: int | None = None
    retry_after: str | None = None
    url: str = ''
    reason: str = ''


def normalize_browser_result(value) -> BrowserFetchResult:
    if isinstance(value, BrowserFetchResult):
        return value
    if value is None:
        return BrowserFetchResult()
    if isinstance(value, str):
        return BrowserFetchResult('unknown', value)
    text = getattr(value, 'content', None)
    if text is None:
        text = getattr(value, 'text', None)
    status = getattr(value, 'http_status', None)
    retry_after = getattr(value, 'retry_after', None)
    return BrowserFetchResult(
        str(getattr(value, 'kind', 'unknown') or 'unknown'),
        text if isinstance(text, str) else None,
        status if type(status) is int else None,
        retry_after if isinstance(retry_after, str) else None,
        str(getattr(value, 'url', '') or ''),
        str(getattr(value, 'reason', '') or ''),
    )


class HttpError(Exception):
    def __init__(self, status_code, url, *, retry_after=None):
        self.status_code = status_code
        self.url = url
        self.retry_after = retry_after if isinstance(retry_after, str) and len(retry_after) <= 64 else None
        super().__init__(f'HTTP {status_code} for {url[:120]}')


def do_request(url, timeout, verify=True, legacy_ssl=False, deadline_ts=None):
    seconds = min(timeout * 3, deadline_ts - time.time()) if deadline_ts is not None else timeout * 3
    try:
        with request_budget(seconds):
            return _perform_request(url, timeout, verify, legacy_ssl)
    except RequestBudgetExceeded as error:
        raise _requests_mod.exceptions.Timeout(str(error)) from None


def _perform_request(url, timeout, verify, legacy_ssl):
    cfg = get_config()
    sess = _session_legacy_ssl if (legacy_ssl and _HAS_LEGACY_SSL) else (_session if verify else _session_no_ssl)
    domain = urlparse(url).netloc[:40]
    from tofu_search.search.proxy_mode import proxy_mode_manager
    host_key, plan = proxy_mode_manager.fetch_attempt_plan(url, cfg)
    if cfg.requests_transport is not None:
        plan = [('managed', None)]

    def _open(proxies_kwarg, extra_headers=None):
        kw = {'timeout': request_timeout(timeout), 'stream': True, 'allow_redirects': True, 'verify': verify}
        if extra_headers:
            kw['headers'] = extra_headers
        if proxies_kwarg is not None:
            kw['proxies'] = proxies_kwarg
        return sess.get(url, **kw)

    t0, resp, winning_proxies, last_conn_exc = time.monotonic(), None, None, None
    for mode, proxies_kwarg in plan:
        try:
            resp = _open(proxies_kwarg)
        except _requests_mod.exceptions.ConnectionError as e:
            proxy_mode_manager.record_failure(host_key, mode)
            last_conn_exc = e
            continue
        proxy_mode_manager.record_success(host_key, mode)
        winning_proxies = proxies_kwarg
        break
    if resp is None:
        raise last_conn_exc
    try:
        raw = read_response_body(resp, url, max_bytes=cfg.fetch_max_bytes, http_error=HttpError)
    except _requests_mod.exceptions.ContentDecodingError as error:
        logger.warning('ContentDecodingError, retrying without br — %s: %s', domain, error)
        resp = _open(winning_proxies, extra_headers={'Accept-Encoding': 'gzip, deflate'})
        try:
            raw = read_response_body(resp, url, max_bytes=cfg.fetch_max_bytes, http_error=HttpError)
        except (HttpError, _requests_mod.exceptions.Timeout) as retry_error:
            raise retry_error from error
    logger.debug('[Fetch] resp 200 %sB in %dms — %s', f'{len(raw):,}', int((time.monotonic() - t0) * 1000), domain)
    return resp, raw


def _accept_rendered(text, max_chars, label, url):
    if not text:
        return None
    out = _rb.call('fetch_ops', {'action': 'accept_rendered_text', 'text': text, 'max_chars': int(max_chars or 0)})
    if out['status'] == 'ok':
        return out['text']
    if out['status'] == 'bot':
        logger.debug('[Fetch] %s returned bot text (%d chars), discarding — %s', label, len(text), url[:80])
    return None


def try_authenticated_fetch(url, source, max_chars, timeout):
    from tofu_search.fetch.playwright_pool import _pw_pool
    cookies, proxy = source.get('cookies') or [], source.get('proxy') or ''
    logger.info('[Fetch] authenticated fetch domain=%s cookies=%d — %s', source.get('domain', '?'), len(cookies), url[:100])
    text = _pw_pool.fetch_authenticated(url, cookies=cookies, proxy=proxy, timeout=max(timeout, 20), max_chars=max_chars)
    return _accept_rendered(text, max_chars, 'authenticated fetch', url)


def try_playwright_fallback(url, max_chars, timeout):
    from tofu_search.fetch.playwright_pool import _pw_pool
    pw_text = _pw_pool.fetch(url, timeout=max(timeout, 15), max_chars=max_chars)
    return _accept_rendered(pw_text, max_chars, 'Playwright', url)


_browser_fallback_stats = {'attempts': 0, 'skipped': 0, 'success': 0, 'fail': 0, 'last_log': 0}
_browser_fallback_lock = threading.Lock()


def _log_browser_fallback_stats():
    now = time.time()
    with _browser_fallback_lock:
        if now - _browser_fallback_stats['last_log'] < 60:
            return
        stats = dict(_browser_fallback_stats)
        _browser_fallback_stats['last_log'] = now
    if stats['attempts'] > 0:
        logger.info('[Fetch] Browser fallback stats: attempts=%d success=%d fail=%d skipped=%d',
                    stats['attempts'], stats['success'], stats['fail'], stats['skipped'])


def _browser_result(value, max_chars, url=''):
    res = normalize_browser_result(value)
    out = _rb.call('fetch_ops', {
        'action': 'normalize_browser_result',
        'kind': res.kind, 'text': res.text, 'http_status': res.http_status,
        'retry_after': res.retry_after, 'url': res.url, 'reason': res.reason,
        'max_chars': int(max_chars or 0),
    })
    return BrowserFetchResult(
        out['kind'], out['text'], out['http_status'], out['retry_after'], out['url'], out['reason'])


def try_browser_fetch_outcome(url, max_chars, reason='unknown'):
    provider = get_browser_provider()
    if provider is None:
        return BrowserFetchResult()
    try:
        if _rb.call('readers', {'action': 'is_browser_skip_domain', 'url': url or ''}) or not provider.is_connected():
            with _browser_fallback_lock:
                _browser_fallback_stats['skipped'] += 1
            return None
        with _browser_fallback_lock:
            _browser_fallback_stats['attempts'] += 1
            attempt_num = _browser_fallback_stats['attempts']
        logger.info('[Fetch] Browser fallback ATTEMPT #%d reason=%s — %s', attempt_num, reason, url[:100])
        outcome_method = getattr(provider, 'fetch_url_outcome', None)
        raw = outcome_method(url, max_chars=max_chars, timeout=_BROWSER_TIMEOUT) if callable(outcome_method) else None
        structured = raw is not None
        if raw is None:
            raw = provider.fetch_url(url, max_chars=max_chars, timeout=_BROWSER_TIMEOUT)
        result = _browser_result(raw, max_chars, url)
        ok_like = result.kind in ('ok', 'unknown')
        count_ok = ok_like and (result.kind == 'ok' or not structured)
        with _browser_fallback_lock:
            _browser_fallback_stats['success' if count_ok else 'fail'] += 1
        if not ok_like:
            _log_browser_fallback_stats()
        return result
    except Exception as e:
        with _browser_fallback_lock:
            _browser_fallback_stats['fail'] += 1
        logger.error('[Fetch] Browser fallback error — %s: %s', url[:80], e, exc_info=True)
        _log_browser_fallback_stats()
        return BrowserFetchResult(reason=type(e).__name__)


def try_browser_fetch(url, max_chars, reason='unknown'):
    result = try_browser_fetch_outcome(url, max_chars, reason=reason)
    return result.text if result is not None and result.kind in ('ok', 'unknown') else None


_HttpError = HttpError
_do_request = do_request
_try_playwright_fallback = try_playwright_fallback
_try_authenticated_fetch = try_authenticated_fetch
_try_browser_fetch = try_browser_fetch
