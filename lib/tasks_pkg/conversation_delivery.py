"""Deferred-completion delivery for tasks with and without a saved conversation.

Single-path Rust implementation backed by `tofu-tasks-core::delivery_and_events`.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.tasks_pkg import _core_rust_bridge as _bridge

NO_SAVED_CONVERSATION = '_noSavedConversation'


def mark_no_saved_conversation(task: dict[str, Any]) -> None:
    """Stamp a newly created headless-request task; only task creation calls this."""
    task[NO_SAVED_CONVERSATION] = True


def has_no_saved_conversation(task: Mapping[str, Any]) -> bool:
    """Whether the task's creator declared that its ``convId`` is only a job label."""
    return task.get(NO_SAVED_CONVERSATION) is True


def storage_free_runtime(task: Mapping[str, Any]) -> bool:
    """Whether the task runs in the storage-free composition (no application store)."""
    return (task.get('config') or {}).get('_storageFreeRuntime') is True


def _delivery_state(task: Mapping[str, Any], *, include_poll: bool = False) -> dict[str, Any]:
    from lib.tasks_pkg.invocation import is_child_invocation
    has_poll = False
    if include_poll:
        from lib.tools.background_guidance import result_controls
        has_poll = 'poll' in result_controls(task.get('_executable_tool_catalog'))
    return _bridge.call(
        'delivery_and_events.conversation_delivery_state',
        {
            'conv_id': str(task.get('convId') or ''),
            'has_user_id': bool(task.get('_userId')),
            'no_saved_conv': has_no_saved_conversation(task),
            'storage_free': storage_free_runtime(task),
            'is_child': bool(is_child_invocation(task)),
            'has_poll': has_poll,
        },
    )


def conversation_delivery_available(task: Mapping[str, Any]) -> bool:
    """Whether a deferred completion can publish into this task's own conversation."""
    return bool(_delivery_state(task)['available'])


def completion_conversation_id(task: Mapping[str, Any]) -> str:
    """The conversation that receives this task's deferred completions, or ''."""
    return str(_delivery_state(task)['conversation_id'])


def completion_delivery(task: Mapping[str, Any]) -> str:
    """How a background command's completion reaches the task that launched it."""
    return str(_delivery_state(task, include_poll=True)['delivery'])


def completion_reaches(task: Mapping[str, Any], command: Mapping[str, Any]) -> bool:
    """Whether a polled command's completion is published into this task's conversation."""
    return polled_command_delivery(task, command) == 'conversation'


def polled_command_delivery(task: Mapping[str, Any], command: Mapping[str, Any]) -> str:
    """The delivery a polled command's completion has toward the polling task."""
    state = _delivery_state(task, include_poll=True)
    return str(_bridge.call(
        'delivery_and_events.polled_command_delivery',
        {
            'task_id': str(task.get('id') or ''),
            'completion_conv_id': state['conversation_id'],
            'task_delivery': state['delivery'],
            'command': {
                'conv_id': command.get('conv_id'),
                'delivery_status': command.get('delivery_status'),
                'launch_task_id': command.get('launch_task_id'),
            },
        },
        sanitize=True,
    ))


def deferred_completion_refusal(task: Mapping[str, Any], fn_name: str,
                                fn_args: Mapping[str, Any]) -> str | None:
    """Return the model-visible refusal for a deferred lane, or None to proceed."""
    from lib.tasks_pkg.invocation import is_child_invocation
    from lib.tools.poll import AUTO_BACKGROUND_AFTER_S
    no_saved = has_no_saved_conversation(task)
    has_conv = False if no_saved else bool(completion_conversation_id(task))
    parts = _bridge.call(
        'delivery_and_events.deferred_completion_refusal_parts',
        {
            'no_saved_conv': no_saved,
            'has_conv_delivery': has_conv,
            'is_child': bool(is_child_invocation(task)),
            'task_conv_id': str(task.get('convId') or ''),
            'fn_name': str(fn_name or ''),
            'fn_args': dict(fn_args or {}),
            'auto_bg_after_s': AUTO_BACKGROUND_AFTER_S,
        },
        sanitize=True,
    )
    if parts is None:
        return None
    from lib.tools.result_envelope import typed_tool_error
    return typed_tool_error(
        parts['code'],
        retryable=False,
        message=parts['message'],
        next_action=parts['next_action'],
    ).to_model_text()


__all__ = [
    'NO_SAVED_CONVERSATION',
    'completion_conversation_id',
    'completion_delivery',
    'completion_reaches',
    'conversation_delivery_available',
    'deferred_completion_refusal',
    'has_no_saved_conversation',
    'mark_no_saved_conversation',
    'polled_command_delivery',
    'storage_free_runtime',
]
