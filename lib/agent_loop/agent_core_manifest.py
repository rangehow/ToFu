"""lib/agent_loop/agent_core_manifest.py — The core/plugin boundary, declared (Rust-backed)."""

from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call

CORE_MODULES: tuple[str, ...] = (
    'lib.tasks_pkg.orchestrator', 'lib.tasks_pkg.model_config',
    'lib.tasks_pkg.compaction', 'lib.tasks_pkg.tool_dispatch',
    'lib.tasks_pkg.executor', 'lib.orchestration.chat_autopilot',
    'lib.orchestration.chat_completion', 'lib.orchestration.chat_event_sink',
    'lib.orchestration.chat_failure', 'lib.orchestration.chat_flow_adapter',
    'lib.orchestration.chat_flow_projection', 'lib.orchestration.chat_flow_runner',
    'lib.orchestration.chat_flow_runtime', 'lib.orchestration.chat_flow_selection',
    'lib.orchestration.chat_launch', 'lib.orchestration.chat_turn_persistence',
    'lib.orchestration.chat_turn_sync', 'lib.orchestration.message_compat',
    'lib.llm', 'lib.llm_dispatch.dispatcher', 'lib.llm_dispatch.api',
    'lib.llm_dispatch.slot', 'lib.llm_dispatch.factory',
    'lib.swarm.scheduler', 'lib.swarm.master', 'lib.swarm.agent',
    'lib.agent_core.task_runtime', 'lib.agent_core.push', 'lib.agent_core',
)

REGISTRY_SEAMS: tuple[str, ...] = (
    'lib.tools.registry',
    'lib.llm_dispatch.provider_registry',
)

FORBIDDEN_PERSISTENCE_MODULES: tuple[str, ...] = (
    'lib.conversations',
    'lib.storage',
    'lib.storage_authority_sql',
)

CONCRETE_PLUGIN_MODULES: tuple[str, ...] = (
    'lib.tools.search', 'lib.tools.browser', 'lib.tools.project',
    'lib.tools.code_exec', 'lib.tools.conversation',
    'lib.tools.human_guidance', 'lib.tools.image_gen', 'lib.tools.meta',
)


def is_core_module(dotted: str) -> bool:
    """True if *dotted* belongs to the agent base."""
    return bool(_tail_call('agent_loop.is_core_module', {'dotted': dotted}))


def is_concrete_plugin_import(dotted: str) -> bool:
    """True if *dotted* names a concrete plugin module (not a registry seam)."""
    return bool(_tail_call('agent_loop.is_concrete_plugin_import', {'dotted': dotted}))


def is_forbidden_persistence_import(dotted: str) -> bool:
    """True if *dotted* names the host persistence layer core must not import."""
    return bool(_tail_call('agent_loop.is_forbidden_persistence_import', {'dotted': dotted}))


__all__ = [
    'CORE_MODULES', 'REGISTRY_SEAMS', 'CONCRETE_PLUGIN_MODULES',
    'FORBIDDEN_PERSISTENCE_MODULES',
    'is_core_module', 'is_concrete_plugin_import',
    'is_forbidden_persistence_import',
]
