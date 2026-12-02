"""Body-evidence BM25 and reciprocal-rank fusion for snippet-only candidates.

Authoritative BM25 scoring, text assembly, and domain/entity diversification
live in ``rust/src/bm25.rs`` and ``rust/src/rerank.rs``.
"""

from __future__ import annotations

import functools
import importlib
import math
import threading
import time

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.lexical import query_subject
from tofu_search.lexical import tokenize as _tokenize
from tofu_search.log import get_logger
from tofu_search.search.authority import (
    AUTHORITY_BOOST,
    brand_tokens,
    classify_authority,
    host_brand_labels,
)

logger = get_logger(__name__)
_native = importlib.import_module('tofu_search._native_kernels').native

_native_missing_lock = threading.Lock()
_native_missing_warned: set[str] = set()


def _native_kernel(name: str):
    """Return a native kernel method, or ``None`` when this build predates it."""
    if _native is None:
        return None
    method = getattr(_native, name, None)
    if method is not None:
        return method
    with _native_missing_lock:
        first = name not in _native_missing_warned
        if first:
            _native_missing_warned.add(name)
    if first:
        logger.warning(
            '[Rerank] native kernel %s unavailable; using Python fallback', name)
    return None


__all__ = ['rerank_by_bm25', 'rerank_by_scores', 'build_scoring_texts']

BM25_K1 = 1.5
BM25_B = 0.75
_MAX_RERANK_CHARS = 8_000
RRF_RANK_OFFSET = 60
RRF_WEIGHT = 8.0
CONTENT_AVAILABLE_BOOST = 0.25


def _build_doc_text(r: dict, query: str) -> str:
    """Build rankable text from a search result dict."""
    return _rb.call('rerank', {
        'action': 'build_doc_text',
        'full_content': r.get('full_content') or None,
        'title': r.get('title') or None,
        'snippet': r.get('snippet') or None,
        'query': query or '',
    })


def _domain_key(url: str) -> str:
    return _rb.call('rerank', {'action': 'domain_key', 'url': url or ''})


def _diversify_by_entity(
    query: str, scored: list[tuple[float, int, dict]], top_k: int,
) -> list[dict] | None:
    out = _rb.call('rerank', {
        'action': 'diversify_by_entity',
        'query': query or '',
        'scores': [float(row[0]) for row in scored],
        'urls': [str(row[2].get('url') or '') for row in scored],
        'top_k': int(top_k),
    })
    status = out.get('status')
    if status == 'ranks':
        return [scored[rank][2] for rank in out['indices']]
    if status == 'no_diversify':
        return None
    # Non-ASCII IDNA host fallback using authority.host_brand_labels (which punycodes)
    entity_tokens = brand_tokens(query)
    if not entity_tokens:
        return None
    present: dict[str, list[tuple[float, int, dict]]] = {}
    for row in scored:
        if row[0] <= 0:
            continue
        for ent in host_brand_labels(row[2].get('url') or '') & entity_tokens:
            present.setdefault(ent, []).append(row)
    if len(present) < 2:
        return None
    chosen: list[dict] = []
    seen_ids: set[int] = set()
    for ent in sorted(present, key=lambda e: -present[e][0][0]):
        best = present[ent][0]
        if best[1] not in seen_ids:
            chosen.append(best[2])
            seen_ids.add(best[1])
        if len(chosen) >= top_k:
            return chosen
    for _score, idx, res in scored:
        if idx not in seen_ids:
            chosen.append(res)
            seen_ids.add(idx)
        if len(chosen) >= top_k:
            break
    return chosen


def _diversify_by_domain(
    query: str, scored: list[tuple[float, int, dict]], top_k: int,
    max_per_domain: int = 2,
) -> list[dict]:
    ranks = _rb.call('rerank', {
        'action': 'diversify_by_domain',
        'query': query or '',
        'scores': [float(row[0]) for row in scored],
        'urls': [str(row[2].get('url') or '') for row in scored],
        'top_k': int(top_k),
        'max_per_domain': int(max_per_domain),
    })
    return [scored[rank][2] for rank in ranks]


def build_scoring_texts(query: str, results: list[dict]) -> list[str]:
    """Keep source text literal; use the evaluated metadata representation."""
    return _rb.call('rerank', {
        'action': 'build_scoring_texts',
        'query': query or '',
        'rows': [
            {
                'full_content': row.get('full_content') or None,
                'title': row.get('title') or None,
                'snippet': row.get('snippet') or None,
            }
            for row in results
        ],
    })


def _bm25_scores(query_terms: list[str], doc_texts: list[str]) -> list[float]:
    """BM25 per document; terms are summed in the given order (bit-stable)."""
    return _rb.call('rerank', {
        'action': 'bm25_scores',
        'query_terms': list(query_terms),
        'doc_texts': [t or '' for t in doc_texts],
    })


def rerank_by_bm25(query: str, results: list[dict], top_k: int) -> list[dict]:
    """Rank with the default lexical policy and its evidence-gated priors."""
    return _rank_candidates(query, results, top_k)


def rerank_by_scores(query: str, results: list[dict], top_k: int,
                     scores: list[float]) -> list[dict]:
    """Apply optional relevance scores through the same prior/diversity owner."""
    if (len(scores) != len(results)
            or any(type(value) not in (int, float) or not math.isfinite(value) for value in scores)):
        raise ValueError('Expected one finite relevance score per candidate')
    return _rank_candidates(query, results, top_k, semantic_scores=scores)


PYTHON_KERNELS = {
    '_bm25_scores': _bm25_scores,
    '_build_doc_text': _build_doc_text,
    '_diversify_by_entity': _diversify_by_entity,
    '_domain_key': _domain_key,
    '_diversify_by_domain': _diversify_by_domain,
    'build_scoring_texts': build_scoring_texts,
}
if _native is not None:
    _bm25_scores = _native_kernel('bm25_scores')
    if _bm25_scores is None:
        _bm25_scores = PYTHON_KERNELS['_bm25_scores']

    @functools.wraps(PYTHON_KERNELS['_build_doc_text'])
    def _build_doc_text(r: dict, query: str) -> str:
        fields = (r.get('full_content'), r.get('title'), r.get('snippet'))
        if type(query) is str and all(type(value) in (str, type(None)) for value in fields):
            native_fn = _native_kernel('build_doc_text')
            if native_fn is not None:
                try:
                    return native_fn(*fields, query)
                except UnicodeEncodeError:
                    pass
        return PYTHON_KERNELS['_build_doc_text'](r, query)

    @functools.wraps(PYTHON_KERNELS['_diversify_by_entity'])
    def _diversify_by_entity(
        query: str, scored: list[tuple[float, int, dict]], top_k: int,
    ) -> list[dict] | None:
        if type(query) is str and type(top_k) is int:
            native_fn = _native_kernel('diversify_by_entity')
            if native_fn is not None:
                try:
                    scores = [row[0] for row in scored]
                    urls = []
                    for _score, _idx, result in scored:
                        url = result.get('url') or ''
                        if type(url) is not str:
                            raise TypeError
                        urls.append(url)
                    deferred, ranks = native_fn(query, scores, urls, top_k)
                    if not deferred:
                        return None if ranks is None else [scored[rank][2] for rank in ranks]
                except (UnicodeEncodeError, OverflowError, TypeError):
                    pass
        return PYTHON_KERNELS['_diversify_by_entity'](query, scored, top_k)

    @functools.wraps(PYTHON_KERNELS['_domain_key'])
    def _domain_key(url: str) -> str:
        if type(url) is str:
            native_fn = _native_kernel('domain_key')
            if native_fn is not None:
                try:
                    return native_fn(url)
                except UnicodeEncodeError:
                    pass
        return PYTHON_KERNELS['_domain_key'](url)

    @functools.wraps(PYTHON_KERNELS['_diversify_by_domain'])
    def _diversify_by_domain(
        query: str, scored: list[tuple[float, int, dict]], top_k: int,
        max_per_domain: int = 2,
    ) -> list[dict]:
        if (type(query) in (str, type(None)) and type(top_k) is int
                and type(max_per_domain) is int):
            native_fn = _native_kernel('diversify_by_domain')
            if native_fn is not None:
                try:
                    scores = [row[0] for row in scored]
                    urls = []
                    for _score, _idx, result in scored:
                        url = result.get('url') or ''
                        if type(url) is not str:
                            raise TypeError
                        urls.append(url)
                    ranks = native_fn(query, scores, urls, top_k, max_per_domain)
                    return [scored[rank][2] for rank in ranks]
                except (UnicodeEncodeError, OverflowError, TypeError):
                    pass
        return PYTHON_KERNELS['_diversify_by_domain'](query, scored, top_k, max_per_domain)

    @functools.wraps(PYTHON_KERNELS['build_scoring_texts'])
    def build_scoring_texts(query: str, results: list[dict]) -> list[str]:
        if type(query) is str:
            native_fn = _native_kernel('build_scoring_texts')
            if native_fn is not None:
                try:
                    rows = []
                    for row in results:
                        fields = (row.get('full_content'), row.get('title'), row.get('snippet'))
                        if not all(type(value) in (str, type(None)) for value in fields):
                            raise TypeError
                        rows.append((fields[0] if fields[0] else None, fields[1], fields[2]))
                    return native_fn(query, rows)
                except (UnicodeEncodeError, TypeError):
                    pass
        return PYTHON_KERNELS['build_scoring_texts'](query, results)


def _rank_candidates(query: str, results: list[dict], top_k: int, *,
                     semantic_scores: list[float] | None = None) -> list[dict]:
    """Rank body evidence with BM25; fuse native and local snippet ranks."""
    if not results or top_k <= 0:
        return []
    t0 = time.time()
    subject = query_subject(query)
    query_tokens = _tokenize(subject)
    if not query_tokens:
        return results[:top_k]

    query_terms = set(query_tokens)
    fuse_snippet_ranks = (not any(result.get('full_content') for result in results)
                          and any(result.get('rrf_score') for result in results))

    doc_texts = [_build_doc_text(r, query) for r in results]
    bm25 = _bm25_scores(list(query_terms), doc_texts)

    scored = []
    native_eligible = set()
    for i, (result, score) in enumerate(zip(results, bm25, strict=True)):
        if score > 0:
            native_eligible.add(i)
        if semantic_scores is not None:
            score = semantic_scores[i]
        elif score > 0:
            tier = classify_authority(result.get('url') or '', subject)
            prior = AUTHORITY_BOOST.get(tier, 0.0)
            score += max(-score / 2, min(prior, score))
            if not fuse_snippet_ranks:
                score += float(result.get('rrf_score') or 0.0) * RRF_WEIGHT
                engine_count = max(1, int(result.get('engine_count') or 1))
                score += min(0.9, math.log2(engine_count) * 0.3)
            if result.get('full_content'):
                score += CONTENT_AVAILABLE_BOOST
        scored.append((score, i, result))

    scored.sort(key=lambda x: (-x[0], x[1]))

    if semantic_scores is not None:
        fuse_snippet_ranks = fuse_snippet_ranks and any(
            index in native_eligible and row.get('rrf_score')
            for index, row in enumerate(results))
    if fuse_snippet_ranks:
        lexical_positions = {index: rank for rank, (_, index, _) in enumerate(scored, 1)}
        scored = [
            ((float(result.get('rrf_score') or 0.0) if index in native_eligible else 0.0)
             + 1.0 / (RRF_RANK_OFFSET + rank)
             if semantic_scores is not None or score > 0 else 0.0, index, result)
            for rank, (score, index, result) in enumerate(scored, 1)
        ]
        scored.sort(key=lambda x: (-x[0], lexical_positions[x[1]], x[1]))

    diversified = _diversify_by_entity(subject, scored, top_k)
    selected = diversified if diversified is not None else _diversify_by_domain(query, scored, top_k)
    elapsed = time.time() - t0
    scores_str = ', '.join(f'#{item[1]}:{item[0]:.3f}' for item in scored[:top_k])
    logger.info('[Rerank] %s %d->%d results in %.1fms. div=%s Top-%d (idx:score): %s  query=%r',
                ('local-model' if semantic_scores is not None else 'BM25')
                + ('+RRF' if fuse_snippet_ranks else ''),
                len(results), top_k, elapsed * 1000, diversified is not None,
                top_k, scores_str, query[:60])
    return selected
