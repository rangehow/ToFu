"""Shared machine policy for bounded producer/verifier loops (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call

DEFAULT_MAX_ITERATIONS = 10
DEFAULT_EXECUTOR_MAX_ITERATIONS = 12
MAX_EXECUTOR_MAX_ITERATIONS = 64
MAX_REPLANS = 3
MAX_ZERO_DELIVERABLE_TURNS = 2

BUDGET_POLICY_BOUNDED = 'bounded'
BUDGET_POLICY_CHECKPOINT_EXTEND = 'checkpoint_extend'
LOOP_BUDGET_POLICIES = frozenset({BUDGET_POLICY_BOUNDED, BUDGET_POLICY_CHECKPOINT_EXTEND})


def bounded_executor_iterations(value: object, *, default: int = DEFAULT_EXECUTOR_MAX_ITERATIONS) -> int:
    return int(_rust_call('loop.bounded_iterations', {'value': value, 'default': int(default)}))


def advance_zero_deliverable_streak(current: int, *, reported: bool, state_changing: int) -> int:
    return int(_rust_call('loop.advance_zero_streak', {
        'current': int(current), 'reported': bool(reported), 'state_changing': int(state_changing),
    }))


def should_inject_zero_deliverable(streak: int) -> bool:
    return bool(_rust_call('loop.should_inject_zero', {'streak': int(streak)}))


__all__ = [
    'BUDGET_POLICY_BOUNDED', 'BUDGET_POLICY_CHECKPOINT_EXTEND',
    'DEFAULT_MAX_ITERATIONS', 'DEFAULT_EXECUTOR_MAX_ITERATIONS',
    'LOOP_BUDGET_POLICIES', 'MAX_EXECUTOR_MAX_ITERATIONS',
    'MAX_REPLANS', 'MAX_ZERO_DELIVERABLE_TURNS',
    'advance_zero_deliverable_streak', 'bounded_executor_iterations',
    'should_inject_zero_deliverable',
]
