"""lib/oauth/codex.py — OpenAI Codex (ChatGPT Plus) OAuth PKCE authentication.

Pure OAuth config, auth-URL/PKCE construction, deviceauth response parsing,
JWT claim & account-snapshot decoding, account fingerprinting, and error
classification execute in pure Rust via ``packages/tofu-oauth``. This module
owns HTTP transport, token-store I/O, and legacy translator re-exports.
"""

from dataclasses import dataclass, field
import json
import math
import time

from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust
from lib.oauth.http import http_post
from lib.oauth.token_store import OAuthExchangeError, live_token_resolution, load_token, save_token

logger = get_logger(__name__)

__all__ = [
    'CODEX_OAUTH_CONFIG',
    'codex_build_auth_url',
    'codex_device_request_user_code',
    'codex_device_poll_token',
    'codex_exchange_code',
    'codex_store_token',
    'codex_refresh_token',
    'codex_get_valid_token',
    'codex_get_valid_token_snapshot',
    'CodexAccessTokenSnapshot',
    'account_fingerprint',
    'codex_access_token_account_id',
    'codex_translate_request',
    'codex_translate_sse_event',
]

CODEX_OAUTH_CONFIG: dict = call_rust('provider_configs')['codex']
_TOKEN_REFRESH_BUFFER = 300  # 5 minutes


def _oauth_http_post(url: str, payload: dict, *, timeout: float = 30,
                     user_id: str = ''):
    """Token-endpoint POST (form-encoded) — direct when reachable, desktop egress otherwise."""
    from lib.desktop import egress as _eg
    route = _eg.route_request(url, user_id=user_id)
    if route == 'direct':
        return http_post(
            url, data=payload,
            headers={'Content-Type': 'application/x-www-form-urlencoded'},
            timeout=timeout)
    from urllib.parse import urlencode
    return _eg.egress_http(
        url, method='POST',
        headers={'Content-Type': 'application/x-www-form-urlencoded'},
        body=urlencode(payload).encode(),
        timeout=timeout, user_id=user_id)


def codex_build_auth_url() -> dict:
    """Build the Codex OAuth authorization URL with PKCE via Rust."""
    result = call_rust('codex_build_auth_url')
    logger.info('[Codex OAuth] Built auth URL (state=%s)', result['state'][:8])
    return result


def _oauth_http_post_json(url: str, obj: dict, *, timeout: float = 30,
                          user_id: str = ''):
    """JSON POST variant of :func:`_oauth_http_post` for deviceauth endpoints."""
    from lib.desktop import egress as _eg
    route = _eg.route_request(url, user_id=user_id)
    if route == 'direct':
        return http_post(url, json=obj, timeout=timeout)
    return _eg.egress_http(
        url, method='POST',
        headers={'Content-Type': 'application/json',
                 'Accept': 'application/json'},
        body=json.dumps(obj).encode(),
        timeout=timeout, user_id=user_id)


def _resp_body_text(resp) -> str:
    raw = getattr(resp, 'text', None)
    if isinstance(raw, str) and raw:
        return raw
    try:
        return json.dumps(resp.json())
    except Exception:
        return ''


def codex_device_request_user_code(user_id: str = '') -> dict:
    """Start a device-authorization flow: mint a user code."""
    url = CODEX_OAUTH_CONFIG['device_usercode_url']
    from lib.desktop.egress import EgressUnavailable
    try:
        resp = _oauth_http_post_json(
            url, {'client_id': CODEX_OAUTH_CONFIG['client_id']},
            timeout=30, user_id=user_id)
    except EgressUnavailable as e:
        logger.error('[Codex OAuth] device usercode request failed: %s', e)
        raise OAuthExchangeError(
            'Could not reach OpenAI device login: %s' % e,
            status_code=0, reason=e.reason) from e
    except Exception as e:
        logger.error('[Codex OAuth] device usercode request failed: %s', e)
        raise OAuthExchangeError(
            'Could not reach OpenAI device login: %s' % e, status_code=0) from e
    result = call_rust('codex_parse_device_usercode', {
        'status': resp.status_code,
        'body': _resp_body_text(resp),
    })
    logger.info('[Codex OAuth] device flow started (interval=%ds)', result['interval'])
    return result


def codex_device_poll_token(device_auth_id: str, user_code: str,
                            user_id: str = '') -> dict | None:
    """One poll of the device-token endpoint."""
    url = CODEX_OAUTH_CONFIG['device_token_url']
    from lib.desktop.egress import EgressUnavailable
    try:
        resp = _oauth_http_post_json(
            url, {'device_auth_id': device_auth_id, 'user_code': user_code},
            timeout=30, user_id=user_id)
    except EgressUnavailable as e:
        logger.warning('[Codex OAuth] device poll failed: %s', e)
        raise OAuthExchangeError(
            'Could not reach OpenAI device login: %s' % e,
            status_code=0, reason=e.reason) from e
    except Exception as e:
        logger.warning('[Codex OAuth] device poll failed: %s', e)
        raise OAuthExchangeError(
            'Could not reach OpenAI device login: %s' % e, status_code=0) from e
    parsed = call_rust('codex_parse_device_poll', {
        'status': resp.status_code,
        'body': _resp_body_text(resp),
    })
    if parsed.get('pending'):
        return None
    logger.info('[Codex OAuth] device flow authorized — exchanging code')
    return {
        'authorization_code': parsed['authorization_code'],
        'code_verifier': parsed['code_verifier'],
        'code_challenge': parsed.get('code_challenge', ''),
    }


def _save_login_token(token_data: dict) -> bool:
    """Commit a new login after any older refresh, never underneath it."""
    from lib.json_store import locked_path
    from lib.oauth.token_store import token_path
    with locked_path(token_path('codex') + '.refresh'):
        return save_token('codex', token_data)


def codex_exchange_code(code: str, pkce_verifier: str,
                        user_id: str = '',
                        redirect_uri: str = '', *, persist: bool = True) -> dict | None:
    """Exchange authorization code for Codex tokens."""
    payload = {
        'grant_type': 'authorization_code',
        'code': code,
        'redirect_uri': redirect_uri or CODEX_OAUTH_CONFIG['redirect_uri'],
        'client_id': CODEX_OAUTH_CONFIG['client_id'],
        'code_verifier': pkce_verifier,
    }

    try:
        token_url = CODEX_OAUTH_CONFIG['token_url']
        resp = _oauth_http_post(token_url, payload, timeout=30,
                                user_id=user_id)

        if resp.status_code != 200:
            if not persist:
                raise OAuthExchangeError('Codex account exchange rejected', status_code=resp.status_code)
            logger.error('[Codex OAuth] Token exchange failed (HTTP %d): %.500s',
                         resp.status_code, resp.text)
            raise OAuthExchangeError(
                _explain_exchange_failure(resp.status_code, resp.text, 'codex'),
                status_code=resp.status_code,
                detail=resp.text[:500],
            )

        data = resp.json()
        token_data = call_rust('build_codex_token_data', {
            'data': data,
            'now': time.time(),
            'from_browser': False,
            'status_code': resp.status_code,
        })
        email, account_id, plan_type = _parse_jwt_claims(token_data.get('id_token', ''))
        token_data['email'] = email
        token_data['account_id'] = account_id
        token_data['plan_type'] = plan_type

        if not persist:
            return token_data
        if not _save_login_token(token_data):
            raise OAuthExchangeError(
                'OpenAI authorized successfully, but the credentials could '
                'not be saved securely. Check data-directory permissions or '
                'free disk space.',
                status_code=500,
            )
        account_id = token_data.get('account_id', '')
        logger.info('[Codex OAuth] Token exchange successful (email=%s, account=%s, expires_in=%ds)',
                     token_data.get('email', ''), account_id[:8] if account_id else '?',
                     token_data['expires_in'])
        return token_data

    except OAuthExchangeError:
        raise
    except Exception as e:
        if not persist:
            raise OAuthExchangeError('Codex account exchange unavailable') from None
        from lib.desktop.egress import EgressUnavailable
        if isinstance(e, EgressUnavailable):
            logger.error('[Codex OAuth] egress unavailable: %s', e)
            raise OAuthExchangeError(str(e), status_code=0) from e
        logger.error('[Codex OAuth] Token exchange error: %s', e, exc_info=True)
        raise OAuthExchangeError(
            'Network error reaching OpenAI: %s' % e, status_code=0) from e


def codex_store_token(data: dict) -> dict:
    """Persist a token response the BROWSER already obtained (B1 flow)."""
    token_data = call_rust('build_codex_token_data', {
        'data': data,
        'now': time.time(),
        'from_browser': True,
        'status_code': 0,
    })
    email, account_id, plan_type = _parse_jwt_claims(token_data.get('id_token', ''))
    token_data['email'] = email
    token_data['account_id'] = account_id
    token_data['plan_type'] = plan_type
    if not _save_login_token(token_data):
        raise OAuthExchangeError(
            'OpenAI credentials could not be saved securely. Check '
            'data-directory permissions or free disk space.',
            status_code=500,
        )
    account_id = token_data.get('account_id', '')
    logger.info('[Codex OAuth] Stored browser-exchanged token (email=%s, account=%s, expires_in=%ds)',
                token_data.get('email', ''), account_id[:8] if account_id else '?',
                token_data['expires_in'])
    return token_data


@live_token_resolution()
def codex_refresh_token(refresh_tok: str = None,
                        user_id: str = '') -> dict | None:
    """Refresh the Codex access token."""
    stored = load_token('codex') or {}
    if isinstance(stored.get('codex_shared_reference'), dict):
        from lib.oauth.codex_shared_login import local_owner
        if local_owner(user_id or None) != stored['codex_shared_reference'].get('owner_user_id'):
            return None
        from lib.oauth.codex_shared_login import refresh_bound_reference
        snapshot = refresh_bound_reference(stored['codex_shared_reference'])
        return snapshot if snapshot.get('access_token') else None
    if not refresh_tok:
        stored = load_token('codex')
        if not stored:
            logger.warning('[Codex OAuth] No stored token to refresh')
            return None
        refresh_tok = stored.get('refresh_token', '')

    if not refresh_tok:
        logger.warning('[Codex OAuth] No refresh token available')
        return None

    from lib.oauth.token_store import refresh_singleflight, token_path
    return refresh_singleflight(
        'codex', refresh_tok,
        lambda rt: _codex_refresh_upstream(rt, user_id=user_id),
        load=lambda: load_token('codex'),
        lock_path=token_path('codex') + '.refresh')


def _refresh_error_code(resp) -> str:
    """Return a bounded OAuth error code from a token-endpoint response."""
    try:
        payload = resp.json()
    except Exception as exc:
        logger.debug('[CodexOAuth] refresh error body was not JSON: %s', exc,
                     exc_info=True)
        return ''
    return call_rust('codex_refresh_error_code', {'payload': payload})['code']


def _invalidate_rejected_refresh_token(refresh_tok: str, reason: str) -> None:
    """Persist terminal refresh rejection without overwriting a newer login."""
    stored = load_token('codex') or {}
    if stored.get('refresh_token') != refresh_tok:
        logger.info('[Codex OAuth] Rejected refresh token was already replaced')
        return
    stored['refresh_token'] = ''
    stored['refresh_invalidated_at'] = time.time()
    stored['refresh_invalidated_reason'] = reason[:64]
    if not save_token('codex', stored):
        logger.error('[Codex OAuth] Could not persist terminal refresh rejection')


def _codex_refresh_upstream(refresh_tok: str, *, user_id: str = '') -> dict | None:
    """The actual upstream refresh (called under the singleflight lock)."""
    payload = {
        'grant_type': 'refresh_token',
        'refresh_token': refresh_tok,
        'client_id': CODEX_OAUTH_CONFIG['client_id'],
    }

    for attempt in range(3):
        try:
            token_url = CODEX_OAUTH_CONFIG['token_url']
            resp = _oauth_http_post(token_url, payload, timeout=30,
                                    user_id=user_id)

            if resp.status_code != 200:
                try:
                    err_payload = resp.json()
                except Exception:
                    err_payload = None
                classified = call_rust('codex_refresh_error_code', {'payload': err_payload})
                error_code = classified['code']
                if classified['terminal']:
                    logger.warning(
                        '[Codex OAuth] Refresh token rejected permanently '
                        '(HTTP %d, code=%s); sign-in required',
                        resp.status_code, error_code)
                    _invalidate_rejected_refresh_token(refresh_tok, error_code)
                    return None
                logger.warning('[Codex OAuth] Refresh failed (HTTP %d, attempt %d)',
                               resp.status_code, attempt + 1)
                if attempt < 2:
                    time.sleep(2 ** attempt)
                    continue
                return None

            data = resp.json()
            access_token = data.get('access_token', '')
            new_refresh = data.get('refresh_token', refresh_tok)
            id_token = data.get('id_token', '')
            expires_in = data.get('expires_in', 3600)

            if not access_token:
                logger.error('[Codex OAuth] No access_token in refresh response')
                return None

            email, account_id, plan_type = _parse_jwt_claims(id_token)

            stored = load_token('codex') or {}
            old_plan = stored.get('plan_type', '')
            stored.update({
                'access_token': access_token,
                'refresh_token': new_refresh,
                'id_token': id_token,
                'account_id': account_id or stored.get('account_id', ''),
                'email': email or stored.get('email', ''),
                'plan_type': plan_type or old_plan,
                'expire': time.time() + expires_in,
                'expires_in': expires_in,
                'last_refresh': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()),
            })
            stored.pop('refresh_invalidated_at', None)
            stored.pop('refresh_invalidated_reason', None)
            if not save_token('codex', stored):
                logger.error('[Codex OAuth] Refreshed token could not be persisted')
                return None
            if plan_type and plan_type != old_plan:
                try:
                    from lib.oauth.outbound import provision_oauth_provider
                    provision_oauth_provider('codex', plan_type=plan_type)
                    from lib.oauth.codex_catalog import trigger_codex_catalog_refresh
                    trigger_codex_catalog_refresh()
                    logger.info('[Codex OAuth] Plan changed %s → %s, re-provisioned',
                                old_plan or '?', plan_type)
                except Exception as e:
                    logger.warning('[Codex OAuth] plan-change re-provision failed: %s', e)
            logger.info('[Codex OAuth] Token refreshed (expires_in=%ds)', expires_in)
            return stored

        except Exception as e:
            from lib.desktop.egress import EgressUnavailable
            if isinstance(e, EgressUnavailable):
                logger.warning('[Codex OAuth] refresh egress unavailable')
                return None
            logger.warning('[Codex OAuth] Refresh error (attempt %d, type=%s)',
                           attempt + 1, type(e).__name__)
            if attempt < 2:
                time.sleep(2 ** attempt)

    return None


@dataclass(frozen=True, slots=True)
class CodexAccessTokenSnapshot:
    """Bearer and account of one credential result, never two store reads."""

    access_token: str = field(repr=False)
    account_id: str = field(repr=False)
    bearer_account_id: str = field(default='', repr=False)


def account_fingerprint(account_id: str) -> str:
    """Stable non-wire identity of a Codex grant account."""
    if not isinstance(account_id, str) or not account_id:
        return ''
    return call_rust('account_fingerprint', {'account_id': account_id})


def codex_access_token_account_id(token: str) -> str:
    """Read only the account claim of this trusted source's exact bearer."""
    if not isinstance(token, str) or not token:
        return ''
    return call_rust('codex_access_token_account_id', {'token': token})


def _access_snapshot(stored: dict | None) -> CodexAccessTokenSnapshot | None:
    if not isinstance(stored, dict):
        return None
    snap = call_rust('extract_codex_access_snapshot', {'stored': stored})
    if snap is None:
        return None
    return CodexAccessTokenSnapshot(
        snap['access_token'],
        snap['account_id'],
        snap['bearer_account_id'],
    )


def codex_get_valid_token(user_id: str = '') -> str | None:
    """Compatibility accessor for callers not using account identity."""
    snapshot = codex_get_valid_token_snapshot(user_id=user_id)
    return snapshot.access_token if snapshot else None


@live_token_resolution()
def codex_get_valid_token_snapshot(user_id: str = '') -> CodexAccessTokenSnapshot | None:
    """Get the live credential pair, refreshing if needed."""
    stored = load_token('codex')
    if not stored:
        return None

    if isinstance(stored.get('codex_shared_reference'), dict):
        from lib.oauth.codex_shared_login import local_owner
        if local_owner(user_id or None) != stored['codex_shared_reference'].get('owner_user_id'):
            return None
        if stored.get('access_token'):
            return _access_snapshot(stored)
        from lib.oauth.codex_shared_login import recover_bound_access
        return _access_snapshot(recover_bound_access(stored['codex_shared_reference'],
            initial_issue=stored.get('shared_login_issue') or 'credential_unavailable'))

    access_token = stored.get('access_token', '')
    if not access_token:
        return None
    expire = call_rust('safe_expiry_f64', {'value': stored.get('expire')})

    now = time.time()
    if now > expire - _TOKEN_REFRESH_BUFFER:
        if stored.get('refresh_invalidated_at'):
            logger.debug('[Codex OAuth] Refresh is terminally invalid; '
                         'waiting for sign-in')
        else:
            logger.info('[Codex OAuth] Token expiring soon, refreshing…')
            refreshed = codex_refresh_token(stored.get('refresh_token', ''),
                                            user_id=user_id)
            if refreshed:
                return _access_snapshot(refreshed)
        current = load_token('codex') or {}
        if isinstance(current.get('codex_shared_reference'), dict):
            return None
        current_expire = call_rust('safe_expiry_f64', {'value': current.get('expire')})
        if math.isfinite(current_expire) and time.time() < current_expire:
            logger.warning('[Codex OAuth] Refresh unavailable; using access '
                           'token only until its recorded expiry')
            return _access_snapshot(current)
        logger.warning('[Codex OAuth] Access token expired and refresh is '
                       'unavailable; sign-in required')
        return None

    return _access_snapshot(stored)


from lib.llm.responses_outbound import (  # noqa: E402  (re-export facade)
    ResponsesSSETranslator as CodexSSETranslator,
    openai_body_to_responses,
)


def codex_translate_request(body: dict) -> dict:
    """Translate Chat Completions request body to Responses API format."""
    out, _reverse = openai_body_to_responses(body, profile='codex',
                                             stream=True)
    return out


def codex_translate_sse_event(raw_line: str, translator: CodexSSETranslator) -> list[str]:
    """Convenience wrapper around ResponsesSSETranslator.translate()."""
    return [json.dumps(c, ensure_ascii=False) if isinstance(c, dict) else c
            for c in translator.translate(raw_line)]


def _explain_exchange_failure(status: int, body: str, provider: str) -> str:
    """Turn an upstream non-200 token-exchange response into a clear message."""
    return call_rust('explain_exchange_failure', {
        'status': status,
        'body': body or '',
        'provider': provider,
    })


def _parse_jwt_claims(id_token: str, *, require_account_claim=False) -> tuple[str, str, str]:
    """Parse JWT ID token to extract email, account_id and subscription plan."""
    if not isinstance(id_token, str) or not id_token:
        return '', '', ''
    claims = call_rust('parse_codex_jwt_claims', {
        'token': id_token,
        'require_account_claim': bool(require_account_claim),
    })
    return claims['email'], claims['account_id'], claims['plan_type']
