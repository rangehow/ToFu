"""lib/fetch/utils.py — Fetch infrastructure: sessions, SSL, circuit breaker, helpers.

Extracted from chatui lib/fetch.py to keep the main module focused on fetch logic.
All symbols are re-imported by tofu_search.fetch for backward compatibility.
"""

from contextlib import contextmanager
from contextvars import ContextVar
import ipaddress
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
from tofu_search.network_transport import NetworkAdapter as HTTPAdapter
from tofu_search.network_transport import NetworkSession

# Suppress InsecureRequestWarning for SSL-fallback retries
urllib3.disable_warnings(urllib3.exceptions.InsecureRequestWarning)

# Raise urllib3's connection-pool logger to ERROR so its transient
# "Retrying ... after connection broken by ReadTimeoutError" WARNINGs are
# muted (we already handle/log these at the requests level) — real pool
# errors are ERROR-and-above and still surface.
import logging as _logging

_logging.getLogger('urllib3.connectionpool').setLevel(_logging.ERROR)

from tofu_search.log import get_logger

logger = get_logger(__name__)

# utils.py is internal infrastructure — nothing is re-exported via the
# package façade.  Sub-modules import specific names directly.
__all__: list[str] = []


# ═══════════════════════════════════════════════════════
#  Lazy third-party imports (deferred for fast startup)
# ═══════════════════════════════════════════════════════

def _get_bs4():
    from bs4 import BeautifulSoup
    return BeautifulSoup


try:
    import trafilatura  # noqa: F401
    HAS_TRAFILATURA = True
except ImportError as e:
    trafilatura = None  # type: ignore[assignment]
    HAS_TRAFILATURA = False
    logger.warning('[Fetch] trafilatura not installed — advanced text extraction disabled: %s', e)

try:
    from playwright.sync_api import sync_playwright  # noqa: F401
    HAS_PLAYWRIGHT = True
except ImportError as e:
    sync_playwright = None  # type: ignore[assignment]
    HAS_PLAYWRIGHT = False
    logger.warning('[Fetch] playwright not installed — JS-rendered page fetching disabled: %s', e)

def __getattr__(name):
    """Legacy PDF availability is queried explicitly, never at web startup."""
    if name not in ('pymupdf', 'HAS_FITZ'):
        raise AttributeError(name)
    from tofu_search.fetch import pdf_extract
    return pdf_extract.pymupdf if name == 'pymupdf' else pdf_extract.HAS_PYMUPDF


# ═══════════════════════════════════════════════════════
#  Constants & compiled patterns
# ═══════════════════════════════════════════════════════

_URL_RE = re.compile(r'https?://[^\s<>"\')\]，。！？、）】}]+[^\s<>"\')\]，。！？、）】}.,:;!?]')

_HEADERS = {
    'User-Agent': 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 '
                  '(KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36',
    'Accept': 'text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8',
    'Accept-Language': 'zh-CN,zh;q=0.9,en;q=0.8',
    'Accept-Encoding': 'gzip, deflate',
    'Connection': 'keep-alive',
}


# ═══════════════════════════════════════════════════════
#  连接池（带正确的重试策略）
# ═══════════════════════════════════════════════════════

class FetchDomainBlocked(requests.exceptions.RequestException):
    """An operator URL ban stopped a request before network delivery."""

    def __init__(self, entry):
        self.entry = entry
        super().__init__(SKIP_DOMAIN_DETAIL % entry)


class _SSRFGuardAdapter(HTTPAdapter):
    """HTTPAdapter that rejects requests to banned or internal addresses.

    ``requests`` invokes ``adapter.send`` once per hop, so validating the
    request URL here guards the initial fetch AND every redirect target —
    closing the redirect-based SSRF hole that a one-shot pre-flight check on
    the original URL would miss. The check is a no-op when
    ``block_private_addresses`` is disabled in config.
    """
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
    total=FETCH_RETRY_LIMIT,     # At most three attempts across failure types.
    read=0,                     # do_request shares the total allowance with pre-body reads.
    connect=FETCH_RETRY_LIMIT,
    backoff_factor=0.5,         # 重试间隔: 0.5s, 1s
    status_forcelist=[429, 500, 502, 503, 504],
    allowed_methods=['GET', 'HEAD'],
    raise_on_status=False,      # 不在 retry 层抛异常，让 requests 处理
)

_session = NetworkSession()
_session.headers.update(_HEADERS)
_adapter = _SSRFGuardAdapter(pool_connections=100, pool_maxsize=100, max_retries=_retry_strategy)
_session.mount('https://', _adapter)
_session.mount('http://', _adapter)

# 无 SSL 验证的 session（用于证书过期降级）
_session_no_ssl = NetworkSession()
_session_no_ssl.headers.update(_HEADERS)
_session_no_ssl.verify = False
_adapter_no_ssl = _SSRFGuardAdapter(pool_connections=32, pool_maxsize=32, max_retries=_retry_strategy)
_session_no_ssl.mount('https://', _adapter_no_ssl)
_session_no_ssl.mount('http://', _adapter_no_ssl)

# 兼容 legacy TLS renegotiation 的 session（OpenSSL 3.x 默认禁止）
# 用于 chinamoney.org.cn, group.ccb.com 等老旧服务器
try:
    _legacy_ctx = ssl.create_default_context()
    _legacy_ctx.check_hostname = False
    _legacy_ctx.verify_mode = ssl.CERT_NONE
    _legacy_ctx.options |= getattr(ssl, 'OP_LEGACY_SERVER_CONNECT', 0x4)

    class _LegacySSLAdapter(_SSRFGuardAdapter):
        """SSRF-guarded HTTPAdapter that allows unsafe legacy TLS renegotiation."""
        def init_poolmanager(self, *a, **kw):
            kw['ssl_context'] = _legacy_ctx
            return super().init_poolmanager(*a, **kw)
        def proxy_manager_for(self, proxy, **kw):
            kw['ssl_context'] = _legacy_ctx
            return super().proxy_manager_for(proxy, **kw)

    _session_legacy_ssl = NetworkSession()
    _session_legacy_ssl.headers.update(_HEADERS)
    _session_legacy_ssl.verify = False
    _session_legacy_ssl.mount('https://', _LegacySSLAdapter(
        pool_connections=32, pool_maxsize=32, max_retries=_retry_strategy))
    _session_legacy_ssl.mount('http://', _adapter_no_ssl)
    _HAS_LEGACY_SSL = True
except Exception as e:
    _logging.getLogger(__name__).warning('Legacy SSL adapter unavailable, falling back to standard SSL: %s', e, exc_info=True)
    _session_legacy_ssl = _session_no_ssl  # fallback
    _HAS_LEGACY_SSL = False


# ═══════════════════════════════════════════════════════
#  域名级熔断器 — 连续失败的域名暂时跳过
# ═══════════════════════════════════════════════════════

class _DomainCircuitBreaker:
    """跟踪每个域名的失败次数；短时间内连续失败则跳过该域名一段时间。"""
    FAIL_THRESHOLD = 5          # 连续失败 N 次触发熔断（宽松：避免误杀正常域名）
    COOLDOWN       = 120        # 熔断冷却 2 分钟（缩短：快速恢复）
    WINDOW         = 120        # 失败计数窗口 2 分钟

    def __init__(self):
        self._lock = threading.Lock()
        # domain -> {'fails': int, 'first_fail': float, 'tripped_at': float|None}
        self._domains: dict = {}

    def _get_domain(self, url):
        try:
            return urlparse(url).netloc.lower()
        except Exception as e:
            logger.debug('Failed to parse domain from URL: %.80s: %s', url, e, exc_info=True)
            return ''

    def is_open(self, url):
        """True = 熔断已触发，应跳过此域名。"""
        domain = self._get_domain(url)
        if not domain:
            return False
        with self._lock:
            state = self._domains.get(domain)
            if not state or state['tripped_at'] is None:
                return False
            if time.time() - state['tripped_at'] > self.COOLDOWN:
                # 冷却完毕，重置
                del self._domains[domain]
                return False
            return True

    def record_failure(self, url):
        domain = self._get_domain(url)
        if not domain:
            return
        now = time.time()
        with self._lock:
            state = self._domains.get(domain)
            if not state:
                self._domains[domain] = {'fails': 1, 'first_fail': now, 'tripped_at': None}
                return
            # 超出窗口，重新计数
            if now - state['first_fail'] > self.WINDOW:
                self._domains[domain] = {'fails': 1, 'first_fail': now, 'tripped_at': None}
                return
            state['fails'] += 1
            if state['fails'] >= self.FAIL_THRESHOLD and state['tripped_at'] is None:
                state['tripped_at'] = now
                logger.warning('Circuit OPEN for %s — %d failures in %.0fs, cooling down %ds',
                      domain, state['fails'], now - state['first_fail'], self.COOLDOWN)

    def record_success(self, url):
        domain = self._get_domain(url)
        if not domain:
            return
        with self._lock:
            self._domains.pop(domain, None)

    def get_status(self):
        """返回当前被熔断的域名列表（调试用）。"""
        now = time.time()
        with self._lock:
            return {d: round(self.COOLDOWN - (now - s['tripped_at']))
                    for d, s in self._domains.items()
                    if s['tripped_at'] and now - s['tripped_at'] <= self.COOLDOWN}

_circuit = _DomainCircuitBreaker()


# ═══════════════════════════════════════════════════════
#  URL 缓存
# ═══════════════════════════════════════════════════════

_CACHE_EXTRACT_LIMIT = max(get_config().fetch_max_chars_direct, get_config().fetch_max_chars_search) * 2


_fetch_cache = _FetchCache(ttl=600, max_size=200, name='Fetch')
# Light cache: store raw HTML head (first 20KB) for publish-date extraction
_html_head_cache = _FetchCache(ttl=600, max_size=300, name='HtmlHead')


# ═══════════════════════════════════════════════════════
#  反爬检测 / 登录墙 / 编码 / SPA / URL 规范化 / SSRF 辅助 (delegated to Rust safety.rs)
# ═══════════════════════════════════════════════════════

def _is_bot_protection(html_text):
    """Detect bot-protection / challenge pages from raw HTML via Rust."""
    if not html_text:
        return False
    return bool(_rb.call('safety', {'action': 'is_bot_protection_html', 'html': html_text[:60000]}))


def _looks_like_login_wall(text):
    """True when extracted text is a login/SSO wall via Rust."""
    if not text:
        return False
    return bool(_rb.call('safety', {'action': 'looks_like_login_wall', 'text': text[:5000]}))


def _is_bot_extracted_text(text):
    """Detect bot-protection pages from extracted text via Rust."""
    if not text or len(text) > 600:
        return False
    return bool(_rb.call('safety', {'action': 'is_bot_extracted_text', 'text': text}))


def _decode_bytes(raw, hint):
    meta_enc = None
    try:
        m = re.search(rb'charset\s*=\s*["\']?\s*([A-Za-z0-9_-]+)', raw[:4096], re.I)
        if m: meta_enc = m.group(1).decode('ascii', errors='ignore')
    except Exception as e:
        logger.debug('[Fetch] charset meta-tag extraction failed for encoding hint=%s: %s', hint, e, exc_info=True)
    CATCHALL = frozenset({'iso-8859-1','latin-1','latin1','ascii','us-ascii'})
    cands = []
    if meta_enc: cands.append(meta_enc)
    cands.append('utf-8')
    if hint and hint.lower().replace('_','-') not in CATCHALL: cands.append(hint)
    cands.extend(['gb18030','gbk','big5','latin-1'])
    seen = set()
    for enc in cands:
        if not enc: continue
        k = enc.lower().replace('_','-')
        if k in seen: continue
        seen.add(k)
        try: return raw.decode(enc)
        except Exception as e:
            logger.debug('[Fetch] decode attempt failed for encoding=%s: %s', enc, e, exc_info=True)
    return raw.decode('utf-8', errors='replace')


SPA_DOMAINS = frozenset({
    'feishu.cn', 'open.feishu.cn', 'larksuite.com',
    'notion.so', 'notion.site', 'yuque.com', 'docs.google.com',
    'airtable.com', 'figma.com', 'miro.com', 'app.slack.com',
    'web.telegram.org', 'trello.com', 'canva.com', 'v0.dev', 'volcengine.com',
})


def _is_known_spa(url):
    return bool(_rb.call('safety', {'action': 'is_known_spa_domain', 'url': str(url or '')}))


def _looks_like_spa_shell(raw_html, extracted_text, *, signals=None):
    if not raw_html:
        return False
    from tofu_search.fetch.html_rendering import needs_rendering

    html = raw_html if isinstance(raw_html, str) else raw_html.decode('utf-8', errors='ignore')
    if signals is None:
        from tofu_search.fetch.html_extract import _sanitized_soup
        from tofu_search.fetch.html_streaming import restore_completed_streams

        signals = {}
        _sanitized_soup(restore_completed_streams(html), rendering=signals)
    return needs_rendering(len(html), extracted_text, signals)


def _normalize_code_hosting_url(url):
    """Rewrite code-hosting blob/arXiv wrapper URLs via Rust."""
    return _rb.call('safety', {'action': 'normalize_code_hosting_url', 'url': str(url or '')})


# ═══════════════════════════════════════════════════════
#  SSRF guard — block private / loopback / reserved targets
# ═══════════════════════════════════════════════════════

_verified_safe_hosts: ContextVar[set[str] | None] = ContextVar(
    'tofu_search_verified_safe_hosts', default=None,
)


@contextmanager
def verified_host_scope():
    """Scope call-local SSRF hostname memoization to a single fetch call."""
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
    if not allow:
        return False
    return bool(_rb.call('safety', {
        'action': 'host_is_allowlisted',
        'host': str(host or ''),
        'allow_private_hosts': [str(e) for e in allow if e],
    }))


def _host_is_safe(host: str) -> bool:
    """Return False if ``host`` resolves to (or literally is) a blocked address."""
    if not host:
        return False
    host = host.strip().strip('[]')
    try:
        ipaddress.ip_address(host)
        return not _ip_is_blocked(host)
    except ValueError:
        pass
    if _host_is_allowlisted(host):
        logger.info('[Fetch] SSRF guard: host %s allowlisted (allow_private_hosts)', host)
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
    for info in infos:
        addr = info[4][0]
        if _ip_is_blocked(addr):
            if _is_teredo_address(addr):
                logger.debug('[Fetch] SSRF guard: ignoring RFC 4380 Teredo AAAA %s for %s',
                             addr, host)
                continue
            logger.warning('[Fetch] SSRF guard: host %s resolves to blocked address %s', host, addr)
            return False
    if verified is not None:
        verified.add(host_key)
    return True


def _is_text_asset_ct(ct: str) -> bool:
    return bool(_rb.call('safety', {'action': 'is_text_asset_ct', 'content_type': str(ct or '')}))


def looks_like_text_asset(url: str) -> bool:
    return bool(_rb.call('safety', {'action': 'looks_like_text_asset', 'url': str(url or '')}))


# JS/social apps whose pages carry no extractable text for an anonymous fetch.
# A built-in fetch-quality skip, never a source ban: search listings keep their
# rows, the reader tier and connected auth sources still read them, and a
# host's other tools may open them. Bans are SearchConfig.skip_domains.
NO_TEXT_DOMAINS = frozenset({
    'youtube.com', 'youtu.be', 'twitter.com', 'x.com',
    'facebook.com', 'instagram.com', 'tiktok.com',
    'linkedin.com', 'discord.com',
})

SKIP_DOMAIN_DETAIL = ('URL is on the search.skip_domains blocklist (entry %r). '
                      'Remove that entry to fetch it.')


def fetch_skip_entry(url, cfg):
    """The built-in or configured fetch-quality skip entry matching ``url``, or None."""
    entry = blocked_url(url, NO_TEXT_DOMAINS)
    return entry if entry is not None else blocked_url(url, cfg.fetch_skip_domains)


def _should_fetch(url, diag=None):
    """True when ``url`` may be fetched anonymously.

    ``diag`` is an optional dict the caller passes in to learn WHICH gate
    refused the URL: on a False return it receives ``reason`` (a stable
    machine token) and ``detail`` (a human sentence). Without it the function
    is byte-identical to its historical boolean-only behaviour.
    """
    def _refuse(reason, detail):
        if diag is not None:
            diag['reason'] = reason
            diag['detail'] = detail
        return False

    try:
        p = urlparse(url)
        # Reject local file paths that were mistakenly treated as URLs
        if not p.scheme or p.scheme not in ('http', 'https'):
            logger.debug('[Fetch] Skipping non-HTTP URL (scheme=%s): %.80s', p.scheme or 'none', url)
            return _refuse('bad_scheme',
                           'Not an HTTP(S) URL (scheme=%s).' % (p.scheme or 'none'))
        if not p.netloc:
            logger.debug('[Fetch] Skipping URL with no netloc: %.80s', url)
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
        # ── SSRF guard: reject hosts that resolve to internal addresses ──
        if get_config().block_private_addresses and not _host_is_safe(p.hostname or ''):
            logger.warning('[Fetch] Skipped (SSRF guard, internal address): %s', url[:80])
            return _refuse('ssrf_blocked',
                           'Blocked by the SSRF guard: host %r resolves to a private / '
                           'loopback / reserved address. This is an internal host — add it '
                           'to allow_private_hosts to fetch it deliberately.'
                           % (p.hostname or ''))
        # Skip BINARY media (can't be extracted as text). ``.svg`` is text and
        # is handled by the text-asset branch in fetch_page_content, so it is
        # deliberately NOT in this list.
        if any(p.path.lower().endswith(e) for e in
               ('.jpg','.jpeg','.png','.gif','.mp4','.mp3','.zip','.tar','.gz','.exe')):
            return _refuse('binary_media',
                           'URL points at binary media that carries no extractable text.')
        # 域名级熔断检查
        if _circuit.is_open(url):
            # Expected + self-recovering: the circuit trip itself is already
            # logged at warning; per-URL skips at that level would spam.
            logger.debug('[Fetch] Skipped (circuit open) — %s', url[:80])
            return _refuse('circuit_open',
                           'Domain circuit-breaker is open after repeated failures; '
                           'it self-recovers after a cooldown.')
        return True
    except Exception as e:
        logger.warning('Exception in guard clause for URL filter: %s', e, exc_info=True)
        return _refuse('guard_error', 'URL guard raised %s: %s' % (type(e).__name__, e))
