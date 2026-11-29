"""The native cursor codec is byte-identical to its Python oracle."""
from __future__ import annotations

import pytest

from lib.conversation_sync import cursor

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(cursor._native is None, reason='native cursor extension absent'),
]

EPOCH = '0123456789abcdef'
DIGEST = 'fedcba9876543210'


@pytest.mark.parametrize('sequence', [0, 1, 35, 36, 1295, 2**40])
@pytest.mark.parametrize('digest', ['', DIGEST])
def test_encode_matches_python(sequence, digest):
    position = cursor.ReplayPosition(sequence, EPOCH, digest)
    assert (cursor.encode_cursor('conv', 7, position)
            == cursor._python_encode_cursor('conv', 7, position))


def test_decode_and_hints_match_python_across_forms():
    positions = [
        cursor.ReplayPosition(0, EPOCH, ''),
        cursor.ReplayPosition(42, EPOCH, DIGEST),
    ]
    for position in positions:
        encoded = cursor._python_encode_cursor('conv', 7, position)
        assert cursor.decode_cursor('conv', 7, encoded) == cursor._python_decode_cursor(
            'conv', 7, encoded)
    for sequence in (0, 9, 1295):
        hint = cursor._python_encode_sequence_hint('conv', 7, sequence)
        assert cursor.encode_sequence_hint('conv', 7, sequence) == hint
        assert cursor.decode_sequence_hint('conv', 7, hint) == sequence
    assert cursor.stream_start_cursor('conv', 7) == cursor._python_stream_start_cursor(
        'conv', 7)


def test_invalid_inputs_fail_the_same_way():
    for value in ('', None, 'c2.bad', 'c1.bad.0', 'x' * 129):
        if value in ('', None):
            assert cursor.decode_cursor('conv', 7, value) == cursor.STREAM_START
            continue
        with pytest.raises(cursor.ConversationCursorError):
            cursor.decode_cursor('conv', 7, value)
        with pytest.raises(cursor.ConversationCursorError):
            cursor._python_decode_cursor('conv', 7, value)
    with pytest.raises(ValueError):
        cursor.encode_cursor('conv', 7, cursor.ReplayPosition(1, 'short', ''))
    with pytest.raises(ValueError):
        cursor._python_encode_cursor('conv', 7, cursor.ReplayPosition(1, 'short', ''))


def test_lineage_values_match_python():
    for value in (EPOCH, DIGEST, 'short', 'g' * 64, 7, None):
        expected = cursor._python_is_lineage_value(value)
        assert cursor.is_lineage_value(value) is expected
