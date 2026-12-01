"""Single-path Rust BM25 scorer: streaming core, reusable corpus index, snippet scorer."""

from __future__ import annotations

from collections.abc import Iterable
import weakref

from lib.log import get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.relevance._tokenize import BM25_B, BM25_K1, _tokenize, _utf8_safe

logger = get_logger(__name__)

try:
    import tofu_memory as _native
except ImportError:
    _native = None

_STREAM_BATCH_SIZE = 8
_STREAM_BATCH_MAX_TOKENS = 512


def _drop_corpus_handle(handle: int, gen: int) -> None:
    if _rb.daemon_generation() != gen:
        return
    try:
        _rb.call('bm25', {'action': 'corpus_drop', 'handle': handle}, retry=False)
    except Exception:
        pass


def _score_token_documents(
    query: str,
    token_documents: Iterable[list[str]],
) -> list[tuple[int, float]]:
    """Stream token documents into the Rust BM25 scorer with O(1) Python retention."""
    if not isinstance(query, str):
        raise TypeError('query must be a string')
    safe_query = _utf8_safe(query)
    if _native is not None:
        return _native.score_token_documents(
            _tokenize(safe_query), token_documents, BM25_K1, BM25_B)

    begin = _rb.call('bm25', {'action': 'stream_begin', 'query': safe_query})
    handle = begin['handle']
    if begin.get('empty_query'):
        _rb.call('bm25', {'action': 'stream_drop', 'handle': handle}, retry=False)
        return []
    try:
        batch: list[list[str]] = []
        batch_tokens = 0
        for tokens in token_documents:
            batch.append(tokens)
            batch_tokens += len(tokens)
            if len(batch) >= _STREAM_BATCH_SIZE or batch_tokens >= _STREAM_BATCH_MAX_TOKENS:
                _rb.call('bm25', {
                    'action': 'stream_push_tokens',
                    'handle': handle,
                    'batch': batch,
                }, retry=False)
                batch.clear()
                batch_tokens = 0
        if batch:
            _rb.call('bm25', {
                'action': 'stream_push_tokens',
                'handle': handle,
                'batch': batch,
            }, retry=False)
            batch.clear()
        rows = _rb.call('bm25', {
            'action': 'stream_finish',
            'handle': handle,
            'k1': BM25_K1,
            'b': BM25_B,
            'sort': False,
        }, retry=False)
        return [(int(idx), float(sc)) for idx, sc in rows]
    except BaseException:
        try:
            _rb.call('bm25', {'action': 'stream_drop', 'handle': handle}, retry=False)
        except Exception:
            pass
        raise


class TokenCorpusIndex:
    """Rust-backed immutable per-document term counts for repeated BM25 queries."""

    __slots__ = ('_native_index', '_handle', '_finalizer', '__weakref__')

    def __init__(self, token_documents: Iterable[list[str]]) -> None:
        if _native is not None:
            self._native_index = _native._TokenCorpusIndex(token_documents)
            self._handle = None
            self._finalizer = None
            return
        self._native_index = None
        created = _rb.call('bm25', {'action': 'corpus_create'})
        handle = int(created['handle'])
        self._handle = handle
        self._finalizer = weakref.finalize(self, _drop_corpus_handle, handle, _rb.daemon_generation())
        batch: list[list[str]] = []
        for tokens in token_documents:
            batch.append(tokens)
            if len(batch) >= _STREAM_BATCH_SIZE:
                _rb.call('bm25', {
                    'action': 'corpus_push',
                    'handle': handle,
                    'batch': batch,
                }, retry=False)
                batch.clear()
        if batch:
            _rb.call('bm25', {
                'action': 'corpus_push',
                'handle': handle,
                'batch': batch,
            }, retry=False)

    def score(self, query: str) -> list[tuple[int, float]]:
        """Return source-ordered BM25 scores for every indexed document."""
        if not isinstance(query, str):
            raise TypeError('query must be a string')
        safe_query = _utf8_safe(query)
        if self._native_index is not None:
            return self._native_index.score(_tokenize(safe_query), BM25_K1, BM25_B)
        rows = _rb.call('bm25', {
            'action': 'corpus_score',
            'handle': self._handle,
            'query': safe_query,
            'k1': BM25_K1,
            'b': BM25_B,
        }, retry=False)
        return [(int(idx), float(sc)) for idx, sc in rows]


def score_items(query: str, items: list[str]) -> list[tuple[int, float]]:
    """Score plain text snippets against *query* using Rust BM25 (score > 0, best first)."""
    if not query or not items:
        return []
    safe_query = _utf8_safe(query)
    safe_items = [_utf8_safe(item) if isinstance(item, str) else item for item in items]
    if _native is not None and isinstance(safe_query, str) and isinstance(safe_items, list) and all(
            isinstance(item, str) for item in safe_items):
        return _native.score_items(_tokenize(safe_query), safe_items, BM25_K1, BM25_B)
    rows = _rb.call('bm25', {
        'action': 'score_items',
        'query': safe_query,
        'items': safe_items,
        'k1': BM25_K1,
        'b': BM25_B,
    })
    return [(int(idx), float(sc)) for idx, sc in rows]
