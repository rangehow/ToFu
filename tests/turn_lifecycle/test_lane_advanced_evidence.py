"""A ``lane_advanced`` conflict names the lane's current Turn, as ``lane_busy`` does.

The dispatch wake holds a refused birth on that Turn; without its evidence the
race would only be retried by the next unrelated event. Storage is faked here:
the transaction itself is exercised by ``test_storage_authority_sql_contract``.
"""
import pytest

from lib import turn_lifecycle as turns
from lib.storage.errors import StorageError

pytestmark = pytest.mark.unit


def test_lane_advanced_names_the_lane_tail_so_the_wake_can_hold(monkeypatch):
    reads = []

    class Client:
        def command(self, operation, payload, command_id, **kwargs):
            assert operation == 'turn.create_pair'
            raise StorageError('turn_lane_advanced', 'The conversation changed before admission.')

        def query(self, operation, payload, **kwargs):
            reads.append((operation, payload))
            assert operation == 'turn.sync.page'
            return {'turns': [{'turnId': 'tail-turn', 'currentAttemptId': 'tail-attempt',
                               'ordinal': 3}],
                    'attempts': [{'attemptId': 'tail-attempt', 'status': 'running'}],
                    'hasMore': False, 'syncSequence': 1}

    monkeypatch.setattr(turns, '_turn_client', lambda **kwargs: Client())
    with pytest.raises(turns.LifecycleConflict) as conflict:
        turns.create_turn_pair('conv-lane-advanced', command_id='wake',
                               input_projection={'content': 'wake'}, config={}, user_id=7)
    assert conflict.value.code == 'lane_advanced'
    assert conflict.value.turn['turnId'] == 'tail-turn'
    assert conflict.value.turn['currentAttemptId'] == 'tail-attempt'
    assert reads and reads[0][1]['lane_id'] == 'main'


def test_an_unreadable_lane_tail_leaves_the_race_to_the_ordinary_birth(monkeypatch):
    """Hydration is evidence for the hold, never a second failure of its own."""

    class Client:
        def command(self, operation, payload, command_id, **kwargs):
            raise StorageError('turn_lane_advanced', 'The conversation changed before admission.')

        def query(self, operation, payload, **kwargs):
            raise RuntimeError('lane read unavailable')

    monkeypatch.setattr(turns, '_turn_client', lambda **kwargs: Client())
    with pytest.raises(turns.LifecycleConflict) as conflict:
        turns.create_turn_pair('conv-lane-advanced', command_id='wake',
                               input_projection={'content': 'wake'}, config={}, user_id=7)
    assert conflict.value.code == 'lane_advanced' and conflict.value.turn is None
