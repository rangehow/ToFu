"""Pure checks for the interleaved backend measurement's safety and ordering.

Do not launch pytest directly: even these checks need the coordinator's
pre-import guard, because pytest loads the repository conftest first.
"""
from collections import Counter
from types import ModuleType

import pytest

from tests.perf_project_owner.backend_interleaved import (
    ARMS, SAMPLES_PER_CONDITION, backend_guard as backend_guard, guard_receipt,
    measurement_schedule, require, summarize,
)

pytestmark = pytest.mark.unit


@pytest.fixture(autouse=True)
def guarded_process(backend_guard):  # noqa: F811 -- pytest fixture is injected by name
    require(backend_guard['guard_file_sha256'], 'guard source identity is required')


def expect_refusal(operation):
    try:
        operation()
    except RuntimeError:
        return
    raise RuntimeError('an invalid measurement input was accepted')


def test_measurement_schedule_is_interleaved_and_balanced():
    plan = measurement_schedule(SAMPLES_PER_CONDITION)
    require(len(plan) == 4 * SAMPLES_PER_CONDITION, 'incorrect plan length')
    counts = Counter((row['arm'], row['observed']) for row in plan)
    require(counts == Counter({(arm, observed): SAMPLES_PER_CONDITION
                               for arm in ARMS for observed in (True, False)}), counts)
    for cycle in range(SAMPLES_PER_CONDITION):
        rows = plan[4 * cycle:4 * cycle + 4]
        require([row['position_in_cycle'] for row in rows] == list(range(4)), rows)
        require([row['arm'] for row in rows] == [rows[0]['arm'], rows[1]['arm'],
                                                  rows[1]['arm'], rows[0]['arm']], rows)
        require(rows[0]['arm'] != rows[1]['arm'], rows)
        require(len({(row['arm'], row['observed']) for row in rows}) == 4, rows)
    require(plan[0]['arm'] != plan[4]['arm'], 'first arm must alternate')
    require(plan[0]['observed'] != plan[8]['observed'], 'first observer mode must alternate')
    expect_refusal(lambda: measurement_schedule(0))
    expect_refusal(lambda: measurement_schedule(True))


def test_summary_rejects_missing_failed_or_changed_samples():
    plan = measurement_schedule(SAMPLES_PER_CONDITION)
    rows = [{**row, 'status': 200, 'elapsed_ns': (row['cycle'] + 1) * 1_000_000,
             'payload_sha256': row['arm']} for row in plan]
    groups = summarize(rows)
    for group in groups.values():
        require(group == {'n': 20, 'p50_ms': 10.0, 'p95_ms': 19.0}, group)
    expect_refusal(lambda: summarize(rows[:-1]))
    failed = [dict(row) for row in rows]
    failed[0]['status'] = 500
    expect_refusal(lambda: summarize(failed))
    changed = [dict(row) for row in rows]
    changed[0]['payload_sha256'] = 'changed'
    expect_refusal(lambda: summarize(changed))
    unknown = [dict(row) for row in rows]
    unknown[0]['arm'] = 'unknown'
    expect_refusal(lambda: summarize(unknown))
    negative = [dict(row) for row in rows]
    negative[0]['elapsed_ns'] = -1
    expect_refusal(lambda: summarize(negative))


def test_missing_or_unverified_guard_is_not_an_opt_out():
    expect_refusal(lambda: guard_receipt(None))
    no_check = ModuleType('sitecustomize')
    expect_refusal(lambda: guard_receipt(no_check))
    no_check.assert_active = lambda: None
    expect_refusal(lambda: guard_receipt(no_check))
