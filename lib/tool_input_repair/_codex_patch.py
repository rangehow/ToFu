"""Codex CLI freeform ``apply_patch`` payload → ``edit_file`` conversion (pure-Rust backed)."""

from __future__ import annotations

from typing import Any

from lib.tool_results import _rust_bridge as _bridge


def looks_like_codex_patch(text: Any) -> bool:
    if not isinstance(text, str):
        return False
    return bool(_bridge.call('tir_looks_like_codex_patch', {'text': text}))


def parse_codex_patch(text: str) -> tuple[dict[str, Any] | None, str]:
    args, err = _bridge.call('tir_parse_codex_patch', {'text': str(text)})
    return (dict(args) if isinstance(args, dict) else None), str(err or '')


__all__ = ['looks_like_codex_patch', 'parse_codex_patch']
