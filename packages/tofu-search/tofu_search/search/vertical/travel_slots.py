"""Deterministic slot extraction for travel queries (pure-Rust backed)."""

from dataclasses import dataclass, field

from tofu_search._rust_bridge import bridge as _rb

__all__ = [
    'FlightSlots', 'HotelSlots',
    'parse_flight_query', 'parse_hotel_query',
    'looks_like_flight', 'looks_like_hotel',
]


@dataclass
class FlightSlots:
    """Resolved ``searchFlights`` parameters plus the raw route text."""

    from_text: str
    to_text: str
    from_date: str
    trip_type: str = 'ONE_WAY'
    ret_date: str = ''
    adults: int = 1
    children: int = 0
    cabin: str = 'ECONOMY'
    notes: list = field(default_factory=list)


@dataclass
class HotelSlots:
    """Resolved ``searchHotels`` parameters."""

    place: str
    check_in_date: str
    place_type: str = '城市'
    stay_nights: int = 1
    star_ratings: list = field(default_factory=list)
    origin_query: str = ''
    notes: list = field(default_factory=list)


def looks_like_flight(q):
    """True when the query is asking about flights."""
    return bool(_rb.call('travel', {
        'action': 'looks_like_flight',
        'query': q or '',
    }))


def looks_like_hotel(q):
    """True when the query is asking about hotels / accommodation."""
    return bool(_rb.call('travel', {
        'action': 'looks_like_hotel',
        'query': q or '',
    }))


def parse_flight_query(q, *, today):
    """Parse a flight query into :class:`FlightSlots`, or None."""
    if not q or not q.strip():
        return None
    row = _rb.call('travel', {
        'action': 'parse_flight_query',
        'query': q,
        'today': today.isoformat() if hasattr(today, 'isoformat') else str(today),
    })
    return FlightSlots(**row) if isinstance(row, dict) else None


def parse_hotel_query(q, *, today):
    """Parse a hotel query into :class:`HotelSlots`, or None."""
    if not q or not q.strip():
        return None
    row = _rb.call('travel', {
        'action': 'parse_hotel_query',
        'query': q,
        'today': today.isoformat() if hasattr(today, 'isoformat') else str(today),
    })
    return HotelSlots(**row) if isinstance(row, dict) else None
