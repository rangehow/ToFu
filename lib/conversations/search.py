"""Conversation search application service: bounded hits plus owned metadata.

Entry point: search_conversation_page. Two semantic reads per page, regardless
of hit count: independent projection search and an owner-scoped metadata batch.
No transcript is hydrated; deleted/foreign stale projection hits are withheld.
"""
from __future__ import annotations

from typing import Any

from lib.conversations import _rust_bridge as _rb

MAX_QUERY_CHARACTERS = 512
MAX_QUERY_TERMS = 32
PAGE_RESULTS = 50


def search_conversation_page(client: Any, *, user_id: int, query: str,
                             cursor: str | None = None) -> dict[str, Any]:
    checked = _rb.invoke('conversations_ext', 'validate_search_page_query',
        query=query, cursor=cursor, user_id=int(user_id), max_chars=MAX_QUERY_CHARACTERS,
        max_terms=MAX_QUERY_TERMS, page_results=PAGE_RESULTS,
    )
    if checked['short']:
        return checked['empty_page']
    page = client.query('conversation.search', checked['payload'])
    extracted = _rb.invoke('conversations_ext', 'extract_search_hit_ids', page=page, page_results=PAGE_RESULTS)
    ids = extracted['ids']
    documents = client.query('conversation.list', {
        'user_id': user_id, 'ids': ids, 'include_messages': False,
        'settings_keys': [], 'limit': len(ids),
    }) if ids else []
    return _rb.invoke('conversations_ext', 'assemble_search_page',
        page=page, hits=extracted['hits'], documents=list(documents or ()),
    )
