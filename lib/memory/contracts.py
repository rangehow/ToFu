"""Bounded contracts shared by memory tools, APIs, storage, and search (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

from lib.error_envelope import BadRequest
from lib.memory import _rust_bridge as _rb

MEMORY_NAME_MAX_CHARS = 160
MEMORY_DESCRIPTION_MAX_CHARS = 512
MEMORY_TRIGGER_MAX_CHARS = MEMORY_DESCRIPTION_MAX_CHARS
MEMORY_BODY_MAX_CHARS = 32_768
MEMORY_FRONTMATTER_READ_MAX_CHARS = 65_536
MEMORY_TAG_MAX_ITEMS = 32
MEMORY_TAG_MAX_CHARS = 64
MEMORY_ID_MAX_CHARS = 255
MEMORY_ID_MAX_BYTES = 255
MEMORY_GENERATED_ID_MAX_BYTES = 192
MEMORY_MERGE_MAX_ITEMS = 32
MEMORY_SEARCH_QUERY_MAX_CHARS = 2_048
MEMORY_SEARCH_BODY_MAX_CHARS = 2_000
MEMORY_SEARCH_TOP_K_MIN = 1
MEMORY_SEARCH_TOP_K_MAX = 50
MEMORY_SEARCH_TOP_K_DEFAULT = 30
MEMORY_SEARCH_MODES = ('lessons', 'owner')

MEMORY_STATUSES = ('active', 'disproved', 'superseded')
MEMORY_STATUS_REASONS = (
    'stale', 'disproved', 'duplicate', 'conflicts_with_owner_decision',
    'owner_revoked', 'needs_owner_confirmation')
MEMORY_SOURCE_CLASSES = ('owner_stated', 'agent_report')
MEMORY_SUPERSEDED_BY_SHAPES = (
    ('item_id',), ('conversation_id', 'turn_id', 'at'), ('evidence',))
MEMORY_POINTER_MAX_CHARS = 512
MEMORY_TRUST_CLASSES = ('owner-stated', 'verified', 'inferred', 'disproved')
MEMORY_VERIFIED_BY_ACCEPTED_RESULT = 'accepted_result'
MEMORY_VERDICTS = ('confirmed', 'contradicted')
MEMORY_RECORD_AS_NEW = 'new'

CONTEXT_SOURCE_CLASSES = {
    'manual': 'owner_stated',
    'assistant': 'agent_report',
    'legacy_migration': 'legacy_import',
}


def _json_safe(value: Any) -> Any:
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, Mapping):
        return {str(k): _json_safe(v) for k, v in value.items()}
    if isinstance(value, Sequence) and not isinstance(value, (bytes, bytearray)):
        return [_json_safe(v) for v in value]
    return {'__non_json_type__': type(value).__name__}


def memory_trust_class(status: Any, source_class: Any,
                       edited_source_class: Any = None,
                       verified_by: Any = None) -> str:
    return _rb.call('contracts', {
        'action': 'memory_trust_class',
        'status': status if isinstance(status, str) else None,
        'source_class': source_class if isinstance(source_class, str) else None,
        'edited_source_class': edited_source_class if isinstance(edited_source_class, str) else None,
        'verified_by': verified_by if isinstance(verified_by, str) else None,
    })


def context_item_source_class(item: Mapping) -> str:
    return _rb.call('contracts', {'action': 'context_item_source_class', 'item': _json_safe(item)})


def context_item_trust_class(item: Mapping) -> str:
    return _rb.call('contracts', {'action': 'context_item_trust_class', 'item': _json_safe(item)})


def lesson_trust_class(memory: Mapping) -> str:
    return _rb.call('contracts', {'action': 'lesson_trust_class', 'memory': _json_safe(memory)})


def normalize_memory_verdict(value: Any) -> dict[str, str]:
    if not isinstance(value, Mapping):
        raise BadRequest('verdict must be {result, evidence}', field='verdict')
    return _rb.call('contracts', {'action': 'normalize_memory_verdict', 'value': _json_safe(value)})


def normalize_memory_tags(
    tags: Any, *, allow_none: bool = False, field: str = 'tags',
) -> list[str] | None:
    if tags is not None and (not isinstance(tags, Sequence) or isinstance(tags, (str, bytes, bytearray))):
        raise BadRequest(f'{field} must be an array of strings', field=field)
    return _rb.call('contracts', {
        'action': 'normalize_memory_tags',
        'tags': _json_safe(tags),
        'allow_none': bool(allow_none),
        'field': field,
    })


def normalize_memory_payload(
    *, name: Any, description: Any, body: Any, tags: Any, scope: Any,
    allow_tags_none: bool = False,
) -> tuple[str, str, str, list[str] | None, str]:
    if tags is not None and (not isinstance(tags, Sequence) or isinstance(tags, (str, bytes, bytearray))):
        raise BadRequest('tags must be an array of strings', field='tags')
    res = _rb.call('contracts', {
        'action': 'normalize_memory_payload',
        'name': _json_safe(name),
        'description': _json_safe(description),
        'body': _json_safe(body),
        'tags': _json_safe(tags),
        'scope': _json_safe(scope),
        'allow_tags_none': bool(allow_tags_none),
    })
    return tuple(res)  # type: ignore[return-value]


def normalize_memory_trigger(trigger: Any) -> str:
    return _rb.call('contracts', {'action': 'normalize_memory_trigger', 'trigger': _json_safe(trigger)})


def normalize_memory_updates(updates: Any) -> dict[str, Any]:
    if not isinstance(updates, Mapping):
        raise BadRequest('updates must be an object', field='updates')
    return _rb.call('contracts', {'action': 'normalize_memory_updates', 'updates': _json_safe(updates)})


def normalize_superseded_by(value: Any, *, field: str = 'superseded_by') -> dict[str, str]:
    if not isinstance(value, Mapping):
        raise BadRequest(f'{field} must be an object', field=field)
    return _rb.call('contracts', {
        'action': 'normalize_superseded_by', 'value': _json_safe(value), 'field': field,
    })


def normalize_memory_lifecycle(updates: Mapping[str, Any]) -> dict[str, Any]:
    return _rb.call('contracts', {'action': 'normalize_memory_lifecycle', 'updates': _json_safe(updates)})


def validate_memory_id(memory_id: Any, *, field: str = 'memory_id') -> str:
    return _rb.call('contracts', {
        'action': 'validate_memory_id', 'memory_id': _json_safe(memory_id), 'field': field,
    })


def normalize_merge_memory_ids(memory_ids: Any) -> list[str]:
    if not isinstance(memory_ids, Sequence) or isinstance(memory_ids, (str, bytes, bytearray)):
        raise BadRequest('memory_ids must be an array of memory IDs', field='memory_ids')
    return _rb.call('contracts', {'action': 'normalize_merge_memory_ids', 'memory_ids': _json_safe(memory_ids)})


def normalize_memory_search(query: Any, top_k: Any) -> tuple[str, int]:
    res = _rb.call('contracts', {
        'action': 'normalize_memory_search',
        'query': _json_safe(query),
        'top_k': _json_safe(top_k),
    })
    return str(res[0]), int(res[1])


def truncate_utf8(value: str, max_bytes: int) -> str:
    return _rb.call('contracts', {
        'action': 'truncate_utf8', 'value': value, 'max_bytes': int(max_bytes),
    })


__all__ = [
    'CONTEXT_SOURCE_CLASSES', 'MEMORY_BODY_MAX_CHARS', 'MEMORY_DESCRIPTION_MAX_CHARS',
    'MEMORY_GENERATED_ID_MAX_BYTES', 'MEMORY_FRONTMATTER_READ_MAX_CHARS',
    'MEMORY_ID_MAX_BYTES', 'MEMORY_ID_MAX_CHARS', 'MEMORY_MERGE_MAX_ITEMS',
    'MEMORY_NAME_MAX_CHARS', 'MEMORY_SEARCH_QUERY_MAX_CHARS', 'MEMORY_POINTER_MAX_CHARS',
    'MEMORY_SEARCH_BODY_MAX_CHARS', 'MEMORY_SEARCH_MODES', 'MEMORY_SEARCH_TOP_K_DEFAULT',
    'MEMORY_SEARCH_TOP_K_MAX', 'MEMORY_SEARCH_TOP_K_MIN', 'MEMORY_SOURCE_CLASSES',
    'MEMORY_STATUSES', 'MEMORY_STATUS_REASONS', 'MEMORY_SUPERSEDED_BY_SHAPES',
    'MEMORY_TAG_MAX_CHARS', 'MEMORY_TAG_MAX_ITEMS', 'MEMORY_TRIGGER_MAX_CHARS',
    'MEMORY_TRUST_CLASSES', 'context_item_source_class', 'context_item_trust_class',
    'MEMORY_RECORD_AS_NEW', 'MEMORY_VERDICTS', 'MEMORY_VERIFIED_BY_ACCEPTED_RESULT',
    'lesson_trust_class', 'memory_trust_class', 'normalize_memory_verdict',
    'normalize_memory_lifecycle', 'normalize_memory_payload', 'normalize_memory_search',
    'normalize_memory_tags', 'normalize_memory_trigger', 'normalize_memory_updates',
    'normalize_merge_memory_ids', 'normalize_superseded_by', 'truncate_utf8',
    'validate_memory_id',
]
