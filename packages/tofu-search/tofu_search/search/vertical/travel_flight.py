"""Flight vertical — RollingGo (keyed) & FlyAI (anonymous), Rust-backed."""

from dataclasses import asdict
from datetime import date
from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.config import get_config
from tofu_search.search.vertical.base import logger

_mcp = import_module('tofu_search.search.vertical._mcp')
travel_flyai = import_module('tofu_search.search.vertical.travel_flyai')
travel_slots = import_module('tofu_search.search.vertical.travel_slots')

TYPE = 'flight'
DOMAIN = 'travel'

META = {
    'purpose': 'Real bookable flight inventory — airport/city code lookup plus '
               'priced itineraries across 500+ airlines.',
    'when_to_use': 'A query naming an origin, a destination and a travel date '
                   '(e.g. "8月3日北京到上海的机票", "flights from Hangzhou to '
                   'Chengdu next Tuesday").',
    'examples': ['8月3日北京到上海的机票', '下周二杭州飞成都 2大1小 商务舱',
                 'round trip flights from Shanghai to Tokyo 8/3-8/8'],
    'requires_credential': False,
    'credential_env': 'ROLLINGGO_API_KEY',
}


def _today():
    """The current local date, isolated so tests can pin the calendar."""
    return date.today()


def is_available(cfg=None):
    """True while at least one provider can serve a flight request."""
    cfg = cfg or get_config()
    if bool(cfg.rollinggo_api_key):
        return True
    return travel_flyai.is_available(cfg)


def detect(q):
    """Detect a flight-intent query with resolvable slots."""
    if not is_available():
        return None
    if not travel_slots.looks_like_flight(q):
        return None
    if travel_slots.parse_flight_query(q, today=_today()) is None:
        return None
    return (TYPE, q, {})


def _call(tool, arguments, *, cfg, timeout):
    out = _mcp.call_tool(cfg.rollinggo_flight_endpoint, tool, arguments,
                         api_key=cfg.rollinggo_api_key, timeout=timeout,
                         label=f'flight/{tool}')
    if out is _mcp.UNAUTHORIZED:
        logger.warning('[Vertical] flight endpoint rejected ROLLINGGO_API_KEY')
        return None
    return out


def _normalize_place(text):
    return _rb.call('travel', {'action': 'normalize_place', 'text': text or ''})


def _candidate_matches(cand, place):
    return bool(_rb.call('travel', {
        'action': 'candidate_matches',
        'cand': cand if isinstance(cand, dict) else {},
        'place': place or '',
    }, sanitize=True, strict=False))


def _resolve_code(place, *, cfg, timeout):
    """Map free text to (city_code, airport_code, display_name), or None."""
    data = _call('searchAirports', {'keyword': place}, cfg=cfg, timeout=timeout)
    if not isinstance(data, dict):
        return None
    matched = _rb.call('travel', {
        'action': 'resolve_airport_match',
        'data': data,
        'place': place,
    }, sanitize=True, strict=False)
    if not matched:
        return None
    return (matched[0], matched[1], matched[2])


def search(identifier, params):
    """Look up flights for a natural-language query."""
    cfg = get_config()
    if not is_available(cfg):
        return None
    slots = travel_slots.parse_flight_query(identifier, today=_today())
    if slots is None:
        return None
    if cfg.rollinggo_api_key:
        out = _search_rollinggo(slots, cfg)
        if out is not None:
            return out
        logger.info('[Vertical] flight: RollingGo path failed, falling back to FlyAI')
    return travel_flyai.search_flights(slots, cfg=cfg)


def _search_rollinggo(slots, cfg):
    """RollingGo flight path: two-hop (searchAirports → searchFlights)."""
    timeout = cfg.vertical_travel_timeout
    try:
        origin = _resolve_code(slots.from_text, cfg=cfg, timeout=timeout)
        dest = _resolve_code(slots.to_text, cfg=cfg, timeout=timeout)
        if not origin or not dest:
            logger.info('[Vertical] flight: could not resolve route %r → %r',
                        slots.from_text, slots.to_text)
            return None
        if (origin[0] or origin[1]) == (dest[0] or dest[1]):
            logger.info('[Vertical] flight: %r and %r both resolved to %s — '
                        'ambiguous route, refusing to query',
                        slots.from_text, slots.to_text, origin[0] or origin[1])
            return None

        args = {
            'adultNumber': slots.adults,
            'childNumber': slots.children,
            'cabinGrade': slots.cabin,
            'tripType': slots.trip_type,
            'fromDate': slots.from_date,
        }
        if slots.trip_type == 'ROUND_TRIP' and slots.ret_date:
            args['retDate'] = slots.ret_date
        if origin[0]:
            args['fromCity'] = origin[0]
        else:
            args['fromAirport'] = origin[1]
        if dest[0]:
            args['toCity'] = dest[0]
        else:
            args['toAirport'] = dest[1]

        data = _call('searchFlights', args, cfg=cfg, timeout=timeout)
        if not isinstance(data, dict):
            return None
        formatted = _rb.call('travel', {
            'action': 'format_rollinggo_flights',
            'slots': asdict(slots),
            'origin_name': origin[2],
            'dest_name': dest[2],
            'data': data,
        }, sanitize=True, strict=False)
        if formatted is None:
            logger.info('[Vertical] flight: no itineraries for %s→%s on %s',
                        origin[2], dest[2], slots.from_date)
        return formatted
    except Exception as e:
        logger.warning('[Vertical] RollingGo flight lookup failed for %r→%r: %s',
                       slots.from_text, slots.to_text, e)
        return None
