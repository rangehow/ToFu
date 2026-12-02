"""Durable channel outbox (C5) — single-path pure-Rust state machine & thin storage/sender I/O shell."""
from __future__ import annotations

import hashlib
import os
import tempfile
import threading
from collections.abc import Callable
from typing import Any, Protocol
from uuid import uuid4

from lib.agent_core.storage_errors import StorageError
from lib.channels._rust_bridge import call as _rust
from lib.channels.model import ChannelError, ChannelEvent, OutboxItem, ThreadKey
from lib.channels.policy import is_command_chat
from lib.channels.store import ChannelStore, is_conflict, now_ms
from lib.log import get_logger

logger = get_logger(__name__)

DEFINITE_SEND_FAILURES = frozenset({
    'invalid_input', 'context_expired', 'unsupported_target', 'reply_target_not_found',
    'reply_target_lookup_failed', 'sdk_not_found', 'auth_failed', 'forbidden', 'attachment_rejected',
})
DEFERRED_SEND_CODES = frozenset({'not_connected', 'rate_limited'})
ROBOT_ECHO = '-'
_TEXT = -1
_UNCONFIRMED = ('needs_owner_confirmation', 'history_failed')


class OutboxSender(Protocol):
    def send(self, thread: ThreadKey, text: str, *, marker: str,
             reply_to_external_id: str | None) -> dict[str, Any]: ...
    def history_since(self, thread: ThreadKey, since_ms: int) -> list[ChannelEvent]: ...
    def send_attachment(self, thread: ThreadKey, path: str, *, kind: str, marker: str) -> dict[str, Any]: ...
    def history_from(self, thread: ThreadKey, external_id: str) -> list[ChannelEvent]: ...
    def max_text_bytes(self, thread: ThreadKey) -> int | None: ...


_EXECUTORS: dict[tuple[int, str], Callable[[], None]] = {}
_EXECUTORS_GUARD = threading.Lock()


def register_executor(owner: int, wake: Callable[[], None] | None, *, channel: str) -> None:
    with _EXECUTORS_GUARD:
        if wake is None:
            _EXECUTORS.pop((int(owner), channel), None)
        else:
            _EXECUTORS[(int(owner), channel)] = wake


def unregister_executor(owner: int, wake: Callable[[], None], *, channel: str) -> bool:
    key = (int(owner), channel)
    with _EXECUTORS_GUARD:
        if _EXECUTORS.get(key) is not wake:
            return False
        del _EXECUTORS[key]
        return True


def local_executor(owner: int, channel: str) -> bool:
    with _EXECUTORS_GUARD:
        return (int(owner), channel) in _EXECUTORS


def local_executor_channels(owner: int) -> list[str]:
    with _EXECUTORS_GUARD:
        return sorted(ch for (key_owner, ch) in _EXECUTORS if key_owner == int(owner))


def wake_local_executors(owner: int, channel: str | None = None) -> bool:
    with _EXECUTORS_GUARD:
        wakes = [wake for (key_owner, key_ch), wake in _EXECUTORS.items()
                 if key_owner == int(owner) and channel in (None, key_ch)]
    for wake in wakes:
        wake()
    return bool(wakes)


def _hosts_channel_executors() -> bool:
    from lib.process_roles import CAPABILITY_SCHEDULED_JOBS, process_role_has
    from runtime_guards import load_deployment_configuration
    return process_role_has(load_deployment_configuration().process_role, CAPABILITY_SCHEDULED_JOBS)


def _wake_resident_executors(owner: int) -> dict | None:
    project = os.environ.get('TOFU_PROJECT_PATH')
    if not project:
        return None
    from lib.tasks_pkg.command_control_runtime import wake_resident_channel_outbox
    return wake_resident_channel_outbox(project, int(owner))


def kick(owner: int, channel: str | None = None) -> None:
    wake_local_executors(int(owner), channel)
    try:
        if not _hosts_channel_executors():
            _wake_resident_executors(int(owner))
    except Exception:
        logger.debug('[Channels] resident channel executor wake unavailable owner=%s', owner, exc_info=True)


def _resident_channels(owner: int) -> set[str] | None:
    project = os.environ.get('TOFU_PROJECT_PATH')
    if not project:
        return None
    try:
        from lib.tasks_pkg.command_control_runtime import resident_channel_state
        answer = resident_channel_state(project, int(owner))
    except Exception:
        logger.debug('[Channels] resident channel executor probe unavailable owner=%s', owner, exc_info=True)
        return None
    return set(answer['channels']) if isinstance(answer, dict) and isinstance(answer.get('channels'), list) else None


def bridge_state(owner: int, channel: str) -> str:
    if local_executor(owner, channel):
        return 'running'
    if _hosts_channel_executors():
        return 'not_hosted'
    remote = _resident_channels(owner)
    return 'unknown' if remote is None else ('running' if channel in remote else 'not_hosted')


def require_bridge(owner: int, channel: str) -> str:
    return _rust('channels.outbox.require_bridge', {
        'state': bridge_state(owner, channel), 'channel': channel,
    })['state']


def _ev_wire(event: ChannelEvent) -> dict[str, Any]:
    return {
        'external_id': event.external_id, 'client_id': event.client_id,
        'outbox_marker': event.outbox_marker, 'sender_id': event.sender_id, 'text': event.text,
    }


def enqueue(owner: int, thread: str, text: str, *, idempotency_key: str,
            origin: dict[str, str], reply_to: str | None = None,
            attachments: list[dict[str, Any]] | None = None, authority: str = 'owner',
            review: frozenset[str] | None = None, needs_approval: bool = False,
            store: ChannelStore | None = None, required_binding: list | None = None,
            require_hosted: bool = False, require_command_chat: bool = False) -> OutboxItem:
    store = store or ChannelStore(owner)
    attachments = [dict(record) for record in attachments or ()]
    key = ThreadKey.parse(thread) if isinstance(thread, str) else None
    account = store.account(key.channel) if key is not None else None
    thread_record = store.thread(key) if key is not None else None
    prep = _rust('channels.outbox.prepare_enqueue', {
        'authority': authority, 'thread': thread, 'text': text,
        'idempotency_key': idempotency_key, 'account': account, 'thread_record': thread_record,
        'attachments': attachments, 'reply_to': reply_to, 'review': sorted(review) if review else [],
        'needs_approval': bool(needs_approval), 'require_command_chat': bool(require_command_chat),
    })
    th = prep['thread']
    key = ThreadKey(th['channel'], th['kind'], th['external_id'])
    state, command = prep['state'], bool(prep['command'])
    if require_hosted and state == 'queued':
        require_bridge(store.owner, key.channel)
    created = now_ms()
    queue_seq = store.next_queue_seq(key) if state == 'queued' else 0
    rec = _rust('channels.outbox.build_enqueue_record', {
        'item_id': ChannelStore.outbox_item_id(store.owner, str(key), idempotency_key),
        'thread': str(key), 'text': text, 'idempotency_key': idempotency_key, 'state': state,
        'decided_by': prep['decided_by'], 'command': command, 'origin': dict(origin),
        'created_at_ms': created, 'queue_seq': queue_seq, 'reply_to': reply_to,
        'reply_external': prep['reply_external'], 'authority': authority,
        'attachments': attachments, 'required_binding': required_binding, 'account': account,
    })['record']
    stored, new = store.create_outbox_item(OutboxItem.from_record(rec), audit=not command)
    if not new:
        _rust('channels.outbox.check_idempotency', {
            'stored': stored.to_record(), 'text': text, 'reply_to': reply_to, 'attachments': attachments,
        })
    if stored.state == 'queued':
        kick(store.owner, key.channel)
    elif stored.state == 'draft':
        _announce_draft(store, stored)
    return stored


def _announce_draft(store: ChannelStore, item: OutboxItem) -> None:
    from lib.channels.assistant import draft_notice_text, notice_command_chat
    channel = ThreadKey.parse(item.thread).channel
    command_chat = notice_command_chat(store, channel)
    binding = item.extra.get('attachmentBinding')
    if (not command_chat or (channel == 'wechat' and item.extra.get('attachments') and not binding)
            or (binding and ThreadKey.parse(command_chat).channel != channel)):
        return
    title = (store.thread(ThreadKey.parse(item.thread)) or {}).get('title') or ''
    try:
        enqueue(store.owner, command_chat, draft_notice_text(item, title),
                idempotency_key='draft-notice:' + item.id, store=store, authority='nonhuman',
                required_binding=binding,
                origin={'kind': 'draft_notice', 'conversationId': str(item.origin.get('conversationId') or ''),
                        'turnId': str(item.origin.get('turnId') or '')})
    except ChannelError as error:
        logger.warning('[Channels] draft notice not enqueued item=%s: %s', item.id, error.code)


def _transition(store: ChannelStore, item_id: str,
                change: Callable[[OutboxItem], OutboxItem | None]) -> OutboxItem:
    while True:
        item, version = store.outbox_item(item_id)
        if item is None:
            raise ChannelError('not_found', 'Outbox item not found')
        updated = change(item)
        if updated is None:
            return item
        try:
            store.save_outbox_item(updated, version)
            return updated
        except StorageError as error:
            if not is_conflict(error):
                raise


def _rust_transition(store: ChannelStore, item_id: str, op: str,
                     payload_fn: Callable[[OutboxItem], dict[str, Any]]) -> tuple[OutboxItem, dict[str, Any]]:
    last: dict[str, Any] = {}

    def change(current: OutboxItem) -> OutboxItem | None:
        nonlocal last
        res = _rust(op, {'record': current.to_record(), **payload_fn(current)})
        last = res
        return OutboxItem.from_record(res['record']) if res.get('changed') else None

    return _transition(store, item_id, change), last


def approve(owner: int, item_id: str, *, by: str = 'owner_settings', turn_id: str = '',
            store: ChannelStore | None = None) -> OutboxItem:
    store = store or ChannelStore(owner)
    position: dict[str, int] = {}

    def payload(cur: OutboxItem) -> dict[str, Any]:
        if cur.state == 'draft' and cur.thread not in position:
            position[cur.thread] = store.next_queue_seq(ThreadKey.parse(cur.thread))
        return {'now_ms': now_ms(), 'queue_seq': position.get(cur.thread, 0), 'by': by, 'turn_id': turn_id}

    item, _ = _rust_transition(store, item_id, 'channels.outbox.transition_approve', payload)
    kick(store.owner, ThreadKey.parse(item.thread).channel)
    return item


def discard(owner: int, item_id: str, *, by: str = 'owner_settings', turn_id: str = '',
            store: ChannelStore | None = None) -> OutboxItem:
    store = store or ChannelStore(owner)
    item, _ = _rust_transition(store, item_id, 'channels.outbox.transition_discard',
                               lambda _: {'now_ms': now_ms(), 'by': by, 'turn_id': turn_id})
    return item


def confirm_echo(store: ChannelStore, item_id: str, *, external_id: str, client_id: str) -> None:
    if not item_id or item_id == '-':
        return
    if _confirm_part(store, item_id, external_id=external_id, client_id=client_id):
        return
    try:
        item, _ = _rust_transition(store, item_id, 'channels.outbox.transition_confirm_echo',
                                   lambda _: {'external_id': external_id, 'client_id': client_id})
    except ChannelError:
        return
    if item.state == 'sent':
        store.remember_echo(item.thread.split(':', 1)[0], item.id, external_id=item.external_id,
                            client_id=item.client_id)


def acknowledged_wechat_part(store: ChannelStore, thread: ThreadKey, message_id: str) -> str | None:
    marker = _rust('channels.outbox.acknowledged_wechat_part', {
        'items': [item.to_record() for item in store.active_outbox(thread)], 'message_id': message_id,
    })['marker']
    return marker if marker is not None else store.echo_item(thread.channel, external_id=message_id)


def sent_message(store: ChannelStore, marker: str, message_id: str, *, thread: ThreadKey
                 ) -> tuple[str, tuple[tuple[str, str], ...], int | None] | None:
    item_id, _ = split_marker(marker)
    item, _ = store.outbox_item(item_id) if item_id and item_id != ROBOT_ECHO else (None, 0)
    if item is None:
        return None
    res = _rust('channels.outbox.sent_message', {
        'record': item.to_record(), 'marker': marker, 'message_id': message_id, 'thread': str(thread),
    })['result']
    if res is None:
        return None
    return res['text'], tuple((a[0], a[1]) for a in res['attachments']), res['sent_at_ms']


def record_robot_texts(store: ChannelStore, item_id: str, texts) -> None:
    values = [str(text) for text in texts]

    def change(item):
        if item.state != 'sending':
            return None
        if values:
            item.extra['robotTexts'] = values
        else:
            item.extra.pop('robotTexts', None)
        return item
    _transition(store, item_id, change)


def record_robot_posted(store: ChannelStore, item_id: str, message_ids) -> None:
    values = [str(value) for value in message_ids]

    def change(item):
        if item.state != 'sending':
            return None
        item.extra['robotPosted'] = values
        return item
    _transition(store, item_id, change)


def robot_echo(store: ChannelStore, event: ChannelEvent) -> bool:
    if store.echo_item(event.channel, external_id=event.external_id) is not None:
        return True
    return any(event.text in (item.extra.get('robotTexts') or ()) for item in store.active_outbox(event.thread))


def _delivery_text(store: ChannelStore, item: OutboxItem) -> str:
    if item.origin.get('kind') not in ('router_receipt', 'router_content', 'router_progress',
                                       'router_reply', 'router_status') or item.extra.get('deliveryTextReady'):
        return item.text
    from lib.conv_config import resolve_translate_target
    from lib.conversations.repository import ConversationRepository
    from lib.translate.display_texts import translate_display_texts
    try:
        snapshot = ConversationRepository().get(
            item.origin.get('conversationId', ''), user_id=store.owner, include_messages=False)
        target = resolve_translate_target((snapshot.metadata.get('settings') if snapshot else None) or {})
        authored = str(item.extra.get('authoredText') or item.text)
        translated = translate_display_texts([authored], target, log_tag='channel-outbox:' + item.id).get(authored)
        text = _rust('channels.outbox.merge_translated_text', {
            'item_text': item.text, 'authored': authored, 'translated': translated,
        })['text']

        def change(current):
            if current.state != 'sending':
                return None
            current.text = text
            current.extra['deliveryTextReady'] = True
            return current
        return _transition(store, item.id, change).text
    except Exception:
        logger.warning('[Channels] router text translation failed item=%s; sending original',
                       item.id, exc_info=True)
        return item.text


def _deferral(result: dict[str, Any]) -> tuple[str, int | None] | None:
    res = _rust('channels.outbox.deferral', {'result': result})
    return (res['code'], res['retry_after_ms']) if res.get('deferred') else None


def _defer(store: ChannelStore, item_id: str, code: str, retry_after_ms: int | None) -> OutboxItem:
    item, _ = _rust_transition(store, item_id, 'channels.outbox.transition_defer',
                               lambda _: {'code': code, 'retry_after_ms': retry_after_ms, 'now_ms': now_ms()})
    logger.info('[Channels] outbox send deferred item=%s: %s; next attempt %s', item_id, code,
                f'after {retry_after_ms} ms' if retry_after_ms else 'at the next pass')
    return item


def _unbound_file_text(store: ChannelStore, item: OutboxItem) -> bool:
    if item.extra.get('degradedAttachments') or item.origin.get('kind') == 'attachment_notice':
        return True
    if item.origin.get('kind') == 'draft_notice':
        source, _ = store.outbox_item(item.idempotency_key.removeprefix('draft-notice:'))
        return source is None or bool(source.extra.get('attachments') or source.extra.get('degradedAttachments'))
    return False


def _send(store: ChannelStore, item: OutboxItem, sender: OutboxSender) -> OutboxItem:
    if item.extra.get('attachments') or item.extra.get('trackPartSubmission'):
        return _send_parts(store, item, sender)
    if item.thread.startswith('wechat:') and _unbound_file_text(store, item):
        def refuse(current):
            if current.state != 'queued':
                return None
            current.state, current.error = 'failed', 'unsupported_target'
            current.extra['errorDetail'] = '微信 needs a new inbound message before this file can be sent'
            return current
        return _transition(store, item.id, refuse)
    item, _ = _rust_transition(store, item.id, 'channels.outbox.transition_claim', lambda _: {'now_ms': now_ms()})
    if item.state != 'sending':
        return item
    thread = ThreadKey.parse(item.thread)
    text = _delivery_text(store, item)
    declared = getattr(sender, 'max_text_bytes', None)
    limit = declared(thread) if declared is not None and 'textChunks' not in item.extra else None
    if limit is not None and len(text.encode('utf-8')) > limit:
        item, _ = _rust_transition(store, item.id, 'channels.outbox.transition_plan_chunks',
                                   lambda _: {'limit': int(limit)})
    if item.extra.get('textChunks'):
        return _send_chunks(store, item, sender)
    try:
        result = sender.send(thread, text, marker=item.id, reply_to_external_id=item.extra.get('replyToExternalId'))
    except Exception as error:
        logger.warning('[Channels] outbox send outcome unknown item=%s: %s', item.id, type(error).__name__)
        result = {'ok': False, 'error': {'code': 'unknown', 'message': type(error).__name__}}
    deferral = _deferral(result)
    if deferral is not None:
        return _defer(store, item.id, *deferral)
    item, _ = _rust_transition(store, item.id, 'channels.outbox.transition_settle_send', lambda _: {'result': result})
    if item.state == 'sent':
        store.remember_echo(thread.channel, item.id, external_id=item.external_id, client_id=item.client_id)
    else:
        from lib.router.watchdog.signals import report_outbox_fault
        report_outbox_fault(store.owner, item)
    return item


def _reconcile(store: ChannelStore, item: OutboxItem, sender: OutboxSender) -> OutboxItem:
    if item.extra.get('attachments') or item.extra.get('trackPartSubmission'):
        return _reconcile_parts(store, item, sender)
    if item.extra.get('textChunks'):
        return _reconcile_chunks(store, item, sender)
    thread = ThreadKey.parse(item.thread)
    try:
        history = sender.history_since(thread, item.attempt_at_ms)
    except Exception as error:
        logger.warning('[Channels] outbox reconciliation read failed item=%s: %s; it stays %s',
                       item.id, type(error).__name__, item.state)
        return item
    from lib.channels.policy import owner_uid
    uid = owner_uid(store.account(thread.channel))
    wire_hist = [_ev_wire(e) for e in history]
    item, res = _rust_transition(store, item.id, 'channels.outbox.reconcile_text',
                                 lambda _: {'history': wire_hist, 'owner_uid': uid, 'now_ms': now_ms()})
    for ext in res.get('robot_echoes') or ():
        store.remember_echo(thread.channel, item.id, external_id=ext, client_id=None)
    if item.state == 'sent':
        store.remember_echo(thread.channel, item.id, external_id=item.external_id, client_id=item.client_id)
    return item


def _chunk_marker(item_id: str, index: int) -> str:
    return f'{item_id}/t{index}'


def _chunk_ends(text: str, limit: int) -> list[int]:
    return _rust('channels.outbox.chunk_ends', {'text': text, 'limit': int(limit)})['ends']


def _chunk_text(item: OutboxItem, index: int) -> str:
    return _rust('channels.outbox.chunk_text', {
        'text': item.text, 'chunks': item.extra['textChunks'], 'index': int(index),
    })['text']


def _send_chunks(store: ChannelStore, item: OutboxItem, sender: OutboxSender) -> OutboxItem:
    thread = ThreadKey.parse(item.thread)
    for index in range(len(item.extra['textChunks'])):
        item, _ = store.outbox_item(item.id)
        if item.state != 'sending':
            return item
        if item.extra['textChunks'][index]['state'] == 'sent':
            continue
        text, marker = _chunk_text(item, index), _chunk_marker(item.id, index)
        reply_to = item.extra.get('replyToExternalId') if index == 0 else None
        result = _attempt(lambda: sender.send(thread, text, marker=marker, reply_to_external_id=reply_to), item.id)
        item, _ = _rust_transition(store, item.id, 'channels.outbox.transition_record_chunk',
                                   lambda _: {'index': index, 'result': result})
        if result.get('ok'):
            store.remember_echo(thread.channel, marker, external_id=str(result.get('externalId') or '') or None,
                                client_id=str(result.get('clientId') or '') or None)
        deferral = _deferral(result)
        if deferral is not None:
            return _defer(store, item.id, *deferral)
        if item.extra['textChunks'][index]['state'] != 'sent':
            break
    item, _ = _rust_transition(store, item.id, 'channels.outbox.transition_settle_chunks', lambda _: {})
    if item.state in ('failed', 'unknown'):
        from lib.router.watchdog.signals import report_outbox_fault
        report_outbox_fault(store.owner, item)
    return item


def _reconcile_chunks(store: ChannelStore, item: OutboxItem, sender: OutboxSender) -> OutboxItem:
    thread = ThreadKey.parse(item.thread)
    try:
        history = sender.history_since(thread, item.attempt_at_ms)
    except Exception as error:
        logger.warning('[Channels] outbox reconciliation read failed item=%s: %s; it stays %s',
                       item.id, type(error).__name__, item.state)
        return item
    wire_hist = [_ev_wire(e) for e in history]
    item, res = _rust_transition(store, item.id, 'channels.outbox.reconcile_chunks',
                                 lambda _: {'history': wire_hist, 'now_ms': now_ms()})
    for echo in res.get('found_echoes') or ():
        store.remember_echo(thread.channel, echo['marker'], external_id=echo['external_id'],
                            client_id=echo['client_id'])
    return item


def part_marker(item_id: str, index: int) -> str:
    return _rust('channels.outbox.part_marker', {'item_id': item_id, 'index': int(index)})['marker']


def split_marker(marker: str) -> tuple[str, int | None]:
    res = _rust('channels.outbox.split_marker', {'marker': str(marker or '')})
    return res['item_id'], res['index']


def _parts(item: OutboxItem) -> list[dict[str, Any]]:
    return [item.extra.get('textPart') or {'state': 'pending'}, *(item.extra.get('attachments') or ())]


def _unsent(part: dict[str, Any]) -> bool:
    return part.get('state') == 'pending' and not part.get('acked')


def _blocks(item: OutboxItem) -> bool:
    return bool(_rust('channels.outbox.blocks', {'record': item.to_record()})['blocks'])


def _settle(store: ChannelStore, item_id: str, *, claim: str | None = None) -> OutboxItem:
    item, res = _rust_transition(store, item_id, 'channels.outbox.transition_settle_parts',
                                 lambda _: {'claim': claim})
    moved = bool(res.get('changed'))
    unconfirmed = moved and item.state == 'unknown' and item.error in _UNCONFIRMED
    if unconfirmed:
        logger.warning('[Channels] outbox item=%s unconfirmed after its confirmation point: %s; reported, '
                       'never resent, read again every pass', item.id, item.error)
    if moved and item.state == 'failed':
        _announce_attachment_failure(store, item)
    if (item.state == 'failed' or (item.state == 'unknown' and _blocks(item))
            or unconfirmed or (moved and item.error == 'delivery_unconfirmed')):
        from lib.router.watchdog.signals import report_outbox_fault
        report_outbox_fault(store.owner, item)
    return item


def attachment_failure_text(item: OutboxItem, thread_title: str) -> str:
    return _rust('channels.outbox.attachment_failure_text', {
        'record': item.to_record(), 'thread_title': thread_title,
    })['text']


def attachment_binding(account: dict) -> list:
    return _rust('channels.outbox.attachment_binding', {'account': account})['binding']


def _attachment_binding_matches(account: dict, item: OutboxItem) -> bool:
    return bool(_rust('channels.outbox.attachment_binding_matches', {
        'account': account, 'record': item.to_record(),
    })['matches'])


def _announce_attachment_failure(store: ChannelStore, item: OutboxItem) -> None:
    if not any(record.get('state') == 'failed' for record in item.extra.get('attachments') or ()):
        return
    key = ThreadKey.parse(item.thread)
    account = store.account(key.channel) or {}
    if key.channel == 'wechat' and (not item.extra.get('attachmentBinding') or account.get('login')
                                    or not _attachment_binding_matches(account, item)):
        return
    from lib.channels.assistant import notice_command_chat
    target = item.thread if is_command_chat(key, account) else notice_command_chat(store, key.channel)
    if not target or (key.channel == 'wechat' and ThreadKey.parse(target).channel != 'wechat'):
        return
    title = (store.thread(key) or {}).get('title') or ''
    try:
        enqueue(store.owner, target, attachment_failure_text(item, title),
                idempotency_key='attachment-notice:' + item.id, store=store, authority='nonhuman',
                required_binding=item.extra.get('attachmentBinding') if key.channel == 'wechat' else None,
                origin={'kind': 'attachment_notice', 'conversationId': str(item.origin.get('conversationId') or ''),
                        'turnId': str(item.origin.get('turnId') or '')})
    except ChannelError as error:
        logger.warning('[Channels] attachment failure notice not enqueued item=%s: %s', item.id, error.code)


def _confirm_part(store: ChannelStore, marker: str, *, external_id: str, client_id: str) -> bool:
    item_id, index = split_marker(marker)
    item, _ = store.outbox_item(item_id)
    if item is None or not item.extra.get('attachments'):
        return False
    _rust_transition(store, item_id, 'channels.outbox.transition_confirm_part',
                     lambda _: {'index': index, 'external_id': external_id, 'client_id': client_id})
    store.remember_echo(ThreadKey.parse(item.thread).channel, marker, external_id=external_id, client_id=client_id)
    if item.state == 'unknown':
        settled = _settle(store, item_id)
        if settled.state != 'unknown' or not _blocks(settled):
            kick(store.owner, ThreadKey.parse(item.thread).channel)
    return True


def _materialize(store: ChannelStore, record: dict[str, Any], directory: str) -> str:
    from lib.channels.attachments import read_original
    name = str(record['name'])
    if os.path.basename(name) != name or name in ('', '.', '..'):
        raise ChannelError('attachment_unavailable', f'{name!r} is not a file name')
    data = read_original(record, owner=store.owner)
    os.makedirs(directory, mode=0o700, exist_ok=True)
    path = os.path.join(directory, name)
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'wb') as handle:
        handle.write(data)
    return path


def _digest(path: str) -> str:
    digest = hashlib.sha256()
    with open(path, 'rb') as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b''):
            digest.update(chunk)
    return digest.hexdigest()


def _prepare(store: ChannelStore, item: OutboxItem, scratch: str) -> tuple[OutboxItem, dict[int, str]]:
    from lib.channels.renditions import RENDITION_SOURCES, render
    first = 'partOrder' not in item.extra
    records = [dict(record) for record in item.extra['attachments']]
    pending_copies = {record['renditionOf'] for record in records
                      if record.get('renditionOf') is not None and _unsent(record)}
    files: dict[int, str] = {}
    previews_wire: dict[str, Any] = {}
    updates: dict[int, dict[str, Any]] = {}
    channel = ThreadKey.parse(item.thread).channel
    for index, record in enumerate(records):
        if record.get('renditionOf') is not None:
            continue
        wants_copies = (channel == 'dx' and first
                        and os.path.splitext(record['name'])[1].lower().lstrip('.') in RENDITION_SOURCES
                        ) or index in pending_copies
        if not (_unsent(record) or wants_copies):
            continue
        try:
            files[index] = _materialize(store, record, os.path.join(scratch, str(index)))
        except ChannelError as error:
            if _unsent(record):
                updates[index] = {'state': 'failed', 'error': error.code}
                record.update(updates[index])
            logger.warning('[Channels] attachment %s of item %s unavailable: %s', index, item.id, error.code)
            continue
        if wants_copies:
            preview = render(record, files[index], os.path.join(scratch, f'{index}-previews'))
            previews_wire[str(index)] = {
                'reason': preview.reason,
                'files': [{**c, 'size': os.path.getsize(c['path']), 'sha256': _digest(c['path'])}
                          for c in preview.files],
            }
    if first:
        from lib.channels.policy import robot_thread
        plan = _rust('channels.outbox.prepare_first_plan', {
            'records': records, 'files': {str(k): v for k, v in files.items()},
            'previews': previews_wire, 'is_robot_thread': robot_thread(store.account(channel)) == item.thread,
        })
        records = plan['records']
        files = {int(k): v for k, v in plan['files'].items()}
        order, notes = plan['order'], plan['notes']
    else:
        retry = _rust('channels.outbox.prepare_retry_updates', {
            'records': records, 'previews': previews_wire,
        })
        for k, v in retry['updates'].items():
            updates[int(k)] = v
        for k, v in retry['files'].items():
            files[int(k)] = v

    def change(current):
        if current.state != 'sending':
            return None
        if first:
            if 'partOrder' in current.extra:
                return None
            current.extra['attachments'] = records
            current.extra['partOrder'] = order
            current.extra['attachmentNotes'] = notes
            return current
        stored = current.extra['attachments']
        changed = False
        for idx, fields in updates.items():
            if _unsent(stored[idx]):
                stored[idx] = {**stored[idx], **fields}
                changed = True
        return current if changed else None
    return _transition(store, item.id, change), files


def _with_notes(store: ChannelStore, item: OutboxItem, text: str) -> str:
    notes = item.extra.get('attachmentNotes') or []
    if not notes or item.extra.get('attachmentNotesAdded'):
        return text

    def change(current):
        if current.state != 'sending' or current.extra.get('attachmentNotesAdded'):
            return None
        current.text = text.rstrip() + '\n\n' + '\n'.join(notes)
        current.extra['attachmentNotesAdded'] = True
        return current
    return _transition(store, item.id, change).text


def _attempt(call: Callable[[], dict[str, Any]], item_id: str) -> dict[str, Any]:
    try:
        return call()
    except StorageError:
        raise
    except Exception as error:
        logger.warning('[Channels] outbox send outcome unknown item=%s: %s', item_id, type(error).__name__)
        return {'ok': False, 'error': {'code': 'unknown', 'message': type(error).__name__}}


def _record_result(store: ChannelStore, item_id: str, index: int, result: dict[str, Any], *, claim=None) -> OutboxItem:
    item, _ = _rust_transition(store, item_id, 'channels.outbox.transition_record_part',
                               lambda _: {'index': index, 'result': result, 'claim': claim, 'now_ms': now_ms()})
    external_id = str(result.get('externalId') or '') or None
    client_id = str(result.get('clientId') or '') or None
    saved = _parts(item)[index + 1]
    if result.get('ok') and saved.get('externalId') == external_id and (
            saved.get('state') == 'sent' or saved.get('acked')):
        marker = item_id if index == _TEXT else part_marker(item_id, index)
        store.remember_echo(ThreadKey.parse(item.thread).channel, marker, external_id=external_id, client_id=client_id)
    return item


def _abandon(store: ChannelStore, item_id: str) -> OutboxItem:
    item, _ = _rust_transition(store, item_id, 'channels.outbox.transition_abandon', lambda _: {})
    return item


def _history(sender: OutboxSender, item: OutboxItem) -> tuple[list[ChannelEvent], int | None]:
    thread = ThreadKey.parse(item.thread)
    accepted = [int(record['externalId']) for record in item.extra['attachments']
                if record.get('acked') and record.get('state') == 'pending'
                and str(record.get('externalId') or '').isdigit()]
    if accepted:
        return sender.history_from(thread, str(min(accepted))), min(accepted)
    return sender.history_since(thread, item.attempt_at_ms), None


def _apply_history(store: ChannelStore, item_id: str, history: list[ChannelEvent],
                   floor: int | None, *, confirming: bool = False) -> OutboxItem:
    if not history and not confirming:
        return store.outbox_item(item_id)[0]
    thread = ThreadKey.parse(store.outbox_item(item_id)[0].thread)
    account = store.account(thread.channel)
    wire_hist = [_ev_wire(e) for e in history]
    item, res = _rust_transition(store, item_id, 'channels.outbox.apply_history',
                                 lambda _: {'history': wire_hist, 'account': account, 'floor': floor,
                                            'confirming': confirming})
    for ext in res.get('robot_echoes') or ():
        store.remember_echo(thread.channel, item_id, external_id=ext, client_id=None)
    for echo in res.get('found_echoes') or ():
        store.remember_echo(thread.channel, echo['marker'], external_id=echo['external_id'],
                            client_id=echo['client_id'])
    return item


def _begin_part_submission(store: ChannelStore, item_id: str, index: int, claim: str) -> bool:
    nonce = uuid4().hex

    def change(current):
        if current.state != 'sending' or current.extra.get('partClaim') != claim:
            return None
        part = (current.extra.setdefault('textPart', {'state': 'pending'}) if index == _TEXT
                else current.extra['attachments'][index])
        if not _unsent(part) or part.get('submission'):
            return None
        part['submission'] = nonce
        return current
    current = _transition(store, item_id, change)
    return _parts(current)[index + 1].get('submission') == nonce


def _send_one_part(store, item, sender, thread, index, text, path, marker):
    if item.extra.get('trackPartSubmission'):
        return sender.send_bound_part(
            item, text, path, marker=marker,
            submitting=lambda: _begin_part_submission(store, item.id, index, item.extra['partClaim']))
    if path is None:
        return sender.send(thread, text, marker=marker, reply_to_external_id=item.extra.get('replyToExternalId'))
    return sender.send_attachment(thread, path, kind=item.extra['attachments'][index]['kind'], marker=marker)


def _refuse_unsubmitted_parts(store: ChannelStore, item_id: str) -> OutboxItem:
    _rust_transition(store, item_id, 'channels.outbox.transition_refuse_unsubmitted', lambda _: {})
    return _settle(store, item_id)


def _send_parts(store: ChannelStore, item: OutboxItem, sender: OutboxSender) -> OutboxItem:
    claim = uuid4().hex if item.extra.get('trackPartSubmission') else None
    item, _ = _rust_transition(store, item.id, 'channels.outbox.transition_claim',
                               lambda _: {'now_ms': now_ms(), 'claim': claim})
    if item.state != 'sending' or item.extra.get('partClaim') != claim:
        return item
    thread = ThreadKey.parse(item.thread)
    if thread.channel == 'wechat':
        account = store.account(thread.channel) or {}
        if account.get('login') or not _attachment_binding_matches(account, item):
            return _refuse_unsubmitted_parts(store, item.id)
    with tempfile.TemporaryDirectory(prefix='tofu-outbox-') as scratch:
        item, files = _prepare(store, item, scratch)
        text = _with_notes(store, item, _delivery_text(store, item))
        for index in item.extra['partOrder']:
            item, _ = store.outbox_item(item.id)
            if item.state != 'sending' or item.extra.get('partClaim') != claim:
                return item
            if index == _TEXT:
                if not _unsent(item.extra.get('textPart') or {'state': 'pending'}):
                    continue
                result = _attempt(lambda: _send_one_part(store, item, sender, thread, _TEXT, text, None, item.id),
                                  item.id)
                item = _record_result(store, item.id, _TEXT, result, claim=claim)
                if item.state == 'sending' and item.extra.get('partClaim') != claim:
                    return item
                deferral = _deferral(result)
                if deferral is not None:
                    return item if claim is not None else _defer(store, item.id, *deferral)
                part = item.extra.get('textPart') or {}
                if part.get('state') == 'failed':
                    item = _abandon(store, item.id)
                    break
                if part.get('state') != 'sent':
                    break
                continue
            record = item.extra['attachments'][index]
            if not _unsent(record) or index not in files:
                continue
            result = _attempt(lambda: _send_one_part(store, item, sender, thread, index, text, files[index],
                                                     part_marker(item.id, index)), item.id)
            item = _record_result(store, item.id, index, result, claim=claim)
            deferral = _deferral(result)
            if deferral is not None:
                return item if claim is not None else _defer(store, item.id, *deferral)
            if _unsent(item.extra['attachments'][index]):
                break
        else:
            if any(r.get('acked') and r.get('state') == 'pending' for r in item.extra['attachments']):
                try:
                    item = _apply_history(store, item.id, *_history(sender, item))
                except Exception as error:
                    logger.warning('[Channels] attachment confirmation deferred item=%s: %s', item.id,
                                   type(error).__name__)
    return _settle(store, item.id, claim=claim)


def _confirmation_read_failed(store: ChannelStore, item_id: str) -> OutboxItem:
    item, res = _rust_transition(store, item_id, 'channels.outbox.transition_confirmation_read_failed', lambda _: {})
    return _settle(store, item_id) if res.get('changed') else item


def _reconcile_parts(store: ChannelStore, item: OutboxItem, sender: OutboxSender) -> OutboxItem:
    if ThreadKey.parse(item.thread).channel == 'wechat':
        item, _ = store.outbox_item(item.id)
        decision = _rust('channels.outbox.wechat_reconcile_decision', {'record': item.to_record()})
        for echo in decision.get('echoes') or ():
            store.remember_echo('wechat', echo['marker'], external_id=echo['external_id'],
                                client_id=echo['client_id'])
        action = decision['action']
        if action == 'noop':
            return item
        if action == 'settle':
            return _settle(store, item.id)

        def resume(current):
            if (current.state not in ('sending', 'unknown')
                    or current.extra.get('partClaim') != item.extra.get('partClaim')
                    or any(p.get('submission') or p.get('attempted') for p in _parts(current) if _unsent(p))):
                return None
            current.state, current.error = 'queued', None
            current.extra.pop('partClaim', None)
            current.queued_at_ms = current.queued_at_ms or now_ms()
            return current
        return _transition(store, item.id, resume)
    try:
        history, floor = _history(sender, item)
    except Exception as error:
        logger.warning('[Channels] outbox reconciliation read failed item=%s: %s; it stays %s',
                       item.id, type(error).__name__, item.state)
        return _confirmation_read_failed(store, item.id)
    item = _apply_history(store, item.id, history, floor, confirming=True)

    def change(current):
        if current.state not in ('sending', 'unknown') or not _blocks(current):
            return None
        current.state, current.queued_at_ms = 'queued', current.queued_at_ms or now_ms()
        return current
    item = _transition(store, item.id, change)
    return item if item.state == 'queued' else _settle(store, item.id)


def _execute_pass(owner: int, sender: OutboxSender, *, channel: str,
                  store: ChannelStore | None = None) -> int:
    store = store or ChannelStore(owner)
    by_thread: dict[str, list[OutboxItem]] = {}
    for item in store.active_outbox(channel=channel):
        by_thread.setdefault(item.thread, []).append(item)
    sent = 0
    for items in by_thread.values():
        items.sort(key=lambda value: (value.queue_seq, value.id))
        for item in items:
            if item.state in ('draft', 'failed'):
                continue
            if item.state in ('sending', 'unknown'):
                item = _reconcile(store, item, sender)
                if item.state == 'sent':
                    sent += 1
                    continue
            if item.state == 'queued':
                if int(item.extra.get('notBeforeMs') or 0) > now_ms():
                    break
                item = _send(store, item, sender)
            if item.state == 'sent':
                sent += 1
                continue
            if item.state == 'queued' or (item.state in ('sending', 'unknown') and _blocks(item)):
                break
    return sent


def execute(owner: int, sender: OutboxSender, *, channel: str,
            store: ChannelStore | None = None) -> int:
    if channel != 'wechat':
        return _execute_pass(owner, sender, channel=channel, store=store)
    from lib.project_mod.file_lock import lock
    from lib.runtime.runtime_paths import data_root
    store = store or ChannelStore(owner)
    directory = os.path.join(data_root(), 'channel-executors')
    os.makedirs(directory, mode=0o700, exist_ok=True)
    fd = os.open(os.path.join(directory, f'wechat-{store.owner}.lock'),
                 os.O_CREAT | os.O_RDWR | getattr(os, 'O_NOFOLLOW', 0), 0o600)
    try:
        try:
            lock(fd, shared=False, blocking=False)
        except BlockingIOError:
            return 0
        return _execute_pass(owner, sender, channel=channel, store=store)
    finally:
        os.close(fd)


__all__ = ['DEFERRED_SEND_CODES', 'DEFINITE_SEND_FAILURES', 'OutboxSender', 'ROBOT_ECHO', 'approve', 'bridge_state',
           'confirm_echo', 'discard', 'enqueue', 'execute', 'kick', 'local_executor',
           'local_executor_channels', 'part_marker', 'record_robot_posted', 'record_robot_texts',
           'register_executor', 'require_bridge', 'robot_echo', 'split_marker', 'unregister_executor',
           'wake_local_executors']
