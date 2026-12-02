"""Complete owner-scoped transcript export (pure-Rust paging validator & Markdown renderer)."""

from __future__ import annotations

from lib.billing import _rust_bridge
from lib.conv_ref._detail import _read_conversation_snapshot

EXPORT_PAGE_SIZE = 200
MAX_EXPORT_MESSAGES = 100_000


class TranscriptExportError(RuntimeError):
    """The transcript could not be read as one consistent snapshot."""


def _read_all_messages(conversation_id: str, *, user_id: int) -> tuple[dict, list]:
    pages: list[list] = []
    before: int | None = None
    revision: int | None = None
    total: int | None = None
    title = ''
    while True:
        if before is None:
            snapshot = _read_conversation_snapshot(
                conversation_id, user_id=user_id, message_window=EXPORT_PAGE_SIZE,
            )
        else:
            snapshot = _read_conversation_snapshot(
                conversation_id, user_id=user_id,
                message_window=min(EXPORT_PAGE_SIZE, before), before_sequence=before,
            )
        checked = _rust_bridge.call('convref_validate_export_page', {
            'snapshot': None if snapshot is None else {
                'messages': snapshot.get('messages'),
                'rev': snapshot.get('rev'),
                'msg_count': snapshot.get('msg_count'),
                'title': snapshot.get('title'),
            },
            'revision': revision,
            'total': total,
            'before': before,
            'page_size': EXPORT_PAGE_SIZE,
            'max_messages': MAX_EXPORT_MESSAGES,
        }, sanitize=True)
        if revision is None:
            title = checked['title']
        revision = checked['revision']
        total = checked['total']
        page = snapshot['messages']
        if page:
            pages.append(page)
        before = checked['next_before']
        if checked['done']:
            break
    messages: list = []
    for page in reversed(pages):
        messages.extend(page)
    if total is not None and len(messages) != total:
        raise TranscriptExportError('conversation_export_incomplete')
    return {'id': conversation_id, 'rev': revision, 'msg_count': total, 'title': title}, messages


def render_full_transcript(
    conversation_id: str,
    *,
    user_id: int,
    include_tool_details: bool = True,
) -> tuple[str, int]:
    """Return ``(markdown, message_count)`` for the complete transcript."""
    _, messages = _read_all_messages(conversation_id, user_id=user_id)
    res = _rust_bridge.call('convref_render_full_transcript', {
        'conversation_id': conversation_id,
        'messages': messages,
        'include_tool_details': bool(include_tool_details),
    }, sanitize=True)
    return res['text'], int(res['count'])


__all__ = [
    'EXPORT_PAGE_SIZE',
    'MAX_EXPORT_MESSAGES',
    'TranscriptExportError',
    'render_full_transcript',
]
