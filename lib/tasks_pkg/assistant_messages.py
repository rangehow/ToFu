"""Canonical assembly for prose-only assistant messages between LLM rounds.

Tool-call assistant rows have their own builder in
``conv_message_builder._toolcalls``.  This leaf owns the complementary shape:
an assistant response with prose/reasoning and no tool calls.  Both terminal
finalization and system-driven continuations use it so a continuation cannot
drop the assistant response that triggered the nudge from the next request's
context.
"""

from __future__ import annotations

from typing import Any

from lib.tasks_pkg import _core_rust_bridge as _bridge


def build_assistant_prose_message(
    assistant_message: dict[str, Any] | None,
    *,
    task: dict[str, Any] | None = None,
) -> dict[str, Any] | None:
    """Return the replay-safe prose assistant row, or ``None`` if empty."""
    message = _bridge.call('execution_and_rounds.build_assistant_prose_message', {
        'assistant_message': assistant_message if isinstance(assistant_message, dict) else None,
    })
    if message is None:
        return None
    if task is not None:
        if '_responses_items' in message:
            task['_responsesItems'] = message['_responses_items']
        if '_anthropic_content_blocks' in message:
            task['_anthropicContentBlocks'] = message['_anthropic_content_blocks']
    return message


def append_assistant_prose_message(
    messages: list[dict[str, Any]],
    assistant_message: dict[str, Any] | None,
    *,
    task: dict[str, Any] | None = None,
) -> dict[str, Any] | None:
    """Build and append one prose assistant row, returning the row appended."""
    message = build_assistant_prose_message(assistant_message, task=task)
    if message is not None:
        messages.append(message)
    return message


__all__ = [
    'append_assistant_prose_message',
    'build_assistant_prose_message',
]
