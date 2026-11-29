"""The native cancellation envelope is byte-identical to its Python oracle."""
from __future__ import annotations

import pytest

from lib.conversation_sync import worker_control
from lib.durable_worker import WorkerProtocolError

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(worker_control._native is None,
                       reason='native conversation-sync extension absent'),
]


@pytest.mark.parametrize('reason,detail', [
    ('', ''), ('', 'ignored'), ('user_stop', ''), ('worker_exit', 'signal 15'),
    ('user_stop', 'steer 中文\nline'),
])
def test_encode_matches_python(reason, detail):
    assert (worker_control.encode_cancellation(reason, detail)
            == worker_control._python_encode_cancellation(reason, detail))


@pytest.mark.parametrize('value', [
    '', 'user_stop', 'worker_exit',
    '{"contract":"tofu.conversation-cancel/v1","reason":"user_stop","detail":"x"}',
    '{"contract":"tofu.conversation-cancel/v1","reason":"worker_exit","detail":""}',
])
def test_decode_matches_python(value):
    assert (worker_control.decode_cancellation(value)
            == worker_control._python_decode_cancellation(value))


def test_invalid_envelopes_raise_the_same_protocol_error():
    for value in (
        '{',
        '{}',
        '{"contract":"other","reason":"x","detail":""}',
        '{"contract":"tofu.conversation-cancel/v1","reason":"","detail":""}',
    ):
        with pytest.raises(WorkerProtocolError):
            worker_control.decode_cancellation(value)
        with pytest.raises(WorkerProtocolError):
            worker_control._python_decode_cancellation(value)
    with pytest.raises(TypeError):
        worker_control.encode_cancellation(1, '')
