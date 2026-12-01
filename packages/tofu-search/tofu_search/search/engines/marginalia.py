"""tofu_search/search/engines/marginalia.py — Marginalia search (JSON API v2).

Marginalia (https://marginalia-search.com) runs its own independent crawler
focused on small, text-heavy, non-commercial sites. It surfaces long-tail and
old-web pages that Google/Bing/Brave bury under SEO-optimised content, making
it a high-diversity complement to the mainstream engines.

Uses the JSON API at ``https://api2.marginalia-search.com/search`` with the
``API-Key`` header (defaults to the shared ``public`` key, or override via
``TOFU_SEARCH_MARGINALIA_API_KEY``). The legacy ``api.marginalia.nu`` host is
retired and stalls until read timeout.
"""

import os

from tofu_search.log import get_logger
from tofu_search.search._common import HEADERS, clean_text, http_search_get

logger = get_logger(__name__)

__all__ = ['search_marginalia']

# Shared public key — no signup. Heavily rate-limited; set
# TOFU_SEARCH_MARGINALIA_API_KEY for a personal key.
_MARGINALIA_KEY = 'public'
_MARGINALIA_ENDPOINT = 'https://api2.marginalia-search.com/search'


def _marginalia_api_key():
    return os.environ.get('TOFU_SEARCH_MARGINALIA_API_KEY', '').strip() or _MARGINALIA_KEY


def _parse_marginalia(resp):
    """Parse Marginalia JSON API response into result dicts."""
    data = resp.json()
    results = []
    for item in data.get('results', []):
        url = item.get('url', '')
        title = item.get('title', '')
        if not url or not title or not url.startswith('http'):
            continue
        results.append({
            'title': clean_text(title)[:200],
            'snippet': clean_text(item.get('description', ''))[:500],
            'url': url,
            'source': 'Marginalia',
        })
    return results


def search_marginalia(query, max_results=6, freshness=''):
    """Query the Marginalia v2 JSON API.

    ``freshness`` is accepted for signature uniformity but ignored — Marginalia
    exposes no time-range filter.
    """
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
