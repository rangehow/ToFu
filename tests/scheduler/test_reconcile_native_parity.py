"""Rust predicate reconciliation state-machine tests via tofu-scheduler-cli."""
from __future__ import annotations

import pytest

from lib.scheduler import _shared

pytestmark = [pytest.mark.unit]


@pytest.mark.parametrize('kind', ['code', 'hybrid', 'llm', 'other'])
@pytest.mark.parametrize('matched', [None, True, False])
@pytest.mark.parametrize('llm_ready,llm_available', [
    (None, False), (True, True), (False, True), (True, False),
])
@pytest.mark.parametrize('current,fallback', [(0, 0), (2, 1), (3, 3)])
@pytest.mark.parametrize('promotion,fallback_threshold', [(3, 3), (1, 1), (5, 2)])
@pytest.mark.parametrize('allow_promotion,allow_demotion', [(True, True), (False, False)])
def test_reconcile_matrix_invariants(kind, matched, llm_ready, llm_available, current,
                                     fallback, promotion, fallback_threshold,
                                     allow_promotion, allow_demotion):
    predicate = (_shared.PredicateResult(
        matched=matched, output='out', exit_code=0 if matched else 1,
        errored=matched is None, error_note='timeout' if matched is None else '')
        if matched is not None or kind in {'code', 'hybrid'} else None)
    outcome = _shared.reconcile_and_decide(
        kind, predicate, llm_ready, llm_available, current, fallback,
        promotion, fallback_threshold, allow_promotion, allow_demotion)

    assert isinstance(outcome.authoritative_ready, bool)
    assert outcome.tier in ('code', 'llm')
    assert outcome.predicate_matched in (-1, 0, 1)
    assert outcome.llm_agreed in (-1, 0, 1)

    if kind == 'code':
        assert outcome.tier == 'code'
        assert outcome.promoted is False
        if predicate is not None and predicate.matched is not None:
            assert outcome.authoritative_ready is predicate.matched
            assert outcome.new_kind == 'code'
            assert outcome.demoted is False
            assert outcome.new_fallback_streak == 0
        else:
            assert outcome.authoritative_ready is False
            assert outcome.fallback_to_llm is True
            should_demote = allow_demotion and (fallback + 1) >= fallback_threshold
            assert outcome.demoted is should_demote
            assert outcome.new_kind == ('hybrid' if should_demote else 'code')
    elif kind == 'hybrid':
        assert outcome.tier == 'llm'
        assert outcome.demoted is False
        authoritative = bool(llm_available and llm_ready)
        assert outcome.authoritative_ready is authoritative
        if not llm_available or predicate is None or predicate.matched is None:
            assert outcome.llm_agreed == -1
            assert outcome.new_streak == 0
            assert outcome.promoted is False
            assert outcome.new_kind == 'hybrid'
        elif predicate.matched == authoritative:
            assert outcome.llm_agreed == 1
            expected_streak = current + 1
            assert outcome.new_streak == expected_streak
            should_promote = allow_promotion and expected_streak >= promotion
            assert outcome.promoted is should_promote
            assert outcome.new_kind == ('code' if should_promote else 'hybrid')
        else:
            assert outcome.llm_agreed == 0
            assert outcome.new_streak == 0
            assert outcome.promoted is False
            assert outcome.new_kind == 'hybrid'
    else:
        assert outcome.tier == 'llm'
        assert outcome.new_kind == 'llm'
        assert outcome.authoritative_ready is bool(llm_available and llm_ready)


def test_condition_kind_derivation():
    assert _shared.derive_condition_kind('x', 'cmd') == 'hybrid'
    assert _shared.derive_condition_kind('', 'cmd') == 'code'
    assert _shared.derive_condition_kind('x', '') == 'llm'
    assert _shared.derive_condition_kind('', '') == 'llm'
    assert _shared.derive_condition_kind('  ', '  ') == 'llm'

    assert _shared.derive_scheduled_condition_kind('agent', 'cmd') == 'code'
    assert _shared.derive_scheduled_condition_kind('agent', '') == 'llm'
    assert _shared.derive_scheduled_condition_kind('agent', '  ') == 'llm'
    assert _shared.derive_scheduled_condition_kind('prompt', 'cmd') == 'llm'
    assert _shared.derive_scheduled_condition_kind('command', 'cmd') == 'llm'
