"""lib.billing.users — User accounts for multi-tenant deployments (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import os
import time
from typing import List, Optional
import uuid

from lib.billing import _rust_bridge
from lib.error_envelope import BadRequest
from lib.ids import short_id
from lib.log import audit_log, get_logger
from lib.storage import StorageError, get_storage_client

logger = get_logger(__name__)
USER_ROLES = frozenset({'user', 'admin'})
USER_STATUSES = frozenset({'active', 'suspended', 'deleted'})


@dataclass(frozen=True)
class User:
    id: str
    owner_user_id: int
    email: str
    display_name: str
    role: str
    status: str
    created_at: int
    last_login_at: int
    email_verified: bool
    metadata: dict

    @classmethod
    def from_row(cls, row) -> 'User':
        metadata = row['metadata']
        if not isinstance(metadata, dict):
            raise ValueError('tenant user metadata must be an object')
        return cls(
            id=row['id'], owner_user_id=int(row['owner_user_id']), email=row['email'],
            display_name=row['display_name'] or '', role=row['role'], status=row['status'],
            created_at=int(row['created_at']), last_login_at=int(row['last_login_at']),
            email_verified=bool(row['email_verified']), metadata=metadata,
        )


def _hash_password(plaintext: str) -> str:
    if not plaintext:
        return ''
    try:
        import bcrypt  # type: ignore
        return 'bcrypt$' + bcrypt.hashpw(plaintext.encode('utf-8'), bcrypt.gensalt(rounds=12)).decode('utf-8')
    except ImportError:
        return str(_rust_bridge.call('bill_users_pbkdf2_hash', {'plaintext': plaintext, 'salt_hex': os.urandom(16).hex()}))


def _verify_password(plaintext: str, stored: str) -> bool:
    if not stored or '$' not in stored:
        return False
    scheme, rest = stored.split('$', 1)
    if scheme == 'bcrypt':
        try:
            import bcrypt  # type: ignore
            return bcrypt.checkpw(plaintext.encode('utf-8'), rest.encode('utf-8'))
        except (ImportError, ValueError):
            return False
    if scheme == 'pbkdf2':
        return bool(_rust_bridge.call('bill_users_pbkdf2_verify', {'plaintext': plaintext, 'rest': rest}))
    logger.warning('[Users] Unknown password scheme: %s', scheme)
    return False


def _new_user_id() -> str:
    return short_id('usr_')


def create_user(email: str, *, password: str = '', display_name: str = '', role: str = 'user', metadata: Optional[dict] = None) -> User:
    meta_probe = None if metadata is None else (metadata if isinstance(metadata, dict) else '__invalid__')
    email = _rust_bridge.call('bill_users_validate_create', {'email': email or '', 'role': role, 'metadata': meta_probe}, sanitize=True, strict=False)['email']
    user_id = _new_user_id()
    try:
        doc = get_storage_client(write=True).command('tenant.user.create', {
            'user_id': user_id, 'email': email, 'password_hash': _hash_password(password),
            'display_name': display_name or '', 'role': role, 'metadata': metadata or {}, 'created_at': int(time.time()),
        }, f'tenant.user.create:{user_id}')
    except StorageError as exc:
        if exc.code == 'database_conflict':
            raise BadRequest('email already registered', field='email') from None
        raise
    audit_log('user_created', user_id=user_id, role=role)
    return User.from_row(doc)


def get_user(user_id: str) -> Optional[User]:
    doc = get_storage_client().query('tenant.user.get', {'user_id': user_id}) if user_id else None
    return User.from_row(doc) if doc is not None else None


def find_user(*, email: str = '') -> Optional[User]:
    if not email:
        return None
    norm = _rust_bridge.call('bill_users_normalize_email', {'email': email})['email']
    doc = get_storage_client().query('tenant.user.get', {'email': norm})
    return User.from_row(doc) if doc is not None else None


def list_users(*, limit: int = 100, offset: int = 0, status: str = '') -> List[User]:
    query = _rust_bridge.call('bill_users_list_query', {'limit': int(limit), 'offset': int(offset), 'status': status})
    return [User.from_row(row) for row in get_storage_client().query('tenant.user.list', query)]


def set_user_status(user_id: str, status: str) -> User:
    _rust_bridge.call('bill_users_validate_status', {'status': status})
    doc = get_storage_client(write=True).command('tenant.user.set_status', {'user_id': user_id, 'status': status}, f'tenant.user.set_status:{uuid.uuid4().hex}')
    if doc is None:
        raise BadRequest(f'No such user: {user_id}', field='status')
    audit_log('user_status_changed', user_id=user_id, status=status)
    return User.from_row(doc)


def update_user_role(user_id: str, role: str) -> User:
    _rust_bridge.call('bill_users_validate_role', {'role': role})
    doc = get_storage_client(write=True).command('tenant.user.set_role', {'user_id': user_id, 'role': role}, f'tenant.user.set_role:{uuid.uuid4().hex}')
    if doc is None:
        raise BadRequest(f'No such user: {user_id}', field='role')
    audit_log('user_role_changed', user_id=user_id, role=role)
    return User.from_row(doc)


def authenticate(email: str, password: str) -> Optional[User]:
    info = _rust_bridge.call('bill_users_normalize_email', {'email': email or ''})
    if not info['email']:
        return None
    material = get_storage_client().query('tenant.user.authentication', {'email': info['email']})
    if material is None:
        return None
    user = User.from_row(material['user'])
    if user is None or user.status != 'active':
        return None
    if not _verify_password(password, material['password_hash']):
        audit_log('user_login_failed', email_fingerprint=info['fingerprint'])
        return None
    get_storage_client(write=True).command('tenant.user.record_login', {'user_id': user.id, 'last_login_at': int(time.time())}, f'tenant.user.record_login:{uuid.uuid4().hex}')
    audit_log('user_login_ok', user_id=user.id)
    return user


__all__ = ['User', 'USER_ROLES', 'USER_STATUSES', 'create_user', 'get_user', 'find_user', 'list_users', 'set_user_status', 'update_user_role', 'authenticate']
