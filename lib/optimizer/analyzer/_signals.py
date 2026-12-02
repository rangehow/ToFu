"""Rust-backed DB-signal analyzers and app.log tool-error counter."""

from __future__ import annotations

from datetime import datetime

from lib.log import get_logger
from lib.optimizer import analyzer as _facade

from ._logs import _parse_app_log_ts, _rcall, _safe_tail_lines, _scan_with_spy

logger = get_logger(__name__)
_DEFAULT_SAFE_TAIL_LINES = _safe_tail_lines
_DEFAULT_PARSE_APP_LOG_TS = _parse_app_log_ts


def _collect_scheduler_signals(*, owner_user_id: int) -> dict:
    try:
        from lib.storage import get_storage_client
        rows = get_storage_client().query('scheduler.task.list', {
            'user_id': owner_user_id, 'limit': 1000, 'enabled_only': False,
        }) or []
    except Exception as e:
        logger.warning('[Optimizer.analyzer] scheduler scan skipped: %s', e)
        return {'failing_scheduled_tasks': [], 'idle_proactive_tasks': []}
    return _rcall('optimizer_analyze_scheduler_signals', {'rows': [dict(r) for r in rows]})


def _collect_cost_outliers(*, owner_user_id: int) -> dict:
    try:
        from lib.storage import get_storage_client
        row = get_storage_client().query('daily_cost.latest', {'user_id': owner_user_id})
    except Exception as e:
        logger.debug('[Optimizer.analyzer] cost cache scan skipped: %s', e)
        return {'top_cost_conversations': []}
    return _rcall('optimizer_analyze_cost_outliers', {'row': row})


def _collect_conversation_tool_distribution(cutoff_local: datetime, *, owner_user_id: int) -> dict:
    try:
        updated_ms = int(cutoff_local.timestamp() * 1000)
        from lib.conversations.repository import scan_conversations_bounded
        _, rows = scan_conversations_bounded(
            user_id=owner_user_id, updated_at_gte=updated_ms, limit=200,
            settings_keys=[], oversized_messages_since_ms=updated_ms,
        )
        message_lists = [
            (r.get('messages') if isinstance(r, dict) else r.messages) for r in rows if r is not None
        ]
    except Exception as e:
        logger.warning('[Optimizer.analyzer] conversation scan failed: %s', e)
        raise
    return _rcall('optimizer_aggregate_conversation_tools', {'message_lists': message_lists})


def _count_tool_errors(cutoff_local: datetime) -> int:
    res = _scan_with_spy(
        'optimizer_count_tool_errors', {'cutoff_local': cutoff_local.isoformat()},
        _facade.APP_LOG, None, _parse_app_log_ts, _DEFAULT_PARSE_APP_LOG_TS,
        _safe_tail_lines, _DEFAULT_SAFE_TAIL_LINES,
    )
    return int(res['total'])
