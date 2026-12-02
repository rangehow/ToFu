"""Rust timezone-aware calendar slots (single-path via tofu-scheduler-cli)."""
from __future__ import annotations

import random
from datetime import datetime, timedelta, timezone
from zoneinfo import ZoneInfo

import pytest

from lib.scheduler.calendar import CronSchedule

pytestmark = [pytest.mark.unit]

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


def _matches_local(calendar: CronSchedule, utc_dt: datetime) -> bool:
    minutes, hours, days, months, weekdays = calendar._fields
    local = utc_dt.astimezone(ZoneInfo(calendar.timezone_name))
    cron_dow = (local.weekday() + 1) % 7
    return (
        local.second == 0
        and local.microsecond == 0
        and local.minute in minutes
        and local.hour in hours
        and local.day in days
        and local.month in months
        and cron_dow in weekdays
    )


@pytest.mark.parametrize('zone', ZONES)
@pytest.mark.parametrize('expression', EXPRESSIONS)
@pytest.mark.parametrize('clock', DATES)
def test_next_after_produces_valid_future_matching_slot(zone, expression, clock):
    calendar = CronSchedule(expression, zone)
    nxt = calendar.next_after(clock)
    if clock.year == 9999:
        assert nxt is None
    else:
        assert nxt is not None
        assert nxt > clock
        assert nxt.tzinfo == timezone.utc
        assert _matches_local(calendar, nxt)


@pytest.mark.parametrize('zone', ZONES)
@pytest.mark.parametrize('expression', EXPRESSIONS)
def test_latest_and_due_invariants(zone, expression):
    calendar = CronSchedule(expression, zone)
    for anchor in DATES:
        through = min(anchor, datetime.max.replace(tzinfo=timezone.utc))
        after = max(datetime(1, 1, 1, tzinfo=timezone.utc),
                    through - timedelta(days=2))
        latest = calendar.latest_between(after, through)
        if latest is not None:
            assert after < latest <= through
            assert _matches_local(calendar, latest)
            nxt = calendar.next_after(latest)
            assert nxt is None or nxt > through
        assert calendar.due_slot(after, through, catch_up='latest') == latest
        skipped = calendar.due_slot(after, through, catch_up='skip')
        if latest is not None and latest.replace(second=0, microsecond=0) == through.replace(second=0, microsecond=0):
            assert skipped == latest
        else:
            assert skipped is None


def test_randomized_clocks_preserve_ordering_and_local_match():
    rng = random.Random(61)
    for zone in ZONES:
        for expression in EXPRESSIONS:
            calendar = CronSchedule(expression, zone)
            for _ in range(15):
                clock = datetime(2020, 1, 1, tzinfo=timezone.utc) + timedelta(
                    minutes=rng.randrange(0, 60 * 24 * 365 * 8))
                nxt = calendar.next_after(clock)
                assert nxt is not None
                assert nxt > clock
                assert _matches_local(calendar, nxt)
                assert calendar.latest_between(clock, nxt) == nxt
                assert calendar.latest_between(clock, nxt - timedelta(seconds=1)) is None
