"""Inbound 微信 image items (iLink type 2): normalization, download and failures.

Pinned protocol facts (docs/CHANNELS.md C12):
``image_item.aeskey`` is a bare 32-character hex key that takes precedence over
``media.aes_key``; ``mid_size`` is the original ciphertext size; an image with
no key is plaintext. Images become C9 media, never an ``[image]`` placeholder.
"""
from __future__ import annotations

import base64
import json

import pytest
from cryptography.hazmat.primitives import padding
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

from lib.channels.bots import ids
from lib.channels.bots.session import BotSession
from lib.channels.wechat import files
from lib.channels.wechat.transport import WeChatTransport, normalize
from tests.channels.bot_fakes import WECHAT_TOKEN, ilink_message
from tests.channels.conftest import OWNER, ROUTER
from tests.channels.test_wechat_files import _response

pytestmark = pytest.mark.unit

PEER = 'owner@im.wechat'
CHAT = ids.thread_key('wechat', 'uid', PEER)
PNG = b'\x89PNG\r\n\x1a\n' + b'fixture image bytes'


@pytest.fixture
def binding(store, router):
    store.update_account('wechat', lambda account: {
        **account, 'enabled': True, 'appId': 'bot@im.bot', 'commandChat': str(CHAT),
        'identity': {'uid': PEER, 'name': ''},
        'credential': {'name': f'channel.u{OWNER}.wechat.token.fixture', 'managed': True}})
    return store


def encrypted(data: bytes, key: bytes) -> bytes:
    pad = padding.PKCS7(128).padder()
    encrypt = Cipher(algorithms.AES(key), modes.ECB()).encryptor()
    return encrypt.update(pad.update(data) + pad.finalize()) + encrypt.finalize()


def image_item(**image) -> dict:
    item = {'type': 2}
    if 'msg_id' in image:  # a common MessageItem field, not an image_item field
        item['msg_id'] = image.pop('msg_id')
    item['image_item'] = image
    return item


def test_image_item_normalizes_to_media_and_converts_the_bare_hex_aeskey():
    key = bytes(range(16))
    event = normalize(ilink_message(21, '', item_list=[image_item(
        msg_id='1', aeskey=key.hex(), mid_size=48,
        media={'encrypt_query_param': 'secret-ref', 'aes_key': 'base64-form-is-not-used',
               'encrypt_type': 1})]))
    assert event.text == ''  # no [image] placeholder for a real media item
    [media] = event.media
    assert (media.kind, media.name, media.status) == ('image', 'image-1.jpg', 'pending')
    # image_item.aeskey takes precedence and is base64 of the 16 raw key bytes.
    assert base64.b64decode(media.token) == key
    assert media.cipher_bytes == 48 and media.size_bytes == 0
    assert 'secret-ref' not in repr(media) and media.token not in repr(media)


def test_image_item_falls_back_to_media_aes_key_or_plaintext():
    media_key = base64.b64encode(b'k' * 16).decode('ascii')
    fallback = normalize(ilink_message(22, '', item_list=[image_item(
        media={'encrypt_query_param': 'ref', 'aes_key': media_key, 'encrypt_type': 1})]))
    assert fallback.media[0].token == media_key
    plaintext = normalize(ilink_message(23, '', item_list=[image_item(
        media={'encrypt_query_param': 'ref', 'encrypt_type': 1})]))
    assert plaintext.media[0].token == ''


@pytest.mark.parametrize('item, needle', [
    ({'type': 2}, 'no image_item payload'),
    (image_item(mid_size=16), 'no downloadable CDN reference'),
    (image_item(aeskey='g' * 32, media={'encrypt_query_param': 'ref'}), 'AES key could not be decoded'),
    (image_item(media={'encrypt_query_param': 'ref', 'aes_key': 'not base64'}), 'AES key could not be decoded'),
    (image_item(media={'encrypt_query_param': 'ref', 'encrypt_type': 2}), 'unsupported encryption type'),
    (image_item(media={'full_url': 'https://outside.example/image'}), 'not a trusted download URL'),
])
def test_image_normalization_failures_are_visible_and_retryable(item, needle):
    event = normalize(ilink_message(30, '', item_list=[item]))
    assert event.text == ''  # never silently [image]
    [media] = event.media
    assert (media.kind, media.status, media.retryable) == ('image', 'failed', True)
    assert needle in media.detail


def test_a_downloaded_image_becomes_a_turn_attachment(binding, dispatch, monkeypatch):
    key = b'i' * 16
    media = encrypted(PNG, key)
    reads = []

    def cdn(method, url, **opts):
        assert method == 'GET' and opts == {'allow_redirects': False, 'stream': True}
        reads.append(url)
        return _response(200, data=media)

    retained = {}

    def retain(path, filename, mime, *, user_id, origin):
        from pathlib import Path
        assert Path(path).read_bytes() == PNG
        retained.update(name=filename, mime=mime, user_id=user_id, origin=origin)
        return {'name': filename, 'mimeType': mime, 'sizeBytes': len(PNG),
                'attachmentId': 'att-image', 'status': 'ready'}

    monkeypatch.setattr('lib.media_attachments.ingest_received_file', retain)
    event = normalize(ilink_message(31, '', item_list=[image_item(
        msg_id='31', aeskey=key.hex(), mid_size=len(media),
        media={'encrypt_query_param': 'secret-ref', 'encrypt_type': 1})]))
    session = BotSession(OWNER, 'wechat', store=binding,
                         transport=WeChatTransport(lambda: WECHAT_TOKEN, cdn=cdn))
    session.deliver([event], {'cursor': 'next'})

    [call] = dispatch.to(ROUTER)
    [attachment] = call['message']['attachments']
    assert attachment['attachmentId'] == 'att-image'
    assert (attachment['mimeType'], attachment['sizeBytes']) == ('image/png', len(PNG))
    assert (retained['name'], retained['mime'], retained['user_id']) == (
        'image-31.png', 'image/png', OWNER)
    assert retained['origin']['channel'] == 'wechat'
    assert retained['origin']['eventId'].startswith(str(CHAT) + '/')
    assert '[image attached: image-31.png' in call['message']['content']
    assert len(reads) == 1 and 'secret-ref' in reads[0]
    assert 'secret-ref' not in json.dumps(call['message'], ensure_ascii=False)


@pytest.mark.parametrize('cut, needle', [
    ('http', 'HTTP 503'),
    ('short', 'does not match its declared ciphertext length'),
    ('padding', 'could not be decrypted'),
])
def test_image_download_failures_keep_a_retryable_reason(tmp_path, cut, needle):
    key = b'i' * 16
    ciphertext = encrypted(PNG, key)
    item = files.normalize_image(image_item(
        aeskey=key.hex(), mid_size=len(ciphertext), media={'encrypt_query_param': 'ref'}))
    if cut == 'short':
        ciphertext = ciphertext[:-16]
    if cut == 'padding':
        ciphertext = ciphertext[:-1] + bytes([ciphertext[-1] ^ 0xff])

    def cdn(*args, **kwargs):
        return _response(503) if cut == 'http' else _response(200, data=ciphertext)

    result = files.download(item, str(tmp_path / 'original'), cdn=cdn)
    assert result['ok'] is False and result['retryable'] is True
    assert needle in result['detail']


def test_image_download_reports_an_undecodable_key(tmp_path):
    from dataclasses import replace

    item = files.normalize_image(image_item(
        aeskey=(b'i' * 16).hex(), mid_size=32, media={'encrypt_query_param': 'ref'}))
    result = files.download(replace(item, token='not base64'), str(tmp_path / 'original'),
                            cdn=lambda *args, **kwargs: pytest.fail('undecodable key reached the CDN'))
    assert result['ok'] is False and result['retryable'] is True
    assert 'AES key could not be decoded' in result['detail']


def test_an_image_without_a_key_downloads_plaintext(tmp_path):
    item = files.normalize_image(image_item(media={'encrypt_query_param': 'ref'}))
    result = files.download(item, str(tmp_path / 'original'),
                            cdn=lambda *args, **kwargs: _response(200, data=PNG))
    assert result == {'ok': True, 'contentType': 'image/png', 'name': 'image.png'}
    assert (tmp_path / 'original').read_bytes() == PNG


def test_a_retryable_failure_is_retried_when_an_unrouted_event_is_replayed(store, tmp_path, monkeypatch):
    from lib.channels.media import resolve_event_media
    from tests.channels.conftest import make_event

    inbound = normalize(ilink_message(32, '', item_list=[image_item(
        msg_id='32', aeskey=(b'i' * 16).hex(), mid_size=32,
        media={'encrypt_query_param': 'ref'})]))
    event = make_event(thread=str(CHAT), external_id='1793934000032', text='', media=inbound.media)
    store.claim_event(event, 'candidate')
    calls = []

    class Port:
        def download_media(self, item, path):
            calls.append(item.kind)
            if len(calls) == 1:
                return {'ok': False, 'detail': 'temporary CDN refusal', 'retryable': True}
            from pathlib import Path
            Path(path).write_bytes(PNG)
            return {'ok': True, 'contentType': 'image/png', 'name': 'image-32.png'}

    def retain(path, filename, mime, *, user_id, origin):
        assert (filename, mime, user_id) == ('image-32.png', 'image/png', OWNER)
        return {'name': filename, 'mimeType': mime, 'sizeBytes': len(PNG), 'attachmentId': 'att-retry'}

    monkeypatch.setattr('lib.media_attachments.ingest_received_file', retain)
    first = resolve_event_media(store, event, None, Port())
    [failed] = first.media
    assert (failed.status, failed.retryable, failed.detail) == (
        'failed', True, 'temporary CDN refusal')
    recorded = {'media': [item.to_record() for item in first.media]}
    second = resolve_event_media(store, event, recorded, Port())
    [attached] = second.media
    assert (attached.status, attached.retryable, attached.attachment['attachmentId']) == (
        'attached', False, 'att-retry')
    assert calls == ['image', 'image']
