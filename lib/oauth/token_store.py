"""lib/oauth/token_store.py — Persistent token storage for OAuth credentials.

Provider validation, singleflight key/merge policy, save-payload validation,
and shared-snapshot merging execute in pure Rust via ``packages/tofu-oauth``.
"""
import contextlib
import contextvars
import copy
import os
import stat
import threading
import time

from lib.config_dir import config_path as _config_path
from lib.json_store import locked_path, read_json, write_json_atomic
from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust
from lib.weak_lock_pool import WeakLockPool

logger = get_logger(__name__)

__all__ = ['load_token', 'save_token', 'delete_token', 'token_path',
           'OAuthExchangeError', 'refresh_singleflight', 'token_snapshot',
           'forget_token_snapshot']

_token_snapshots: contextvars.ContextVar = contextvars.ContextVar('oauth_token_snapshots', default=None)
_login_write_guard = contextvars.ContextVar('oauth_login_write_guard', default=None)
_sf_locks = WeakLockPool(threading.Lock)
_store_locks: dict[str, threading.RLock] = {}
_store_guard = threading.Lock()
_SUPPORTED_PROVIDERS = frozenset({'claude', 'codex', 'kimi'})


@contextlib.contextmanager
def guarded_login_write(guard):
    scope = _login_write_guard.set(guard)
    try:
        yield
    finally:
        _login_write_guard.reset(scope)


def _sf_lock(provider: str, refresh_tok: str) -> threading.Lock:
    return _sf_locks.lock_for(call_rust('token_store_sf_key', {'provider': provider, 'refresh_tok': refresh_tok}))


def _store_lock(provider: str) -> threading.RLock:
    with _store_guard:
        return _store_locks.setdefault(provider, threading.RLock())


def refresh_singleflight(provider: str, refresh_tok: str, fn, load=None, *, lock_path: str = ''):
    """Serialize + merge concurrent refreshes of one refresh token."""
    with _sf_lock(provider, refresh_tok):
        if lock_path:
            with locked_path(lock_path):
                return _refresh_once(provider, refresh_tok, fn, load=load, require_current=True)
        return _refresh_once(provider, refresh_tok, fn, load=load)


def _refresh_once(provider: str, refresh_tok: str, fn, *, load=None, require_current: bool = False):
    if load is not None:
        try:
            current = load() or {}
        except Exception as e:
            logger.debug('[TokenStore] singleflight reload failed: %s', e)
            current = {}
        dec = call_rust('token_store_eval_singleflight', {
            'current': current if isinstance(current, dict) else {},
            'refresh_tok': refresh_tok, 'now': time.time(), 'require_current': bool(require_current),
        }, sanitize=True)
        if dec['action'] == 'cancel':
            logger.info('[TokenStore] %s refresh cancelled — credential was deleted or became unreadable', provider)
            return None
        if dec['action'] == 'reuse':
            logger.info('[TokenStore] %s refresh merged — reusing concurrent result', provider)
            return current
        if dec['action'] == 'advance':
            logger.info('[TokenStore] %s refresh advanced to the newest stored refresh token', provider)
            return fn(dec['refresh_tok'])
    return fn(refresh_tok)


class OAuthExchangeError(Exception):
    """Raised when an OAuth token exchange/refresh fails upstream."""

    def __init__(self, message: str, *, status_code: int = 0, detail: str = '', reason: str = ''):
        super().__init__(message)
        self.status_code = status_code
        self.detail = detail or message
        self.reason = reason


def token_path(provider: str) -> str:
    validated = call_rust('token_store_validate_provider', {'provider': provider if isinstance(provider, str) else None})
    return _config_path(os.path.join('oauth', f'{validated}.json'))


@contextlib.contextmanager
def live_token_resolution():
    scope = _token_snapshots.set(None)
    try:
        yield
    finally:
        _token_snapshots.reset(scope)


@contextlib.contextmanager
def token_snapshot(*, stored_only: bool = False):
    if not stored_only and _token_snapshots.get() is not None:
        yield
        return
    scope = _token_snapshots.set({
        provider: load_stored_token(provider, strict=True) for provider in sorted(_SUPPORTED_PROVIDERS)
    } if stored_only else {})
    try:
        yield
    finally:
        _token_snapshots.reset(scope)


def forget_token_snapshot(provider: str) -> None:
    if (snapshots := _token_snapshots.get()) is not None:
        snapshots.pop(provider, None)


def _tighten_mode(path: str, current_mode: int, private_mode: int) -> None:
    if stat.S_IMODE(current_mode) != private_mode:
        try:
            os.chmod(path, private_mode)
        except OSError as e:
            logger.warning('[TokenStore] Could not restrict %s: %s', path, e)


def _harden_token_permissions(path: str) -> None:
    parent = os.path.dirname(path)
    os.makedirs(parent, mode=0o700, exist_ok=True)
    for target, mode in ((parent, 0o700), (path, 0o600)):
        if target == parent or os.path.exists(target):
            try:
                os.chmod(target, mode)
            except OSError as e:
                logger.warning('[TokenStore] Could not restrict %s: %s', target, e)


def load_stored_token(provider: str, *, strict: bool = False) -> dict | None:
    path = token_path(provider)
    try:
        with _store_lock(provider):
            try:
                info = os.stat(path)
            except FileNotFoundError:
                return None
            if not stat.S_ISREG(info.st_mode):
                if strict:
                    raise ValueError('token source is not a regular file')
                return None
            parent = os.path.dirname(path)
            try:
                _tighten_mode(parent, os.stat(parent).st_mode, 0o700)
            except OSError as e:
                logger.warning('[TokenStore] Could not inspect token directory %s: %s', parent, e)
            _tighten_mode(path, info.st_mode, 0o600)
            data = read_json(path, default=None)
        if not isinstance(data, dict):
            if strict:
                raise ValueError('invalid stored token')
            logger.warning('[TokenStore] Invalid token file for %s (not a dict)', provider)
            return None
        logger.debug('[TokenStore] Loaded token for %s (email=%s)', provider, data.get('email', '?'))
        return data
    except Exception as e:
        if strict:
            raise RuntimeError(f'Cannot read local OAuth state for {provider}') from None
        logger.warning('[TokenStore] Failed to load token for %s: %s', provider, e)
        return None


def load_token(provider: str) -> dict | None:
    snapshots = _token_snapshots.get()
    if snapshots is None:
        return _resolve_token(provider)
    if provider not in snapshots:
        snapshots[provider] = _resolve_token(provider)
    return copy.deepcopy(snapshots[provider])


def _resolve_token(provider: str) -> dict | None:
    stored = load_stored_token(provider)
    reference = (stored or {}).get('codex_shared_reference')
    if provider != 'codex' or not isinstance(reference, dict):
        return stored
    from lib.oauth.codex_shared_login import resolve_reference
    return call_rust('token_store_merge_shared_snapshot', {
        'snapshot': resolve_reference(reference), 'reference': reference,
    }, sanitize=True)


def save_token(provider: str, token_data: dict) -> bool:
    path = token_path(provider)
    prepared = call_rust('token_store_prepare_save', {'token_data': token_data, 'now': time.time()}, sanitize=True)
    if not prepared['ok']:
        logger.error('[TokenStore] Refusing to persist %s token for %s', prepared['reason'], provider)
        return False
    payload = prepared['payload']
    try:
        guard = _login_write_guard.get()
        with _store_lock(provider), locked_path(path):
            with (guard(provider) if guard else contextlib.nullcontext(True)) as allowed:
                if not allowed:
                    return False
                _harden_token_permissions(path)
                write_json_atomic(path, payload, mode=0o600)
        logger.info('[TokenStore] Saved token for %s (email=%s)', provider, payload.get('email', '?'))
        return True
    except Exception as e:
        logger.error('[TokenStore] Failed to save token for %s: %s', provider, e, exc_info=True)
        return False
    finally:
        forget_token_snapshot(provider)


def delete_token(provider: str) -> bool:
    path = token_path(provider)
    try:
        with locked_path(path + '.refresh'), _store_lock(provider):
            if provider == 'codex':
                write_json_atomic(path + '.shared-disabled', True, mode=0o600)
                from lib.oauth.codex_shared_login import clear_shared_cache
                clear_shared_cache()
            if os.path.isfile(path):
                os.remove(path)
                logger.info('[TokenStore] Deleted token for %s', provider)
        return True
    except Exception as e:
        logger.warning('[TokenStore] Failed to delete token for %s: %s', provider, e)
        return False
    finally:
        forget_token_snapshot(provider)
