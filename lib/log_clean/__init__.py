"""lib/log_clean — Pure-function log noise detection (facade package)."""

from __future__ import annotations

from lib.log import get_logger
from lib.log_clean import _patterns as _patterns_mod
from lib.log_clean._collapse import (
    _collapse_blank_lines,
    _collapse_progress_bars,
    _collapse_similar_lines,
    _deduplicate_worker_blocks,
)
from lib.log_clean._detect import detect_log_noise
from lib.log_clean._helpers import (
    _extract_device_ids,
    _extract_tqdm_pct,
    _fingerprint,
    _format_device_range,
    _is_tqdm_line,
    _shorten_paths,
)
from lib.log_clean._types import CleaningOp, CleaningResult

logger = get_logger(__name__)

__all__ = ['detect_log_noise', 'CleaningResult', 'CleaningOp']


def __getattr__(name: str):
    return getattr(_patterns_mod, name)
