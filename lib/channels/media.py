"""Channel media: downloadable originals of channel events (C9, single-path Rust cutover)."""
from __future__ import annotations

import os
import tempfile
from dataclasses import replace
from typing import Any, Protocol

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import ChannelEvent, ChannelMedia
from lib.log import get_logger

logger = get_logger(__name__)


def safe_media_name(name: Any, fallback: str) -> str:
    return _rust('channels.media.safe_name', {'name': name, 'fallback': fallback})['name']


class MediaPort(Protocol):
    def download_media(self, item: ChannelMedia, path: str) -> dict[str, Any]: ...


def resolve_event_media(store, event: ChannelEvent, recorded: dict[str, Any] | None,
                        port: MediaPort | None) -> ChannelEvent:
    if not event.media:
        return event
    previous = tuple(ChannelMedia.from_record(item) for item in (recorded or {}).get('media') or ())
    if previous and all(item.status != 'pending' and not item.retryable for item in previous):
        return replace(event, media=previous)
    with tempfile.TemporaryDirectory(prefix='tofu-channel-media-') as scratch:
        media = tuple(_resolve(store.owner, event, item, port, os.path.join(scratch, str(i)))
                      for i, item in enumerate(event.media))
    store.record_event_media(event, [item.to_record() for item in media])
    return replace(event, media=media)


def _resolve(owner: int, event: ChannelEvent, item: ChannelMedia, port: MediaPort | None, scratch: str) -> ChannelMedia:
    action = _rust('channels.media.resolve_plan', {
        'item': {'status': item.status, 'retryable': item.retryable, 'source': item.source},
        'has_port': port is not None,
    })['action']
    if action == 'keep':
        return item
    if action == 'no_port':
        return replace(item, status='failed', detail='this channel cannot download media', retryable=item.retryable)
    os.makedirs(scratch)
    path = os.path.join(scratch, 'original')
    fetched = port.download_media(item, path)
    if not fetched.get('ok'):
        detail = str(fetched.get('detail') or 'download failed')
        logger.info('[Channels] media not downloaded event=%s kind=%s: %s', event.event_id, item.kind, detail)
        return replace(item, status='failed', detail=detail, retryable=bool(fetched.get('retryable')))
    from lib.knowledge.ingest import KnowledgeIngestError
    from lib.media_attachments import ingest_received_file
    name = safe_media_name(fetched.get('name') or item.name, 'attachment')
    try:
        attachment = ingest_received_file(path, name, item.mime_type or str(fetched.get('contentType') or ''),
                                          user_id=owner, origin={'channel': event.channel, 'eventId': event.event_id})
    except KnowledgeIngestError as error:
        return replace(item, status='failed', detail=f'could not be stored: {error}')
    resolved = replace(item, name=name, status='attached', detail='', retryable=False, attachment=attachment,
                       mime_type=str(attachment.get('mimeType') or item.mime_type),
                       size_bytes=int(attachment.get('sizeBytes') or item.size_bytes))
    if item.kind != 'voice':
        return resolved
    from lib.video_analysis import transcribe_track
    outcome = transcribe_track(path, scratch, float(item.duration_s), owner_user_id=owner)
    return replace(resolved, transcript=str(outcome.get('text') or '').strip(),
                   transcript_status=str(outcome.get('status') or 'failed'),
                   transcript_detail=str(outcome.get('detail') or ''))


__all__ = ['MediaPort', 'resolve_event_media', 'safe_media_name']
