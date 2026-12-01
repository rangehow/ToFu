"""lib/scheduler/cron.py — Single-path Rust cron validation, matching, lookahead and description."""

from __future__ import annotations

from datetime import datetime

from ._rust_bridge import call as _rust_call


def validate_cron_expression(cron_expr):
    """Validate supported five-field cron syntax and return parsed field sets."""
    if not isinstance(cron_expr, str):
        raise ValueError('Cron expression must be a string of at most 160 characters')
    sets = _rust_call('cron.validate', {'expression': cron_expr})
    return tuple(frozenset(values) for values in sets)


def _parse_cron_field(field, min_val, max_val):
    """Parse a single cron field. Returns set of valid values."""
    return set(_rust_call('cron.parse_field', {
        'field': str(field),
        'min_val': int(min_val),
        'max_val': int(max_val),
    }))


def cron_matches(cron_expr, dt=None):
    """Check if a datetime matches a five-field cron expression."""
    if not isinstance(cron_expr, str):
        raise TypeError('cron expression must be a string')
    if dt is None:
        dt = datetime.now()
    return bool(_rust_call('cron.matches', {
        'expression': cron_expr,
        'minute': dt.minute,
        'hour': dt.hour,
        'day': dt.day,
        'month': dt.month,
        'weekday': dt.weekday(),
    }))


def next_cron_run(cron_expr, from_dt=None, max_lookahead_days=366):
    """Find the next datetime that matches the cron expression."""
    if not isinstance(cron_expr, str):
        raise TypeError('cron expression must be a string')
    dt = from_dt or datetime.now()
    parts = _rust_call('cron.next_run', {
        'expression': cron_expr,
        'year': dt.year,
        'month': dt.month,
        'day': dt.day,
        'hour': dt.hour,
        'minute': dt.minute,
        'max_lookahead_days': int(max_lookahead_days),
    })
    if parts is None:
        return None
    year, month, day, hour, minute = parts
    return datetime(year, month, day, hour, minute, tzinfo=dt.tzinfo)


def previous_cron_run(cron_expr, from_dt=None, max_lookback_days=366):
    """Find the latest datetime at or before ``from_dt`` matching the cron."""
    if not isinstance(cron_expr, str):
        raise TypeError('cron expression must be a string')
    dt = from_dt or datetime.now()
    parts = _rust_call('cron.previous_run', {
        'expression': cron_expr,
        'year': dt.year,
        'month': dt.month,
        'day': dt.day,
        'hour': dt.hour,
        'minute': dt.minute,
        'max_lookback_days': int(max_lookback_days),
    })
    if parts is None:
        return None
    year, month, day, hour, minute = parts
    return datetime(year, month, day, hour, minute, tzinfo=dt.tzinfo)


def scheduled_occurrence(schedule, now=None):
    """The scheduler occurrence a claim at ``now`` executes."""
    moment = now or datetime.now()
    return str(_rust_call('cron.scheduled_occurrence', {
        'schedule': str(schedule or ''),
        'year': moment.year,
        'month': moment.month,
        'day': moment.day,
        'hour': moment.hour,
        'minute': moment.minute,
    }))


def describe_cron(cron_expr):
    """Human-readable description of a cron expression."""
    if not isinstance(cron_expr, str):
        return cron_expr
    return str(_rust_call('cron.describe', {'expression': cron_expr}))


__all__ = [
    'cron_matches',
    'next_cron_run',
    'previous_cron_run',
    'scheduled_occurrence',
    'describe_cron',
    'validate_cron_expression',
]
