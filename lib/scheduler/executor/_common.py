"""lib/scheduler/executor/_common.py — Shared helpers for scheduler tool execution."""

from __future__ import annotations

import math

from lib.log import get_logger
from lib.scheduler._rust_bridge import call as _rust_call

logger = get_logger(__name__)


def _json_safe_raw(raw):
    if raw is None or isinstance(raw, (bool, int, str)):
        return raw
    if isinstance(raw, float):
        return raw if math.isfinite(raw) else repr(raw)
    return repr(raw)


def _coerce_int_arg(name, raw, default):
    """Coerce an LLM-supplied tool arg to int via Rust, logging any fallback."""
    res = _rust_call('executor.coerce_int_arg', {
        'name': str(name),
        'raw': _json_safe_raw(raw),
        'default': int(default),
    })
    if res.get('warning'):
        logger.warning('%s', res['warning'])
    return int(res['value'])
