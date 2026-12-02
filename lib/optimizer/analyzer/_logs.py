"""Rust-backed app.log / error.log tail readers and app.log signal miner."""

from __future__ import annotations

from collections.abc import Sequence
from datetime import datetime
import re

from lib.log import get_logger
from lib.optimizer import analyzer as _facade

logger = get_logger(__name__)

_APP_LOG_TS_RE = re.compile(r'^(\d{4}-\d{2}-\d{2})[ T](\d{2}:\d{2}:\d{2})')
_APP_LOG_FAST_MARKER_CHARACTER_LIMIT = 8 * 1024


def _rcall(op: str, payload: dict):
    from lib.knowledge._rust_bridge import call
    return call(op, payload)


def _safe_tail_lines(path: str, max_bytes: int = 4 * 1024 * 1024) -> list[str]:
    res = _rcall('optimizer_tail_lines', {'path': str(path), 'max_bytes': int(max_bytes)})
    if res.get('warning'):
        logger.warning('[Optimizer.analyzer] failed to tail %s: %s', path, res['warning'])
    return list(res['lines'])


def _parse_app_log_ts(line: str) -> datetime | None:
    ts = _rcall('optimizer_parse_app_log_ts', {'line': line})['ts']
    return datetime.fromisoformat(ts) if ts else None


_DEFAULT_SAFE_TAIL_LINES = _safe_tail_lines
_DEFAULT_PARSE_APP_LOG_TS = _parse_app_log_ts


def _scan_with_spy(
    op: str, payload: dict, path: str, lines: Sequence[str] | None,
    parse_fn, default_parse, tail_fn, default_tail,
    *, max_bytes: int = 4 * 1024 * 1024, allow_tail: bool = True,
) -> dict:
    track = parse_fn is not default_parse
    req = {**payload, 'track_indices': track}
    if lines is None and allow_tail and (track or tail_fn is not default_tail):
        lines = tail_fn(path) if max_bytes == 4 * 1024 * 1024 else tail_fn(path, max_bytes=max_bytes)
    req['lines' if lines is not None else 'path'] = list(lines) if lines is not None else str(path)
    res = _rcall(op, req)
    if res.pop('warning', None):
        logger.warning('[Optimizer.analyzer] failed to tail %s', path)
    parsed_indices = res.pop('parsed_indices', None)
    if track and parsed_indices is not None and lines is not None:
        for idx in parsed_indices:
            parse_fn(lines[idx])
    return res


def _collect_app_log_signals(
    cutoff_local: datetime, *, log_lines: Sequence[str] | None = None,
) -> dict:
    return _scan_with_spy(
        'optimizer_collect_app_log_signals', {'cutoff_local': cutoff_local.isoformat()},
        _facade.APP_LOG, log_lines, _parse_app_log_ts, _DEFAULT_PARSE_APP_LOG_TS,
        _safe_tail_lines, _DEFAULT_SAFE_TAIL_LINES,
    )
