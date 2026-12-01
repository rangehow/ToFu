"""Immutable automation calendar queries backed by pure-Rust `tofu-scheduler`."""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
from zoneinfo import ZoneInfo

from ._rust_bridge import call as _rust_call


def _parts(value: datetime) -> list[int]:
    return [value.year, value.month, value.day, value.hour, value.minute,
            value.second, value.microsecond]


def _from_parts(value) -> datetime | None:
    if value is None:
        return None
    return datetime(*value, tzinfo=timezone.utc)


@dataclass(frozen=True, slots=True, init=False)
class CronSchedule:
    expression: str
    timezone_name: str
    _zone: ZoneInfo
    _fields: tuple[frozenset[int], ...]

    def __init__(self, expression: str, timezone_name: str):
        # Reject relative/absolute TZ paths via ZoneInfo, then validate fields
        # and leap-year date satisfiability in Rust.
        zone = ZoneInfo(timezone_name)
        sets = _rust_call('calendar.validate', {
            'expression': expression,
            'timezone': timezone_name,
        })
        object.__setattr__(self, 'expression', expression)
        object.__setattr__(self, 'timezone_name', timezone_name)
        object.__setattr__(self, '_zone', zone)
        object.__setattr__(self, '_fields', tuple(frozenset(s) for s in sets))

    @staticmethod
    def _utc(clock: datetime) -> datetime:
        if not isinstance(clock, datetime) or clock.tzinfo is None or clock.utcoffset() is None:
            raise ValueError('Calendar queries require an explicit timezone-aware clock')
        return clock.astimezone(timezone.utc)

    def next_after(self, clock: datetime) -> datetime | None:
        """The next distinct UTC slot, strictly after the supplied instant."""
        boundary = self._utc(clock)
        return _from_parts(_rust_call('calendar.next_after', {
            'expression': self.expression,
            'timezone': self.timezone_name,
            'clock': _parts(boundary),
        }))

    def latest_between(self, after: datetime, through: datetime) -> datetime | None:
        """One latest UTC slot in (after, through], without replay enumeration."""
        lower, upper = self._utc(after), self._utc(through)
        return _from_parts(_rust_call('calendar.latest_between', {
            'expression': self.expression,
            'timezone': self.timezone_name,
            'after': _parts(lower),
            'through': _parts(upper),
        }))

    def due_slot(self, after: datetime, now: datetime, *, catch_up: str) -> datetime | None:
        """Select one latest slot, or only the current UTC minute in skip mode."""
        return _from_parts(_rust_call('calendar.due_slot', {
            'expression': self.expression,
            'timezone': self.timezone_name,
            'after': _parts(self._utc(after)),
            'now': _parts(self._utc(now)),
            'catch_up': catch_up,
        }))
