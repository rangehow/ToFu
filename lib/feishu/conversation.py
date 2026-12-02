"""Per-Feishu-user state and owner-scoped conversation turn persistence (Rust-backed)."""

from __future__ import annotations

from lib.error_envelope import _rust_bridge as _bridge
from lib.feishu.user_state import feishu_user_sessions
from lib.log import get_logger

logger = get_logger(__name__)


def _fwd(attr: str):
    return lambda *args: getattr(feishu_user_sessions, attr)(*args)


for _fn, _attr in (
    ('get_history', 'history'), ('append_message', 'append_message'), ('clear_history', 'clear_history'),
    ('new_conv_id', 'new_conversation_id'), ('get_conv_id', 'conversation_id'), ('set_model', 'set_model'),
    ('get_mode', 'mode'), ('set_mode', 'set_mode'), ('set_project', 'set_project'),
    ('get_pending', 'pending'), ('set_pending', 'set_pending'), ('clear_pending', 'clear_pending'),
):
    globals()[_fn] = _fwd(_attr)


def get_model(user_id: str) -> str:
    from lib import LLM_MODEL
    return feishu_user_sessions.model(user_id, LLM_MODEL)


def get_project(user_id: str) -> str:
    return feishu_user_sessions.project(user_id, '')


def persist_exchange(sender, user_message: dict, assistant_message: dict) -> bool:
    """Append one completed exchange of ``sender`` (a ``FeishuSender``)."""
    from lib.turn_lifecycle import (
        LifecycleConflict, attempt_dispatch_lock, bind_task, claim_attempt_start,
        create_turn_pair, get_attempt, get_conversation_revision, record_task_event,
    )

    conv_id = get_conv_id(sender.open_id)
    prep = _bridge.call('fs_prepare_exchange', {
        'owner_user_id': sender.owner_user_id, 'open_id': sender.open_id,
        'is_owner': bool(sender.is_owner), 'sender_identity': sender.identity(),
        'conversation_id': conv_id, 'user_message': user_message,
        'assistant_message': assistant_message, 'fallback_model': get_model(sender.open_id),
    }, sanitize=True)
    owner_id = prep['owner_id']
    try:
        result = create_turn_pair(
            conv_id, command_id=prep['command_id'], input_projection=prep['input_projection'],
            config=prep['config'], kind=prep['kind'], user_id=owner_id, input_actor=prep['input_actor'],
            input_kind=prep['input_kind'], conversation_defaults=prep['conversation_defaults'],
        )
    except LifecycleConflict as exc:
        logger.warning('[Feishu] conversation %s rejected exchange: %s', conv_id, exc.code)
        return False

    attempt_id = result['attempt']['attemptId']
    with attempt_dispatch_lock(attempt_id):
        attempt = get_attempt(attempt_id, user_id=owner_id)
        if attempt.get('status') == 'completed':
            return True
        if not claim_attempt_start(attempt_id, user_id=owner_id):
            logger.warning('[Feishu] exchange attempt is not claimable attempt=%s status=%s', attempt_id, attempt.get('status'))
            return False
        built = _bridge.call('fs_build_exchange_task', {
            'attempt_id': attempt_id, 'turn_id': result['turn']['turnId'], 'conversation_id': conv_id,
            'owner_id': owner_id, 'model': prep['model'], 'config': prep['config'], 'answer': prep['answer'],
        }, sanitize=True)
        if bind_task(attempt_id, built['synthetic_task_id'], user_id=owner_id) is None:
            logger.error('[Feishu] could not bind exchange attempt=%s', attempt_id)
            return False
        if not record_task_event(built['task'], built['event']):
            logger.error('[Feishu] terminal exchange write was rejected attempt=%s', attempt_id)
            return False
    try:
        from lib.conversations import notify_conv_changed
        notify_conv_changed(conv_id, rev=get_conversation_revision(conv_id, user_id=owner_id), user_id=owner_id)
    except Exception:
        logger.debug('[Feishu] conversation notification failed', exc_info=True)
    return True


__all__ = [
    'append_message', 'clear_history', 'clear_pending', 'get_conv_id', 'get_history',
    'get_mode', 'get_model', 'get_pending', 'get_project', 'new_conv_id',
    'persist_exchange', 'set_mode', 'set_model', 'set_pending', 'set_project',
]
