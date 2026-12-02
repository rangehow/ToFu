"""Leaf helpers for Layer-0 disk persistence (Rust-backed)."""

from __future__ import annotations

import re

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger(__name__)

_VERT_BLOCK_RE = re.compile(
    r"(?:^=== Search:[^\n]*\n)?"
    r"^═══ Vertical Search.*?"
    r"^═══ Web Search Results ═══[^\n]*\n?",
    re.MULTILINE | re.DOTALL,
)
_DECORATIVE_LINE_RE = re.compile(r"^[\s═─—\-=_*#·•]+$")


def _short_id(tool_use_id: str) -> str:
    """Derive a short, unique filename id fragment from a tool-use id."""
    return str(
        _rust_bridge.call("persist_short_id", {"tool_use_id": tool_use_id or ""})
    )


def _human_size(byte_count: int) -> str:
    """Format a byte/char count as a human-readable string."""
    return str(_rust_bridge.call("tokens_human_size", {"byte_count": int(byte_count)}))


def _first_meaningful_line(content: str) -> str:
    """Return the first non-decorative, non-blank line of ``content``."""
    return str(
        _rust_bridge.call("persist_first_meaningful_line", {"content": content})
    )


def _sanitize_filename(s: str, max_len: int = 60) -> str:
    """Convert a string to a safe, short filename fragment."""
    return str(
        _rust_bridge.call(
            "persist_sanitize_filename", {"s": s, "max_len": int(max_len)}
        )
    )


def _truncate_head_tail(content: str, tool_name: str, max_chars: int) -> str:
    """Legacy head+tail truncation fallback when disk persistence fails."""
    out = str(
        _rust_bridge.call(
            "persist_truncate_head_tail",
            {"content": content, "max_chars": int(max_chars)},
        )
    )
    head_budget = int(max_chars * 0.70)
    tail_budget = int(max_chars * 0.25)
    logger.info(
        "[Budget] %s result truncated (fallback): %s → %s (budget %s)",
        tool_name,
        _human_size(len(content)),
        _human_size(head_budget + tail_budget),
        _human_size(max_chars),
    )
    return out
