# HOT_PATH
"""Tool-execution phase labels + known-tool-name resolution (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.agent_core.events import Phase, build_phase
from lib.log import get_logger
from lib.protocols import TaskEventSink
from lib.tasks_pkg.executor import tool_registry
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_TOOL_EXEC_LABELS: dict[str, str] = dict(_rust_call('dispatch.tool_exec_labels', {}))


def tool_label(tn: str) -> str:
    """Get a human-readable label for a tool name, with MCP fallback."""
    return str(_rust_call('dispatch.tool_label', {'tool_name': tn}))


def _project_schema_names(schemas) -> list[dict]:
    out = []
    for item in (schemas or []):
        if isinstance(item, dict):
            fn = item.get('function')
            if isinstance(fn, dict) and isinstance(fn.get('name'), str):
                out.append({'function': {'name': fn['name']}})
    return out


def _known_tool_names(task: dict[str, Any]) -> set[str]:
    """Build the set of tool names that are REAL for this task's turn."""
    has_authority_catalog = '_executable_tool_catalog' in task
    catalog = (task.get('_executable_tool_catalog') or []
               if has_authority_catalog else task.get('_tool_schema') or [])
    env = task.get('_tool_env')
    env_schemas: list[dict] = []
    if env is not None:
        try:
            env_schemas = _project_schema_names(env.schemas)
        except Exception as e:
            logger.debug('[tool_dispatch] tool_env name union skipped: %s', e)
    gateway_names = [str(g) for g in (task.get('_tool_gateway_names') or ()) if g]
    registry_fallback: list[str] = []
    if not has_authority_catalog and not catalog and not env_schemas and not gateway_names:
        try:
            fallback_set = set(tool_registry._exact.keys())
            for name_set, _ in tool_registry._sets:
                fallback_set |= set(name_set)
            registry_fallback = sorted(fallback_set)
        except Exception as e:
            logger.debug('[tool_dispatch] registry name harvest skipped: %s', e)
    return set(_rust_call('dispatch.known_tool_names', {
        'has_authority_catalog': has_authority_catalog,
        'catalog': _project_schema_names(catalog),
        'env_schemas': env_schemas,
        'gateway_names': gateway_names,
        'registry_fallback': registry_fallback,
    }))


ARTIFACT_READER = 'read_tool_artifact'


def artifact_reader_callable(task: dict[str, Any]) -> bool:
    """Whether this task's caller can call the reader a partial result names."""
    from lib.tasks_pkg.handlers.tool_gateway import model_visible_tool_names
    from lib.tools.gateway import EXECUTION_GATEWAY_NAMES
    if ARTIFACT_READER not in _known_tool_names(task):
        return False
    sent = model_visible_tool_names(task)
    return (not sent or ARTIFACT_READER in sent
            or bool(sent & EXECUTION_GATEWAY_NAMES))


def emit_tool_exec_phase(
    task: dict,
    parsed_tcs: list,
    *,
    event_sink: TaskEventSink | None = None,
) -> None:
    """Emit a ``phase`` event indicating which tools are about to execute."""
    tool_names_list = [item[1] for item in parsed_tcs]
    detail = str(_rust_call('dispatch.tool_exec_phase_detail', {
        'tool_names': tool_names_list,
    }))
    _append = event_sink.append_event if event_sink is not None else append_event
    _append(task, build_phase(
        Phase.TOOL_EXEC,
        detail=detail,
        tools=tool_names_list,
    ))
