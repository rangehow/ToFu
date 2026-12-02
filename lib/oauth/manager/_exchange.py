"""lib/oauth/manager/_exchange.py — token exchange, store, and logout.

Pure CSRF/callback exchange validation and error-envelope kind mapping execute
in pure Rust via ``packages/tofu-oauth``. All flow + server state comes BY
REFERENCE from ``._state`` — these functions mutate the shared dicts in place.
"""

from lib.error_envelope import make_envelope
from lib.log import audit_log, get_logger
from lib.oauth._rust_bridge import call as call_rust
from lib.oauth.manager._state import (
    _active_flows,
    _active_servers,
    _flows_lock,
    _servers_lock,
    _update_active_flow,
    guard_flow_write,
)

logger = get_logger(__name__)


def _exchange_error_envelope(exc: BaseException) -> dict:
    """Preserve the provider's real OAuth reason in the shared error shape."""
    status_code = int(getattr(exc, 'status_code', 0) or 0)
    kind = call_rust('exchange_error_kind', {'status_code': status_code})
    reason = str(exc)
    detail = str(getattr(exc, 'detail', '') or reason)
    return make_envelope(
        kind,
        message=reason,
        detail=detail,
        context='oauth-exchange',
        source='oauth-manager',
        raw=reason,
    )


def _finalize_login_success(
    provider: str,
    token: dict,
    via: str = '',
    *,
    flow_id: str,
    owner_user_id: int,
) -> dict:
    """Shared success tail for every login path (code exchange, B1 browser, device)."""
    if not _update_active_flow(
        provider,
        flow_id,
        status='success',
        email=token.get('email', ''),
    ):
        return {'error': 'OAuth flow has changed. Please start a new login.'}
    audit_kwargs = {'provider': provider, 'email': token.get('email', '')}
    if via:
        audit_kwargs['via'] = via
    audit_log('oauth_login', **audit_kwargs)
    provider_ready = False
    provision_warning = ''
    try:
        from lib.oauth.outbound import provision_oauth_provider
        provision_oauth_provider(provider, owner_user_id=owner_user_id)
        from lib.model_routing import OwnerBoundary
        from lib.provider.subscription_catalog import refresh_subscription_catalog
        refresh_subscription_catalog(
            OwnerBoundary.create(owner_user_id), provider)
    except Exception as e:
        provision_warning = str(e)[:300]
        logger.error('[OAuth] Failed to provision provider for %s: %s',
                     provider, e, exc_info=True)
    try:
        from lib.oauth.outbound import managed_oauth_provider_status
        provider_ready = managed_oauth_provider_status(
            provider, owner_user_id=owner_user_id).get('provider_ready', False)
    except Exception as e:
        provision_warning = provision_warning or str(e)[:300]
        logger.error('[OAuth] Failed to read provider readiness for %s: %s',
                     provider, e, exc_info=True)
    return {
        'ok': True,
        'provider': provider,
        'email': token.get('email', ''),
        'status': 'success',
        'authenticated': True,
        'provider_ready': provider_ready,
        'warning': provision_warning,
    }


def exchange_code(provider: str, code: str, state: str = '', *,
                  owner_user_id: int, manual: bool = False) -> dict:
    """Exchange an authorization code for tokens."""
    if not code:
        return {'error': 'No authorization code provided'}

    from lib.identity import require_user_id
    owner_user_id = require_user_id(
        owner_user_id, context='OAuth exchange owner')

    with _flows_lock:
        flow = _active_flows.get(provider, {})

    checked = call_rust('validate_callback_exchange', {
        'flow': flow or None,
        'code': code,
        'state': state or '',
        'owner_user_id': owner_user_id,
        'manual': bool(manual),
    }, sanitize=True)
    if not checked['ok']:
        if checked.get('mark_error'):
            logger.warning('[OAuth] state mismatch for %s — rejecting code exchange '
                           '(possible CSRF)', provider)
            _update_active_flow(
                provider, checked.get('flow_id', ''),
                status='error', error=checked.get('mark_code', 'state_mismatch'))
        return {'error': checked['error']}

    flow_id = checked['flow_id']
    pkce_verifier = checked['pkce_verifier']
    state = checked['state']
    flow_redirect_uri = checked['redirect_uri']

    logger.info('[OAuth] Exchanging code for %s tokens (code_len=%d)', provider, len(code))

    if not _update_active_flow(provider, flow_id, status='exchanging'):
        return {'error': 'OAuth flow has changed. Please start a new login.'}

    from lib.oauth.token_store import OAuthExchangeError, guarded_login_write
    guard = guard_flow_write(provider, flow_id, owner_user_id)
    try:
        with guarded_login_write(guard):
            if provider == 'claude':
                from lib.oauth.claude import claude_exchange_code
                token = claude_exchange_code(code, pkce_verifier, state=state,
                                             user_id=str(owner_user_id),
                                             redirect_uri=flow_redirect_uri)
            elif provider == 'codex':
                from lib.oauth.codex import codex_exchange_code
                token = codex_exchange_code(
                    code, pkce_verifier, user_id=str(owner_user_id))
            else:
                token = None
    except OAuthExchangeError as e:
        with guard(provider) as current:
            if not current:
                return {'error': 'OAuth flow has changed. Please start a new login.'}
        envelope = _exchange_error_envelope(e)
        _update_active_flow(
            provider, flow_id, status='error', error=envelope)
        return {'error': envelope, 'status_code': e.status_code, 'detail': e.detail}

    if token:
        return _finalize_login_success(
            provider, token, flow_id=flow_id, owner_user_id=owner_user_id)
    _update_active_flow(
        provider, flow_id, status='error', error='Token exchange failed')
    return {'error': 'Token exchange failed. The code may have expired.'}


def store_token(provider: str, token_response: dict, *,
                owner_user_id: int) -> dict:
    """Persist a token response the BROWSER obtained itself (B1 flow)."""
    if provider not in ('claude', 'codex'):
        return {'error': f'Unknown provider: {provider}'}
    from lib.identity import require_user_id
    owner_user_id = require_user_id(
        owner_user_id, context='OAuth browser exchange owner')
    with _flows_lock:
        flow = _active_flows.get(provider, {})
    if flow.get('owner_user_id') != owner_user_id:
        return {'error': 'No active OAuth flow found. Please start a new login first.'}
    flow_id = str(flow.get('flow_id') or '')

    from lib.oauth.token_store import OAuthExchangeError, guarded_login_write
    guard = guard_flow_write(provider, flow_id, owner_user_id)
    try:
        with guarded_login_write(guard):
            if provider == 'claude':
                from lib.oauth.claude import claude_store_token
                token = claude_store_token(token_response)
            elif provider == 'codex':
                from lib.oauth.codex import codex_store_token
                token = codex_store_token(token_response)
    except OAuthExchangeError as e:
        envelope = _exchange_error_envelope(e)
        _update_active_flow(
            provider, flow_id, status='error', error=envelope)
        return {'error': envelope, 'status_code': e.status_code, 'detail': e.detail}

    return _finalize_login_success(
        provider, token, via='browser_exchange', flow_id=flow_id,
        owner_user_id=owner_user_id)


def logout_oauth(provider: str, *, owner_user_id: int | None = None) -> dict:
    """Logout and invalidate every projection derived from the credential."""
    from lib.oauth.token_store import delete_token, load_token

    with _flows_lock:
        flow = _active_flows.pop(provider, None) or {}
        cancel = flow.get('cancel_event')
        if cancel is not None:
            cancel.set()
    stored = load_token(provider) or {}
    deleted = delete_token(provider)
    if not deleted:
        audit_log('oauth_logout_failed', provider=provider,
                  reason='credential_delete_failed')
        logger.error('[OAuth] Logout for %s stopped because the credential '
                     'could not be deleted', provider)
        return {'ok': False, 'provider': provider,
                'error': 'credential_delete_failed'}

    try:
        from lib.oauth.outbound import deprovision_oauth_provider
        deprovision_oauth_provider(
            provider, owner_user_id=owner_user_id)
    except Exception as deprovision_error:
        logger.error('[OAuth] Failed to deprovision provider for %s: %s',
                     provider, deprovision_error, exc_info=True)

    with _servers_lock:
        old = _active_servers.pop(provider, None)
    if old:
        try:
            old.server_close()
        except Exception as e:
            logger.debug('[OAuth] Error closing relay server for %s: %s', provider, e)

    if provider == 'codex':
        from lib.oauth.codex_catalog import (
            forget_pending_codex_catalog, stop_codex_catalog_refresher)
        stop_codex_catalog_refresher()
        forget_pending_codex_catalog()
        try:
            from lib.subscription_quota import clear_subscription_quota
            clear_subscription_quota(provider, cache_key='oauth_codex')
        except Exception as quota_cleanup_error:
            logger.warning('[OAuth] Codex quota-cache cleanup failed: %s',
                           quota_cleanup_error)
        account_id = str(stored.get('account_id') or '').strip()
        if account_id:
            try:
                from lib.oauth.codex_usage import clear_codex_usage_reset_cache
                clear_codex_usage_reset_cache(account_id=account_id)
            except Exception as reset_cleanup_error:
                logger.warning('[OAuth] Codex reset-cache cleanup failed: %s',
                               reset_cleanup_error)
        else:
            logger.debug('[OAuth] Codex reset-cache cleanup skipped: '
                         'credential had no account identity')

    audit_event = 'oauth_logout'
    audit_log(audit_event, provider=provider)
    logger.info('[OAuth] Logged out from %s', provider)
    return {'ok': True, 'provider': provider}
