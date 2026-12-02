"""Honor, for one Turn, a tool error whose contract requires the user.

Envelope shaping runs single-path in Rust (`tofu-tasks-core::policy_and_modes`).
"""

from __future__ import annotations

from typing import Any

from lib.error_envelope import make_envelope
from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tasks_pkg.failure_attribution import attach_failure_attribution
from lib.tool_results.tool_rejection import stamp_tool_rejection
from lib.tools.result_envelope import ToolResultEnvelopeV2
from lib.tools.user_action import (
    AWAITING_USER_ACTION_CODE,
    UserActionRequirement,
    awaiting_user_action_result,
    called_tool,
    requirement_scope,
    user_action_requirement,
)
from lib.turn_verdict import AWAITING_USER_ACTION

logger = get_logger(__name__)

_REQUIREMENTS_KEY = '_userActionRequirements'
_BLOCKED_KEY = '_userActionBlockedCall'


def record_tool_result(task: dict[str, Any], name: str, arguments: Any, content: Any) -> None:
    """Remember the requirement a settled result declares; the first one per scope stays."""
    requirement = user_action_requirement(name, arguments, content)
    if requirement is None:
        return
    requirements = task.setdefault(_REQUIREMENTS_KEY, {})
    if requirements.setdefault(requirement.scope, requirement) is requirement:
        logger.warning(
            '[Task %s] conv=%s %s returned %s, which requires the user (%s); later calls '
            'to %s wait for user input', task.get('id', ''), task.get('convId', ''),
            requirement.tool, requirement.error_code, requirement.required_action,
            requirement.scope)


def blocking_requirement(
        task: dict[str, Any], name: str, arguments: Any) -> UserActionRequirement | None:
    """The requirement this call would meet, when one holds for this Turn."""
    requirements = task.get(_REQUIREMENTS_KEY)
    if not requirements:
        return None
    return requirements.get(requirement_scope(name, arguments))


def block_call(task: dict[str, Any], name: str, arguments: Any, call_id: str,
               round_entry: dict[str, Any] | None,
               requirement: UserActionRequirement) -> ToolResultEnvelopeV2:
    """Keep one call from its tool: mark its row and return its typed result."""
    result = awaiting_user_action_result(requirement)
    task.setdefault(_BLOCKED_KEY, {
        'tool': called_tool(name, arguments), 'toolCallId': call_id,
        'requirement': requirement})
    stamp_tool_rejection(
        round_entry,
        {'kind': AWAITING_USER_ACTION_CODE, 'tool': name, 'userAction': requirement.to_dict()},
        reason=result.error.message, retryable=False)
    logger.warning('[Task %s] conv=%s %s (%s) not sent: %s waits for the user (%s)',
                   task.get('id', ''), task.get('convId', ''), name, call_id,
                   requirement.scope, requirement.required_action)
    return result


def awaiting_user_action_envelope(
        requirement: UserActionRequirement, *, model: str = '') -> dict[str, Any]:
    """The Turn's one typed error: what the user must do before its calls can succeed."""
    parts = _bridge.call(
        'policy_and_modes.build_awaiting_user_action_parts',
        {
            'tool': str(requirement.tool or ''),
            'scope': str(requirement.scope or ''),
            'error_code': str(requirement.error_code or ''),
            'required_action': str(requirement.required_action or ''),
            'req_message': str(requirement.message or ''),
            'abort_reason': str(AWAITING_USER_ACTION),
        },
    )
    return make_envelope(
        'tool_call_rejected',
        message=parts['message'],
        detail=parts['detail'],
        hint=parts['hint'],
        model=model,
        context='awaiting-user-action',
        source='orchestrator',
        raw=parts['raw'],
        retryable=False,
        extensions={'userAction': requirement.to_dict()},
    )


def stop_awaiting_user_action(task: dict[str, Any], state: Any, *, round_num: int, tid: str) -> bool:
    """End the Turn after a round that kept a call from its tool; True when it stopped."""
    blocked = task.get(_BLOCKED_KEY)
    if not blocked or task.get('aborted'):
        return False
    requirement = blocked['requirement']
    task['error'] = attach_failure_attribution(
        awaiting_user_action_envelope(requirement, model=getattr(state, 'model', '') or ''),
        task, phase=AWAITING_USER_ACTION, tool_name=blocked['tool'],
        tool_call_id=blocked['toolCallId'])
    task['aborted'] = True
    task['_abort_reason'] = AWAITING_USER_ACTION
    state.exit_reason = AWAITING_USER_ACTION
    from lib.agent_core.events import EventType, build_event
    from lib.tasks_pkg.manager import append_event
    append_event(task, build_event(
        EventType.ROUND_END, roundNum=round_num, reason=AWAITING_USER_ACTION))
    logger.warning('[%s] conv=%s USER-ACTION GUARD stop after round %d: %s returned %s; '
                   '%s waits for the user (%s)', tid, task.get('convId', ''), round_num + 1,
                   requirement.tool, requirement.error_code, requirement.scope,
                   requirement.required_action)
    return True


def clear_user_action_requirements(task: dict[str, Any]) -> bool:
    """A person's new input lifts every requirement; True when one was held."""
    return bool(task.pop(_REQUIREMENTS_KEY, None))


__all__ = [
    'awaiting_user_action_envelope',
    'block_call',
    'blocking_requirement',
    'clear_user_action_requirements',
    'record_tool_result',
    'stop_awaiting_user_action',
]
