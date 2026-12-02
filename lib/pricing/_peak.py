"""lib/pricing/_peak.py — Peak/off-peak price schedules (Rust-backed)."""

from __future__ import annotations

import time

from lib.error_envelope import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)


def _utc_now() -> float:
    """Current UTC epoch seconds — the single seam tests monkeypatch."""
    return time.time()


def peak_multiplier(pricing: dict, at: float | None = None) -> float:
    """Return the price multiplier in force for *pricing* at unix time *at*."""
    if not isinstance(pricing, dict):
        return 1.0
    peak = pricing.get('peak')
    if not isinstance(peak, dict) or not peak.get('effective_from'):
        return 1.0
    if at is None:
        at = _utc_now()
    res = _bridge.call('pr_peak_multiplier', _bridge.sanitize_json({'peak': peak, 'at': at}, nonjson_as_null=False))
    if res.get('warning'):
        logger.warning('[Pricing] malformed peak block ignored (%r): %s', peak, res['warning'])
    return float(res['multiplier'])
