"""Encrypted, database-free persistence for model-routing v2 access (Rust-backed envelope)."""

from __future__ import annotations

import json
import os
from pathlib import Path
import threading
from typing import Mapping
import uuid

from cryptography.fernet import Fernet, InvalidToken

from lib.billing import _rust_bridge
from tofu_agent.models import AgentConfigurationError, ModelRoutingConfig

_SCHEMA_VERSION = 2
_CONFIG_KEY_ENV = 'TOFU_AGENT_CONFIG_KEY'
_MAX_CONFIG_BYTES = 2 * 1024 * 1024


class ModelRoutingStoreError(AgentConfigurationError):
    """The encrypted model-routing settings could not be read or written."""


def default_model_routing_config_path(environ: Mapping[str, str] | None = None) -> Path:
    source = os.environ if environ is None else environ
    res = _rust_bridge.call('agent_default_config_path', {'environ': {k: str(source.get(k) or '') for k in ('TOFU_AGENT_CONFIG_PATH', 'XDG_CONFIG_HOME', 'APPDATA')}, 'is_nt': os.name == 'nt'}, strict=True)
    if res['kind'] == 'explicit':
        return Path(res['base']).expanduser()
    if res['kind'] in ('xdg', 'appdata'):
        return Path(res['base']).expanduser() / 'tofu-agent' / 'model-routing.json'
    return Path.home() / '.config' / 'tofu-agent' / 'model-routing.json'


def secret_hint(value: str) -> str:
    return _rust_bridge.call('agent_secret_hint', {'value': value}, sanitize=True)


class ModelRoutingSettingsStore:
    def __init__(self, path: str | os.PathLike[str] | None = None, *, environ: Mapping[str, str] | None = None) -> None:
        self.environ = os.environ if environ is None else environ
        self.path = Path(path).expanduser() if path is not None else default_model_routing_config_path(self.environ)
        self.key_path = self.path.with_name(f'.{self.path.name}.key')
        self._lock = threading.RLock()

    @property
    def exists(self) -> bool:
        return self.path.is_file()

    def _ensure_parent(self) -> None:
        try:
            self.path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        except OSError as exc:
            raise ModelRoutingStoreError('model-routing settings directory could not be created') from exc

    @staticmethod
    def _tighten_permissions(path: Path) -> None:
        try:
            if (path.stat().st_mode & 0o777) & 0o077:
                os.chmod(path, 0o600)
        except OSError as exc:
            raise ModelRoutingStoreError('model-routing settings permissions could not be secured') from exc

    def _atomic_write(self, path: Path, payload: bytes) -> None:
        self._ensure_parent()
        temporary = path.with_name(f'.{path.name}.{os.getpid()}.{uuid.uuid4().hex}.tmp')
        fd: int | None = None
        try:
            fd = os.open(str(temporary), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            rem = memoryview(payload)
            while rem:
                written = os.write(fd, rem)
                if written <= 0:
                    raise OSError('model-routing settings write made no progress')
                rem = rem[written:]
            os.fsync(fd)
            os.close(fd)
            fd = None
            os.replace(temporary, path)
            os.chmod(path, 0o600)
            try:
                dfd = os.open(str(path.parent), os.O_RDONLY)
            except OSError:
                dfd = None
            if dfd is not None:
                try:
                    os.fsync(dfd)
                finally:
                    os.close(dfd)
        except OSError as exc:
            raise ModelRoutingStoreError('model-routing settings could not be written atomically') from exc
        finally:
            if fd is not None:
                os.close(fd)
            try:
                temporary.unlink(missing_ok=True)
            except OSError:
                pass

    def _configured_key(self) -> bytes | None:
        value = str(self.environ.get(_CONFIG_KEY_ENV) or '').strip()
        return value.encode('ascii') if value else None

    def _key_material(self, *, create: bool) -> bytes:
        if (configured := self._configured_key()) is not None:
            return configured
        if self.key_path.is_file():
            self._tighten_permissions(self.key_path)
            try:
                if self.key_path.stat().st_size > 4096:
                    raise ModelRoutingStoreError('model-routing encryption key file is unexpectedly large')
                return self.key_path.read_bytes().strip()
            except OSError as exc:
                raise ModelRoutingStoreError('model-routing encryption key could not be read') from exc
        if not create:
            raise ModelRoutingStoreError('model-routing encryption key is missing; re-save the access from /setup or restore its adjacent key file')
        key = Fernet.generate_key()
        self._atomic_write(self.key_path, key + b'\n')
        return key

    def _fernet(self, *, create: bool) -> Fernet:
        try:
            return Fernet(self._key_material(create=create))
        except ModelRoutingStoreError:
            raise
        except (TypeError, ValueError) as exc:
            raise ModelRoutingStoreError(f'{_CONFIG_KEY_ENV} or the adjacent key file is invalid') from exc

    def load(self) -> ModelRoutingConfig | None:
        with self._lock:
            if not self.path.is_file():
                return None
            self._tighten_permissions(self.path)
            try:
                if self.path.stat().st_size > _MAX_CONFIG_BYTES:
                    raise ModelRoutingStoreError('model-routing settings file is unexpectedly large')
                document = json.loads(self.path.read_text(encoding='utf-8'))
            except ModelRoutingStoreError:
                raise
            except (OSError, UnicodeError, json.JSONDecodeError) as exc:
                raise ModelRoutingStoreError('model-routing settings file is unreadable or invalid JSON') from exc
            outer = _rust_bridge.call('agent_validate_store_envelope', {'stage': 'outer', 'document': document}, sanitize=True)
            try:
                secrets = json.loads(self._fernet(create=False).decrypt(outer['ciphertext'].encode('ascii')).decode('utf-8'))
            except ModelRoutingStoreError:
                raise
            except (InvalidToken, UnicodeError, ValueError, TypeError, json.JSONDecodeError) as exc:
                raise ModelRoutingStoreError('model-routing secrets could not be decrypted') from exc
            inner = _rust_bridge.call('agent_validate_store_envelope', {'stage': 'inner', 'secrets': secrets}, sanitize=True)
            return ModelRoutingConfig(document=outer['document'], model=outer['model'], routing=outer['routing'], credential_secrets=inner['credential_secrets'])

    def save(self, model_routing: ModelRoutingConfig) -> None:
        if not isinstance(model_routing, ModelRoutingConfig):
            raise TypeError('model_routing must be ModelRoutingConfig')
        with self._lock:
            secret_payload = _rust_bridge.call('agent_build_store_document', {'stage': 'secret', 'credential_secrets': dict(model_routing.credential_secrets)}, strict=True)
            ciphertext = self._fernet(create=True).encrypt(secret_payload.encode('utf-8')).decode('ascii')
            encoded_str = _rust_bridge.call('agent_build_store_document', {'stage': 'outer', 'document': dict(model_routing.document), 'model': dict(model_routing.model), 'routing': dict(model_routing.routing), 'ciphertext': ciphertext}, strict=True)
            self._atomic_write(self.path, encoded_str.encode('utf-8'))

    def delete(self) -> bool:
        with self._lock:
            try:
                self.path.unlink()
                return True
            except FileNotFoundError:
                return False
            except OSError as exc:
                raise ModelRoutingStoreError('model-routing settings could not be removed') from exc


__all__ = ['ModelRoutingSettingsStore', 'ModelRoutingStoreError', 'default_model_routing_config_path', 'secret_hint']
