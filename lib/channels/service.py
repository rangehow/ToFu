"""Channel application service: owner-facing views and commands (single-path Rust cutover)."""
from __future__ import annotations

from typing import Any

from lib.channels import outbox
from lib.channels._rust_bridge import call as _rust
from lib.channels.model import ChannelError, OutboxItem, ThreadKey
from lib.channels.store import ChannelStore, now_ms

CHANNEL = 'dx'
_UNSET = object()


def _store(owner: int, store: ChannelStore | None) -> ChannelStore:
    return store or ChannelStore(owner)


def _dx():
    from lib.channels.adapters import require_channel_adapter
    return require_channel_adapter(CHANNEL)


def account_view(owner: int, *, store: ChannelStore | None = None) -> dict[str, Any]:
    return _dx().account_view(owner, store=store)


def update_account(owner: int, update: dict[str, Any], *, store: ChannelStore | None = None,
                   robot_probe=None) -> dict[str, Any]:
    return _dx().update_account(owner, update, store=store, robot_probe=robot_probe)


def create_command_chat(owner: int, *, store: ChannelStore | None = None,
                        group_creator=None, robot_factory=None) -> dict[str, Any]:
    return _dx().create_command_chat(owner, store=store, group_creator=group_creator, robot_factory=robot_factory)


def _owner_note(value: Any) -> str:
    return _rust('channels.service.owner_note', {'value': value})['note']


def thread_view(record: dict[str, Any], account: dict[str, Any] | None) -> dict[str, Any]:
    return _rust('channels.service.thread_view', {'record': record, 'account': account})['view']


def thread_page(owner: int, *, cursor: str = '', mode: str | None = None,
                channel: str | None = None, store: ChannelStore | None = None) -> dict[str, Any]:
    store = _store(owner, store)
    if channel is not None:
        _rust('channels.service.validate_channel', {'channel': channel})
    records, following = store.thread_page(after=cursor, channel=channel)
    accounts: dict[str, dict[str, Any] | None] = {}
    items = []
    for record in records:
        name = ThreadKey.parse(record['key']).channel
        if name not in accounts:
            accounts[name] = store.account(name)
        items.append(thread_view(record, accounts[name]))
    if mode:
        items = [item for item in items if item['mode'] == mode]
    return {'items': items, 'nextCursor': following}


def configure_thread(owner: int, thread: str, *, mode: Any = _UNSET, reply_policy: Any = _UNSET,
                     note: Any = _UNSET, store: ChannelStore | None = None) -> dict[str, Any]:
    store = _store(owner, store)
    has_mode, has_rp, has_note = mode is not _UNSET, reply_policy is not _UNSET, note is not _UNSET
    validated = _rust('channels.service.validate_configure_thread', {
        'thread': thread, 'has_mode': has_mode, 'mode': None if not has_mode else mode,
        'has_reply_policy': has_rp, 'reply_policy': None if not has_rp else reply_policy,
        'has_note': has_note, 'note': None if not has_note else note,
    })
    th = validated['thread']
    key = ThreadKey(th['channel'], th['kind'], th['external_id'])
    account = store.account(key.channel)
    updated = store.update_thread(key, lambda value: _rust('channels.service.apply_configure_thread', {
        'thread': str(key), 'current': value, 'account': account,
        'has_mode': has_mode, 'mode': None if not has_mode else mode,
        'has_reply_policy': has_rp, 'reply_policy': None if not has_rp else reply_policy,
        'has_note': has_note, 'clean_note': validated['clean_note'], 'now_ms': now_ms(),
    })['record'])
    return thread_view(updated, account)


def subscribe(owner: int, thread: str, conversation_id: str, *,
              store: ChannelStore | None = None) -> dict[str, Any]:
    store = _store(owner, store)
    key = ThreadKey.parse(thread)
    _require_owned_conversation(store.owner, conversation_id)
    return thread_view(store.subscribe(key, conversation_id), store.account(key.channel))


def unsubscribe(owner: int, thread: str, conversation_id: str, *,
                store: ChannelStore | None = None) -> dict[str, Any]:
    store = _store(owner, store)
    key = ThreadKey.parse(thread)
    return thread_view(store.unsubscribe(key, conversation_id), store.account(key.channel))


def _require_owned_conversation(owner: int, conversation_id: str) -> None:
    from lib.conversations.repository import ConversationRepository
    if not isinstance(conversation_id, str) or not 1 <= len(conversation_id) <= 256:
        raise ChannelError('invalid_conversation', 'A conversation ID is required')
    snapshot = ConversationRepository().get(conversation_id, user_id=owner, include_messages=False)
    settings = (snapshot.metadata.get('settings') if snapshot else None) or {}
    if snapshot is None or settings.get('archived') or settings.get('readOnly'):
        raise ChannelError('conversation_unavailable', 'Subscriber must be an active conversation of this owner')


def _titles(store: ChannelStore, items: list[OutboxItem]) -> dict[str, str]:
    titles = {}
    for item in items:
        if item.thread not in titles:
            titles[item.thread] = (store.thread(ThreadKey.parse(item.thread)) or {}).get('title') or ''
    return titles


def outbox_page(owner: int, *, thread: str | None = None, channel: str | None = None,
                store: ChannelStore | None = None) -> dict[str, Any]:
    store = _store(owner, store)
    if channel is not None:
        _rust('channels.service.validate_channel', {'channel': channel})
    items = store.active_outbox(str(ThreadKey.parse(thread)) if thread else None, channel=channel)
    titles = _titles(store, items)
    return {'items': [item.view(titles[item.thread]) for item in items]}


def outbox_item_view(owner: int, item_id: str, *, store: ChannelStore | None = None) -> dict[str, Any]:
    store = _store(owner, store)
    item, _ = store.outbox_item(item_id)
    if item is None:
        raise ChannelError('not_found', 'Outbox item not found')
    return item.view(_titles(store, [item])[item.thread])


def outbox_attachment(owner: int, item_id: str, index: int, *,
                      store: ChannelStore | None = None) -> tuple[bytes, str]:
    store = _store(owner, store)
    item, _ = store.outbox_item(item_id)
    records = (item.extra.get('attachments') if item is not None else None) or []
    if not 0 <= index < len(records) or records[index]['kind'] != 'image' \
            or records[index].get('renditionOf') is not None:
        raise ChannelError('not_found', 'No original image at that position of the outbox item')
    from lib.channels.attachments import read_original
    return read_original(records[index], owner=store.owner), records[index]['type']


def decide_outbox(owner: int, item_id: str, decision: str, *, by: str = 'owner_settings',
                  turn_id: str = '', store: ChannelStore | None = None) -> dict[str, Any]:
    store = _store(owner, store)
    if decision == 'approve':
        item = outbox.approve(store.owner, item_id, by=by, turn_id=turn_id, store=store)
    elif decision == 'discard':
        item = outbox.discard(store.owner, item_id, by=by, turn_id=turn_id, store=store)
    else:
        raise ChannelError('invalid_decision', 'decision must be approve or discard')
    return item.view(_titles(store, [item])[item.thread])


def audit_page(owner: int, *, channel: str, before: str = '',
               store: ChannelStore | None = None) -> dict[str, Any]:
    store = _store(owner, store)
    _rust('channels.service.validate_channel', {'channel': channel})
    if not isinstance(before, str) or len(before) > 512:
        raise ChannelError('invalid_cursor', 'The cursor is not valid')
    items, following = store.audit_page(channel, before=before)
    titles = _titles(store, items)
    return {'items': [item.view(titles[item.thread]) for item in items], 'nextBefore': following}


__all__ = ['account_view', 'audit_page', 'configure_thread', 'create_command_chat',
           'decide_outbox', 'outbox_attachment', 'outbox_item_view', 'outbox_page', 'subscribe',
           'thread_page', 'thread_view', 'unsubscribe', 'update_account']
