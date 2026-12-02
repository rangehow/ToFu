"""Detect provider terminal tool text without CLI or executor dependencies (Rust-backed)."""
from __future__ import annotations

from lib.llm._rust_bridge import call as _rust_call


def classify_longcat_tool_text(
    content: object, *, profile: str = 'auto', model: str = '',
    has_native_tool_calls: bool = False,
) -> str:
    """Classify packet-looking terminal text for bounded native reissue."""
    if not isinstance(content, str):
        return ''
    return _rust_call("wire_classify_longcat_tool_text", {
        "content": content,
        "profile": str(profile),
        "model": str(model),
        "has_native_tool_calls": bool(has_native_tool_calls),
    })
