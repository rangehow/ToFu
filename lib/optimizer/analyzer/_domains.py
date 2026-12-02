"""Rust-backed domain helpers, daily-report snippets, and IRRELEVANT counter."""

from __future__ import annotations

from datetime import datetime
import re

from lib.config_dir import config_path as _config_path
from lib.identity import require_user_id
from lib.log import get_logger
from lib.optimizer import analyzer as _facade

from ._logs import _parse_app_log_ts, _rcall, _safe_tail_lines, _scan_with_spy

logger = get_logger(__name__)
_URL_DOMAIN_RE = re.compile(r'https?://([^/\s]+)', re.IGNORECASE)
_DEFAULT_SAFE_TAIL_LINES = _safe_tail_lines
_DEFAULT_PARSE_APP_LOG_TS = _parse_app_log_ts


def _domain_of(url: str) -> str:
    return str(_rcall('optimizer_domain_of', {'url': url or ''}))


def _collect_daily_report_snippets(days: int = 7, *, owner_user_id: int) -> list[dict]:
    owner_id = require_user_id(owner_user_id, context='optimizer daily reports')
    return _rcall('optimizer_collect_daily_report_snippets', {
        'reports_dir': str(_config_path('daily_reports', str(owner_id))), 'days': int(days),
    })


def _count_irrelevant_dropped_for_domain(domain: str, cutoff_local: datetime) -> int:
    if not domain:
        return 0
    res = _scan_with_spy(
        'optimizer_count_irrelevant_dropped_for_domain',
        {'domain': domain, 'cutoff_local': cutoff_local.isoformat()},
        _facade.APP_LOG, None, _parse_app_log_ts, _DEFAULT_PARSE_APP_LOG_TS,
        _safe_tail_lines, _DEFAULT_SAFE_TAIL_LINES,
    )
    return int(res['count'])
