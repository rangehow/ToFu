"""lib/log_clean/_detect.py — Public entrypoint (Rust-backed)."""

from __future__ import annotations

from typing import Optional

from lib.log import get_logger
from lib.log_clean._types import CleaningOp, CleaningResult
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def detect_log_noise(text: str) -> Optional[CleaningResult]:
    """Detect cleanable log noise. Returns ``None`` if savings are trivial."""
    if not isinstance(text, str) or not text:
        return None
    raw = _tail_call('log_clean.detect_log_noise', {'text': text})
    if raw is None:
        return None
    return CleaningResult(**{**raw, 'ops': [CleaningOp(**op) for op in raw['ops']]})
