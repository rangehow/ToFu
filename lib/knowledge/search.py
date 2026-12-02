"""Hybrid lexical retrieval over the local knowledge corpus."""

from __future__ import annotations

from lib.log import get_logger

from . import _rust_bridge, store

logger = get_logger(__name__)

_CANDIDATE_LIMIT = 80
_RESULT_LIMIT = 6


def _candidate_rows(tokens: list[str], *, user_id: int) -> list[dict]:
    return store._repository(user_id).search_candidates(
        tokens, limit=_CANDIDATE_LIMIT)


def search(
    query: str,
    *,
    user_id: int,
    limit: int = _RESULT_LIMIT,
    require_enabled: bool = True,
) -> list[dict]:
    """Return grounded excerpts ranked across the local corpus."""
    query = (query or '').strip()
    if not query or (require_enabled and not store.tool_available(user_id=user_id)):
        return []
    prepared = _rust_bridge.call('knowledge_search_prepare_query', {'query': query})
    candidate_tokens = prepared.get('candidate_tokens') or []
    if not candidate_tokens:
        return []
    rows = _candidate_rows(candidate_tokens, user_id=user_id)
    ranked = _rust_bridge.call('knowledge_search_rank_and_select', {
        'query': prepared['query'],
        'tokens': prepared['tokens'],
        'expanded_tokens': prepared['expanded_tokens'],
        'rows': rows,
        'limit': int(limit),
    })
    for warning in ranked.get('warnings') or []:
        logger.warning('[Knowledge] %s', warning)
    return ranked['results']


__all__ = ['search']
