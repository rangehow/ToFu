"""tofu_search.fetch.http — HTTP request execution with SSL, Playwright,
authenticated, and browser-provider fallbacks.

Contains the low-level HTTP request logic, Playwright fallback, authenticated
(cookie-replay) fetch, optional host-browser fallback (via
:mod:`tofu_search.providers`), and the HttpError exception.
"""

import threading
import time
from dataclasses import dataclass
from urllib.parse import urlparse

import requests as _requests_mod

from tofu_search.config import get_config
from tofu_search.fetch.http_response import read_response_body
from tofu_search.fetch.request_budget import (
    RequestBudgetExceeded,
    request_budget,
    request_timeout,
)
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


@dataclass(frozen=True)
class BrowserFetchResult:
    """One browser fallback attempt, separate from its HTTP status.

    ``kind='ok'`` means a validated 2xx result. ``unknown`` carries usable
    host-extracted content whose document status was not reported (old
    extension or a legacy provider), so callers must not present it as a
    verified HTTP success. ``http_error`` carries the real status and, when
    authorized, response content as failure evidence only.
    """

    kind: str = 'unavailable'
    text: str | None = None
    http_status: int | None = None
    retry_after: str | None = None
    url: str = ''
    reason: str = ''


def normalize_browser_result(value) -> BrowserFetchResult:
    """Normalize a structured provider outcome or the historical text seam."""
    if isinstance(value, BrowserFetchResult):
        return value
    if value is None:
        return BrowserFetchResult()
    if isinstance(value, str):
        return BrowserFetchResult('unknown', value)
    kind = str(getattr(value, 'kind', 'unknown') or 'unknown')
    text = getattr(value, 'content', None)
    if text is None:
        text = getattr(value, 'text', None)
    status = getattr(value, 'http_status', None)
    retry_after = getattr(value, 'retry_after', None)
    return BrowserFetchResult(
        kind, text if isinstance(text, str) else None,
        status if type(status) is int else None,
        retry_after if isinstance(retry_after, str) else None,
        str(getattr(value, 'url', '') or ''),
        str(getattr(value, 'reason', '') or ''),
    )


# ── Browser fallback timeout ──
_BROWSER_TIMEOUT = 15

# ── Domains where browser fallback consistently fails (paywalls, login walls) ──
_BROWSER_SKIP_DOMAINS = frozenset({
    'medium.com',
    'stackademic.com',
    'towardsdatascience.com',
    'betterprogramming.pub',
    'levelup.gitconnected.com',
    'tandfonline.com',
    'preprints.org',
    'ouci.dntb.gov.ua',
    'ieeexplore.ieee.org',
    'dl.acm.org',
    'link.springer.com',
    'wiley.com',
    'onlinelibrary.wiley.com',
    'jstor.org',
    'nature.com',
    'science.org',
})

__all__ = [
    'HttpError',
    'do_request',
    'try_playwright_fallback',
    'try_authenticated_fetch',
    'try_browser_fetch',
    'try_browser_fetch_outcome',
    'BrowserFetchResult',
    'normalize_browser_result',
]


class HttpError(Exception):
    """HTTP error carrying a status code so callers can differentiate 404 vs 5xx."""
    def __init__(self, status_code, url, *, retry_after=None):
        self.status_code = status_code
        self.url = url
        self.retry_after = (retry_after if isinstance(retry_after, str)
                            and len(retry_after) <= 64 else None)
        super().__init__(f'HTTP {status_code} for {url[:120]}')


def do_request(url, timeout, verify=True, legacy_ssl=False, deadline_ts=None):
    """Execute a single GET request, return (resp, raw_bytes) or raise.

    Non-2xx responses raise HttpError so the caller can branch on status.

    Args:
        deadline_ts: Optional absolute ``time.time()`` deadline. Retries,
            socket-phase timeouts and body checks share the lesser of this
            deadline, ``timeout*3`` and an enclosing page allowance. Convert
            this external epoch input once; all later checks use elapsed time.
            No later attempt starts after expiry.
            An already-running socket read is still cooperative, not hard-cancelled.
    """
    seconds = timeout * 3
    if deadline_ts is not None:
        seconds = min(seconds, deadline_ts - time.time())
    try:
        with request_budget(seconds):
            return _perform_request(url, timeout, verify, legacy_ssl)
    except RequestBudgetExceeded as error:
        raise _requests_mod.exceptions.Timeout(str(error)) from None


def _perform_request(url, timeout, verify, legacy_ssl):
    """Existing response/proxy owner, inside the caller's request budget."""
    cfg = get_config()
    if legacy_ssl and _HAS_LEGACY_SSL:
        sess = _session_legacy_ssl
    elif verify:
        sess = _session
    else:
        sess = _session_no_ssl
    domain = urlparse(url).netloc[:40]
    logger.debug('[Fetch] GET %s  (timeout=%ds, ssl=%s)', url[:100], timeout, 'on' if verify else 'off')

    # Lazy import: search/__init__ → orchestrator → fetch is a parent-package
    # cycle at import time; inside the function it's a cached lookup.
    from tofu_search.search.proxy_mode import proxy_mode_manager

    # ── Adaptive proxy plan (shared machinery with the search engines) ──
    # No proxy configured → exactly ONE direct attempt, no ``proxies=`` kwarg
    # (byte-identical to the historical behaviour). Otherwise the proxy chain
    # → direct fallback, with per-HOST sticky learning. A connect-level
    # failure (dead proxy / no direct egress / DNS) tries the next path; an
    # answered HTTP status never does. Without this, the whole fetch layer
    # silently went direct even when a proxy was configured — on a host
    # without direct egress every page fetch failed (2026-08-21 incident).
    host_key, plan = proxy_mode_manager.fetch_attempt_plan(url, cfg)
    if cfg.requests_transport is not None:
        plan = [('managed', None)]

    def _open(proxies_kwarg, extra_headers=None):
        kw = {'timeout': request_timeout(timeout), 'stream': True,
              'allow_redirects': True, 'verify': verify}
        if extra_headers:
            kw['headers'] = extra_headers
        if proxies_kwarg is not None:
            kw['proxies'] = proxies_kwarg
        return sess.get(url, **kw)

    t0 = time.monotonic()
    resp = None
    winning_proxies = None
    last_conn_exc = None
    for mode, proxies_kwarg in plan:
        try:
            resp = _open(proxies_kwarg)
        except _requests_mod.exceptions.ConnectionError as e:
            # ProxyError/SSLError/ConnectTimeout subclass ConnectionError —
            # all connect-level, all worth trying the other path for.
            proxy_mode_manager.record_failure(host_key, mode)
            last_conn_exc = e
            logger.debug('[Fetch] connect-level failure via %s — %s: %.120s',
                         mode, url[:60], e)
            continue
        proxy_mode_manager.record_success(host_key, mode)
        winning_proxies = proxies_kwarg
        break
    if resp is None:
        raise last_conn_exc
    retried_decoding = False
    try:
        raw = read_response_body(resp, url, max_bytes=cfg.fetch_max_bytes, http_error=HttpError)
    except _requests_mod.exceptions.ContentDecodingError as error:
        logger.warning('ContentDecodingError during download, retrying without br — %s: %s',
                       domain, error)
        resp = _open(winning_proxies, extra_headers={'Accept-Encoding': 'gzip, deflate'})
        try:
            raw = read_response_body(resp, url, max_bytes=cfg.fetch_max_bytes, http_error=HttpError)
        except (HttpError, _requests_mod.exceptions.Timeout) as retry_error:
            raise retry_error from error
        retried_decoding = True
    elapsed_ms = int((time.monotonic() - t0) * 1000)
    ct = resp.headers.get('Content-Type', '').lower()
    logger.debug('[Fetch] resp 200 %sB in %dms%s ct=%s — %s',
                 f'{len(raw):,}', elapsed_ms, ' (no-br retry)' if retried_decoding else '',
                 ct[:40], domain)
    return resp, raw


def try_authenticated_fetch(url, source, max_chars, timeout):
    """Fetch a login-walled URL with a matched auth-source's cookies/proxy.

    ``source`` is a row dict (carries ``cookies`` + optional ``proxy``).
    Drives the Playwright pool's authenticated context. Returns text or None;
    guards against a returned bot/login-wall page and caches success.
    """
    from tofu_search.fetch.playwright_pool import _pw_pool
    cookies = source.get('cookies') or []
    proxy = source.get('proxy') or ''
    domain = source.get('domain', '?')
    logger.info('[Fetch] authenticated fetch domain=%s cookies=%d proxy=%s — %s',
                domain, len(cookies), bool(proxy), url[:100])
    text = _pw_pool.fetch_authenticated(
        url, cookies=cookies, proxy=proxy,
        timeout=max(timeout, 20), max_chars=max_chars)
    if text and len(text) > 50:
        if _is_bot_extracted_text(text):
            logger.info('[Fetch] authenticated fetch returned bot/login text (%d chars), '
                        'discarding — %s (cookies may be expired)', len(text), url[:80])
            return None
        if max_chars: _fetch_cache.put(url, text)
        if max_chars and len(text) > max_chars:
            return text[:max_chars] + '\n[…truncated]'
        return text
    logger.info('[Fetch] authenticated fetch empty — %s (cookies may be expired)', url[:80])
    return None


def try_playwright_fallback(url, max_chars, timeout):
    """Render a page with Playwright (SPA / bot-protection fallback)."""
    from tofu_search.fetch.playwright_pool import _pw_pool
    pw_text = _pw_pool.fetch(url, timeout=max(timeout, 15), max_chars=max_chars)
    if pw_text and len(pw_text) > 50:
        # ── Guard: Playwright may also return bot-protection content ──
        if _is_bot_extracted_text(pw_text):
            logger.debug('[Fetch] Playwright returned bot-protection text (%d chars), discarding — %s',
                         len(pw_text), url[:80])
            return None
        if max_chars: _fetch_cache.put(url, pw_text)
        if max_chars and len(pw_text) > max_chars:
            return pw_text[:max_chars] + '\n[…truncated]'
        return pw_text
    return None


# Browser fallback attempt counter (for periodic summary logging)
_browser_fallback_stats = {'attempts': 0, 'skipped': 0, 'success': 0, 'fail': 0, 'last_log': 0}
_browser_fallback_lock = threading.Lock()


def _log_browser_fallback_stats():
    """Log a periodic summary of browser fallback activity (every 60s)."""
    now = time.time()
    with _browser_fallback_lock:
        if now - _browser_fallback_stats['last_log'] < 60:
            return
        stats = dict(_browser_fallback_stats)
        _browser_fallback_stats['last_log'] = now
    if stats['attempts'] > 0:
        logger.info('[Fetch] Browser fallback stats (last 60s): '
                    'attempts=%d success=%d fail=%d skipped=%d',
                    stats['attempts'], stats['success'],
                    stats['fail'], stats['skipped'])


def _browser_result(value, max_chars, url=''):
    """Apply the existing provider fallback policy to one structured outcome."""
    result = normalize_browser_result(value)
    if result.kind in ('ok', 'unknown') and result.text:
        text = result.text
        if _is_bot_extracted_text(text):
            logger.debug('[Fetch] Browser fallback returned bot-protection text (%d chars), '
                         'discarding — %s', len(text), result.url[:80])
            return BrowserFetchResult('unavailable', reason='bot_protection')
        if max_chars and len(text) > max_chars:
            text = text[:max_chars] + '\n[…truncated]'
        if result.kind == 'ok' and max_chars:
            _fetch_cache.put(result.url or url, text)
        return BrowserFetchResult(
            result.kind, text, result.http_status, result.retry_after,
            result.url, result.reason)
    if result.kind == 'ok':
        return BrowserFetchResult('empty', reason='empty')
    if result.kind == 'file_handoff':
        # A transfer must reach its exact task callback; a text consumer never
        # owns that response.
        return BrowserFetchResult('unavailable', reason='file_handoff')
    return BrowserFetchResult(
        result.kind, result.text, result.http_status, result.retry_after,
        result.url, result.reason)


def try_browser_fetch_outcome(url, max_chars, reason='unknown'):
    """Fetch a page via the host browser provider (if one is registered).

    Useful for 401/403/429/timeout: the server lacks auth/network access but
    the user's browser may have a logged-in session. Returns a typed result;
    a legacy provider's plain text is deliberately ``unknown`` because it did
    not report a document status. No-op when no provider is registered.
    """
    provider = get_browser_provider()
    if provider is None:
        return BrowserFetchResult()
    try:
        # ── Skip known-paywall domains that never succeed via browser ──
        domain = urlparse(url).netloc.lower()
        bare_domain = domain[4:] if domain.startswith('www.') else domain
        if bare_domain in _BROWSER_SKIP_DOMAINS or any(
                bare_domain.endswith('.' + d) for d in _BROWSER_SKIP_DOMAINS):
            with _browser_fallback_lock:
                _browser_fallback_stats['skipped'] += 1
            logger.debug('[Fetch] Browser fallback skipped (paywall domain %s) — %s',
                         bare_domain, url[:80])
            return None

        if not provider.is_connected():
            with _browser_fallback_lock:
                _browser_fallback_stats['skipped'] += 1
            logger.debug('[Fetch] Browser fallback skipped (provider not connected) — %s', url[:80])
            return None

        with _browser_fallback_lock:
            _browser_fallback_stats['attempts'] += 1
            attempt_num = _browser_fallback_stats['attempts']
        logger.info('[Fetch] Browser fallback ATTEMPT #%d reason=%s — %s',
                    attempt_num, reason, url[:100])
        bf_t0 = time.time()
        outcome_method = getattr(provider, 'fetch_url_outcome', None)
        raw = (outcome_method(
            url, max_chars=max_chars, timeout=_BROWSER_TIMEOUT)
            if callable(outcome_method) else None)
        structured = raw is not None
        if raw is None:
            raw = provider.fetch_url(
                url, max_chars=max_chars, timeout=_BROWSER_TIMEOUT)
        bf_elapsed = time.time() - bf_t0
        result = _browser_result(raw, max_chars, url)
        if result.kind in ('ok', 'unknown'):
            # A legacy text-only provider still counts as a delivered attempt;
            # its status remains unknown to the fetch pipeline.
            count_as_success = result.kind == 'ok' or not structured
            with _browser_fallback_lock:
                _browser_fallback_stats[
                    'success' if count_as_success else 'fail'] += 1
            logger.info('[Fetch] Browser fallback %s in %.1fs — %s (%d chars)',
                        result.kind, bf_elapsed, url[:80], len(result.text or ''))
            return result
        with _browser_fallback_lock:
            _browser_fallback_stats['fail'] += 1
        logger.info('[Fetch] Browser fallback %s in %.1fs — %s',
                    result.kind, bf_elapsed, url[:80])
        _log_browser_fallback_stats()
        return result
    except Exception as e:
        with _browser_fallback_lock:
            _browser_fallback_stats['fail'] += 1
        logger.error('[Fetch] Browser fallback error — %s: %s', url[:80], e, exc_info=True)
        _log_browser_fallback_stats()
        return BrowserFetchResult(reason=type(e).__name__)


# Backward-compatible aliases (originally _-prefixed private names)
_HttpError = HttpError
_do_request = do_request
_try_playwright_fallback = try_playwright_fallback
_try_authenticated_fetch = try_authenticated_fetch


def try_browser_fetch(url, max_chars, reason='unknown'):
    """Compatibility text wrapper for callers of the historical seam.

    ``try_browser_fetch_outcome`` preserves the status for the fetch pipeline;
    this wrapper keeps the long-standing ``str | None`` return for direct
    callers. Unlike an HTTP success, its result cannot assert a status.
    """
    result = try_browser_fetch_outcome(url, max_chars, reason=reason)
    return result.text if result.kind in ('ok', 'unknown') else None


_try_browser_fetch = try_browser_fetch
