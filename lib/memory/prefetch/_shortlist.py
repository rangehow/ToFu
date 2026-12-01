"""lib/memory/prefetch/_shortlist.py — BM25 coarse stage backed by Rust TokenCorpusIndex."""
from __future__ import annotations

from lib.memory.prefetch._config import PREFETCH_BM25_TOP_N
from lib.memory.queued_read_coalescer import QueuedReadCoalescer
from lib.memory.relevance import _tokenize
from lib.memory.relevance._score import TokenCorpusIndex
from lib.memory.relevance._tokenize import _memory_document_text

_corpus_index_slot: tuple[tuple[str, ...], TokenCorpusIndex] | None = None
_corpus_index_reads: QueuedReadCoalescer[
    tuple[str, ...], TokenCorpusIndex] = QueuedReadCoalescer()


def _retained_corpus_index(documents: tuple[str, ...]):
    slot = _corpus_index_slot
    return slot[1] if slot is not None and slot[0] == documents else None


def _build_corpus_index(documents: tuple[str, ...]) -> TokenCorpusIndex:
    global _corpus_index_slot
    index = _retained_corpus_index(documents)
    if index is None:
        index = TokenCorpusIndex(_tokenize(text) for text in documents)
        _corpus_index_slot = (documents, index)
    return index


def _corpus_index(documents: tuple[str, ...]) -> TokenCorpusIndex:
    index = _retained_corpus_index(documents)
    return index if index is not None else _corpus_index_reads.run(documents, _build_corpus_index)


def _bm25_top_n(memories: list[dict], query: str,
                top_n: int = PREFETCH_BM25_TOP_N,
                *, include_body: bool = False) -> list[tuple[int, float]]:
    if not query or not memories:
        return []
    documents = tuple(_memory_document_text(m, include_body=include_body) for m in memories)
    scored = [(i, sc) for i, sc in _corpus_index(documents).score(query) if sc > 0]
    scored.sort(key=lambda x: -x[1])
    return scored[:top_n]
