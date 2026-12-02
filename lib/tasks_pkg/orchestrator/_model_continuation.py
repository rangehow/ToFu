"""A resumed Attempt runs on the conversation's accepted model (Rust-backed ledger analysis)."""

from __future__ import annotations

from typing import Any

from lib.conversation_sync.dispatch_contract import (
    RESUME_MODEL_SWITCH_FROM_CONFIG_KEY,
)
from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)


def _project_api_rounds(api_rounds: Any) -> list[dict[str, Any]]:
    if not isinstance(api_rounds, (list, tuple)):
        return []
    return [
        {
            'round': r.get('round') if type(r.get('round')) is int else None,
            'responseAuthoring': r.get('responseAuthoring'),
            'tag': r.get('tag') if isinstance(r.get('tag'), str) else '',
            'model': r.get('model') if isinstance(r.get('model'), str) else None,
        }
        for r in api_rounds if isinstance(r, dict)
    ]


def last_authoring_model(api_rounds: Any) -> str:
    """Logical model of the highest-round paid response-authoring row."""
    return str(_rust_call('orchestrator.last_authoring_model', {
        'api_rounds': _project_api_rounds(api_rounds),
    }))


def continue_resumed_model(task: dict[str, Any], cfg: dict[str, Any],
                           accepted_model: str) -> str:
    """Return the model this Attempt runs on: the accepted model."""
    if not cfg.get('checkpointApiRounds'):
        return accepted_model
    if str(cfg.get(RESUME_MODEL_SWITCH_FROM_CONFIG_KEY) or '').strip():
        return accepted_model
    candidate = last_authoring_model(cfg.get('checkpointApiRounds'))
    if candidate and candidate != accepted_model:
        logger.info(
            '[Task %s] conv=%s Resume returns to the accepted model %s '
            '(interrupted attempt ran on %s; a repeated refusal falls back '
            'for that round only)',
            task_log_tag(task['id']), task.get('convId', ''),
            accepted_model, candidate)
    return accepted_model


def fallback_rounds(api_rounds: Any) -> dict[str, list[int]]:
    """Round numbers per model, from the paid ledger (authoring rows only)."""
    return dict(_rust_call('orchestrator.fallback_rounds', {
        'api_rounds': _project_api_rounds(api_rounds),
    }))


def model_fallback_receipt(api_rounds: Any, accepted_model: str) -> dict[str, Any]:
    """Review-visible receipt of the rounds that ran on a non-primary model."""
    return dict(_rust_call('orchestrator.model_fallback_receipt', {
        'api_rounds': _project_api_rounds(api_rounds),
        'accepted_model': str(accepted_model or ''),
    }))


__all__ = ['last_authoring_model', 'continue_resumed_model', 'fallback_rounds',
           'model_fallback_receipt']
