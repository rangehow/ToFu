"""Lossless Goal journal packets within existing storage event boundaries (pure-Rust codec)."""

from __future__ import annotations

from lib.billing import _rust_bridge

CHUNK_EVENT = 'execution_journal_payload_chunk'
CHUNK_BYTES = 512 * 1024


def encode_event(event):
    packets = _rust_bridge.call(
        'goal_journal_encode_event',
        {'event': event, 'chunk_bytes': int(CHUNK_BYTES), 'chunk_event': CHUNK_EVENT},
    )
    yield from packets


def decode_events(events, *, include_positions=False):
    decoded = _rust_bridge.call(
        'goal_journal_decode_events',
        {
            'events': list(events),
            'chunk_bytes': int(CHUNK_BYTES),
            'chunk_event': CHUNK_EVENT,
            'include_positions': bool(include_positions),
        },
        strict=False,
    )
    if include_positions:
        for seq, ev in decoded:
            yield (seq, ev)
    else:
        yield from decoded
