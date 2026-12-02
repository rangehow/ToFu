"""lib/credentials_vault.py — The operator credential vault (pure-Rust backed)."""

from __future__ import annotations

import os
from pathlib import Path
import threading
import time
from typing import Optional

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.config_dir import config_path
from lib.error_envelope import BadRequest
from lib.json_store import locked_path, read_json, update_json_atomic
from lib.log import audit_log, get_logger

logger = get_logger(__name__)

__all__ = [
    'set_entry',
    'create_entry',
    'get_entry',
    'delete_entry',
    'list_entries',
    'has_entry',
    'bootstrap_from_legacy',
    'normalize_name',
    'env_var_name',
    'is_channel_entry',
    'resolve_run_command_env',
    'run_command_credential_revisions',
    'RecordedCredentialUnavailable',
    'resolve_recorded_run_command_env',
    'resolve_exec_env',
    'exec_env_overlay',
    'build_vault_index',
]

_STORE_PATH = Path(config_path('credentials_vault.json'))
_KEY_PATH = Path(config_path('.credentials_vault.key'))
_STORE_VERSION = 1
_MAX_VALUE_BYTES = 8192
SKILL_ENTRY_PREFIX = 'skill.'
CHANNEL_ENTRY_PREFIX = 'channel.'
_RESERVED_ENTRY_PREFIXES = (SKILL_ENTRY_PREFIX, CHANNEL_ENTRY_PREFIX)

_lock = threading.RLock()
_fernet = None


def _vault_call(op: str, payload: dict):
    try:
        return _rust_call(op, payload, sanitize=True, strict=False)
    except RustRpcError as exc:
        if exc.error_type == 'BadRequest':
            raise BadRequest(exc.message, field=exc.extra.get('field')) from None
        raise


def normalize_name(name: str) -> str:
    return str(_vault_call('vault.normalize_name', {'name': str(name or '')}))


def _hint(value: str) -> str:
    return str(_vault_call('vault.hint', {'value': str(value or '')}))


def _load_fernet():
    global _fernet
    if _fernet is not None:
        return _fernet
    with _lock, locked_path(_KEY_PATH):
        if _fernet is not None:
            return _fernet
        from cryptography.fernet import Fernet
        if _KEY_PATH.exists():
            raw = _KEY_PATH.read_bytes().strip()
            try:
                _fernet = Fernet(raw)
            except (ValueError, TypeError) as e:
                logger.error('[Vault] key file %s is unreadable (%s) — NOT '
                             'minting a replacement (that would orphan every '
                             'stored credential). Fix or delete it manually.',
                             _KEY_PATH, e)
                raise
        else:
            key = Fernet.generate_key()
            _KEY_PATH.parent.mkdir(parents=True, exist_ok=True)
            fd = os.open(str(_KEY_PATH), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            try:
                with os.fdopen(fd, 'wb', closefd=False) as stream:
                    stream.write(key)
                    stream.flush()
                    os.fsync(fd)
            finally:
                os.close(fd)
            os.chmod(_KEY_PATH, 0o600)
            logger.info('[Vault] minted new key file %s (mode 600)', _KEY_PATH)
            _fernet = Fernet(key)
        return _fernet


def _encrypt(value: str) -> str:
    return _load_fernet().encrypt(value.encode('utf-8')).decode('ascii')


def _decrypt(ct: str) -> str:
    return _load_fernet().decrypt(ct.encode('ascii')).decode('utf-8')


def _read_store(*, strict: bool = False) -> dict:
    store = read_json(_STORE_PATH, default=None, strict=strict)
    if isinstance(store, dict) and isinstance(store.get('entries'), dict):
        return store
    if strict and _STORE_PATH.exists():
        from lib.json_store import JsonStoreReadError
        raise JsonStoreReadError(
            f'existing credential vault has an invalid shape: {_STORE_PATH}')
    return {'version': _STORE_VERSION, 'entries': {}}


def _write_store(store: dict) -> None:
    update_json_atomic(_STORE_PATH, lambda _: store, default=store)
    try:
        os.chmod(_STORE_PATH, 0o600)
    except OSError as e:
        logger.debug('[Vault] chmod 600 on store failed: %s', e)


def _meta(name: str, row: dict) -> dict:
    return dict(_vault_call('vault.meta', {'name': name, 'row': row}))


def set_entry(name: str, value: str, *, note: Optional[str] = None) -> dict:
    n = normalize_name(name)
    v = str(value or '').strip()
    if not v:
        raise BadRequest('value is required (empty credentials are not stored)', field='value')
    if len(v.encode('utf-8')) > _MAX_VALUE_BYTES:
        raise BadRequest(f'value exceeds {_MAX_VALUE_BYTES} bytes', field='value')
    ciphertext = _encrypt(v)
    now = time.time()
    hint = _hint(v)

    def put(store):
        if store is None:
            store = {'version': _STORE_VERSION, 'entries': {}}
        if not isinstance(store, dict) or not isinstance(store.get('entries'), dict):
            raise ValueError('Invalid credential vault shape')
        entries = store['entries']
        row = entries.get(n)
        if row is None:
            row = {'created_at': now}
            entries[n] = row
        row['ct'] = ciphertext
        row['hint'] = hint
        if note is not None:
            row['note'] = str(note).strip()[:200]
        row.setdefault('note', '')
        row['updated_at'] = now
        return store

    with _lock:
        store = update_json_atomic(_STORE_PATH, put, default=None, strict=True, mode=0o600)
        os.chmod(_STORE_PATH, 0o600)
        out = _meta(n, store['entries'][n])
    audit_log('credential_vault_set', name=n)
    logger.info('[Vault] set credential name=%s', n)
    return out


def create_entry(name: str, value: str, *, note: str = '') -> dict:
    n = normalize_name(name)
    if not isinstance(value, str) or not value or len(value.encode('utf-8')) > _MAX_VALUE_BYTES:
        raise ValueError('Invalid staged credential value')
    encrypted = _encrypt(value)
    now = time.time()
    row = {'ct': encrypted, 'hint': _hint(value), 'note': str(note)[:200],
           'created_at': now, 'updated_at': now}

    def admit(store):
        if store is None:
            store = {'version': _STORE_VERSION, 'entries': {}}
        if not isinstance(store, dict) or not isinstance(store.get('entries'), dict):
            raise ValueError('Invalid credential vault shape')
        entries = store['entries']
        if n in entries:
            raise ValueError('Credential stage already exists')
        entries[n] = row
        return store

    with _lock:
        update_json_atomic(_STORE_PATH, admit, default=None, strict=True, mode=0o600)
        os.chmod(_STORE_PATH, 0o600)
    audit_log('credential_vault_stage', name=n)
    return _meta(n, row)


def get_entry(name: str) -> Optional[str]:
    try:
        n = normalize_name(name)
    except ValueError as e:
        logger.debug('[Vault] get rejected name %r: %s', name, e)
        return None
    with _lock:
        row = _read_store()['entries'].get(n)
        if not row or not row.get('ct'):
            return None
        try:
            return _decrypt(row['ct'])
        except Exception as e:
            logger.error('[Vault] decrypt failed for name=%s: %s', n, e)
            return None


def get_entries_with_prefixes(prefixes) -> dict[str, str]:
    prefixes = tuple(prefixes)
    out: dict[str, str] = {}
    if not prefixes:
        return out
    with _lock:
        for n, row in sorted(_read_store()['entries'].items()):
            if not n.startswith(prefixes) or not row or not row.get('ct'):
                continue
            try:
                out[n] = _decrypt(row['ct'])
            except Exception as e:
                logger.error('[Vault] decrypt failed for name=%s: %s', n, e)
    return out


def delete_entry(name: str) -> bool:
    try:
        n = normalize_name(name)
    except ValueError as e:
        logger.debug('[Vault] delete rejected name %r: %s', name, e)
        return False
    removed = False

    def remove(store):
        nonlocal removed
        if store is None:
            return {'version': _STORE_VERSION, 'entries': {}}
        if not isinstance(store, dict) or not isinstance(store.get('entries'), dict):
            raise ValueError('Invalid credential vault shape')
        removed = n in store['entries']
        store['entries'].pop(n, None)
        return store

    with _lock:
        update_json_atomic(_STORE_PATH, remove, default=None, strict=True, mode=0o600)
    if not removed:
        return False
    audit_log('credential_vault_delete', name=n)
    logger.info('[Vault] deleted credential name=%s', n)
    return True


def list_entries() -> list[dict]:
    with _lock:
        entries = _read_store()['entries']
        return [_meta(n, r) for n, r in sorted(entries.items())]


def has_entry(name: str) -> bool:
    if not name:
        return False
    with _lock:
        return name in _read_store()['entries']


def is_channel_entry(name) -> bool:
    return bool(_vault_call('vault.is_channel_entry', {'name': name}))


def env_var_name(entry: str) -> str:
    return str(_vault_call('vault.env_var_name', {'entry': str(entry or '')}))


def _general_entry_names() -> list[str]:
    return [m.get('name') or '' for m in list_entries()
            if (m.get('name') or '')
            and not (m.get('name') or '').startswith(_RESERVED_ENTRY_PREFIXES)]


def _requested_run_command_names(names) -> list[str]:
    if names is not None and not isinstance(names, (list, tuple)):
        raise ValueError('credentials must be an array of vault entry names')
    return list(_vault_call('vault.requested_run_command_names', {
        'names': None if names is None else list(names),
    }))


def resolve_run_command_env(names) -> tuple[set[str], dict[str, str]]:
    if names is not None and not isinstance(names, (list, tuple)):
        raise ValueError('credentials must be an array of vault entry names')
    with _lock:
        entries = _read_store(strict=True)['entries']
        plan = _vault_call('vault.plan_run_command_env', {
            'names': None if names is None else list(names),
            'entries': entries,
        })
        requested = list(plan['requested'])
        strip_vars = set(plan['strip_vars'])
        overlay: dict[str, str] = {}
        for item in plan['items']:
            try:
                overlay[item['var']] = _decrypt(item['ct'])
            except Exception as e:
                logger.error('[Vault] decrypt failed for name=%s: %s', item['name'], e)
                raise ValueError(
                    f"vault credential {item['name']!r} could not be resolved") from None
    if requested:
        audit_log('credential_vault_use', names=','.join(requested))
    return strip_vars, overlay


def _entry_revision(row: dict) -> str:
    return str(_vault_call('vault.entry_revision', {'ct': str(row.get('ct') or '')}))


def run_command_credential_revisions(names) -> dict[str, str]:
    requested = _requested_run_command_names(names)
    if not requested:
        return {}
    with _lock:
        entries = _read_store(strict=True)['entries']
        revisions: dict[str, str] = {}
        for name in requested:
            row = entries.get(name) or {}
            if not row.get('ct'):
                raise ValueError(f'vault credential {name!r} does not exist')
            revisions[name] = _entry_revision(row)
    return revisions


class RecordedCredentialUnavailable(ValueError):
    """A recorded entry no longer provably holds the value its command received."""

    def __init__(self, name: str, reason: str):
        super().__init__(f'vault credential {name!r} {reason}')
        self.name = name
        self.reason = reason


def resolve_recorded_run_command_env(revisions) -> dict[str, str]:
    if not isinstance(revisions, dict) or not revisions:
        raise RecordedCredentialUnavailable('?', 'was not recorded')
    overlay: dict[str, str] = {}
    with _lock:
        entries = _read_store(strict=True)['entries']
        for name, revision in sorted(revisions.items()):
            row = entries.get(name) or {}
            if not row.get('ct'):
                raise RecordedCredentialUnavailable(name, 'was deleted')
            if revision != _entry_revision(row):
                raise RecordedCredentialUnavailable(name, 'was changed')
            try:
                value = _decrypt(row['ct'])
            except Exception as e:
                logger.error('[Vault] decrypt failed for name=%s: %s', name, e)
                raise RecordedCredentialUnavailable(
                    name, 'could not be decrypted') from None
            overlay[env_var_name(name)] = value
    audit_log('credential_vault_redact', names=','.join(sorted(revisions)))
    return overlay


def resolve_exec_env(names) -> dict[str, str]:
    return resolve_run_command_env(names)[1]


def exec_env_overlay() -> dict[str, str]:
    try:
        return resolve_exec_env(_general_entry_names())
    except Exception as e:
        logger.warning('[Vault] exec env overlay failed: %s', e)
        return {}


def build_vault_index() -> str:
    try:
        rows = list_entries()
    except Exception as e:
        logger.warning('[Vault] index build failed: %s', e)
        return ''
    return str(_vault_call('vault.build_index', {'rows': rows}))


def bootstrap_from_legacy(secrets_dir: Path) -> list[str]:
    imported: list[str] = []
    secrets_dir = Path(secrets_dir)
    for name, path in {'github_token': secrets_dir / 'github_token'}.items():
        try:
            if get_entry(name) is not None or not path.is_file():
                continue
            value = path.read_text(encoding='utf-8').strip()
            if not value:
                continue
            set_entry(name, value, note=f'imported from {path.name}')
            imported.append(name)
        except (OSError, ValueError) as e:
            logger.warning('[Vault] legacy import of %s failed: %s', path, e)
    try:
        if get_entry('pypi_token') is None:
            pypirc = secrets_dir / 'pypirc'
            if pypirc.is_file():
                pwd = _vault_call('vault.parse_pypirc_password', {
                    'text': pypirc.read_text(encoding='utf-8'),
                })
                if pwd:
                    set_entry('pypi_token', pwd, note='imported from pypirc')
                    imported.append('pypi_token')
    except (OSError, ValueError) as e:
        logger.warning('[Vault] legacy import of pypirc failed: %s', e)
    if imported:
        logger.info('[Vault] bootstrapped from legacy .secrets: %s', ', '.join(imported))
    return imported
