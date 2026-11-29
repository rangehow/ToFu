"""Native timezone-aware calendar slots match the Python oracle."""
from __future__ import annotations

import random
from datetime import datetime, timedelta, timezone

import pytest

from lib.scheduler import calendar as calendar_module
from lib.scheduler.calendar import CronSchedule

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(calendar_module._native is None,
                       reason='native scheduler extension absent'),
]

ZONES = ['UTC', 'Asia/Shanghai', 'America/New_York', 'Australia/Lord_Howe',
         'Pacific/Apia', 'Europe/Paris', 'Pacific/Kiritimati']
EXPRESSIONS = ['*/5 * * * *', '30 2 * * *', '30 1 * * *', '0 0 29 2 *',
               '0 12 4 7 *', '15,45 1 * * *', '0 0 1 1 *']
DATES = [
    datetime(2026, 3, 8, 0, 0, tzinfo=timezone.utc),
    datetime(2026, 11, 1, 5, 0, tzinfo=timezone.utc),
    datetime(2026, 4, 4, 13, 0, tzinfo=timezone.utc),
    datetime(2026, 10, 3, 13, 0, tzinfo=timezone.utc),
    datetime(2011, 12, 29, 0, 0, tzinfo=timezone.utc),
    datetime(1880, 10, 3, 0, 0, tzinfo=timezone.utc),
    datetime(2025, 3, 1, 0, 0, tzinfo=timezone.utc),
    datetime.max.replace(tzinfo=timezone.utc),
]


def _oracle_latest(calendar, after, through):
    lower, upper = calendar._utc(after), calendar._utc(through)
    if upper < lower:
        raise ValueError('Calendar interval regressed')
    if upper == lower:
        return None
    candidate = calendar._nearest(upper, forward=False)
    return candidate if candidate is not None and candidate > lower else None


def _oracle_due(calendar, after, now, catch_up):
    candidate = _oracle_latest(calendar, after, now)
    if (catch_up == 'skip' and candidate is not None
            and candidate.replace(second=0, microsecond=0)
            != calendar._utc(now).replace(second=0, microsecond=0)):
        return None
    return candidate


@pytest.mark.parametrize('zone', ZONES)
@pytest.mark.parametrize('expression', EXPRESSIONS)
@pytest.mark.parametrize('clock', DATES)
def test_next_after_matches_oracle(zone, expression, clock):
    calendar = CronSchedule(expression, zone)
    assert calendar.next_after(clock) == calendar._nearest(clock, forward=True)


@pytest.mark.parametrize('zone', ZONES)
@pytest.mark.parametrize('expression', EXPRESSIONS)
def test_latest_and_due_match_oracle(zone, expression):
    calendar = CronSchedule(expression, zone)
    for anchor in DATES:
        through = min(anchor, datetime.max.replace(tzinfo=timezone.utc))
        after = max(datetime(1, 1, 1, tzinfo=timezone.utc),
                    through - timedelta(days=2))
        assert calendar.latest_between(after, through) == _oracle_latest(
            calendar, after, through)
        assert calendar.due_slot(after, through, catch_up='latest') == _oracle_due(
            calendar, after, through, 'latest')
        assert calendar.due_slot(after, through, catch_up='skip') == _oracle_due(
            calendar, after, through, 'skip')


def test_randomized_clocks_match_python():
    rng = random.Random(61)
    for zone in ZONES:
        for expression in EXPRESSIONS:
            calendar = CronSchedule(expression, zone)
            for _ in range(40):
                clock = datetime(2020, 1, 1, tzinfo=timezone.utc) + timedelta(
                    minutes=rng.randrange(0, 60 * 24 * 365 * 8))
                assert calendar.next_after(clock) == calendar._nearest(
                    clock, forward=True), (zone, expression, clock)
