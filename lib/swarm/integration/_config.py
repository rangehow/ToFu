"""lib/swarm/integration/_config.py — env-derived constants + pure config helpers (Rust-backed)."""

from __future__ import annotations

from copy import deepcopy
import os

from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.resource_policy import swarm_terminal_cache_target

logger = get_logger(__name__)
_exec = _rust_op("execution")

SESSION_TTL_SECONDS = 1800
MAX_SESSIONS = swarm_terminal_cache_target()
_CLEANUP_INTERVAL = 300
SWARM_OUTPUT_DIR = os.environ.get('TOFU_SWARM_OUTPUT_DIR', '')
AWAIT_AGENTS_HARD_CAP_SEC = 60


def _env_truthy(name: str, default: bool) -> bool:
    return bool(_exec("env_truthy", raw=os.environ.get(name, ''), default=bool(default)))


SWARM_AUTOCONTINUE_ENABLED = _env_truthy('TOFU_SWARM_AUTOCONTINUE', True)


def swarm_key_for(task: dict | None) -> str:
    """Return the stable swarm key for *task* — conv id, else task id."""
    task = task or {}
    conv = task.get('convId')
    tid = task.get('id')
    return _exec(
        "swarm_key_for",
        conv_id=str(conv) if conv else None,
        task_id=str(tid) if tid is not None else None,
    )


_PERSIST_CFG_KEYS = (
    'searchMode', 'search_mode', 'searchEnabled', 'fetchEnabled',
    'codeExecEnabled', 'browserEnabled', 'desktopEnabled',
    'imageGenEnabled', 'humanGuidanceEnabled', 'schedulerEnabled',
    'memoryEnabled', 'max_parallel', 'max_retries',
)


def _persist_config(cfg: dict, model: str, thinking_enabled: bool | None,
                    project_path: str, parent_cfg: dict, *, user_id,
                    parent_task: dict | None = None,
                    tool_catalog: list | None = None) -> dict:
    """Snapshot the config needed to rebuild a swarm's sub-agents on restart."""
    stripped_parent = {
        key: value for key, value in (parent_cfg or {}).items()
        if key not in ('_principalContext', '_tool_env',
                       '_invocationEventSink', '_executionBudget')
    }
    out = _exec(
        "build_persist_config",
        cfg={k: cfg[k] for k in _PERSIST_CFG_KEYS if k in (cfg or {})},
        model=model or "",
        thinking_enabled=thinking_enabled,
        project_path=project_path or "",
        parent_cfg=stripped_parent,
        user_id=user_id,
        tool_catalog=tool_catalog,
    )
    if parent_task is not None:
        from lib.swarm.master import _copy_execution_context
        from lib.tasks_pkg.requirement_source import snapshot_requirement_source
        out['requirement_source'] = snapshot_requirement_source(parent_task)
        out['native_execution_required'] = bool(parent_task.get('_nativeInvocationParent')
            or parent_task.get('_nativePreparedInvocation'))
        context = _copy_execution_context(parent_task)
        principal = parent_task.get('_principalContext')
        if principal is not None:
            out['principal_context'] = deepcopy(principal)
        if context:
            out['workspace_isolated'] = True
            out['workspace_execution_context'] = {'schema': 1, **context}
    return out
