"""Public agent-run request translation and terminal result projection (Rust-backed)."""

from __future__ import annotations

import copy
import time
from typing import Any

from lib.agent_core import _rust_bridge
from lib.ids import short_id
from lib.log import get_logger, task_log_tag
from lib.turn_verdict import terminal_finish_reason

logger = get_logger(__name__)

THINKING_DEPTHS = frozenset({'low', 'medium', 'high', 'xhigh', 'max', 'ultra'})

TOOL_TAG_MAP = {
    'search': ('searchMode', 'multi'),
    'search:multi': ('searchMode', 'multi'),
    'fetch': ('fetchEnabled', True),
    'memory': ('memoryEnabled', True),
    'mcp': ('mcpEnabled', True),
    'browser': ('browserEnabled', True),
    'desktop': ('desktopEnabled', True),
    'code_exec': ('codeExecEnabled', True),
    'image_gen': ('imageGenEnabled', True),
    'human_guidance': ('humanGuidanceEnabled', True),
    'scheduler': ('schedulerEnabled', True),
}

TOOLS_ALL = _rust_bridge.call('run_resolve_tool_selection', {'tools': '*'})
TOOLS_NONE = _rust_bridge.call('run_resolve_tool_selection', {'tools': 'none'})
AGENT_EVIDENCE_VERSION = 'tofu.agent-runtime-evidence/v1'


class ToolSelectionError(ValueError):
    """A public ``tools`` selection names an unknown tag or has an unsupported shape."""


def _encode_tools_arg(tools: Any) -> tuple[Any, str]:
    if isinstance(tools, str):
        return tools, 'str'
    if isinstance(tools, (list, tuple)):
        return [str(item) for item in tools], type(tools).__name__
    return 0, type(tools).__name__


def resolve_tool_selection(tools: Any) -> dict[str, Any]:
    """Capability keys for a public ``tools`` selection via pure-Rust."""
    encoded, py_type = _encode_tools_arg(tools)
    return _rust_bridge.call(
        'run_resolve_tool_selection',
        {'tools': encoded, 'py_type_name': py_type},
    )


def project_agent_event_evidence(event: dict) -> dict:
    """Return a detached public event with provider-routing secrets removed."""
    return _rust_bridge.call(
        'run_project_event_evidence',
        {'event': event},
        sanitize=True,
        nonjson_as_null=True,
    )


def build_agent_config(
    model_id: str,
    raw_config: dict | None,
    capabilities_legacy: dict | None = None,
) -> dict:
    """Translate the public ``agent.run`` configuration into kernel config via Rust."""
    merged_raw: dict[str, Any] = {}
    if capabilities_legacy:
        merged_raw.update(capabilities_legacy)
    if raw_config:
        merged_raw.update(raw_config)

    tools_type_name: str | None = None
    json_raw: dict[str, Any] = {}
    passthrough_nonjson: dict[str, Any] = {}
    for k, v in merged_raw.items():
        if k == 'tools':
            if isinstance(v, dict):
                json_raw['tools'] = copy.deepcopy(v)
            elif v is not None:
                enc, tname = _encode_tools_arg(v)
                json_raw['tools'] = enc
                tools_type_name = tname
            else:
                json_raw['tools'] = None
        else:
            try:
                _rust_bridge._JSON_DUMPS(v, allow_nan=False)
                json_raw[k] = v
            except (TypeError, ValueError):
                passthrough_nonjson[k] = v

    config: dict[str, Any] = _rust_bridge.call(
        'run_build_agent_config',
        {
            'model_id': str(model_id or ''),
            'raw_config': json_raw,
            'capabilities_legacy': None,
            'tools_type_name': tools_type_name,
        },
    )
    for k, v in passthrough_nonjson.items():
        config[k] = copy.deepcopy(v) if k in ('projectPaths', 'readOnlyPaths') else v
    return config


def apply_storage_free_runtime_policy(config: dict) -> dict:
    """Mark an agent config as transient and remove durable-only features via Rust."""
    updated = _rust_bridge.call('run_apply_storage_free_policy', {'config': {}})
    config.update(updated)
    return config


def _projectable_task_subset(task: dict, keys: tuple[str, ...]) -> dict[str, Any]:
    return {k: task[k] for k in keys if k in task}


def project_agent_result(
    task: dict,
    *,
    model: str,
    requested_id: str = '',
    trajectory_fmt: str | None = None,
    byo_provider: dict | None = None,
    provider_id: str = '',
) -> dict:
    """Project a terminal task into the stable top-level ``agent.run`` shape via Rust."""
    subset = _projectable_task_subset(
        task,
        (
            'id', 'status', 'content', 'thinking', 'usage', 'toolRounds',
            'streamState', 'apiRounds', 'compactionUsage', 'error',
        ),
    )
    result: dict[str, Any] = _rust_bridge.call(
        'run_project_result',
        {
            'task': subset,
            'model': model,
            'run_id': requested_id or short_id('run-'),
            'created': int(time.time()),
            'finish_reason': terminal_finish_reason(task),
            'byo_provider_id': str((byo_provider or {}).get('id') or ''),
            'provider_id': provider_id,
        },
        sanitize=True,
        nonjson_as_null=True,
    )
    if trajectory_fmt:
        try:
            from lib.trajectory import flatten
            shaped = flatten(task, trajectory_fmt)
            result['trajectory_format'] = shaped['format']
            result['trajectory'] = shaped['trajectory']
        except ValueError as exc:
            logger.warning(
                '[agent.run] trajectory flatten failed fmt=%s task=%s: %s',
                trajectory_fmt,
                task_log_tag(task.get('id', '?')),
                exc,
            )
            result['trajectory_error'] = str(exc)
    return result


def project_agent_evidence(
    task: dict,
    *,
    model: str,
    requested_id: str = '',
    provider_id: str = '',
) -> dict:
    """Project exact, bounded optimization evidence without ambient secrets via Rust."""
    from lib.agent_core.execution_budget import execution_usage_evidence
    from lib.orchestration.adoption import public_orchestration_decisions

    subset = _projectable_task_subset(
        task,
        (
            'id', '_requestId', 'model', 'status', 'finishReason',
            'created_at', 'finished_at', 'usage', 'apiRounds',
            '_contextTelemetryRounds', '_contextCompactionEvents',
            'compactionUsage', '_toolLoopBreakerAudit',
            '_toolExposureTelemetry', 'programRuns', 'config',
        ),
    )
    return _rust_bridge.call(
        'run_project_evidence',
        {
            'task': subset,
            'model': model,
            'requested_id': requested_id,
            'provider_id': provider_id,
            'usage_accounting': execution_usage_evidence(task),
            'orchestration_decisions': public_orchestration_decisions(task),
        },
        sanitize=True,
        nonjson_as_null=True,
    )


__all__ = [
    'AGENT_EVIDENCE_VERSION',
    'THINKING_DEPTHS',
    'TOOLS_ALL',
    'TOOLS_NONE',
    'TOOL_TAG_MAP',
    'ToolSelectionError',
    'apply_storage_free_runtime_policy',
    'build_agent_config',
    'resolve_tool_selection',
    'project_agent_event_evidence',
    'project_agent_evidence',
    'project_agent_result',
]
