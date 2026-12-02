# HOT_PATH
"""Terminal-output normalization for PTY-backed run_command streaming.

Single-path pure-Rust implementation backed by ``packages/tofu-project``
via ``lib.project_mod._rust_bridge`` (zero Python fallback).
"""

from __future__ import annotations

from lib.log import get_logger
from lib.project_mod import _rust_bridge

logger = get_logger(__name__)


class AnsiNormalizer:
    """Stateful normalizer: raw terminal bytes → clean text (line model)."""

    def __init__(self):
        self._state = {'cur': [], 'col': 0, 'pending': ''}

    def feed(self, text: str) -> tuple[str, str]:
        """Consume raw text; return ``(committed_delta, current_line)``."""
        res = _rust_bridge.call('ansi_feed', {
            'state': self._state,
            'text': text or '',
        })
        self._state = res['state']
        return res['committed'], res['current']

    def flush(self) -> str:
        """Return any unterminated current line as a final committed delta."""
        res = _rust_bridge.call('ansi_flush', {'state': self._state})
        self._state = res['state']
        return res['tail']
