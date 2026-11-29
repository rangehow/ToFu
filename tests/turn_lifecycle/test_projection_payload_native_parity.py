"""Native projection payload/patch helpers match the Python oracle."""
from __future__ import annotations

import pytest

from lib import turn_lifecycle as life

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]

STRUCTURAL = sorted(life.STRUCTURAL_EVENT_TYPES)
DEBUG = sorted(life._DEBUG_EVIDENCE_EVENTS)


@pytest.mark.parametrize('kind,event', [
    ('messages_snapshot', None),
    ('messages_snapshot', {}),
    ('messages_snapshot', {'task_id': 't', 'sequence': 0, 'event': {}}),
    ('messages_snapshot', {'task_id': '', 'sequence': 0, 'event': {}}),
    ('messages_snapshot', {'task_id': 't', 'sequence': -1, 'event': {}}),
    ('messages_snapshot', {'task_id': 't', 'sequence': True, 'event': {}}),
    ('messages_snapshot', {'task_id': 't', 'sequence': 1, 'event': 'x'}),
    ('delta', {'task_id': 't', 'sequence': 1, 'event': {}}),
])
def test_carried_evidence_reference(kind, event):
    assert (life._carried_evidence_reference(kind, event)
            == life._python_carried_evidence_reference(kind, event))


@pytest.mark.parametrize('kind', ['messages_snapshot', 'delta', 'tool_compacted'])
@pytest.mark.parametrize('task_event', [
    None,
    {'task_id': 't', 'sequence': 3, 'event': {'x': 1}},
    {'task_id': '', 'sequence': 3, 'event': {}},
])
def test_projection_update_event_payload(kind, task_event):
    native = life._projection_update_event_payload(
        'running', kind, {'type': kind}, task_event)
    oracle = life._python_projection_update_event_payload(
        'running', kind, {'type': kind}, task_event)
    assert native == oracle


def _patch(previous, projection, *, base_revision, target_revision):
    return {'previous': previous, 'projection': projection,
            'base': base_revision, 'target': target_revision}


@pytest.mark.parametrize('slim', [False, True])
def test_frame_projection_patch(slim):
    previous = {'content': 'old', 'thinking': 't', 'x': 1}
    projection = {'content': 'new', 'thinking': 't2', 'segments': []}
    native = life._frame_projection_patch(
        previous, projection, slim=slim, base_revision=4)
    oracle = life._python_frame_projection_patch(
        previous, projection, slim=slim, base_revision=4)
    # The production builder is imported, so compare shape and arguments.
    assert native['projection_patch'] == oracle['projection_patch']
    assert native.get('projection_segments_stable') == oracle.get(
        'projection_segments_stable')
