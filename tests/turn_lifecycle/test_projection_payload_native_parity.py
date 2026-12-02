"""Single-path Rust projection payload/patch helpers (zero Python fallback)."""
from __future__ import annotations

import pytest

from lib import turn_lifecycle as life

pytestmark = [pytest.mark.unit]


def test_python_payload_fallbacks_are_deleted():
    for name in (
        '_python_carried_evidence_reference',
        '_python_projection_update_event_payload',
        '_python_frame_projection_patch',
    ):
        assert not hasattr(life, name)


@pytest.mark.parametrize('kind,event,expected', [
    ('messages_snapshot', None, None),
    ('messages_snapshot', {}, None),
    ('messages_snapshot', {'task_id': 't', 'sequence': 0, 'event': {}}, {'taskId': 't', 'sequence': 0}),
    ('messages_snapshot', {'task_id': '', 'sequence': 0, 'event': {}}, None),
    ('messages_snapshot', {'task_id': 't', 'sequence': -1, 'event': {}}, None),
    ('messages_snapshot', {'task_id': 't', 'sequence': True, 'event': {}}, None),
    ('messages_snapshot', {'task_id': 't', 'sequence': 1, 'event': 'x'}, None),
    ('delta', {'task_id': 't', 'sequence': 1, 'event': {}}, None),
])
def test_carried_evidence_reference(kind, event, expected):
    assert life._carried_evidence_reference(kind, event) == expected


@pytest.mark.parametrize('kind,task_event,expects_ref,expects_inline', [
    ('messages_snapshot', None, False, True),
    ('messages_snapshot', {'task_id': 't', 'sequence': 3, 'event': {'x': 1}}, True, False),
    ('messages_snapshot', {'task_id': '', 'sequence': 3, 'event': {}}, False, True),
    ('delta', {'task_id': 't', 'sequence': 3, 'event': {'x': 1}}, False, False),
    ('tool_compacted', {'task_id': 't', 'sequence': 3, 'event': {'x': 1}}, False, True),
])
def test_projection_update_event_payload(kind, task_event, expects_ref, expects_inline):
    result = life._projection_update_event_payload('running', kind, {'type': kind}, task_event)
    assert result['phase'] == 'running'
    assert result['updateKind'] == kind
    assert (life.ATTEMPT_EVIDENCE_REFERENCE_KEY in result) is expects_ref
    assert ('event' in result) is expects_inline


@pytest.mark.parametrize('slim', [False, True])
def test_frame_projection_patch(slim):
    previous = {'content': 'old', 'thinking': 't', 'x': 1}
    projection = {'content': 'new', 'thinking': 't2', 'segments': []}
    result = life._frame_projection_patch(
        previous, projection, slim=slim, base_revision=4)
    assert result['projection_patch']['baseRevision'] == 4
    assert result['projection_patch']['targetRevision'] == 5
    if slim:
        assert 'projection_segments_stable' not in result
    else:
        assert result['projection_segments_stable'] is True
