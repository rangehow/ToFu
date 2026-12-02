"""Goal-run pin state helpers (Rust-backed message & settings scanners)."""

from __future__ import annotations

from lib.billing import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)
_RESOLVER_MESSAGE_WINDOW = 128


def clear_run_id(conv_id: str, *, user_id: int) -> None:
    if not conv_id:
        return
    try:
        from lib.conversations import update_conversation_settings

        def _mut(settings):
            if not _rust_bridge.call('goal_run_pins_clear_mut', {'settings': settings}, sanitize=True, strict=False)['changed']:
                return False
            for k in ('autopilotRunId', 'autopilotTurnCount', 'autopilotVuHistory', 'autopilotProgress'):
                settings.pop(k, None)
            return None

        update_conversation_settings(conv_id, _mut, user_id=user_id, notify=False)
    except Exception as e:
        logger.debug('[Autopilot] clear_run_id failed conv=%s: %s', conv_id, e)


def _snapshot_pinned_run_id(snapshot) -> str:
    return str(_rust_bridge.call('goal_run_pins_snapshot_pinned', {'raw_settings': snapshot.get('settings')}, sanitize=True, strict=False))


def _latest_stamped_run_id(messages: list) -> str:
    return str(_rust_bridge.call('goal_run_pins_latest_stamped', {'messages': list(messages or ())}, sanitize=True, strict=False))


def _snapshot_has_unloaded_prefix(snapshot) -> bool:
    return bool(_rust_bridge.call('goal_run_pins_has_unloaded_prefix', {'msg_len': len(snapshot.messages), 'msg_count': snapshot.get('msg_count'), 'window': _RESOLVER_MESSAGE_WINDOW}, strict=False))


def _anchor_from_messages(messages: list, run_id: str) -> tuple[bool, str]:
    res = _rust_bridge.call('goal_run_pins_anchor_from_messages', {'messages': list(messages or ()), 'run_id': run_id}, sanitize=True, strict=False)
    return bool(res['found']), str(res['turn_id'])


def resolve_recent_run_id(conv_id: str, *, user_id: int) -> str:
    if not conv_id:
        return ''
    try:
        from lib.conversations.repository import get_conversation
        meta = get_conversation(conv_id, user_id=user_id, include_messages=False)
        if meta is None:
            return ''
        if pinned := _snapshot_pinned_run_id(meta):
            return pinned
        tail = get_conversation(conv_id, user_id=user_id, message_window=_RESOLVER_MESSAGE_WINDOW)
        if tail is None:
            return ''
        if pinned := _snapshot_pinned_run_id(tail):
            return pinned
        run_id = _latest_stamped_run_id(tail.messages)
        if run_id or not _snapshot_has_unloaded_prefix(tail):
            return run_id
        snap = get_conversation(conv_id, user_id=user_id)
        return (_snapshot_pinned_run_id(snap) or _latest_stamped_run_id(snap.messages)) if snap is not None else ''
    except Exception:
        return ''


def resolve_run_anchor_turn_id(conv_id: str, run_id: str, *, user_id: int) -> str:
    if not conv_id or not run_id:
        return ''
    try:
        from lib.conversations.repository import get_conversation
        snap = get_conversation(conv_id, user_id=user_id, message_window=_RESOLVER_MESSAGE_WINDOW)
        if snap is None:
            return ''
        found, anchor = _anchor_from_messages(snap.messages, run_id)
        if found or not _snapshot_has_unloaded_prefix(snap):
            return anchor
        full = get_conversation(conv_id, user_id=user_id)
        return _anchor_from_messages(full.messages, run_id)[1] if full is not None else ''
    except Exception:
        return ''


def update_objective_from_receipt(conv_id: str, objective: str, *, user_id: int) -> bool:
    objective = (objective or '').strip()
    if not conv_id or not objective:
        return False
    try:
        from lib.conversations import update_conversation_settings
        out = {'updated': False}

        def _mut(settings):
            if not _rust_bridge.call('goal_run_pins_update_objective_mut', {'settings': settings, 'objective': objective}, sanitize=True, strict=False)['updated']:
                return False
            settings['autopilotObjective'] = objective
            out['updated'] = True
            return None

        return out['updated'] if update_conversation_settings(conv_id, _mut, user_id=user_id, notify=False) is not None else False
    except Exception:
        return False


__all__ = ['clear_run_id', 'resolve_recent_run_id', 'resolve_run_anchor_turn_id']
