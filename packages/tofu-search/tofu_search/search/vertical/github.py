"""GitHub / Code vertical — GitHub repos, crates.io, and Stack Overflow (Rust parsers)."""

import base64
import json
import os
import re
from importlib import import_module

import requests

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.search.vertical.base import _FETCH_FAILED, _HEADERS, logger

base = import_module('tofu_search.search.vertical.base')

TYPE = 'github'
DOMAIN = 'code'

_EXPLICIT_RE = re.compile(
    r'^(?:github[:\s]+|gh[:\s]+)([a-zA-Z0-9_.-]+/[a-zA-Z0-9_.-]+)',
    re.IGNORECASE,
)
_CRATES_RE = re.compile(r'^(?:crates?|cargo)[:\s]+([a-zA-Z0-9_-]+)$', re.IGNORECASE)
_BARE_RE = re.compile(r'^([a-zA-Z][a-zA-Z0-9_-]+)/([a-zA-Z][a-zA-Z0-9_.-]+)$')
_FILE_EXTS = (
    '.py', '.js', '.ts', '.go', '.rs', '.rb', '.java', '.c', '.h',
    '.txt', '.md', '.yml', '.yaml', '.toml', '.cfg', '.sh', '.css', '.html',
)
_API_UA = 'TofuSearch/0.12 (+https://github.com/tofu-search)'


def _gh_headers():
    headers = {**_HEADERS, 'User-Agent': _API_UA, 'Accept': 'application/vnd.github.v3+json'}
    token = (os.environ.get('GITHUB_TOKEN') or os.environ.get('GH_TOKEN') or '').strip()
    if token:
        headers['Authorization'] = f'Bearer {token}'
    return headers


def detect(q):
    """Detect a GitHub repo or crates.io package identifier."""
    m = _EXPLICIT_RE.match(q)
    if m:
        return (TYPE, m.group(1), {})
    m = _CRATES_RE.match(q)
    if m:
        return (TYPE, m.group(1), {'registry': 'crates'})
    m = _BARE_RE.match(q)
    if m and not any(m.group(2).endswith(ext) for ext in _FILE_EXTS):
        return (TYPE, q, {})
    return None


def _search_crate(crate_name):
    d = base._fetch_json(
        f'https://crates.io/api/v1/crates/{crate_name}',
        headers={'User-Agent': _API_UA, 'Accept': 'application/json'},
        label='crates.io',
    )
    if d is _FETCH_FAILED or not isinstance(d, dict):
        return None
    return _rb.call(
        'parse-vertical',
        {
            'kind': 'crates',
            'identifier': str(crate_name),
            'body': json.dumps(d, ensure_ascii=False),
        },
    )


def _search_code_free_text(query):
    """Search GitHub repositories and Stack Overflow Q&A for free-text dev queries."""
    items = []
    parts = [f'## Developer Search: "{query}"', '']

    gh_data = base._fetch_json(
        'https://api.github.com/search/repositories',
        params={'q': query, 'sort': 'stars', 'order': 'desc', 'per_page': '6'},
        headers=_gh_headers(),
        label='GitHub Search',
    )
    if gh_data is not _FETCH_FAILED and isinstance(gh_data, dict):
        gh_items = _rb.call(
            'parse-vertical',
            {'kind': 'github_search', 'body': json.dumps(gh_data, ensure_ascii=False), 'max_results': 6},
        )
        if gh_items:
            parts.append('### Top GitHub Repositories')
            for it in gh_items:
                parts.append(f"- **{it['title']}** — {it['snippet'][:180]}\n  {it['url']}")
            items.extend(gh_items)

    so_data = base._fetch_json(
        'https://api.stackexchange.com/2.3/search/advanced',
        params={
            'q': query,
            'site': 'stackoverflow',
            'order': 'desc',
            'sort': 'relevance',
            'pagesize': '6',
        },
        headers={'User-Agent': _API_UA, 'Accept': 'application/json'},
        label='Stack Overflow Search',
    )
    if so_data is not _FETCH_FAILED and isinstance(so_data, dict):
        so_items = _rb.call(
            'parse-vertical',
            {
                'kind': 'stackoverflow_search',
                'body': json.dumps(so_data, ensure_ascii=False),
                'max_results': 6,
            },
        )
        if so_items:
            parts.append('\n### Stack Overflow Questions')
            for it in so_items:
                parts.append(f"- **{it['title']}** ({it['snippet']})\n  {it['url']}")
            items.extend(so_items)

    if not items:
        return None
    return {
        'domain': DOMAIN,
        'type': TYPE,
        'identifier': query,
        'content': '\n'.join(parts),
        'source': 'GitHub + Stack Overflow',
        'items': items,
    }


def search(identifier, params):
    """Look up a GitHub repository, crates.io crate, or free-text dev query."""
    params = params or {}
    if params.get('registry') == 'crates':
        return _search_crate(identifier)
    if params.get('mode') == 'search':
        return _search_code_free_text(identifier)
    try:
        d = base._fetch_json(
            f'https://api.github.com/repos/{identifier}',
            headers=_gh_headers(),
            label='GitHub',
        )
        if d is _FETCH_FAILED:
            return None

        readme = None
        try:
            r2 = base.http_get(
                f'https://api.github.com/repos/{identifier}/readme',
                headers=_gh_headers(),
                timeout=8,
            )
            if r2.ok:
                decoded = base64.b64decode(r2.json().get('content', '')).decode(
                    'utf-8', errors='replace',
                )
                if decoded:
                    readme = decoded
        except (requests.RequestException, ValueError) as e:
            logger.debug('[Vertical] GitHub README fetch skipped for %s: %s', identifier, e)

        payload = {
            'kind': 'github_repo',
            'identifier': str(identifier),
            'body': json.dumps(d, ensure_ascii=False),
        }
        if readme:
            payload['readme'] = readme
        return _rb.call('parse-vertical', payload)
    except Exception as e:
        logger.warning('[Vertical] GitHub lookup failed for %s: %s', identifier, e)
        return None
