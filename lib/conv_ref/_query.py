"""Conversation reference — owner-scoped search and list rendering (pure-Rust renderer)."""

from __future__ import annotations

from lib.billing import _rust_bridge
from lib.identity import require_user_id


class ConversationListing(str):
    """Model text carrying a same-query browser receipt out of band."""

    def __new__(cls, text, receipt=None):
        result = super().__new__(cls, text)
        result.conversation_search = receipt
        return result


def _timestamp_label(value) -> str:
    return _rust_bridge.call('convref_timestamp_label', {'value': value}, sanitize=True)


def _match_label(hit) -> str:
    """Name the matching Turn (or archived text) and its snippet."""
    return _rust_bridge.call('convref_match_label', {'hit': dict(hit)}, sanitize=True)


def list_conversations(
    keyword=None,
    limit=20,
    scope="auto",
    project_path=None,
    current_conv_id=None,
    *,
    user_id,
):
    """List other conversations visible to one owning principal."""
    owner_id = require_user_id(user_id, context="list conversation references")
    params = _rust_bridge.call('convref_validate_list_params', {
        'keyword': keyword,
        'limit': limit,
        'scope': scope,
        'project_path': project_path,
        'current_conv_id': current_conv_id,
    }, sanitize=True)
    limit = params['limit']
    effective_scope = params['effective_scope']
    keyword_text = params['keyword_text']
    candidate_limit = params['candidate_limit']

    from lib.conversations.repository import (
        list_conversations as read_conversations,
        search_conversation_page,
    )

    body_hits = {}
    coverage = 'ready'
    coverage_reasons = []
    cursor = None
    incomplete = False
    if keyword_text:
        for _ in range(4):
            page = search_conversation_page(
                keyword_text, user_id=owner_id, limit=200, cursor=cursor,
            )
            for hit in page['items']:
                body_hits.setdefault(hit['id'], hit)
            coverage = page.get('coverage', 'unknown')
            coverage_reasons = list(dict.fromkeys([
                *coverage_reasons, *page.get('coverage_reasons', []),
            ]))[:8]
            cursor = page['next_cursor']
            incomplete = bool(cursor or page['incomplete'])
            if cursor is None:
                break

    common_read = {
        "user_id": owner_id,
        "project_path": project_path if effective_scope == "project" else None,
        "order_by": "updated_at_desc",
        "include_messages": False,
        "settings_keys": ["projectPath"],
    }
    if keyword_text:
        title_snapshots = read_conversations(
            **common_read, title_contains=keyword_text, limit=candidate_limit,
        )
        body_snapshots = (
            read_conversations(
                **common_read, ids=sorted(body_hits), limit=len(body_hits),
            )
            if body_hits
            else []
        )
        snapshots = [*title_snapshots, *body_snapshots]
    else:
        snapshots = read_conversations(**common_read, limit=candidate_limit)

    rendered = _rust_bridge.call('convref_render_listing', {
        'keyword_text': keyword_text,
        'limit': limit,
        'effective_scope': effective_scope,
        'project_path': project_path,
        'current_conv_id': current_conv_id,
        'coverage': coverage,
        'incomplete': incomplete,
        'coverage_reasons': coverage_reasons,
        'body_hits': body_hits,
        'snapshots': [dict(s) for s in snapshots],
        'merge_and_sort': bool(keyword_text),
    }, sanitize=True)
    return ConversationListing(rendered['text'], rendered['receipt'])


__all__ = ["list_conversations"]
