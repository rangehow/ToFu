"""lib.billing.pricing — Relay margin + read-only legacy rate-card lookup (Rust-backed)."""

from __future__ import annotations

from copy import deepcopy
from dataclasses import dataclass
import os
import threading
from typing import Dict, Optional

from lib.billing import _rust_bridge
from lib.config_dir import config_path
from lib.json_store import JsonStoreReadError, read_json, update_json_atomic
from lib.log import get_logger

logger = get_logger(__name__)
_PRICING_PATH = config_path('pricing.json')
_PRICING_VERSION = 1

_DEFAULT_PRICING: Dict = {
    'version': _PRICING_VERSION, 'currency': 'USD', 'default_margin': 0.20,
    'default_model': {'input_per_mtok_micro': 3_000_000, 'output_per_mtok_micro': 15_000_000, 'cache_read_per_mtok_micro': 300_000, 'cache_write_per_mtok_micro': 3_750_000},
    'models': {
        'gpt-4o': {'input_per_mtok_micro': 2_500_000, 'output_per_mtok_micro': 10_000_000},
        'gpt-4o-mini': {'input_per_mtok_micro': 150_000, 'output_per_mtok_micro': 600_000},
        'gpt-4-turbo': {'input_per_mtok_micro': 10_000_000, 'output_per_mtok_micro': 30_000_000},
        'claude-3-5-sonnet': {'input_per_mtok_micro': 3_000_000, 'output_per_mtok_micro': 15_000_000, 'cache_read_per_mtok_micro': 300_000, 'cache_write_per_mtok_micro': 3_750_000},
        'claude-3-5-haiku': {'input_per_mtok_micro': 800_000, 'output_per_mtok_micro': 4_000_000},
        'claude-3-opus': {'input_per_mtok_micro': 15_000_000, 'output_per_mtok_micro': 75_000_000},
        'local': {'input_per_mtok_micro': 0, 'output_per_mtok_micro': 0},
    },
}


@dataclass(frozen=True)
class ModelPrice:
    model: str
    input_per_mtok_micro: int
    output_per_mtok_micro: int
    cache_read_per_mtok_micro: int = 0
    cache_write_per_mtok_micro: int = 0
    matched: str = ''


_lock = threading.RLock()
_cache: Optional[Dict] = None
_cache_mtime: float = 0.0


def _file_mtime() -> float:
    try:
        return os.path.getmtime(_PRICING_PATH)
    except OSError:
        return 0.0


def _ensure_loaded() -> Dict:
    global _cache, _cache_mtime
    with _lock:
        mtime = _file_mtime()
        if _cache is not None and mtime == _cache_mtime:
            return _cache
        if mtime == 0.0:
            try:
                def _seed(current):
                    if current is None:
                        return deepcopy(_DEFAULT_PRICING)
                    if not isinstance(current, dict):
                        raise JsonStoreReadError('pricing store is not a JSON object')
                    return current
                update_json_atomic(_PRICING_PATH, _seed, default=None, strict=True)
            except (OSError, JsonStoreReadError) as e:
                logger.warning('[Pricing] Could not seed %s: %s', _PRICING_PATH, e)
                _cache, _cache_mtime = deepcopy(_DEFAULT_PRICING), 0.0
                return _cache
            mtime = _file_mtime()
        raw = read_json(_PRICING_PATH, default=_DEFAULT_PRICING)
        if not isinstance(raw, dict) or 'default_model' not in raw:
            raw = dict(_DEFAULT_PRICING)
        _cache, _cache_mtime = raw, mtime
        return _cache


def reload_pricing() -> None:
    global _cache_mtime
    with _lock:
        _cache_mtime = -1.0


def get_price(model: str) -> ModelPrice:
    res = _rust_bridge.call('bill_pricing_lookup', {'model': model, 'cfg': _ensure_loaded()}, sanitize=True, strict=False)
    if res.get('used_default'):
        logger.warning('[Pricing] No row for model=%r — using default_model.', model)
    p = res['price']
    return ModelPrice(str(p['model']), int(p['input_per_mtok_micro']), int(p['output_per_mtok_micro']), int(p['cache_read_per_mtok_micro']), int(p['cache_write_per_mtok_micro']), str(p['matched']))


def list_prices() -> Dict:
    return deepcopy(_ensure_loaded())


def get_default_margin() -> float:
    return float(_ensure_loaded().get('default_margin') or 0.0)


class PricingError(ValueError):
    """Raised when a proposed margin value fails validation."""


def save_margin(margin: float) -> Dict:
    if isinstance(margin, bool) or not isinstance(margin, (int, float, str)):
        raise PricingError('default_margin: must be a number')
    if isinstance(margin, float) and not (margin == margin and abs(margin) != float('inf')):
        raise PricingError('default_margin: must be between 0 and 100')
    margin = float(_rust_bridge.call('bill_pricing_validate_margin', {'margin': margin})['margin'])
    global _cache, _cache_mtime
    with _lock:
        def _mutate(current):
            if current is None:
                current = deepcopy(_DEFAULT_PRICING)
            if not isinstance(current, dict):
                raise JsonStoreReadError('pricing store is not a JSON object')
            current['default_margin'] = margin
            current.setdefault('version', _PRICING_VERSION)
            current.setdefault('currency', 'USD')
            return current
        cfg = update_json_atomic(_PRICING_PATH, _mutate, default=None, strict=True)
        _cache, _cache_mtime = deepcopy(cfg), _file_mtime()
    return deepcopy(cfg)


__all__ = ['ModelPrice', 'get_price', 'list_prices', 'reload_pricing', 'save_margin', 'PricingError', 'get_default_margin']
