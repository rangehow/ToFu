"""Concurrent task-board writes never silently erase a newer board edit."""
import pytest

from tests.project_mod.test_coordinator_progress import board  # noqa: F401

pytestmark = pytest.mark.unit


def test_replacement_does_not_overwrite_a_concurrently_added_task(board):
    progress = board.factory()
    progress.publish(board.scope, board.request)
    board.store.before_put = lambda: progress.publish(board.scope, {'changes': [
        {'title': 'Added while replacing', 'status': 'in_progress'}]})

    with pytest.raises(ValueError, match='board changed'):
        progress.publish(board.scope, {
            'summary': 'The old list was revised.',
            'tasks': [dict(board.request['tasks'][0], progress='Revised.')],
        })

    current = progress.read()['board']
    assert current['revision'] == 2
    assert [row['title'] for row in current['tasks']] == [
        *(row['title'] for row in board.request['tasks']), 'Added while replacing']


def test_same_field_changed_by_a_concurrent_writer_is_not_overwritten(board):
    progress = board.factory()
    progress.publish(board.scope, board.request)
    title = board.request['tasks'][1]['title']
    board.store.before_put = lambda: progress.publish(board.scope, {'changes': [
        {'title': title, 'progress': 'Newer evidence.'}]})

    with pytest.raises(ValueError, match='board changed'):
        progress.publish(board.scope, {'changes': [{'title': title, 'progress': 'Older evidence.'}]})

    current = progress.read()['board']
    assert current['revision'] == 2
    assert current['tasks'][1]['progress'] == 'Newer evidence.'


def test_concurrent_same_value_becomes_a_noop(board):
    progress = board.factory()
    progress.publish(board.scope, board.request)
    title = board.request['tasks'][1]['title']
    change = {'changes': [{'title': title, 'progress': 'Same evidence.'}]}
    board.store.before_put = lambda: progress.publish(board.scope, change)

    result = progress.publish(board.scope, change)

    assert not result['changed']
    assert result['board']['revision'] == 2
    assert result['board']['tasks'][1]['progress'] == 'Same evidence.'
