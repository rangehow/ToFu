"""Native predicate reconciliation matches the scheduler state-machine oracle."""
from __future__ import annotations

import pytest

from lib.scheduler import _shared

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(_shared._native is None,
                       reason='native scheduler extension absent'),
]

FIELDS = ('authoritative_ready', 'tier', 'new_kind', 'new_streak',
          'new_fallback_streak', 'predicate_matched', 'llm_agreed',
          'fallback_to_llm', 'promoted', 'demoted', 'note')


def _compare(kind, predicate, llm_ready, llm_available, current, fallback,
             promotion, fallback_threshold, allow_promotion, allow_demotion):
    native = _shared.reconcile_and_decide(
        kind, predicate, llm_ready, llm_available, current, fallback,
        promotion, fallback_threshold, allow_promotion, allow_demotion)
    oracle = _shared._python_reconcile_and_decide(
        kind, predicate, llm_ready, llm_available, current,
        fallback_streak=fallback, promotion_threshold=promotion,
        fallback_threshold=fallback_threshold,
        allow_promotion=allow_promotion, allow_demotion=allow_demotion)
    assert tuple(getattr(native, field) for field in FIELDS) == tuple(
        getattr(oracle, field) for field in FIELDS)
    return native


@pytest.mark.parametrize('kind', ['code', 'hybrid', 'llm', 'other'])
@pytest.mark.parametrize('matched', [None, True, False])
@pytest.mark.parametrize('llm_ready,llm_available', [
    (None, False), (True, True), (False, True), (True, False),
])
@pytest.mark.parametrize('current,fallback', [(0, 0), (2, 1), (3, 3)])
@pytest.mark.parametrize('promotion,fallback_threshold', [(3, 3), (1, 1), (5, 2)])
@pytest.mark.parametrize('allow_promotion,allow_demotion', [(True, True), (False, False)])
def test_reconcile_matrix(kind, matched, llm_ready, llm_available, current,
                          fallback, promotion, fallback_threshold,
                          allow_promotion, allow_demotion):
    predicate = (_shared.PredicateResult(
        matched=matched, output='out', exit_code=0 if matched else 1,
        errored=matched is None, error_note='timeout' if matched is None else '')
        if matched is not None or kind in {'code', 'hybrid'} else None)
    _compare(kind, predicate, llm_ready, llm_available, current, fallback,
             promotion, fallback_threshold, allow_promotion, allow_demotion)


def test_condition_kind_derivation():
    for check, command in [('x', 'cmd'), ('', 'cmd'), ('x', ''), ('', ''), ('  ', '  ')]:
        assert (_shared.derive_condition_kind(check, command)
                == _shared._python_derive_condition_kind(check, command))
    for task_type in ('agent', 'prompt', 'command'):
        for command in ('cmd', '', '  '):
            assert (_shared.derive_scheduled_condition_kind(task_type, command)
                    == _shared._python_derive_scheduled_condition_kind(task_type, command))
