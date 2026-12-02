"""Structured, static release-date knowledge for model ids (pure-Rust backed)."""

from __future__ import annotations

from functools import lru_cache

from lib.tool_results import _rust_bridge as _bridge

_RULES: tuple[tuple[str, str], ...] = tuple(
    (str(needle), str(date)) for needle, date in _bridge.call('mi_release_rules')
)


@lru_cache(maxsize=2048)
def release_date(model: str) -> str | None:
    res = _bridge.call('mi_release_date', {'model': str(model or '')})
    return str(res) if res is not None else None


__all__ = ['release_date']
