"""Auto-research usage aggregation over the shared Paper accounting (Rust-backed)."""

from __future__ import annotations

from typing import Optional

from lib.cost import compute_cost
from lib.paper.agent_usage import PaperAgentUsageMeter
from lib.research import _rust_bridge as _rb

__all__ = ['ResearchUsageMeter', 'aggregate_research_usage']


def aggregate_research_usage(survey_usage: dict, ideate_usage: dict,
                             evaluate_usage: Optional[dict] = None, *,
                             harvest_usage: Optional[dict] = None) -> dict:
    """Fold persisted/live stage snapshots into one transparent run total."""
    return _rb.call(
        'research_aggregate_usage',
        {
            'survey_usage': survey_usage,
            'ideate_usage': ideate_usage,
            'evaluate_usage': evaluate_usage,
            'harvest_usage': harvest_usage,
        },
        sanitize=True,
    )


class ResearchUsageMeter(PaperAgentUsageMeter):
    """Compatibility owner for survey/ideate plus their rubric calls."""

    def __init__(self, stage: str, *, token_budget: int = 0,
                 dispatch_budget: int = 0, fallback_model: str = ''):
        super().__init__(
            stage, token_budget=token_budget,
            dispatch_budget=dispatch_budget, fallback_model=fallback_model)

    def _compute_cost(self, usage, *, model_id: str, provider_id: str | None):
        return compute_cost(
            usage, model_id=model_id, provider_id=provider_id)
