"""Rust-backed prior-action post-apply metrics."""

from __future__ import annotations

from collections.abc import Sequence
from datetime import datetime

from lib.log import get_logger
from lib.optimizer import analyzer as _facade

from ._logs import _parse_app_log_ts, _safe_tail_lines, _scan_with_spy

logger = get_logger(__name__)
_DEFAULT_SAFE_TAIL_LINES = _safe_tail_lines
_DEFAULT_PARSE_APP_LOG_TS = _parse_app_log_ts


def _summarize_block_search_log_metrics(
    domains: Sequence[str], cutoff_local: datetime, *, log_lines: Sequence[str] | None = None,
) -> tuple[dict[str, int], int]:
    res = _scan_with_spy(
        'optimizer_summarize_block_search_log_metrics',
        {'domains': list(domains), 'cutoff_local': cutoff_local.isoformat()},
        _facade.APP_LOG, log_lines, _parse_app_log_ts, _DEFAULT_PARSE_APP_LOG_TS,
        _safe_tail_lines, _DEFAULT_SAFE_TAIL_LINES,
    )
    return dict(res['domain_counts']), int(res['tool_failure_count'])


def _compute_post_apply_metrics(
    cutoff_local: datetime, *, owner_user_id: int,
    allow_unowned_observability: bool, app_log_lines: Sequence[str] | None = None,
) -> list[dict]:
    try:
        actions = _facade.storage.list_applied_actions(
            owner_user_id=owner_user_id, include_reverted=True, limit=100,
        )
    except Exception as e:
        logger.warning('[Optimizer.analyzer] could not list prior actions: %s', e)
        return []

    needs_logs = allow_unowned_observability and any(
        r.get('p_action_type') == 'block_search_domain' for r in actions
    )
    res = _scan_with_spy(
        'optimizer_compute_post_apply_metrics',
        {
            'actions': actions, 'cutoff_local': cutoff_local.isoformat(),
            'allow_unowned_observability': allow_unowned_observability,
        },
        _facade.APP_LOG, app_log_lines, _parse_app_log_ts, _DEFAULT_PARSE_APP_LOG_TS,
        _safe_tail_lines, _DEFAULT_SAFE_TAIL_LINES, allow_tail=needs_logs,
    )
    for log_id, metric in res['pending_writes']:
        try:
            _facade.storage.record_outcome_metric(log_id, metric, owner_user_id=owner_user_id)
        except Exception as e:
            logger.warning('[Optimizer.analyzer] record_outcome_metric failed for %s: %s', log_id, e)
    return res['summaries']
