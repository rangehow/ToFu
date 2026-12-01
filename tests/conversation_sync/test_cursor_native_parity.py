"""Single-path Rust cursor codec contract tests."""
from __future__ import annotations

import pytest

from lib.conversation_sync import cursor

pytestmark = pytest.mark.unit

EPOCH = '0123456789abcdef'
DIGEST = 'fedcba9876543210'


@pytest.mark.parametrize('sequence', [0, 1, 35, 36, 1295, 2**40])
@pytest.mark.parametrize('digest', ['', DIGEST])
def test_cursor_roundtrip_rust(sequence, digest):
    position = cursor.ReplayPosition(sequence, EPOCH, digest)
    encoded = cursor.encode_cursor('conv', 7, position)
    assert encoded.startswith('c2.')
    assert cursor.decode_cursor('conv', 7, encoded) == position


def test_decode_hints_and_stream_start_rust():
    for sequence in (0, 9, 1295):
        hint = cursor.encode_sequence_hint('conv', 7, sequence)
        assert hint.startswith('c1.')
        assert cursor.decode_sequence_hint('conv', 7, hint) == sequence
    start = cursor.stream_start_cursor('conv', 7)
    assert start == cursor.encode_sequence_hint('conv', 7, 0)
    assert cursor.decode_sequence_hint('conv', 7, start) == 0


def test_invalid_inputs_fail_closed():
    for value in ('', None, 'c2.bad', 'c1.bad.0', 'x' * 129):
        if value in ('', None):
            assert cursor.decode_cursor('conv', 7, value) == cursor.STREAM_START
            continue
        with pytest.raises(cursor.ConversationCursorError):
            cursor.decode_cursor('conv', 7, value)
    with pytest.raises(ValueError):
        cursor.encode_cursor('conv', 7, cursor.ReplayPosition(1, 'short', ''))


def test_lineage_values_rust():
    for value, expected in (
        (EPOCH, True),
        (DIGEST, True),
        ('short', False),
        ('g' * 64, False),
        (7, False),
        (None, False),
    ):
        assert cursor.is_lineage_value(value) is expected
