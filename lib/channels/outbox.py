"""Durable channel outbox (C5) — single-path pure-Rust state machine & thin I/O shell."""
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
_EXECUTORS: dict[tuple[int, str], Callable[[], None]] = {}
_EXECUTORS_GUARD = threading.Lock()


class OutboxSender(Protocol):
    def send(self, thread: ThreadKey, text: str, *, marker: str,
             reply_to_external_id: str | None) -> dict[str, Any]: ...
    def history_since(self, thread: ThreadKey, since_ms: int) -> list[ChannelEvent]: ...
    def send_attachment(self, thread: ThreadKey, path: str, *, kind: str, marker: str) -> dict[str, Any]: ...
    def history_from(self, thread: ThreadKey, external_id: str) -> list[ChannelEvent]: ...
    def max_text_bytes(self, thread: ThreadKey) -> int | None: ...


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
    return _rust('channels.outbox.require_bridge', {'state': bridge_state(owner, channel), 'channel': channel})['state']


def _ev_wire(event: ChannelEvent) -> dict[str, Any]:
    return {'external_id': event.external_id, 'client_id': event.client_id,
            'outbox_marker': event.outbox_marker, 'sender_id': event.sender_id, 'text': event.text}


def _tx(store: ChannelStore, item_id: str, op: str,
        payload_fn: Callable[[OutboxItem], dict[str, Any]] | None = None) -> tuple[OutboxItem, dict[str, Any]]:
    while True:
        item, version = store.outbox_item(item_id)
        if item is None:
            raise ChannelError('not_found', 'Outbox item not found')
        extra = payload_fn(item) if payload_fn is not None else {}
        res = _rust(op, {'record': item.to_record(), **extra})
        if not res.get('changed'):
            return item, res
        updated = OutboxItem.from_record(res['record'])
        try:
            store.save_outbox_item(updated, version)
            return updated, res
        except StorageError as error:
            if not is_conflict(error):
                raise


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
    prep = _rust('channels.outbox.prepare_enqueue', {
        'authority': authority, 'thread': thread, 'text': text, 'idempotency_key': idempotency_key,
        'account': account, 'thread_record': store.thread(key) if key is not None else None,
        'attachments': attachments, 'reply_to': reply_to, 'review': sorted(review) if review else [],
        'needs_approval': bool(needs_approval), 'require_command_chat': bool(require_command_chat),
    })
    th = prep['thread']
    key = ThreadKey(th['channel'], th['kind'], th['external_id'])
    state, command = prep['state'], bool(prep['command'])
    if require_hosted and state == 'queued':
        require_bridge(store.owner, key.channel)
    rec = _rust('channels.outbox.build_enqueue_record', {
        'item_id': ChannelStore.outbox_item_id(store.owner, str(key), idempotency_key),
        'thread': str(key), 'text': text, 'idempotency_key': idempotency_key, 'state': state,
        'decided_by': prep['decided_by'], 'command': command, 'origin': dict(origin),
        'created_at_ms': now_ms(), 'queue_seq': store.next_queue_seq(key) if state == 'queued' else 0,
        'reply_to': reply_to, 'reply_external': prep['reply_external'], 'authority': authority,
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
        _announce(store, stored, 'channels.outbox.announce_draft_plan')
    return stored


def _announce(store: ChannelStore, item: OutboxItem, op: str) -> None:
    from lib.channels.assistant import notice_command_chat
    key = ThreadKey.parse(item.thread)
    cmd_chat = notice_command_chat(store, key.channel)
    plan = _rust(op, {
        'record': item.to_record(), 'command_chat': cmd_chat, 'notice_command_chat': cmd_chat,
        'account': store.account(key.channel) or {},
        'thread_title': (store.thread(key) or {}).get('title') or '',
    })
    if not plan.get('enqueue'):
        return
    try:
        enqueue(store.owner, plan['target'], plan['text'], idempotency_key=plan['idempotency_key'],
                store=store, authority='nonhuman', required_binding=plan['required_binding'], origin=plan['origin'])
    except ChannelError as error:
        logger.warning('[Channels] notice not enqueued item=%s: %s', item.id, error.code)


def approve(owner: int, item_id: str, *, by: str = 'owner_settings', turn_id: str = '',
            store: ChannelStore | None = None) -> OutboxItem:
    store, pos = store or ChannelStore(owner), {}

    def payload(cur: OutboxItem) -> dict[str, Any]:
        if cur.state == 'draft' and cur.thread not in pos:
            pos[cur.thread] = store.next_queue_seq(ThreadKey.parse(cur.thread))
        return {'now_ms': now_ms(), 'queue_seq': pos.get(cur.thread, 0), 'by': by, 'turn_id': turn_id}

    item, _ = _tx(store, item_id, 'channels.outbox.transition_approve', payload)
    kick(store.owner, ThreadKey.parse(item.thread).channel)
    return item


def discard(owner: int, item_id: str, *, by: str = 'owner_settings', turn_id: str = '',
            store: ChannelStore | None = None) -> OutboxItem:
    return _tx(store or ChannelStore(owner), item_id, 'channels.outbox.transition_discard',
               lambda _: {'now_ms': now_ms(), 'by': by, 'turn_id': turn_id})[0]


def confirm_echo(store: ChannelStore, item_id: str, *, external_id: str, client_id: str) -> None:
    if not item_id or item_id == ROBOT_ECHO:
        return
    base_id, index = split_marker(item_id)
    found, _ = store.outbox_item(base_id)
    if found is not None and found.extra.get('attachments'):
        _tx(store, base_id, 'channels.outbox.transition_confirm_part',
            lambda _: {'index': index, 'external_id': external_id, 'client_id': client_id})
        ch = ThreadKey.parse(found.thread).channel
        store.remember_echo(ch, item_id, external_id=external_id, client_id=client_id)
        if found.state == 'unknown':
            settled = _settle(store, base_id)
            if settled.state != 'unknown' or not _blocks(settled):
                kick(store.owner, ch)
        return
    try:
        item, _ = _tx(store, item_id, 'channels.outbox.transition_confirm_echo',
                      lambda _: {'external_id': external_id, 'client_id': client_id})
    except ChannelError:
        return
    if item.state == 'sent':
        store.remember_echo(item.thread.split(':', 1)[0], item.id, external_id=item.external_id,
                            client_id=item.client_id)


def acknowledged_wechat_part(store: ChannelStore, thread: ThreadKey, message_id: str) -> str | None:
    marker = _rust('channels.outbox.acknowledged_wechat_part', {
        'items': [i.to_record() for i in store.active_outbox(thread)], 'message_id': message_id,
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
    return None if res is None else (res['text'], tuple((a[0], a[1]) for a in res['attachments']), res['sent_at_ms'])


def record_robot_texts(store: ChannelStore, item_id: str, texts) -> None:
    _tx(store, item_id, 'channels.outbox.transition_robot_texts', lambda _: {'texts': list(texts)})


def record_robot_posted(store: ChannelStore, item_id: str, message_ids) -> None:
    _tx(store, item_id, 'channels.outbox.transition_robot_posted', lambda _: {'message_ids': list(message_ids)})


def robot_echo(store: ChannelStore, event: ChannelEvent) -> bool:
    return (store.echo_item(event.channel, external_id=event.external_id) is not None
            or bool(_rust('channels.outbox.robot_echo_match', {
                'text': event.text, 'items': [i.to_record() for i in store.active_outbox(event.thread)],
            })['matched']))


def part_marker(item_id: str, index: int) -> str:
    return _rust('channels.outbox.part_marker', {'item_id': item_id, 'index': int(index)})['marker']


def split_marker(marker: str) -> tuple[str, int | None]:
    res = _rust('channels.outbox.split_marker', {'marker': str(marker or '')})
    return res['item_id'], res['index']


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


def _blocks(item: OutboxItem) -> bool:
    return bool(_rust('channels.outbox.blocks', {'record': item.to_record()})['blocks'])


def _deferral(result: dict[str, Any]) -> tuple[str, int | None] | None:
    res = _rust('channels.outbox.deferral', {'result': result})
    return (res['code'], res['retry_after_ms']) if res.get('deferred') else None


def _defer(store: ChannelStore, item_id: str, code: str, retry_after_ms: int | None) -> OutboxItem:
    item, _ = _tx(store, item_id, 'channels.outbox.transition_defer',
                  lambda _: {'code': code, 'retry_after_ms': retry_after_ms, 'now_ms': now_ms()})
    logger.info('[Channels] outbox send deferred item=%s: %s; next attempt %s', item_id, code,
                f'after {retry_after_ms} ms' if retry_after_ms else 'at the next pass')
    return item


def _report_fault(owner: int, item: OutboxItem) -> None:
    from lib.router.watchdog.signals import report_outbox_fault
    report_outbox_fault(owner, item)


def _attempt(call: Callable[[], dict[str, Any]], item_id: str) -> dict[str, Any]:
    try:
        return call()
    except StorageError:
        raise
    except Exception as error:
        logger.warning('[Channels] outbox send outcome unknown item=%s: %s', item_id, type(error).__name__)
        return {'ok': False, 'error': {'code': 'unknown', 'message': type(error).__name__}}


def _delivery_text(store: ChannelStore, item: OutboxItem) -> str:
    chk = _rust('channels.outbox.delivery_text_check', {'record': item.to_record()})
    if not chk['translate']:
        return item.text
    from lib.conv_config import resolve_translate_target
    from lib.conversations.repository import ConversationRepository
    from lib.translate.display_texts import translate_display_texts
    try:
        snap = ConversationRepository().get(chk['conversation_id'], user_id=store.owner, include_messages=False)
        target = resolve_translate_target((snap.metadata.get('settings') if snap else None) or {})
        authored = chk['authored']
        translated = translate_display_texts([authored], target, log_tag='channel-outbox:' + item.id).get(authored)
        return _tx(store, item.id, 'channels.outbox.transition_apply_delivery_text',
                   lambda _: {'authored': authored, 'translated': translated})[0].text
    except Exception:
        logger.warning('[Channels] router text translation failed item=%s; sending original', item.id, exc_info=True)
        return item.text


def _abandon(store: ChannelStore, item_id: str) -> OutboxItem:
    return _tx(store, item_id, 'channels.outbox.transition_abandon')[0]


def _begin_part_submission(store: ChannelStore, item_id: str, index: int, claim: str) -> bool:
    nonce = uuid4().hex
    cur, _ = _tx(store, item_id, 'channels.outbox.transition_begin_part_submission',
                 lambda _: {'index': index, 'claim': claim, 'nonce': nonce})
    part = cur.extra.get('textPart') if index == _TEXT else cur.extra['attachments'][index]
    return bool(part and part.get('submission') == nonce)


def _settle(store: ChannelStore, item_id: str, *, claim: str | None = None) -> OutboxItem:
    item, res = _tx(store, item_id, 'channels.outbox.transition_settle_parts', lambda _: {'claim': claim})
    flags = _rust('channels.outbox.settle_flags', {'record': item.to_record(), 'changed': bool(res.get('changed'))})
    if flags['unconfirmed']:
        logger.warning('[Channels] outbox item=%s unconfirmed after its confirmation point: %s; reported, '
                       'never resent, read again every pass', item.id, item.error)
    if flags['announce_failure']:
        _announce(store, item, 'channels.outbox.announce_failure_plan')
    if flags['report_fault']:
        _report_fault(store.owner, item)
    return item


def _digest(path: str) -> str:
    h = hashlib.sha256()
    with open(path, 'rb') as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b''):
            h.update(chunk)
    return h.hexdigest()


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


def _prepare(store: ChannelStore, item: OutboxItem, scratch: str) -> tuple[OutboxItem, dict[int, str]]:
    from lib.channels.renditions import render
    plan_in = _rust('channels.outbox.plan_prepare_inputs', {'record': item.to_record()})
    first, channel = plan_in['first'], plan_in['channel']
    records = [dict(r) for r in item.extra['attachments']]
    files: dict[int, str] = {}
    previews_wire: dict[str, Any] = {}
    updates: dict[str, dict[str, Any]] = {}
    for task in plan_in['tasks']:
        idx, rec = task['index'], records[task['index']]
        try:
            files[idx] = _materialize(store, rec, os.path.join(scratch, str(idx)))
        except ChannelError as error:
            if task['unsent']:
                updates[str(idx)] = {'state': 'failed', 'error': error.code}
                rec.update(updates[str(idx)])
            logger.warning('[Channels] attachment %s of item %s unavailable: %s', idx, item.id, error.code)
            continue
        if task['wants_copies']:
            preview = render(rec, files[idx], os.path.join(scratch, f'{idx}-previews'))
            previews_wire[str(idx)] = {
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
        files = {int(k): v for k, v in plan['files'].items()}
        payload = {'first': True, 'records': plan['records'], 'order': plan['order'], 'notes': plan['notes']}
    else:
        retry = _rust('channels.outbox.prepare_retry_updates', {'records': records, 'previews': previews_wire})
        updates.update(retry['updates'])
        files.update({int(k): v for k, v in retry['files'].items()})
        payload = {'first': False, 'updates': updates}
    return _tx(store, item.id, 'channels.outbox.transition_apply_prepare', lambda _: payload)[0], files


def _history_and_apply(store: ChannelStore, item: OutboxItem, sender: OutboxSender,
                       *, confirming: bool = False) -> tuple[OutboxItem, bool]:
    thread = ThreadKey.parse(item.thread)
    q = _rust('channels.outbox.pick_history_query', {'record': item.to_record()})
    try:
        history = (sender.history_from(thread, q['external_id']) if q['kind'] == 'from'
                   else sender.history_since(thread, q['since_ms']))
    except Exception as error:
        logger.warning('[Channels] outbox reconciliation read failed item=%s: %s; it stays %s',
                       item.id, type(error).__name__, item.state)
        return item, False
    if not history and not confirming:
        return store.outbox_item(item.id)[0], True
    account = store.account(thread.channel)
    wire = [_ev_wire(e) for e in history]
    updated, res = _tx(store, item.id, 'channels.outbox.apply_history', lambda _: {
        'history': wire, 'account': account, 'floor': q['floor'], 'confirming': confirming,
    })
    for ext in res.get('robot_echoes') or ():
        store.remember_echo(thread.channel, item.id, external_id=ext, client_id=None)
    for echo in res.get('found_echoes') or ():
        store.remember_echo(thread.channel, echo['marker'], external_id=echo['external_id'], client_id=echo['client_id'])
    return updated, True


def _send_parts(store: ChannelStore, item: OutboxItem, sender: OutboxSender) -> OutboxItem:
    claim = uuid4().hex if item.extra.get('trackPartSubmission') else None
    item, _ = _tx(store, item.id, 'channels.outbox.transition_claim', lambda _: {'now_ms': now_ms(), 'claim': claim})
    if item.state != 'sending' or item.extra.get('partClaim') != claim:
        return item
    thread = ThreadKey.parse(item.thread)
    if thread.channel == 'wechat':
        account = store.account(thread.channel) or {}
        if account.get('login') or not _attachment_binding_matches(account, item):
            _tx(store, item.id, 'channels.outbox.transition_refuse_unsubmitted')
            return _settle(store, item.id)
    with tempfile.TemporaryDirectory(prefix='tofu-outbox-') as scratch:
        item, files = _prepare(store, item, scratch)
        base_text = _delivery_text(store, item)
        text = _tx(store, item.id, 'channels.outbox.transition_with_notes', lambda _: {'text': base_text})[0].text
        for index in item.extra['partOrder']:
            item, _ = store.outbox_item(item.id)
            if item.state != 'sending' or item.extra.get('partClaim') != claim:
                return item
            part = (item.extra.get('textPart') or {'state': 'pending'}) if index == _TEXT else item.extra['attachments'][index]
            if not (part.get('state') == 'pending' and not part.get('acked')) or (index != _TEXT and index not in files):
                continue
            path = None if index == _TEXT else files[index]
            marker = item.id if index == _TEXT else part_marker(item.id, index)
            if item.extra.get('trackPartSubmission'):
                call_fn = lambda: sender.send_bound_part(
                    item, text, path, marker=marker,
                    submitting=lambda: _begin_part_submission(store, item.id, index, item.extra['partClaim']))
            elif path is None:
                call_fn = lambda: sender.send(thread, text, marker=marker,
                                              reply_to_external_id=item.extra.get('replyToExternalId'))
            else:
                call_fn = lambda: sender.send_attachment(thread, path, kind=item.extra['attachments'][index]['kind'],
                                                         marker=marker)
            result = _attempt(call_fn, item.id)
            item, _ = _tx(store, item.id, 'channels.outbox.transition_record_part',
                          lambda _: {'index': index, 'result': result, 'claim': claim, 'now_ms': now_ms()})
            act = _rust('channels.outbox.part_send_action', {
                'record': item.to_record(), 'index': index, 'claim': claim, 'result': result,
            })
            if act['remember_echo']:
                e = act['remember_echo']
                store.remember_echo(e['channel'], e['marker'], external_id=e['external_id'], client_id=e['client_id'])
            if act['next'] == 'return':
                return item
            if act['next'] == 'defer':
                return _defer(store, item.id, act['defer_code'], act['retry_after_ms'])
            if act['next'] == 'abandon_break':
                item = _abandon(store, item.id)
                break
            if act['next'] == 'break':
                break
        else:
            if any(r.get('acked') and r.get('state') == 'pending' for r in item.extra['attachments']):
                item, _ = _history_and_apply(store, item, sender)
    return _settle(store, item.id, claim=claim)


def _send_chunks(store: ChannelStore, item: OutboxItem, sender: OutboxSender) -> OutboxItem:
    thread = ThreadKey.parse(item.thread)
    for index in range(len(item.extra['textChunks'])):
        item, _ = store.outbox_item(item.id)
        if item.state != 'sending':
            return item
        if item.extra['textChunks'][index]['state'] == 'sent':
            continue
        text = _rust('channels.outbox.chunk_text', {
            'text': item.text, 'chunks': item.extra['textChunks'], 'index': index,
        })['text']
        marker = f'{item.id}/t{index}'
        reply_to = item.extra.get('replyToExternalId') if index == 0 else None
        result = _attempt(lambda: sender.send(thread, text, marker=marker, reply_to_external_id=reply_to), item.id)
        item, _ = _tx(store, item.id, 'channels.outbox.transition_record_chunk',
                      lambda _: {'index': index, 'result': result})
        if result.get('ok'):
            store.remember_echo(thread.channel, marker, external_id=str(result.get('externalId') or '') or None,
                                client_id=str(result.get('clientId') or '') or None)
        deferral = _deferral(result)
        if deferral is not None:
            return _defer(store, item.id, *deferral)
        if item.extra['textChunks'][index]['state'] != 'sent':
            break
    item, _ = _tx(store, item.id, 'channels.outbox.transition_settle_chunks')
    if item.state in ('failed', 'unknown'):
        _report_fault(store.owner, item)
    return item


def _send(store: ChannelStore, item: OutboxItem, sender: OutboxSender) -> OutboxItem:
    if item.extra.get('attachments') or item.extra.get('trackPartSubmission'):
        return _send_parts(store, item, sender)
    chk = _rust('channels.outbox.unbound_file_check', {'record': item.to_record()})
    if chk['draft_source_id'] is not None:
        src, _ = store.outbox_item(chk['draft_source_id'])
        chk = _rust('channels.outbox.unbound_file_check', {
            'record': item.to_record(), 'has_source': True, 'source_record': src.to_record() if src else None,
        })
    if chk['unbound']:
        return _tx(store, item.id, 'channels.outbox.transition_refuse_unbound_wechat')[0]
    item, _ = _tx(store, item.id, 'channels.outbox.transition_claim', lambda _: {'now_ms': now_ms()})
    if item.state != 'sending':
        return item
    thread = ThreadKey.parse(item.thread)
    text = _delivery_text(store, item)
    declared = getattr(sender, 'max_text_bytes', None)
    limit = declared(thread) if declared is not None and 'textChunks' not in item.extra else None
    if limit is not None and len(text.encode('utf-8')) > limit:
        item, _ = _tx(store, item.id, 'channels.outbox.transition_plan_chunks', lambda _: {'limit': int(limit)})
    if item.extra.get('textChunks'):
        return _send_chunks(store, item, sender)
    result = _attempt(lambda: sender.send(thread, text, marker=item.id,
                                          reply_to_external_id=item.extra.get('replyToExternalId')), item.id)
    deferral = _deferral(result)
    if deferral is not None:
        return _defer(store, item.id, *deferral)
    item, _ = _tx(store, item.id, 'channels.outbox.transition_settle_send', lambda _: {'result': result})
    if item.state == 'sent':
        store.remember_echo(thread.channel, item.id, external_id=item.external_id, client_id=item.client_id)
    else:
        _report_fault(store.owner, item)
    return item


def _reconcile(store: ChannelStore, item: OutboxItem, sender: OutboxSender) -> OutboxItem:
    thread = ThreadKey.parse(item.thread)
    if item.extra.get('attachments') or item.extra.get('trackPartSubmission'):
        if thread.channel == 'wechat':
            item, _ = store.outbox_item(item.id)
            dec = _rust('channels.outbox.wechat_reconcile_decision', {'record': item.to_record()})
            for e in dec.get('echoes') or ():
                store.remember_echo('wechat', e['marker'], external_id=e['external_id'], client_id=e['client_id'])
            if dec['action'] == 'noop':
                return item
            if dec['action'] == 'settle':
                return _settle(store, item.id)
            return _tx(store, item.id, 'channels.outbox.transition_resume_wechat',
                       lambda _: {'expected_claim': item.extra.get('partClaim'), 'now_ms': now_ms()})[0]
        item, ok = _history_and_apply(store, item, sender, confirming=True)
        if not ok:
            item, res = _tx(store, item.id, 'channels.outbox.transition_confirmation_read_failed')
            return _settle(store, item.id) if res.get('changed') else item
        item, _ = _tx(store, item.id, 'channels.outbox.transition_resume_parts', lambda _: {'now_ms': now_ms()})
        return item if item.state == 'queued' else _settle(store, item.id)
    try:
        wire_hist = [_ev_wire(e) for e in sender.history_since(thread, item.attempt_at_ms)]
    except Exception as error:
        logger.warning('[Channels] outbox reconciliation read failed item=%s: %s; it stays %s',
                       item.id, type(error).__name__, item.state)
        return item
    if item.extra.get('textChunks'):
        item, res = _tx(store, item.id, 'channels.outbox.reconcile_chunks',
                        lambda _: {'history': wire_hist, 'now_ms': now_ms()})
        for e in res.get('found_echoes') or ():
            store.remember_echo(thread.channel, e['marker'], external_id=e['external_id'], client_id=e['client_id'])
        return item
    from lib.channels.policy import owner_uid
    uid = owner_uid(store.account(thread.channel))
    item, res = _tx(store, item.id, 'channels.outbox.reconcile_text',
                    lambda _: {'history': wire_hist, 'owner_uid': uid, 'now_ms': now_ms()})
    for ext in res.get('robot_echoes') or ():
        store.remember_echo(thread.channel, item.id, external_id=ext, client_id=None)
    if item.state == 'sent':
        store.remember_echo(thread.channel, item.id, external_id=item.external_id, client_id=item.client_id)
    return item


def _execute_pass(owner: int, sender: OutboxSender, *, channel: str, store: ChannelStore | None = None) -> int:
    store = store or ChannelStore(owner)
    active = store.active_outbox(channel=channel)
    groups = _rust('channels.outbox.plan_execute_pass', {'items': [i.to_record() for i in active]})['groups']
    sent = 0
    for indices in groups:
        for idx in indices:
            item = active[idx]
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


def execute(owner: int, sender: OutboxSender, *, channel: str, store: ChannelStore | None = None) -> int:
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
