"""iLink FILE and IMAGE items plus encrypted CDN transfer (Rust normalization & URL validation)."""
from __future__ import annotations

import base64
import binascii
import hashlib
import mimetypes
import secrets
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from cryptography.hazmat.primitives import padding
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

from lib.agent_core.storage_errors import StorageError
from lib.channels._rust_bridge import call as _rust
from lib.channels.bots.platform import failure
from lib.channels.media import safe_media_name
from lib.channels.model import WECHAT, ChannelMedia
from lib.channels.wechat import admission, protocol
from lib.http_transport.client import http_request

_IMAGE_SUFFIX = {'image/png': '.png', 'image/jpeg': '.jpg', 'image/gif': '.gif',
                 'image/webp': '.webp', 'image/bmp': '.bmp'}
_FILE_DOWNLOAD_FAILURE = '微信 CDN original could not be downloaded or decoded'


def _cdn_url(full: object, path: str, **params: str) -> str:
    return _rust('channels.wechat.cdn_url', {'full': full, 'path': path, 'params': params})['url']


def _padded_size(size: int) -> int:
    return (size // 16 + 1) * 16


def _media_from_rust(data: dict[str, Any] | None) -> ChannelMedia | None:
    if data is None:
        return None
    return ChannelMedia(
        kind=data['kind'], name=data['name'], mime_type=data['mime_type'],
        size_bytes=data['size_bytes'], cipher_bytes=data['cipher_bytes'],
        source=data['source'], token=data['token'], status=data['status'],
        detail=data['detail'], retryable=data['retryable'])


def upload(http, api: str, token: str, peer: str, path: str, *, cdn=http_request, authorize=None) -> dict:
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
    key = base64.b64decode(token, validate=True)
    if len(key) == 32:
        key = bytes.fromhex(key.decode('ascii'))
    if len(key) != 16:
        raise ValueError('key is not 16 bytes')
    return key


def normalize_image(item: object) -> ChannelMedia | None:
    if not isinstance(item, Mapping):
        return None
    return _media_from_rust(_rust('channels.wechat.normalize_image', {'item': dict(item)})['media'])


def normalize_file(item: object) -> ChannelMedia | None:
    if not isinstance(item, Mapping):
        return None
    fobj = item.get('file_item')
    fname = safe_media_name(fobj.get('file_name') if isinstance(fobj, Mapping) else None, 'attachment')
    return _media_from_rust(_rust('channels.wechat.normalize_file', {
        'item': dict(item), 'guessed_mime': mimetypes.guess_type(fname)[0],
    })['media'])


def normalize_media(item: object) -> ChannelMedia | None:
    return normalize_file(item) or normalize_image(item)


def _image_result(item: ChannelMedia, path: str) -> dict:
    from lib.knowledge.assets import detect_image_mime
    with open(path, 'rb') as handle:
        mime = detect_image_mime(handle.read(32))
    stem = Path(item.name).stem or 'image'
    return {'ok': True, 'contentType': mime, 'name': safe_media_name(stem + _IMAGE_SUFFIX.get(mime, '.bin'), item.name)}


def _download_plain(item: ChannelMedia, path: str, url: str, cdn) -> dict:
    total = 0
    with cdn('GET', url, allow_redirects=False, stream=True) as response:
        if response.status_code != 200:
            return {'ok': False, 'detail': f'微信 CDN image could not be downloaded (HTTP {response.status_code})',
                    'retryable': True}
        with open(path, 'xb') as target:
            for chunk in response.iter_content(65536):
                total += len(chunk)
                target.write(chunk)
    if total <= 0:
        return {'ok': False, 'detail': '微信 CDN image is empty', 'retryable': True}
    return _image_result(item, path)


def download(item: ChannelMedia, path: str, *, cdn=http_request) -> dict:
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
        expected = (int(item.cipher_bytes) if item.cipher_bytes > 0 else None) if is_image else _padded_size(item.size_bytes)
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
