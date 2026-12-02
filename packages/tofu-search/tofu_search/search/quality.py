"""Search observation quality, separate from fetch admission and ranking.

Authoritative implementation lives in ``rust/src/quality.rs`` and
``rust/src/query_plan.rs``.
"""

from __future__ import annotations

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.search.prefetch_gate import query_terms as query_terms
from tofu_search.search.prefetch_gate import result_terms as result_terms

_LINKS_HEADER = '--- Page Links ---'


def site_scopes(query):
    """Only unambiguous standalone site operators constrain result URLs."""
    rows = _rb.call('quality', {'action': 'site_scopes', 'query': query or ''})
    return [(bool(item['excluded']), str(item['scope'])) for item in rows]


def matches_site_constraints(url, scopes):
    if not scopes:
        return True
    return bool(_rb.call('quality', {
        'action': 'matches_site_constraints',
        'url': str(url or ''),
        'scopes': [{'excluded': bool(ex), 'scope': str(sc)} for ex, sc in scopes],
    }))


def fetched_body(result):
    """Full fetched BODY, excluding the extractor's appended link inventory."""
    return (result.get('full_content') or '').split(_LINKS_HEADER, 1)[0].strip()


def query_identifiers(query):
    """Structured query tokens whose total absence marks a SERP unrelated."""
    return _rb.call('quality', {'action': 'query_identifiers', 'query': query or ''})


def unrelated_serp_evidence(query, results):
    """Evidence that a whole engine batch shares no distinctive query token."""
    rows = [
        {
            'title': str(row.get('title') or ''),
            'snippet': str(row.get('snippet') or ''),
            'url': str(row.get('url') or ''),
            'full_content': str(row.get('full_content') or ''),
            'source': str(row.get('source') or ''),
        }
        for row in (results or ()) if isinstance(row, dict)
    ]
    if not rows:
        return None
    return _rb.call('quality', {
        'action': 'unrelated_serp',
        'query': query or '',
        'results': rows,
    })


def classify_relevance(result, query):
    """Return explainable lexical observations, never semantic judgments."""
    ev = _rb.call('quality', {
        'action': 'classify',
        'query': query or '',
        'result': {
            'title': str(result.get('title') or ''),
            'snippet': str(result.get('snippet') or ''),
            'url': str(result.get('url') or ''),
            'full_content': str(result.get('full_content') or ''),
            'source': str(result.get('source') or ''),
        },
    })
    ev.pop('is_established', None)
    return ev


def is_established_evidence(result):
    """Whether an annotated result may be delivered as evidence, not a candidate."""
    status = result.get('relevance') or ''
    if status not in ('weak_match', 'unverified'):
        return True
    evidence = result.get('relevance_evidence') or {}
    return bool(_rb.call('quality', {
        'action': 'is_established_evidence',
        'status': str(status),
        'query': str(evidence.get('query') or ''),
        'full_content': str(result.get('full_content') or ''),
        'cross_language': bool(evidence.get('cross_language')),
    }))


def annotate_relevance(result, query):
    """Mutate and return the same result; safe to repeat after fetching."""
    evidence = classify_relevance(result, query)
    evidence['provider'] = str(result.get('source') or '')
    evidence['query'] = str(query or '')
    result['relevance'] = evidence['status']
    result['relevance_evidence'] = evidence
    return result
