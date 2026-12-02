"""Provider-neutral routing and authority for multi-agent orchestration (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.swarm._rust_bridge import op as _rust_op
from lib.tools.contracts import tool_schema_name

_reg = _rust_op("registry")

ACTIVE_MULTI_AGENT_MODES = frozenset({'read_only', 'full'})
MULTI_AGENT_BACKENDS = frozenset({'off', 'native_openai', 'local_swarm'})
SPAWN_AGENTS_NAME = 'spawn_agents'
READ_ONLY_AGENT_EXTRA_BAN = frozenset(_reg("constants")["READ_ONLY_AGENT_EXTRA_BAN"])


def catalog_has_spawn_agents(catalog: Any) -> bool:
    """Whether *catalog* carries local Swarm execution authority."""
    items = [t for t in (catalog or ()) if isinstance(t, dict)]
    return bool(_reg("catalog_has_spawn_agents", catalog=items))


def is_leaf_worker(task: dict[str, Any] | None, catalog: Any) -> bool:
    """Whether *task* is a delegated run that cannot start agents of its own."""
    from lib.tasks_pkg.invocation import is_child_invocation
    return (isinstance(task, dict) and is_child_invocation(task)
            and not catalog_has_spawn_agents(catalog))


def resolve_multi_agent_backend(
        requested: str, *, protocol: str = '', model: str = '',
        responses_profile: str = '', base_url: str = '', oauth: str = '',
        local_swarm_available: bool = False, inference_profile=None) -> str:
    """Resolve ``read_only | full`` to ``native_openai | local_swarm | off``."""
    route_feat = False
    profile = str(responses_profile or '').strip().lower()
    is_gpt56 = False
    if inference_profile is not None:
        from lib.llm.route_features import route_feature
        route_feat = bool(route_feature(
            inference_profile, 'responses_multi_agent',
            protocol=protocol, oauth=oauth))
    else:
        if not profile:
            from lib.llm.responses_features import normalize_responses_feature_profile
            profile = normalize_responses_feature_profile(
                '', protocol=protocol, base_url=base_url, oauth=oauth)
        if (str(protocol or '').strip().lower() == 'responses'
                and profile == 'openai'
                and str(oauth or '').strip().lower() != 'codex'):
            from lib.model_info._openai_gpt56 import is_official_gpt56_model
            is_gpt56 = bool(is_official_gpt56_model(model))
    return _reg(
        "resolve_multi_agent_backend",
        requested=str(requested or ""),
        protocol=str(protocol or ""),
        profile=profile,
        oauth=str(oauth or ""),
        local_swarm_available=bool(local_swarm_available),
        has_inference_profile=inference_profile is not None,
        route_feature_responses_multi_agent=route_feat,
        is_official_gpt56=is_gpt56,
    )


def project_multi_agent_wire_tools(
        tools: list[dict[str, Any]] | None, *,
        authority_catalog: list[dict[str, Any]] | None,
        backend: str,
        programmatic_workers: bool = False) -> list[dict[str, Any]]:
    """Return the model-visible surface for one resolved backend."""
    return _reg(
        "project_multi_agent_wire_tools",
        tools=[t for t in (tools or ()) if isinstance(t, dict)],
        authority_catalog=[t for t in (authority_catalog or ()) if isinstance(t, dict)],
        backend=str(backend or ""),
    )


def read_only_agent_banned_names(write_tools: Any) -> frozenset[str]:
    """Return the shared native/local leaf-worker authority boundary."""
    from lib.tasks_pkg.plan_mode import plan_mode_banned_names
    return frozenset(
        set(plan_mode_banned_names(write_tools))
        | set(READ_ONLY_AGENT_EXTRA_BAN))


def read_only_swarm_tools(task: dict[str, Any] | None,
                          tools: list[dict[str, Any]] | None
                          ) -> list[dict[str, Any]]:
    """Filter a task-owned catalog through the strict read-only authority."""
    from lib.tasks_pkg.tool_dispatch._flags import _task_partitions
    banned = sorted(read_only_agent_banned_names(_task_partitions(task or {})[0]))
    return _reg(
        "filter_read_only_swarm_tools",
        tools=[t for t in (tools or ()) if isinstance(t, dict)],
        banned_names=banned,
    )


__all__ = [
    'ACTIVE_MULTI_AGENT_MODES',
    'MULTI_AGENT_BACKENDS',
    'READ_ONLY_AGENT_EXTRA_BAN',
    'SPAWN_AGENTS_NAME',
    'catalog_has_spawn_agents',
    'is_leaf_worker',
    'project_multi_agent_wire_tools',
    'read_only_agent_banned_names',
    'read_only_swarm_tools',
    'resolve_multi_agent_backend',
    'tool_schema_name',
]
