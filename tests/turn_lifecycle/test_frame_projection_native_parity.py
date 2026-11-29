"""Native projection-frame decisions match the Python state-machine oracle."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]

TASK = {'_attemptId': 'a', 'id': 't', 'aborted': False}


def _row(status='running', **over):
    row = {'attemptId': 'a', 'taskId': 't', 'toolCallId': 'c',
           'roundNum': 1, 'status': status, 'toolName': 'run_command'}
    row.update(over)
    return row


def _compare(source, previous, raw_event, **kwargs):
    before = copy.deepcopy((source, previous, raw_event))
    native = life._frame_projection(
        copy.deepcopy(source), copy.deepcopy(previous),
        copy.deepcopy(raw_event), **kwargs)
    oracle = life._python_frame_projection(
        copy.deepcopy(source), copy.deepcopy(previous),
        copy.deepcopy(raw_event), **kwargs)
    assert native == oracle
    assert (source, previous, raw_event) == before
    return native


def _kwargs(**over):
    values = dict(slim=False, oversize_circuit_open=False,
                  segments_stable=True, actor='assistant')
    values.update(over)
    return values


@pytest.mark.parametrize('segments_stable', [True, False])
def test_aborted_batch_item_wins(segments_stable):
    source = {'aborted': True}
    previous = {'content': 'x', 'toolRounds': []}
    raw = {'type': 'tool_progress', 'batchDone': 1, 'batchTotal': 2}
    slim, base, projection = _compare(
        source, previous, raw, **_kwargs(segments_stable=segments_stable))
    assert slim is False
    assert base == projection


@pytest.mark.parametrize('status', ['done', 'unanswerable', 'failed'])
def test_terminal_batch_target_is_not_reopened(status):
    previous = {'toolRounds': [_row(status)]}
    raw = {'type': 'tool_progress', 'batchDone': 1, 'toolCallId': 'c',
           'batchTotal': 2, 'batchOk': False}
    slim, base, projection = _compare(
        dict(TASK), previous, raw, **_kwargs(segments_stable=False))
    assert slim is False
    assert base['toolRounds'][0]['status'] == status
    assert base == projection


def test_batch_progress_merges_into_previous_rows():
    previous = {'toolRounds': [_row()], 'content': 'old', 'thinking': ''}
    raw = {'type': 'tool_progress', 'batchTotal': 3, 'batchDone': 2,
           'batchOk': True, 'toolCallId': 'c'}
    slim, base, projection = _compare(dict(TASK), previous, raw, **_kwargs())
    assert slim is False
    assert projection['content'] == ''
    assert projection['toolRounds'][0]['_batchDone'] == 2


def test_batch_item_without_a_target_uses_the_structural_fold():
    previous = {'toolRounds': [], 'content': '', 'thinking': ''}
    raw = {'type': 'tool_progress', 'batchDone': 1, 'batchTotal': 2}
    _compare(dict(TASK), previous, raw, **_kwargs())


def test_slim_token_uses_cumulative_text_only():
    source = {**TASK, 'content': 'abc', 'thinking': 'look'}
    previous = {'content': 'ab', 'thinking': 'lo', 'toolRounds': []}
    slim, base, projection = _compare(
        source, previous, {'type': 'text_delta'}, **_kwargs(slim=True))
    assert slim is True
    assert base == previous
    assert projection == {'content': 'abc', 'thinking': 'look'}


def test_first_nonempty_channel_reopens_the_structural_fold():
    source = {**TASK, 'content': 'abc', 'thinking': ''}
    previous = {'content': '', 'thinking': '', 'toolRounds': []}
    slim, _, projection = _compare(
        source, previous, {'type': 'text_delta'}, **_kwargs(slim=True))
    assert slim is False
    assert projection['content'] == 'abc'


def test_oversize_circuit_keeps_slim_text():
    source = {**TASK, 'content': 'abc', 'thinking': ''}
    previous = {'content': '', 'thinking': '', 'toolRounds': []}
    slim, _, projection = _compare(
        source, previous, {'type': 'text_delta'},
        **_kwargs(slim=True, oversize_circuit_open=True))
    assert slim is True
    assert projection == {'content': 'abc', 'thinking': ''}


def test_unstable_segments_are_repaired_before_the_structural_patch():
    source = {**TASK, 'content': 'abc', 'status': 'running'}
    previous = {'content': 'ab', 'thinking': '', 'toolRounds': [],
                'segments': [{'type': 'text', 'content': 'ab'}]}
    slim, base, projection = _compare(
        source, previous, {'type': 'text_delta'}, **_kwargs(segments_stable=False))
    assert slim is False
    assert isinstance(base.get('segments'), list)
    assert projection['content'] == 'abc'
