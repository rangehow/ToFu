"""Hotel vertical — RollingGo (keyed) & FlyAI (anonymous), Rust-backed."""

from dataclasses import asdict
from datetime import date
from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.config import get_config
from tofu_search.search.vertical.base import logger

_mcp = import_module('tofu_search.search.vertical._mcp')
travel_flyai = import_module('tofu_search.search.vertical.travel_flyai')
travel_slots = import_module('tofu_search.search.vertical.travel_slots')

TYPE = 'hotel'
DOMAIN = 'travel'

META = {
    'purpose': 'Real bookable hotel inventory with live lowest-price lookup '
               '(2M+ properties, 110k+ direct-contract).',
    'when_to_use': 'A query naming a place plus a stay date (e.g. "上海外滩 8/3 '
                   '住2晚 五星酒店", "hotels in Kyoto on 2026-08-03").',
    'examples': ['上海外滩附近后天入住的五星酒店', '三亚 8/3-8/5 酒店',
                 'hotels in Kyoto on 2026-08-03 for 2 nights'],
    'requires_credential': False,
    'credential_env': 'ROLLINGGO_API_KEY',
}


def _today():
    """The current local date, isolated so tests can pin the calendar."""
    return date.today()


def is_available(cfg=None):
    """True while at least one provider can serve a hotel request."""
    cfg = cfg or get_config()
    if bool(cfg.rollinggo_api_key):
        return True
    return travel_flyai.is_available(cfg)


def detect(q):
    """Detect a hotel-intent query with resolvable slots."""
    if not is_available():
        return None
    if not travel_slots.looks_like_hotel(q):
        return None
    if travel_slots.parse_hotel_query(q, today=_today()) is None:
        return None
    return (TYPE, q, {})


def search(identifier, params):
    """Look up hotels for a natural-language query."""
    cfg = get_config()
    if not is_available(cfg):
        return None
    slots = travel_slots.parse_hotel_query(identifier, today=_today())
    if slots is None:
        return None
    if cfg.rollinggo_api_key:
        out = _search_rollinggo(slots, cfg)
        if out is not None:
            return out
        logger.info('[Vertical] hotel: RollingGo path failed, falling back to FlyAI')
    return travel_flyai.search_hotels(slots, cfg=cfg)


def _search_rollinggo(slots, cfg):
    """RollingGo hotel path (searchHotels)."""
    args = {
        'originQuery': slots.origin_query or slots.place,
        'place': slots.place,
        'placeType': slots.place_type,
        'checkInParam': {
            'checkInDate': slots.check_in_date,
            'stayNights': slots.stay_nights,
        },
        'size': 10,
    }
    if slots.star_ratings:
        args['filterOptions'] = {'starRatings': slots.star_ratings}

    try:
        data = _mcp.call_tool(cfg.rollinggo_hotel_endpoint, 'searchHotels', args,
                              api_key=cfg.rollinggo_api_key,
                              timeout=cfg.vertical_travel_timeout,
                              label='hotel/searchHotels')
        if data is _mcp.UNAUTHORIZED:
            logger.warning('[Vertical] hotel endpoint rejected ROLLINGGO_API_KEY')
            return None
        if not isinstance(data, dict):
            return None
        formatted = _rb.call('travel', {
            'action': 'format_rollinggo_hotels',
            'slots': asdict(slots),
            'data': data,
        }, sanitize=True, strict=False)
        if formatted is None:
            logger.info('[Vertical] hotel: no inventory for %s on %s',
                        slots.place, slots.check_in_date)
        return formatted
    except Exception as e:
        logger.warning('[Vertical] RollingGo hotel lookup failed for %r: %s',
                       slots.place, e)
        return None
