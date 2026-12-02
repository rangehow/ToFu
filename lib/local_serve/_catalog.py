"""lib/local_serve/_catalog.py — Curated open-model catalog and hardware fit (Rust-backed)."""

from __future__ import annotations

from lib.pricing import pricing_for_model
from lib.runtime._rust_bridge import call as _rust_call

__all__ = ['LOCAL_MODEL_CATALOG', 'PURPOSE_TAGS', 'evaluate_hardware',
           'cloud_alternative']

_CATALOG_DATA = _rust_call('local_serve.catalog_data')
LOCAL_MODEL_CATALOG: list = _CATALOG_DATA['LOCAL_MODEL_CATALOG']
PURPOSE_TAGS: dict = _CATALOG_DATA['PURPOSE_TAGS']


def evaluate_hardware(hardware: dict, *, purpose: str | None = None,
                      limit: int = 6) -> list:
    """Rank catalog models against one hardware snapshot via pure Rust."""
    return _rust_call('local_serve.evaluate_hardware', {
        'hardware': hardware, 'purpose': purpose, 'limit': limit,
    })


def cloud_alternative(hardware: dict, candidates: list) -> dict | None:
    """Return the cheap-API escape hatch, or None when local is genuinely good."""
    pricing = pricing_for_model('deepseek-flash') or {}
    return _rust_call('local_serve.cloud_alternative', {
        'candidates': candidates, 'pricing': pricing,
    })
