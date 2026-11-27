"""A whole-lane walk reads the authority's page bound, not one storage round trip per Turn."""
import pytest

from lib import turn_lifecycle
from lib.storage.errors import StorageError

pytestmark = pytest.mark.unit


class FakeTurnClient:
    def __init__(self, count, *, refuse_above=None):
        self.turns = [{'turnId': f't{ordinal:03d}', 'ordinal': ordinal, 'laneId': 'main'}
                      for ordinal in range(1, count + 1)]
        self.refuse_above = refuse_above
        self.pages = []

    def query(self, operation, payload):
        assert operation == 'turn.sync.page'
        self.pages.append(dict(payload))
        limit = int(payload['limit'])
        if self.refuse_above is not None and limit > self.refuse_above:
            raise StorageError('database_resource_exhausted', 'page too large')
        before = int(payload.get('before_ordinal', 2**63 - 1))
        older = [turn for turn in self.turns if turn['ordinal'] < before]
        page = older[-limit:]
        has_more = len(older) > len(page)
        return {'syncSequence': 0, 'turns': page, 'attempts': [], 'hasMore': has_more,
                'nextBeforeOrdinal': page[0]['ordinal'] if page else None}


def test_whole_lane_walk_uses_the_authority_page_bound(monkeypatch):
    client = FakeTurnClient(100)
    monkeypatch.setattr(turn_lifecycle, '_turn_client', lambda: client)
    rows = [turn['turnId'] for turn, _attempt in turn_lifecycle.lane_turns_newest_first(
        'lead', user_id=1, page_limit=64)]
    assert rows == [f't{ordinal:03d}' for ordinal in range(100, 0, -1)]
    assert [page['limit'] for page in client.pages] == [64, 64]
    assert len(client.pages) == 2


def test_default_walk_still_stops_one_turn_at_a_time(monkeypatch):
    client = FakeTurnClient(3)
    monkeypatch.setattr(turn_lifecycle, '_turn_client', lambda: client)
    rows = list(turn_lifecycle.lane_turns_newest_first('lead', user_id=1))
    assert [turn['turnId'] for turn, _attempt in rows] == ['t003', 't002', 't001']
    assert [page['limit'] for page in client.pages] == [1, 1, 1]


def test_a_refused_page_halves_before_retrying(monkeypatch):
    client = FakeTurnClient(100, refuse_above=32)
    monkeypatch.setattr(turn_lifecycle, '_turn_client', lambda: client)
    rows = [turn['turnId'] for turn, _attempt in turn_lifecycle.lane_turns_newest_first(
        'lead', user_id=1, page_limit=64)]
    assert len(rows) == 100
    assert [page['limit'] for page in client.pages[:3]] == [64, 32, 32]
