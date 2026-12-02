"""Embedded page data islands: a fixed page reader, pure parsers, acceptance seam (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from . import _rust_bridge
from .content_contract import ReadTarget


def data_islands_script() -> str:
    """Return the fixed read-only island reader; its bounds are the collector's."""
    return str(_rust_bridge.call('data_islands_script'))


@dataclass(frozen=True)
class Island:
    """One decoded payload; a flight row decoded apart is '<stream>#<row id>'."""

    kind: str
    name: str
    value: object
    truncated: bool = False


@dataclass(frozen=True)
class IslandRead:
    """The decoded islands of one page and honest coverage counts."""

    page_url: str
    available: bool = True
    reason: str = ''
    payloads: tuple[Island, ...] = ()
    found: int = 0
    kinds: tuple[tuple[str, int], ...] = ()
    truncated: int = 0
    malformed: int = 0
    duplicates: int = 0
    omitted: int = 0
    missing_chunks: int = 0
    isolated: bool = False

    @classmethod
    def unavailable(cls, page_url: str, reason: str) -> 'IslandRead':
        return cls(page_url=page_url, available=False, reason=reason)


def _island_read_to_wire(read: IslandRead) -> dict:
    return {
        'page_url': read.page_url,
        'available': read.available,
        'reason': read.reason,
        'payloads': [
            {'kind': i.kind, 'name': i.name, 'value': i.value, 'truncated': i.truncated}
            for i in read.payloads
        ],
        'found': read.found,
        'kinds': [[k, c] for k, c in read.kinds],
        'truncated': read.truncated,
        'malformed': read.malformed,
        'duplicates': read.duplicates,
        'omitted': read.omitted,
        'missing_chunks': read.missing_chunks,
        'isolated': read.isolated,
    }


def parse_flight_rows(text: str) -> list[tuple[str, str, object]]:
    """Parse React Server Components flight rows into ``(id, kind, value)``."""
    rows = _rust_bridge.call('data_islands_parse_flight_rows', {'text': '' if text is None else str(text)})
    return [(str(r[0]), str(r[1]), r[2]) for r in rows]


def parse_islands(result: dict, *, page_url: str) -> IslandRead:
    """Parse untrusted page island script output into bounded, deduplicated payloads."""
    raw = _rust_bridge.call(
        'data_islands_parse',
        {'result': result, 'page_url': str(page_url or '')},
        sanitize=True,
        nonjson_as_null=True,
    )
    payloads = tuple(
        Island(
            kind=str(item['kind']),
            name=str(item['name']),
            value=item.get('value'),
            truncated=bool(item.get('truncated', False)),
        )
        for item in (raw.get('payloads') or ())
    )
    kinds = tuple((str(pair[0]), int(pair[1])) for pair in (raw.get('kinds') or ()))
    return IslandRead(
        page_url=str(raw.get('page_url') or page_url or ''),
        available=bool(raw.get('available', True)),
        reason=str(raw.get('reason') or ''),
        payloads=payloads,
        found=int(raw.get('found') or 0),
        kinds=kinds,
        truncated=int(raw.get('truncated') or 0),
        malformed=int(raw.get('malformed') or 0),
        duplicates=int(raw.get('duplicates') or 0),
        omitted=int(raw.get('omitted') or 0),
        missing_chunks=int(raw.get('missing_chunks') or 0),
        isolated=bool(raw.get('isolated', False)),
    )


def with_islands(payload: dict, islands: IslandRead) -> dict:
    """A copy of one read payload whose hydrated sources include the islands."""
    if not islands.payloads:
        return payload
    return _rust_bridge.call(
        'data_islands_with_islands',
        {'payload': payload, 'read': _island_read_to_wire(islands)},
        sanitize=True,
        nonjson_as_null=True,
    )


def render_islands_note(read: IslandRead) -> str:
    """One line naming what was read and every bound or failure that cut it."""
    return str(_rust_bridge.call(
        'data_islands_render_note',
        {'read': _island_read_to_wire(read)},
        sanitize=True,
        nonjson_as_null=True,
    ))


def render_islands_report(read: IslandRead, receipt: dict, *, target=None) -> str:
    """The coverage note; when nothing was accepted, each island's shape too."""
    parsed_target = ReadTarget.from_value(target)
    return str(_rust_bridge.call(
        'data_islands_render_report',
        {
            'read': _island_read_to_wire(read),
            'receipt': dict(receipt) if isinstance(receipt, dict) else {},
            'target': parsed_target.as_dict(),
        },
        sanitize=True,
        nonjson_as_null=True,
    ))


__all__ = ['Island', 'IslandRead', 'data_islands_script', 'parse_flight_rows',
           'parse_islands', 'render_islands_note', 'render_islands_report',
           'with_islands']
