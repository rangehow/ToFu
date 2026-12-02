"""lib/tasks_pkg/plan_mode.py — Plan Mode: read-only collaborative planning.

Single-path Rust implementation backed by `tofu-tasks-core::policy_and_modes`.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.log import get_logger
from lib.plan_contract import extract_proposed_plan
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

__all__ = [
    'PLAN_MODE_EXTRA_BAN',
    'plan_mode_enabled',
    'plan_mode_banned_names',
    'plan_mode_call_allowed',
    'plan_mode_filter_tool_schemas',
    'plan_mode_rejection',
    'extract_proposed_plan',
    'interaction_mode_generated_turn_identity',
    'normalize_interaction_mode_conversation_settings',
    'normalize_interaction_mode_runtime_config',
    'normalize_plan_mode_conversation_settings',
    'normalize_plan_mode_runtime_config',
    'plan_mode_prompt_block',
]

PLAN_MODE_EXTRA_BAN = frozenset({
    'todo_write',
    'spawn_agents',
    'store_artifact',
    'schedule_create', 'schedule_manage',
    'timer_create', 'timer_manage',
    'generate_image',
    'produce_video', 'produce_report', 'produce_research',
    'produce_slides', 'edit_slides',
    'integration_checkpoint', 'integration_submit',
    'desktop_gui_action',
})

_MODE_RUNTIME_KEYS = (
    'planMode', 'endpointMode', 'endpointEnabled', 'humanGuidanceEnabled',
    'autopilot', 'imageGenMode', 'activeFlow', 'autopilotEnabled',
    'delegateMode', 'flowDefinition', 'flowBuiltin', 'flowId',
)
_MODE_SETTINGS_KEYS = (
    'planMode', 'endpointEnabled', 'humanGuidanceEnabled',
    'autopilotEnabled', 'imageGenMode', 'activeFlow', 'delegateMode',
)


def plan_mode_enabled(cfg: dict | None) -> bool:
    """Whether this request declared Plan Mode (``planMode: true``)."""
    if not isinstance(cfg, Mapping) or 'planMode' not in cfg:
        return False
    return bool(_bridge.call(
        'policy_and_modes.plan_mode_enabled',
        {'cfg': {'planMode': cfg.get('planMode')}},
        sanitize=True,
    ))


def _runtime_flow_selected(config: Mapping) -> bool:
    active_flow = config.get('activeFlow')
    return (
        isinstance(active_flow, str) and bool(active_flow.strip())
    ) or any(bool(config.get(key)) for key in (
        'flowDefinition', 'flowBuiltin', 'flowId'))


def normalize_interaction_mode_runtime_config(cfg: Mapping | None) -> dict:
    """Return one executable config with exactly one loop owner."""
    result = dict(cfg or {})
    subset = {k: result[k] for k in _MODE_RUNTIME_KEYS if k in result}
    norm = _bridge.call(
        'policy_and_modes.normalize_interaction_mode_runtime_config',
        {'cfg': subset},
        sanitize=True,
    )
    for k in ('endpointMode', 'endpointEnabled', 'flowDefinition', 'flowBuiltin', 'flowId'):
        if k not in norm:
            result.pop(k, None)
    for k, v in norm.items():
        if k in ('flowDefinition', 'flowBuiltin', 'flowId') and k in (cfg or {}):
            result[k] = (cfg or {})[k]
        else:
            result[k] = v
    return result


def interaction_mode_generated_turn_identity(cfg: Mapping | None) -> tuple[str, str]:
    """Derive durable generated-Turn identity from normalized mode state."""
    subset = {k: cfg[k] for k in _MODE_RUNTIME_KEYS if isinstance(cfg, Mapping) and k in cfg}
    res = _bridge.call(
        'policy_and_modes.interaction_mode_generated_turn_identity',
        {'cfg': subset},
        sanitize=True,
    )
    return str(res[0]), str(res[1])


def normalize_interaction_mode_conversation_settings(settings: Mapping | None) -> dict:
    """Return persisted settings with the same single-owner precedence."""
    result = dict(settings or {})
    subset = {k: result[k] for k in _MODE_SETTINGS_KEYS if k in result}
    norm = _bridge.call(
        'policy_and_modes.normalize_interaction_mode_conversation_settings',
        {'settings': subset},
        sanitize=True,
    )
    if 'endpointEnabled' not in norm:
        result.pop('endpointEnabled', None)
    result.update(norm)
    return result


def normalize_plan_mode_runtime_config(cfg: Mapping | None) -> dict:
    """Compatibility name; normalize the complete interaction-mode state."""
    return normalize_interaction_mode_runtime_config(cfg)


def normalize_plan_mode_conversation_settings(settings: Mapping | None) -> dict:
    """Compatibility name; normalize the complete interaction-mode state."""
    return normalize_interaction_mode_conversation_settings(settings)


def plan_mode_banned_names(write_tools) -> frozenset:
    """Plan Mode ban set = the task's write partition UNION the extra bans."""
    return frozenset(_bridge.call(
        'policy_and_modes.plan_mode_banned_names',
        {'write_tools': [str(x) for x in (write_tools or ())]},
    ))


def _declared_tool_names() -> set[str]:
    names: set[str] = set()
    try:
        from lib.tools.registry import all_specs
        for spec in all_specs():
            names.update(str(name) for name in spec.provides if name)
    except Exception as exc:
        logger.debug('[PlanMode] declared tool lookup failed: %s', exc)
    return names


def _mcp_read_only_names(owner_user_id=0) -> set[str]:
    try:
        from lib.mcp import get_bridge
        bridge = get_bridge(owner_user_id)
        if bridge.connected:
            return {
                str(name) for name, read_only in bridge.get_tool_safety().items()
                if read_only is True
            }
    except Exception as exc:
        logger.debug('[PlanMode] MCP read-only lookup failed: %s', exc)
    return set()


def plan_mode_call_allowed(fn_name: str, fn_args: Any, write_tools=(), *, owner_user_id=0) -> bool:
    """Whether this exact call is proven non-mutating in Plan Mode."""
    known = sorted(_declared_tool_names() | _mcp_read_only_names(owner_user_id))
    return bool(_bridge.call(
        'policy_and_modes.plan_mode_call_allowed',
        {
            'fn_name': str(fn_name or ''),
            'fn_args': dict(fn_args) if isinstance(fn_args, Mapping) else {},
            'write_tools': [str(x) for x in (write_tools or ())],
            'known_tools': known,
        },
        sanitize=True,
    ))


def plan_mode_filter_tool_schemas(
    tools: list[dict] | None, write_tools=(), *, owner_user_id=0,
) -> tuple[list[dict], list[str]]:
    """Filter/restrict a provider tool list using the dispatch authority."""
    known = sorted(_declared_tool_names() | _mcp_read_only_names(owner_user_id))
    res = _bridge.call(
        'policy_and_modes.plan_mode_filter_tool_schemas',
        {
            'tools': list(tools or []),
            'write_tools': [str(x) for x in (write_tools or ())],
            'known_tools': known,
        },
        sanitize=True,
    )
    return res['kept'], res['dropped']


def plan_mode_rejection(fn_name: str) -> str:
    """Model-visible error returned when a banned tool is called in Plan Mode."""
    return str(_bridge.call('policy_and_modes.plan_mode_rejection', {'fn_name': str(fn_name)}))


def plan_mode_prompt_block() -> str:
    """The Plan Mode behavioural contract, injected as a context block."""
    return str(_bridge.call('policy_and_modes.plan_mode_prompt_block', {}))
