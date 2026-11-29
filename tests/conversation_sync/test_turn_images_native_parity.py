"""Native Turn-image decoding matches the Python oracle byte for byte."""
from __future__ import annotations

import base64

import pytest

from lib.conversation_sync import turn_images
from lib.storage.errors import StorageError

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(turn_images._native is None,
                       reason='native conversation-sync extension absent'),
]

IMAGES = {
    'image/png': b'\x89PNG\r\n\x1a\n' + b'payload' * 20,
    'image/jpeg': b'\xff\xd8\xff\xe0' + b'payload' * 20,
    'image/gif': b'GIF89a' + b'payload' * 20,
    'image/webp': b'RIFF\x10\x00\x00\x00WEBP' + b'payload' * 20,
}


def _error(call):
    with pytest.raises(StorageError) as caught:
        call()
    return caught.value.code, str(caught.value)


@pytest.mark.parametrize('raw', IMAGES.values())
def test_valid_payloads_match_the_oracle(raw):
    encoded = base64.b64encode(raw).decode('ascii')
    native = turn_images.decode_stored_turn_image(encoded)
    oracle = turn_images._python_decode_stored_turn_image(encoded)
    assert native == oracle
    assert native.content == raw
    assert len(native.digest) == 64


@pytest.mark.parametrize('value', [
    '',
    'not base64!',
    base64.b64encode(b'plain text, not an image').decode('ascii'),
    'aGVsbG8',
    'aGVs bG8=',
    '日本語',
])
def test_corrupt_payloads_report_the_same_integrity_error(value):
    native = _error(lambda: turn_images.decode_stored_turn_image(value))
    oracle = _error(lambda: turn_images._python_decode_stored_turn_image(value))
    assert native == oracle
    assert native[0] == 'database_integrity'


def test_non_string_input_still_uses_the_oracle():
    for value in (None, b'\x89PNG', 7):
        native = _error(lambda: turn_images.decode_stored_turn_image(value))
        oracle = _error(
            lambda: turn_images._python_decode_stored_turn_image(value))
        assert native == oracle
