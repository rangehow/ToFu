"""lib/memory/prefetch — Per-turn proactive memory surfacing facade."""
from __future__ import annotations

from lib.log import get_logger

logger = get_logger(__name__)

from lib.memory.prefetch._config import (  # noqa: E402,F401
    PREFETCH_BM25_TOP_N, PREFETCH_ENABLED, PREFETCH_MAX_BYTES,
    PREFETCH_MAX_INJECTED, PREFETCH_RECENT_TURNS_K, _MAX_QUERY_CHARS,
)
from lib.memory.prefetch._query import (  # noqa: E402,F401
    _build_recent_turns_text, _extract_current_user_request, _msg_plain_text,
)
from lib.memory.prefetch._shortlist import _bm25_top_n  # noqa: E402,F401
from lib.memory.prefetch._inject import (  # noqa: E402,F401
    _RELEVANT_MEMORIES_TAG, _render_relevant_memories_block,
)
from lib.memory.prefetch._listing import list_prefetch_corpus  # noqa: E402,F401
from lib.memory.prefetch._run import run_memory_prefetch  # noqa: E402,F401

__all__ = [
    'run_memory_prefetch', 'PREFETCH_ENABLED',
    'PREFETCH_BM25_TOP_N', 'PREFETCH_MAX_INJECTED',
]
