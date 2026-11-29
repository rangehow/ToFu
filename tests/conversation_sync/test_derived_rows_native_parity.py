"""Native incremental derived-row memo matches the Python oracle."""
from __future__ import annotations

import random

import pytest

from lib.conversation_sync import settled_rows
from lib.conversation_sync.settled_rows import derive_rows, settle

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(settled_rows._native is None,
                       reason='native conversation-sync extension absent'),
]


def _weigh(row):
    return len(row) if isinstance(row, dict) else 0


def _fields(memo):
    return (tuple(memo.inputs), tuple(memo.outputs), tuple(memo.live),
            frozenset(memo.shared), memo.charge, memo.weight, memo.distinct)


def _compare(rows, previous_native=None, previous_oracle=None, weigh=_weigh):
    calls_native, calls_oracle = [], []

    def derive_native(items):
        calls_native.append(list(items))
        return [{**item, 'derived': True} if isinstance(item, dict) else item
                for item in items]

    def derive_oracle(items):
        calls_oracle.append(list(items))
        return [{**item, 'derived': True} if isinstance(item, dict) else item
                for item in items]

    native, native_memo = derive_rows(
        rows, derive_native, previous_native, weigh=weigh)
    oracle, oracle_memo = settled_rows._python_derive_rows(
        list(rows), derive_oracle, previous_oracle, weigh=weigh)
    assert native == oracle
    assert _fields(native_memo) == _fields(oracle_memo)
    assert calls_native == calls_oracle
    return native, native_memo, oracle_memo, calls_native


def test_initial_live_and_settled_rows_match():
    rows = [settle({'id': 1}), {'id': 2}, 'atom', None]
    _compare(rows)


def test_incremental_rebase_replace_and_window_match():
    rows = [settle({'id': i, 'text': 'x' * i}) for i in range(4)] + [{'id': 4}]
    native_rows, native_memo, oracle_memo, _ = _compare(rows)
    rows[4]['text'] = 'live changed'
    native_rows, native_memo, oracle_memo, _ = _compare(
        rows, native_memo, oracle_memo)
    rows[4] = settle(rows[4])
    rows.append({'id': 5, 'text': ''})
    _compare(rows, native_memo, oracle_memo)
    del rows[:2]
    _compare(rows, native_memo, oracle_memo)
    rows[1] = settle({**rows[1], 'text': 'replaced'})
    _compare(rows, native_memo, oracle_memo)
    rows.reverse()
    _compare(rows, native_memo, oracle_memo)
    rows.clear()
    _compare(rows, native_memo, oracle_memo)


def test_repeated_identity_and_alias_match():
    repeated = settle({'id': 'repeated', 'text': 'x'})
    rows = [repeated, settle({'id': 1}), repeated, 'atom']
    native, memo = settled_rows._native.derive_rows(
        rows, lambda items: items, None, _weigh,
        settled_rows.is_settled, settled_rows.settled_retained_bytes)
    oracle, oracle_memo = settled_rows._python_derive_rows(
        rows, lambda items: items, None, weigh=_weigh)
    assert native == oracle
    assert _fields(memo) == _fields(oracle_memo)
    assert memo.distinct is False


def test_randomized_incremental_sequences_match():
    rng = random.Random(83)
    rows = []
    native_memo = oracle_memo = None
    for step in range(120):
        action = rng.randrange(0, 6)
        if action == 0:
            rows.append(settle({'id': step, 'text': 'é' * rng.randrange(0, 8)}))
        elif action == 1:
            rows.append({'id': step, 'live': rng.randrange(0, 5)})
        elif action == 2 and rows:
            del rows[:rng.randrange(1, min(4, len(rows)) + 1)]
        elif action == 3 and rows:
            index = rng.randrange(0, len(rows))
            if isinstance(rows[index], dict):
                rows[index] = ({**rows[index], 'changed': step}
                               if isinstance(rows[index], settled_rows.SettledDict)
                               else rows[index])
        elif action == 4 and rows:
            rows[rng.randrange(0, len(rows))] = rng.choice(rows)
        elif rows:
            rows.reverse()
        native, native_memo, oracle_memo, _ = _compare(
            rows, native_memo, oracle_memo)
