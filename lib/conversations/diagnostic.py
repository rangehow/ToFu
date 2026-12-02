"""Bounded, revision-fenced diagnostic reads over the selected storage authority.

Payload validation and restored-projection terminalization run single-path in
Rust via ``tofu-turn-lifecycle-cli``.
"""
from __future__ import annotations

from typing import Any

from lib.conversations import _rust_bridge as _rb

CHUNK_BYTES = 65536
KINDS = frozenset({'header', 'turn', 'chunk'})


def diagnostic_payload(conversation_id: str, *, user_id: int, kind: str = 'header',
                       revision: int | None = None, index: int | None = None,
                       offset: int | None = None, limit: int | None = None,
                       source_token: str | None = None) -> dict[str, Any]:
    """Reject ambiguous cursors before dispatch; storage independently validates."""
    return _rb.invoke('diagnostic', 'diagnostic_payload',
        conversation_id=conversation_id, user_id=user_id, kind=kind if isinstance(kind, str) else str(kind),
        revision=revision, index=index, offset=offset, limit=limit, source_token=source_token,
    )


def read_diagnostic(conversation_id: str, *, user_id: int, **options: Any) -> dict | None:
    """One read-only semantic call, with authenticated identity kept explicit."""
    from lib.storage import get_storage_client
    payload = diagnostic_payload(conversation_id, user_id=user_id, **options)
    return get_storage_client(write=False).query('conversation.diagnostic', payload)


__all__ = ['CHUNK_BYTES', 'diagnostic_payload', 'read_diagnostic']


def terminalize_restored_projection(value: Any) -> None:
    """Mirror native public_turn's restored-epoch transform after codec replay."""
    if not isinstance(value, (dict, list)):
        return
    updated = _rb.invoke('diagnostic', 'terminalize_restored_projection', value=value)
    if isinstance(value, dict) and isinstance(updated, dict):
        value.clear()
        value.update(updated)
    elif isinstance(value, list) and isinstance(updated, list):
        value[:] = updated
