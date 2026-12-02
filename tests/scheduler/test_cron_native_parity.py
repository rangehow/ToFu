"""Rust scheduler cron engine tests (single-path via tofu-scheduler-cli)."""
from __future__ import annotations

import random
from datetime import datetime, timedelta

import pytest

from lib.scheduler import cron

pytestmark = [pytest.mark.unit]

VALID_EXPRESSIONS = [
    '* * * * *',
    '*/5 * * * *',
    '0 9 * * *',
    '0 9 * * 1-5',
    '30 8,12,18 * * *',
    '0 0 1 * *',
    '0 0 29 2 *',
    '1-5/2 * * * *',
    '0 0 * * 0,6',
    '59 23 31 12 6',
    '0 0 31 2 *',
]

OUT_OF_RANGE_EXPRESSIONS = [
    '60 * * * *',
    '0 24 * * *',
]

SYNTAX_ERROR_EXPRESSIONS = [
    '*/0 * * * *',
    '* * * *',
    '',
    'x * * * *',
]

DATES = [
    datetime(2026, 11, 30, 9, 0),
    datetime(2026, 11, 30, 9, 30),
    datetime(2026, 2, 28, 23, 59),
    datetime(2028, 2, 29, 0, 0),
    datetime(2026, 1, 1, 0, 0),
    datetime(2026, 12, 31, 23, 59),
    datetime(2026, 11, 30, 0, 5),
]


def _spec_parse_field_lenient(field: str, lo: int, hi: int) -> set[int]:
    values: set[int] = set()
    for raw in field.split(','):
        part = raw.strip()
        if part == '*':
            values.update(range(lo, hi + 1))
        elif part.startswith('*/'):
            step = int(part[2:])
            if step == 0:
                raise ValueError('range() arg 3 must not be zero')
            if step > 0:
                values.update(range(lo, hi + 1, step))
        elif '-' in part:
            pieces = part.split('/')
            range_part = pieces[0]
            step = int(pieces[1]) if len(pieces) > 1 else 1
            nums = range_part.split('-')
            if len(nums) != 2:
                raise ValueError('bad range')
            start, end = int(nums[0]), int(nums[1])
            if step == 0:
                raise ValueError('range() arg 3 must not be zero')
            if step > 0:
                values.update(range(start, end + 1, step))
            else:
                values.update(range(start, end, step))
        else:
            values.add(int(part))
    return values


def _spec_matches(expr: str, dt: datetime) -> bool:
    parts = expr.split()
    if len(parts) != 5:
        raise ValueError('five fields')
    mins = _spec_parse_field_lenient(parts[0], 0, 59)
    hrs = _spec_parse_field_lenient(parts[1], 0, 23)
    days = _spec_parse_field_lenient(parts[2], 1, 31)
    months = _spec_parse_field_lenient(parts[3], 1, 12)
    dows = _spec_parse_field_lenient(parts[4], 0, 6)
    cron_dow = (dt.weekday() + 1) % 7
    return (
        dt.minute in mins
        and dt.hour in hrs
        and dt.day in days
        and dt.month in months
        and cron_dow in dows
    )


@pytest.mark.parametrize('expression', VALID_EXPRESSIONS + OUT_OF_RANGE_EXPRESSIONS + SYNTAX_ERROR_EXPRESSIONS)
@pytest.mark.parametrize('dt', DATES)
def test_cron_matches_rust_engine(expression, dt):
    try:
        expected = _spec_matches(expression, dt)
    except ValueError:
        with pytest.raises(ValueError):
            cron.cron_matches(expression, dt)
    else:
        assert cron.cron_matches(expression, dt) is expected


@pytest.mark.parametrize('expression', OUT_OF_RANGE_EXPRESSIONS + SYNTAX_ERROR_EXPRESSIONS)
def test_validate_cron_expression_rejects_invalid(expression):
    with pytest.raises(ValueError):
        cron.validate_cron_expression(expression)


@pytest.mark.parametrize('expression,expected', [
    ('* * * * *', 'every minute'),
    ('*/5 * * * *', 'every 5 minutes'),
    ('0 9 * * *', 'at 09:00, daily'),
    ('0 9 * * 1-5', 'at 09:00, on weekdays'),
    ('0 0 1 * *', 'at 00:00, on day 1 of each month'),
    ('0 0 * * 0,6', 'at 00:00, on weekends'),
    ('once:2026-11-30 09:00', 'once:2026-11-30 09:00'),
    ('bad', 'bad'),
])
def test_describe_cron_rust_engine(expression, expected):
    assert cron.describe_cron(expression) == expected


def test_next_cron_run_uses_rust_parser():
    assert cron.next_cron_run('*/5 * * * *', datetime(2026, 11, 30, 9, 0)) == datetime(
        2026, 11, 30, 9, 5)
    assert cron.next_cron_run('0 0 29 2 *', datetime(2025, 3, 1),
                             max_lookahead_days=1200) == datetime(2028, 2, 29)
    assert cron.next_cron_run('0 0 31 2 *', datetime(2026, 1, 1)) is None


def test_random_ascii_expressions_match_spec():
    rng = random.Random(41)
    alphabet = '0123456789*,-/ x'
    for _ in range(300):
        expression = ''.join(rng.choice(alphabet) for _ in range(rng.randrange(0, 25)))
        dt = datetime(2026, 11, 30, 9, 0) + timedelta(minutes=rng.randrange(0, 1440))
        try:
            expected = _spec_matches(expression, dt)
        except ValueError:
            with pytest.raises(ValueError):
                cron.cron_matches(expression, dt)
        else:
            assert cron.cron_matches(expression, dt) is expected, expression
        assert isinstance(cron.describe_cron(expression), str)
