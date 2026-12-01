"""lib/memory/user_profile/_io.py — profile body persistence + markers (Rust-backed)."""

from __future__ import annotations

from lib.log import audit_log, get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.user_profile._paths import profile_path

logger = get_logger(__name__)

_PROFILE_MARKER = '[USER CONTEXT]'
_PROFILE_DETAIL_MARKER = '[USER CONTEXT — relevant detail]'
_CORE_HEADERS = frozenset({'preferences', 'response preferences', 'about the user', 'work rules'})


def load_profile(scope: str = '') -> str:
    try:
        from lib.memory.user_profile._context import legacy_profile_body
        return legacy_profile_body(scope)
    except Exception as e:
        logger.warning('[UserProfile] structured read failed (%s): %s', profile_path(scope), e)
        return ''


def profile_char_count(body: str | None = None, scope: str = '') -> int:
    if body is None:
        body = load_profile(scope)
    return len(body or '')


def save_profile(body: str, scope: str = '') -> dict:
    path = profile_path(scope)
    body = (body or '').strip()
    try:
        from lib.memory.user_profile._context import legacy_items_to_context, save_context_items
        structured = legacy_items_to_context(parse_items(body)) if body else []
        res = save_context_items(structured, scope)
    except Exception as e:
        logger.error('[UserProfile] structured save failed (%s): %s', path, e, exc_info=True)
        return {'path': path, 'chars': len(body), 'saved': False}
    res['path'] = path
    audit_log('user_profile_saved', chars=res['chars'])
    return res


def parse_items(body: str | None = None, scope: str = '') -> list[dict]:
    if body is None:
        body = load_profile(scope)
    return _rb.call('profile', {'action': 'parse_items', 'body': body or ''})


def serialize_items(items: list[dict]) -> str:
    return _rb.call('profile', {'action': 'serialize_items', 'items': list(items or [])})


def save_items(items: list[dict], scope: str = '') -> dict:
    return save_profile(serialize_items(items), scope)
