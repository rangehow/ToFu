"""Model-agnostic, request-local tool-orchestration policy.

Single-path Rust implementation backed by `tofu-tasks-core::policy_and_modes`.
"""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

TOOL_ORCHESTRATION_POLICY_VERSION = 'tool-orchestration/v1'
TOOL_ORCHESTRATION_POLICY_V2 = 'tool-orchestration/v2'

ACTIVE_MULTI_AGENT_MODES = frozenset({'read_only', 'full'})


def multi_agent_task_shape(text: str) -> bool:
    """Whether a request explicitly contains independent complex workstreams."""
    return bool(_bridge.call(
        'policy_and_modes.multi_agent_task_shape',
        {'text': str(text or '')},
    ))


def latest_user_text(messages: Any) -> str:
    if not isinstance(messages, list):
        return ''
    return str(_bridge.call(
        'policy_and_modes.latest_user_text',
        {'messages': messages},
        sanitize=True,
    ))


def genuine_user_message_count(messages: Any) -> int:
    """Count human-authored user-lane messages in one bounded task history."""
    if not isinstance(messages, list):
        return 0
    return int(_bridge.call(
        'policy_and_modes.genuine_user_message_count',
        {'messages': messages},
        sanitize=True,
    ))


def _registry_eligible_names() -> set[str]:
    try:
        from lib.tools.programmatic import eligible_programmatic_tool_names
        return set(eligible_programmatic_tool_names())
    except Exception as exc:
        logger.debug('[ToolOrchestration] programmatic registry unavailable: %s', exc)
        return set()


def _eligible_programmatic_names(tools: Any) -> set[str]:
    registry_eligible = _registry_eligible_names()
    if not registry_eligible:
        return set()
    return set(_bridge.call(
        'policy_and_modes.eligible_programmatic_names',
        {
            'tools': list(tools or ()),
            'registry_eligible': sorted(registry_eligible),
        },
        sanitize=True,
    ))


def observed_single_tool_serial_chain(
        messages: Any, eligible: set[str], *, minimum: int,
        maximum: int) -> list[str]:
    """Return a bounded trailing run of one eligible call per model round."""
    if not eligible:
        return []
    return list(_bridge.call(
        'policy_and_modes.observed_single_tool_serial_chain',
        {
            'messages': list(messages or ()),
            'eligible': sorted(str(x) for x in eligible),
            'minimum': int(minimum),
            'maximum': int(maximum),
        },
        sanitize=True,
    ))


def observed_programmatic_serial_chain(
        messages: Any, eligible: set[str]) -> list[str]:
    """Return three to six trailing reviewed read calls, one per round."""
    return observed_single_tool_serial_chain(
        messages, eligible, minimum=3, maximum=6)


def resolve_tool_orchestration(
        *, requested_programmatic: str, requested_multi_agent: str,
        messages: Any, tools: Any, round_num: int,
        model: str = '', policy_version: str = 'v1',
        requested_programmatic_exposure: str = 'additive',
) -> dict[str, Any]:
    """Resolve independent, composable lanes for one model round."""
    from lib.tools.programmatic import (
        ACTIVE_PROGRAMMATIC_MODES,
        local_programmatic_tool_names,
        programmatic_tier,
    )
    eligible = _eligible_programmatic_names(tools)
    local_tools_present = bool(local_programmatic_tool_names(tools))
    tier = (
        programmatic_tier(model, requested=requested_programmatic)
        if requested_programmatic in ACTIVE_PROGRAMMATIC_MODES else ''
    )
    return _bridge.call(
        'policy_and_modes.resolve_tool_orchestration',
        {
            'requested_programmatic': str(requested_programmatic or ''),
            'requested_multi_agent': str(requested_multi_agent or ''),
            'messages': list(messages or ()) if isinstance(messages, (list, tuple)) else [],
            'tools': list(tools or ()),
            'round_num': int(round_num),
            'policy_version': str(policy_version or 'v1'),
            'requested_programmatic_exposure': str(requested_programmatic_exposure or 'additive'),
            'registry_eligible': [],
            'eligible_names': sorted(str(x) for x in eligible),
            'local_tools_present': local_tools_present,
            'active_programmatic_modes': sorted(ACTIVE_PROGRAMMATIC_MODES),
            'resolved_programmatic_tier': str(tier or ''),
        },
        sanitize=True,
    )


__all__ = [
    'ACTIVE_MULTI_AGENT_MODES',
    'TOOL_ORCHESTRATION_POLICY_VERSION',
    'TOOL_ORCHESTRATION_POLICY_V2',
    'genuine_user_message_count',
    'latest_user_text',
    'multi_agent_task_shape',
    'observed_programmatic_serial_chain',
    'resolve_tool_orchestration',
]
