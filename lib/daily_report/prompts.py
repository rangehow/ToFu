"""LLM analysis prompt + UI-decoration constants (lazy pure-Rust backed)."""

from __future__ import annotations

from typing import Any

_EXPORTS = ('_ANALYSIS_SYSTEM', '_TODO_TOOL_DEFAULTS', '_TODO_TOOL_MAP', '_QUOTES')
_CACHE: dict[str, Any] | None = None


def __getattr__(name: str) -> Any:
    global _CACHE
    if name not in _EXPORTS:
        raise AttributeError(f'module {__name__!r} has no attribute {name!r}')
    if _CACHE is None:
        from lib.knowledge._rust_bridge import call
        _CACHE = call('daily_report_prompts_constants')
        globals().update(_CACHE)
    return _CACHE[name]


def __dir__() -> list[str]:
    return sorted(set(globals()) | set(_EXPORTS))
