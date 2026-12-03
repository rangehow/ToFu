"""lib/feishu/events.py — Event handlers for Feishu webhook events (Rust-backed)."""

from lib.error_envelope import _rust_bridge as _bridge
from lib.feishu._state import get_user_lock, pin_user_session
from lib.feishu.authority import is_admitted, resolve_sender
from lib.feishu.commands import MENU_MAP, dispatch_command
from lib.feishu.conversation import clear_pending, get_pending
from lib.feishu.messaging import send_text
from lib.feishu.pipeline import run_task_pipeline
from lib.log import get_logger
from lib.ttl_cache import TTLCache

logger = get_logger(__name__)
__all__ = ['handle_message_event', 'handle_menu_event']

_processed_msgs = TTLCache(ttl=300, max_size=10000, name='feishu_dedup')


def _is_duplicate(msg_id: str) -> bool:
    if _processed_msgs.has(msg_id):
        return True
    _processed_msgs.set(msg_id, True)
    return False


def _attr(obj, *names: str) -> str:
    for name in names:
        obj = getattr(obj, name, None)
    return obj or ''


def _to_raw_event(event_data, kind: str) -> dict:
    if isinstance(event_data, dict):
        return event_data
    evt = getattr(event_data, 'event', None)
    if evt is None:
        return {}
    if kind == 'message':
        msg = getattr(evt, 'message', None)
        return {'event': {
            'message': {k: _attr(msg, k) for k in ('message_id', 'message_type', 'content', 'chat_id')} if msg else {},
            'sender': {'sender_id': {'open_id': _attr(evt, 'sender', 'sender_id', 'open_id')}},
        }}
    return {'event': {
        'event_key': _attr(evt, 'event_key'), 'chat_id': _attr(evt, 'chat_id'),
        'operator': {'operator_id': {'open_id': _attr(evt, 'operator', 'operator_id', 'open_id')}},
    }}


def handle_message_event(event_data) -> None:
    """Handle im.message.receive_v1 — user sent a message to the bot."""
    message_id = open_id = chat_id = ''
    try:
        p = _bridge.call('fs_parse_message_event', {'raw': _to_raw_event(event_data, 'message')}, sanitize=True)
        message_id, text, open_id, chat_id, replies = p['message_id'], p['text'], p['open_id'], p['chat_id'], p['replies']
        if p.get('fallback_warning'):
            logger.warning('[FeishuBot] Failed to parse message content JSON, falling back to raw text: %s', p['fallback_warning'])
        if p['empty']:
            logger.debug('[FeishuBot] Empty message from %s — ignoring', p['open_id_short8'])
            return
        if not is_admitted(open_id):
            logger.warning('[FeishuBot] Unauthorized user: %s', p['open_id_short12'])
            send_text(message_id, replies['unauthorized'], chat_id=chat_id)
            return
        if _is_duplicate(message_id):
            logger.debug('[FeishuBot] Duplicate message %s — skipping', p['message_id_short12'])
            return
        logger.debug('[FeishuBot] Message from %s: %s', p['open_id_short8'], p['text_preview'])

        user_lock = get_user_lock(open_id)
        if not user_lock.acquire(timeout=120):
            send_text(message_id, replies['busy'], chat_id=chat_id, open_id=open_id)
            return
        try:
            with pin_user_session(open_id):
                if get_pending(open_id):
                    clear_pending(open_id)
                sender = resolve_sender(open_id)
                if sender is None:
                    logger.error('[FeishuBot] No application owner mapped for %s', p['open_id_short12'])
                    send_text(message_id, replies['unbound'], chat_id=chat_id, open_id=open_id)
                    return
                cmd_reply = dispatch_command(sender, text)
                reply = cmd_reply if cmd_reply is not None else run_task_pipeline(sender, text, source_message_id=message_id)
                send_text(message_id, reply, chat_id=chat_id, open_id=open_id)
        finally:
            user_lock.release()
    except Exception as exc:
        logger.error('[FeishuBot] handle_message_event failed: %s', exc, exc_info=True)
        try:
            send_text(message_id, '❌ 请求处理失败，请稍后重试', chat_id=chat_id, open_id=open_id)
        except Exception as notify_err:
            logger.debug('[FeishuBot] Failed to send error notification back to user: %s', notify_err, exc_info=True)


def handle_menu_event(event_data) -> None:
    """Handle application.bot.menu_v6 event — user clicked a bot menu item."""
    try:
        p = _bridge.call('fs_parse_menu_event', {'raw': _to_raw_event(event_data, 'menu'), 'menu_map': MENU_MAP}, sanitize=True)
        if p['empty']:
            return
        open_id, chat_id, replies = p['open_id'], p['chat_id'], p['replies']
        logger.debug('[FeishuBot] Menu event: key=%s user=%s', p['event_key'], p['open_id_short8'])
        if not is_admitted(open_id):
            send_text(None, replies['unauthorized'], chat_id=chat_id, open_id=open_id)
            return
        sender = resolve_sender(open_id)
        if sender is None:
            send_text(None, replies['unbound'], chat_id=chat_id, open_id=open_id)
            return
        cmd_reply = dispatch_command(sender, p['cmd_text'])
        if cmd_reply:
            send_text(None, cmd_reply, chat_id=chat_id, open_id=open_id)
    except Exception as exc:
        logger.error('[FeishuBot] handle_menu_event failed: %s', exc, exc_info=True)
