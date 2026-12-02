"""Single-path Rust file-change projection (zero Python fallback)."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life
from lib.conversation_sync import file_change_policy

pytestmark = [pytest.mark.unit]


def test_python_file_changes_fallback_is_deleted():
    assert not hasattr(life, '_python_file_changes_block')


ROWS = [
    ([{'path': 'a'}], True),
    ([], False),
    (None, False),
    ('', False),
    ([{'path': 'a', 'source': 'local'}], True),
    ([{'path': 'a', 'source': None}], True),
    ([{'path': 'a', 'source': 'remote'}], False),
    ([{'path': 'a', 'rootPath': 'remote:x'}], False),
    ([{'path': 'a', 'rootPath': 'local'}], True),
    ([{'path': 'a', 'undoAvailable': False}], False),
    ([{'path': 'a', 'undoAvailable': True}], True),
    ([{'path': 'a', 'undoAvailable': 0}], True),
    ([{'path': 'a'}, 'not-a-dict'], False),
    ([{'path': 'a'}, {'path': 'b', 'source': 'remote'}], False),
]


@pytest.mark.parametrize('files,expected', ROWS)
@pytest.mark.parametrize('truncated', [False, True])
def test_local_undo_available(files, expected, truncated):
    result = file_change_policy.local_undo_available(files, truncated=truncated)
    assert result is (expected and not truncated)


@pytest.mark.parametrize('projection,task_id,expected_none,expected_undo', [
    ({}, 'task', True, None),
    ({'modifiedFileList': None}, 'task', True, None),
    ({'modifiedFileList': 'x'}, 'task', True, None),
    ({'modifiedFileList': []}, 'task', False, False),
    ({'modifiedFileList': [{'path': 'a'}]}, 'task', False, True),
    ({'modifiedFileList': [{'path': 'a'}, 'raw'], 'modifiedFiles': 3}, 'task', False, False),
    ({'modifiedFileList': [{'path': 'a'}], 'modifiedFiles': True}, 'task', False, True),
    ({'modifiedFileList': [{'path': 'a'}], 'modifiedFiles': -1}, 'task', False, True),
    ({'modifiedFileList': [{'path': 'a'}], 'modifiedFiles': '3'}, 'task', False, True),
    ({'modifiedFileList': [{'path': 'a', 'source': 'remote'}]}, 'task', False, False),
    ({'modifiedFileList': [{'path': 'a', 'undoAvailable': False}]}, 'task', False, False),
    ({'modifiedFileList': [{'path': 'a'}], 'modifiedFilesTruncated': True}, 'task', False, False),
    ({'modifiedFileList': [{'path': 'a'}], 'fileChanges': 'not-a-dict'}, '', False, True),
])
def test_file_changes_block(projection, task_id, expected_none, expected_undo):
    before = copy.deepcopy(projection)
    block = life._file_changes_block(task_id, projection)
    assert projection == before
    if expected_none:
        assert block is None
    else:
        assert block is not None
        assert block['blockId'] == 'file-changes'
        if task_id:
            assert block['taskId'] == task_id
        else:
            assert 'taskId' not in block
        if expected_undo:
            assert 'undoAvailable' not in block
        else:
            assert block['undoAvailable'] is False


def test_file_changes_same_operation_carries_previous_state():
    block = life._file_changes_block('task', {
        'modifiedFileList': [{'path': 'a'}],
        'modifiedFiles': 1,
        'fileChanges': {'taskId': 'task', 'files': [{'path': 'a'}],
                        'state': 'error', 'commandId': 'cmd',
                        'error': 'boom', 'effect': {'x': 1}},
    })
    assert block['state'] == 'error'
    assert block['commandId'] == 'cmd'
    assert block['error'] == 'boom'
    assert block['effect'] == {'x': 1}
    assert block['count'] == 1 and block['blockId'] == 'file-changes'


def test_file_changes_different_task_does_not_carry_previous_state():
    block = life._file_changes_block('task', {
        'modifiedFileList': [{'path': 'a'}],
        'fileChanges': {'taskId': 'other', 'files': [{'path': 'a'}],
                        'state': 'error'},
    })
    assert block['state'] == 'applied'
