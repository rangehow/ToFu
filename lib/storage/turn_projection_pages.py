"""Frame-bounded pages of one public Turn projection: plan and reassembly.

Page planning, envelope validation, and reassembly run in pure Rust (`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import TYPE_CHECKING, Any

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.errors import StorageError
from lib.storage.generated_v2_semantics import MAX_FRAME_PAYLOAD_BYTES

if TYPE_CHECKING:
    from lib.storage.port import StoragePort


TURN_PROJECTION_PAGE_CONTRACT = 'tofu.turn-projection-page/v1'
PAGED_SEQUENCE_MEMBERS = ('toolRounds', 'segments', 'apiRounds')
PAGED_TEXT_MEMBERS = ('content', 'thinking')


def _map_page_error(error_type: str, message: str, code: str | None = None, _d: Any = None) -> Exception | None:
    if error_type == 'StorageError':
        return StorageError(code or 'database_protocol_error', message)
    return None


def stale_turn_projection_page(projection_revision: int) -> dict[str, Any]:
    return {
        'contract': TURN_PROJECTION_PAGE_CONTRACT,
        'stale': True,
        'projectionRevision': projection_revision,
    }


def turn_projection_page(turn: Mapping[str, Any], page: int) -> dict[str, Any] | None:
    """Return page ``page`` of one public Turn, or ``None`` past the last page."""
    return _ops_call(
        'storage.projection_pages.page',
        {
            'turn': dict(turn),
            'page': int(page),
            'max_frame_payload_bytes': MAX_FRAME_PAYLOAD_BYTES,
        },
        error_mapper=_map_page_error,
    )


class TurnProjectionRevisionMoved(Exception):
    """A read pinned to one projection revision found the Turn at another."""

    def __init__(self, projection_revision: int):
        super().__init__(f'Turn projection moved to revision {projection_revision}')
        self.projection_revision = projection_revision


TurnProjectionPageReader = Callable[[Mapping[str, Any]], Mapping[str, Any] | None]


def _protocol_error(message: str) -> StorageError:
    return StorageError('database_protocol_error', message)


def _checked_page(page: Any, index: int) -> Mapping[str, Any]:
    _ops_call(
        'storage.projection_pages.check_page',
        {'page': dict(page) if isinstance(page, Mapping) else page, 'index': index},
        error_mapper=_map_page_error,
    )
    return page


def _page_revisions(head: Mapping[str, Any]) -> list[int] | None:
    return _ops_call(
        'storage.projection_pages.page_revisions',
        {'head': dict(head)},
        error_mapper=_map_page_error,
    )


def _reassembled(pages: list[Mapping[str, Any]]) -> dict[str, Any]:
    return _ops_call(
        'storage.projection_pages.reassemble',
        {'pages': [dict(p) for p in pages]},
        error_mapper=_map_page_error,
    )


def read_turn_projection(
    read_page: TurnProjectionPageReader, *, projection_revision: int | None = None,
) -> dict[str, Any] | None:
    """Reassemble one public Turn from its pages, equal to ``turn.get`` at one revision."""
    held: dict[int, tuple[int, Mapping[str, Any]]] = {}
    while True:
        first: dict[str, Any] = {'page': 0}
        if projection_revision is not None:
            first['projection_revision'] = projection_revision
        head = read_page(first)
        if head is None:
            return None
        if isinstance(head, Mapping) and head.get('stale') is True:
            if projection_revision is None:
                raise _protocol_error('An unfenced Turn projection page 0 answered stale')
            raise TurnProjectionRevisionMoved(int(head['projectionRevision']))
        head = _checked_page(head, 0)
        page_revisions = _page_revisions(head)
        pages = [head]
        for index in range(1, head['pageCount']):
            fields: dict[str, Any] = {'page': index}
            if page_revisions is None:
                fields['projection_revision'] = head['projectionRevision']
            else:
                kept = held.get(index)
                if kept is not None and kept[0] == page_revisions[index]:
                    pages.append(kept[1])
                    continue
                fields['page_revision'] = page_revisions[index]
            page = read_page(fields)
            if page is None:
                return None
            if isinstance(page, Mapping) and page.get('stale') is True:
                if projection_revision is not None:
                    raise TurnProjectionRevisionMoved(int(page['projectionRevision']))
                break
            page = _checked_page(page, index)
            if page_revisions is not None:
                if page.get('pageRevision') != page_revisions[index]:
                    raise _protocol_error(f'Turn projection page {index} answered another revision')
                held[index] = (page_revisions[index], page)
            pages.append(page)
        else:
            return _reassembled(pages)


def read_paged_turn(
    client: StoragePort, *, user_id: Any, conversation_id: str, turn_id: str,
    projection_revision: int | None = None, deadline: float | None = None,
) -> dict[str, Any] | None:
    """:func:`read_turn_projection` through one storage port's ``turn.projection.page``."""
    identity = {'user_id': user_id, 'conversation_id': conversation_id, 'turn_id': turn_id}

    def read_page(fields: Mapping[str, Any]) -> Mapping[str, Any] | None:
        return client.query('turn.projection.page', identity | dict(fields), deadline=deadline)

    return read_turn_projection(read_page, projection_revision=projection_revision)
