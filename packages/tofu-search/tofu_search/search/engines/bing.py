"""tofu_search/search/engines/bing.py — Bing HTML scraping.

Bing wraps result URLs in /ck/a redirects with base64-encoded
real URLs in the 'u' parameter.

Bing geolocates by the requesting server's IP when no market is pinned. On a
datacenter egress IP that lands in an unrelated locale, so a query gets
locale-default junk (e.g. Korean homepages / Japanese tutorials) instead of
query-relevant results. The host's user-language setting selects ``mkt`` +
``setlang``; only a caller with no such setting falls back to the query script.
A market does not make a no-match/anti-bot SERP relevant — orchestrator.py
rejects a whole batch that contains no distinctive query token.
"""

import base64
from urllib.parse import parse_qs, urlsplit

from tofu_search.config import get_config
from tofu_search.log import get_logger
from tofu_search.search._common import HEADERS, http_search_get, make_result, soup_of

logger = get_logger(__name__)

__all__ = ['search_bing', 'parse_bing_html_text']

# User interface language (frontend/src/i18n/languages.json code) → Bing's
# market and UI language. These are protocol values, not tuning choices: Bing
# requires a market such as ``en-US`` for languages whose UI code is bare.
_MARKET_BY_LANGUAGE = {
    'zh': ('zh-CN', 'zh-hans'),
    'en': ('en-US', 'en'),
    'ja': ('ja-JP', 'ja'),
    'ko': ('ko-KR', 'ko'),
    'fr': ('fr-FR', 'fr'),
    'de': ('de-DE', 'de'),
    'ru': ('ru-RU', 'ru'),
}

# Fraction of CJK characters (among all letters) at/above which a caller with
# no user-language setting is treated as a Chinese query.
_CJK_MARKET_THRESHOLD = 0.2


def _market_for_language(language):
    """Map the user's UI language code to ``(mkt, setlang)``, or ``None``."""
    code = str(language or '').strip().lower().replace('_', '-')
    if not code:
        return None
    base = code.split('-', 1)[0]
    return _MARKET_BY_LANGUAGE.get(base)


def _market_for_query(query, language=''):
    """Pick a Bing market (``mkt``) + UI language (``setlang``) for the query.

    The user's configured language wins. Without one, infer cheaply from the
    script of the query text: a meaningful share of CJK characters → Chinese
    market, else ``en-US``. Pinning a market stops Bing from serving
    IP-geolocated locale-default results that are unrelated to the query.

    Args:
        query: The search query string.
        language: The caller's UI language code (e.g. ``'zh'``, ``'ja'``).

    Returns:
        A ``(mkt, setlang)`` tuple, e.g. ``('zh-CN', 'zh-hans')`` or
        ``('en-US', 'en')``.
    """
    configured = _market_for_language(language)
    if configured is not None:
        return configured
    cjk = sum(1 for ch in query if '\u4e00' <= ch <= '\u9fff')
    letters = sum(1 for ch in query if ch.isalpha())
    if cjk and (letters == 0 or cjk / letters >= _CJK_MARKET_THRESHOLD):
        return 'zh-CN', 'zh-hans'
    return 'en-US', 'en'


def _accept_language(mkt, setlang):
    """Request header matching the selected market, English as fallback."""
    tags = [mkt]
    if setlang and setlang not in tags:
        tags.append(setlang)
    return ', '.join([tags[0], *[f'{tag};q=0.9' for tag in tags[1:]], 'en;q=0.8'])


def _bing_decode_url(raw_url):
    """Unwrap one Bing tracking URL without rewriting a source address.

    Only Bing's exact /ck/a endpoint, including relative result links, owns
    the a1-prefixed base64url payload. Other hosts and paths remain direct
    links. Malformed or ambiguous wrappers are dropped rather than repaired.
    """
    try:
        parsed = urlsplit(raw_url)
        bing_host = parsed.hostname in ('www.bing.com', 'bing.com', 'cn.bing.com')
        relative = not parsed.scheme and not parsed.netloc
        if parsed.path != '/ck/a' or not (bing_host or relative):
            return raw_url
        if parsed.scheme not in ('', 'http', 'https'):
            return None
        values = parse_qs(parsed.query, keep_blank_values=True).get('u', [])
        if len(values) != 1 or not values[0].startswith('a1'):
            return None
        payload = values[0][2:]
        decoded = base64.b64decode(
            payload + '=' * (-len(payload) % 4), altchars=b'-_', validate=True,
        ).decode('utf-8')
        # urlsplit strips some controls; never let that silently change the
        # original destination. Percent escapes remain untouched.
        if any(char.isspace() or ord(char) < 32 or ord(char) == 127 for char in decoded):
            return None
        target = urlsplit(decoded)
        if target.scheme in ('http', 'https') and target.hostname:
            return decoded
    except (ValueError, UnicodeError):
        logger.debug('[Search] Bing tracking URL has an invalid payload')
        return None
    return None


def parse_bing_html_text(html, max_results=8, source='Bing'):
    """Parse raw Bing SERP HTML into result dicts.

    Shared by server-side Bing scraping and the host-browser search fallback.
    """
    if not html:
        return []
    results = []
    soup = soup_of(html)
    for li in soup.select('li.b_algo'):
        a = li.select_one('h2 a[href]')
        if not a:
            continue
        # Decode Bing redirect to real URL; drop undecodable redirects
        url = _bing_decode_url(a['href'])
        if not url:
            continue
        destination = urlsplit(url)
        if destination.scheme not in ('http', 'https') or not destination.hostname:
            continue
        title = a.get_text(' ', strip=True)
        p = li.select_one('p')
        snippet = p.get_text(' ', strip=True) if p else ''
        results.append(make_result(title, snippet, url, source))
        if len(results) >= max_results:
            break
    return results


def _parse_bing(resp):
    """Parse Bing HTML response into result dicts (bs4 CSS selectors)."""
    results = parse_bing_html_text(resp.text, max_results=50, source='Bing')

    # Parse-health signal: a substantial page that yields 0 result blocks is a
    # silent scraper break (layout A/B test, consent interstitial, soft block)
    # — not a genuine "no matches". Surface it so it's diagnosable in the log
    # instead of looking like Bing returning bad results.
    if not results and len(resp.text) > 20000:
        logger.warning('[Search] Bing 200 but parsed 0 result blocks (%d bytes) — '
                       'likely layout change or soft block', len(resp.text))
    return results


def search_bing(query, max_results=6, freshness=''):
    """Scrape Bing HTML search results.

    ``q`` is always the caller's query verbatim: no translation, token
    extraction or truncation runs here. Only the market/UI-language parameters
    follow the user's configured language.

    For ``mkt=zh-CN``, Bing's domestic China index silently truncates
    multi-token queries to the first word and ignores foreign ``site:`` scopes
    unless Bing's international-index protocol parameter ``ensearch=1`` is set.
    """
    mkt, setlang = _market_for_query(query, getattr(get_config(), 'search_language', ''))
    params = {'q': query, 'mkt': mkt, 'setlang': setlang}
    if mkt == 'zh-CN':
        params['ensearch'] = '1'
    # Bing supports filters= with ex1:"ez1" (past day), ex1:"ez2" (past week), ex1:"ez3" (past month)
    _FRESHNESS_MAP = {'day': 'ex1:"ez1"', 'week': 'ex1:"ez2"', 'month': 'ex1:"ez3"'}
    if freshness and freshness in _FRESHNESS_MAP:
        params['filters'] = _FRESHNESS_MAP[freshness]
    headers = dict(HEADERS)
    headers['Accept-Language'] = _accept_language(mkt, setlang)
    logger.info('[Search] Bing request q=%r mkt=%s setlang=%s ensearch=%s count=%s filters=%r',
                query, mkt, setlang, params.get('ensearch', ''), max_results,
                params.get('filters', ''))
    return http_search_get(
        name='Bing',
        url='https://www.bing.com/search',
        params=params,
        query=query,
        parser=_parse_bing,
        max_results=max_results,
        headers=headers,
    )
