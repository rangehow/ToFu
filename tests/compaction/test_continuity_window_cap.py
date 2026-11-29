"""A task's admission window never grows mid-flight."""

import pytest

import lib.llm_dispatch.context_policy as routes
from lib.tasks_pkg.compaction._admission_budget import resolve_admission_budget

pytestmark = pytest.mark.unit


def test_a_larger_fallback_route_keeps_the_established_window(monkeypatch):
    monkeypatch.setattr(routes, 'task_context_profile', lambda task: {
        'window': 1_000_000, 'source': 'declared_route'})
    task = {'config': {'model': 'gpt-6.1-terra'},
            '_contextBudgetDecision': {'contextWindowTokens': 500_000,
                                       'contextWindowSource': 'model_routing_v2'}}
    ceiling, _ = resolve_admission_budget(task, round_num=1)
    decision = task['_contextBudgetDecision']
    assert decision['contextWindowTokens'] == 500_000
    assert decision['contextWindowSource'] == 'continuity_window_cap'
    assert decision['windowSafetyTokens'] == 327_600
    assert decision['hardCeilingTokens'] == ceiling <= 327_600


def test_a_smaller_route_wins_and_the_first_round_uses_its_route(monkeypatch):
    monkeypatch.setattr(routes, 'task_context_profile', lambda task: {
        'window': 500_000, 'source': 'declared_route'})
    task = {'config': {'model': 'gpt-6.1-terra'},
            '_contextBudgetDecision': {'contextWindowTokens': 1_000_000,
                                       'contextWindowSource': 'model_routing_v2'}}
    resolve_admission_budget(task, round_num=1)
    assert task['_contextBudgetDecision']['contextWindowTokens'] == 500_000
    assert task['_contextBudgetDecision']['contextWindowSource'] == 'declared_route'

    first = {'config': {'model': 'gpt-6.1-terra'}}
    resolve_admission_budget(first, round_num=0)
    assert first['_contextBudgetDecision']['contextWindowTokens'] == 500_000
