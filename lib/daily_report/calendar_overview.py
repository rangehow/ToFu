"""My Day calendar month overview, one shared computation per owner month."""

from __future__ import annotations

import asyncio
import datetime as _dt
import threading
import time

from lib.identity import require_user_id
from lib.log import get_logger

from . import conversations, cost, storage

logger = get_logger(__name__)


class _Flight:
    """One in-flight overview computation and the loop that owns it."""

    __slots__ = ('loop', 'task', 'detached', 'day')

    def __init__(self, loop: asyncio.AbstractEventLoop, day: _dt.date):
        self.loop, self.day, self.task, self.detached = loop, day, None, False


_flights_lock = threading.Lock()
_flights: dict[tuple[int, int, int], _Flight] = {}


def _month_bounds_ms(year: int, month: int) -> tuple[int, int]:
    start = _dt.date(year, month, 1)
    end = _dt.date(year + 1, 1, 1) if month == 12 else _dt.date(year, month + 1, 1)
    return (int(_dt.datetime.combine(start, _dt.time.min).timestamp() * 1000),
            int(_dt.datetime.combine(end, _dt.time.min).timestamp() * 1000))


def _scan_report_days(year: int, month: int, *, owner_user_id: int) -> dict:
    from lib.knowledge._rust_bridge import call
    res = call('daily_report_scan_report_days', {
        'reports_dir': storage._reports_dir_for_owner(owner_user_id=owner_user_id),
        'year': year, 'month': month,
    })
    if res.get('warning'):
        logger.warning('[DailyReport] Calendar scan %04d-%02d-: %s', year, month, res['warning'])
    return res['days']


async def _compute(key: tuple[int, int, int], flight: _Flight) -> dict:
    owner_id, year, month = key
    try:
        days = await asyncio.to_thread(_scan_report_days, year, month, owner_user_id=owner_id)
        conv_days = {}
        try:
            ms_start, ms_end = _month_bounds_ms(year, month)
            conv_days = await asyncio.to_thread(
                conversations._activity_counts_for_range, ms_start, ms_end,
                owner_user_id=owner_id, bound_created_end=True)
        except Exception as e:
            logger.warning('[DailyReport] Calendar conv-days %d-%02d: %s', year, month, e)
        cost_days, today_token_costs = {}, None
        try:
            from lib.knowledge._rust_bridge import call
            raw_costs = await asyncio.to_thread(cost._get_monthly_costs, year, month, owner_user_id=owner_id)
            proj = await asyncio.to_thread(
                call, 'daily_report_project_cost_days',
                {'raw_costs': {str(k): v for k, v in raw_costs.items()}},
            )
            cost_days = {int(d): v for d, v in proj['cost_days']}
            today_token_costs = proj['today_token_costs']
        except Exception as e:
            logger.warning('[DailyReport] Calendar cost calc %d-%02d: %s', year, month, e)
        overview = {'days': days, 'conv_days': conv_days, 'cost_days': cost_days,
                    'ts': time.monotonic(), 'calendar_date': flight.day}
        if today_token_costs is not None:
            overview['today_token_costs'] = today_token_costs
        with _flights_lock:
            if not flight.detached and _dt.date.today() == flight.day:
                cost._calendar_cache.set(key, overview)
        return overview
    finally:
        with _flights_lock:
            if _flights.get(key) is flight:
                del _flights[key]


def _retrieve_outcome(task: asyncio.Task) -> None:
    if not task.cancelled():
        task.exception()


async def month_overview(year: int, month: int, *, owner_user_id) -> dict:
    owner_id = require_user_id(owner_user_id, context='daily report calendar')
    key, loop, day = (owner_id, year, month), asyncio.get_running_loop(), _dt.date.today()
    with _flights_lock:
        cached = cost._calendar_cache.get(key)
        if cached is not None and cached['calendar_date'] == day:
            return cached
        flight = _flights.get(key)
        if flight is None or flight.loop is not loop or flight.day != day:
            if flight is not None:
                flight.detached = True
            flight = _Flight(loop, day)
            flight.task = loop.create_task(_compute(key, flight))
            flight.task.add_done_callback(_retrieve_outcome)
            _flights[key] = flight
    return await asyncio.shield(flight.task)


def invalidate(owner_user_id, year: int | None = None, month: int | None = None) -> None:
    owner_id = require_user_id(owner_user_id, context='daily report calendar invalidation')
    matches = lambda k: k[0] == owner_id and (year is None or k[1:] == (year, month))
    with _flights_lock:
        for key in [k for k in _flights if matches(k)]:
            _flights.pop(key).detached = True
        for key in [k for k in list(cost._calendar_cache._data) if matches(k)]:
            cost._calendar_cache.invalidate(key)
