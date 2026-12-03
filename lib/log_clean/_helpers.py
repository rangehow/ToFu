"""lib/log_clean/_helpers.py — Pure line-level helpers (Rust-backed)."""

from __future__ import annotations

from typing import List

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def _shorten_paths(line: str) -> str:
    return _tail_call('log_clean.shorten_paths', {'line': line})


def _is_tqdm_line(line: str) -> bool:
    return _tail_call('log_clean.is_tqdm_line', {'line': line})


def _extract_tqdm_pct(line: str) -> int:
    return _tail_call('log_clean.extract_tqdm_pct', {'line': line})


def _extract_device_ids(lines: List[str]) -> List[int]:
    return _tail_call('log_clean.extract_device_ids', {'lines': list(lines)})


def _format_device_range(ids: List[int]) -> str:
    return _tail_call('log_clean.format_device_range', {'ids': list(ids)})


def _describe_numbered_variants(ids: List[int]) -> str:
    return _tail_call('log_clean.describe_numbered_variants', {'ids': list(ids)})


def _fingerprint(line: str) -> str:
    return _tail_call('log_clean.fingerprint', {'line': line})
