"""arXiv vertical — paper metadata via the arXiv Atom API (Rust query builder & XML parser)."""

import re
import time
from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.search.vertical.base import _HEADERS, _TIMEOUT, logger

base = import_module('tofu_search.search.vertical.base')

TYPE = 'arxiv'
DOMAIN = 'academic'

_MODERN_RE = re.compile(r'(?:^|arxiv[:\s]+)(\d{4}\.\d{4,5}(?:v\d+)?)', re.IGNORECASE)
_LEGACY_RE = re.compile(
    r'(?:^|arxiv[:\s]+)([a-z-]+(?:\.[A-Z]{2})?/\d{7}(?:v\d+)?)',
    re.IGNORECASE,
)

_SEARCH_RETRIES = 3
_SEARCH_RETRY_SLEEP = 3.0


def detect(q):
    """Detect a modern or legacy arXiv identifier in the query."""
    m = _MODERN_RE.search(q)
    if m:
        return (TYPE, m.group(1), {})
    m = _LEGACY_RE.search(q)
    if m:
        return (TYPE, m.group(1), {})
    return None


def _to_term_list(terms):
    if terms is None:
        return []
    if isinstance(terms, str):
        return [terms]
    return [str(t or '') for t in terms]


def sanitize_terms(terms):
    """Return ``terms`` with parser-breaking characters removed via Rust ``query-plan``."""
    return _rb.call('query-plan', {'action': 'arxiv_sanitize_terms', 'terms': _to_term_list(terms)})


def build_query(identity_terms, domain_terms=None, *, field='ti'):
    """Build an arXiv ``search_query`` string via Rust ``query-plan``; returns ``(query, mode)``."""
    out = _rb.call(
        'query-plan',
        {
            'action': 'arxiv_build_query',
            'identity_terms': _to_term_list(identity_terms),
            'domain_terms': _to_term_list(domain_terms),
            'field': str(field or 'ti'),
        },
    )
    return out['query'], out['mode']


def search_by_query(identity_terms, domain_terms=None, *, field='ti', max_results=5):
    """Find arXiv papers near a set of terms. Returns a structured result envelope."""
    query, mode = build_query(identity_terms, domain_terms, field=field)
    envelope = {
        'ok': False,
        'query': query,
        'mode': mode,
        'papers': [],
        'outcome': 'unusable_query',
        'error': '',
    }
    if mode == 'empty':
        logger.warning(
            '[Vertical] arXiv query unusable after sanitization (identity=%r domain=%r)',
            identity_terms,
            domain_terms,
        )
        return envelope

    n = max(1, min(int(max_results or 5), 50))
    entries = None
    attempt = 0
    for attempt in range(1, _SEARCH_RETRIES + 1):
        try:
            resp = base.http_get(
                'https://export.arxiv.org/api/query',
                params={
                    'search_query': query,
                    'start': '0',
                    'max_results': str(n),
                    'sortBy': 'relevance',
                    'sortOrder': 'descending',
                },
                headers=_HEADERS,
                timeout=_TIMEOUT,
            )
            if not resp.ok:
                envelope.update(outcome='request_failed', error=f'HTTP {resp.status_code}')
                logger.warning(
                    '[Vertical] arXiv query HTTP %s for %r (attempt %d/%d)',
                    resp.status_code,
                    query,
                    attempt,
                    _SEARCH_RETRIES,
                )
            else:
                entries = _rb.call('parse-vertical', {'kind': 'arxiv', 'body': resp.text})
                envelope['error'] = ''
                break
        except Exception as e:
            envelope.update(outcome='request_failed', error=f'{type(e).__name__}: {e}')
            logger.warning(
                '[Vertical] arXiv query failed for %r (attempt %d/%d): %s',
                query,
                attempt,
                _SEARCH_RETRIES,
                e,
            )
        if attempt < _SEARCH_RETRIES:
            time.sleep(_SEARCH_RETRY_SLEEP * attempt)

    if entries is None:
        return envelope
    if attempt > 1:
        logger.info('[Vertical] arXiv query %r recovered on attempt %d', query, attempt)

    papers = [p for p in entries if p.get('arxiv_id')]
    envelope.update(ok=True, papers=papers, outcome='hits' if papers else 'no_matches')
    logger.info(
        '[Vertical] arXiv query %r (%s) → %d paper(s) [%s]',
        query,
        mode,
        len(papers),
        envelope['outcome'],
    )
    return envelope


def _openalex_arxiv_fallback(identifier):
    """Fallback paper lookup via OpenAlex when export.arxiv.org fails/429s."""
    from tofu_search._native_kernels import format_openalex_work

    clean_id = re.sub(r'v\d+$', '', identifier or '').strip()
    if not clean_id:
        return None
    try:
        resp = base.http_get(
            f'https://api.openalex.org/works/https://doi.org/10.48550/arXiv.{clean_id}',
            headers={
                'User-Agent': 'TofuSearch/0.12 (+https://github.com/tofu-search)',
                'Accept': 'application/json',
            },
            timeout=_TIMEOUT,
        )
        if not resp.ok:
            return None
        content = format_openalex_work(resp.text)
        if not content:
            return None
        return {
            'domain': DOMAIN,
            'type': TYPE,
            'identifier': identifier,
            'content': content,
            'source': 'OpenAlex (arXiv fallback)',
        }
    except Exception as e:
        logger.debug('[Vertical] OpenAlex arXiv fallback failed for %s: %s', identifier, e)
        return None


def search(identifier, params):
    """Query arXiv API for paper details (with OpenAlex fallback on failure)."""
    try:
        resp = base.http_get(
            'https://export.arxiv.org/api/query',
            params={'id_list': identifier, 'max_results': '1'},
            headers=_HEADERS,
            timeout=_TIMEOUT,
        )
        if not resp.ok:
            return _openalex_arxiv_fallback(identifier)
        content = _rb.call(
            'parse-vertical',
            {'kind': 'arxiv_markdown', 'identifier': str(identifier), 'body': resp.text},
        )
        if not content:
            return _openalex_arxiv_fallback(identifier)
        return {
            'domain': DOMAIN,
            'type': TYPE,
            'identifier': identifier,
            'content': content,
            'source': 'arXiv',
        }
    except Exception as e:
        logger.warning('[Vertical] arXiv lookup failed for %s: %s', identifier, e)
        return _openalex_arxiv_fallback(identifier)
