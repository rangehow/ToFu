"""Native file-change projection matches the Python oracles."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life
from lib.conversation_sync import file_change_policy

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]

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
    native = file_change_policy.local_undo_available(files, truncated=truncated)
    oracle = file_change_policy._python_local_undo_available(
        files, truncated=truncated)
    assert native == oracle
    assert native is (expected and not truncated)


@pytest.mark.parametrize('projection', [
    {},
    {'modifiedFileList': None},
    {'modifiedFileList': 'x'},
    {'modifiedFileList': []},
    {'modifiedFileList': [{'path': 'a'}]},
    {'modifiedFileList': [{'path': 'a'}, 'raw'],
     'modifiedFiles': 3},
    {'modifiedFileList': [{'path': 'a'}], 'modifiedFiles': True},
    {'modifiedFileList': [{'path': 'a'}], 'modifiedFiles': -1},
    {'modifiedFileList': [{'path': 'a'}], 'modifiedFiles': '3'},
    {'modifiedFileList': [{'path': 'a', 'source': 'remote'}]},
    {'modifiedFileList': [{'path': 'a', 'undoAvailable': False}]},
    {'modifiedFileList': [{'path': 'a'}], 'modifiedFilesTruncated': True},
    {'modifiedFileList': [{'path': 'a'}],
     'fileChanges': {'taskId': 'task', 'files': [{'path': 'a'}],
                     'state': 'error', 'commandId': 'cmd', 'error': 'boom',
                     'effect': {'x': 1}}},
    {'modifiedFileList': [{'path': 'a'}],
     'fileChanges': {'taskId': 'other', 'files': [{'path': 'a'}],
                     'state': 'error'}},
    {'modifiedFileList': [{'path': 'a'}],
     'fileChanges': 'not-a-dict'},
])
@pytest.mark.parametrize('task_id', ['', 'task'])
def test_file_changes_block(projection, task_id):
    before = copy.deepcopy(projection)
    native = life._file_changes_block(task_id, projection)
    oracle = life._python_file_changes_block(task_id, projection)
    assert native == oracle
    assert projection == before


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
