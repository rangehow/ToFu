"""Intent-stall nudge — four-criterion classifier (Rust-backed)."""

from __future__ import annotations

import re
from typing import Any

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge
from lib.tool_results.tool_round_identity import execution_batch_keys

logger = get_logger(__name__)

END_TURN_MARKER = '[END_TURN:'
END_TURN_AWAITING_HUMAN = 'awaiting_human'
END_TURN_DONE = 'done'
END_TURN_BLOCKED = 'blocked'
_VALID_END_REASONS = frozenset({
    END_TURN_AWAITING_HUMAN,
    END_TURN_DONE,
    END_TURN_BLOCKED,
})
SILENT_TURN_MARKER = '[SILENT]'
_END_TURN_TOKEN_RE = re.compile(r'\[END_TURN:[^\]]*\]')
_HUMAN_HANDOFF_TOOLS = frozenset({'ask_user', 'request_human_input'})
_NON_RETRYABLE_MARKERS = (
    'is not a real tool',
    'not in the list of tools available',
)

NUDGE_TEXT = (
    '[SYSTEM: UNRESOLVED TOOL FAILURE]\n'
    'A previous tool call was rejected or failed, and no later tool result '
    'has resolved that failure. This response contains no tool calls.\n\n'
    'Inspect the failure evidence before deciding the next action. A failed '
    'command may already have executed and changed state; do not blindly '
    'repeat side effects. If recovery is needed, use an appropriate tool, '
    'adjusting invalid arguments or checking existing state first.\n'
    'If you are waiting on the user, or the task is genuinely finished or '
    f'blocked, end your turn with {END_TURN_MARKER} awaiting_human], '
    f'{END_TURN_MARKER} done] or {END_TURN_MARKER} blocked] so this is not '
    'mistaken for an interrupted turn.'
)


def parse_end_turn_reason(content: str) -> str | None:
    if not content or END_TURN_MARKER not in content:
        return None
    return _rust_bridge.call(
        'stream_handler.parse_end_turn_reason', {'content': content}, sanitize=True
    )


def is_silent_turn(content: str) -> bool:
    if not content or SILENT_TURN_MARKER not in content:
        return False
    return bool(
        _rust_bridge.call('stream_handler.is_silent_turn', {'content': content}, sanitize=True)
    )


def _ordered_rounds(task: dict[str, Any]) -> list:
    if not isinstance(task, dict):
        return []
    raw_rounds = task.get('toolRounds') or []
    if not isinstance(raw_rounds, (list, tuple)):
        return []
    return [r for r in raw_rounds if isinstance(r, dict)]


def strip_silent_turn_marker(content: str) -> str:
    if not content or SILENT_TURN_MARKER not in content:
        return content
    return str(
        _rust_bridge.call(
            'stream_handler.strip_silent_turn_marker', {'content': content}, sanitize=True
        )
    )


def strip_end_turn_marker(content: str) -> str:
    if not content or END_TURN_MARKER not in content:
        return content
    return str(
        _rust_bridge.call(
            'stream_handler.strip_end_turn_marker', {'content': content}, sanitize=True
        )
    )


def build_stall_nudge_record(task: dict[str, Any], round_num: int) -> dict:
    return dict(
        _rust_bridge.call(
            'stream_handler.build_stall_nudge_record',
            {'task': task, 'round_num': round_num},
            sanitize=True,
        )
    )


def known_external_blocker(task: dict[str, Any]) -> dict | None:
    from lib.tool_results.tool_rejection import tool_rejection_descriptor

    ordered = _ordered_rounds(task)
    keys = execution_batch_keys(ordered)
    for entry, key in reversed(list(zip(ordered, keys))):
        if key != keys[-1]:
            break
        rejection = tool_rejection_descriptor(entry)
        if rejection and rejection.get('kind') == 'git_guard':
            return rejection
    return None


def _uncovered_failure(task: dict[str, Any]) -> dict | None:
    return _rust_bridge.call(
        'stream_handler.uncovered_failure', {'task': task}, sanitize=True
    )


def _round_failed(entry: dict[str, Any]) -> bool:
    return bool(
        _rust_bridge.call('stream_handler.round_failed', {'entry': entry}, sanitize=True)
    )


def _is_non_retryable(entry: dict[str, Any]) -> bool:
    return bool(
        _rust_bridge.call('stream_handler.is_non_retryable', {'entry': entry}, sanitize=True)
    )


def _awaiting_human(
    task: dict[str, Any],
    assistant_msg: dict[str, Any],
    content: str,
) -> bool:
    return bool(
        _rust_bridge.call(
            'stream_handler.awaiting_human',
            {'task': task, 'assistant_msg': assistant_msg, 'content': content or ''},
            sanitize=True,
        )
    )


def should_nudge_intent_stall(
    task: dict[str, Any],
    assistant_msg: dict[str, Any],
    content: str,
) -> tuple[bool, str]:
    try:
        has_blocker = known_external_blocker(task) is not None
        res = _rust_bridge.call(
            'stream_handler.should_nudge_intent_stall',
            {
                'task': task,
                'assistant_msg': assistant_msg,
                'content': content or '',
                'has_external_blocker': has_blocker,
            },
            sanitize=True,
        )
        return bool(res.get('nudge')), str(res.get('reason') or '')
    except Exception as e:
        logger.warning('[IntentStall] classification failed (not nudging): %s', e)
        return False, 'classify_error'
