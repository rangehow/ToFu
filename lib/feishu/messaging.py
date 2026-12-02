"""lib/feishu/messaging.py — Send messages to Feishu via Lark API (Rust-backed planning)."""

from lib.error_envelope import _rust_bridge as _bridge
from lib.feishu._state import FEISHU_MSG_LIMIT, _lark_client_lock
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['split_message', 'send_text']


def _get_lark_client():
    """Lazy-initialize the Lark API client singleton (thread-safe)."""
    import lib.feishu._state as _st
    if _st._lark_client is None:
        with _lark_client_lock:
            if _st._lark_client is None:
                import lark_oapi as lark
                _st._lark_client = (
                    lark.Client.builder().app_id(_st.APP_ID).app_secret(_st.APP_SECRET)
                    .log_level(lark.LogLevel.WARNING).build()
                )
    return _st._lark_client


def split_message(text: str, limit: int = FEISHU_MSG_LIMIT) -> list:
    """Split text into chunks that fit Feishu's message size limit."""
    return _bridge.call('fs_split_message', {'text': text, 'limit': limit})['chunks']


def send_text(message_id: str | None, text: str, chat_id: str = None, open_id: str = None) -> None:
    """Send a text message to Feishu (priority: reply > chat_id > open_id)."""
    plan = _bridge.call('fs_plan_send_text', {
        'message_id': message_id, 'text': text or '', 'chat_id': chat_id,
        'open_id': open_id, 'limit': FEISHU_MSG_LIMIT,
    })
    if plan['skip']:
        return

    from lark_oapi.api.im.v1 import (
        CreateMessageRequest, CreateMessageRequestBody, ReplyMessageRequest, ReplyMessageRequestBody,
    )
    client, actions = _get_lark_client(), plan['actions']
    total = int(plan.get('total_chunks', len(actions)))
    for idx, act in enumerate(actions):
        try:
            if act['kind'] == 'reply':
                body = ReplyMessageRequestBody.builder().msg_type(act['msg_type']).content(act['content']).build()
                resp = client.im.v1.message.reply(ReplyMessageRequest.builder().message_id(act['target']).request_body(body).build())
            else:
                body = CreateMessageRequestBody.builder().receive_id(act['target']).msg_type(act['msg_type']).content(act['content']).build()
                resp = client.im.v1.message.create(CreateMessageRequest.builder().receive_id_type(act['kind']).request_body(body).build())
            if not resp.success():
                logger.warning('[FeishuBot] Send failed: code=%s msg=%s', resp.code, resp.msg)
        except Exception as exc:
            logger.error('[FeishuBot] Send exception (chunk %d/%d): %s', idx + 1, total, exc, exc_info=True)
    if plan['no_target']:
        logger.warning('[FeishuBot] send_text: no target (message_id, chat_id, open_id)')
