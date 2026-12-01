"""Final admission must not dispatch a prompt across a proven price cliff.

The ordinary compaction gate runs before the round inbox, attachments and the
final tool surface are injected, so the complete request can grow past the
provider's pricing boundary after that gate already admitted the working view.
These tests isolate the final admission boundary and assert the provider-prompt
measurement that would actually be dispatched.

The production evidence this pins: gpt-6.1-terra, prompt 299,279 tokens,
cached 3,012 (1.0%), completion 22,333 -> $0.7603 at the >272K tier.
"""
from __future__ import annotations

import pytest

from lib.tasks_pkg.compaction import _prompt_admission as owner

pytestmark = pytest.mark.unit

MODEL = 'gpt-6.1-terra'
PRICE_TIER = 272_000
COLD_299K_ROUND = {
    'prompt_tokens': 299_279,
    'completion_tokens': 22_333,
    'cache_read_tokens': 3_012,
}


def _task(model: str = MODEL) -> dict:
    return {
        'id': 'pricing-tier-guard',
        'convId': 'pricing-tier-guard-conv',
        '_userId': 7,
        'config': {'model': model},
    }


def _install(monkeypatch, tokens: int, *, compacted: bool = True,
             after_tokens: int = 40_000):
    """Bind a deterministic prompt size and a recording L2 compactor."""
    state = {'tokens': tokens, 'compactions': []}

    def count(messages, task=None, *, measurement_out=None, **_kwargs):
        if measurement_out is not None:
            measurement_out.update(local_tokens=state['tokens'], method='test')
        return state['tokens'], 'test'

    def compact(messages, task=None, **kwargs):
        state['compactions'].append(kwargs)
        if not compacted:
            return False
        state['tokens'] = after_tokens
        messages[:] = [{'role': 'user', 'content': 'compacted'}]
        return True

    monkeypatch.setattr(owner, '_count_tokens_authoritative', count)
    monkeypatch.setattr(owner, 'force_compact_if_needed', compact)
    monkeypatch.setattr(owner, 'refresh_turn_requirements', lambda *a, **k: None)
    monkeypatch.setattr(owner, 'restore_checklist_context', lambda *a, **k: None)
    monkeypatch.setattr(owner, 'recompose_context_after_compaction',
                        lambda *a, **k: None)
    return state


def test_final_admission_compacts_before_crossing_provider_price_tier(monkeypatch):
    state = _install(monkeypatch, COLD_299K_ROUND['prompt_tokens'])
    task = _task()
    messages = [{'role': 'user', 'content': 'continue the work'}]

    result = owner.enforce_dispatch_prompt_limit(
        messages, [], task, round_num=1, model=MODEL)

    assert result['totalTokens'] == 40_000 < PRICE_TIER
    assert len(state['compactions']) == 1
    kwargs = state['compactions'][0]
    assert kwargs['force'] is True
    assert kwargs['_compaction_trigger'] == 'pricing_tier'
    # Same 30% preservation ratio the proactive pricing-tier trigger uses.
    assert kwargs['preserve_budget_tokens'] == 81_600
    assert kwargs['_dispatch_prompt_target'] == PRICE_TIER
    assert '_allow_head_truncate_fallback' not in kwargs

    history = task['_promptAdmissionHistory']
    assert history[0]['action'] == 'pricing_tier_compaction'
    assert history[0]['totalTokens'] == COLD_299K_ROUND['prompt_tokens']
    assert history[0]['pricingTargetTokens'] == PRICE_TIER
    assert task['_lastPromptAdmission']['action'] == 'pricing_tier_l2_admit'
    assert task['_lastPromptAdmission']['totalTokens'] == 40_000
    assert task['_lastPromptAdmission']['pricingTargetTokens'] == PRICE_TIER


def test_pre_injection_gate_misses_but_final_admission_catches(monkeypatch):
    """The failure window: the per-round gate sees <272K, late input makes 299K."""
    from lib.tasks_pkg.compaction import _tokens

    state = {'tokens': 260_000}
    monkeypatch.setattr(
        _tokens, '_count_tokens_authoritative',
        lambda *a, **k: (state['tokens'], 'test'))
    assert _tokens._should_force_compact(
        [{'role': 'user', 'content': 'work'}], _task()) is False

    # The round inbox, attachments and final tool surface arrive after the gate.
    gate_state = _install(monkeypatch, 299_279)
    task = _task()
    result = owner.enforce_dispatch_prompt_limit(
        [{'role': 'user', 'content': 'work plus late inbox'}], [], task,
        round_num=1, model=MODEL)

    assert result['totalTokens'] == 40_000
    assert len(gate_state['compactions']) == 1
    assert task['_lastPromptAdmission']['action'] == 'pricing_tier_l2_admit'


def test_rollback_switch_restores_previous_admission(monkeypatch):
    monkeypatch.setenv('TOFU_PRICING_TIER_DISPATCH_GUARD', '0')
    state = _install(monkeypatch, COLD_299K_ROUND['prompt_tokens'])
    task = _task()

    result = owner.enforce_dispatch_prompt_limit(
        [{'role': 'user', 'content': 'continue the work'}], [], task,
        round_num=1, model=MODEL)

    assert result['totalTokens'] == COLD_299K_ROUND['prompt_tokens']
    assert state['compactions'] == []
    assert task['_lastPromptAdmission']['action'] == 'admit'
    assert 'pricingTargetTokens' not in task['_lastPromptAdmission']


def test_pricing_guard_prefers_deterministic_l1_before_summary(monkeypatch):
    state = _install(monkeypatch, COLD_299K_ROUND['prompt_tokens'])

    def pressure_l1(messages, task, *, target_tokens, total_tokens, **kwargs):
        assert target_tokens == PRICE_TIER
        assert total_tokens == COLD_299K_ROUND['prompt_tokens']
        state['tokens'] = 250_000
        messages[:] = [{'role': 'user', 'content': 'l1 projection'}]
        return True

    monkeypatch.setattr(
        'lib.tasks_pkg.compaction._pressure.try_pressure_l1', pressure_l1)
    task = _task()
    result = owner.enforce_dispatch_prompt_limit(
        [{'role': 'user', 'content': 'continue the work'}], [], task,
        round_num=2, model=MODEL)

    assert result['totalTokens'] == 250_000 < PRICE_TIER
    assert state['compactions'] == []
    assert task['_lastPromptAdmission']['action'] == 'pricing_tier_l1_admit'


def test_same_round_retry_is_bounded(monkeypatch):
    state = _install(monkeypatch, COLD_299K_ROUND['prompt_tokens'],
                     compacted=False)
    task = _task()
    messages = [{'role': 'user', 'content': 'continue the work'}]

    first = owner.enforce_dispatch_prompt_limit(
        messages, [], task, round_num=3, model=MODEL)
    second = owner.enforce_dispatch_prompt_limit(
        messages, [], task, round_num=3, model=MODEL)

    assert first['totalTokens'] == second['totalTokens'] == COLD_299K_ROUND[
        'prompt_tokens']
    assert len(state['compactions']) == 1


def test_failed_tier_compaction_keeps_physical_admission(monkeypatch):
    """A failed summary must not turn a physically fitting prompt into a refusal."""
    state = _install(monkeypatch, COLD_299K_ROUND['prompt_tokens'],
                     compacted=False)
    task = _task()

    result = owner.enforce_dispatch_prompt_limit(
        [{'role': 'user', 'content': 'continue the work'}], [], task,
        round_num=1, model=MODEL)

    assert result['totalTokens'] == COLD_299K_ROUND['prompt_tokens']
    assert len(state['compactions']) == 1
    assert state['compactions'][0]['_compaction_trigger'] == 'pricing_tier'
    assert task['_lastPromptAdmission']['action'] == 'pricing_tier_insufficient_admit'


def test_flat_rate_model_uses_only_the_physical_ceiling(monkeypatch):
    state = _install(monkeypatch, COLD_299K_ROUND['prompt_tokens'])
    task = _task(model='deepseek-v4.1-flash-1017')

    result = owner.enforce_dispatch_prompt_limit(
        [{'role': 'user', 'content': 'continue the work'}], [], task,
        round_num=1, model='deepseek-v4.1-flash-1017')

    assert result['totalTokens'] == COLD_299K_ROUND['prompt_tokens']
    assert state['compactions'] == []
    assert task['_lastPromptAdmission']['action'] == 'admit'


def test_reported_compaction_episode_cost_crosses_the_tier_before_the_fix():
    """The measured 299K round is priced in the 2x tier; a compacted round is not."""
    from lib.cost import compute_cost

    before = compute_cost(COLD_299K_ROUND, model_id=MODEL)
    after = compute_cost({
        'prompt_tokens': 80_000,
        'completion_tokens': 5_000,
        'cache_read_tokens': 0,
        'cache_creation_input_tokens': 80_000,
    }, model_id=MODEL)

    assert COLD_299K_ROUND['cache_read_tokens'] / COLD_299K_ROUND['prompt_tokens'] < 0.05
    assert before['pricingSnapshot']['tierId'] == 'ctx_gt_272000'
    assert before['costUsd'] == pytest.approx(0.7603, abs=5e-4)
    assert after['pricingSnapshot']['tierId'] == 'ctx_le_272000'
    assert after['costUsd'] < before['costUsd']
