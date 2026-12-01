"""URL and content deduplication for search results.

Authoritative URL canonicalization, shingling, and similarity grouping live in
``rust/src/urlkey.rs`` and ``rust/src/dedup.rs``.
"""

from __future__ import annotations

import functools
import importlib

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.log import get_logger

logger = get_logger(__name__)
_native = importlib.import_module('tofu_search._native_kernels').native

__all__ = ['canonical_url_key', 'group_by_content', 'attach_similar_snippets',
           'dedup_by_content', 'dedup_by_full_content']


def canonical_url_key(url: str) -> str:
    """Return a conservative canonical key for cross-engine URL deduplication."""
    if not url:
        return ''
    return _rb.call('dedup', {'action': 'canonical_url_key', 'url': str(url)})


def _text_to_shingles(text: str) -> set[str]:
    return set(_rb.call('dedup', {'action': 'text_shingles', 'text': text or ''}))


def _full_text_shingles(text: str) -> set[str]:
    return set(_rb.call('dedup', {'action': 'full_text_shingles', 'text': text or ''}))


def _group_indices(texts: list[str], threshold: float) -> list[list[int]]:
    return _rb.call('dedup', {
        'action': 'group_indices',
        'texts': [t or '' for t in texts],
        'threshold': float(threshold),
    })


def _full_content_duplicates(texts: list[str], threshold: float) -> list[int | None]:
    return _rb.call('dedup', {
        'action': 'full_content_duplicates',
        'texts': [t or '' for t in texts],
        'threshold': float(threshold),
    })


def group_by_content(results: list[dict], threshold: float = 0.45) -> list[list[dict]]:
    """Group title/snippet overlap, preserving every original candidate."""
    texts = [f"{(r.get('title') or '').strip()} {(r.get('snippet') or '').strip()}"
             for r in results]
    return [[results[index] for index in group]
            for group in _group_indices(texts, threshold)]


def dedup_by_content(results: list[dict], threshold: float = 0.45) -> list[dict]:
    """Keep each snippet group's first listing (legacy lossy helper)."""
    if len(results) <= 1:
        return results
    keep = [group[0] for group in group_by_content(results, threshold)]
    removed = len(results) - len(keep)
    if removed:
        logger.info('[ContentDedup] %d->%d results (removed %d near-duplicates, threshold=%.2f)',
                    len(results), len(keep), removed, threshold)
    return keep


def attach_similar_snippets(results: list[dict], groups: list[list[dict]],
                            max_candidates: int, excluded_urls=()) -> None:
    """Attach observed discovery listings within one shared identity allowance."""
    by_url = {row['url']: group for group in groups for row in group}
    seen = {row['url'] for row in results} | set(excluded_urls)
    for result in results:
        result.pop('similar_snippets', None)
        result.pop('similar_snippets_omitted', None)
        seen.update(result.get('duplicate_urls') or [])
    pending, claimed = [], set()
    for result in results:
        group = by_url.get(result['url'])
        if group is None or id(group) in claimed:
            continue
        claimed.add(id(group))
        pending.append((result, [row for row in group if row['url'] not in seen]))
    remaining = max(0, max_candidates)
    for index in range(max((len(rows) for _, rows in pending), default=0)):
        if not remaining:
            break
        for result, rows in pending:
            if index >= len(rows) or rows[index]['url'] in seen:
                continue
            row = rows[index]
            related = {key: row[key] for key in
                       ('url', 'title', 'snippet', 'source', 'source_rank', 'relevance') if key in row}
            result.setdefault('similar_snippets', []).append(related)
            seen.add(row['url'])
            remaining -= 1
            if not remaining:
                break
    for result, rows in pending:
        omitted = sum(row['url'] not in seen for row in rows)
        if omitted:
            result['similar_snippets_omitted'] = omitted


def _merge_duplicate_evidence(kept: dict, duplicate: dict) -> None:
    sources = []
    for result in (kept, duplicate):
        for source in result.get('sources') or [result.get('source')]:
            if source and source not in sources:
                sources.append(source)
    if sources:
        kept['sources'] = sources
        kept['engine_count'] = max(
            len(sources), kept.get('engine_count', 1), duplicate.get('engine_count', 1))
    duplicate_url = duplicate.get('url')
    if duplicate_url and duplicate_url != kept.get('url'):
        urls = kept.setdefault('duplicate_urls', [])
        if duplicate_url not in urls:
            urls.append(duplicate_url)


def dedup_by_full_content(results: list[dict], threshold: float = 0.78) -> list[dict]:
    """Remove fetched mirrors/syndicated copies before LLM filtering and output."""
    if len(results) <= 1:
        return results
    decisions = _full_content_duplicates(
        [r.get('full_content') or '' for r in results], threshold)
    kept: list[dict] = []
    removed = 0
    for result, duplicate_of in zip(results, decisions, strict=True):
        if duplicate_of is None:
            kept.append(result)
        else:
            removed += 1
            _merge_duplicate_evidence(kept[duplicate_of], result)
    if removed:
        logger.info('[FullContentDedup] %d->%d results (removed %d mirrors, threshold=%.2f)',
                    len(results), len(kept), removed, threshold)
    return kept


PYTHON_KERNELS = {
    '_group_indices': _group_indices,
    '_full_content_duplicates': _full_content_duplicates,
    '_text_to_shingles': _text_to_shingles,
    '_full_text_shingles': _full_text_shingles,
    'canonical_url_key': canonical_url_key,
}
if _native is not None:
    _group_indices = _native.group_indices
    _full_content_duplicates = _native.full_content_duplicates

    @functools.wraps(canonical_url_key)
    def canonical_url_key(url: str) -> str:
        if type(url) is str or url is None:
            try:
                return _native.canonical_url_key(url)
            except UnicodeEncodeError:
                pass
        return PYTHON_KERNELS['canonical_url_key'](url)
