"""Create an explicit turn-native continuation for idle Goal Mode (pure-Rust config shaping)."""

from __future__ import annotations

from collections.abc import Mapping
import time
from typing import Any
import uuid

from lib.billing import _rust_bridge
from lib.goal_runs.objective import objective_from_task

GOAL_CONTINUATION_TEXT = (
    'Continue toward the current objective. First verify the real current '
    'state, then make the next concrete long-term, root-cause improvement. '
    'Do not shrink or redefine the objective to fit what is easy now — '
    'completion requires the full original scope, verified against the '
    'current state. If a previous attempt produced no durable progress, '
    'change strategy instead of restating status: prior output, unexecuted '
    'plans, and lock or state files are not evidence of advancement.'
)


def goal_continuation_config(config: Mapping[str, Any] | None) -> dict:
    from lib.tasks_pkg.plan_mode import normalize_interaction_mode_runtime_config

    runtime_config = normalize_interaction_mode_runtime_config(config)
    return _rust_bridge.call(
        'goal_continuation_strip_config',
        {'config': runtime_config},
        sanitize=True,
        strict=False,
    )


def continue_goal_mode(
    conversation_id: str,
    config: Mapping[str, Any] | None,
    *,
    user_id: int,
    command_service=None,
    queue_if_busy: bool = False,
) -> dict:
    conversation_id = str(conversation_id or '').strip()
    if not conversation_id:
        return {'taskId': None, 'error': 'conv_id_required'}

    from lib.tasks_pkg.manager.runtime import chat_task_runtime

    busy = any(
        task.get('convId') == conversation_id and task.get('status') in ('pending', 'running')
        for task in chat_task_runtime.snapshot_owned(user_id=int(user_id))
    )
    if busy and not queue_if_busy:
        return {'taskId': None, 'error': 'task_already_running'}

    from lib.conversations.repository import get_conversation
    runtime_config = goal_continuation_config(config)

    snapshot = get_conversation(conversation_id, user_id=int(user_id))
    if snapshot is None:
        return {'taskId': None, 'error': 'conversation_not_found'}
    prior_messages = snapshot.messages
    if not prior_messages:
        return {'taskId': None, 'error': 'conversation_empty'}
    objective = objective_from_task({'messages': prior_messages})
    if not objective:
        return {'taskId': None, 'error': 'goal_objective_unavailable'}

    if command_service is None:
        from lib.conversation_sync.runtime import conversation_turn_commands
        command_service = conversation_turn_commands

    command_id = 'goal-continuation-' + uuid.uuid4().hex
    command_body = {
        'commandId': command_id,
        'config': runtime_config,
        'inputTurn': {
            'role': 'user',
            'content': GOAL_CONTINUATION_TEXT,
            'timestamp': int(time.time() * 1000),
            '_msgId': command_id,
            '_isVirtualUser': True,
            '_goalContinuation': True,
        },
        'inputActor': 'virtual_user',
        'inputKind': 'continuation',
        'actor': 'assistant',
        'kind': 'reply',
    }
    if busy and queue_if_busy:
        command_body['injectMode'] = 'queue'
    try:
        outcome = command_service.create_turn(
            conversation_id, int(user_id), command_body,
            request_started_at=time.time(), trusted_goal_objective=objective,
        )
    except Exception as error:
        from lib.conversation_sync.command_service import AttemptStartFailure
        from lib.turn_lifecycle import LifecycleConflict
        if isinstance(error, LifecycleConflict):
            return {'taskId': None, 'error': error.code}
        if isinstance(error, AttemptStartFailure):
            return {'taskId': None, 'error': 'executor_start_failed'}
        raise
    value = outcome.value
    if isinstance(value, dict) and value.get('queued'):
        return {
            'taskId': None,
            'queued': True,
            'queueId': value.get('queueId'),
            'position': value.get('position'),
            'goalObjective': objective,
        }
    attempt = value.get('attempt') if isinstance(value, dict) else None
    task_id = str((attempt or {}).get('taskId') or '')
    if not task_id:
        return {'taskId': None, 'error': 'executor_start_failed'}
    return {
        'taskId': task_id,
        'goalObjective': objective,
        'submittedTurn': value.get('submittedTurn'),
        'turn': value.get('turn'),
    }


__all__ = ['GOAL_CONTINUATION_TEXT', 'continue_goal_mode', 'goal_continuation_config']
