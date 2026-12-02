"""lib/log_clean/_patterns.py — Rust-backed pattern specification accessor."""

from __future__ import annotations

import re

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)
_CACHE: dict[str, object] = {}


def _load() -> dict[str, object]:
    if not _CACHE:
        s = _tail_call('log_clean.pattern_specs')
        _CACHE.update({
            '_LOG_PREFIX_PATTERNS': [(re.compile(p), lbl) for p, lbl in s['log_prefix_patterns']],
            '_NOISE_LINE_PATTERNS': [(re.compile(p), lbl) for p, lbl in s['noise_line_patterns']],
            '_POINTER_LINE_RE': re.compile(s['pointer_line']),
            '_LONG_PATH_RE': re.compile(s['long_path']),
            '_TQDM_BAR_RE': re.compile(s['tqdm_bar']),
            '_TQDM_RATE_TAIL_RE': re.compile(s['tqdm_rate_tail']),
            '_HEX_ADDR_RE': re.compile(s['hex_addr']),
            '_UUID_RE': re.compile(s['uuid'][0], re.IGNORECASE),
            '_IP_RE': re.compile(s['ip']),
            '_DEVICE_ID_RE': re.compile(s['device_id'][0], re.IGNORECASE),
            '_LONG_DIGIT_RE': re.compile(s['long_digit']),
            '_DEVICE_ID_PATTERNS': [
                re.compile(p, re.IGNORECASE if ic else 0) for p, ic in s['device_id_patterns']
            ],
            '_WORKER_TAG_RE': re.compile(s['worker_tag']),
        })
    return _CACHE


def __getattr__(name: str):
    table = _load()
    if name in table:
        return table[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')
