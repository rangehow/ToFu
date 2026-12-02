"""Rust-backed error-log excerpts, signature classification, and clustering."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from datetime import datetime
import re

from lib.log import get_logger
from lib.optimizer import analyzer as _facade

from ._audit import _collect_audit_tool_error_clusters
from ._logs import _parse_app_log_ts, _rcall, _safe_tail_lines, _scan_with_spy

logger = get_logger(__name__)

_ERROR_SIGNATURES: list[tuple[str, re.Pattern]] = [
    ('PREMATURE STREAM CLOSE',   re.compile(r'PREMATURE STREAM CLOSE', re.I)),
    ('PREFIX MUTATION',          re.compile(r'PREFIX MUTATION', re.I)),
    ('run_command timed out',    re.compile(r'run_command timed out', re.I)),
    ('429 rate-limited',         re.compile(r'\b429\b.*rate.?limit', re.I)),
    ('DISCONNECTED PREMATURELY', re.compile(r'DISCONNECTED PREMATURELY', re.I)),
    ('tool handler raised',      re.compile(r'Tool handler \S+ raised', re.I)),
    ('AttributeError',           re.compile(r'AttributeError')),
    ('KeyError',                 re.compile(r'KeyError')),
    ('ConnectionError',          re.compile(r'ConnectionError|ConnectionResetError')),
    ('Timeout',                  re.compile(r'\bTimeout(Error)?\b')),
    ('Traceback',                re.compile(r'Traceback \(most recent call last\)')),
]

_DEFAULT_SAFE_TAIL_LINES = _safe_tail_lines
_DEFAULT_PARSE_APP_LOG_TS = _parse_app_log_ts


def _classify_error_signature(line: str) -> str:
    return str(_rcall('optimizer_classify_error_signature', {'line': line}))


def _scan_error_log(
    cutoff_local: datetime, *, log_lines: Sequence[str] | None,
    collect_excerpts: bool, collect_clusters: bool, max_excerpt_lines: int = 40,
) -> tuple[list[str], dict[str, dict]]:
    res = _scan_with_spy(
        'optimizer_scan_error_log',
        {
            'cutoff_local': cutoff_local.isoformat(), 'collect_excerpts': collect_excerpts,
            'collect_clusters': collect_clusters, 'max_excerpt_lines': int(max_excerpt_lines),
        },
        _facade.ERROR_LOG, log_lines, _parse_app_log_ts, _DEFAULT_PARSE_APP_LOG_TS,
        _safe_tail_lines, _DEFAULT_SAFE_TAIL_LINES, max_bytes=2 * 1024 * 1024,
    )
    clusters = res['clusters']
    for c in clusters.values():
        for key in ('first_seen', 'last_seen'):
            v = c.get(key)
            c[key] = datetime.fromisoformat(v) if isinstance(v, str) and v else None
    return res['excerpts'], clusters


def _collect_error_log_evidence(
    cutoff_local: datetime, *, log_lines: Sequence[str] | None = None, max_excerpt_lines: int = 40,
) -> tuple[list[str], dict[str, dict]]:
    return _scan_error_log(
        cutoff_local, log_lines=log_lines, collect_excerpts=True,
        collect_clusters=True, max_excerpt_lines=max_excerpt_lines,
    )


def _collect_error_log_excerpts(
    cutoff_local: datetime, max_lines: int = 40, *, log_lines: Sequence[str] | None = None,
) -> list[str]:
    return _scan_error_log(
        cutoff_local, log_lines=log_lines, collect_excerpts=True,
        collect_clusters=False, max_excerpt_lines=max_lines,
    )[0]


def _serialise_clusters(clusters: Mapping[str, dict]) -> dict[str, dict]:
    return {
        k: {
            **c,
            'first_seen': c['first_seen'].isoformat() if isinstance(c.get('first_seen'), datetime) else (c.get('first_seen') or ''),
            'last_seen': c['last_seen'].isoformat() if isinstance(c.get('last_seen'), datetime) else (c.get('last_seen') or ''),
        }
        for k, c in clusters.items()
    }


def _collect_recurring_issues(
    cutoff_local: datetime, cutoff_utc: datetime, min_count: int = 2, *,
    owner_user_id: int, allow_unowned: bool,
    audit_log_lines: Sequence[str] | None = None,
    error_log_lines: Sequence[str] | None = None,
    audit_issue_clusters: Mapping[str, dict] | None = None,
    error_issue_clusters: Mapping[str, dict] | None = None,
) -> list[dict]:
    if audit_issue_clusters is None:
        audit_issue_clusters = _collect_audit_tool_error_clusters(
            cutoff_utc, owner_user_id=owner_user_id, allow_unowned=allow_unowned, log_lines=audit_log_lines,
        )
    if allow_unowned and error_issue_clusters is None:
        _, error_issue_clusters = _scan_error_log(
            cutoff_local, log_lines=error_log_lines, collect_excerpts=False, collect_clusters=True,
        )
    return _rcall('optimizer_merge_recurring_issues', {
        'audit_clusters': _serialise_clusters(audit_issue_clusters),
        'error_clusters': _serialise_clusters(error_issue_clusters or {}),
        'allow_unowned': allow_unowned, 'min_count': int(min_count),
    })
