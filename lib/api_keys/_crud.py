"""Bearer-credential service backed by Sidecar storage + pure-Rust validation."""

from __future__ import annotations

import secrets
import time
from typing import Optional

from lib.error_envelope import BadRequest
from lib.identity import require_user_id
from lib.log import audit_log, get_logger
from lib.server_boot._tail_bridge import call as _tail_call, get_bridge as _get_bridge
from lib.storage import get_storage_client

logger = get_logger(__name__)
_UPDATABLE = frozenset({'name', 'scopes', 'rate_limit_rpm', 'rate_limit_tpd', 'expires_at', 'disabled', 'metadata'})


def _call_crud(op: str, payload: dict):
    rpc_err = _get_bridge().RustRpcError
    try:
        return _tail_call(op, payload, sanitize=True, strict=False)
    except rpc_err as exc:
        if exc.error_type == 'BadRequest':
            raise BadRequest(exc.message, field=str(exc.extra.get('field') or '')) from None
        raise


def _boundary(owner_user_id, tenant_id: str | None) -> dict:
    return {'owner_user_id': require_user_id(owner_user_id, context='credential owner'), 'tenant_id': str(tenant_id or '').strip()}


def _hash_token(token: str) -> str:
    return str(_tail_call('api_keys.hash_token', {'token': str(token)}))


def require_personal_key_secret(secret: object) -> str:
    return str(_call_crud('api_keys.validate_install_secret', {'secret': secret}))


def list_keys(*, owner_user_id: int, tenant_id: str | None = None) -> list[dict]:
    return list(get_storage_client().query('credential.list', _boundary(owner_user_id, tenant_id)))


def get_key_by_id(key_id: str, *, owner_user_id: int, tenant_id: str | None = None) -> Optional[dict]:
    return get_storage_client().query('credential.get', {**_boundary(owner_user_id, tenant_id), 'credential_id': str(key_id or '')})


def _mint_key(
    name: str, *, storage_operation: str, scopes: list, owner_user_id: int, account_user_id: str = '',
    tenant_id: str | None = None, rate_limit_rpm: int = 0, rate_limit_tpd: int = 0,
    expires_at: Optional[float] = None, metadata: Optional[dict] = None,
    admin: bool = False, plaintext: str | None = None,
) -> tuple[dict | None, str]:
    boundary = _boundary(owner_user_id, tenant_id)
    prep = _call_crud('api_keys.prepare_mint', {
        'name': name, 'storage_operation': storage_operation, 'scopes': list(scopes or ()),
        'owner_user_id': boundary['owner_user_id'], 'account_user_id': account_user_id,
        'tenant_id': boundary['tenant_id'], 'rate_limit_rpm': rate_limit_rpm,
        'rate_limit_tpd': rate_limit_tpd, 'expires_at': expires_at, 'metadata': metadata,
        'admin': bool(admin), 'plaintext': plaintext,
        'rand_token_hex': secrets.token_hex(16) if plaintext is None else '',
        'rand_id_hex': secrets.token_hex(8), 'created_at': time.time(),
    })
    for bad in prep.get('dropped_scopes') or ():
        logger.warning('[ApiKeys] dropping unknown scope %r', bad)
    row = get_storage_client(write=True).command(storage_operation, prep['command_payload'], prep['idempotency_key'])
    if row is None:
        return None, ''
    key_id = prep['key_id']
    audit_log('api_key_created', key_id=key_id, name=prep['name'], owner_user_id=row['owner_user_id'],
              scopes=prep['scopes'], rpm=prep['rpm'], tpd=prep['tpd'], admin=admin)
    logger.info('[ApiKeys] created %s name=%r owner=%s scopes=%s', key_id, prep['name'], row['owner_user_id'], prep['scopes'])
    return row, str(prep['plaintext'])


def create_key(
    name: str, *, scopes: list, owner_user_id: int, account_user_id: str = '',
    tenant_id: str | None = None, rate_limit_rpm: int = 0, rate_limit_tpd: int = 0,
    expires_at: Optional[float] = None, metadata: Optional[dict] = None, admin: bool = False,
) -> tuple[dict, str]:
    row, plaintext = _mint_key(
        name, storage_operation='credential.create', scopes=scopes, owner_user_id=owner_user_id,
        account_user_id=account_user_id, tenant_id=tenant_id, rate_limit_rpm=rate_limit_rpm,
        rate_limit_tpd=rate_limit_tpd, expires_at=expires_at, metadata=metadata, admin=admin)
    assert row is not None
    return row, plaintext


def create_first_owner_key(
    name: str, *, owner_user_id: int, tenant_id: str | None = None,
    metadata: Optional[dict] = None, plaintext: str | None = None,
) -> tuple[dict, str] | None:
    row, secret = _mint_key(
        name, storage_operation='credential.create_if_owner_empty', scopes=[],
        owner_user_id=owner_user_id, tenant_id=tenant_id, metadata=metadata, admin=True, plaintext=plaintext)
    return None if row is None else (row, secret)


def revoke_key(key_id: str, *, owner_user_id: int, tenant_id: str | None = None) -> bool:
    boundary = _boundary(owner_user_id, tenant_id)
    result = get_storage_client(write=True).command(
        'credential.revoke', {**boundary, 'credential_id': str(key_id or ''), 'revoked_at': time.time()},
        f"credential.revoke:{boundary['owner_user_id']}:{key_id}:{secrets.token_hex(8)}")
    if not result['revoked']:
        return False
    audit_log('api_key_revoked', key_id=key_id, owner_user_id=owner_user_id)
    logger.info('[ApiKeys] revoked %s owner=%s', key_id, owner_user_id)
    if result['metadata'].get('origin') == 'bootstrap_personal_key':
        from ._firstrun import _clear_first_run_token
        _clear_first_run_token('bootstrap key revoked')
    return True


def update_key(key_id: str, *, owner_user_id: int, tenant_id: str | None = None, **fields) -> bool:
    existing = get_key_by_id(key_id, owner_user_id=owner_user_id, tenant_id=tenant_id)
    if existing is None:
        return False
    prep = _call_crud('api_keys.prepare_update', {'existing': existing, 'fields': fields})
    for bad in prep.get('dropped_scopes') or ():
        logger.warning('[ApiKeys] dropping unknown scope %r', bad)
    updates = prep['updates']
    if not updates:
        return True
    result = get_storage_client(write=True).command(
        'credential.update', {**_boundary(owner_user_id, tenant_id), 'credential_id': key_id, 'updates': updates},
        f'credential.update:{key_id}:{secrets.token_hex(8)}')
    if result is None:
        return False
    audit_log('api_key_updated', key_id=key_id, fields=updates, owner_user_id=owner_user_id)
    return True


__all__ = ['_UPDATABLE', '_hash_token', 'create_first_owner_key', 'create_key', 'get_key_by_id', 'list_keys', 'revoke_key', 'update_key']
