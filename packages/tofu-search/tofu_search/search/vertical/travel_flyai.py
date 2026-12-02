"""FlyAI (飞猪) travel provider — signing and formatting backed by pure Rust."""

from dataclasses import asdict
from datetime import date, timedelta
from importlib import import_module
import json
import secrets
import time
from urllib.parse import urlparse

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.config import get_config
from tofu_search.search.vertical.base import logger

_mcp = import_module('tofu_search.search.vertical._mcp')
base = import_module('tofu_search.search.vertical.base')

_TRIAL_KEY = ''
_SIGN_SECRET = ''
_ENDPOINT = 'https://flyai.open.fliggy.com/mcp'

_SIGN_VER = '7'
_SIGN_ALG = 'hmac-sha256'
_TTID = 'ai2c(sk.clawhub)'

_CABIN_LABEL = {'ECONOMY': '经济舱', 'PREMIUM_ECONOMY': '超级经济舱',
                'BUSINESS': '商务舱', 'FIRST': '头等舱'}

_credential_rejected = False


def _reset_availability():
    """Test hook — clear the learned 'credential rejected' latch."""
    global _credential_rejected
    _credential_rejected = False


def is_available(cfg=None):
    """True while this provider can serve a request right now."""
    return not _credential_rejected


def _credential(cfg):
    """(api_key, sign_secret) — configured value, else the bundled trial."""
    key = getattr(cfg, 'flyai_api_key', '') or _TRIAL_KEY
    secret = getattr(cfg, 'flyai_sign_secret', '') or _SIGN_SECRET
    return key, secret


def _sign_headers(body_text, *, key, secret, pathname, method='POST',
                  ts=None, nonce=None):
    """Build the FlyAI auth + signature headers via pure Rust."""
    return _rb.call('travel', {
        'action': 'sign_flyai_headers',
        'body_text': body_text,
        'key': key,
        'secret': secret,
        'pathname': pathname,
        'method': method,
        'ts': ts or str(int(time.time() * 1000)),
        'nonce': nonce or secrets.token_hex(16),
    })


def call_tool(tool, arguments, *, cfg=None, timeout=None, label=''):
    """Invoke ``tool`` on the FlyAI MCP endpoint; return the unwrapped payload."""
    global _credential_rejected
    cfg = cfg or get_config()
    timeout = timeout or cfg.vertical_travel_timeout
    endpoint = getattr(cfg, 'flyai_mcp_endpoint', '') or _ENDPOINT
    label = label or f'flyai/{tool}'

    rpc = {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
           'params': {'name': tool, 'arguments': arguments}}
    body_text = json.dumps(rpc, separators=(',', ':'), ensure_ascii=False)
    key, secret = _credential(cfg)
    headers = _sign_headers(body_text, key=key, secret=secret,
                            pathname=urlparse(endpoint).path or '/')

    out = base._post_json(endpoint, raw_body=body_text.encode('utf-8'),
                          headers=headers, timeout=timeout, label=label)
    if out is base._FETCH_UNAUTHORIZED:
        _credential_rejected = True
        logger.warning('[Vertical] %s rejected the %s credential (HTTP 401) — '
                       'latching the FlyAI provider off for this process',
                       label, 'configured' if getattr(cfg, 'flyai_api_key', '')
                       else 'bundled trial')
        return None
    if out is base._FETCH_FAILED:
        return None
    return _mcp.unwrap_tool_result(out)


def search_flights(slots, *, cfg=None):
    """Look up flights via FlyAI for parsed :class:`FlightSlots`."""
    cfg = cfg or get_config()
    if not is_available(cfg):
        return None

    args = {'origin': slots.from_text, 'destination': slots.to_text,
            'depDate': slots.from_date}
    if slots.trip_type == 'ROUND_TRIP' and slots.ret_date:
        args['backDate'] = slots.ret_date
    if slots.cabin and slots.cabin != 'ECONOMY':
        label = _CABIN_LABEL.get(slots.cabin)
        if label:
            args['seatClassName'] = label

    try:
        data = call_tool('search_flight', args, cfg=cfg)
        if not isinstance(data, dict):
            return None
        formatted = _rb.call('travel', {
            'action': 'format_flyai_flights',
            'slots': asdict(slots),
            'data': data,
        }, sanitize=True, strict=False)
        if formatted is None:
            logger.info('[Vertical] flyai flight: no itineraries for %r → %r on %s',
                        slots.from_text, slots.to_text, slots.from_date)
        return formatted
    except Exception as e:
        logger.warning('[Vertical] flyai flight lookup failed for %r→%r: %s',
                       slots.from_text, slots.to_text, e)
        return None


def search_hotels(slots, *, cfg=None):
    """Look up hotels via FlyAI for parsed :class:`HotelSlots`."""
    cfg = cfg or get_config()
    if not is_available(cfg):
        return None

    check_in = date.fromisoformat(slots.check_in_date)
    check_out = (check_in + timedelta(days=slots.stay_nights)).isoformat()
    args = {'destName': slots.place,
            'checkInDate': slots.check_in_date,
            'checkOutDate': check_out,
            'limit': 10}
    if slots.star_ratings:
        args['hotelStars'] = ','.join(str(int(s)) for s in slots.star_ratings)

    try:
        data = call_tool('search_hotels', args, cfg=cfg)
        if not isinstance(data, dict):
            return None
        formatted = _rb.call('travel', {
            'action': 'format_flyai_hotels',
            'slots': asdict(slots),
            'data': data,
        }, sanitize=True, strict=False)
        if formatted is None:
            logger.info('[Vertical] flyai hotel: no inventory for %r on %s',
                        slots.place, slots.check_in_date)
        return formatted
    except Exception as e:
        logger.warning('[Vertical] flyai hotel lookup failed for %r: %s',
                       slots.place, e)
        return None
