"""Render the structured, always-on My Context prompt block and event items (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.user_profile._io import _PROFILE_MARKER, load_profile

logger = get_logger(__name__)

_CONSTANTS = _rb.call('profile', {'action': 'constants'})
PROFILE_TRUST_CLASSES = frozenset({'owner-stated', 'verified'})
USAGE_RULE: str = _CONSTANTS['usage_rule']
DIRECTIVES_HEADING: str = _CONSTANTS['directives_heading']
IDENTITY_HEADING: str = _CONSTANTS['identity_heading']
DELEGATION_HEADING: str = _CONSTANTS['delegation_heading']
DELEGATION_BOUND = tuple(tuple(row) for row in _CONSTANTS['delegation_bound'])


def profile_items(items: list[dict], *, identity: bool = True) -> list[dict]:
    return _rb.call('profile', {
        'action': 'profile_items', 'items': list(items or []), 'identity': bool(identity),
    })


def profile_body(items: list[dict]) -> str:
    return _rb.call('profile', {'action': 'profile_body', 'items': list(items or [])})


def render_profile_block(body: str | None = None, scope: str = '') -> str | None:
    if body is None:
        from lib.memory.user_profile._context import load_context
        body = profile_body(profile_items(load_context(scope)['items']))
    return _rb.call('profile', {'action': 'render_profile_block', 'body': body or ''})


def context_items_for_event(body: str | None = None, scope: str = '', *,
                            context_items: list[dict] | None = None) -> list[str]:
    if body is None:
        if context_items is None:
            from lib.memory.user_profile._context import load_context
            context_items = load_context(scope)['items']
        entries = _rb.call('profile', {'action': 'event_entries', 'context_items': list(context_items)})
        return [text for _id, text in entries]
    return _rb.call('profile', {'action': 'context_items_for_body', 'body': body or ''})


def context_ids_for_event(context_items: list[dict]) -> list[str]:
    entries = _rb.call('profile', {'action': 'event_entries', 'context_items': list(context_items)})
    return [item_id for item_id, _text in entries]


def profile_summary_for_event(body: str | None = None,
                              max_items: int = 8, scope: str = '') -> list[str]:
    if body is None:
        body = load_profile(scope)
    return _rb.call('profile', {
        'action': 'profile_summary_for_event', 'body': body or '', 'max_items': int(max_items),
    })
