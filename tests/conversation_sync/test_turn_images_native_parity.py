"""Single-path Rust Turn-image decoding and owner-scope hashing."""
from __future__ import annotations

import base64
import hashlib

import pytest

from lib.conversation_sync import turn_images
from lib.storage.errors import StorageError

pytestmark = pytest.mark.unit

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


@pytest.mark.parametrize('mime,raw', IMAGES.items())
def test_valid_payloads_rust(mime, raw):
    encoded = base64.b64encode(raw).decode('ascii')
    decoded = turn_images.decode_stored_turn_image(encoded)
    assert decoded.content == raw
    assert decoded.media_type == mime
    assert decoded.digest == hashlib.sha256(raw).hexdigest()


@pytest.mark.parametrize('value', [
    '',
    'not base64!',
    base64.b64encode(b'plain text, not an image').decode('ascii'),
    'aGVsbG8',
    'aGVs bG8=',
    '日本語',
])
def test_corrupt_payloads_report_integrity_error(value):
    code, _ = _error(lambda: turn_images.decode_stored_turn_image(value))
    assert code == 'database_integrity'


def test_non_string_input_reports_integrity_error():
    for value in (None, b'\x89PNG', 7):
        code, _ = _error(lambda: turn_images.decode_stored_turn_image(value))
        assert code == 'database_integrity'


def test_owner_scope_matches_blake2s_personalized_vectors():
    for uid, conv in ((1, 'conv-1'), (42, 'conv:42'), (99, '对话')):
        expected = hashlib.blake2s(
            f'{uid}\0{conv}'.encode('utf-8'), digest_size=12, person=b'tofuimg',
        ).hexdigest()
        assert turn_images.turn_image_owner_scope(uid, conv) == expected
    with pytest.raises(ValueError):
        turn_images.turn_image_owner_scope(0, 'conv-1')
    with pytest.raises(ValueError):
        turn_images.turn_image_owner_scope(1, '')
