"""Structural message-list fixes backed by Rust `tofu-core-utils`."""

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)


def _fix_empty_user_messages(messages: list) -> list:
    """Replace empty user/tool message content with a placeholder in place."""
    if not messages:
        return messages
    res = _rust_call('ls_fix_empty_user_messages', {'messages': messages})
    for fix in res['fixes']:
        messages[fix['index']]['content'] = fix['placeholder']
        logger.warning('[build_body] Replaced empty %s message at index %d '
                       'with placeholder (would trigger Anthropic HTTP 400)',
                       fix['role'], fix['index'])
    if res['fixed_user'] or res['fixed_tool']:
        logger.info('[build_body] Empty-content fixes: user=%d tool=%d',
                    res['fixed_user'], res['fixed_tool'])
    return messages


def _strip_empty_text_blocks(messages: list) -> list:
    """Normalize invalid blank text blocks and empty tool-call content in place."""
    if not messages:
        return messages
    res = _rust_call('ls_strip_empty_text_blocks', {'messages': messages})
    for upd in res['updates']:
        msg = messages[upd['index']]
        action = upd['action']
        if action == 'pop_content':
            msg.pop('content', None)
        elif action == 'set_content':
            msg['content'] = upd['content']
        if 'spans' in upd:
            msg['_contextLineageSpans'] = upd['spans']
    stripped = res['stripped']
    locations = res['locations']
    if stripped:
        logger.warning('[build_body] Normalized %d empty text block(s) from '
                       'message content at %s%s — strict providers HTTP 400 '
                       'on them (Kimi: "text content is empty")',
                       stripped, ', '.join(locations),
                       ' …' if stripped > len(locations) else '')
    return messages


def _drop_empty_assistant_messages(messages: list) -> list:
    """Drop pure-ghost assistant messages; returns a new list."""
    if not messages:
        return list(messages)

    # Parsed by packages/tofu-xtask/src/execution_and_tokens.rs — keep verbatim.
    def _is_ghost(msg: dict) -> bool:
        if not isinstance(msg, dict) or msg.get('role') != 'assistant':
            return False
        if (msg.get('tool_calls') or msg.get('function_call')
                or msg.get('reasoning_content') or msg.get('reasoning_details')
                or msg.get('thinking_signature')
                or msg.get('_responses_items')
                or msg.get('_anthropic_content_blocks')):
            return False
        return bool(_rust_call('ls_is_ghost_content', {'content': msg.get('content')}))

    # Anchored by tests/tasks_pkg/test_empty_assistant_ghost_wire.py — keep verbatim.
    kept = []
    dropped = 0
    for msg in messages:
        if _is_ghost(msg):
            dropped += 1
            continue
        kept.append(msg)

    if dropped:
        logger.warning('[build_body] Dropped %d empty assistant message(s) '
                       '(pure ghosts — strict providers HTTP 400 on them)',
                       dropped)
    return kept


def _is_synthetic_context_msg(msg) -> bool:
    """True when a message is a designed synthetic-context seam."""
    return bool(_rust_call('ls_is_synthetic_context_msg', {'message': msg}))


def _merge_consecutive_same_role(messages: list) -> list:
    """Merge consecutive same-role messages and classify original seams."""
    if not messages:
        return []
    res = _rust_call('ls_merge_consecutive_same_role', {'messages': messages})
    merged = res['messages']
    merge_count = res['merge_count']
    if merge_count:
        synth_cache: dict[int, bool] = {}

        def _is_synth(index: int) -> bool:
            if index not in synth_cache:
                synth_cache[index] = _is_synthetic_context_msg(messages[index])
            return synth_cache[index]

        expected = 0
        unexpected = []
        for edge in res['merge_edges']:
            if _is_synth(edge['prev_idx']) or _is_synth(edge['curr_idx']):
                expected += 1
            elif len(unexpected) < 6:
                unexpected.append(
                    f"#{edge['curr_idx']}/{edge['role']} {edge['shape']}")
        if unexpected:
            logger.warning('[build_body] Merged %d consecutive same-role message(s) '
                           '(%d → %d messages); %d UNEXPECTED pair(s) at %s — a '
                           'producer is generating same-role adjacency; fix the '
                           'source, not the symptom',
                           merge_count, len(messages), len(merged),
                           len(unexpected), ', '.join(unexpected))
        if expected:
            logger.debug('[build_body] Merged %d designed synthetic-context pair(s) '
                         '(carrier/attachment/inbox seams — silent by design)',
                         expected)
    return merged
