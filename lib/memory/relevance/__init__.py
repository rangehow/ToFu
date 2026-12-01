"""lib/memory/relevance — single-path Rust BM25 memory relevance scoring facade."""

from lib.log import get_logger

logger = get_logger(__name__)

from lib.memory.relevance._tokenize import (  # noqa: E402,F401
    BM25_B,
    BM25_K1,
    DEFAULT_TOP_K,
    _build_memory_doc,
    _cjk_tokens,
    _tokenize,
)
from lib.memory.relevance._score import (  # noqa: E402,F401
    TokenCorpusIndex,
    _score_token_documents,
    score_items,
)
from lib.memory.relevance._search import (  # noqa: E402,F401
    SEARCH_DEFAULT_TOP_K,
    _score_corpus,
    filter_relevant_memories,
    search_memories,
)

__all__ = ['filter_relevant_memories', 'search_memories', 'score_items']
