"""lib/swarm/result_format.py — Result compression and formatting utilities (Rust-backed)."""

from __future__ import annotations

import re
from typing import TYPE_CHECKING, Any

from lib.swarm._rust_bridge import op as _rust_op

if TYPE_CHECKING:
    from lib.swarm.protocol import SubAgentResult, SubTaskSpec

_rf = _rust_op("result_format")

MAX_COMPRESSED_RESULT_CHARS: int = 8000
_CODE_BLOCK_RE = re.compile(r'(```[\s\S]*?```)', re.MULTILINE)


def compress_result(text: Any, max_chars: int = MAX_COMPRESSED_RESULT_CHARS,
                    role: str = '') -> str:
    """Compress a sub-agent's result for master consumption."""
    wire_text = None if text is None else (text if isinstance(text, str) else str(text))
    return _rf("compress_result", text=wire_text, max_chars=int(max_chars), role=str(role or ""))


def format_sub_results_for_master(
    results: list[tuple[SubTaskSpec, SubAgentResult]],
    max_chars_per_result: int = 4000,
) -> str:
    """Format multiple sub-agent results into a text block for the master."""
    items = [
        {
            "role": str(spec.role or ""),
            "objective": str(spec.objective or ""),
            "status": str(result.status or ""),
            "retry_count": int(result.retry_count or 0),
            "final_answer": str(result.final_answer or ""),
            "error_message": str(result.error_message or ""),
            "rounds_used": int(result.rounds_used or 0),
            "total_tokens": int(result.total_tokens or 0),
        }
        for spec, result in (results or [])
    ]
    return _rf(
        "format_sub_results_for_master",
        results=items,
        max_chars_per_result=int(max_chars_per_result),
    )
