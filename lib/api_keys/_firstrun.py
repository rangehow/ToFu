"""Personal-owner credential bootstrap and one-time recovery-token file."""

from __future__ import annotations

import os
from typing import Optional

from lib.identity import PERSONAL_USER_ID
from lib.log import audit_log, get_logger
from lib.storage import get_storage_client

from ._crud import create_first_owner_key, require_personal_key_secret
from ._validate import identify_known_token, validate_token

logger = get_logger(__name__)


def _token_file() -> str:
    import lib.api_keys as package
    return package._FIRST_RUN_TOKEN_FILE


def _clear_first_run_token(reason: str) -> None:
    try:
        os.unlink(_token_file())
    except FileNotFoundError:
        return
    except OSError as exc:
        logger.debug('[Auth] could not remove .first_run_token: %s', exc)
        return
    logger.warning('[Auth] stale .first_run_token removed (%s)', reason)


def _purge_stale_first_run_token() -> None:
    try:
        with open(_token_file(), 'r', encoding='utf-8') as handle:
            token = handle.read().strip()
    except (FileNotFoundError, OSError) as exc:
        if not isinstance(exc, FileNotFoundError):
            logger.debug('[Auth] could not read .first_run_token: %s', exc)
        return
    if not token or validate_token(token) is None:
        _clear_first_run_token('credential no longer authenticates')


def has_any_key() -> bool:
    return bool(get_storage_client().query('credential.exists', {'owner_user_id': PERSONAL_USER_ID, 'tenant_id': ''})['exists'])


def bootstrap_personal_key(*, name: str = 'personal') -> Optional[str]:
    _purge_stale_first_run_token()
    created = create_first_owner_key(name, owner_user_id=PERSONAL_USER_ID, metadata={'origin': 'bootstrap_personal_key'})
    if created is None:
        return None
    row, plaintext = created
    try:
        path = _token_file()
        os.makedirs(os.path.dirname(path), exist_ok=True)
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            os.write(fd, (plaintext + '\n').encode('utf-8'))
        finally:
            os.close(fd)
    except OSError as exc:
        logger.debug('[ApiKeys] could not persist first-run token: %s', exc)
    audit_log('api_key_bootstrap', key_id=row['id'], name=name)
    logger.info('[ApiKeys] bootstrapped personal admin key %s', row['id'])
    return plaintext


def install_personal_key(secret: str, *, name: str = 'personal') -> bool:
    require_personal_key_secret(secret)
    created = None if identify_known_token(secret) is not None else create_first_owner_key(
        name, owner_user_id=PERSONAL_USER_ID, metadata={'origin': 'install_personal_key'}, plaintext=secret)
    if created is not None:
        row, _ = created
        audit_log('api_key_bootstrap', key_id=row['id'], name=name)
        logger.info('[ApiKeys] admitted the supplied personal admin key %s', row['id'])
        return True
    ctx = validate_token(secret)
    if ctx is None or ctx.owner_user_id != PERSONAL_USER_ID or not ctx.has_scope('admin'):
        raise PermissionError("the supplied secret is not this install's personal admin key")
    return False


__all__ = ['_clear_first_run_token', '_purge_stale_first_run_token', 'bootstrap_personal_key', 'has_any_key', 'install_personal_key']
