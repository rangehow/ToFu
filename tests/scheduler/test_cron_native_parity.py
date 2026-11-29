"""Native scheduler cron helpers match the Python oracle."""
from __future__ import annotations

import random
from datetime import datetime, timedelta

import pytest

from lib.scheduler import cron

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(cron._native is None,
                       reason='native scheduler extension absent'),
]

EXPRESSIONS = [
    '* * * * *', '*/5 * * * *', '0 9 * * *', '0 9 * * 1-5',
    '30 8,12,18 * * *', '0 0 1 * *', '0 0 29 2 *',
    '1-5/2 * * * *', '0 0 * * 0,6', '59 23 31 12 6',
    '60 * * * *', '0 24 * * *', '*/0 * * * *', '* * * *',
    '', 'x * * * *', '0 0 31 2 *',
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


@pytest.mark.parametrize('expression', EXPRESSIONS)
@pytest.mark.parametrize('dt', DATES)
def test_cron_matches_parity(expression, dt):
    try:
        expected = cron._python_cron_matches(expression, dt)
    except Exception as error:
        with pytest.raises(type(error)):
            cron.cron_matches(expression, dt)
    else:
        assert cron.cron_matches(expression, dt) is expected


@pytest.mark.parametrize('expression', EXPRESSIONS)
def test_describe_cron_parity(expression):
    assert cron.describe_cron(expression) == cron._python_describe_cron(expression)


def test_next_cron_run_uses_the_same_parser():
    assert cron.next_cron_run('*/5 * * * *', datetime(2026, 11, 30, 9, 0)) == datetime(
        2026, 11, 30, 9, 5)
    assert cron.next_cron_run('0 0 29 2 *', datetime(2025, 3, 1),
                             max_lookahead_days=1200) == datetime(2028, 2, 29)
    assert cron.next_cron_run('0 0 31 2 *', datetime(2026, 1, 1)) is None


def test_random_ascii_expressions_match_python():
    rng = random.Random(41)
    alphabet = '0123456789*,-/ x'
    for _ in range(2000):
        expression = ''.join(rng.choice(alphabet) for _ in range(rng.randrange(0, 25)))
        dt = datetime(2026, 11, 30, 9, 0) + timedelta(minutes=rng.randrange(0, 1440))
        try:
            expected = cron._python_cron_matches(expression, dt)
        except Exception as error:
            with pytest.raises(type(error)):
                cron.cron_matches(expression, dt)
        else:
            assert cron.cron_matches(expression, dt) is expected, expression
        assert cron.describe_cron(expression) == cron._python_describe_cron(expression), expression
