"""lib/oauth/kimi.py — Kimi Code membership sign-in (OAuth 2.0 device grant).

Pure config, identity header sanitization, RFC 8628 response parsing, token
record shaping, and refresh classification execute in pure Rust via
``packages/tofu-oauth``. This module owns HTTP transport and token-store I/O.
"""

from __future__ import annotations

import platform
import socket
import time

from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust
from lib.oauth.http import http_post
from lib.oauth.token_store import OAuthExchangeError, load_token, save_token

logger = get_logger(__name__)

__all__ = [
    'KIMI_OAUTH_CONFIG',
    'DEVICE_PENDING',
    'DEVICE_SLOW_DOWN',
    'kimi_identity_headers',
    'kimi_new_device_id',
    'kimi_device_request_code',
    'kimi_device_poll_token',
    'kimi_save_login_token',
    'kimi_refresh_token',
    'kimi_get_valid_token',
]

KIMI_OAUTH_CONFIG: dict = call_rust('provider_configs')['kimi']
_TOKEN_REFRESH_BUFFER = 300
_DEVICE_GRANT = 'urn:ietf:params:oauth:grant-type:device_code'
DEVICE_PENDING = 'authorization_pending'
DEVICE_SLOW_DOWN = 'slow_down'


def _header_text(value: object, fallback: str) -> str:
    return call_rust('kimi_header_text', {'value': value, 'fallback': fallback})


def kimi_new_device_id() -> str:
    """A fresh device identifier; persisted with the token it signs in."""
    return call_rust('generate_uuid_v4')


def kimi_identity_headers(device_id: str) -> dict[str, str]:
    """Honest Tofu identity plus the device facts Kimi's backend requires."""
    import lib as _lib
    model = ' '.join(part for part in (
        platform.system(), platform.release(), platform.machine()) if part)
    return call_rust('kimi_identity_headers', {
        'version': str(getattr(_lib, '__version__', '') or ''),
        'device_name': str(platform.node() or socket.gethostname() or ''),
        'device_model': model,
        'os_version': str(platform.version() or ''),
        'device_id': str(device_id or ''),
    })


def _post_form(url: str, form: dict, *, device_id: str):
    headers = {
        'Content-Type': 'application/x-www-form-urlencoded',
        'Accept': 'application/json',
        **kimi_identity_headers(device_id),
    }
    return http_post(url, data=form, headers=headers, timeout=30)


def _json_object(resp) -> dict:
    try:
        data = resp.json()
    except Exception as exc:
        logger.debug('[Kimi OAuth] non-JSON response (HTTP %s): %s',
                     getattr(resp, 'status_code', '?'), type(exc).__name__)
        return {}
    return data if isinstance(data, dict) else {}


def _oauth_error(data: dict) -> tuple[str, str]:
    code, desc = call_rust('kimi_oauth_error', {'data': data if isinstance(data, dict) else {}})
    return code, desc


def _positive_seconds(value: object) -> int:
    return int(call_rust('kimi_positive_seconds', {'value': value}))


def _https_url(value: object) -> str:
    return call_rust('kimi_https_url', {'value': value})


def kimi_device_request_code(*, device_id: str) -> dict:
    """Mint a device code (RFC 8628 §3.1–3.2)."""
    try:
        resp = _post_form(KIMI_OAUTH_CONFIG['device_authorization_url'],
                          {'client_id': KIMI_OAUTH_CONFIG['client_id']},
                          device_id=device_id)
    except Exception as exc:
        logger.warning('[Kimi OAuth] device authorization unreachable: %s',
                       type(exc).__name__)
        raise OAuthExchangeError(
            'Could not reach Kimi sign-in (auth.kimi.com)', status_code=0) from exc
    data = _json_object(resp)
    result = call_rust('kimi_parse_device_code_response', {
        'status': resp.status_code,
        'data': data,
    })
    logger.info('[Kimi OAuth] device flow started (interval=%ds, ttl=%ds)',
                result['interval'], result['expires_in'])
    return result


def _token_record(data: dict, *, device_id: str) -> dict:
    return call_rust('kimi_token_record', {
        'data': data if isinstance(data, dict) else {},
        'device_id': device_id,
        'now': time.time(),
    })


def kimi_device_poll_token(device_code: str, *, device_id: str) -> dict | str:
    """One token-endpoint poll (RFC 8628 §3.4–3.5)."""
    try:
        resp = _post_form(KIMI_OAUTH_CONFIG['token_url'], {
            'client_id': KIMI_OAUTH_CONFIG['client_id'],
            'device_code': device_code,
            'grant_type': _DEVICE_GRANT,
        }, device_id=device_id)
    except Exception as exc:
        raise OAuthExchangeError(
            'Could not reach Kimi sign-in (auth.kimi.com)', status_code=0) from exc
    data = _json_object(resp)
    parsed = call_rust('kimi_parse_device_poll_response', {
        'status': resp.status_code,
        'data': data,
        'device_id': device_id,
        'now': time.time(),
    })
    return parsed['value']


def kimi_save_login_token(record: dict) -> dict:
    """Commit a completed login after any in-flight refresh, never under it."""
    from lib.json_store import locked_path
    from lib.oauth.token_store import token_path
    with locked_path(token_path('kimi') + '.refresh'):
        saved = save_token('kimi', record)
    if not saved:
        raise OAuthExchangeError(
            'Kimi authorized successfully, but the credentials could not be '
            'saved securely. Check data-directory permissions or free disk '
            'space.', status_code=500)
    logger.info('[Kimi OAuth] login stored (expires_in=%ss)',
                record.get('expires_in') or 'unknown')
    return record


def kimi_refresh_token(refresh_tok: str = '', user_id: str = '') -> dict | None:
    """Refresh the stored login; concurrent refreshes merge (single-use RT)."""
    stored = load_token('kimi') or {}
    refresh_tok = refresh_tok or stored.get('refresh_token', '')
    if not refresh_tok:
        logger.info('[Kimi OAuth] no refresh token available')
        return None
    from lib.oauth.token_store import refresh_singleflight, token_path
    return refresh_singleflight(
        'kimi', refresh_tok, _kimi_refresh_upstream,
        load=lambda: load_token('kimi'),
        lock_path=token_path('kimi') + '.refresh')


def _invalidate_rejected_refresh_token(refresh_tok: str, reason: str) -> None:
    stored = load_token('kimi') or {}
    if stored.get('refresh_token') != refresh_tok:
        return
    stored['refresh_token'] = ''
    stored['refresh_invalidated_at'] = time.time()
    stored['refresh_invalidated_reason'] = reason[:64]
    if not save_token('kimi', stored):
        logger.error('[Kimi OAuth] could not persist the refresh rejection')


def _kimi_refresh_upstream(refresh_tok: str) -> dict | None:
    """The upstream refresh, called under the singleflight lock."""
    stored = load_token('kimi') or {}
    device_id = stored.get('device_id') or kimi_new_device_id()
    for attempt in range(3):
        try:
            resp = _post_form(KIMI_OAUTH_CONFIG['token_url'], {
                'client_id': KIMI_OAUTH_CONFIG['client_id'],
                'grant_type': 'refresh_token',
                'refresh_token': refresh_tok,
            }, device_id=device_id)
        except Exception as exc:
            logger.warning('[Kimi OAuth] refresh unreachable (attempt %d): %s',
                           attempt + 1, type(exc).__name__)
            if attempt < 2:
                time.sleep(2 ** attempt)
            continue
        data = _json_object(resp)
        classified = call_rust('kimi_classify_refresh_response', {
            'status': resp.status_code,
            'data': data,
            'refresh_tok': refresh_tok,
            'device_id': device_id,
            'now': time.time(),
        })
        outcome = classified['outcome']
        if outcome == 'terminal':
            logger.warning('[Kimi OAuth] refresh rejected (HTTP %d, %s); '
                           'sign-in required', resp.status_code,
                           classified['reason'])
            _invalidate_rejected_refresh_token(refresh_tok, classified['reason'])
            return None
        if outcome != 'ok':
            logger.warning('[Kimi OAuth] refresh failed (HTTP %d, attempt %d)',
                           resp.status_code, attempt + 1)
            if attempt < 2:
                time.sleep(2 ** attempt)
                continue
            return None
        current = load_token('kimi') or {}
        current.update(classified['updates'])
        if classified.get('scope'):
            current['scope'] = classified['scope']
        current.pop('refresh_invalidated_at', None)
        current.pop('refresh_invalidated_reason', None)
        if not save_token('kimi', current):
            logger.error('[Kimi OAuth] refreshed token could not be persisted')
            return None
        logger.info('[Kimi OAuth] token refreshed (expires_in=%ss)',
                    classified['updates'].get('expires_in') or 'unknown')
        return current
    return None


def _expiry(token: dict) -> float:
    return float(call_rust('safe_expiry_f64', {'value': token.get('expire')}))


def kimi_get_valid_token(user_id: str = '') -> str | None:
    """A usable access token, refreshing when under five minutes remain."""
    stored = load_token('kimi')
    if not stored or not stored.get('access_token'):
        return None
    expire = _expiry(stored)
    if not expire or time.time() <= expire - _TOKEN_REFRESH_BUFFER:
        return stored['access_token']
    if not stored.get('refresh_invalidated_at'):
        refreshed = kimi_refresh_token(stored.get('refresh_token', ''),
                                       user_id=user_id)
        if refreshed and refreshed.get('access_token'):
            return refreshed['access_token']
    current = load_token('kimi') or {}
    current_expire = _expiry(current)
    if current.get('access_token') and (
            not current_expire or time.time() < current_expire):
        return current['access_token']
    logger.warning('[Kimi OAuth] access token expired and refresh is '
                   'unavailable; sign-in required')
    return None
