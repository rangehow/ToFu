"""Bounded frozen-transcript source decoding for offline native migration.

Streaming JSON-array scanning, archive/projection decoding, and bounded page
packing execute in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

import base64
from collections.abc import Iterable, Iterator
import hashlib
from typing import Any

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.generated_tofudb_migration import (
    FROZEN_TRANSCRIPTS,
    MAX_FROZEN_TRANSCRIPT_SOURCE_BYTES,
)
from lib.storage.tofudb_migration.tofudb_migration_source import (
    MigrationSourceError,
    SQLiteMigrationSource,
)


def _map_source_error(error_type: str, message: str, code: str | None, detail: Any) -> Exception | None:
    del code, detail
    if error_type == 'MigrationSourceError':
        return MigrationSourceError(message)
    return None


def _stream_members(chunks: Iterable[bytes], *, decode_codec: bool) -> Iterator[dict[str, Any]]:
    handle = _ops_call(
        'migration.transcript.stream.open',
        {'max_source_bytes': MAX_FROZEN_TRANSCRIPT_SOURCE_BYTES, 'decode_codec': decode_codec},
        error_mapper=_map_source_error,
    )['handle']
    iterator = iter(chunks)
    closed_in_rust = False
    try:
        for chunk in iterator:
            try:
                members = _ops_call(
                    'migration.transcript.stream.feed',
                    {'handle': handle, 'chunk_b64': base64.b64encode(bytes(chunk)).decode('ascii')},
                    error_mapper=_map_source_error,
                )
            except MigrationSourceError:
                closed_in_rust = True
                raise
            for member in members:
                yield member
        closed_in_rust = True
        _ops_call('migration.transcript.stream.finish', {'handle': handle}, error_mapper=_map_source_error)
    finally:
        if not closed_in_rust:
            _ops_call('migration.transcript.stream.close', {'handle': handle})
        close = getattr(iterator, 'close', None)
        if close is not None:
            close()


def _array_members(chunks: Iterable[bytes]) -> Iterator[dict[str, Any]]:
    """Scan JSON structure in bytes; yield each complete message object."""
    return _stream_members(chunks, decode_codec=False)


def frozen_messages(
    source: SQLiteMigrationSource, conversation_id: str, owner_id: int,
    *, trashed: bool = False,
) -> Iterator[dict[str, Any]]:
    """Yield public message documents without materializing the outer archive."""
    table = 'storage_conversation_trash' if trashed else 'storage_conversations'
    identity = 'conversation_id' if trashed else 'id'
    chunks = source.blob_chunks(
        table, 'messages_json', (identity, 'user_id'),
        (conversation_id, owner_id), maximum_bytes=MAX_FROZEN_TRANSCRIPT_SOURCE_BYTES,
    )
    return _stream_members(chunks, decode_codec=True)


def frozen_source_metadata(source, conversation_id, owner_id, created_at_ms, *, trashed=False):
    """Hash every stored source byte, including the original codec envelopes."""
    digest = hashlib.sha256()
    size = 0
    table = 'storage_conversation_trash' if trashed else 'storage_conversations'
    identity = 'conversation_id' if trashed else 'id'
    for chunk in source.blob_chunks(
        table, 'messages_json', (identity, 'user_id'),
        (conversation_id, owner_id), maximum_bytes=MAX_FROZEN_TRANSCRIPT_SOURCE_BYTES,
    ):
        size += len(chunk)
        digest.update(chunk)
    return {'conversation_id': conversation_id, 'source_sha256': digest.hexdigest(),
            'source_bytes': size, 'created_at_ms': created_at_ms}


def frozen_pages(source, conversation_id, owner_id, *, trashed=False):
    """Pack whole public messages into bounded pages, never splitting a message."""
    handle = _ops_call(
        'migration.transcript.pager.open',
        {'limits': dict(FROZEN_TRANSCRIPTS)},
        error_mapper=_map_source_error,
    )['handle']
    members = frozen_messages(source, conversation_id, owner_id, trashed=trashed)
    closed_in_rust = False
    try:
        for member in members:
            try:
                emitted = _ops_call(
                    'migration.transcript.pager.push',
                    {'handle': handle, 'member': member},
                    error_mapper=_map_source_error,
                )
            except MigrationSourceError:
                closed_in_rust = True
                raise
            if emitted is not None:
                yield base64.b64decode(emitted['raw_b64']), emitted['descriptor']
        closed_in_rust = True
        tail = _ops_call('migration.transcript.pager.finish', {'handle': handle}, error_mapper=_map_source_error)
        if tail is not None:
            yield base64.b64decode(tail['raw_b64']), tail['descriptor']
    finally:
        if not closed_in_rust:
            _ops_call('migration.transcript.pager.close', {'handle': handle})
        members.close()


def frozen_snapshot(source, row, *, trashed=False):
    metadata = frozen_source_metadata(source, row['id'], row['user_id'], row['created_at_ms'], trashed=trashed)
    pages = [descriptor for _, descriptor in frozen_pages(source, row['id'], row['user_id'], trashed=trashed)]
    return {'source': metadata, 'complete': True, 'messages': sum(page['count'] for page in pages),
            'decoded_bytes': sum(page['bytes'] for page in pages), 'pages': pages}
