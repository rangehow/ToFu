"""tofu_search/search/engines/brave.py — Brave Search HTML scraping (Rust parser)."""

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.log import get_logger
from tofu_search.search._common import http_search_get

logger = get_logger(__name__)

__all__ = ['search_brave']


def _parse_brave(resp):
    """Parse Brave HTML response into result dicts via Rust ``parse-provider``."""
    text = resp.text or ''
    results = _rb.call('parse-provider', {'provider': 'brave_html', 'body': text, 'max_results': 50})
    if not results and len(text) > 20000:
        logger.warning(
            '[Search] Brave 200 but parsed 0 result blocks (%d bytes) — '
            'likely layout change or soft block',
            len(text),
        )
    return results


def search_brave(query, max_results=6, freshness=''):
    """Scrape Brave Search HTML results."""
    params = {'q': query, 'source': 'web'}
    freshness_map = {'day': 'pd', 'week': 'pw', 'month': 'pm', 'year': 'py'}
    if freshness and freshness in freshness_map:
        params['tf'] = freshness_map[freshness]
    return http_search_get(
        name='Brave',
        url='https://search.brave.com/search',
        params=params,
        query=query,
        parser=_parse_brave,
        max_results=max_results,
    )
