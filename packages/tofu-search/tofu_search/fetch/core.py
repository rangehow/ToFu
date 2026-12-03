"""tofu_search.fetch.core — Fetch pipeline orchestrator delegating decisions to Rust."""

import time
from concurrent.futures import as_completed
from functools import partial
from urllib.parse import urlparse

import requests

from tofu_search._rust_bridge import bridge as _rb
from tofu_search._worker_executor import DemandThreadPoolExecutor as ThreadPoolExecutor
from tofu_search.config import get_config
from tofu_search.fetch.cache import capture_fetch_cache, current_blocked_url
from tofu_search.fetch.declared_alternates import (
    declared_text_alternate,
    is_text_alternate_type,
)
from tofu_search.fetch.html_extract import extract_html_publish_date
from tofu_search.fetch.html_extract import extract_html_text as _extract_html_text
from tofu_search.fetch.html_rendering import empty_application_main
from tofu_search.fetch.http import BrowserFetchResult, normalize_browser_result
from tofu_search.fetch.http import HttpError as _HttpError
from tofu_search.fetch.http import do_request as _do_request
from tofu_search.fetch.http import try_authenticated_fetch as _try_authenticated_fetch
from tofu_search.fetch.http import try_browser_fetch_outcome as _try_browser_fetch
from tofu_search.fetch.http import try_playwright_fallback as _try_playwright_fallback
from tofu_search.fetch.pdf_extract import PDFExtractionError
from tofu_search.fetch.pdf_extract import extract_pdf_text as _extract_pdf_text
from tofu_search.fetch.readers import get_reader as _get_reader
from tofu_search.fetch.request_budget import page_budget, page_budget_expired
from tofu_search.fetch.utils import (
    _CACHE_EXTRACT_LIMIT,
    _HAS_LEGACY_SSL,
    FetchDomainBlocked,
    _URL_RE,
    SKIP_DOMAIN_DETAIL,
    _circuit,
    _decode_bytes,
    _fetch_cache,
    _host_is_safe,
    _html_head_cache,
    _is_bot_extracted_text,
    _is_bot_protection,
    _is_known_spa,
    _is_text_asset_ct,
    _looks_like_login_wall,
    _looks_like_spa_shell,
    _normalize_code_hosting_url,
    _session,
    _should_fetch,
    verified_host_scope,
)
from tofu_search.log import get_logger
from tofu_search.providers import (
    get_auth_source_provider,
    submit_with_provider_context,
    with_bound_optional_providers,
)

logger = get_logger(__name__)

__all__ = [
    'fetch_page_content',
    'fetch_url_bytes',
    'get_publish_date_from_url',
    'fetch_contents_for_results',
    'fetch_urls',
    'extract_urls_from_text',
    'get_fetch_cache_stats',
]

_DIAG_KEYS = (
    'reason', 'detail', 'truncated', 'http_status', 'retry_after', 'strategy',
    'alternate_url', 'browser_status_unknown', 'browser_http_status',
    'browser_retry_after', 'browser_body', 'browser_url',
)


def _truncate(text, limit, diag=None):
    out = _rb.call('fetch_ops', {
        'action': 'truncate_text',
        'text': text,
        'max_chars': int(limit or 0),
    })
    if out['truncated'] and diag is not None:
        diag['truncated'] = True
    return out['text']


def _classify_browser(result, fallback_url, diag):
    res = normalize_browser_result(result)
    out = _rb.call('fetch_ops', {
        'action': 'classify_browser_outcome',
        'kind': res.kind,
        'text': res.text,
        'http_status': res.http_status,
        'retry_after': res.retry_after,
        'url': res.url,
        'reason': res.reason,
        'fallback_url': fallback_url,
    })
    if diag is not None and out.get('diag'):
        diag.update(out['diag'])
    if out.get('status_unknown'):
        logger.info('[Fetch] Browser content has unknown HTTP status — %s', fallback_url[:80])
    return out.get('text'), bool(out.get('failed'))


def _read_declared_alternate(alternate_url, timeout, transport):
    if not _should_fetch(alternate_url):
        return None
    try:
        resp, raw = _do_request(alternate_url, timeout, **transport)
    except Exception as e:
        logger.debug('[Fetch] Declared alternate unavailable (%s) — %s', type(e).__name__, alternate_url[:80])
        return None
    if not is_text_alternate_type(resp.headers.get('Content-Type')):
        return None
    text = _decode_bytes(raw, resp.encoding).strip()
    if len(text) <= 50 or _is_bot_extracted_text(text):
        return None
    if current_blocked_url(getattr(resp, 'url', None) or alternate_url):
        return None
    return text, resp, len(raw)


def _prepare_fetch_source(url, cfg):
    banned = current_blocked_url(url, cfg)
    if banned:
        return url, banned
    rewritten = _normalize_code_hosting_url(url)
    return rewritten, current_blocked_url(rewritten, cfg)


def _cached_public_preview(requested_url, url, pdf_cache_key, max_chars, diag):
    cached = _fetch_cache.get(pdf_cache_key, request_url=requested_url, diagnostics=diag)
    if cached is not None:
        return cached
    cached = _fetch_cache.get(url, request_url=requested_url, diagnostics=diag)
    return _truncate(cached, max_chars, diag) if cached is not None else None


def _cache_public_result(key, text, *, capture, max_chars, proof, diagnostics):
    if max_chars:
        _fetch_cache.put(key, text, provenance=capture.bind_result(proof, text), diagnostics=diagnostics)


def _try_declared_alternate(html, *, url, response, timeout, transport, capture,
                            document_proof, max_chars, extraction_limit, diag,
                            page_budget_exhausted):
    if not html:
        return None
    document_url = getattr(response, 'url', None) or url
    alternate_url = declared_text_alternate(document_url, response.headers, html)
    if not alternate_url or page_budget_exhausted():
        return None
    alternate = _read_declared_alternate(alternate_url, timeout, transport)
    if not alternate:
        return None
    text, alternate_response, alternate_bytes = alternate
    alternate_proof = capture.certify(alternate_response, start_url=alternate_url, observed_bytes=alternate_bytes)
    combined_proof = capture.combine(document_proof, alternate_proof)
    logger.info('[Fetch] Declared alternate OK — %s (%d chars)', url[:80], len(text))
    if diag is not None:
        diag.pop('truncated', None)
        diag['strategy'] = 'declared_alternate'
        diag['alternate_url'] = alternate_url
    text = _truncate(text, extraction_limit, diag)
    alternate_diag = dict(diag or {}, strategy='declared_alternate', alternate_url=alternate_url)
    if max_chars and combined_proof is not None:
        _fetch_cache.put(url, text, provenance=capture.bind_result(combined_proof, text), diagnostics=alternate_diag)
    return _truncate(text, max_chars, diag) if max_chars else text


def fetch_page_content(url, max_chars=None, pdf_max_chars=None, timeout=None,
                       deadline_secs=None, diag=None, *, query=None):
    """Read a source, optionally selecting exact passages for a question."""
    if query is not None and not isinstance(query, str):
        raise TypeError('query must be a string or None')
    if not query or not query.strip() or max_chars == 0:
        return _fetch_page_content(url, max_chars, pdf_max_chars, timeout, deadline_secs, diag)
    limit = get_config().fetch_max_chars_search if max_chars is None else max_chars
    if limit < 0:
        raise ValueError('max_chars must be nonnegative for a focused read')
    source = _fetch_page_content(url, 0, pdf_max_chars, timeout, deadline_secs, diag)
    if not source or limit == 0:
        return source
    from tofu_search.passages import select_relevant_passages
    excerpt = select_relevant_passages(source, query, limit)
    if diag is not None and len(excerpt) < len(source):
        diag['truncated'] = True
    return excerpt


@with_bound_optional_providers
def _fetch_page_content(url, max_chars=None, pdf_max_chars=None, timeout=None,
                        deadline_secs=None, diag=None):
    cfg = get_config()
    if deadline_secs is None:
        deadline_secs = getattr(cfg, 'fetch_url_deadline_secs', 0) or 0
    try:
        with page_budget(deadline_secs), verified_host_scope(), capture_fetch_cache(
                url, _normalize_code_hosting_url(url)) as capture:
            return _fetch_page_with_budget(url, max_chars, pdf_max_chars, timeout, diag, cfg, capture)
    except Exception as exc:
        if getattr(exc, 'reason', None) == 'browser_policy_unenforceable':
            if diag is not None:
                diag['reason'] = 'browser_policy_unenforceable'
                diag['detail'] = str(exc)
            return None
        raise


def _fetch_page_with_budget(url, max_chars, pdf_max_chars, timeout, diag, cfg, capture):
    if diag is not None:
        for key in _DIAG_KEYS:
            diag.pop(key, None)

    def _diag(reason, detail):
        if diag is not None:
            diag['reason'] = reason
            diag['detail'] = detail
        return None

    def _budget_blown():
        if not page_budget_expired():
            return False
        _diag('deadline', 'The per-URL time budget was exhausted before the next fetch path.')
        return True

    def _browser_call(target_url, limit, reason='unknown'):
        if _budget_blown():
            logger.info('[Fetch] skip browser fallback (per-URL deadline) — %s', target_url[:80])
            return BrowserFetchResult(reason='deadline')
        return _try_browser_fetch(target_url, limit, reason=reason)

    def _playwright_call(target_url, limit, tout):
        if _budget_blown():
            logger.info('[Fetch] skip Playwright fallback (per-URL deadline) — %s', target_url[:80])
            return None
        return _try_playwright_fallback(target_url, limit, tout)

    def _try_browser_recovery(reason, target_url=None):
        u = target_url or url
        raw_res = _browser_call(u, max_chars, reason=reason)
        text, failed = _classify_browser(raw_res, u, diag)
        return text, failed

    max_chars = cfg.fetch_max_chars_search if max_chars is None else max_chars
    pdf_max_chars = cfg.fetch_max_chars_pdf if pdf_max_chars is None else pdf_max_chars
    timeout = cfg.fetch_timeout if timeout is None else timeout
    extraction_limit = (max(cfg.fetch_max_bytes * 2, _CACHE_EXTRACT_LIMIT)
                        if max_chars == 0 else _CACHE_EXTRACT_LIMIT)

    requested_url = url
    url, banned = _prepare_fetch_source(url, cfg)
    if banned:
        return _diag('skip_domain', SKIP_DOMAIN_DETAIL % banned)
    pdf_lim = min(pdf_max_chars, extraction_limit) if pdf_max_chars > 0 else extraction_limit
    pdf_cache_key = (url, 'pdf', pdf_lim)
    if _budget_blown():
        return None
    domain = urlparse(url).netloc.lower()

    # Reader tier
    _reader = _get_reader(url)
    if _reader is not None:
        reader_text = _reader.read(url, max_chars=max_chars, timeout=timeout)
        if reader_text:
            return _truncate(reader_text, extraction_limit, diag) if not max_chars else reader_text
        logger.debug('[Fetch] reader %s matched but yielded nothing, falling through — %s',
                     getattr(_reader, 'name', '?'), url[:80])

    # Authenticated source tier
    if _budget_blown():
        return None
    _auth_src, _auth_lookup_failed = None, False
    _auth_provider = get_auth_source_provider()
    if _auth_provider is not None:
        try:
            _auth_src = _auth_provider.match_source(url)
        except Exception as e:
            logger.debug('[Fetch] auth-source lookup failed for %s: %s', url[:80], e)
            _auth_lookup_failed = True
    if _auth_src:
        plan = _rb.call('fetch_ops', {
            'action': 'plan_auth_strategy',
            'access_strategy': str(_auth_src.get('access_strategy') or ''),
        })
        if plan['skip']:
            _auth_src = None
        else:
            _auth_wall, _browser_res = False, None

            def _browser_step():
                nonlocal _browser_res
                raw_res = normalize_browser_result(_browser_call(url, max_chars, reason=plan['browser_reason']))
                text, _failed = _classify_browser(raw_res, url, None)
                if text:
                    _classify_browser(raw_res, url, diag)
                    logger.info('[Fetch] Browser OK for auth-source domain=%s — %s (%d chars)',
                                _auth_src.get('domain'), url[:80], len(text))
                    return text
                _browser_res = raw_res
                return None

            def _replay_step():
                nonlocal _auth_wall
                if _budget_blown() or not (_auth_src.get('cookies') or []):
                    return None
                text = _try_authenticated_fetch(url, _auth_src, max_chars, timeout)
                if text and _looks_like_login_wall(text):
                    logger.info('[Fetch] auth-source replay returned a LOGIN WALL (%d chars) — %s',
                                len(text), url[:80])
                    _auth_wall = True
                    return None
                return text

            steps = {'browser': _browser_step, 'replay': _replay_step}
            text = None
            for step in plan['order']:
                text = steps[step]()
                if text:
                    return text
            if _browser_res is not None:
                _, failed = _classify_browser(_browser_res, url, diag)
                if failed:
                    return None
            logger.info('[Fetch] auth-source fetch yielded nothing, falling back to anonymous — %s', url[:80])
            if _auth_wall:
                return _diag(plan['auth_wall_diag']['reason'], plan['auth_wall_diag']['detail'])

    if _budget_blown():
        return None

    # Public preview cache
    if max_chars and _reader is None and not _auth_src and not _auth_lookup_failed:
        cached = _cached_public_preview(requested_url, url, pdf_cache_key, max_chars, diag)
        if cached is not None:
            return cached

    # Anonymous gate
    _gate = {}
    try:
        _allowed = _should_fetch(url, diag=_gate)
    except TypeError:
        _allowed = _should_fetch(url)
    if not _allowed:
        if _gate.get('reason') == 'ssrf_blocked':
            text, failed = _try_browser_recovery('server_ssrf_browser_bypass')
            if text:
                return text
            if failed:
                return None
        return _diag(_gate.get('reason', 'refused'),
                     _gate.get('detail', 'URL refused before any request was made.'))

    # Known SPA domains
    if _is_known_spa(url):
        pw_text = _playwright_call(url, max_chars, timeout)
        if pw_text:
            return pw_text
        text, _ = _try_browser_recovery('known_spa')
        return text

    # HTTP request + SSL/error recovery
    transport = {'verify': True}

    def _ssl_retry(retry_transport, tag):
        try:
            return _do_request(url, timeout, **retry_transport)
        except _HttpError as e2:
            if e2.status_code not in (401, 403, 404, 406, 410, 413):
                _circuit.record_failure(url)
            logger.warning('%s HTTP %d — %s', tag, e2.status_code, url[:120])
            return None
        except FetchDomainBlocked as e2:
            _diag('skip_domain', str(e2))
            return None
        except Exception as e2:
            _circuit.record_failure(url)
            logger.error('%s also failed — %s: %s', tag, url[:80], e2, exc_info=True)
            return None

    try:
        resp, raw = _do_request(url, timeout, **transport)
    except FetchDomainBlocked as e:
        return _diag('skip_domain', str(e))
    except _HttpError as e:
        info = _rb.call('fetch_ops', {
            'action': 'classify_http_error',
            'status_code': int(e.status_code),
            'retry_after': e.retry_after,
        })
        if info['record_circuit']:
            _circuit.record_failure(url)
            logger.warning('HTTP %d — %s', e.status_code, url[:120])
        else:
            logger.debug('HTTP %d (%s) — %s', e.status_code, info['label'], url[:120])
        if info['try_browser']:
            text, failed = _try_browser_recovery(info['browser_reason'])
            if text:
                return text
            if failed:
                return None
        if diag is not None:
            diag.update(info['diag'])
        return None
    except requests.exceptions.SSLError as e:
        if 'UNSAFE_LEGACY_RENEGOTIATION' in str(e) and _HAS_LEGACY_SSL:
            logger.warning('SSL legacy renegotiation error, retrying with legacy adapter — %s', domain, exc_info=True)
            transport = {'legacy_ssl': True}
            retried = _ssl_retry(transport, 'SSL-legacy-fallback')
        elif not cfg.allow_insecure_ssl_fallback:
            logger.warning('SSL verification failed and insecure fallback is disabled — %s: %s', domain, e)
            return None
        else:
            logger.warning('SSL failed, retrying WITHOUT certificate verification — %s: %s', domain, e, exc_info=True)
            transport = {'verify': False}
            retried = _ssl_retry(transport, 'SSL-fallback')
        if retried is None:
            return None
        resp, raw = retried
    except Exception as e:
        kind = ('timeout' if isinstance(e, (requests.exceptions.Timeout, requests.exceptions.ReadTimeout))
                else 'connection' if isinstance(e, requests.exceptions.ConnectionError)
                else 'content_decoding' if isinstance(e, requests.exceptions.ContentDecodingError)
                else 'other')
        info = _rb.call('fetch_ops', {
            'action': 'classify_transport_error',
            'kind': kind,
            'exc_name': type(e).__name__,
            'exc_msg': str(e),
            'timeout': int(timeout),
        })
        if info['record_circuit']:
            _circuit.record_failure(url)
        logger.warning('%s — %s: %s', type(e).__name__, url[:80], e, exc_info=(kind != 'content_decoding'))
        text, failed = _try_browser_recovery(info['browser_reason'])
        if text:
            return text
        if failed:
            return None
        if info.get('diag') and diag is not None:
            diag.update(info['diag'])
        return None

    banned_final = current_blocked_url(getattr(resp, 'url', None) or url, cfg)
    if banned_final:
        return _diag('skip_domain', SKIP_DOMAIN_DETAIL % banned_final)

    _circuit.record_success(url)
    document_proof = capture.certify(resp, observed_bytes=len(raw))
    _cache_page = partial(_cache_public_result, capture=capture, max_chars=max_chars,
                          proof=document_proof, diagnostics=diag)
    _declared_alt = partial(
        _try_declared_alternate, url=url, response=resp, timeout=timeout,
        transport=transport, capture=capture, document_proof=document_proof,
        max_chars=max_chars, extraction_limit=extraction_limit, diag=diag,
        page_budget_exhausted=_budget_blown)

    def _escalate_wall(html_src, browser_reason):
        alt = _declared_alt(html_src)
        if alt:
            return alt, False
        pw = _playwright_call(url, max_chars, timeout)
        if pw:
            return pw, False
        return _try_browser_recovery(browser_reason)

    result, is_pdf, html_for_spa, html_scope = None, False, None, {}
    try:
        ct = resp.headers.get('Content-Type', '')
        kind = _rb.call('fetch_ops', {
            'action': 'classify_content_kind',
            'content_type': ct,
            'url': url,
            'is_pdf_magic': raw[:5] == b'%PDF-',
        })
        if kind == 'pdf':
            is_pdf = True
            result = _extract_pdf_text(raw, pdf_lim, url)
        elif kind == 'text_plain':
            text = _decode_bytes(raw, resp.encoding).strip()
            result = _truncate(text, extraction_limit) if len(text) > 30 else None
        elif kind == 'text_asset':
            text = _decode_bytes(raw, resp.encoding).strip()
            if not text:
                return None
            text = _truncate(text, extraction_limit, diag)
            _cache_page(url, text)
            return _truncate(text, max_chars, diag) if max_chars else text
        else:
            html = _decode_bytes(raw, resp.encoding)
            if _is_bot_protection(html):
                text, _ = _escalate_wall(html, 'login_wall')
                return text
            html_for_spa = html
            head = html[:20480]
            _html_head_cache.put(
                url, head,
                provenance=capture.bind_result(capture.certify(resp, kind='head', observed_bytes=len(raw)), head))
            result = _extract_html_text(html, extraction_limit, url=url, scope=html_scope)
    except PDFExtractionError as e:
        logger.info('[Fetch] PDF extraction unavailable — %s: %s', url[:80], e)
        return _diag('pdf_extraction_error', str(e))
    except Exception as e:
        logger.error('Parse error — %s: %s', url[:80], e, exc_info=True)
        return None

    if result and diag is not None and _rb.call('fetch_ops', {'action': 'has_truncation_marker', 'text': result}):
        diag['truncated'] = True

    if result and _is_bot_extracted_text(result):
        text, failed = _escalate_wall(html_for_spa, 'login_wall')
        if text:
            return text
        if failed:
            return None
        return _diag('bot_wall',
                     'Blocked by bot protection / a login wall; JS rendering and the '
                     'browser fallback also failed to get past it.')

    selected_fragment = bool(html_scope.get('fragment'))
    if not is_pdf and html_for_spa and _looks_like_spa_shell(
            html_for_spa, html_scope.get('document_text', result), signals=html_scope.get('rendering')):
        text, failed = _escalate_wall(html_for_spa, 'spa_shell')
        if text:
            return text
        if failed:
            return None
        if result and len(result) > 50 and not empty_application_main(html_scope.get('rendering')):
            _cache_page(url, result)
            return _truncate(result, max_chars, diag) if max_chars else result
        return _diag('spa_shell',
                     'Page is a JavaScript shell: the server returned HTTP 200 with no '
                     'readable text, and JS rendering plus the browser fallback both '
                     'yielded nothing (often a login-walled single-page app).')

    if result and (len(result) > 50 or selected_fragment or is_pdf):
        _cache_page(pdf_cache_key if is_pdf else url, result)
        return _truncate(result, max_chars, diag) if (max_chars and not is_pdf) else result

    alt = _declared_alt(html_for_spa)
    if alt:
        return alt
    return _diag('empty_extract',
                 'Fetched the page, but text extraction produced %d chars (below the '
                 '50-char floor) — likely a redirect stub or a near-empty page.'
                 % (len(result) if result else 0))


def fetch_url_bytes(url, timeout=None, max_bytes=None):
    """Download raw bytes of an HTTP(S) URL under the same safety policy."""
    cfg = get_config()
    timeout = cfg.fetch_timeout if timeout is None else timeout
    max_bytes = cfg.fetch_max_bytes if max_bytes is None else max_bytes
    p = urlparse(url)
    if p.scheme not in ('http', 'https') or not p.netloc or current_blocked_url(url, cfg):
        return None
    if cfg.block_private_addresses and not _host_is_safe(p.hostname or ''):
        logger.warning('[Fetch] bytes: SSRF guard blocked internal address — %s', url[:80])
        return None
    try:
        resp, raw = _do_request(url, timeout, verify=True)
    except Exception as e:
        logger.debug('[Fetch] bytes failed — %s: %s', url[:80], e)
        return None
    if current_blocked_url(getattr(resp, 'url', None) or url, cfg) or not raw or len(raw) > max_bytes:
        return None
    return raw, (resp.headers.get('Content-Type') or '').lower()


def get_publish_date_from_url(url, timeout=8):
    """Return a publication date using only currently permitted source data."""
    if not url or current_blocked_url(url):
        return ''
    cached_html = _html_head_cache.get(url, request_url=url, kind='head')
    if cached_html:
        return extract_html_publish_date(cached_html)
    try:
        with capture_fetch_cache(url, url, kind='head') as capture:
            resp = _session.get(url, timeout=(5, timeout), stream=True, allow_redirects=True,
                                verify=True, headers={'Range': 'bytes=0-20479'})
            try:
                if current_blocked_url(getattr(resp, 'url', None) or url):
                    return ''
                if not resp.ok and resp.status_code != 206:
                    return ''
                ct = resp.headers.get('Content-Type', '').lower()
                if 'html' not in ct and 'text' not in ct:
                    return ''
                chunks, total = [], 0
                for chunk in resp.iter_content(4096):
                    chunks.append(chunk)
                    total += len(chunk)
                    if total >= 20480:
                        break
                html_head = b''.join(chunks).decode('utf-8', errors='replace')
            finally:
                resp.close()
            proof = capture.certify(resp, observed_bytes=total)
            _html_head_cache.put(url, html_head, provenance=capture.bind_result(proof, html_head))
            return extract_html_publish_date(html_head)
    except Exception as e:
        logger.debug('[Fetch] publish date HEAD failed for %s: %s', url[:80], e, exc_info=True)
        return ''


def fetch_contents_for_results(results, max_fetch=None, max_chars=None, target_ok=None):
    """Fetch page content for search results concurrently (race-to-N, draining)."""
    cfg = get_config()
    if not results:
        return results
    max_chars = cfg.fetch_max_chars_search if max_chars is None else max_chars
    to_fetch = results[:len(results) if max_fetch is None else max_fetch]
    target_ok = cfg.fetch_top_n * 2 if target_ok is None else target_ok
    t0, ok_count, url_timings, pdf_max = time.monotonic(), 0, [], cfg.fetch_max_chars_pdf

    def _do(r):
        ft0 = time.monotonic()
        return r, fetch_page_content(r['url'], max_chars=max_chars, pdf_max_chars=pdf_max), time.monotonic() - ft0

    with ThreadPoolExecutor(max_workers=16) as pool:
        futs = {submit_with_provider_context(pool, _do, r): r for r in to_fetch}
        target_reached = False
        try:
            for fut in as_completed(futs, timeout=90):
                try:
                    result, content, fetch_elapsed = fut.result()
                    ok = bool(content and len(content) > 50)
                    if not target_reached:
                        url_timings.append((result['url'], fetch_elapsed, ok, len(content) if content else 0))
                        if ok:
                            result['full_content'] = content
                            ok_count += 1
                except Exception as e:
                    logger.warning('[Fetch] fetch_contents thread error: %s', e, exc_info=True)
                if ok_count >= target_ok and not target_reached:
                    target_reached = True
        except TimeoutError:
            logger.warning('[Fetch] fetch_contents: as_completed timeout (90s)', exc_info=True)
    summary = _rb.call('fetch_ops', {
        'action': 'format_slow_summary', 'timings': url_timings, 'unicode_marks': True,
    }) if url_timings else ''
    logger.info('[Fetch] fetch_contents done: %d/%d in %.1fs%s',
                ok_count, len(to_fetch), time.monotonic() - t0, f'  slowest: {summary}' if summary else '')
    return results


def fetch_urls(urls, max_chars=None, pdf_max_chars=None, timeout=None):
    """Fetch multiple URLs concurrently."""
    cfg = get_config()
    max_chars = cfg.fetch_max_chars_direct if max_chars is None else max_chars
    pdf_max_chars = cfg.fetch_max_chars_pdf if pdf_max_chars is None else pdf_max_chars
    timeout = cfg.fetch_timeout if timeout is None else timeout
    results, failed_urls = {}, []

    def _do(u):
        return u, fetch_page_content(u, max_chars=max_chars, pdf_max_chars=pdf_max_chars, timeout=timeout)

    with ThreadPoolExecutor(max_workers=8) as pool:
        futs = {submit_with_provider_context(pool, _do, u): u for u in urls}
        try:
            for fut in as_completed(futs, timeout=max(timeout * 4, 120)):
                try:
                    url, content = fut.result()
                    if content and len(content) > 50:
                        results[url] = content
                    else:
                        failed_urls.append(url)
                except Exception as e:
                    logger.warning('[Fetch] fetch_urls thread error: %s', e, exc_info=True)
                    failed_urls.append(futs.get(fut, '?'))
        except TimeoutError:
            logger.warning('fetch_urls as_completed timeout', exc_info=True)
    if failed_urls:
        logger.warning('fetch_urls failed: %s', ', '.join(u[:60] for u in failed_urls[:5]))
    return results


def extract_urls_from_text(text):
    if not text:
        return []
    return _rb.call('fetch_ops', {'action': 'extract_urls_from_text', 'text': str(text)})


def get_fetch_cache_stats() -> dict:
    """Return diagnostic stats for all fetch caches."""
    return {
        'fetch_cache': _fetch_cache.stats,
        'html_head_cache': _html_head_cache.stats,
        'circuit_breaker': _circuit.get_status(),
    }
