"""Stock vertical — Yahoo Finance (with Google Finance fallback), Rust-backed."""

from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.search.vertical.base import _HEADERS, _TIMEOUT, logger

base = import_module('tofu_search.search.vertical.base')

TYPE = 'stock'
DOMAIN = 'finance'

_YAHOO_CHART_HOSTS = (
    'query1.finance.yahoo.com',
    'query2.finance.yahoo.com',
)


def detect(q):
    """Detect a stock ticker via pure Rust."""
    ticker = _rb.call('engine_ops', {'action': 'stock_detect', 'query': q or ''})
    return (TYPE, ticker, {}) if ticker else None


def _search_fallback(identifier):
    """Fallback stock lookup via Google Finance HTML (parsed in Rust)."""
    try:
        resp = base.http_get(
            f'https://www.google.com/finance/quote/{identifier}:NASDAQ',
            headers=_HEADERS, timeout=_TIMEOUT,
        )
        if not resp.ok:
            resp = base.http_get(
                f'https://www.google.com/finance/quote/{identifier}:NYSE',
                headers=_HEADERS, timeout=_TIMEOUT,
            )
        if not resp.ok:
            return None
        return _rb.call('engine_ops', {
            'action': 'parse_google_finance_html',
            'html': resp.text or '',
            'identifier': identifier,
        })
    except Exception as e:
        logger.debug('[Vertical] Stock fallback failed for %s: %s', identifier, e)
        return None


def _fetch_yahoo_chart(identifier):
    """Try Yahoo Finance's query1 and query2 chart endpoints in order."""
    headers = {
        'User-Agent': 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) '
        'AppleWebKit/537.36 (KHTML, like Gecko) Chrome/121.0.0.0 Safari/537.36',
    }
    params = {'range': '5d', 'interval': '1d', 'includePrePost': 'false'}
    for host in _YAHOO_CHART_HOSTS:
        try:
            resp = base.http_get(
                f'https://{host}/v8/finance/chart/{identifier}',
                params=params, headers=headers, timeout=_TIMEOUT,
            )
            if resp.ok:
                return resp
            logger.debug('[Vertical] Yahoo Finance %s HTTP %d for %s',
                         host, resp.status_code, identifier)
        except Exception as e:
            logger.debug('[Vertical] Yahoo Finance %s error for %s: %s',
                         host, identifier, e)
    return None


def search(identifier, params):
    """Look up stock data via Yahoo Finance (with Google Finance fallback)."""
    try:
        resp = _fetch_yahoo_chart(identifier)
        if resp is None:
            logger.debug('[Vertical] Yahoo Finance unavailable for %s, trying fallback',
                         identifier)
            return _search_fallback(identifier)
        return _rb.call('engine_ops', {
            'action': 'parse_yahoo_chart',
            'data': resp.json(),
            'identifier': identifier,
        }, sanitize=True, strict=False)
    except Exception as e:
        logger.warning('[Vertical] Stock lookup failed for %s: %s', identifier, e)
        return None
