"""Native pending-rerun queue matches dict semantics and single-flight behavior."""
from __future__ import annotations

import pytest

from lib.scheduler import manager

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]


def test_pending_reruns_match_dict_semantics():
    queue = manager._native.PendingReruns()
    assert len(queue) == 0
    assert queue.take('a') is None
    assert queue.contains('a') is False
    first = {'id': 'a', 'n': 1}
    second = {'id': 'a', 'n': 2}
    assert queue.put('a', first) is None
    assert queue.contains('a') is True and len(queue) == 1
    assert queue.put('a', second) is first
    assert len(queue) == 1
    assert queue.take('a') is second
    assert queue.take('a') is None
    assert len(queue) == 0
    queue.put('b', {'id': 'b'})
    queue.put('c', {'id': 'c'})
    queue.clear()
    assert len(queue) == 0

