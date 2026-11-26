"""iLink FILE and IMAGE items plus encrypted CDN transfer, separate from bot credentials."""
from __future__ import annotations

import base64
import binascii
import hashlib
import mimetypes
import re
import secrets
from collections.abc import Mapping
from pathlib import Path
from typing import Any
from urllib.parse import urlencode, urlsplit

from cryptography.hazmat.primitives import padding
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

from lib.channels.bots.platform import failure
from lib.channels.media import safe_media_name
from lib.channels.model import ChannelMedia, WECHAT
from lib.channels.wechat import admission, protocol
from lib.agent_core.storage_errors import StorageError
from lib.http_transport.client import http_request


def _cdn_url(full: object, path: str, **params: str) -> str:
    if not full:
        return f'{WECHAT["cdnBase"]}/{path}?{urlencode(params)}'
    if not isinstance(full, str) or not full.startswith('https://') or any(c.isspace() for c in full):
        raise ValueError('Unexpected 微信 CDN URL')
    parsed = urlsplit(full)
    if (parsed.netloc != urlsplit(WECHAT['cdnBase']).netloc or parsed.fragment or '\\' in full):
        raise ValueError('Unexpected 微信 CDN URL')
    return full


def _padded_size(size: int) -> int:
    return (size // 16 + 1) * 16


# image_item.aeskey is 32 hex characters (pinned protocol, docs/CHANNELS.md C12).
_HEX_KEY_RE = re.compile(r'^[0-9a-fA-F]{32}$')
_IMAGE_SUFFIX = {'image/png': '.png', 'image/jpeg': '.jpg', 'image/gif': '.gif',
                 'image/webp': '.webp', 'image/bmp': '.bmp'}
_FILE_DOWNLOAD_FAILURE = '微信 CDN original could not be downloaded or decoded'


def upload(http, api: str, token: str, peer: str, path: str, *, cdn=http_request, authorize=None) -> dict:
    """Return a FILE item, or a refusal. Until sendmessage, nothing reached the peer."""
    name = Path(path).name
    plain = Path(path).read_bytes()
    if not plain or not name or any(ord(c) < 32 or c in '\\\x7f' for c in name):
        return failure('attachment_rejected', '微信 requires a nonempty file with a safe name')
    key, filekey = secrets.token_bytes(16), secrets.token_hex(16)
    try:
        status, info = admission.request(http, 'POST', api + '/ilink/bot/getuploadurl',
                            headers=protocol.bot_headers(token), require_object=True, authorize=authorize,
                            body={'filekey': filekey, 'media_type': 3, 'to_user_id': peer,
                                  'rawsize': len(plain), 'filesize': _padded_size(len(plain)),
                                  'rawfilemd5': hashlib.md5(plain, usedforsecurity=False).hexdigest(),
                                  'aeskey': key.hex(), 'no_need_thumb': True, 'base_info': protocol.base_info()})
    except admission.RefusedBeforeWire as error:
        return error.receipt
    except StorageError:
        raise
    except Exception:
        return failure('not_connected', '微信 file upload setup did not complete; no file message sent')
    code = info.get('ret') or info.get('errcode') or 0
    if status in (401, 403) or code == WECHAT['sessionExpiredCode']:
        return failure('auth_failed', '微信 refused the bot token')
    if status >= 500:
        return failure('not_connected', '微信 file upload setup temporarily unavailable')
    if status != 200 or code or not (info.get('upload_param') or info.get('upload_full_url')):
        return failure('attachment_rejected', '微信 refused file upload setup')
    try:
        url = _cdn_url(info.get('upload_full_url'), 'upload',
                       encrypted_query_param=info.get('upload_param') or '', filekey=filekey)
    except ValueError:
        return failure('attachment_rejected', '微信 returned an untrusted file upload URL')
    pad = padding.PKCS7(128).padder()
    encrypt = Cipher(algorithms.AES(key), modes.ECB()).encryptor()
    encrypted = encrypt.update(pad.update(plain) + pad.finalize()) + encrypt.finalize()
    try:
        with admission.request(
                cdn, 'POST', url, authorize=authorize, data=encrypted,
                headers={'Content-Type': 'application/octet-stream'}, allow_redirects=False, stream=True) as response:
            if 300 <= response.status_code < 500:
                return failure('attachment_rejected', '微信 CDN refused the file upload')
            param = response.headers.get('x-encrypted-param')
            if response.status_code != 200 or not param:
                return failure('not_connected', '微信 CDN did not acknowledge the upload; no file message sent')
    except admission.RefusedBeforeWire as error:
        return error.receipt
    except StorageError:
        raise
    except Exception:
        return failure('not_connected', '微信 CDN upload did not complete; no file message sent')
    return {'type': 4, 'file_item': {'file_name': name, 'len': str(len(plain)),
                                    'media': {'encrypt_query_param': param, 'encrypt_type': 1,
                                              'aes_key': base64.b64encode(key.hex().encode()).decode()}}}


def _decode_key(token: str) -> bytes:
    """The 16-byte AES key of a CDN reference: base64 of 16 raw bytes or of 32 hex characters."""
    key = base64.b64decode(token, validate=True)
    if len(key) == 32:
        key = bytes.fromhex(key.decode('ascii'))
    if len(key) != 16:
        raise ValueError('key is not 16 bytes')
    return key


def _image_token(image: Mapping[str, Any], media: Mapping[str, Any]) -> str:
    """``image_item.aeskey`` (bare 32 hex) as a base64 key, else ``media.aes_key``.

    The downloader accepts base64 of 16 raw bytes or of 32 hex characters; a
    bare hex key must be base64-encoded first (files.download, pinned protocol
    docs/CHANNELS.md C12). An image with neither key is plaintext by protocol.
    """
    aeskey = image.get('aeskey')
    if aeskey is not None and not isinstance(aeskey, str):
        raise ValueError('aeskey is not a string')
    if isinstance(aeskey, str) and aeskey.strip():
        text = aeskey.strip()
        if not _HEX_KEY_RE.fullmatch(text):
            raise ValueError('aeskey is not a 32-character hex key')
        return base64.b64encode(bytes.fromhex(text)).decode('ascii')
    aes_key = media.get('aes_key')
    if aes_key is not None and not isinstance(aes_key, str):
        raise ValueError('media.aes_key is not a string')
    return aes_key.strip() if isinstance(aes_key, str) and aes_key.strip() else ''


def _image_name(item: Mapping[str, Any]) -> str:
    identity = item.get('msg_id')
    if identity in (None, ''):
        identity = item.get('create_time_ms')
    stem = f'image-{identity}' if identity not in (None, '') else 'image'
    # The knowledge parser prefers the bytes over the suffix; .jpg is only a
    # supported-image hint for an item that names no file.
    return safe_media_name(f'{stem}.jpg', 'image.jpg')


def normalize_image(item: object) -> ChannelMedia | None:
    """An iLink ``image_item`` (type 2) as a downloadable original (C9, C12).

    Pinned protocol facts: ``image_item.aeskey`` is a bare 32-character hex
    AES key and takes precedence over ``media.aes_key``; ``mid_size`` is the
    original ciphertext size; an image with no key is plaintext. A malformed
    frame is not flattened to ``[image]``: it becomes a ``failed`` media with
    the reason and a retry mark, so the turn shows why no image arrived.
    """
    if not isinstance(item, Mapping) or item.get('type') != 2:
        return None
    image = item.get('image_item')
    image = image if isinstance(image, Mapping) else {}
    media = image.get('media')
    media = media if isinstance(media, Mapping) else {}
    name = _image_name(item)

    def failed(detail: str) -> ChannelMedia:
        return ChannelMedia('image', name, status='failed', detail=detail, retryable=True)

    if not image:
        return failed('微信 image item carries no image_item payload')
    encrypt_type = media.get('encrypt_type')
    if encrypt_type not in (None, 1):
        return failed(f'微信 image uses an unsupported encryption type {encrypt_type!r}')
    try:
        token = _image_token(image, media)
        if token:
            _decode_key(token)
    except (ValueError, binascii.Error, UnicodeDecodeError) as error:
        return failed(f'微信 image AES key could not be decoded: {error}')
    full, param = media.get('full_url'), media.get('encrypt_query_param')
    if not (full or param):
        return failed('微信 image has no downloadable CDN reference')
    try:
        source = _cdn_url(full, 'download', encrypted_query_param=param or '')
    except ValueError:
        return failed('微信 image CDN reference is not a trusted download URL')
    mid = image.get('mid_size')
    cipher_bytes = int(mid) if isinstance(mid, int) and not isinstance(mid, bool) and mid > 0 else 0
    return ChannelMedia('image', name, source=source, token=token, cipher_bytes=cipher_bytes)


def normalize_file(item: object) -> ChannelMedia | None:
    if not isinstance(item, Mapping) or item.get('type') != 4:
        return None
    file = item.get('file_item')
    file = file if isinstance(file, Mapping) else {}
    name = safe_media_name(file.get('file_name'), 'attachment')
    media = file.get('media')
    media = media if isinstance(media, Mapping) else {}
    mime = mimetypes.guess_type(name)[0] or 'application/octet-stream'
    size = 0
    try:
        size = int(str(file.get('len')))
        if size < 0 or not media.get('aes_key') or media.get('encrypt_type', 1) != 1:
            raise ValueError
        if not (media.get('full_url') or media.get('encrypt_query_param')):
            raise ValueError
        source = _cdn_url(media.get('full_url'), 'download',
                          encrypted_query_param=media.get('encrypt_query_param') or '')
        return ChannelMedia('file', name, mime, size, source=source, token=str(media['aes_key']))
    except (ValueError, TypeError):
        return ChannelMedia('file', name, mime, max(0, size), status='failed',
                            detail='微信 file is missing a supported encrypted download reference or length')


def normalize_media(item: object) -> ChannelMedia | None:
    """The downloadable original of an inbound item: a FILE (4) or IMAGE (2)."""
    return normalize_file(item) or normalize_image(item)


def _image_result(item: ChannelMedia, path: str) -> dict:
    """A downloaded image's bytes decide its MIME and stored suffix (C9)."""
    from lib.knowledge.assets import detect_image_mime
    with open(path, 'rb') as handle:
        mime = detect_image_mime(handle.read(32))
    stem = Path(item.name).stem or 'image'
    name = stem + _IMAGE_SUFFIX.get(mime, '.bin')
    return {'ok': True, 'contentType': mime, 'name': safe_media_name(name, item.name)}


def _download_plain(item: ChannelMedia, path: str, url: str, cdn) -> dict:
    """An image with no AES key is plaintext CDN bytes, per the pinned protocol."""
    total = 0
    with cdn('GET', url, allow_redirects=False, stream=True) as response:
        if response.status_code != 200:
            return _download_failure(f'微信 CDN image could not be downloaded (HTTP {response.status_code})')
        with open(path, 'xb') as target:
            for chunk in response.iter_content(65536):
                total += len(chunk)
                target.write(chunk)
    if total <= 0:
        return _download_failure('微信 CDN image is empty')
    return _image_result(item, path)


def _download_failure(detail: str) -> dict:
    return {'ok': False, 'detail': detail, 'retryable': True}


def download(item: ChannelMedia, path: str, *, cdn=http_request) -> dict:
    """Check framing, length and padding; iLink ECB provides no authenticity tag.

    A FILE must carry ``size_bytes`` plaintext bytes; an IMAGE may declare
    ``mid_size`` ciphertext bytes and its plaintext length is then learned
    from the decrypted stream. Image failures keep a readable reason and a
    retry mark; FILE failures retain their historical generic reason.
    """
    is_image = item.kind == 'image'

    def failed(detail: str) -> dict:
        return {'ok': False, 'detail': detail, 'retryable': True} if is_image else {
            'ok': False, 'detail': _FILE_DOWNLOAD_FAILURE}

    if not item.source:
        return failed('微信 image has no downloadable CDN reference')
    try:
        url = _cdn_url(item.source, 'download')
    except ValueError:
        return failed('微信 image CDN reference is not a trusted download URL')
    if is_image and not item.token:
        try:
            return _download_plain(item, path, url, cdn)
        except OSError:
            return failed('微信 CDN image could not be written')
    try:
        key = _decode_key(item.token)
    except (ValueError, binascii.Error, UnicodeDecodeError):
        return failed('微信 image AES key could not be decoded')
    try:
        expected = (int(item.cipher_bytes) if is_image and item.cipher_bytes > 0
                    else None) if is_image else _padded_size(item.size_bytes)
        decrypt = Cipher(algorithms.AES(key), modes.ECB()).decryptor()
        unpad = padding.PKCS7(128).unpadder()
        total = 0
        with cdn('GET', url, allow_redirects=False, stream=True) as response:
            if response.status_code != 200:
                return failed(f'微信 CDN image could not be downloaded (HTTP {response.status_code})')
            with open(path, 'xb') as target:
                for chunk in response.iter_content(65536):
                    total += len(chunk)
                    if expected is not None and total > expected:
                        return failed('微信 CDN image is larger than its declared ciphertext length')
                    target.write(unpad.update(decrypt.update(chunk)))
                if expected is not None and total != expected:
                    return failed('微信 CDN image size does not match its declared ciphertext length')
                target.write(unpad.update(decrypt.finalize()) + unpad.finalize())
                if target.tell() <= 0:
                    return failed('微信 CDN image decrypted to an empty file')
                if not is_image and target.tell() != item.size_bytes:
                    raise ValueError
                if expected is None and total % 16:
                    return failed('微信 CDN image ciphertext is not a full AES block')
        return _image_result(item, path) if is_image else {'ok': True, 'contentType': item.mime_type}
    except (ValueError, binascii.Error, OSError, UnicodeDecodeError):
        return failed('微信 CDN image could not be decrypted')
