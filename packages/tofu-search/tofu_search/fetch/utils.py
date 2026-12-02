"""tofu_search.fetch.utils — Fetch sessions, SSL, circuit breaker, and Rust-backed safety helpers."""

import base64
from contextlib import contextmanager
from contextvars import ContextVar
import ipaddress
import logging as _logging
import re
import socket
import ssl
import threading
import time
from urllib.parse import urlparse

import requests
import urllib3

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.config import get_config
from tofu_search.fetch.cache import (
    _FetchCache, begin_cache_send, current_blocked_url, finish_cache_send,
)
from tofu_search.fetch.request_budget import FETCH_RETRY_LIMIT, FetchRetry
from tofu_search.generated_url_blocklist import blocked_url
from tofu_search.log import get_logger
from tofu_search.network_transport import NetworkAdapter as HTTPAdapter
from tofu_search.network_transport import NetworkSession

urllib3.disable_warnings(urllib3.exceptions.InsecureRequestWarning)
_logging.getLogger('urllib3.connectionpool').setLevel(_logging.ERROR)

logger = get_logger(__name__)
__all__: list[str] = []


def _get_bs4():
    from bs4 import BeautifulSoup
    return BeautifulSoup


try:
    import trafilatura  # noqa: F401
    HAS_TRAFILATURA = True
except ImportError as e:
    trafilatura = None  # type: ignore[assignment]
    HAS_TRAFILATURA = False
    logger.warning('[Fetch] trafilatura not installed: %s', e)

try:
    from playwright.sync_api import sync_playwright  # noqa: F401
    HAS_PLAYWRIGHT = True
except ImportError as e:
    sync_playwright = None  # type: ignore[assignment]
    HAS_PLAYWRIGHT = False
    logger.warning('[Fetch] playwright not installed: %s', e)


def __getattr__(name):
    if name not in ('pymupdf', 'HAS_FITZ'):
        raise AttributeError(name)
    from tofu_search.fetch import pdf_extract
    return pdf_extract.pymupdf if name == 'pymupdf' else pdf_extract.HAS_PYMUPDF


_URL_RE = re.compile(r'https?://[^\s<>"\')\]，。！？、）】}]+[^\s<>"\')\]，。！？、）】}.,:;!?]')
_HEADERS = {
    'User-Agent': 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 '
                  '(KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36',
    'Accept': 'text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8',
    'Accept-Language': 'zh-CN,zh;q=0.9,en;q=0.8',
    'Accept-Encoding': 'gzip, deflate',
    'Connection': 'keep-alive',
}


class FetchDomainBlocked(requests.exceptions.RequestException):
    """An operator URL ban stopped a request before network delivery."""

    def __init__(self, entry):
        self.entry = entry
        super().__init__(SKIP_DOMAIN_DETAIL % entry)


class _SSRFGuardAdapter(HTTPAdapter):
    """HTTPAdapter rejecting requests to banned or internal addresses per hop."""

    def send(self, request, **kwargs):
        config = get_config()
        banned = current_blocked_url(request.url, config)
        if banned:
            raise FetchDomainBlocked(banned)
        if config.block_private_addresses:
            host = urlparse(request.url).hostname or ''
            if not _host_is_safe(host):
                raise requests.exceptions.InvalidURL(
                    f'SSRF guard: blocked internal address for host {host!r}')
        ticket = begin_cache_send(request)
        response = super().send(request, **kwargs)
        finish_cache_send(ticket, response)
        return response


_retry_strategy = FetchRetry(
    total=FETCH_RETRY_LIMIT, read=0, connect=FETCH_RETRY_LIMIT, backoff_factor=0.5,
    status_forcelist=[429, 500, 502, 503, 504], allowed_methods=['GET', 'HEAD'],
    raise_on_status=False,
)


def _make_session(pool_size, verify=True, https_adapter=None):
    sess = NetworkSession()
    sess.headers.update(_HEADERS)
    if not verify:
        sess.verify = False
    base_adapter = _SSRFGuardAdapter(
        pool_connections=pool_size, pool_maxsize=pool_size, max_retries=_retry_strategy)
    sess.mount('https://', https_adapter or base_adapter)
    sess.mount('http://', base_adapter)
    return sess, base_adapter


_session, _adapter = _make_session(100, verify=True)
_session_no_ssl, _adapter_no_ssl = _make_session(32, verify=False)

try:
    _legacy_ctx = ssl.create_default_context()
    _legacy_ctx.check_hostname = False
    _legacy_ctx.verify_mode = ssl.CERT_NONE
    _legacy_ctx.options |= getattr(ssl, 'OP_LEGACY_SERVER_CONNECT', 0x4)

    class _LegacySSLAdapter(_SSRFGuardAdapter):
        def init_poolmanager(self, *a, **kw):
            kw['ssl_context'] = _legacy_ctx
            return super().init_poolmanager(*a, **kw)

        def proxy_manager_for(self, proxy, **kw):
            kw['ssl_context'] = _legacy_ctx
            return super().proxy_manager_for(proxy, **kw)

    _session_legacy_ssl, _ = _make_session(
        32, verify=False,
        https_adapter=_LegacySSLAdapter(pool_connections=32, pool_maxsize=32, max_retries=_retry_strategy))
    _HAS_LEGACY_SSL = True
except Exception as e:
    _logging.getLogger(__name__).warning('Legacy SSL adapter unavailable: %s', e, exc_info=True)
    _session_legacy_ssl = _session_no_ssl
    _HAS_LEGACY_SSL = False


class _DomainCircuitBreaker:
    FAIL_THRESHOLD, COOLDOWN, WINDOW = 5, 120, 120

    def __init__(self):
        self._lock = threading.Lock()
        self._domains: dict = {}

    def _get_domain(self, url):
        try:
            return urlparse(url).netloc.lower()
        except Exception:
            return ''

    def is_open(self, url):
        domain = self._get_domain(url)
        if not domain:
            return False
        with self._lock:
            st = self._domains.get(domain)
            if not st or st['tripped_at'] is None:
                return False
            if time.time() - st['tripped_at'] > self.COOLDOWN:
                del self._domains[domain]
                return False
            return True

    def record_failure(self, url):
        domain = self._get_domain(url)
        if not domain:
            return
        now = time.time()
        with self._lock:
            st = self._domains.get(domain)
            if not st or now - st['first_fail'] > self.WINDOW:
                self._domains[domain] = {'fails': 1, 'first_fail': now, 'tripped_at': None}
                return
            st['fails'] += 1
            if st['fails'] >= self.FAIL_THRESHOLD and st['tripped_at'] is None:
                st['tripped_at'] = now
                logger.warning('Circuit OPEN for %s — %d failures, cooling %ds', domain, st['fails'], self.COOLDOWN)

    def record_success(self, url):
        domain = self._get_domain(url)
        if domain:
            with self._lock:
                self._domains.pop(domain, None)

    def get_status(self):
        now = time.time()
        with self._lock:
            return {d: round(self.COOLDOWN - (now - s['tripped_at']))
                    for d, s in self._domains.items()
                    if s['tripped_at'] and now - s['tripped_at'] <= self.COOLDOWN}


_circuit = _DomainCircuitBreaker()
_CACHE_EXTRACT_LIMIT = max(get_config().fetch_max_chars_direct, get_config().fetch_max_chars_search) * 2
_fetch_cache = _FetchCache(ttl=600, max_size=200, name='Fetch')
_html_head_cache = _FetchCache(ttl=600, max_size=300, name='HtmlHead')

SPA_DOMAINS = frozenset({
    'feishu.cn', 'open.feishu.cn', 'larksuite.com', 'notion.so', 'notion.site',
    'yuque.com', 'docs.google.com', 'airtable.com', 'figma.com', 'miro.com',
    'app.slack.com', 'web.telegram.org', 'trello.com', 'canva.com', 'v0.dev', 'volcengine.com',
})
NO_TEXT_DOMAINS = frozenset({
    'youtube.com', 'youtu.be', 'twitter.com', 'x.com', 'facebook.com',
    'instagram.com', 'tiktok.com', 'linkedin.com', 'discord.com',
})
SKIP_DOMAIN_DETAIL = ('URL is on the search.skip_domains blocklist (entry %r). '
                      'Remove that entry to fetch it.')


def _is_bot_protection(html_text):
    return bool(html_text) and bool(_rb.call('safety', {'action': 'is_bot_protection_html', 'html': html_text[:60000]}))


def _looks_like_login_wall(text):
    return bool(text) and bool(_rb.call('safety', {'action': 'looks_like_login_wall', 'text': text[:5000]}))


def _is_bot_extracted_text(text):
    return bool(text) and len(text) <= 600 and bool(_rb.call('safety', {'action': 'is_bot_extracted_text', 'text': text}))


def _decode_bytes(raw, hint):
    if not raw:
        return ''
    return _rb.call('extract-html', {
        'action': 'decode_bytes',
        'raw_b64': base64.b64encode(bytes(raw)).decode('ascii'),
        'hint': str(hint or ''),
    })


def _is_known_spa(url):
    return bool(_rb.call('safety', {'action': 'is_known_spa_domain', 'url': str(url or '')}))


def _looks_like_spa_shell(raw_html, extracted_text, *, signals=None):
    if not raw_html:
        return False
    html = raw_html if isinstance(raw_html, str) else raw_html.decode('utf-8', errors='ignore')
    payload = {'action': 'looks_like_spa_shell', 'html': html, 'extracted_text': extracted_text or ''}
    if signals is not None:
        payload['signals'] = dict(signals)
    return bool(_rb.call('fetch_ops', payload))


def _normalize_code_hosting_url(url):
    return _rb.call('safety', {'action': 'normalize_code_hosting_url', 'url': str(url or '')})


_verified_safe_hosts: ContextVar[set[str] | None] = ContextVar('tofu_search_verified_safe_hosts', default=None)


@contextmanager
def verified_host_scope():
    token = _verified_safe_hosts.set(set())
    try:
        yield
    finally:
        _verified_safe_hosts.reset(token)


def _is_teredo_address(ip_str: str) -> bool:
    return bool(_rb.call('safety', {'action': 'is_teredo', 'ip': str(ip_str or '')}))


def _ip_is_blocked(ip_str: str) -> bool:
    return bool(_rb.call('safety', {'action': 'ip_is_blocked', 'ip': str(ip_str or '')}))


def _host_is_allowlisted(host: str) -> bool:
    allow = getattr(get_config(), 'allow_private_hosts', None) or ()
    return bool(allow) and bool(_rb.call('safety', {
        'action': 'host_is_allowlisted', 'host': str(host or ''),
        'allow_private_hosts': [str(e) for e in allow if e],
    }))


def _host_is_safe(host: str) -> bool:
    if not host:
        return False
    host = host.strip().strip('[]')
    try:
        ipaddress.ip_address(host)
        return not _ip_is_blocked(host)
    except ValueError:
        pass
    if _host_is_allowlisted(host):
        logger.info('[Fetch] SSRF guard: host %s allowlisted', host)
        return True
    host_key = host.rstrip('.').lower()
    verified = _verified_safe_hosts.get()
    if verified is not None and host_key in verified:
        return True
    try:
        infos = socket.getaddrinfo(host, None)
    except OSError:
        if verified is not None:
            verified.add(host_key)
        return True
    res = _rb.call('fetch_ops', {
        'action': 'evaluate_resolved_addrs',
        'addrs': [str(info[4][0]) for info in infos],
    })
    if not res['safe']:
        logger.warning('[Fetch] SSRF guard: host %s resolves to blocked address %s', host, res['blocked_addr'])
        return False
    if verified is not None:
        verified.add(host_key)
    return True


def _is_text_asset_ct(ct: str) -> bool:
    return bool(_rb.call('safety', {'action': 'is_text_asset_ct', 'content_type': str(ct or '')}))


def looks_like_text_asset(url: str) -> bool:
    return bool(_rb.call('safety', {'action': 'looks_like_text_asset', 'url': str(url or '')}))


def fetch_skip_entry(url, cfg):
    return _rb.call('safety', {
        'action': 'fetch_skip_entry', 'url': str(url or ''),
        'extra_skip': [str(e) for e in (getattr(cfg, 'fetch_skip_domains', None) or ()) if e],
    })


def _should_fetch(url, diag=None):
    def _refuse(reason, detail):
        if diag is not None:
            diag['reason'] = reason
            diag['detail'] = detail
        return False

    try:
        p = urlparse(url)
        if p.scheme not in ('http', 'https'):
            return _refuse('bad_scheme', 'Not an HTTP(S) URL (scheme=%s).' % (p.scheme or 'none'))
        if not p.netloc:
            return _refuse('bad_url', 'URL has no host component.')
        cfg = get_config()
        banned = current_blocked_url(url, cfg)
        if banned:
            return _refuse('skip_domain', SKIP_DOMAIN_DETAIL % banned)
        low_yield = fetch_skip_entry(url, cfg)
        if low_yield:
            return _refuse('fetch_skip',
                           'Entry %r is a fetch-quality skip: its pages yield no useful '
                           'text to an anonymous fetch. It is not a source ban.' % low_yield)
        if cfg.block_private_addresses and not _host_is_safe(p.hostname or ''):
            logger.warning('[Fetch] Skipped (SSRF guard): %s', url[:80])
            return _refuse('ssrf_blocked',
                           'Blocked by the SSRF guard: host %r resolves to a private / '
                           'loopback / reserved address. This is an internal host — add it '
                           'to allow_private_hosts to fetch it deliberately.' % (p.hostname or ''))
        if _rb.call('safety', {'action': 'is_binary_media_url', 'url': str(url or '')}):
            return _refuse('binary_media', 'URL points at binary media that carries no extractable text.')
        if _circuit.is_open(url):
            return _refuse('circuit_open',
                           'Domain circuit-breaker is open after repeated failures; '
                           'it self-recovers after a cooldown.')
        return True
    except Exception as e:
        logger.warning('Exception in guard clause for URL filter: %s', e, exc_info=True)
        return _refuse('guard_error', 'URL guard raised %s: %s' % (type(e).__name__, e))
