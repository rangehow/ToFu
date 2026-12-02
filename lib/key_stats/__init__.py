"""lib/key_stats — Per-day per-key success/failure tracking with auto-disable (Rust-backed)."""

from lib.key_stats._admission import is_strict_billing_stop_admission, strict_billing_stop_admission
from lib.key_stats._enable import (
    _has_explicit_false_override_unlocked, _is_last_resort_unlocked,
    _pick_last_resort_unlocked, _rank_for_last_resort_unlocked, _raw_enabled_unlocked,
    billing_stop_probe_due, is_key_enabled, is_key_refused_for_optional_work, key_admission_batch,
)
from lib.key_stats._query import (
    clear_key_override, get_all_stats, get_today_stats, set_key_override,
)
from lib.key_stats._record import (
    mark_key_exhausted, record_gateway_error, record_outcome, record_rate_limit,
)
from lib.key_stats._state import (
    MIN_ATTEMPTS, MIN_SUCCESS_RATE, _STATS_PATH, _cache, _ensure_fresh_unlocked,
    _last_resort_logged, _list_siblings, _load_unlocked, _lock, _new_entry,
    _pair_key, _today, flush_key_stats, shutdown_key_stats,
)
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = [
    'record_outcome', 'record_rate_limit', 'record_gateway_error', 'mark_key_exhausted',
    'get_today_stats', 'get_all_stats', 'billing_stop_probe_due', 'is_key_enabled',
    'is_key_refused_for_optional_work', 'key_admission_batch',
    'strict_billing_stop_admission', 'is_strict_billing_stop_admission',
    'set_key_override', 'clear_key_override', 'flush_key_stats', 'shutdown_key_stats',
    'MIN_ATTEMPTS', 'MIN_SUCCESS_RATE',
]

try:
    with _lock:
        _load_unlocked()
except Exception as _e:
    logger.warning('[KeyStats] Eager load failed (non-fatal): %s', _e, exc_info=True)
