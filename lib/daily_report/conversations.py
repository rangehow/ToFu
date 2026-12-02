"""Conversation extraction + LLM-driven analysis (digest & post-processing in Rust)."""

import datetime as _dt
import time

from lib.identity import require_user_id
from lib.log import get_logger

from .llm import _run_llm_analysis
from .storage import _load_report, _update_report
from .todos import (
    _close_yesterday_remaining_todos,
    _get_yesterday_carryover,
    _get_yesterday_todo_accountability,
    _mark_yesterday_todos_done,
    _merge_manual_state,
)

logger = get_logger(__name__)


def _call(op, payload, **kwargs):
    from lib.knowledge._rust_bridge import call
    return call(op, payload, **kwargs)


def _safe_int_ts(value, fallback=0):
    if value is None:
        return fallback
    return int(_call('daily_report_safe_int_ts', {'value': value, 'fallback': fallback},
                     sanitize=True, nonjson_as_null=True))


def _render_transcript_turns(turns, *, total_turn_count=None):
    return _call('daily_report_render_transcript_turns', {
        'turns': turns, 'total_turn_count': total_turn_count,
    })


def _build_transcript_from_messages(msgs, day_start_ms, day_end_ms):
    res = _call('daily_report_collect_transcript_turns', {
        'msgs': msgs, 'day_start_ms': day_start_ms, 'day_end_ms': day_end_ms,
    })
    return _render_transcript_turns(res['turns'], total_turn_count=res['total_turn_count'])


def _summarize_messages_for_day(
    messages, day_start_ms: int, day_end_ms: int, fallback_timestamp_ms: int,
) -> tuple[bool, int, set[str], str]:
    res = _call('daily_report_summarize_messages_for_day', {
        'messages': messages, 'day_start_ms': day_start_ms,
        'day_end_ms': day_end_ms, 'fallback_timestamp_ms': fallback_timestamp_ms,
    })
    return bool(res['has_activity']), int(res['rounds']), set(res['tools_used']), str(res['transcript'])


def _day_bounds_ms(date_str):
    dt = _dt.date.fromisoformat(date_str)
    start = int(_dt.datetime.combine(dt, _dt.time.min).timestamp() * 1000)
    end = int(_dt.datetime.combine(dt + _dt.timedelta(days=1), _dt.time.min).timestamp() * 1000)
    return dt, start, end


def _local_day_intervals(ms_start: int, ms_end: int) -> tuple[list[int], list[int]]:
    if ms_end <= ms_start:
        return [], []
    start_date = _dt.datetime.fromtimestamp(ms_start / 1000).date()
    boundaries, day_numbers = [ms_start], [start_date.day]
    cursor = start_date + _dt.timedelta(days=1)
    while (boundary := int(_dt.datetime.combine(cursor, _dt.time.min).timestamp() * 1000)) < ms_end:
        boundaries.append(boundary)
        day_numbers.append(cursor.day)
        cursor += _dt.timedelta(days=1)
    boundaries.append(ms_end)
    return boundaries, day_numbers


def _activity_counts_for_range(ms_start, ms_end, *, owner_user_id,
                               bound_created_end=True) -> dict[int, int]:
    owner_id = require_user_id(owner_user_id, context='daily report activity scan')
    boundaries, day_numbers = _local_day_intervals(ms_start, ms_end)
    if not boundaries:
        return {}
    try:
        from lib.conversations.repository import count_conversation_activity_intervals
        _, interval_counts = count_conversation_activity_intervals(
            user_id=owner_id, updated_at_gte=ms_start, day_boundaries_ms=boundaries,
            created_at_lt=ms_end if bound_created_end else None, limit=10_000,
        )
    except Exception as e:
        logger.error('[DailyReport] activity authority read failed range=[%d,%d): %s',
                     ms_start, ms_end, e, exc_info=True)
        return {}
    counts: dict[int, int] = {}
    for day_num, count in zip(day_numbers, interval_counts):
        if count:
            counts[day_num] = counts.get(day_num, 0) + count
    return counts


def _extract_convs_for_date(date_str, progress_cb=None, *, owner_user_id):
    owner_id = require_user_id(owner_user_id, context='daily report conversation extraction')
    t0 = time.monotonic()
    try:
        _, day_start_ms, day_end_ms = _day_bounds_ms(date_str)
    except ValueError:
        logger.warning('[DailyReport] Invalid date for backfill: %s', date_str)
        return []

    from lib.conversations.repository import scan_conversations_bounded
    candidate_count, rows = scan_conversations_bounded(
        user_id=owner_id, updated_at_gte=day_start_ms, created_at_lt=day_end_ms,
        limit=10_000, settings_keys=[], oversized_messages_since_ms=day_start_ms,
    )
    digests, scanned_count = [], 0
    for row_idx, r in enumerate(rows):
        scanned_count += 1
        if progress_cb and row_idx % 50 == 0:
            progress_cb(row_idx, candidate_count)
        msgs = r.messages
        if not isinstance(msgs, list) or not msgs:
            continue
        fallback_ms = _safe_int_ts(r.get('updated_at') or r.get('created_at') or 0)
        has_activity, rounds, tools_used, transcript = _summarize_messages_for_day(
            msgs, day_start_ms, day_end_ms, fallback_ms)
        if not has_activity or (not transcript and rounds == 0):
            continue
        digests.append({
            'id': str(r.get('id') or ''), 'title': r.get('title') or '',
            'transcript': transcript, 'toolsUsed': list(tools_used)[:10],
            'rounds': max(rounds, 1), 'model': '',
        })
    logger.info('[DailyReport] Backfill %s: found %d conversations with activity '
                '(scanned %d total in %.1fs)',
                date_str, len(digests), scanned_count, time.monotonic() - t0)
    return digests


def _count_convs_for_date(date_str, *, owner_user_id):
    try:
        dt, day_start_ms, day_end_ms = _day_bounds_ms(date_str)
    except ValueError as e:
        logger.debug('[DailyReport] Invalid date_str %r: %s', date_str, e)
        return 0
    return _activity_counts_for_range(
        day_start_ms, day_end_ms, owner_user_id=owner_user_id, bound_created_end=False,
    ).get(dt.day, 0)


def _apply_manual_state(result, target_date, owner_id):
    try:
        existing = _load_report(target_date, owner_user_id=owner_id)
        if existing:
            _merge_manual_state(result, existing)
    except Exception as e:
        logger.warning('[DailyReport] Manual-state merge failed for %s: %s', target_date, e)


def _analyse_conversations(convs, target_date, *, owner_user_id, preserve_manual=True):
    owner_id = require_user_id(owner_user_id, context='daily report conversation analysis')
    t0 = time.monotonic()
    try:
        _yday = _call('daily_report_prev_date_iso', {'target_date': target_date})
        _yday_report = _load_report(_yday, owner_user_id=owner_id)
    except (ValueError, TypeError) as e:
        logger.debug('[DailyReport] Yesterday date resolve failed for %s: %s', target_date, e)
        _yday, _yday_report = None, None

    carryover = _get_yesterday_carryover(target_date, owner_user_id=owner_id, _prev=_yday_report)
    if not convs:
        logger.info('[DailyReport] No conversations to analyse for %s', target_date)
        empty_result = _call('daily_report_build_empty_analysis', {
            'carryover': carryover, 'stats': {'totalConversations': 0, 'totalMessages': 0},
        })
        if preserve_manual:
            _apply_manual_state(empty_result, target_date, owner_id)
        return empty_result

    todo_status = _get_yesterday_todo_accountability(
        target_date, owner_user_id=owner_id, _prev=_yday_report)
    built = _call('daily_report_build_analysis_prompt', {
        'convs': convs, 'target_date': target_date,
        'carryover': carryover, 'todo_status': [[t, bool(d)] for t, d in todo_status],
    })
    norm_convs, user_prompt, stats = built['convs'], built['user_prompt'], built['stats']
    logger.info('[DailyReport] Calling LLM for %s (%d convs, %d carryover, ~%d chars)',
                target_date, len(norm_convs), len(carryover), len(user_prompt))

    raw_streams, raw_tomorrow, raw_yesterday_done, error_msg = _run_llm_analysis(
        user_prompt, len(norm_convs), owner_user_id=owner_user_id)

    hints = _call('daily_report_extract_stream_hints', {'raw_streams': raw_streams})
    unfinished = []
    if _yday:
        outcome = {'mark_changed': 0, 'close_changed': 0}

        def _finalize_yesterday(latest):
            if not latest:
                return None
            latest, outcome['mark_changed'] = _mark_yesterday_todos_done(
                target_date, raw_yesterday_done, todo_status, owner_user_id=owner_id,
                stream_titles=hints, _prev=latest, _defer_save=True)
            outcome['unfinished'], latest, outcome['close_changed'] = _close_yesterday_remaining_todos(
                target_date, owner_user_id=owner_id, _prev=latest, _defer_save=True)
            return latest if (outcome['mark_changed'] or outcome['close_changed']) else None

        try:
            _update_report(_yday, _finalize_yesterday, owner_user_id=owner_id)
            unfinished = outcome.get('unfinished', [])
        except Exception as e:
            logger.warning('[DailyReport] Coalesced yesterday save failed for %s: %s', _yday, e)

    post = _call('daily_report_postprocess_analysis', {
        'convs': norm_convs, 'raw_streams': raw_streams, 'raw_tomorrow': raw_tomorrow,
        'carryover': carryover, 'unfinished': unfinished, 'stats': stats, 'error_msg': error_msg,
    })
    result, counts = post['result'], post['counts']
    logger.info('[DailyReport] Analysis %s completed in %.1fs: %d convs → '
                '%d streams (done=%d ip=%d blk=%d), %d tomorrow items',
                target_date, time.monotonic() - t0, len(norm_convs), len(result['streams']),
                counts['done'], counts['in_progress'], counts['blocked'], len(result['tomorrow']))
    if preserve_manual:
        _apply_manual_state(result, target_date, owner_id)
    return result
