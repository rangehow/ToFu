"""lib/tasks_pkg/delegate_mode.py — Delegate Mode: the root agent only orchestrates.

Single-path Rust implementation backed by `tofu-tasks-core::policy_and_modes`.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

__all__ = [
    'DELEGATE_ROOT_TOOLS',
    'DELEGATION_VIEW_KEY',
    'delegate_call_rejection',
    'delegate_mode_active',
    'delegate_mode_enabled',
    'delegate_mode_prompt_block',
    'delegable_tool_names',
    'delegation_config_view',
    'delegation_policy_view',
    'delegation_tool_catalog',
    'narrow_root_to_delegate_surface',
]

DELEGATE_ROOT_TOOLS = frozenset({
    'spawn_agents', 'get_agent_result', 'send_agent_message', 'get_agent_messages',
    'manage_agents', 'list_agents', 'poll', 'kill',
    'store_artifact', 'read_artifact', 'list_artifacts',
    'search_skills', 'load_skill', 'read_skill_resource',
    'search_memories', 'create_memory', 'update_memory', 'delete_memory',
    'merge_memories',
    'read_tool_artifact', 'search_tool_artifact',
    'ask_human', 'todo_write',
    'search_tools', 'execute', 'execute_tools',
})

DELEGATION_VIEW_KEY = '_delegationToolPolicy'

_TASK_POLICY_FIELDS = (
    '_executable_tool_catalog', '_tool_schema', '_toolExecutionScope', '_toolDiscoveryPolicyByName', '_requiredDirectToolNames',
    '_toolSearchCatalogSize', '_toolSearchableCount', '_toolSearchMode',
    '_toolScriptSafeByName', '_executableToolNamespaceByName',
    '_executableToolSearchTextByName', '_toolContractDocumentsByName',
    '_toolExposureTelemetry', '_frontendSelectedToolNames', '_toolNamespaceByName',
    '_toolInitialVisibleNames',
)
_CONFIG_POLICY_FIELDS = (
    '_executableToolCatalog', '_requiredDirectToolNames', '_toolSearchCatalogSize',
    '_toolSearchableCount', '_frontendSelectedToolNames', '_toolInitialVisibleNames',
)


def _is_policy_config_field(key: str, value: Any) -> bool:
    return key in _CONFIG_POLICY_FIELDS or (
        key.endswith('ByName') and isinstance(value, dict))


def delegate_mode_enabled(cfg: Mapping | None) -> bool:
    """Whether this request declared Delegate Mode (``delegateMode: true``)."""
    return isinstance(cfg, Mapping) and cfg.get('delegateMode') is True


def delegate_mode_active(task: Mapping | None) -> bool:
    """Whether assembly actually narrowed this task to the delegate surface."""
    view = (task or {}).get(DELEGATION_VIEW_KEY)
    return isinstance(view, dict) and bool(view)


def _tool_name(tool: Any) -> str:
    from lib.tools.contracts import tool_schema_name
    return tool_schema_name(tool)


def _copy_value(value: Any) -> Any:
    if isinstance(value, list):
        return list(value)
    if isinstance(value, dict):
        return dict(value)
    return value


def narrow_root_to_delegate_surface(
        cfg: dict, task: dict, tool_list: list | None,
        apply_policy: Callable[[dict, dict, list | None, bool], tuple],
) -> tuple | None:
    """Capture the ordinary policy, then re-apply it to the orchestration surface."""
    catalog = task.get('_executable_tool_catalog')
    if not isinstance(catalog, list):
        return None
    by_name_maps = {
        k: dict(v) for k, v in cfg.items()
        if k.endswith('ByName') and isinstance(v, Mapping)
    }
    fallback_keys = (
        '_toolContractDocumentsByName', '_executableToolNamespaceByName',
        '_toolScriptSafeByName', '_executableToolSearchTextByName',
        '_toolNamespaceByName',
    )
    fallback_maps = {
        k: dict(task.get(k) or {}) for k in fallback_keys
        if isinstance(task.get(k), Mapping)
    }
    plan = _bridge.call(
        'policy_and_modes.narrow_delegate_surface_plan',
        {
            'catalog': list(catalog),
            'tool_list': list(tool_list or []),
            'by_name_maps': by_name_maps,
            'task_fallback_maps': fallback_maps,
            'frontend_selected': list(cfg.get('_frontendSelectedToolNames') or ()),
        },
        sanitize=True,
    )
    if not plan.get('applicable'):
        logger.warning(
            '[Task %s] Delegate mode requested but spawn_agents is not in the '
            'executable catalog; keeping the ordinary tool surface',
            str(task.get('id') or ''))
        return None
    task[DELEGATION_VIEW_KEY] = {
        'task': {key: _copy_value(task[key]) for key in _TASK_POLICY_FIELDS if key in task},
        'config': {key: _copy_value(value) for key, value in cfg.items()
                   if _is_policy_config_field(key, value)},
    }
    for k, v in (plan.get('narrowed_maps') or {}).items():
        cfg[k] = v
    admitted = plan['admitted']
    cfg['_executableToolCatalog'] = admitted
    cfg['_requiredDirectToolNames'] = plan['required_direct']
    cfg['_toolDiscoveryPolicyByName'] = plan['discovery_policy']
    cfg['_toolSearchCatalogSize'] = len(admitted)
    cfg['_toolSearchableCount'] = 0
    cfg['_frontendSelectedToolNames'] = plan['frontend_selected']
    cfg.pop('_toolInitialVisibleNames', None)
    return apply_policy(cfg, task, plan['visible'], bool(admitted))


def delegation_policy_view(task: dict) -> dict:
    """Return the tool policy that workers delegated by ``task`` inherit."""
    captured = task.get(DELEGATION_VIEW_KEY) if isinstance(task, dict) else None
    if not isinstance(captured, dict) or not captured:
        return task
    view = dict(task)
    view.pop(DELEGATION_VIEW_KEY, None)
    view.update(captured.get('task') or {})
    view['config'] = {**(task.get('config') or {}), **(captured.get('config') or {})}
    return view


def delegation_config_view(task: dict, config: dict) -> dict:
    """Overlay the captured pre-narrowing policy on a caller-held ``config``."""
    captured = task.get(DELEGATION_VIEW_KEY) if isinstance(task, dict) else None
    if not isinstance(captured, dict) or not captured:
        return config
    return {**(config or {}), **(captured.get('config') or {})}


def delegation_tool_catalog(task: dict, fallback: list | None = None) -> list:
    """The executable catalog delegated workers inherit from ``task``."""
    view = delegation_policy_view(task)
    if '_executable_tool_catalog' in view:
        return list(view.get('_executable_tool_catalog') or [])
    return list(fallback or [])


def delegable_tool_names(task: Mapping | None) -> frozenset[str]:
    """Names workers delegated by a Delegate Mode root may receive."""
    if not delegate_mode_active(task):
        return frozenset()
    return frozenset(_tool_name(tool) for tool in delegation_tool_catalog(dict(task)))


def delegate_call_rejection(task: Mapping, name: str, arguments: Any) -> str | None:
    """Return a model-visible denial before approval, hooks, or execution."""
    active = delegate_mode_active(task)
    if not active:
        return None
    args = dict(arguments) if isinstance(arguments, Mapping) else {}
    if name == 'execute':
        from lib.tools.gateway import normalize_unified_execute_payload
        try:
            args = normalize_unified_execute_payload(args)
        except ValueError:
            args = {}
    return _bridge.call(
        'policy_and_modes.delegate_call_rejection',
        {'active': True, 'name': str(name), 'normalized_args': args},
        sanitize=True,
    )


def delegate_mode_prompt_block() -> str:
    """The Delegate Mode behavioural contract, injected as a context block."""
    return str(_bridge.call('policy_and_modes.delegate_mode_prompt_block', {}))
