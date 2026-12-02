"""tofu_search/search/engines/marginalia.py — Marginalia search (JSON API v2, Rust parser)."""

import json
import os

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.log import get_logger
from tofu_search.search._common import HEADERS, http_search_get

logger = get_logger(__name__)

__all__ = ['search_marginalia']

_MARGINALIA_KEY = 'public'
_MARGINALIA_ENDPOINT = 'https://api2.marginalia-search.com/search'


def _marginalia_api_key():
    return os.environ.get('TOFU_SEARCH_MARGINALIA_API_KEY', '').strip() or _MARGINALIA_KEY


def _parse_marginalia(resp):
    """Parse Marginalia JSON API response into result dicts via Rust."""
    body = json.dumps(resp.json(), ensure_ascii=False)
    return _rb.call('parse-provider', {'provider': 'marginalia', 'body': body, 'max_results': 100})


def search_marginalia(query, max_results=6, freshness=''):
    """Query the Marginalia v2 JSON API."""
    headers = {**HEADERS, 'API-Key': _marginalia_api_key(), 'Accept': 'application/json'}
    return http_search_get(
        name='Marginalia',
        url=_MARGINALIA_ENDPOINT,
        params={'query': query, 'count': max_results},
        query=query,
        parser=_parse_marginalia,
        max_results=max_results,
        headers=headers,
        timeout=5,
    )
