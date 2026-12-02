"""Deterministic opportunity ranking (docs/ROUTER.md R10, portfolio; Rust cutover)."""
from __future__ import annotations

from lib.channels._rust_bridge import call as _rust

RESOURCES = ('gpuHours', 'modelCny', 'wallHours')
VALUE_UNITS = ('cny_per_day', 'hours_per_week', 'failures_per_week', 'claims_settled')


def rank(candidates: list[dict]) -> list[dict]:
    """Rank proposed candidates by expected value per unit of resource."""
    return _rust('router.portfolio.rank', {'candidates': list(candidates)})['ranked']


def work_identity(opportunity: dict) -> tuple[str, str]:
    """Two records describe the same work when they name one problem in one project."""
    res = _rust('router.portfolio.work_identity', {'opportunity': opportunity})
    return res['project_path'], res['problem']


def start_blockers(candidate: dict, *, instruction: dict | None, router_conversation_id: str,
                   dependency_state, active: list[dict], ahead: list[dict]) -> list[str]:
    """Every structural reason a proposal may not start now (R4/R9/R10)."""
    dep_states = {dep: dependency_state(dep) for dep in candidate.get('dependencies') or ()}
    return _rust('router.portfolio.start_blockers', {
        'candidate': candidate,
        'instruction': instruction,
        'router_conversation_id': router_conversation_id,
        'dependency_states': dep_states,
        'active': list(active),
        'ahead': list(ahead),
    })['blockers']


__all__ = ['rank', 'start_blockers', 'work_identity', 'VALUE_UNITS', 'RESOURCES']
