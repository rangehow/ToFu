"""Publish a validated selected-chat batch through the selected authority."""
from __future__ import annotations

import time
import uuid

from lib.billing import _rust_bridge

from .portable import PortableChatError, validate_package


def restore_selected(raw: bytes, *, user_id: int, client=None):
    """Validate before staging files, then use one owner-scoped command."""
    if type(user_id) is not int or user_id <= 0:
        raise PortableChatError('invalid_owner')
    package = validate_package(raw)
    chats = [_chat_payload(chat, user_id) for chat in package.chats]
    if client is None:
        from lib.storage import get_storage_client
        client = get_storage_client(write=True)
    from lib.knowledge.store import publish_portable_originals

    verified = _verify_existing_originals(package, user_id=user_id, client=client)
    command_id = _command_id()

    def publish(documents):
        receipt = client.command(
            'conversation.portable_import',
            _command_payload(user_id, chats, documents, verified),
            command_id=command_id,
        )
        _validate_receipt(receipt, chats, documents)
        return receipt

    return publish_portable_originals(
        ((digest, content) for digest, content in package.originals if digest not in verified),
        user_id=user_id, now=time.time(), publish=publish,
    )


def _command_payload(user_id, chats, documents, verified):
    return {'user_id': user_id, 'chats': chats, 'documents': documents,
            'verified_originals': verified}


def _command_id():
    return f'portable-import-{uuid.uuid4().hex}'


def check_text_import_frame(package, *, user_id, client):
    check = getattr(client, 'check_command_frame', None)
    if check is not None:
        chats = [_chat_payload(chat, user_id) for chat in package.chats]
        check('conversation.portable_import', _command_payload(user_id, chats, [], {}),
              command_id=_command_id())


def preview_selected(package, *, user_id: int, client):
    """Read owned headers, without staging or commands."""
    chats = [_chat_payload(chat, user_id) for chat in package.chats]
    rows = [
        client.query('conversation.get', {
            'user_id': user_id, 'conv_id': chat['conversation_id'], 'derive_messages': False,
        })
        for chat in chats
    ]
    return _rust_bridge.call('convref_portable_preview_classify', {
        'chats': chats, 'rows': rows, 'originals_count': len(package.originals),
    }, sanitize=True)


def _verify_existing_originals(package, *, user_id, client):
    from lib.knowledge.store import KnowledgeIngestError, verify_portable_original
    verified = {}
    for digest, content in package.originals:
        existing = client.query('knowledge.document.find_digest', {
            'user_id': user_id, 'sha256': digest,
        })
        if existing is not None:
            try:
                verified[digest] = verify_portable_original(
                    existing, user_id=user_id, digest=digest, size=len(content),
                )
            except KnowledgeIngestError as exc:
                raise PortableChatError('attachment_original_missing_or_invalid') from exc
    return verified


def _validate_receipt(receipt, chats, documents):
    _rust_bridge.call('convref_portable_validate_receipt', {
        'receipt': receipt, 'chats': chats, 'documents': documents,
    }, sanitize=True)


def _chat_payload(chat, user_id):
    return _rust_bridge.call('convref_portable_chat_payload', {
        'chat': {
            'source_id': chat.source_id,
            'conversation_id': chat.conversation_id,
            'revision': chat.revision,
            'content_hash': chat.content_hash,
            'document': chat.document.decode('ascii'),
        },
        'user_id': user_id,
    })
