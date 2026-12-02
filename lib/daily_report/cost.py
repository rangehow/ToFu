"""Server-side cost calculation for the daily-report calendar (folded in Rust)."""

import datetime as _dt
import threading
import time
import uuid

from lib.cost import compute_cost
from lib.identity import require_user_id
from lib.log import get_logger
from lib.ttl_cache import TTLCache

logger = get_logger(__name__)

_CALENDAR_CACHE_TTL = 30
_CALENDAR_CACHE_SIZE = 256
_calendar_cache = TTLCache(ttl=_CALENDAR_CACHE_TTL, max_size=_CALENDAR_CACHE_SIZE, name='daily_report_calendar')

_LEGACY_PRESET_TO_MODEL = {
    'qwen': 'qwen3.5-plus', 'low': 'qwen3.5-plus',
    'gemini': 'gemini-3-flash-preview', 'gemini_flash': 'gemini-3-flash-preview',
    'minimax': 'MiniMax-M2.7', 'doubao': 'Doubao-Seed-2.0-pro',
    'opus': 'aws.claude-opus-4.7', 'medium': 'aws.claude-opus-4.7',
    'high': 'aws.claude-opus-4.7', 'xhigh': 'aws.claude-opus-4.7', 'max': 'aws.claude-opus-4.7',
}

_TITLE_FALLBACK_CHARACTERS = 30
_COST_CANDIDATE_LIMIT = 10_000
_TC_QUOTE_KEYS = (
    'inputTokens', 'outputTokens', 'cacheReadTokens', 'cacheWriteTokens', 'cacheWrite1hTokens',
    'inputCostCny', 'outputCostCny', 'cacheReadCostCny', 'cacheWriteCostCny', 'pricingSource',
)


def _call(op, payload, **kwargs):
    from lib.knowledge._rust_bridge import call
    return call(op, payload, **kwargs)


def _pack_projections(projections):
    return [{'metadata': p.metadata, 'message_count': p.message_count,
             'title_fallback': p.title_fallback, 'turns': p.turns} for p in projections]


def _local_day_bounds(ms_start, ms_end):
    if ms_end <= ms_start or ms_start < 0 or (ms_end - ms_start) > 400 * 86_400_000:
        return None, None
    start_date = _dt.datetime.fromtimestamp(ms_start / 1000).date()
    boundaries, dates = [ms_start], [[start_date.year, start_date.month, start_date.day]]
    cursor = start_date + _dt.timedelta(days=1)
    while (boundary := int(_dt.datetime.combine(cursor, _dt.time.min).timestamp() * 1000)) < ms_end:
        boundaries.append(boundary)
        dates.append([cursor.year, cursor.month, cursor.day])
        cursor += _dt.timedelta(days=1)
    boundaries.append(ms_end)
    return boundaries, dates


def _qwen_cny(tokens, tok_type, model_id=''):
    from lib import QWEN_PRICING_CNY
    return float(_call('daily_report_qwen_cny', {
        'tokens': float(tokens), 'tok_type': tok_type, 'model_id': model_id, 'pricing': QWEN_PRICING_CNY,
    }))


def _calc_msg_cost_cny(usage, model_or_preset='', provider_id='', at=None):
    return float((_calc_msg_cost(usage, model_or_preset, provider_id, at) or {}).get('costCny') or 0.0)


def _calc_msg_cost(usage, model_or_preset='', provider_id='', at=None, *, unrounded_cny_components=False):
    model_id = _LEGACY_PRESET_TO_MODEL.get(model_or_preset or '', model_or_preset or '')
    return compute_cost(usage, model_id=model_id, provider_id=provider_id or None, at=at,
                        unrounded_cny_components=unrounded_cny_components)


def _usage_rows_from_projections(projections):
    yield from _call('daily_report_usage_rows_from_projections', {'projections': _pack_projections(projections)})


def _scan_costs_in_range(ms_start, ms_end, year=None, month=None, *, owner_user_id,
                         token_costs=None, unsettled_days=None):
    owner_id = require_user_id(owner_user_id, context='daily report cost scan')
    from lib.conversations.repository import scan_conversation_turn_usage
    candidate_limit = _COST_CANDIDATE_LIMIT
    candidate_count, projections = scan_conversation_turn_usage(
        user_id=owner_id, updated_at_gte=ms_start, created_at_lt=ms_end,
        timestamp_gte=ms_start, timestamp_lt=ms_end, limit=candidate_limit,
        title_fallback_characters=_TITLE_FALLBACK_CHARACTERS,
    )
    if token_costs is not None:
        token_costs.partial = candidate_count >= candidate_limit
    if unsettled_days is not None and candidate_count >= candidate_limit:
        unsettled_days.update(range(1, 32))
    return _fold_costs(projections, ms_start, ms_end, year, month,
                       token_costs=token_costs, unsettled_days=unsettled_days)


def _fold_costs(projections, ms_start, ms_end, year, month, *, token_costs=None, unsettled_days=None):
    packed = _pack_projections(projections)
    if not packed or ms_end <= ms_start:
        return {}
    from lib.knowledge._rust_bridge import call, daemon_generation, queue_drop
    boundaries, dates = _local_day_bounds(ms_start, ms_end)
    prep = call('daily_report_fold_costs_prepare', {
        'projections': packed, 'ms_start': ms_start, 'ms_end': ms_end,
        'year': year, 'month': month, 'day_boundaries': boundaries, 'day_dates': dates,
        'token_costs': token_costs._state() if token_costs is not None else None,
    })
    if prep['done']:
        res = prep['result']
    else:
        handle, gen, finished = prep['handle'], daemon_generation(), False
        try:
            if token_costs is not None:
                quotes = [[idx, ({k: q[k] for k in _TC_QUOTE_KEYS if k in q} if (
                    q := _calc_msg_cost(u, m, p, at=at, unrounded_cny_components=True)) else None)]
                    for idx, u, m, p, at in prep['legacy_items']]
            else:
                quotes = [[idx, [float(((q := _calc_msg_cost(u, m, p, at=at)) or {}).get('costCny') or 0.0), bool(q)]]
                          for idx, u, m, p, at in prep['legacy_items']]
            res = call('daily_report_fold_costs_finish', {'handle': handle, 'legacy_quotes': quotes})
            finished = True
        finally:
            if not finished:
                queue_drop('daily_report_fold_costs_drop', {'handle': handle}, generation=gen)
    if token_costs is not None and res.get('token_costs') is not None:
        token_costs._apply_state(res['token_costs'])
    if unsettled_days is not None:
        unsettled_days.update(res['unsettled_days'])
    return {int(d): v for d, v in res['days']}


class _LiveDayCosts:
    """One reconstructible projection and price fold per owner, replaced on rollover."""

    def __init__(self):
        self.lock, self.snapshot, self.revision, self.result = threading.Lock(), None, None, None

    def read(self, day, *, owner_user_id):
        from lib.conversations.usage_snapshot import reconcile_day_usage
        from lib.pricing import pricing_revision
        from .token_costs import DayTokenCosts

        start = _dt.datetime.combine(day, _dt.time.min)
        start_ms = int(start.timestamp() * 1000)
        end_ms = int((start + _dt.timedelta(days=1)).timestamp() * 1000)
        with self.lock:
            snapshot = reconcile_day_usage(
                owner_user_id=owner_user_id, start_ms=start_ms, end_ms=end_ms,
                limit=_COST_CANDIDATE_LIMIT, title_characters=_TITLE_FALLBACK_CHARACTERS, previous=self.snapshot)
            revision = pricing_revision()
            if snapshot is self.snapshot and revision == self.revision:
                return self.result
            tc = DayTokenCosts()
            tc.partial = snapshot.candidate_count >= _COST_CANDIDATE_LIMIT
            day_data = _fold_costs(
                snapshot.projections, start_ms, end_ms, day.year, day.month, token_costs=tc,
            ).get(day.day, {'conversations': {}})
            summary = tc.finish(day)
            result = {**day_data, 'cost': summary['total_cny'], 'token_costs': summary}
            if summary['partial']:
                result['partial'] = True
            self.snapshot, self.revision, self.result = snapshot, revision, result
            return result


_live_day_cache = TTLCache(ttl=0, max_size=_CALENDAR_CACHE_SIZE, name='daily_report_live_usage')


def _get_live_day_costs(day, *, owner_user_id):
    return _live_day_cache.get_or_compute(owner_user_id, _LiveDayCosts).read(day, owner_user_id=owner_user_id)


def _load_cached_day_costs(year, month, *, owner_user_id):
    owner_id = require_user_id(owner_user_id, context='daily report cached costs')
    try:
        from lib.storage import get_storage_client
        rows = get_storage_client().query('daily_cost.month', {'user_id': owner_id, 'year': year, 'month': month})
    except Exception as e:
        logger.warning('[DailyReport] Load cached costs %d-%02d failed: %s', year, month, e)
        return {}
    return {int(d): v for d, v in _call('daily_report_parse_cached_day_costs', {'rows': rows})}


def _persist_day_cost(date_str, day_data, *, owner_user_id):
    owner_id = require_user_id(owner_user_id, context='daily report cost persistence')
    try:
        from lib.storage import get_storage_client
        get_storage_client(write=True).command('daily_cost.upsert', {
            'user_id': owner_id, 'date': date_str, 'cost': float(day_data.get('cost', 0.0)),
            'conversations': day_data.get('conversations', {}), 'computed_at': int(time.time() * 1000),
        }, f'daily-cost-upsert:{uuid.uuid4().hex}')
    except Exception as e:
        logger.warning('[DailyReport] Persist day cost %s failed: %s', date_str, e)


def invalidate_day_cost_cache(date_str=None, *, owner_user_id):
    owner_id = require_user_id(owner_user_id, context='daily report cost invalidation')
    try:
        from lib.storage import get_storage_client
        payload = {'user_id': owner_id, **({'date': date_str} if date_str is not None else {})}
        get_storage_client(write=True).command(
            'daily_cost.delete', payload, f'daily-cost-delete:{uuid.uuid4().hex}')
        if date_str is None or date_str == _dt.date.today().isoformat():
            _live_day_cache.invalidate(owner_id)
        from .calendar_overview import invalidate as invalidate_calendar
        invalidate_calendar(owner_id)
    except Exception as e:
        logger.warning('[DailyReport] invalidate_day_cost_cache(%s) failed: %s', date_str, e)


def _cost_days_for_messages(messages, conv_start=0, conv_end=0):
    if not isinstance(messages, list):
        return set()
    ts_list = _call('daily_report_cost_timestamps_for_messages', {
        'messages': messages, 'conv_start': conv_start, 'conv_end': conv_end,
    }, sanitize=True, nonjson_as_null=True)
    return {f'{d.year:04d}-{d.month:02d}-{d.day:02d}' for d in (_dt.datetime.fromtimestamp(t / 1000) for t in ts_list)}


def _persisted_cost_dates(date_strs, *, owner_user_id):
    owner_id = require_user_id(owner_user_id, context='daily report persisted costs')
    dates = [d for d in date_strs if d]
    if not dates:
        return set()
    try:
        from lib.storage import get_storage_client
        return set(get_storage_client().query('daily_cost.persisted_dates', {'user_id': owner_id, 'dates': dates})['dates'])
    except Exception as e:
        logger.warning('[DailyReport] Persisted-date lookup failed: %s', e)
        return set()


def _should_pin_day(date_str, today_str, persisted_dates):
    return bool(_call('daily_report_should_pin_day', {
        'date_str': date_str or '', 'today_str': today_str or '', 'persisted_dates': list(persisted_dates),
    }))


def invalidate_cost_cache_for_messages(messages, conv_start=0, conv_end=0, *, owner_user_id):
    owner_id = require_user_id(owner_user_id, context='daily report scoped cost invalidation')
    day_strs = _cost_days_for_messages(messages, conv_start, conv_end)
    if not day_strs:
        return set()
    today_str = _dt.date.today().isoformat()
    past_days = {d for d in day_strs if d < today_str}
    persisted = _persisted_cost_dates(past_days, owner_user_id=owner_id) if past_days else set()
    to_invalidate = day_strs - {d for d in day_strs if _should_pin_day(d, today_str, persisted)}
    for date_str in to_invalidate:
        invalidate_day_cost_cache(date_str, owner_user_id=owner_id)
    return to_invalidate


def _get_monthly_costs(year, month, *, owner_user_id):
    owner_id = require_user_id(owner_user_id, context='daily report monthly costs')
    t0, today = time.monotonic(), _dt.date.today()
    cached_days = _load_cached_day_costs(year, month, owner_user_id=owner_id)
    plan = _call('daily_report_plan_monthly_past_days', {
        'year': year, 'month': month, 'today': today.isoformat(), 'cached_day_nums': list(cached_days),
    })
    missing_days, scanned, unsettled_days = plan['missing_days'], {}, set()
    if missing_days:
        ms_start = int(_dt.datetime.combine(_dt.date.fromisoformat(plan['range_start']), _dt.time.min).timestamp() * 1000)
        ms_end = int(_dt.datetime.combine(_dt.date.fromisoformat(plan['range_end']), _dt.time.min).timestamp() * 1000)
        scanned = _scan_costs_in_range(ms_start, ms_end, year, month, owner_user_id=owner_id, unsettled_days=unsettled_days)
    merged = _call('daily_report_merge_monthly_costs', {
        'year': year, 'month': month,
        'cached_days': {str(k): v for k, v in cached_days.items()},
        'missing_days': missing_days, 'scanned_days': {str(k): v for k, v in scanned.items()},
        'unsettled_days': list(unsettled_days),
    })
    for date_str, day_data in merged['to_persist']:
        _persist_day_cost(date_str, day_data, owner_user_id=owner_id)
    days = {int(d): v for d, v in merged['days']}
    today_cost = None
    if plan['is_current_month']:
        days[plan['today_day']] = _get_live_day_costs(today, owner_user_id=owner_id)
        today_cost = days[plan['today_day']]['cost'] or None
    logger.info('[DailyReport] Monthly costs %d-%02d: %d days with costs, ¥%.2f total '
                '(%d cache hits, %d live-computed past days, today=%s) in %.2fs',
                year, month, len(days), sum(d['cost'] for d in days.values()), len(cached_days),
                len(missing_days), f'¥{today_cost:.2f}' if today_cost is not None else 'n/a', time.monotonic() - t0)
    return days
