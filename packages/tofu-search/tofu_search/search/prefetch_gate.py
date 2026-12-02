"""tofu_search.search.prefetch_gate — Fail-open pre-fetch relevance gate.

Authoritative implementation lives in ``rust/src/quality.rs``.
"""

from __future__ import annotations

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.lexical import subject_terms
from tofu_search.lexical import tokenize as _tokenize
from tofu_search.log import get_logger

logger = get_logger(__name__)

__all__ = ['should_fetch_result', 'partition_fetchable']


def query_terms(query: str) -> set[str]:
    """Meaningful subject terms in the shared BM25 token space (no operators)."""
    return subject_terms(query)


def result_terms(result: dict) -> set[str]:
    """Tokenize a result's title + snippet into the same term space as the query."""
    title = result.get('title') or ''
    snippet = result.get('snippet') or ''
    return set(_tokenize(f'{title} {snippet}'))


def should_fetch_result(result: dict, q_terms: set[str]) -> bool:
    """Decide whether a single result is worth fetching (lexical overlap > 0)."""
    if not q_terms:
        return True
    return bool(_rb.call('quality', {
        'action': 'should_fetch_result',
        'query_terms': sorted(q_terms),
        'title': str(result.get('title') or ''),
        'snippet': str(result.get('snippet') or ''),
    }))


def partition_fetchable(query: str, results: list[dict], *,
                        min_query_terms: int = 2,
                        min_fetch: int = 3) -> tuple[list[dict], list[dict]]:
    """Split a batch of fresh engine results into (to_fetch, skipped)."""
    if not results:
        return [], []
    out = _rb.call('quality', {
        'action': 'partition_fetchable',
        'query': query or '',
        'min_query_terms': int(min_query_terms),
        'min_fetch': int(min_fetch),
        'results': [
            {'title': str(r.get('title') or ''), 'snippet': str(r.get('snippet') or '')}
            for r in results
        ],
    })
    to_fetch = [results[idx] for idx in out['to_fetch']]
    skipped = [results[idx] for idx in out['skipped']]
    if skipped:
        logger.info('[PrefetchGate] skipped %d/%d off-topic result(s) (0 query-term '
                    'overlap, beyond recall floor=%d) query=%r — e.g. %s',
                    len(skipped), len(results), min_fetch, query[:60],
                    ', '.join(r.get('url', '')[:60] for r in skipped[:3]))
    return to_fetch, skipped
