# HOT_PATH
"""Hermes faithful compaction methods.

  * ``prune_tool_outputs_hermes`` — informative-stub pre-pass (LLM-free)
  * ``summarize_hermes``          — iterative running summary (trigger ctx*0.50)

Verified against ``NousResearch/hermes-agent``
``agent/context_compressor.py`` (see ``_faithful_methods`` docstring).
"""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction._steps import (
    STEP_KIND_STRUCTURAL,
    CompactionContext,
    register_step,
)

from ._shared import (
    _apply_summary,
    _content_text,
    _msg_tokens,
    _raw_context_limit,
    _select_middle_turns,
    _tok,
)
from ._state import (
    _cooldown_ok,
    _log_id,
    _running_summaries,
    _summary_state_lock,
)

logger = get_logger(__name__)


# ═══════════════════════════════════════════════════════════════════════════════
#  Hermes — _prune_old_tool_results() / _summarize_tool_result() (informative stubs)
# ═══════════════════════════════════════════════════════════════════════════════

_HERMES_PRUNE_MIN_CHARS = 200


def _hermes_tool_stub(msg: dict) -> str:
    """Build a Hermes-style informative 1-line stub for a tool output."""
    from lib.tasks_pkg.compaction import _rust_bridge

    return str(_rust_bridge.call('methods_hermes_tool_stub', {'message': msg}))


@register_step('prune_tool_outputs_hermes')
def prune_tool_outputs_hermes(ctx: CompactionContext) -> int:
    """Hermes pre-pass: replace OLD tool outputs with informative 1-line stubs."""
    from lib.tasks_pkg.compaction import _rust_bridge

    messages = ctx.messages
    protect = int(getattr(ctx.constants, 'HERMES_PRUNE_PROTECT', 20_000))
    plan = _rust_bridge.call(
        'methods_plan_prune_hermes',
        {
            'messages': messages,
            'protect_tokens': protect,
            'cache_prefix_count': int(ctx.cache_prefix_count),
            'ignore_cache_prefix': bool(ctx.ignore_cache_prefix),
        },
    )
    mutations = plan['mutations']
    for m in mutations:
        msg = messages[int(m['idx'])]
        msg['content'] = m['newContent']
        ctx.stamp(msg, int(m['beforeChars']), int(m['afterChars']))
    if mutations:
        logger.info('[Hermes-prune] conv=%s stubbed %d old tool outputs',
                    _log_id(ctx.conv_id), len(mutations))
    return int(plan['tokensSaved'])


# ═══════════════════════════════════════════════════════════════════════════════
#  Hermes summarize — iterative running summary, trigger ctx*0.50, head=3 tail=0.20
# ═══════════════════════════════════════════════════════════════════════════════

_HERMES_SECTIONS = (
    '## Active Task\n## In Progress\n## Pending User Asks\n## Remaining Work'
)
_HERMES_THRESHOLD_PCT = 0.50
_HERMES_PROTECT_FIRST_N = 3
_HERMES_TAIL_RATIO = 0.20
_HERMES_PROTECT_LAST_N = 20


@register_step('summarize_hermes', kind=STEP_KIND_STRUCTURAL, needs=('llm',))
def summarize_hermes(ctx: CompactionContext) -> int:
    """Hermes _generate_summary: trigger prompt_tokens ≥ context_length×0.50;
    protect head (protect_first_n=3) + tail (ratio 0.20, floor protect_last_n=20);
    ITERATIVE running summary (previous fed back); 4-section SUMMARY_PREFIX."""
    ctx_len = _raw_context_limit(ctx)
    threshold = int(ctx_len * _HERMES_THRESHOLD_PCT)
    total = _tok(ctx.messages, ctx.task)
    if total < threshold:
        logger.debug('[Hermes] conv=%s under threshold (%d<%d) — skip',
                     _log_id(ctx.conv_id), total, threshold)
        return 0
    if not _cooldown_ok(ctx.conv_id):
        return 0

    tail_budget = int(threshold * _HERMES_TAIL_RATIO)
    middle, text = _select_middle_turns(
        ctx,
        tail_budget,
        protect_first_n=_HERMES_PROTECT_FIRST_N,
        protect_last_n=_HERMES_PROTECT_LAST_N,
    )
    if not middle or len(text) < 400:
        return 0

    with _summary_state_lock:
        prev = _running_summaries.get(ctx.conv_id, '')
    if prev:
        instruction = (
            'You maintain a RUNNING summary of an AI coding agent session. '
            'Below is the CURRENT running summary then NEW transcript. UPDATE '
            'the running summary: migrate completed items out of "In Progress", '
            'fold finished work into "Active Task", add new pending items. '
            'PRESERVE file paths, identifiers, error messages verbatim. Keep '
            f'EXACTLY these sections:\n{_HERMES_SECTIONS}\nOutput ONLY the updated summary.'
        )
        blob = f'=== CURRENT RUNNING SUMMARY ===\n{prev}\n\n=== NEW TRANSCRIPT ===\n{text}'
    else:
        instruction = (
            'Summarize this AI coding agent session into a running summary. '
            'PRESERVE file paths, identifiers, error messages verbatim. Use '
            f'EXACTLY these sections:\n{_HERMES_SECTIONS}\nOutput ONLY the summary.'
        )
        blob = text
    summary = ctx.summarize(blob, instruction=instruction,
                            max_tokens=int(getattr(ctx.constants,
                                                   'FAITHFUL_SUMMARY_MAX_TOKENS', 1800)))
    if not summary:
        return 0
    with _summary_state_lock:
        _running_summaries[ctx.conv_id] = summary
    saved = _apply_summary(
        ctx, middle, summary, '[Running summary of session so far]', total)
    logger.info('[Hermes] conv=%s threshold %d≥%d → iterative summary (%s, %d turns, ~%d tok)',
                _log_id(ctx.conv_id), total, threshold,
                'updated' if prev else 'initial', len(middle), saved)
    return saved
