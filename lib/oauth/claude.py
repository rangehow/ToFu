"""lib/oauth/claude.py — Claude (Anthropic) OAuth PKCE authentication.

Pure OAuth config, auth-URL/PKCE construction, token payload building, JWT
email extraction, and exchange-failure classification run in pure Rust via
``packages/tofu-oauth``. This module owns only HTTP transport & token-store I/O.
"""

import json
import time

from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust
from lib.oauth.http import http_post
from lib.oauth.token_store import OAuthExchangeError, load_token, save_token

logger = get_logger(__name__)

__all__ = [
    'CLAUDE_OAUTH_CONFIG',
    'claude_build_auth_url',
    'claude_exchange_code',
    'claude_store_token',
    'claude_refresh_token',
    'claude_get_valid_token',
]

CLAUDE_OAUTH_CONFIG: dict = call_rust('provider_configs')['claude']
_TOKEN_REFRESH_BUFFER = 300  # 5 minutes


def _oauth_http_post(url: str, payload: dict, *, timeout: float = 30,
                     user_id: str = ''):
    """Token-endpoint POST — direct when reachable, desktop egress otherwise."""
    from lib.desktop import egress as _eg
    route = _eg.route_request(url, user_id=user_id)
    if route == 'direct':
        return http_post(
            url, json=payload,
            headers={'Content-Type': 'application/json'},
            timeout=timeout)
    return _eg.egress_http(
        url, method='POST',
        headers={'Content-Type': 'application/json'},
        body=json.dumps(payload).encode(),
        timeout=timeout, user_id=user_id)


def claude_build_auth_url(use_loopback: bool = False) -> dict:
    """Build the Claude OAuth authorization URL with PKCE via Rust."""
    result = call_rust('claude_build_auth_url', {'use_loopback': bool(use_loopback)})
    logger.info('[Claude OAuth] Built auth URL (state=%s, redirect=%s)',
                result['state'][:8], 'loopback' if use_loopback else 'console')
    return result


def claude_exchange_code(code: str, pkce_verifier: str, state: str = '',
                          user_id: str = '', redirect_uri: str = '') -> dict | None:
    """Exchange authorization code for tokens."""
    payload = {
        'grant_type': 'authorization_code',
        'code': code,
        'state': state,
        'redirect_uri': redirect_uri or CLAUDE_OAUTH_CONFIG['redirect_uri'],
        'client_id': CLAUDE_OAUTH_CONFIG['client_id'],
        'code_verifier': pkce_verifier,
    }

    try:
        token_url = CLAUDE_OAUTH_CONFIG['token_url']
        resp = _oauth_http_post(token_url, payload, timeout=30,
                                user_id=user_id)

        if resp.status_code != 200:
            logger.error('[Claude OAuth] Token exchange failed (HTTP %d): %.500s',
                         resp.status_code, resp.text)
            raise OAuthExchangeError(
                _explain_exchange_failure(resp.status_code, resp.text, 'claude'),
                status_code=resp.status_code,
                detail=resp.text[:500],
            )

        data = resp.json()
        token_data = call_rust('build_claude_token_data', {
            'data': data,
            'now': time.time(),
            'from_browser': False,
            'status_code': resp.status_code,
        })

        if not save_token('claude', token_data):
            raise OAuthExchangeError(
                'Anthropic authorized successfully, but the credentials '
                'could not be saved securely. Check data-directory '
                'permissions or free disk space.',
                status_code=500,
            )
        logger.info('[Claude OAuth] Token exchange successful (email=%s, expires_in=%ds)',
                     token_data['email'], token_data['expires_in'])
        return token_data

    except OAuthExchangeError:
        raise
    except Exception as e:
        from lib.desktop.egress import EgressUnavailable
        if isinstance(e, EgressUnavailable):
            logger.error('[Claude OAuth] egress unavailable: %s', e)
            raise OAuthExchangeError(str(e), status_code=0) from e
        logger.error('[Claude OAuth] Token exchange error: %s', e, exc_info=True)
        raise OAuthExchangeError(
            'Network error reaching Anthropic: %s' % e, status_code=0) from e


def claude_store_token(data: dict) -> dict:
    """Persist a token response the BROWSER already obtained (B1 flow)."""
    token_data = call_rust('build_claude_token_data', {
        'data': data,
        'now': time.time(),
        'from_browser': True,
        'status_code': 0,
    })
    if not save_token('claude', token_data):
        raise OAuthExchangeError(
            'Anthropic credentials could not be saved securely. Check '
            'data-directory permissions or free disk space.',
            status_code=500,
        )
    logger.info('[Claude OAuth] Stored browser-exchanged token (email=%s, expires_in=%ds)',
                token_data['email'], token_data['expires_in'])
    return token_data


def claude_refresh_token(refresh_tok: str = None,
                          user_id: str = '') -> dict | None:
    """Refresh the Claude access token using the refresh token."""
    if not refresh_tok:
        stored = load_token('claude')
        if not stored:
            logger.warning('[Claude OAuth] No stored token to refresh')
            return None
        refresh_tok = stored.get('refresh_token', '')

    if not refresh_tok:
        logger.warning('[Claude OAuth] No refresh token available')
        return None

    from lib.oauth.token_store import refresh_singleflight, token_path
    return refresh_singleflight(
        'claude', refresh_tok,
        lambda rt: _claude_refresh_upstream(rt, user_id=user_id),
        load=lambda: load_token('claude'),
        lock_path=token_path('claude') + '.refresh')


def _claude_refresh_upstream(refresh_tok: str, *, user_id: str = '') -> dict | None:
    """The actual upstream refresh (called under the singleflight lock)."""
    payload = {
        'grant_type': 'refresh_token',
        'refresh_token': refresh_tok,
        'client_id': CLAUDE_OAUTH_CONFIG['client_id'],
    }

    for attempt in range(3):
        try:
            token_url = CLAUDE_OAUTH_CONFIG['token_url']
            resp = _oauth_http_post(token_url, payload, timeout=30,
                                    user_id=user_id)

            if resp.status_code != 200:
                logger.warning('[Claude OAuth] Refresh failed (HTTP %d, attempt %d): %.300s',
                               resp.status_code, attempt + 1, resp.text)
                if attempt < 2:
                    time.sleep(2 ** attempt)
                    continue
                return None

            data = resp.json()
            access_token = data.get('access_token', '')
            new_refresh = data.get('refresh_token', refresh_tok)
            expires_in = data.get('expires_in', 28800)

            if not access_token:
                logger.error('[Claude OAuth] No access_token in refresh response')
                return None

            stored = load_token('claude') or {}
            stored.update({
                'access_token': access_token,
                'refresh_token': new_refresh,
                'expire': time.time() + expires_in,
                'expires_in': expires_in,
                'last_refresh': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()),
            })
            if not save_token('claude', stored):
                logger.error('[Claude OAuth] Refreshed token could not be persisted')
                return None
            logger.info('[Claude OAuth] Token refreshed (expires_in=%ds)', expires_in)
            return stored

        except Exception as e:
            from lib.desktop.egress import EgressUnavailable
            if isinstance(e, EgressUnavailable):
                logger.warning('[Claude OAuth] refresh egress unavailable: %s', e)
                return None
            logger.warning('[Claude OAuth] Refresh error (attempt %d): %s',
                           attempt + 1, e)
            if attempt < 2:
                time.sleep(2 ** attempt)

    return None


def claude_get_valid_token(user_id: str = '') -> str | None:
    """Get a valid Claude access token, refreshing if needed."""
    stored = load_token('claude')
    if not stored:
        return None

    access_token = stored.get('access_token', '')
    expire = stored.get('expire', 0)

    if not access_token:
        return None

    if time.time() > expire - _TOKEN_REFRESH_BUFFER:
        logger.info('[Claude OAuth] Token expiring soon, refreshing…')
        refreshed = claude_refresh_token(stored.get('refresh_token', ''),
                                         user_id=user_id)
        if refreshed:
            return refreshed.get('access_token')
        logger.warning('[Claude OAuth] Refresh failed, using potentially expired token')

    return access_token


def _explain_exchange_failure(status: int, body: str, provider: str) -> str:
    """Turn an upstream non-200 token-exchange response into a clear message."""
    return call_rust('explain_exchange_failure', {
        'status': status,
        'body': body or '',
        'provider': provider,
    })


def _extract_email_from_token(token_response: dict) -> str:
    """Extract email from token response or ID token JWT."""
    return call_rust('extract_email_from_token', {
        'token_response': token_response if isinstance(token_response, dict) else {},
    })
