"""Rust-backed audit.log parsing and single-pass projections."""

from __future__ import annotations

from collections.abc import Sequence
from datetime import datetime

from lib.log import get_logger
from lib.optimizer import analyzer as _facade

from ._logs import _rcall, _safe_tail_lines, _scan_with_spy

logger = get_logger(__name__)


def _entry_matches_owner(entry: dict, *, owner_user_id: int, allow_unowned: bool) -> bool:
    return bool(_rcall('optimizer_entry_matches_owner', {
        'entry': entry, 'owner_user_id': owner_user_id, 'allow_unowned': allow_unowned,
    }))


def _parse_audit_line(line: str) -> dict | None:
    return _rcall('optimizer_parse_audit_line', {'line': line})['entry'] if isinstance(line, str) else None


def _audit_ts_aware(entry: dict) -> datetime | None:
    ts = _rcall('optimizer_audit_ts_aware', {'entry': entry})['ts']
    return datetime.fromisoformat(ts) if ts else None


_DEFAULT_SAFE_TAIL_LINES = _safe_tail_lines
_DEFAULT_PARSE_AUDIT_LINE = _parse_audit_line


def _scan_audit_log(
    cutoff_utc: datetime, *, owner_user_id: int, allow_unowned: bool,
    log_lines: Sequence[str] | None, collect_events: bool,
    collect_model_switches: bool, collect_tool_errors: bool,
) -> dict:
    res = _scan_with_spy(
        'optimizer_scan_audit_log',
        {
            'cutoff_utc': cutoff_utc.isoformat(), 'owner_user_id': owner_user_id,
            'allow_unowned': allow_unowned, 'collect_events': collect_events,
            'collect_model_switches': collect_model_switches,
            'collect_tool_errors': collect_tool_errors,
        },
        _facade.AUDIT_LOG_FILE, log_lines, _parse_audit_line, _DEFAULT_PARSE_AUDIT_LINE,
        _safe_tail_lines, _DEFAULT_SAFE_TAIL_LINES,
    )
    for cluster in res.get('tool_error_clusters', {}).values():
        for key in ('first_seen', 'last_seen'):
            if isinstance(cluster.get(key), str) and cluster[key]:
                cluster[key] = datetime.fromisoformat(cluster[key])
    return res


def _collect_audit_log_evidence(
    cutoff_utc: datetime, *, owner_user_id: int, allow_unowned: bool,
    log_lines: Sequence[str] | None = None,
) -> dict:
    return _scan_audit_log(
        cutoff_utc, owner_user_id=owner_user_id, allow_unowned=allow_unowned,
        log_lines=log_lines, collect_events=True, collect_model_switches=True, collect_tool_errors=True,
    )


def _collect_audit_tool_error_clusters(
    cutoff_utc: datetime, *, owner_user_id: int, allow_unowned: bool,
    log_lines: Sequence[str] | None = None,
) -> dict[str, dict]:
    return _scan_audit_log(
        cutoff_utc, owner_user_id=owner_user_id, allow_unowned=allow_unowned,
        log_lines=log_lines, collect_events=False, collect_model_switches=False, collect_tool_errors=True,
    )['tool_error_clusters']


def _collect_audit_events(
    cutoff_utc: datetime, *, owner_user_id: int, allow_unowned: bool,
    log_lines: Sequence[str] | None = None,
) -> tuple[dict[str, int], list[dict]]:
    ev = _scan_audit_log(
        cutoff_utc, owner_user_id=owner_user_id, allow_unowned=allow_unowned,
        log_lines=log_lines, collect_events=True, collect_model_switches=False, collect_tool_errors=False,
    )
    return ev['audit_event_counts'], ev['optimizer_events']


def _collect_audit_secondary(
    cutoff_utc: datetime, *, owner_user_id: int, allow_unowned: bool,
    log_lines: Sequence[str] | None = None,
) -> dict:
    ev = _scan_audit_log(
        cutoff_utc, owner_user_id=owner_user_id, allow_unowned=allow_unowned,
        log_lines=log_lines, collect_events=False, collect_model_switches=True, collect_tool_errors=False,
    )
    return {'model_switch_events': ev['model_switch_events']}
