"""DuckDuckGo HTML/Lite & Instant-Answer parsing (delegated to Rust ``parse-provider``)."""

import json

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.http_client import _search_http2_get
from tofu_search.search._common import http_search_get

__all__ = ['search_ddg_html', 'search_ddg_api', 'parse_ddg_html_text']


def _result_url(raw_url):
    """Unwrap DDG navigation once without changing destination URL escapes."""
    return _rb.call('parse-provider', {'provider': 'unwrap_ddg_url', 'url': str(raw_url or '')})


def parse_ddg_html_text(
    html: str,
    *,
    max_results: int | None = None,
    source: str = 'DuckDuckGo',
) -> list[dict]:
    """Parse DuckDuckGo's HTML or Lite layouts into result dicts via Rust."""
    if not html:
        return []
    payload = {'provider': 'ddg_html', 'body': str(html), 'source': str(source)}
    if max_results is not None:
        payload['max_results'] = int(max_results)
    return _rb.call('parse-provider', payload)


def _parse_ddg_html(resp):
    """Use the same parser for HTTP and browser-provided search evidence."""
    return parse_ddg_html_text(resp.text)


def _build_ddg_api_parser(query):
    """Build a DDG Instant-Answer JSON parser closed over ``query``."""
    def _parse(resp):
        body = json.dumps(resp.json(), ensure_ascii=False)
        return _rb.call(
            'parse-provider',
            {'provider': 'ddg_api', 'query': str(query or ''), 'body': body, 'max_results': 100},
        )
    return _parse


def search_ddg_html(query, max_results=6, freshness=''):
    """Scrape DDG lite HTML. Returns list of {title, snippet, url, source}."""
    params = {'q': query}
    freshness_map = {'day': 'd', 'week': 'w', 'month': 'm', 'year': 'y'}
    if freshness and freshness in freshness_map:
        params['df'] = freshness_map[freshness]
    return http_search_get(
        name='DDG-HTML',
        url='https://html.duckduckgo.com/html/',
        params=params,
        query=query,
        parser=_parse_ddg_html,
        request_get=_search_http2_get,
        alternate_urls=('https://lite.duckduckgo.com/lite/',),
        max_results=max_results,
        on_ratelimit_retry=True,
    )


def search_ddg_api(query, max_results=4, freshness=''):
    """Query DDG Instant Answer API for definitions/abstracts."""
    return http_search_get(
        name='DDG-API',
        url='https://api.duckduckgo.com/',
        params={'q': query, 'format': 'json', 'no_html': '1', 'skip_disambig': '1'},
        query=query,
        parser=_build_ddg_api_parser(query),
        max_results=max_results,
        timeout=10,
    )
