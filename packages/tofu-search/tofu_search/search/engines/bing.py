"""tofu_search/search/engines/bing.py — Bing HTML scraping (Rust parser & market planner)."""

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.config import get_config
from tofu_search.log import get_logger
from tofu_search.search._common import HEADERS, http_search_get

logger = get_logger(__name__)

__all__ = ['search_bing', 'parse_bing_html_text']


def _market_for_query(query, language=''):
    """Pick a Bing market (``mkt``) + UI language (``setlang``) via Rust ``query-plan``."""
    out = _rb.call(
        'query-plan',
        {'action': 'bing_market', 'query': str(query or ''), 'language': str(language or '')},
    )
    return out['mkt'], out['setlang']


def _accept_language(mkt, setlang):
    """Request header matching the selected market, English as fallback."""
    tags = [mkt]
    if setlang and setlang not in tags:
        tags.append(setlang)
    return ', '.join([tags[0], *[f'{tag};q=0.9' for tag in tags[1:]], 'en;q=0.8'])


def _bing_decode_url(raw_url):
    """Unwrap one Bing ``/ck/a`` tracking URL via Rust ``parse-provider``."""
    return _rb.call('parse-provider', {'provider': 'decode_bing_url', 'url': str(raw_url or '')})


def parse_bing_html_text(html, max_results=8, source='Bing'):
    """Parse raw Bing SERP HTML into result dicts via Rust ``parse-provider``."""
    if not html:
        return []
    return _rb.call(
        'parse-provider',
        {
            'provider': 'bing_html',
            'body': str(html),
            'max_results': int(max_results),
            'source': str(source),
        },
    )


def _parse_bing(resp):
    """Parse Bing HTML response into result dicts."""
    results = parse_bing_html_text(resp.text, max_results=50, source='Bing')
    if not results and len(resp.text) > 20000:
        logger.warning(
            '[Search] Bing 200 but parsed 0 result blocks (%d bytes) — '
            'likely layout change or soft block',
            len(resp.text),
        )
    return results


def search_bing(query, max_results=6, freshness=''):
    """Scrape Bing HTML search results."""
    mkt, setlang = _market_for_query(query, getattr(get_config(), 'search_language', ''))
    params = {'q': query, 'mkt': mkt, 'setlang': setlang}
    if mkt == 'zh-CN':
        params['ensearch'] = '1'
    freshness_map = {'day': 'ex1:"ez1"', 'week': 'ex1:"ez2"', 'month': 'ex1:"ez3"'}
    if freshness and freshness in freshness_map:
        params['filters'] = freshness_map[freshness]
    headers = dict(HEADERS)
    headers['Accept-Language'] = _accept_language(mkt, setlang)
    logger.info(
        '[Search] Bing request q=%r mkt=%s setlang=%s ensearch=%s count=%s filters=%r',
        query,
        mkt,
        setlang,
        params.get('ensearch', ''),
        max_results,
        params.get('filters', ''),
    )
    return http_search_get(
        name='Bing',
        url='https://www.bing.com/search',
        params=params,
        query=query,
        parser=_parse_bing,
        max_results=max_results,
        headers=headers,
    )
