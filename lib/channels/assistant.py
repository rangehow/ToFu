"""The owner's assistant for other people's messages: Turn authority and review scope (C11, Rust cutover)."""
from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import ASSISTANT, CHANNEL_TRAITS, OutboxItem, parse_event_id


class ReviewCeiling(frozenset):
    @property
    def denial(self) -> str:
        return _rust('channels.assistant.constants', {})['denial']


REVIEW_TOOLS = ReviewCeiling(ASSISTANT['reviewTools'])
_REVIEW_CACHE = '_channelReviewTurn'


@dataclass(frozen=True)
class TurnAuthority:
    kind: str
    events: frozenset[str] = frozenset()
    owner_texts: tuple[str, ...] = field(default=(), repr=False)

    @property
    def threads(self) -> frozenset[str]:
        return frozenset(str(parse_event_id(event_id)[0]) for event_id in self.events)

    @property
    def reviewing(self) -> bool:
        return self.kind == 'third_party'


def _turn_id(task: dict[str, Any]) -> str:
    return str(task.get('_turnId') or (task.get('config') or {}).get('_turnId') or '')


def steered_records(task: dict[str, Any], output: dict[str, Any]) -> list[dict[str, Any]]:
    proj = output.get('projection') if isinstance(output.get('projection'), dict) else {}
    return [r for r in list(task.get('_userSteerInjects') or []) + list(proj.get('_userSteerInjects') or [])
            if isinstance(r, dict)]


def _output_turn(owner: int, conv_id: str, turn_id: str) -> dict[str, Any] | None:
    from lib.turn_lifecycle import get_turn
    out = get_turn(conv_id, turn_id, user_id=owner) if turn_id else None
    return (out if isinstance(out, dict) and out.get('conversationId') == conv_id
            and out.get('turnId') == turn_id and out.get('actor') == 'assistant' else None)


def _input_turn(owner: int, conv_id: str, output: dict[str, Any]) -> dict[str, Any] | None:
    from lib.turn_lifecycle import get_turn
    pid = output.get('parentTurnId')
    parent = get_turn(conv_id, pid, user_id=owner) if pid else None
    return parent if isinstance(parent, dict) and parent.get('conversationId') == conv_id else None


def _reviews_channel_batch(parent: dict[str, Any] | None) -> bool:
    from lib.turn_initiation import INITIATOR_CHANNEL, resolve_turn_initiator
    return parent is not None and resolve_turn_initiator(parent) == INITIATOR_CHANNEL


def _authored_text(turn: dict[str, Any]) -> str:
    return _rust('channels.assistant.authored_text', {'turn': turn})['text']


def turn_authority(task: dict[str, Any], owner: int, conversation_id: str, *, store=None) -> TurnAuthority:
    from lib.channels.delivery import is_event_command
    from lib.turn_initiation import require_human_turn, steered_input_turn
    output = _output_turn(owner, conversation_id, _turn_id(task))
    if output is None:
        return TurnAuthority('nonhuman')
    parent = _input_turn(owner, conversation_id, output)
    kind, events, owner_texts = 'nonhuman', set(), []
    if parent is not None:
        try:
            require_human_turn(parent, user_id=owner)
            kind = 'owner'
            owner_texts.append(_authored_text(parent))
        except ValueError:
            if _reviews_channel_batch(parent):
                kind = 'third_party'
                events.update(_rust('channels.assistant.origin_events', {'parent': parent})['events'])
    if store is None:
        from lib.channels.store import ChannelStore
        store = ChannelStore(owner)
    for rec in steered_records(task, output):
        cmd = rec.get('commandId')
        if is_event_command(cmd):
            batch = store.batch(cmd)
            if batch and batch.get('conversationId') == conversation_id:
                events.update(str(eid) for eid in batch.get('eventIds') or ())
            if kind == 'owner':
                kind = 'merged'
            continue
        if rec.get('author'):
            try:
                view = steered_input_turn(output, str(cmd or ''))
                require_human_turn(view, user_id=owner)
                if text := _authored_text(view):
                    owner_texts.append(text)
            except ValueError:
                pass
    return TurnAuthority(kind, frozenset(events), tuple(owner_texts))


def review_tool_ceiling(task: dict[str, Any], scope: dict[str, Any]) -> frozenset | None:
    turn_id = _turn_id(task)
    ident = [int(scope['user_id']), str(scope['conversation_id']), turn_id]
    cached = task.get(_REVIEW_CACHE)
    if isinstance(cached, dict) and cached.get('identity') == ident:
        return REVIEW_TOOLS if cached.get('reviewing') else None
    out = _output_turn(ident[0], ident[1], turn_id)
    reviewing = out is not None and _reviews_channel_batch(_input_turn(ident[0], ident[1], out))
    task[_REVIEW_CACHE] = {'identity': ident, 'reviewing': reviewing}
    return REVIEW_TOOLS if reviewing else None


def require_owner_named(authority: TurnAuthority, item_id: str) -> None:
    _rust('channels.assistant.require_owner_named', {'owner_texts': list(authority.owner_texts), 'item_id': item_id})


def command_chats(store) -> dict[str, str]:
    return {ch: chat for ch, tr in CHANNEL_TRAITS.items()
            if tr.get('commandChat') and (chat := str((store.account(ch) or {}).get('commandChat') or ''))}


def notice_command_chat(store, channel: str) -> str:
    accounts = {c: store.account(c) for c in dict.fromkeys((channel, 'dx')) if CHANNEL_TRAITS.get(c, {}).get('commandChat')}
    return _rust('channels.assistant.notice_command_chat', {'channel': channel, 'accounts': accounts})['command_chat']


def draft_notice_text(item: OutboxItem, thread_title: str) -> str:
    return _rust('channels.assistant.draft_notice_text', {'record': item.to_record(), 'thread_title': thread_title})['text']


def owner_note_lines(account: dict[str, Any] | None, threads: dict[str, dict[str, Any]], keys: list[str]) -> list[str]:
    return _rust('channels.assistant.owner_note_lines', {'account': account, 'threads': threads, 'keys': keys})['lines']


__all__ = ['REVIEW_TOOLS', 'ReviewCeiling', 'TurnAuthority', 'command_chats', 'draft_notice_text',
           'notice_command_chat', 'owner_note_lines', 'require_owner_named', 'review_tool_ceiling',
           'steered_records', 'turn_authority']
