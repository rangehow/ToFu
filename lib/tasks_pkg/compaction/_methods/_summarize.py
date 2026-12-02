# HOT_PATH
"""Advanced-host LLM example — ``summarize_oldest_turn`` (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._steps import STEP_KIND_STRUCTURAL, CompactionContext, register_step
from lib.tasks_pkg.compaction._methods._shared import _log_id

logger = get_logger(__name__)


@register_step('summarize_oldest_turn', kind=STEP_KIND_STRUCTURAL, needs=('llm',))
def summarize_oldest_turn(ctx: CompactionContext) -> int:
    """Replace the single oldest evictable turn with a terse cheap-model summary."""
    editor = ctx.edit
    if editor is None:
        return 0
    evictable = editor.evictable_turns()
    if not evictable:
        return 0
    oldest = evictable[0]
    msgs = ctx.messages
    plan = _rust_bridge.call('methods_summarize_turn_blob', {'messages': msgs, 'indices': list(oldest.indices)})
    if not plan['usable']:
        return 0
    summary = ctx.summarize(
        str(plan['blob']),
        instruction='Summarize this earlier turn of a coding session in 2-3 sentences, preserving file paths, decisions, and outcomes.',
        max_tokens=256,
    )
    if not summary:
        return 0
    saved = editor.drop_turns([oldest])
    if saved <= 0:
        return 0
    summary_msg = {'role': 'assistant', 'content': f'[Earlier turn summarized] {summary}'}
    msgs.insert(min(oldest.start, len(msgs)), summary_msg)
    saved -= len(summary_msg['content']) // 4
    logger.info('[Adv-summary] conv=%s  summarized + dropped oldest turn (~%d net tokens saved)', _log_id(ctx.conv_id), max(0, saved))
    return max(0, saved)
