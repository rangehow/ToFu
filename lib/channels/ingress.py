"""Channel ingress: record once, then route (C1, C2, C3, C7, C9 — single-path Rust planning)."""
from __future__ import annotations

import threading
from dataclasses import dataclass, field
from typing import Any

from lib.channels import delivery, policy, quotes
from lib.channels._rust_bridge import call as _rust
from lib.channels.media import MediaPort, resolve_event_media
from lib.channels.model import ChannelChange, ChannelEvent, ThreadKey
from lib.channels.store import ChannelStore
from lib.log import get_logger

logger = get_logger(__name__)
_LOCKS: dict[int, threading.Lock] = {}
_LOCKS_GUARD = threading.Lock()


def _owner_lock(owner: int) -> threading.Lock:
    with _LOCKS_GUARD:
        return _LOCKS.setdefault(int(owner), threading.Lock())


@dataclass
class IngestResult:
    event_id: str
    outcome: str
    disposition: str = ''
    deliveries: list[dict[str, Any]] = field(default_factory=list)


def ingest(owner: int, event: ChannelEvent, *, store: ChannelStore | None = None,
           media: MediaPort | None = None, lookup: quotes.MessageLookup | None = None,
           advance_watermark: bool = True) -> IngestResult:
    return ingest_batch(owner, [event], store=store, media=media, lookup=lookup,
                        advance_watermark=advance_watermark)[0]


def ingest_batch(owner: int, events: list[ChannelEvent], *, store: ChannelStore | None = None,
                 media: MediaPort | None = None, lookup: quotes.MessageLookup | None = None,
                 advance_watermark: bool = True) -> list[IngestResult]:
    store = store or ChannelStore(owner)
    with _owner_lock(store.owner):
        return _ingest_locked(store, events, media, lookup, advance_watermark)


def apply_change(owner: int, change: ChannelChange, *, store: ChannelStore | None = None) -> IngestResult:
    store = store or ChannelStore(owner)
    with _owner_lock(store.owner):
        account = store.account(change.thread.channel)
        if not account or not account.get('enabled'):
            return IngestResult(change.change_id, 'disabled')
        if policy.effective_mode(change.thread, store.thread(change.thread), account) == 'ignore':
            return IngestResult(change.change_id, 'ignored')
        outcome = store.record_change(change)
    if outcome == 'dropped':
        logger.info('[Channels] %s %s of %s changes no recorded message: dropped', change.thread, change.kind,
                    change.target or '(unresolved target)')
    return IngestResult(change.change_id, outcome)


def _echo_item(store: ChannelStore, event: ChannelEvent, owner_uid: str, account: dict[str, Any] | None) -> str | None:
    from lib.channels import outbox
    marker_exists = bool(event.outbox_marker and owner_uid and event.sender_id == owner_uid
                         and store.outbox_item(outbox.split_marker(event.outbox_marker)[0])[0] is not None)
    stored = (store.echo_item(event.channel, external_id=event.external_id, client_id=event.client_id)
              if owner_uid and event.sender_id == owner_uid else None)
    r_thread = policy.robot_thread(account)
    is_robot_echo = bool(owner_uid and event.sender_id != owner_uid and r_thread == str(event.thread)
                         and outbox.robot_echo(store, event))
    res = _rust('channels.ingress.echo_classify', {
        'owner_uid': owner_uid, 'sender_id': event.sender_id, 'outbox_marker': event.outbox_marker,
        'marker_exists': marker_exists, 'stored_echo': stored or '', 'host_sent': event.host_sent,
        'own_connection': event.own_connection, 'robot_echo': is_robot_echo,
    })
    if res['log'] == 'unknown_marker':
        logger.info('[Channels] %s %s carries the Tofu marker %r of no outbox item: echo',
                    event.thread, event.external_id, event.outbox_marker)
    elif res['log'] == 'host_sent':
        logger.info('[Channels] %s %s was sent as the account by another engine process: echo',
                    event.thread, event.external_id)
        store.remember_echo(event.channel, '-', external_id=event.external_id, client_id=event.client_id)
    return res['echo']


def _ingest_locked(store: ChannelStore, events: list[ChannelEvent], media: MediaPort | None,
                   lookup: quotes.MessageLookup | None, advance_watermark: bool) -> list[IngestResult]:
    from lib.channels import outbox
    results: list[IngestResult] = []
    routable: list[tuple[ChannelEvent, str]] = []
    delivered, threads, advance, accounts = {}, {}, {}, {}
    for event in events:
        if event.channel not in accounts:
            accounts[event.channel] = store.account(event.channel)
        account = accounts[event.channel]
        if not account or not account.get('enabled'):
            results.append(IngestResult(event.event_id, 'disabled'))
            continue
        owner_uid = policy.owner_uid(account)
        echo_item = _echo_item(store, event, owner_uid, account)
        if echo_item:
            outbox.confirm_echo(store, echo_item, external_id=event.external_id, client_id=event.client_id)
            results.append(IngestResult(event.event_id, 'echo'))
            continue
        key = str(event.thread)
        record = threads.setdefault(key, store.thread(event.thread) or {})
        mode = policy.effective_mode(event.thread, record, account)
        record['_effectiveMode'], record['_effectiveReplyPolicy'] = mode, policy.effective_reply_policy(record)
        if mode == 'ignore':
            title = event.thread_title or record.get('title') or ''
            if not (record.get('key') and record.get('title') == title):
                record.update(store.update_thread(event.thread, lambda v: _rust('channels.ingress.touch_ignored', {
                    'current': v, 'title': title, 'sent_at_ms': event.sent_at_ms,
                })['record']))
            results.append(IngestResult(event.event_id, 'ignored'))
            continue
        robot_chat = policy.robot_thread(account) == key
        disposition = policy.classify(event, mode, owner_uid, robot_chat=robot_chat)
        if disposition == 'command' and robot_chat:
            from lib.channels.adapters import channel_adapter
            adapter = channel_adapter(event.channel)
            if adapter is not None:
                account = accounts[event.channel] = adapter.bind_owner_message(store, account, event)
        advance.setdefault(key, []).append(event)
        if disposition == 'drop':
            results.append(IngestResult(event.event_id, 'dropped'))
            continue
        claimed, new = store.claim_event(event, disposition)
        if not new and claimed.get('state') == 'routed':
            results.append(IngestResult(event.event_id, 'duplicate', claimed.get('disposition', '')))
            continue
        disposition = claimed.get('disposition') or disposition
        routable.append((resolve_event_media(store, event, claimed, media), disposition))
        delivered[event.event_id] = list(claimed.get('deliveries') or [])
        results.append(IngestResult(event.event_id, 'recorded', disposition))
    if routable:
        quoted = {e.event_id: q for e, _ in routable
                  if (q := quotes.resolve(store, e, owner_uid=policy.owner_uid(accounts[e.channel]), lookup=lookup))}
        _route(store, accounts, routable, threads, delivered, quoted)
        for result in results:
            result.deliveries = delivered.get(result.event_id, result.deliveries)
    for processed in advance.values():
        newest = max(processed, key=lambda item: int(item.external_id))
        title = next((e.thread_title for e in reversed(processed) if e.thread_title), '')
        store.update_thread(newest.thread, lambda v: _rust('channels.ingress.advance_watermark', {
            'current': v, 'newest_external_id': newest.external_id,
            'max_sent_at_ms': max(e.sent_at_ms for e in processed), 'title': title, 'move': advance_watermark,
        })['record'])
    return results


def _accept(store: ChannelStore, delivered: dict[str, list[dict[str, Any]]],
            events: list[tuple[ChannelEvent, str]], conversation_id: str, kind: str,
            dispatch: str | None = None) -> None:
    for event, disposition in events:
        entry = {'conversationId': conversation_id, 'kind': kind, 'disposition': disposition,
                 **({'dispatch': dispatch} if dispatch is not None else {})}
        delivered[event.event_id] = store.record_delivery(event, entry)


def _route(store: ChannelStore, accounts: dict[str, dict[str, Any] | None],
           routable: list[tuple[ChannelEvent, str]], threads: dict[str, dict[str, Any]],
           delivered: dict[str, list[dict[str, Any]]], quoted: dict[str, quotes.Quote]) -> None:
    owner = store.owner
    router = delivery.global_router_binding(owner, create=True)
    router_id = router['conversationId']
    units = _rust('channels.ingress.plan_routing', {
        'routable': [{'event_id': e.event_id, 'thread': str(e.thread), 'disposition': d} for e, d in routable],
        'threads': threads, 'delivered': delivered, 'router_id': router_id,
    })['units']
    owner_uids = {channel: policy.owner_uid(account) for channel, account in accounts.items()}
    for unit in units:
        unit_events = [routable[i] for i in unit['indices']]
        observe = unit.get('observe')
        if observe is not None:
            if delivery.observe_router(owner, router, observe['thread'], unit_events, observe['subscribers']):
                _accept(store, delivered, unit_events, router_id, 'observation')
            continue
        if not unit_events:
            continue
        first, conv_id = unit_events[0][0], unit['conversation_id']
        if unit['human']:
            title = threads.get(str(first.thread), {}).get('title') or first.thread_title
            outcome = delivery.deliver_command(owner, conv_id, first, title=title, quote=quoted.get(first.event_id))
        else:
            outcome = delivery.deliver(owner, conv_id, unit_events, threads=threads,
                                       owner_uid=owner_uids.get(first.channel, ''),
                                       review_account=(accounts.get(first.channel) or {}) if conv_id == router_id else None,
                                       store=store, quotes=quoted)
        if not outcome.accepted:
            if outcome.disposition == 'target_missing' and conv_id != router_id:
                logger.warning('[Channels] subscriber %s is gone; unsubscribing', conv_id)
                for th in {str(e.thread) for e, _ in unit_events}:
                    threads[th] = store.unsubscribe(ThreadKey.parse(th), conv_id)
                idxs = _rust('channels.ingress.missing_subscriber_candidates', {
                    'events': [{'event_id': e.event_id, 'disposition': d} for e, d in unit_events],
                    'delivered': delivered, 'router_id': router_id,
                })['indices']
                cands = [unit_events[i] for i in idxs]
                if cands:
                    out2 = delivery.deliver(owner, router_id, cands, threads=threads,
                                            owner_uid=owner_uids.get(cands[0][0].channel, ''),
                                            review_account=accounts.get(cands[0][0].channel) or {},
                                            store=store, quotes=quoted)
                    if not out2.accepted:
                        raise delivery.DeliveryFailed(router_id, out2.disposition)
                    _accept(store, delivered, cands, router_id, 'turn', out2.disposition)
                continue
            raise delivery.DeliveryFailed(conv_id, outcome.disposition)
        _accept(store, delivered, unit_events, conv_id, 'human' if unit['human'] else 'turn', outcome.disposition)
    for event, _ in routable:
        store.mark_routed(event)


__all__ = ['IngestResult', 'apply_change', 'ingest', 'ingest_batch']
