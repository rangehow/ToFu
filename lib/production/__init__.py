"""Shared execution contracts for long-running production capabilities.

This package owns checkpointed stage graphs, task/dedup lifecycle, restart
manifests, media-neutral content contracts, and shared research gates. Motion
video, slides, long-form, research, and podcast packages own their recipes,
quality policy, binary artifacts, and user-facing projections.

Architecture and verification routes: ``docs/modules/production.md``.
"""

from __future__ import annotations

from importlib import import_module

# Capability runtimes import ``lib.production.runtime`` during server boot.
# Keep that narrow dependency from initializing checkpoint, research, and
# restart-manifest owners until a production recipe actually needs them.
_EXPORT_MODULES = {
    'AgentToolWorkflow': 'lib.production.workflows',
    'WorkflowNode': 'lib.production.workflows',
    'run_workflow': 'lib.production.workflows',
    'STATE_VERSION': 'lib.production.stages',
    'Stage': 'lib.production.stages',
    'StageAborted': 'lib.production.stages',
    'StageFailed': 'lib.production.stages',
    'load_state': 'lib.production.stages',
    'run_independent_stages': 'lib.production.stages',
    'run_stages': 'lib.production.stages',
    'stage_artifact': 'lib.production.stages',
    'stage_is_done': 'lib.production.stages',
    'ProductionRuntime': 'lib.production.runtime',
    'FINDING_SEVERITIES': 'lib.production.contracts',
    'normalise_asset_briefs': 'lib.production.contracts',
    'normalise_findings': 'lib.production.contracts',
    'normalise_narrative_core': 'lib.production.contracts',
    'normalise_source_ids': 'lib.production.contracts',
    'OPTIONAL_LLM_MAX_429_ATTEMPTS': 'lib.production.llm_policy',
    'PRODUCTION_LLM_HARD_ERROR_ATTEMPTS': 'lib.production.llm_policy',
    'PRODUCTION_LLM_MAX_429_ATTEMPTS': 'lib.production.llm_policy',
    'abort_check_from_event': 'lib.production.llm_policy',
    'optional_llm_dispatch_kwargs': 'lib.production.llm_policy',
    'optional_llm_max_429_attempts': 'lib.production.llm_policy',
    'production_llm_dispatch_kwargs': 'lib.production.llm_policy',
    'production_llm_max_429_attempts': 'lib.production.llm_policy',
    'PRODUCTION_IMAGE_HARD_ERROR_ATTEMPTS': 'lib.production.image_policy',
    'PRODUCTION_IMAGE_MAX_FANOUT': 'lib.production.image_policy',
    'PRODUCTION_IMAGE_MAX_429_ATTEMPTS': 'lib.production.image_policy',
    'production_image_dispatch_kwargs': 'lib.production.image_policy',
    'production_image_fanout': 'lib.production.image_policy',
    'production_image_max_429_attempts': 'lib.production.image_policy',
    'RESEARCH_RESUME_TTL_S': 'lib.production.research',
    'current_fact_errors': 'lib.production.research',
    'evidence_checkpoint_version': 'lib.production.research',
    'format_research_cards': 'lib.production.research',
    'gate_research_bundle': 'lib.production.research',
    'research_topic': 'lib.production.research',
    'summarise_current_signals': 'lib.production.research',
    'MANIFEST_NAME': 'lib.production.jobs',
    'read_manifest': 'lib.production.jobs',
    'resume_running_jobs': 'lib.production.jobs',
    'write_manifest': 'lib.production.jobs',
}

__all__ = list(_EXPORT_MODULES)

_CHILD_MODULES = {
    'contracts', 'heartbeat', 'image_policy', 'jobs', 'llm_policy', 'research',
    'runtime', 'stages',
}


def __getattr__(name: str):
    module_name = _EXPORT_MODULES.get(name)
    if module_name is None and name in _CHILD_MODULES:
        module_name = f'lib.production.{name}'
    if module_name is None:
        raise AttributeError(f'module {__name__!r} has no attribute {name!r}')
    module = import_module(module_name)
    value = module if name in _CHILD_MODULES else getattr(module, name)
    globals()[name] = value
    return value


def __dir__() -> list[str]:
    return sorted(set(globals()) | set(__all__) | _CHILD_MODULES)
