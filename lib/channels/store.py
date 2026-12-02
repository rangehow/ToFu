"""Owner-scoped durable channel state over the portable record store (Rust transitions & key hashing)."""
from __future__ import annotations

import copy
import time
import uuid
from collections.abc import Callable, Iterator
from typing import Any

from lib.agent_core.storage_errors import StorageError
from lib.channels._rust_bridge import call as _rust
from lib.channels.model import (
    LIMITS, NAMESPACE, ChannelChange, ChannelError, ChannelEvent, OutboxItem, ThreadKey, order_key,
)
from lib.identity import require_user_id

_RECORD_LIST_MAX = 1000
_KEY_END = '~'


def now_ms() -> int:
    return int(time.time() * 1000)


def _digest(value: str) -> str:
    return _rust('channels.store.digest', {'value': value})['digest']


def is_conflict(error: BaseException) -> bool:
    return isinstance(error, StorageError) and error.code == 'database_conflict'


class ChannelStore:
    """Repository for one owner's channel state; stateless between calls."""

    def __init__(self, owner: int, *, client: Callable[..., Any] | None = None):
        self.owner = require_user_id(owner, context='channel store owner')
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self._client = client
        self._root = f'u{self.owner}/'

    def _get(self, key: str) -> tuple[dict[str, Any] | None, int]:
        row = self._client().query('record.get', {'namespace': NAMESPACE, 'key': key})
        if not isinstance(row, dict):
            return None, 0
        value = row.get('value')
        return (copy.deepcopy(value) if isinstance(value, dict) else None), int(row.get('version') or 0)

    def _put(self, key: str, value: dict[str, Any], expected_version: int) -> int:
        receipt = self._client(write=True).command(
            'record.put', {'namespace': NAMESPACE, 'key': key, 'value': value,
                           'expected_version': expected_version},
            'channels:' + uuid.uuid4().hex)
        return int((receipt or {}).get('version') or expected_version + 1)

    def _delete(self, key: str, expected_version: int) -> None:
        self._client(write=True).command(
            'record.delete', {'namespace': NAMESPACE, 'key': key, 'expected_version': expected_version},
            'channels:' + uuid.uuid4().hex)

    def _list(self, prefix: str, *, after: str = '', before: str = '',
              limit: int = _RECORD_LIST_MAX, include_value: bool = True) -> list[dict[str, Any]]:
        payload: dict[str, Any] = {'namespace': NAMESPACE, 'prefix': prefix, 'limit': limit,
                                   'include_value': include_value}
        if after:
            payload['after_key'] = after
        if before:
            payload['before_key'] = before
        rows = self._client().query('record.list', payload)
        return [row for row in rows or [] if isinstance(row, dict)]

    def _scan(self, prefix: str) -> Iterator[dict[str, Any]]:
        after = ''
        while True:
            rows = self._list(prefix, after=after)
            yield from rows
            if len(rows) < _RECORD_LIST_MAX:
                return
            after = rows[-1]['key']

    def _update(self, key: str, change: Callable[[dict[str, Any] | None], dict[str, Any] | None]
                ) -> dict[str, Any] | None:
        while True:
            current, version = self._get(key)
            value = change(copy.deepcopy(current))
            if value is None or value == current:
                return current
            try:
                self._put(key, value, version)
                return value
            except StorageError as error:
                if not is_conflict(error):
                    raise

    def _account_key(self, channel: str) -> str:
        return f'{self._root}account/{channel}'

    def _thread_key(self, thread: ThreadKey | str) -> str:
        return f'{self._root}thread/{thread}'

    def _event_prefix(self, thread: ThreadKey | str) -> str:
        return f'{self._root}event/{thread}/'

    def _event_key(self, thread: ThreadKey | str, external_id: str) -> str:
        return self._event_prefix(thread) + order_key(external_id)

    def _subscription_prefix(self, conversation_id: str) -> str:
        return f'{self._root}subscription/{_digest(conversation_id)}/'

    def _outbox_key(self, item_id: str) -> str:
        return f'{self._root}outbox/{item_id}'

    def _active_prefix(self, thread: ThreadKey | str | None = None, channel: str | None = None) -> str:
        if thread is not None:
            return f'{self._root}outbox-active/{thread}/'
        return f'{self._root}outbox-active/' + (f'{channel}:' if channel else '')

    def _echo_key(self, channel: str, kind: str, value: str) -> str:
        return f'{self._root}echo/{channel}/{kind}/{_digest(value.lower())}'

    def _audit_prefix(self, channel: str) -> str:
        return f'{self._root}audit/{channel}/'

    def _audit_key(self, item: OutboxItem) -> str:
        return self._audit_prefix(ThreadKey.parse(item.thread).channel) + f'{item.created_at_ms:020d}-{item.id}'

    def _batch_key(self, command_id: str) -> str:
        return f'{self._root}batch/{_digest(command_id)}'

    def account(self, channel: str) -> dict[str, Any] | None:
        return self._get(self._account_key(channel))[0]

    def accounts(self) -> list[dict[str, Any]]:
        return [row['value'] for row in self._list(f'{self._root}account/') if isinstance(row.get('value'), dict)]

    def update_account(self, channel: str, change: Callable[[dict[str, Any]], dict[str, Any]]) -> dict[str, Any]:
        def apply(current):
            base = current or {'channel': channel, 'enabled': False, 'identity': None,
                               'commandChat': None, 'frontierAtMs': None,
                               'status': {'state': 'disabled', 'detail': '',
                                          'updatedAtMs': now_ms(), 'connectedAtMs': None}}
            return change(base)
        return self._update(self._account_key(channel), apply)

    def set_status(self, channel: str, state: str, detail: str = '', *,
                   connected_at_ms: int | None = None,
                   when: Callable[[dict[str, Any]], bool] | None = None) -> dict[str, Any]:
        def change(account):
            if when is not None and not when(account):
                return account
            res = _rust('channels.store.set_status', {
                'account': account, 'state': state, 'detail': detail,
                'connected_at_ms': connected_at_ms, 'now_ms': now_ms(),
            })
            return res['account'] if res['changed'] else account
        return self.update_account(channel, change)

    def thread(self, thread: ThreadKey) -> dict[str, Any] | None:
        return self._get(self._thread_key(thread))[0]

    def update_thread(self, thread: ThreadKey, change: Callable[[dict[str, Any]], dict[str, Any]]) -> dict[str, Any]:
        def apply(current):
            base = current or {'key': str(thread), 'kind': thread.kind, 'title': '',
                               'mode': None, 'replyPolicy': None, 'subscribers': [],
                               'watermark': None, 'sinceMs': None, 'lastEventAtMs': None}
            return change(base)
        return self._update(self._thread_key(thread), apply)

    def thread_page(self, *, after: str = '', channel: str | None = None) -> tuple[list[dict[str, Any]], str | None]:
        prefix = f'{self._root}thread/'
        scope = prefix + (f'{channel}:' if channel else '')
        limit = LIMITS['threadPageItems']
        start = prefix + after if after else ''
        if start and not start.startswith(scope):
            raise ChannelError('invalid_cursor', 'The cursor belongs to another channel')
        rows = self._list(scope, after=start, limit=limit)
        items = [row['value'] for row in rows if isinstance(row.get('value'), dict)]
        return items, (rows[-1]['key'][len(prefix):] if len(rows) == limit else None)

    def threads(self, channel: str) -> Iterator[dict[str, Any]]:
        for row in self._scan(f'{self._root}thread/{channel}:'):
            if isinstance(row.get('value'), dict):
                yield row['value']

    def event(self, thread: ThreadKey, external_id: str) -> dict[str, Any] | None:
        return self._get(self._event_key(thread, external_id))[0]

    def claim_event(self, event: ChannelEvent, disposition: str) -> tuple[dict[str, Any], bool]:
        key = self._event_key(event.thread, event.external_id)
        record = {**event.to_record(), 'disposition': disposition, 'state': 'pending',
                  'deliveries': [], 'recordedAtMs': now_ms()}
        try:
            self._put(key, record, 0)
            return record, True
        except StorageError as error:
            if not is_conflict(error):
                raise
        existing, _ = self._get(key)
        if existing is None:
            raise StorageError('database_conflict', 'Channel event claim changed concurrently')
        return existing, False

    def record_event_media(self, event: ChannelEvent, media: list[dict[str, Any]]) -> None:
        def change(current):
            if current is None:
                raise ChannelError('event_missing', 'Recorded channel event disappeared')
            current['media'] = media
            return current
        self._update(self._event_key(event.thread, event.external_id), change)

    def record_delivery(self, event: ChannelEvent, delivery: dict[str, Any]) -> list[dict[str, Any]]:
        def change(current):
            if current is None:
                raise ChannelError('event_missing', 'Recorded channel event disappeared')
            current['deliveries'] = [*(current.get('deliveries') or []), delivery]
            return current
        return list(self._update(self._event_key(event.thread, event.external_id), change)['deliveries'])

    def mark_routed(self, event: ChannelEvent) -> None:
        def change(current):
            if current is None:
                raise ChannelError('event_missing', 'Recorded channel event disappeared')
            current['state'] = 'routed'
            return current
        self._update(self._event_key(event.thread, event.external_id), change)

    def record_change(self, change: ChannelChange) -> str:
        if not change.target:
            return 'dropped'
        outcome: list[str] = []
        wire = {'kind': change.kind, 'change_id': change.change_id, 'sender_id': change.sender_id,
                'text': change.text, 'sent_at_ms': change.sent_at_ms}

        def apply(current):
            res = _rust('channels.store.record_change', {'current': current, 'change': wire, 'now_ms': now_ms()})
            outcome.append(res['outcome'])
            return res['record']
        self._update(self._event_key(change.thread, change.target), apply)
        return outcome[-1]

    def provider_message_alias(self, channel: str, provider_id: str) -> str | None:
        current, _ = self._get(f'{self._root}msgid/{channel}/{_digest(provider_id)}')
        return str(current['externalId']) if current else None

    def provider_message_id(self, channel: str, provider_id: str, mint: Callable[[], str]) -> str:
        key = f'{self._root}msgid/{channel}/{_digest(provider_id)}'
        current, version = self._get(key)
        if current is None:
            minted = mint()
            try:
                self._put(key, {'externalId': minted}, version)
                return minted
            except StorageError as error:
                if not is_conflict(error):
                    raise
            current, _ = self._get(key)
            if current is None:
                raise StorageError('database_conflict', 'Provider message alias changed concurrently')
        return str(current['externalId'])

    def event_page(self, thread: ThreadKey, *, before: str = '') -> tuple[list[dict[str, Any]], str | None]:
        prefix = self._event_prefix(thread)
        limit = LIMITS['readPageEvents']
        rows = self._list(prefix, before=prefix + (before if before else _KEY_END), limit=limit)
        items = [row['value'] for row in rows if isinstance(row.get('value'), dict)]
        return items, (rows[-1]['key'][len(prefix):] if len(rows) == limit else None)

    def subscribe(self, thread: ThreadKey, conversation_id: str) -> dict[str, Any]:
        record = self.update_thread(thread, lambda value: value if conversation_id in value['subscribers']
                                    else {**value, 'subscribers': sorted({*value['subscribers'], conversation_id})})
        key = self._subscription_prefix(conversation_id) + str(thread)
        current, version = self._get(key)
        if current is None:
            try:
                self._put(key, {'conversationId': conversation_id, 'thread': str(thread), 'since': now_ms()}, version)
            except StorageError as error:
                if not is_conflict(error):
                    raise
        return record

    def unsubscribe(self, thread: ThreadKey, conversation_id: str) -> dict[str, Any]:
        record = self.update_thread(thread, lambda value: {
            **value, 'subscribers': [c for c in value['subscribers'] if c != conversation_id]})
        key = self._subscription_prefix(conversation_id) + str(thread)
        current, version = self._get(key)
        if current is not None:
            try:
                self._delete(key, version)
            except StorageError as error:
                if not is_conflict(error):
                    raise
        return record

    def subscribed_threads(self, conversation_id: str) -> list[str]:
        threads = []
        for row in self._scan(self._subscription_prefix(conversation_id)):
            value = row.get('value') or {}
            if value.get('conversationId') != conversation_id:
                continue
            try:
                thread = ThreadKey.parse(value.get('thread'))
            except ChannelError:
                continue
            if conversation_id in ((self.thread(thread) or {}).get('subscribers') or []):
                threads.append(str(thread))
        return threads

    @staticmethod
    def outbox_item_id(owner: int, thread: str, idempotency_key: str) -> str:
        return _rust('channels.store.outbox_item_id', {
            'owner': int(owner), 'thread': thread, 'idempotency_key': idempotency_key,
        })['item_id']

    def outbox_item(self, item_id: str) -> tuple[OutboxItem | None, int]:
        value, version = self._get(self._outbox_key(item_id))
        return (OutboxItem.from_record(value) if value else None), version

    def create_outbox_item(self, item: OutboxItem, *, audit: bool = False) -> tuple[OutboxItem, bool]:
        try:
            self._put(self._outbox_key(item.id), item.to_record(), 0)
        except StorageError as error:
            if not is_conflict(error):
                raise
            existing, _ = self.outbox_item(item.id)
            if existing is None:
                raise
            if existing.state not in ('sent', 'discarded'):
                self._index_active(existing)
            if audit:
                self._index_audit(existing)
            return existing, False
        self._index_active(item)
        if audit:
            self._index_audit(item)
        return item, True

    def _index_audit(self, item: OutboxItem) -> None:
        key = self._audit_key(item)
        current, version = self._get(key)
        if current is None:
            try:
                self._put(key, {'itemId': item.id}, version)
            except StorageError as error:
                if not is_conflict(error):
                    raise

    def audit_page(self, channel: str, *, before: str = '') -> tuple[list[OutboxItem], str | None]:
        prefix = self._audit_prefix(channel)
        limit = LIMITS['readPageEvents']
        rows = self._list(prefix, before=prefix + (before if before else _KEY_END), limit=limit)
        items = []
        for row in rows:
            item, _ = self.outbox_item(str((row.get('value') or {}).get('itemId') or ''))
            if item is not None:
                items.append(item)
        return items, (rows[-1]['key'][len(prefix):] if len(rows) == limit else None)

    def record_batch(self, command_id: str, conversation_id: str, event_ids: list[str]) -> None:
        key = self._batch_key(command_id)
        current, version = self._get(key)
        if current is None:
            try:
                self._put(key, {'commandId': command_id, 'conversationId': conversation_id,
                                'eventIds': list(event_ids)}, version)
            except StorageError as error:
                if not is_conflict(error):
                    raise

    def batch(self, command_id: str) -> dict[str, Any] | None:
        record = self._get(self._batch_key(command_id))[0]
        return record if record and record.get('commandId') == command_id else None

    def save_outbox_item(self, item: OutboxItem, expected_version: int) -> int:
        item.updated_at_ms = now_ms()
        version = self._put(self._outbox_key(item.id), item.to_record(), expected_version)
        if item.state in ('sent', 'discarded'):
            self._unindex_active(item)
        else:
            self._index_active(item)
        return version

    def next_queue_seq(self, thread: ThreadKey) -> int:
        record = self.update_thread(thread, lambda value: {**value, 'outboxSeq': int(value.get('outboxSeq') or 0) + 1})
        return int(record['outboxSeq'])

    def _active_key(self, item: OutboxItem) -> str:
        return self._active_prefix(item.thread) + f'{item.queue_seq:020d}-{item.id}'

    def _index_active(self, item: OutboxItem) -> None:
        for row in self._scan(self._active_prefix(item.thread)):
            if (row.get('value') or {}).get('itemId') == item.id and row['key'] != self._active_key(item):
                self._delete_quietly(row['key'], int(row.get('version') or 0))
        key = self._active_key(item)
        current, version = self._get(key)
        if current is None:
            try:
                self._put(key, {'itemId': item.id}, version)
            except StorageError as error:
                if not is_conflict(error):
                    raise

    def _unindex_active(self, item: OutboxItem) -> None:
        for row in self._scan(self._active_prefix(item.thread)):
            if (row.get('value') or {}).get('itemId') == item.id:
                self._delete_quietly(row['key'], int(row.get('version') or 0))

    def _delete_quietly(self, key: str, version: int) -> None:
        try:
            self._delete(key, version)
        except StorageError as error:
            if not is_conflict(error):
                raise

    def active_outbox(self, thread: ThreadKey | str | None = None, *,
                      channel: str | None = None) -> list[OutboxItem]:
        items, seen = [], set()
        for row in self._scan(self._active_prefix(thread, channel)):
            item_id = (row.get('value') or {}).get('itemId')
            if not item_id or item_id in seen:
                continue
            seen.add(item_id)
            item, _ = self.outbox_item(item_id)
            if item is not None and item.state not in ('sent', 'discarded'):
                items.append(item)
        return items

    def remember_echo(self, channel: str, item_id: str, *, external_id: str | None,
                      client_id: str | None) -> None:
        for kind, value in (('mid', external_id), ('uuid', client_id)):
            if not value:
                continue
            key = self._echo_key(channel, kind, value)
            current, version = self._get(key)
            if current is None:
                try:
                    self._put(key, {'itemId': item_id, 'value': value}, version)
                except StorageError as error:
                    if not is_conflict(error):
                        raise

    def echo_item(self, channel: str, *, external_id: str = '', client_id: str = '') -> str | None:
        for kind, value in (('mid', external_id), ('uuid', client_id)):
            if not value:
                continue
            record, _ = self._get(self._echo_key(channel, kind, value))
            if record and record.get('value', '').lower() == value.lower():
                return str(record.get('itemId') or '')
        return None


__all__ = ['ChannelStore', 'is_conflict', 'now_ms']
