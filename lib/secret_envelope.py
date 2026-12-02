"""Authenticated encryption for secrets persisted by application domains (pure-Rust backed)."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import threading
from typing import Protocol

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.config_dir import config_path
from lib.log import get_logger


logger = get_logger(__name__)

_ENVIRONMENT_KEY = "TOFU_SECRET_ENCRYPTION_KEY"
_KEY_PATH = Path(config_path(".secret_encryption.key"))
_ENVELOPE_VERSION = 1
_STORAGE_PAYLOAD_VERSION = 1
_lock = threading.RLock()
_cached_key_fingerprint = ""
_cached_personal_key: tuple[Path, tuple[int, ...], bytes] | None = None


class _FernetCipher(Protocol):
    def encrypt(self, data: bytes) -> bytes: ...
    def decrypt(self, token: bytes) -> bytes: ...


_cached_fernet: _FernetCipher | None = None


class SecretEnvelopeError(RuntimeError):
    """The deployment key or an authenticated ciphertext is invalid."""


def _se_call(op: str, payload: dict):
    try:
        return _rust_call(op, payload, sanitize=True, strict=False)
    except RustRpcError as exc:
        if exc.error_type == 'SecretEnvelopeError':
            raise SecretEnvelopeError(exc.message) from None
        raise


def secret_hint(value: str) -> str:
    return str(_se_call('secret_env.hint', {'value': str(value or '')}))


def _read_or_create_personal_key() -> bytes:
    from cryptography.fernet import Fernet

    _KEY_PATH.parent.mkdir(parents=True, exist_ok=True)
    try:
        key = Fernet.generate_key()
        descriptor = os.open(
            str(_KEY_PATH), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    except FileExistsError:
        descriptor = None
    if descriptor is not None:
        try:
            os.write(descriptor, key)
            os.fsync(descriptor)
        finally:
            os.close(descriptor)
        logger.info("[SecretEnvelope] created personal deployment key")
        return key
    try:
        key = _KEY_PATH.read_bytes().strip()
    except OSError as exc:
        raise SecretEnvelopeError("secret encryption key could not be read") from exc
    try:
        mode = _KEY_PATH.stat().st_mode & 0o777
        if mode & 0o077:
            os.chmod(_KEY_PATH, 0o600)
            logger.warning("[SecretEnvelope] tightened personal key permissions to 0600")
    except OSError as exc:
        raise SecretEnvelopeError(
            "secret encryption key permissions could not be secured") from exc
    return key


def _key_file_identity(path: Path) -> tuple[int, ...]:
    info = os.stat(path)
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _personal_key() -> bytes:
    global _cached_personal_key
    path = _KEY_PATH
    with _lock:
        cached = _cached_personal_key
    if cached is not None and cached[0] == path:
        try:
            if _key_file_identity(path) == cached[1]:
                return cached[2]
        except OSError:
            pass
    try:
        observed = _key_file_identity(path)
    except OSError:
        observed = None
    key = _read_or_create_personal_key()
    if observed is not None:
        try:
            unchanged = _key_file_identity(path) == observed
        except OSError:
            unchanged = False
        if unchanged:
            with _lock:
                _cached_personal_key = (path, observed, key)
    return key


def _key_material() -> bytes:
    configured = os.environ.get(_ENVIRONMENT_KEY, "").strip()
    return configured.encode("ascii") if configured else _personal_key()


def _fernet() -> _FernetCipher:
    from cryptography.fernet import Fernet

    global _cached_fernet, _cached_key_fingerprint
    key = _key_material()
    fingerprint = hashlib.sha256(key).hexdigest()
    with _lock:
        if _cached_fernet is not None and fingerprint == _cached_key_fingerprint:
            return _cached_fernet
        try:
            cipher = Fernet(key)
        except (TypeError, ValueError) as exc:
            raise SecretEnvelopeError(
                f"{_ENVIRONMENT_KEY} is not a valid Fernet key") from exc
        _cached_fernet = cipher
        _cached_key_fingerprint = fingerprint
        return cipher


def _binding(*, purpose: str, owner_user_id: int, record_id: str) -> dict[str, object]:
    return dict(_se_call('secret_env.binding', {
        'purpose': str(purpose or ''),
        'owner_user_id': owner_user_id,
        'record_id': str(record_id or ''),
    }))


def seal_secret(
    value: str, *, purpose: str, owner_user_id: int, record_id: str,
) -> str:
    envelope = _binding(
        purpose=purpose, owner_user_id=owner_user_id, record_id=record_id)
    envelope["value"] = str(value or "")
    plaintext = json.dumps(
        envelope, ensure_ascii=False, separators=(",", ":"), sort_keys=True,
    ).encode("utf-8")
    return _fernet().encrypt(plaintext).decode("ascii")


def open_secret(
    ciphertext: str, *, purpose: str, owner_user_id: int, record_id: str,
) -> str:
    from cryptography.fernet import InvalidToken

    expected = _binding(
        purpose=purpose, owner_user_id=owner_user_id, record_id=record_id)
    try:
        raw = _fernet().decrypt(str(ciphertext or "").encode("ascii"))
        envelope = json.loads(raw.decode("utf-8"))
    except (InvalidToken, UnicodeError, ValueError, TypeError, json.JSONDecodeError) as exc:
        raise SecretEnvelopeError("stored secret could not be decrypted") from exc
    return str(_se_call('secret_env.verify', {
        'envelope': envelope, 'expected': expected, 'kind': 'secret',
    }))


class BoundPayloadCipher:
    """Reusable authenticated codec for potentially sensitive documents."""

    __slots__ = ("_cipher", "key_id")

    def __init__(self, cipher: _FernetCipher, key_id: str) -> None:
        self._cipher = cipher
        self.key_id = key_id

    @staticmethod
    def _binding(
        *, purpose: str, tenant_id: str, owner_user_id: int, record_id: str,
    ) -> dict[str, object]:
        return dict(_se_call('secret_env.bound_binding', {
            'purpose': str(purpose or ''),
            'tenant_id': str(tenant_id or ''),
            'owner_user_id': owner_user_id,
            'record_id': str(record_id or ''),
        }))

    def seal(
        self, value: str, *, purpose: str, tenant_id: str,
        owner_user_id: int, record_id: str,
    ) -> str:
        envelope = self._binding(
            purpose=purpose, tenant_id=tenant_id,
            owner_user_id=owner_user_id, record_id=record_id,
        )
        envelope["value"] = str(value)
        plaintext = json.dumps(
            envelope, ensure_ascii=False, separators=(",", ":"), sort_keys=True,
        ).encode("utf-8")
        return self._cipher.encrypt(plaintext).decode("ascii")

    def open(
        self, ciphertext: str, *, purpose: str, tenant_id: str,
        owner_user_id: int, record_id: str,
    ) -> str:
        from cryptography.fernet import InvalidToken

        expected = self._binding(
            purpose=purpose, tenant_id=tenant_id,
            owner_user_id=owner_user_id, record_id=record_id,
        )
        try:
            raw = self._cipher.decrypt(str(ciphertext or "").encode("ascii"))
            envelope = json.loads(raw.decode("utf-8"))
        except (InvalidToken, UnicodeError, ValueError, TypeError, json.JSONDecodeError) as exc:
            raise SecretEnvelopeError("stored payload could not be decrypted") from exc
        return str(_se_call('secret_env.verify', {
            'envelope': envelope, 'expected': expected, 'kind': 'payload',
        }))


def bound_payload_cipher() -> BoundPayloadCipher:
    cipher = _fernet()
    with _lock:
        key_id = _cached_key_fingerprint[:16]
    if len(key_id) != 16:
        raise SecretEnvelopeError("secret encryption key identity is invalid")
    return BoundPayloadCipher(cipher, key_id)


def reset_secret_envelope_for_test() -> None:
    global _cached_fernet, _cached_key_fingerprint, _cached_personal_key
    with _lock:
        _cached_fernet = None
        _cached_key_fingerprint = ""
        _cached_personal_key = None


__all__ = [
    "BoundPayloadCipher",
    "SecretEnvelopeError",
    "bound_payload_cipher",
    "open_secret",
    "reset_secret_envelope_for_test",
    "seal_secret",
    "secret_hint",
]
