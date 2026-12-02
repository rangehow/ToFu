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


def ingest_batch(owner: int, events: list[ChannelEvent], *,
                 store: ChannelStore | None = None, media: MediaPort | None = None,
                 lookup: quotes.MessageLookup | None = None,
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


def _ingest_locked(store: ChannelStore, events: list[ChannelEvent], media: MediaPort | None,
                   lookup: quotes.MessageLookup | None, advance_watermark: bool) -> list[IngestResult]:
    from lib.channels import outbox
    results: list[IngestResult] = []
    routable: list[tuple[ChannelEvent, str]] = []
    delivered: dict[str, list[dict[str, Any]]] = {}
    threads: dict[str, dict[str, Any]] = {}
    advance: dict[str, list[ChannelEvent]] = {}
    accounts: dict[str, dict[str, Any] | None] = {}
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
        if key not in threads:
            threads[key] = store.thread(event.thread) or {}
        record = threads[key]
        mode = policy.effective_mode(event.thread, record, account)
        record['_effectiveMode'] = mode
        record['_effectiveReplyPolicy'] = policy.effective_reply_policy(record)
        if mode == 'ignore':
            _touch_ignored(store, event, record)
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
        quoted = {}
        for event, _ in routable:
            quote = quotes.resolve(store, event, owner_uid=policy.owner_uid(accounts[event.channel]), lookup=lookup)
            if quote is not None:
                quoted[event.event_id] = quote
        _route(store, accounts, routable, threads, delivered, quoted)
        for result in results:
            result.deliveries = delivered.get(result.event_id, result.deliveries)
    for processed in advance.values():
        _advance_watermark(store, processed, move=advance_watermark)
    return results


def _echo_item(store: ChannelStore, event: ChannelEvent, owner_uid: str,
               account: dict[str, Any] | None) -> str | None:
    from lib.channels import outbox
    if not owner_uid:
        return None
    if event.sender_id != owner_uid:
        robot_thread = policy.robot_thread(account)
        if robot_thread and robot_thread == str(event.thread) and outbox.robot_echo(store, event):
            return outbox.ROBOT_ECHO
        return None
    if event.outbox_marker:
        item, _ = store.outbox_item(outbox.split_marker(event.outbox_marker)[0])
        if item is not None:
            return event.outbox_marker
    found = store.echo_item(event.channel, external_id=event.external_id, client_id=event.client_id)
    if found:
        return found
    if event.outbox_marker:
        logger.info('[Channels] %s %s carries the Tofu marker %r of no outbox item: sent by another Tofu '
                    'path as the account, not by the owner: echo', event.thread, event.external_id,
                    event.outbox_marker)
        return '-'
    if event.host_sent:
        logger.info('[Channels] %s %s was sent as the account by another engine process of this '
                    'server, not by the owner: echo', event.thread, event.external_id)
        store.remember_echo(event.channel, '-', external_id=event.external_id, client_id=event.client_id)
        return '-'
    return '-' if event.own_connection else None


def _touch_ignored(store: ChannelStore, event: ChannelEvent, record: dict[str, Any]) -> None:
    title = event.thread_title or record.get('title') or ''
    if record.get('key') and record.get('title') == title:
        return

    def change(value):
        value['title'] = title
        value['lastEventAtMs'] = max(int(value.get('lastEventAtMs') or 0), event.sent_at_ms)
        return value
    record.update(store.update_thread(event.thread, change))


def _advance_watermark(store: ChannelStore, processed: list[ChannelEvent], *, move: bool) -> None:
    newest = max(processed, key=lambda item: int(item.external_id))
    title = next((e.thread_title for e in reversed(processed) if e.thread_title), '')
    max_sent = max(e.sent_at_ms for e in processed)
    store.update_thread(newest.thread, lambda value: _rust('channels.ingress.advance_watermark', {
        'current': value, 'newest_external_id': newest.external_id,
        'max_sent_at_ms': max_sent, 'title': title, 'move': move,
    })['record'])


def _has_delivery(delivered: dict[str, list[dict[str, Any]]], event: ChannelEvent,
                  conversation_id: str, kind: str) -> bool:
    return any(isinstance(item, dict) and item.get('conversationId') == conversation_id
               and item.get('kind') == kind for item in delivered.get(event.event_id, ()))


def _accept(store: ChannelStore, delivered: dict[str, list[dict[str, Any]]],
            events: list[tuple[ChannelEvent, str]], conversation_id: str, kind: str,
            dispatch: str | None = None) -> None:
    for event, disposition in events:
        entry = {'conversationId': conversation_id, 'kind': kind, 'disposition': disposition}
        if dispatch is not None:
            entry['dispatch'] = dispatch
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
        first = unit_events[0][0]
        conv_id = unit['conversation_id']
        if unit['human']:
            title = threads.get(str(first.thread), {}).get('title') or first.thread_title
            outcome = delivery.deliver_command(owner, conv_id, first, title=title, quote=quoted.get(first.event_id))
        else:
            review = (accounts.get(first.channel) or {}) if conv_id == router_id else None
            outcome = delivery.deliver(owner, conv_id, unit_events, threads=threads,
                                       owner_uid=owner_uids.get(first.channel, ''),
                                       review_account=review, store=store, quotes=quoted)
        if not outcome.accepted:
            if outcome.disposition == 'target_missing' and conv_id != router_id:
                _drop_missing_subscriber(store, conv_id, unit_events, router, threads, owner_uids,
                                         delivered, accounts, quoted)
                continue
            raise delivery.DeliveryFailed(conv_id, outcome.disposition)
        _accept(store, delivered, unit_events, conv_id, 'human' if unit['human'] else 'turn', outcome.disposition)
    for event, _ in routable:
        store.mark_routed(event)


def _drop_missing_subscriber(store, conv_id: str, unit_events, router, threads, owner_uids,
                             delivered, accounts, quoted) -> None:
    logger.warning('[Channels] subscriber %s is gone; unsubscribing', conv_id)
    for thread in {str(event.thread) for event, _ in unit_events}:
        threads[thread] = store.unsubscribe(ThreadKey.parse(thread), conv_id)
    router_id = router['conversationId']
    candidates = [(e, d) for e, d in unit_events
                  if d == 'candidate' and not _has_delivery(delivered, e, router_id, 'turn')]
    if not candidates:
        return
    first = candidates[0][0]
    outcome = delivery.deliver(store.owner, router_id, candidates, threads=threads,
                               owner_uid=owner_uids.get(first.channel, ''),
                               review_account=accounts.get(first.channel) or {}, store=store, quotes=quoted)
    if not outcome.accepted:
        raise delivery.DeliveryFailed(router_id, outcome.disposition)
    _accept(store, delivered, candidates, router_id, 'turn', outcome.disposition)


__all__ = ['IngestResult', 'apply_change', 'ingest', 'ingest_batch']
