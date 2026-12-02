"""Pricing — online price/exchange-rate refresh and background updater (Rust-backed)."""

from __future__ import annotations

import threading
import time
import uuid

from lib.error_envelope import _rust_bridge as _bridge
from lib.log import get_logger
from lib.pricing import _tables
from lib.pricing._revision import bump_pricing_revision
from lib.pricing._tables import DEFAULT_USD_DISPLAY_RATES

logger = get_logger(__name__)
_EXCHANGE_RATE_APIS = (
    ('https://api.exchangerate-api.com/v4/latest/USD', 'rates'),
    ('https://open.er-api.com/v6/latest/USD', 'rates'),
    ('https://cdn.jsdelivr.net/npm/@fawazahmed0/currency-api@latest/v1/currencies/usd.json', 'usd'),
)
_pricing_lock = threading.Lock()
_refresh_lock = threading.Lock()
_refresh_owner_lock = threading.Lock()
_refresh_stop = threading.Event()
_refresh_thread = None
_pricing_data = {
    'model': '', 'inputPrice': 15.0, 'outputPrice': 75.0, 'cacheWriteMul': 1.25, 'cacheReadMul': 0.10,
    'usdToCny': DEFAULT_USD_DISPLAY_RATES['CNY'], 'usdRates': dict(DEFAULT_USD_DISPLAY_RATES),
    'exchangeRateUpdated': 0, 'pricingUpdated': 0, 'pricingSource': 'default',
    'exchangeRateSource': 'default', 'onlineMatchedModel': None,
}


def _call(op: str, **payload):
    return _bridge.call(op, _bridge.sanitize_json(payload, nonjson_as_null=False))


def _http_get(*args, **kwargs):
    """Load the shared HTTP stack only inside an explicit online refresh."""
    from lib.http_transport.client import http_get
    return http_get(*args, **kwargs)


def _storage(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def _snapshot_pricing_data():
    return {**_pricing_data, 'usdRates': dict(_pricing_data.get('usdRates') or DEFAULT_USD_DISPLAY_RATES)}


_published_pricing_data = _snapshot_pricing_data()


def get_pricing_data():
    """Return a thread-safe copy of the current pricing data."""
    published = _published_pricing_data
    return {**published, 'usdRates': dict(published['usdRates'])}


def get_model_price_display_policy():
    """Return the bounded Settings price-localization policy."""
    return _call('pr_display_policy', data=get_pricing_data())


def refresh_pricing_async():
    """Trigger the single owned pricing refresh worker, without blocking."""
    global _refresh_thread
    if not _refresh_lock.acquire(blocking=False):
        logger.debug('[Pricing] Refresh already in progress — skipping duplicate request')
        return
    thread = None
    try:
        with _refresh_owner_lock:
            _refresh_stop.clear()
            thread = threading.Thread(target=_update_pricing_locked, daemon=True, name='pricing-refresh')
            _refresh_thread = thread
            thread.start()
    except Exception:
        logger.error('[Pricing] Failed to start pricing refresh thread', exc_info=True)
        with _refresh_owner_lock:
            if thread is not None and _refresh_thread is thread:
                _refresh_thread = None
        _refresh_lock.release()
        raise


def stop_pricing_refresh(timeout=2.0):
    """Signal and bounded-join an in-flight refresh during app shutdown."""
    global _refresh_thread
    _refresh_stop.set()
    with _refresh_owner_lock:
        thread = _refresh_thread
    if thread is None:
        return True
    try:
        wait_seconds = max(0.0, float(timeout))
    except (TypeError, ValueError, OverflowError) as exc:
        logger.debug('[Pricing] invalid stop timeout; using 2.0: %s', exc)
        wait_seconds = 2.0
    if thread is not threading.current_thread():
        thread.join(timeout=wait_seconds)
    if thread.is_alive():
        return False
    with _refresh_owner_lock:
        if _refresh_thread is thread:
            _refresh_thread = None
    return True


def _fetch_exchange_rates():
    """Fetch the bounded USD display-rate card (CNY/JPY/KRW)."""
    for url, root_key in _EXCHANGE_RATE_APIS:
        try:
            response = _http_get(url, timeout=12, headers={'User-Agent': 'PricingBot/1.0'})
            if not response.ok:
                continue
            rates = _call('pr_parse_exchange_rates', payload=response.json(), root_key=root_key)
            if rates:
                return rates
        except Exception as e:
            logger.warning('[Pricing] exchange rate API %s failed: %s', url, e, exc_info=True)
    return None


def _fetch_model_pricing_online(model_name):
    try:
        resp = _http_get('https://openrouter.ai/api/v1/models', timeout=20, headers={'User-Agent': 'PricingBot/1.0'})
        if not resp.ok:
            return None
        return _call('pr_match_openrouter_pricing', model_name=str(model_name or ''), payload=resp.json())
    except Exception as e:
        logger.warning('[Pricing] OpenRouter model pricing fetch failed for %s: %s', model_name, e, exc_info=True)
        return None


def _update_pricing_locked():
    """Wrapper that owns _refresh_lock; used only by refresh_pricing_async."""
    global _refresh_thread
    from lib.observability import background_job_finished, background_job_started
    started_at, outcome = time.monotonic(), 'success'
    background_job_started('pricing_refresh')
    try:
        _do_update_pricing()
        if _refresh_stop.is_set():
            outcome = 'cancelled'
    except BaseException:
        outcome = 'error'
        raise
    finally:
        background_job_finished('pricing_refresh', outcome, time.monotonic() - started_at)
        with _refresh_owner_lock:
            if _refresh_thread is threading.current_thread():
                _refresh_thread = None
        _refresh_lock.release()


def _do_update_pricing():
    import lib as _lib
    if _refresh_stop.is_set():
        return
    now_ms = int(time.time() * 1000)
    rates = _fetch_exchange_rates()
    if _refresh_stop.is_set():
        return
    online = _fetch_model_pricing_online(_lib.LLM_MODEL)
    if _refresh_stop.is_set():
        return
    known_row = None if online else _tables.MODEL_PRICING.get(_lib.LLM_MODEL)
    with _pricing_lock:
        merged = _call(
            'pr_merge_refresh_state',
            pricing_data=_pricing_data,
            rates=rates,
            online=online,
            known_row=known_row if known_row else None,
            now_ms=now_ms,
        )
        _pricing_data.update(merged)
        data_copy = dict(_pricing_data)
        global _published_pricing_data
        _published_pricing_data = _snapshot_pricing_data()
        bump_pricing_revision()
    try:
        _storage(write=True).command(
            'record.put',
            {'namespace': 'pricing_cache', 'key': 'pricing', 'value': data_copy},
            f'pricing-cache:{uuid.uuid4().hex}',
            priority='event',
        )
    except Exception as e:
        logger.warning('[Pricing] failed to persist pricing cache: %s', type(e).__name__)
