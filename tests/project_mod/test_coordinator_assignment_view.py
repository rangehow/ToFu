"""The default Coordinator assignment read drops only the background payload."""

import pytest

from lib.conversations.coordinator_tools import _summary_assignment_view

pytestmark = pytest.mark.unit


def test_summary_keeps_answer_and_receipt_but_not_background_output():
    view = {
        'assignmentId': 'a1',
        'execution': {
            'status': 'completed',
            'resultRevision': 7,
            'result': {
                'content': 'the Worker final answer',
                '_bgCommandInjects': [{'previews': [{'text': 'x' * 20_000}]}],
            },
        },
        'review': {'decision': 'accept'},
        'delivery': {'status': 'canonical'},
        'canonicalDelivery': True,
    }
    summary = _summary_assignment_view(view)
    assert summary['execution']['result']['content'] == 'the Worker final answer'
    assert summary['execution']['resultRevision'] == 7
    assert summary['review'] == {'decision': 'accept'}
    assert summary['delivery'] == {'status': 'canonical'}
    assert summary['canonicalDelivery'] is True
    assert '_bgCommandInjects' not in summary['execution']['result']
    # The service view is evidence; the projection never mutates it.
    assert view['execution']['result']['_bgCommandInjects']
