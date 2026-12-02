"""Delivery of recorded channel events into conversations (C3, C4, C9) — single-path Rust cutover."""
from __future__ import annotations

from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import ChannelError, ChannelEvent
from lib.log import get_logger
from lib.turn_initiation import INITIATOR_CHANNEL, stamp_initiator

logger = get_logger(__name__)

TURN_KIND = 'channel_reply'
EVENT_COMMAND_PREFIX = 'channel-event-'
OWNER_COMMAND_PREFIX = 'channel-owner-'


class RouterUnavailable(ChannelError):
    def __init__(self, message: str):
        super().__init__('router_unavailable', message)


class DeliveryFailed(ChannelError):
    def __init__(self, conversation_id: str, disposition: str):
        super().__init__('delivery_failed', f'Channel delivery to {conversation_id} was not accepted ({disposition})')
        self.conversation_id, self.disposition = conversation_id, disposition


def global_router_binding(owner: int, *, create: bool) -> dict[str, Any]:
    try:
        from lib.router.binding import global_router
    except ImportError as error:
        raise RouterUnavailable('Global Router is not installed (lib.router.binding.global_router)') from error
    binding = global_router(owner, create=create)
    if (not isinstance(binding, dict) or binding.get('availability') != 'available'
            or not binding.get('conversationId')):
        raise RouterUnavailable('Global Router binding is not available')
    return binding


def is_global_router(owner: int, conversation_id: str) -> bool:
    try:
        return global_router_binding(owner, create=False)['conversationId'] == conversation_id
    except RouterUnavailable:
        return False


def _event_wire(event: ChannelEvent) -> dict[str, Any]:
    return {
        'event_id': event.event_id, 'thread': str(event.thread), 'sender_id': event.sender_id,
        'sender_name': event.sender_name, 'sender_kind': event.sender_kind, 'text': event.text,
        'sent_at_ms': int(event.sent_at_ms), 'mentioned_ids': list(event.mentioned_ids),
        'mentions_all': bool(event.mentions_all), 'reply_to_external_id': event.reply_to_external_id,
        'reply_to_sender_id': event.reply_to_sender_id, 'url': event.url,
        'media': [{'kind': m.kind, 'name': m.name, 'mime_type': m.mime_type, 'size_bytes': int(m.size_bytes),
                   'duration_s': int(m.duration_s), 'status': m.status, 'detail': m.detail,
                   'attachment': m.attachment, 'transcript': m.transcript,
                   'transcript_status': m.transcript_status, 'transcript_detail': m.transcript_detail}
                  for m in event.media],
    }


def command_content(event: ChannelEvent) -> str:
    return _rust('channels.delivery.command_content', {'event': _event_wire(event)})['content']


def _render_args(owner: int, events: list[tuple[ChannelEvent, str]], threads: dict[str, dict[str, Any]],
                 owner_uid: str, review_account: dict[str, Any] | None, quotes: dict[str, Any] | None) -> dict[str, Any]:
    from lib.channels.quotes import _quote_to_dict, quote_text
    from lib.tools.result_value import INLINE_LIMIT
    spilled: dict[str, str] = {}
    for event, _ in events:
        if len(event.text) > INLINE_LIMIT:
            try:
                from lib.tools.result_value import capture_result, persist_result
                spilled[event.event_id] = persist_result(capture_result(event.text), user_id=owner)
            except Exception:
                logger.warning('[Channels] oversized event spill failed event=%s', event.event_id, exc_info=True)
    return {
        'events': [{'event': _event_wire(e), 'disposition': d} for e, d in events],
        'threads': threads, 'owner_uid': owner_uid, 'review_account': review_account,
        'quotes': {eid: {'quote': _quote_to_dict(q), 'text': quote_text(owner, q)} for eid, q in (quotes or {}).items()},
        'spilled_refs': spilled, 'inline_limit': int(INLINE_LIMIT),
    }


def render_events(owner: int, events: list[tuple[ChannelEvent, str]], threads: dict[str, dict[str, Any]],
                  owner_uid: str, *, review_account: dict[str, Any] | None = None,
                  quotes: dict[str, Any] | None = None) -> str:
    return _rust('channels.delivery.render_events',
                 _render_args(owner, events, threads, owner_uid, review_account, quotes))['text']


def is_event_command(command_id: Any) -> bool:
    return isinstance(command_id, str) and command_id.startswith(EVENT_COMMAND_PREFIX)


def _dispatch(owner: int, conversation_id: str, projection: dict[str, Any], command_id: str):
    from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn
    return dispatch_scheduled_turn(
        conversation_id, projection, {}, user_id=owner, command_id=command_id,
        log_prefix='[Channels]', input_actor='human', input_kind='input', turn_kind=TURN_KIND, inject_mode='steer')


def deliver(owner: int, conversation_id: str, events: list[tuple[ChannelEvent, str]], *,
            threads: dict[str, dict[str, Any]], owner_uid: str,
            review_account: dict[str, Any] | None = None, store=None, quotes: dict[str, Any] | None = None):
    built = _rust('channels.delivery.build_delivery', {
        **_render_args(owner, events, threads, owner_uid, review_account, quotes),
        'conversation_id': conversation_id,
    })
    if review_account is not None:
        from lib.channels.store import ChannelStore
        (store or ChannelStore(owner)).record_batch(built['command_id'], conversation_id, built['event_ids'])
    projection = built['projection']
    stamp_initiator(projection, INITIATOR_CHANNEL)
    return _dispatch(owner, conversation_id, projection, built['command_id'])


def deliver_command(owner: int, conversation_id: str, event: ChannelEvent, *, title: str = '', quote=None):
    quote_txt = None
    if quote is not None:
        from lib.channels.quotes import quote_text
        quote_txt = quote_text(owner, quote)
    built = _rust('channels.delivery.build_command_delivery', {
        'event': _event_wire(event), 'conversation_id': conversation_id, 'title': title, 'quote_text': quote_txt,
    })
    outcome = _dispatch(owner, conversation_id, built['projection'], built['command_id'])
    if outcome.accepted:
        from lib.channels.autoreply import acknowledge_command
        acknowledge_command(owner, conversation_id, event, outcome.disposition)
    return outcome


def observe_router(owner: int, router: dict[str, Any], thread: str,
                   events: list[tuple[ChannelEvent, str]], subscribers: list[str]) -> bool:
    if not events:
        return False
    from lib.conversations.project_identity import normalize_project_path
    from lib.conversations.project_messages import ProjectMailbox
    built = _rust('channels.delivery.observe_router_payload', {
        'thread': thread, 'event_ids': [event.event_id for event, _ in events], 'subscribers': list(subscribers),
    })
    router_id = router['conversationId']
    try:
        ProjectMailbox(owner, normalize_project_path(router['projectPath']), router_id).submit(
            router_id, {'content': built['content'], 'idempotency_key': built['idempotency_key'], 'kind': 'reference'}, '')
    except Exception:
        logger.warning('[Channels] router observation not recorded owner=%s thread=%s', owner, thread, exc_info=True)
        return False
    return True


__all__ = ['DeliveryFailed', 'EVENT_COMMAND_PREFIX', 'OWNER_COMMAND_PREFIX', 'RouterUnavailable',
           'TURN_KIND', 'command_content', 'deliver', 'deliver_command', 'global_router_binding',
           'is_event_command', 'is_global_router', 'observe_router', 'render_events']
