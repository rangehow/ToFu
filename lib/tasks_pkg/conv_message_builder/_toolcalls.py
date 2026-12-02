"""Structured tool-call reconstruction for the conversation message builder (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge
from lib.tool_results.tool_round_identity import tool_round_batches
from lib.tool_results.tool_round_replay import (
    model_tool_content,
    pair_announced_tool_calls,
    scan_replayable_tool_round_prefix,
)

logger = get_logger(__name__)


def build_assistant_tool_call_message(
    *,
    tool_calls: list,
    content=None,
    reasoning_content=None,
    thinking_signature=None,
    responses_items=None,
    anthropic_content_blocks=None,
) -> dict:
    """Assemble a normalized assistant/tool_call message in canonical key order."""
    return _rust_bridge.call(
        'conv_message_builder.build_assistant_tool_call_message',
        {
            'tool_calls': tool_calls,
            'content': content if isinstance(content, str) else None,
            'reasoning_content': reasoning_content if isinstance(reasoning_content, str) else None,
            'thinking_signature': thinking_signature if isinstance(thinking_signature, str) else None,
            'responses_items': (
                list(responses_items) if isinstance(responses_items, (list, tuple)) else None
            ),
            'anthropic_content_blocks': (
                list(anthropic_content_blocks)
                if isinstance(anthropic_content_blocks, (list, tuple))
                else None
            ),
        },
        sanitize=True,
    )


def _is_reconstructable_round(r: dict) -> bool:
    replay_prefix = scan_replayable_tool_round_prefix([r])
    return len(replay_prefix.rounds) == 1


def _reconstruct_tool_call_messages(rounds: list[dict]) -> list[dict] | None:
    """Expand ``toolRounds`` into structured assistant/tool message pairs."""
    if not isinstance(rounds, (list, tuple)):
        return None
    replay_prefix = scan_replayable_tool_round_prefix(rounds)
    rounds = list(replay_prefix.rounds)
    if replay_prefix.delegated_receipt_count:
        logger.info(
            '[conv_message_builder] Omitted %d delegated audit receipts from '
            'model replay: matching result IDs already occur in accepted '
            'containers of the same invocation/round',
            replay_prefix.delegated_receipt_count,
            extra={
                'tofu_event_name': 'model_replay.delegated_receipts_covered',
                'tofu_event_fields': {
                    'delegated_receipt_count': replay_prefix.delegated_receipt_count,
                },
            },
        )
    if replay_prefix.blocked_position is not None:
        logger.warning(
            '[conv_message_builder] Stopped tool replay at causal gap position '
            '%d (%s); later occurrences remain audit-only',
            replay_prefix.blocked_position,
            replay_prefix.blocked_reason,
        )
    if not rounds:
        return None
    rounds = pair_announced_tool_calls(rounds)
    batches = [
        [{**r, '_resolvedModelToolContent': model_tool_content(r)} for r in batch]
        for batch in tool_round_batches(rounds)
    ]
    return list(
        _rust_bridge.call(
            'conv_message_builder.build_tool_call_messages_from_batches',
            {'batches': batches},
            sanitize=True,
        )
    )
