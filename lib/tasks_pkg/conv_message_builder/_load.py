"""Public entrypoints + authority load for the conversation message builder (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.context_composer import append_injection
from lib.tasks_pkg.conv_message_builder._transform import _transform_messages
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def build_branch_api_messages(
    conv_id: str,
    msg_idx: int,
    branch_idx: int,
    config: dict,
    *,
    user_id: int,
) -> list[dict] | None:
    """Build API-ready messages for a branch conversation."""
    raw_messages = _load_messages_from_db(conv_id, user_id=user_id)
    if raw_messages is None:
        return None
    sliced = _rust_bridge.call(
        'conv_message_builder.slice_branch_messages',
        {'raw_messages': raw_messages, 'msg_idx': int(msg_idx), 'branch_idx': int(branch_idx)},
        sanitize=True,
    )
    if not sliced.get('ok'):
        logger.warning(
            '[MsgBuilder] Branch slice rejected (%s) conv=%s msg=%d branch=%d len=%d',
            sliced.get('reason'), conv_id, msg_idx, branch_idx, len(raw_messages),
        )
        return None
    logger.info(
        '[MsgBuilder] Branch conv=%s msg=%d branch=%d: context=%d + branch=%d msgs',
        conv_id, msg_idx, branch_idx, sliced['main_context_len'], sliced['branch_len'],
    )
    transformed = _transform_messages(sliced['combined'], config, user_id=user_id)
    append_injection(
        transformed, 'branch_context', sliced['prefix'], flags={'_isBranchContext': True},
    )
    return transformed


def build_api_messages_from_db(
    conv_id: str,
    config: dict,
    *,
    exclude_last: bool = False,
    preloaded_messages: list[dict] | None = None,
    user_id: int,
) -> list[dict] | None:
    """Load conversation messages from DB and build API-ready messages."""
    if preloaded_messages is not None:
        raw_messages = preloaded_messages
    else:
        raw_messages = _load_messages_from_db(conv_id, user_id=user_id)
        if raw_messages is None:
            return None

    caution = _lifecycle_caution_note(raw_messages) if exclude_last else None
    built = _transform_messages(raw_messages, config, exclude_last=exclude_last, user_id=user_id)

    if caution and built and _append_note_as_tail_user(built, caution):
        logger.warning(
            '[MsgBuilder] conv=%s lifecycle no-refire note injected', conv_id,
        )
        try:
            from lib.log import audit_log
            audit_log('lifecycle_recovery_norefire_note', conv_id=conv_id)
        except Exception as _e:
            logger.debug('[MsgBuilder] audit for lifecycle note skipped: %s', _e)

    return built


_LIFECYCLE_CAUTION_NOTE = (
    '[系统提示 / system note] 上一个被中断的回合在结果未知的情况下发出过服务器'
    '重启/关机类指令（restart/shutdown）。该指令可能已经成功执行——严禁再次发出'
    '同类指令；只允许做只读检查（如 data/.server_boots.json、进程与端口状态）确认'
    '当前状态，并向真人用户报告：重启/关机操作必须经真人批准。\n'
    '(The interrupted turn already issued a server restart/shutdown command whose '
    'outcome is unknown — it may have succeeded. Do NOT issue it again: verify '
    'state read-only and report to the human; restart/shutdown requires human '
    'approval.)'
)


def _lifecycle_caution_note(raw_messages: list[dict]) -> str | None:
    """Return the no-refire note when the interrupted tail carries lifecycle calls."""
    if not raw_messages or not isinstance(raw_messages[-1], dict):
        return None
    tail = raw_messages[-1]
    if tail.get('role') != 'assistant' or not tail.get('interruptedReason'):
        return None
    try:
        from lib.lifecycle_approval import detect_lifecycle_calls
        if detect_lifecycle_calls(tail.get('toolRounds')):
            return _LIFECYCLE_CAUTION_NOTE
    except Exception as e:
        logger.debug('[MsgBuilder] lifecycle-call detection failed: %s', e)
    return None


def _append_note_as_tail_user(built: list[dict], note: str) -> bool:
    """Append an engine-authored recovery note without rewriting history."""
    if not isinstance(built, list) or not note:
        return False
    return append_injection(
        built, 'lifecycle_recovery', note, flags={'_isLifecycleCaution': True},
    ) is not None


def _load_messages_from_db(conv_id: str, *, user_id: int) -> list[dict] | None:
    """Load canonical messages through the conversation repository."""
    try:
        from lib.conversations.repository import get_conversation
        snapshot = get_conversation(conv_id, user_id=int(user_id))
        if snapshot is None:
            logger.warning('[MsgBuilder] conv=%s not found', conv_id)
            return None
        messages = snapshot.messages
        if not isinstance(messages, list):
            logger.warning('[MsgBuilder] conv=%s messages is not a list: %s',
                           conv_id, type(messages).__name__)
            return None
        return messages
    except Exception as e:
        logger.error('[MsgBuilder] Failed to load conv=%s: %s', conv_id, e, exc_info=True)
        return None
