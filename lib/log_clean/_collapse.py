"""lib/log_clean/_collapse.py — Pass implementations (Rust-backed)."""

from __future__ import annotations

from typing import List

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def _deduplicate_worker_blocks(lines: List[str]) -> tuple[List[str], int, int]:
    res = _tail_call('log_clean.deduplicate_worker_blocks', {'lines': list(lines)})
    return res['lines'], res['deduped'], res['worker_count']


def _collapse_progress_bars(lines: List[str]) -> tuple[List[str], int]:
    res = _tail_call('log_clean.collapse_progress_bars', {'lines': list(lines)})
    return res['lines'], res['collapsed']


def _collapse_similar_lines(lines: List[str]) -> tuple[List[str], int]:
    res = _tail_call('log_clean.collapse_similar_lines', {'lines': list(lines)})
    return res['lines'], res['collapsed']


def _collapse_blank_lines(lines: List[str]) -> List[str]:
    return _tail_call('log_clean.collapse_blank_lines', {'lines': list(lines)})
