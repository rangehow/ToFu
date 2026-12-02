"""Single-path Rust worker-control cancellation envelope tests."""
from __future__ import annotations

import pytest

from lib.conversation_sync import worker_control
from lib.durable_worker import WorkerProtocolError

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('reason,detail,expected', [
    ('', '', 'user_stop'),
    ('', 'ignored', 'user_stop'),
    ('user_stop', '', '{"contract":"tofu.conversation-cancel/v1","reason":"user_stop","detail":""}'),
    ('worker_exit', 'signal 15',
     '{"contract":"tofu.conversation-cancel/v1","reason":"worker_exit","detail":"signal 15"}'),
    ('user_stop', 'steer 中文\nline',
     '{"contract":"tofu.conversation-cancel/v1","reason":"user_stop","detail":"steer 中文\\nline"}'),
])
def test_encode_rust(reason, detail, expected):
    encoded = worker_control.encode_cancellation(reason, detail)
    assert encoded == expected
    if reason:
        assert worker_control.decode_cancellation(encoded) == (reason, detail)


@pytest.mark.parametrize('value,expected', [
    ('', ('', '')),
    ('user_stop', ('', '')),
    ('worker_exit', ('worker_exit', '')),
    ('{"contract":"tofu.conversation-cancel/v1","reason":"user_stop","detail":"x"}',
     ('user_stop', 'x')),
    ('{"contract":"tofu.conversation-cancel/v1","reason":"worker_exit","detail":""}',
     ('worker_exit', '')),
])
def test_decode_rust(value, expected):
    assert worker_control.decode_cancellation(value) == expected


def test_invalid_envelopes_raise_protocol_error():
    for value in (
        '{',
        '{}',
        '{"contract":"other","reason":"x","detail":""}',
        '{"contract":"tofu.conversation-cancel/v1","reason":"","detail":""}',
    ):
        with pytest.raises(WorkerProtocolError):
            worker_control.decode_cancellation(value)
    with pytest.raises(TypeError):
        worker_control.encode_cancellation(1, '')
