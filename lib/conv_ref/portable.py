"""Selected-chat archive codec and pure import planner (pure-Rust codec)."""
from __future__ import annotations

import base64
from collections.abc import Mapping
from dataclasses import dataclass

from lib.billing import _rust_bridge

FORMAT = 'tofu.selected-chats.v1'


def _read_all_messages(conversation_id, *, user_id):
    from ._export import _read_all_messages as read
    return read(conversation_id, user_id=user_id)


class PortableChatError(ValueError):
    """Invalid, incomplete or conflicting portability input."""


@dataclass(frozen=True)
class ChatImport:
    source_id: str
    conversation_id: str
    revision: int
    content_hash: str
    document: bytes


@dataclass(frozen=True)
class ValidatedPackage:
    chats: tuple[ChatImport, ...]
    originals: tuple[tuple[str, bytes], ...]


def _original(document_id, *, user_id):
    from lib.knowledge import read_source_path
    path = read_source_path(document_id, user_id=user_id)
    if path is None:
        raise PortableChatError('attachment_original_missing')
    from lib.artifacts.file_snapshot import read_project_snapshot
    try:
        snapshot = read_project_snapshot(
            str(path), [str(path.parent)],
            include_bytes=True, fingerprint=False, allow_empty=True,
        )
        return snapshot.content
    except (OSError, ValueError) as exc:
        raise PortableChatError('attachment_original_unreadable') from exc


def _to_validated(data: dict) -> ValidatedPackage:
    chats = tuple(
        ChatImport(
            c['source_id'], c['conversation_id'], int(c['revision']),
            c['content_hash'], c['document'].encode('ascii'),
        )
        for c in data['chats']
    )
    originals = tuple((k, base64.b64decode(v.encode('ascii'))) for k, v in data['originals'])
    return ValidatedPackage(chats, originals)


def _from_validated(validated: ValidatedPackage) -> tuple[list[dict], list[list[str]]]:
    chats = [
        {
            'source_id': c.source_id,
            'conversation_id': c.conversation_id,
            'revision': c.revision,
            'content_hash': c.content_hash,
            'document': c.document.decode('ascii'),
        }
        for c in validated.chats
    ]
    originals = [[k, base64.b64encode(v).decode('ascii')] for k, v in validated.originals]
    return chats, originals


def export_selected(*, source_id: str, user_id: int, conversation_ids,
                    approved_original_ids=(), project_labels: Mapping[str, str] | None = None):
    """Return deterministic archive bytes; caller supplies stable source namespace."""
    if type(user_id) is not int or user_id <= 0:
        raise PortableChatError('invalid_owner')
    ids = sorted(set(conversation_ids))
    approved = set(approved_original_ids)
    chats, all_blobs, used_originals, loaded_origs_b64 = [], {}, set(), {}
    for conversation_id in ids:
        snapshot, messages = _read_all_messages(conversation_id, user_id=user_id)
        for msg in messages:
            if type(msg) is dict:
                for att in msg.get('attachments') or []:
                    if type(att) is dict:
                        doc_id = att.get('attachmentId')
                        if isinstance(doc_id, str) and doc_id in approved and doc_id not in loaded_origs_b64:
                            loaded_origs_b64[doc_id] = base64.b64encode(
                                _original(doc_id, user_id=user_id)
                            ).decode('ascii')
        proj = _rust_bridge.call('convref_portable_project_messages', {
            'messages': messages,
            'approved': sorted(approved),
            'originals_b64': loaded_origs_b64,
        })
        all_blobs.update(proj['blobs'])
        used_originals.update(proj['used_originals'])
        chats.append({
            'id': conversation_id,
            'revision': snapshot['rev'],
            'title': snapshot.get('title') or '',
            'projectLabel': (project_labels or {}).get(conversation_id, ''),
            'messages': proj['messages'],
        })
    if used_originals != approved:
        raise PortableChatError('approved_attachment_not_in_selection')
    b64 = _rust_bridge.call('convref_portable_build_archive', {
        'source_id': source_id, 'chats': chats, 'blobs': all_blobs,
    })
    return base64.b64decode(b64.encode('ascii'))


def validate_package(raw: bytes) -> ValidatedPackage:
    """Validate all structure, identities and bytes before producing any plan."""
    if type(raw) is not bytes:
        raise PortableChatError('malformed_package')
    data = _rust_bridge.call('convref_portable_validate_package', {
        'raw_b64': base64.b64encode(raw).decode('ascii'),
    })
    return _to_validated(data)


def plan_import(raw: bytes, *, existing: Mapping[tuple[str, str], str]) -> ValidatedPackage:
    return _plan(validate_package(raw), existing)


def import_selected(raw: bytes, *, user_id: int, transaction) -> ValidatedPackage:
    if type(user_id) is not int or user_id <= 0:
        raise PortableChatError('invalid_owner')
    validated = validate_package(raw)
    identities = tuple((c.source_id, c.conversation_id) for c in validated.chats)
    with transaction(user_id=user_id) as destination:
        additions = _plan(validated, destination.lock_provenance(identities))
        if additions.chats:
            destination.insert_passive_batch(additions)
    return additions


def _plan(validated: ValidatedPackage, existing):
    chats, originals = _from_validated(validated)
    existing_rows = [[k[0], k[1], v] for k, v in existing.items()]
    res = _rust_bridge.call('convref_portable_plan_import', {
        'chats': chats, 'originals': originals, 'existing': existing_rows,
    })
    return _to_validated(res)
