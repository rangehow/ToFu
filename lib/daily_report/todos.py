"""Cross-day TODO logic (normalization, fuzzy match, carryover, merge in Rust)."""

from lib.identity import require_user_id
from lib.log import get_logger

from .storage import _load_report, _save_report

logger = get_logger(__name__)


def _call(op, payload):
    from lib.knowledge._rust_bridge import call
    return call(op, payload)


def _normalize_todo_text(text):
    return _call('daily_report_normalize_todo_text', {'text': text})


def _fuzzy_todo_match(text_a, text_b, threshold=0.35):
    return _call('daily_report_fuzzy_todo_match', {
        'text_a': text_a, 'text_b': text_b, 'threshold': float(threshold),
    })


def _merge_manual_state(result, existing):
    if not existing or not isinstance(existing, dict):
        return result
    merged = _call('daily_report_merge_manual_state', {'result': result, 'existing': existing})
    if isinstance(result, dict) and isinstance(merged, dict):
        result.clear()
        result.update(merged)
    return result


def _load_yesterday(target_date, owner_id, _prev):
    yesterday = _call('daily_report_prev_date_iso', {'target_date': target_date})
    return yesterday, (_prev if _prev is not None else _load_report(yesterday, owner_user_id=owner_id))


def _get_yesterday_carryover(target_date, *, owner_user_id, _prev=None):
    owner_id = require_user_id(owner_user_id, context='daily report carryover')
    try:
        prev = _prev if _prev is not None else _load_yesterday(target_date, owner_id, None)[1]
        return _call('daily_report_yesterday_carryover', {'prev': prev}) if prev else []
    except Exception as e:
        logger.debug('[DailyReport] Carryover load failed: %s', e)
        return []


def _get_today_inherited_todos(target_date, *, owner_user_id, _prev=None):
    owner_id = require_user_id(owner_user_id, context='daily report inherited todos')
    try:
        yesterday, prev = _load_yesterday(target_date, owner_id, _prev)
        return _call('daily_report_today_inherited_todos', {'prev': prev, 'yesterday': yesterday}) if prev else []
    except Exception as e:
        logger.debug('[DailyReport] Inherited todos load failed: %s', e)
        return []


def _get_yesterday_todo_accountability(target_date, *, owner_user_id, _prev=None):
    owner_id = require_user_id(owner_user_id, context='daily report todo accountability')
    try:
        prev = _prev if _prev is not None else _load_yesterday(target_date, owner_id, None)[1]
        if not prev:
            return []
        return [(t, bool(d)) for t, d in _call('daily_report_yesterday_todo_accountability', {'prev': prev})]
    except Exception as e:
        logger.debug('[DailyReport] Todo accountability load failed: %s', e)
        return []


def _mark_yesterday_todos_done(target_date, yesterday_done, todo_status, *, owner_user_id,
                               stream_titles=None, _prev=None, _defer_save=False):
    owner_id = require_user_id(owner_user_id, context='daily report todo completion')
    yd_list, st_list = list(yesterday_done or []), list(stream_titles or [])
    if not (yd_list or st_list) or not todo_status:
        return _prev, 0
    try:
        yesterday, prev = _load_yesterday(target_date, owner_id, _prev)
        if not prev:
            return None, 0
        res = _call('daily_report_mark_yesterday_todos_done', {
            'prev': prev, 'yesterday_done': yd_list, 'stream_titles': st_list,
        })
        changed = int(res['changed'])
        if changed:
            prev.clear()
            prev.update(res['prev'])
            if not _defer_save:
                _save_report(yesterday, prev, owner_user_id=owner_id)
                logger.info('[DailyReport] Wrote back %d completed TODOs to %s', changed, yesterday)
        return prev, changed
    except Exception as e:
        logger.warning('[DailyReport] Failed to write back yesterday TODOs: %s', e)
        return _prev, 0


def _close_yesterday_remaining_todos(target_date, *, owner_user_id, _prev=None, _defer_save=False):
    owner_id = require_user_id(owner_user_id, context='daily report todo closure')
    try:
        yesterday, prev = _load_yesterday(target_date, owner_id, _prev)
        if not prev:
            return [], None, 0
        res = _call('daily_report_close_yesterday_remaining_todos', {'prev': prev, 'yesterday': yesterday})
        changed = int(res['changed'])
        if changed:
            prev.clear()
            prev.update(res['prev'])
            if not _defer_save:
                _save_report(yesterday, prev, owner_user_id=owner_id)
                logger.info('[DailyReport] Auto-closed %d remaining TODOs from %s', changed, yesterday)
        return res['unfinished'], prev, changed
    except Exception as e:
        logger.warning('[DailyReport] Failed to close yesterday remaining TODOs: %s', e)
        return [], _prev, 0
