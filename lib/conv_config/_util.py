"""Shared merge helpers for conversation config resolution."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger

logger = get_logger(__name__)


def _coerce_bool(v: Any, default: bool = False) -> bool:
    return default if v is None else bool(v)


def _first_defined(*candidates):
    for c in candidates:
        if c is not None:
            return c
    return None


def _pick(active: Any, inactive: Any, *, is_active: bool):
    return active if is_active else inactive
