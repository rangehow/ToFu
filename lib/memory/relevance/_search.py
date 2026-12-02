"""lib/memory/relevance/_search.py — single-path Rust memory BM25 entrypoints."""

from __future__ import annotations

from collections.abc import Iterable
from typing import Any

from lib.log import get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.contracts import (
    MEMORY_SEARCH_BODY_MAX_CHARS,
    MEMORY_SEARCH_TOP_K_DEFAULT,
    normalize_memory_search,
)
from lib.memory.relevance._tokenize import (
    BM25_B,
    BM25_K1,
    DEFAULT_TOP_K,
    _memory_payload,
    _tokenize,
    _utf8_safe,
)

logger = get_logger(__name__)

try:
    import tofu_memory as _native
except ImportError:
    _native = None

SEARCH_DEFAULT_TOP_K = MEMORY_SEARCH_TOP_K_DEFAULT
_STREAM_BATCH_SIZE = 8


def filter_relevant_memories(
    memories: list[dict[str, Any]],
    query: str,
    top_k: int = DEFAULT_TOP_K,
) -> list[dict[str, Any]]:
    """Filter memories by Rust BM25 relevance to *query*, returning top-K."""
    if not query or not memories:
        return memories
    n = len(memories)
    if n <= top_k:
        return memories

    safe_query = _utf8_safe(query)
    indices: list[int] | None = None
    if _native is not None and isinstance(top_k, int) and isinstance(memories, list):
        try:
            indices = _native.filter_relevant_memories(
                memories, _tokenize(safe_query), top_k, BM25_K1, BM25_B)
        except UnicodeEncodeError:
            indices = None
    if indices is None:
        indices = _rb.call('bm25', {
            'action': 'filter_relevant_memories',
            'memories': [_memory_payload(m, include_body=False) for m in memories],
            'query': safe_query,
            'top_k': int(top_k),
            'k1': BM25_K1,
            'b': BM25_B,
        })
    if indices is None:
        return memories
    result = [memories[int(index)] for index in indices]
    n_filtered = n - len(result)
    if n_filtered > 0:
        logger.debug('[MemoryBM25] Filtered %d→%d memories for query (%.60s)',
                     n, len(result), query)
    return result


def _score_corpus(
    query: str,
    memories: Iterable[dict[str, Any]],
    *,
    include_body: bool = True,
    retain_body: bool = True,
) -> list[tuple[float, dict[str, Any]]]:
    """Stream *memories* into the Rust BM25 scorer, returning `[(score, mem)]` best-first."""
    if not query or not query.strip():
        return []
    safe_query = _utf8_safe(query)

    if _native is not None and retain_body and isinstance(memories, list):
        query_tokens = _tokenize(safe_query)
        if not query_tokens:
            return []
        try:
            ranked = _native.score_memories(
                memories, query_tokens, include_body,
                MEMORY_SEARCH_BODY_MAX_CHARS, BM25_K1, BM25_B)
        except UnicodeEncodeError:
            ranked = None
        if ranked is not None:
            return [(float(score), memories[int(index)]) for index, score in ranked]

    begin = _rb.call('bm25', {'action': 'stream_begin', 'query': safe_query})
    handle = begin['handle']
    if begin.get('empty_query'):
        _rb.call('bm25', {'action': 'stream_drop', 'handle': handle}, retry=False)
        return []

    retained_memories: list[dict[str, Any]] = []
    try:
        batch: list[dict[str, Any]] = []
        batch_chars = 0
        for memory in memories:
            payload = _memory_payload(memory, include_body=include_body)
            batch.append(payload)
            batch_chars += len(payload.get('body') or '') + len(payload.get('description') or '')
            if include_body and not retain_body and memory.get('body'):
                memory = dict(memory)
                memory['body'] = ''
            retained_memories.append(memory)
            if len(batch) >= _STREAM_BATCH_SIZE or batch_chars >= 4096:
                _rb.call('bm25', {
                    'action': 'stream_push_memories',
                    'handle': handle,
                    'batch': batch,
                    'include_body': bool(include_body),
                    'body_max_chars': MEMORY_SEARCH_BODY_MAX_CHARS,
                }, retry=False)
                batch.clear()
                batch_chars = 0
        if batch:
            _rb.call('bm25', {
                'action': 'stream_push_memories',
                'handle': handle,
                'batch': batch,
                'include_body': bool(include_body),
                'body_max_chars': MEMORY_SEARCH_BODY_MAX_CHARS,
            }, retry=False)
            batch.clear()
        ranked = _rb.call('bm25', {
            'action': 'stream_finish',
            'handle': handle,
            'k1': BM25_K1,
            'b': BM25_B,
            'sort': True,
        }, retry=False)
        return [(float(score), retained_memories[int(index)]) for index, score in ranked]
    except BaseException:
        try:
            _rb.call('bm25', {'action': 'stream_drop', 'handle': handle}, retry=False)
        except Exception:
            pass
        raise


def search_memories_scored(
    query: str,
    project_path: str | None = None,
    top_k: int = SEARCH_DEFAULT_TOP_K,
    extra_paths: list[str] | None = None,
    scope: str | None = None,
) -> list[tuple[float, dict[str, Any]]]:
    """Structured BM25 search returning `[(score, memory_dict)]` (score > 0, capped at *top_k*)."""
    query, top_k = normalize_memory_search(query, top_k)
    if not query.strip():
        return []
    from lib.memory.storage import iter_eligible_memories
    memories = iter_eligible_memories(
        project_path,
        extra_paths=extra_paths,
        body_char_limit=MEMORY_SEARCH_BODY_MAX_CHARS,
        scope=scope,
    )
    ranked = _score_corpus(query, memories, include_body=True, retain_body=False)
    return [(sc, m) for sc, m in ranked if sc > 0][:top_k]


def search_memories(
    query: str,
    project_path: str | None = None,
    top_k: int = SEARCH_DEFAULT_TOP_K,
    extra_paths: list[str] | None = None,
) -> str:
    """Search memories by Rust BM25 relevance (metadata + bounded body prefix)."""
    query, top_k = normalize_memory_search(query, top_k)
    if not query.strip():
        return 'Please provide search keywords.'
    if not _tokenize(query):
        return 'No valid search terms after tokenization.'
    from lib.memory.storage import iter_eligible_memories
    memories = iter_eligible_memories(
        project_path,
        extra_paths=extra_paths,
        body_char_limit=MEMORY_SEARCH_BODY_MAX_CHARS,
    )
    ranked = _score_corpus(query, memories, include_body=True, retain_body=False)
    if not ranked:
        return 'No memories found. You have no accumulated memories yet.'
    if ranked[0][0] <= 0:
        return f'No memories matched query "{query}".'
    relevant = [(sc, m) for sc, m in ranked if sc > 0]
    if not relevant:
        return f'No memories matched query "{query}".'
    logger.info('[MemorySearch] query="%.80s" → %d/%d matches (showing top %d)',
                query, len(relevant), len(ranked), min(top_k, len(relevant)))
    return format_memory_matches(relevant, top_k)


def format_memory_matches(relevant: list[tuple[float, dict[str, Any]]], top_k: int) -> str:
    """Render ranked active lessons (score > 0, best first) via Rust with secret redaction."""
    return _rb.call('bm25', {
        'action': 'format_memory_matches',
        'relevant': [mem for _sc, mem in relevant],
        'top_k': int(top_k),
    })
