"""Single-path Rust incremental derived-row memo tests."""
from __future__ import annotations

import random

import pytest

from lib.conversation_sync import settled_rows
from lib.conversation_sync.settled_rows import derive_rows, settle

pytestmark = pytest.mark.unit


def _weigh(row):
    return len(row) if isinstance(row, dict) else 0


def _derive(items):
    return [{**item, 'derived': True} if isinstance(item, dict) else item
            for item in items]


def _check_invariants(rows, derived, memo, *, weigh=_weigh):
    assert derived == _derive(rows)
    assert memo.inputs == tuple(rows)
    live_set = set(memo.live)
    for i in range(len(rows)):
        if i not in live_set:
            assert memo.outputs[i] == derived[i]
    reused_outputs = [
        derived[i] for i in range(len(rows))
        if settled_rows.is_settled(rows[i]) and settled_rows.is_settled(derived[i])
    ]
    expected_live = tuple(
        i for i in range(len(rows))
        if not (settled_rows.is_settled(rows[i]) and settled_rows.is_settled(derived[i]))
    )
    assert memo.live == expected_live
    assert memo.shared == frozenset(id(item) for item in reused_outputs)
    unique_reused = {id(item): item for item in reused_outputs}
    assert memo.charge == sum(
        settled_rows.settled_retained_bytes(item) for item in unique_reused.values()
    )
    if weigh is not None:
        assert memo.weight == sum(weigh(item) for item in reused_outputs)


def test_initial_live_and_settled_rows():
    rows = [settle({'id': 1}), {'id': 2}, 'atom', None]
    derived, memo = derive_rows(rows, _derive, weigh=_weigh)
    _check_invariants(rows, derived, memo)


def test_incremental_rebase_replace_and_window():
    rows = [settle({'id': i, 'text': 'x' * i}) for i in range(4)] + [{'id': 4}]
    derived, memo = derive_rows(rows, _derive, weigh=_weigh)
    _check_invariants(rows, derived, memo)

    rows[4]['text'] = 'live changed'
    derived, memo = derive_rows(rows, _derive, memo, weigh=_weigh)
    _check_invariants(rows, derived, memo)

    rows[4] = settle(rows[4])
    rows.append({'id': 5, 'text': ''})
    derived, memo = derive_rows(rows, _derive, memo, weigh=_weigh)
    _check_invariants(rows, derived, memo)

    del rows[:2]
    derived, memo = derive_rows(rows, _derive, memo, weigh=_weigh)
    _check_invariants(rows, derived, memo)

    rows[1] = settle({**rows[1], 'text': 'replaced'})
    derived, memo = derive_rows(rows, _derive, memo, weigh=_weigh)
    _check_invariants(rows, derived, memo)

    rows.reverse()
    derived, memo = derive_rows(rows, _derive, memo, weigh=_weigh)
    _check_invariants(rows, derived, memo)

    rows.clear()
    derived, memo = derive_rows(rows, _derive, memo, weigh=_weigh)
    _check_invariants(rows, derived, memo)


def test_repeated_identity_and_alias():
    repeated = settle({'id': 'repeated', 'text': 'x'})
    rows = [repeated, settle({'id': 1}), repeated, 'atom']
    derived, memo = derive_rows(rows, lambda items: list(items), None, weigh=_weigh)
    assert derived == rows
    assert memo.distinct is False
    assert memo.live == (3,)
    assert memo.weight == _weigh(repeated) * 2 + _weigh(rows[1])
    assert memo.charge == (
        settled_rows.settled_retained_bytes(repeated)
        + settled_rows.settled_retained_bytes(rows[1])
    )


def test_randomized_incremental_sequences():
    rng = random.Random(83)
    rows = []
    memo = None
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
        derived, memo = derive_rows(
            rows,
            lambda items: [settle({**item, 'derived': True})
                           if settled_rows.is_settled(item)
                           else ({**item, 'derived': True} if isinstance(item, dict) else item)
                           for item in items],
            memo,
            weigh=_weigh,
        )
        _check_invariants(rows, derived, memo)
