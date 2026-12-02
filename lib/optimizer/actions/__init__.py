"""Whitelisted optimizer action handlers and deployment availability checks."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from runtime_guards import resolve_deployment_mode

from . import block_search_domain as _block_search_domain

logger = get_logger(__name__)

_SUGGEST_ONLY: dict[str, str] = {
    'suggest_model_fallback': 'Switch FALLBACK_MODEL when the primary model is degrading.',
    'extend_cache_ttl': 'Flip CACHE_EXTENDED_TTL on/off based on prefix reuse patterns.',
    'disable_failing_scheduled_task': 'Disable a scheduled task whose fail_count keeps growing.',
    'relax_proactive_poll_schedule': 'Widen a proactive agent schedule that never decides "act".',
    'tighten_compaction_threshold': 'Tune compaction thresholds when turns repeatedly hit the context ceiling.',
    'promote_memory_note': 'Promote a recurring answer/note into project or global memory.',
    'raise_rate_limit_cooldown': 'Lengthen cooldown for a key/model pair that keeps hitting 429.',
    'flag_expensive_model_pair': 'Flag outlier (conversation, model) cost pairs for review.',
    'other': 'Free-form improvement idea that does not fit any other category.',
}


def action_available_in_this_deployment(entry: dict[str, Any]) -> bool:
    allowed_modes = entry.get('deployment_modes')
    return isinstance(allowed_modes, (set, frozenset, tuple, list)) and resolve_deployment_mode() in allowed_modes


ACTION_REGISTRY: dict[str, dict[str, Any]] = {
    _block_search_domain.ACTION['name']: _block_search_domain.ACTION,
    **{
        name: {
            'name': name, 'auto_apply': False,
            'description': desc + ' (pending_review — human must approve)',
            'apply': None, 'revert': None,
            'deployment_modes': frozenset({'personal', 'distributed'}),
        }
        for name, desc in _SUGGEST_ONLY.items()
    },
}


def get_action(name: str) -> dict | None:
    return ACTION_REGISTRY.get(name)


__all__ = ['ACTION_REGISTRY', 'action_available_in_this_deployment', 'get_action']
