"""lib/oauth/manager/_flow.py — OAuth flow lifecycle: start + status.

Pure flow expiry evaluation and OAuth status card projection run in pure Rust
via ``packages/tofu-oauth``. Shared flow state comes BY REFERENCE from
``._state``; the relay entrypoint from ``._relay``.
"""

import os
import sys
import threading
import time

from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust
from lib.oauth.manager._relay import _bind_relay, _run_relay_server
from lib.oauth.manager._state import (
    _FLOW_TIMEOUT,
    _active_flows,
    _flows_lock,
)

logger = get_logger(__name__)


def _loopback_callback_ok() -> bool:
    """Whether a loopback ``redirect_uri`` can reach THIS process's relay.

    ``TOFU_OAUTH_LOOPBACK=1|0`` forces the decision for operators who run a
    source checkout on their own laptop (1) or front the desktop build with
    a proxy (0).
    """
    override = (os.environ.get('TOFU_OAUTH_LOOPBACK') or '').strip()
    if override in ('0', '1'):
        return override == '1'
    return bool(getattr(sys, 'frozen', False))


def try_reuse_codex_login(*, owner_user_id: int) -> dict | None:
    """Explicit Login prefers an existing Codex login without a new ceremony."""
    from lib.oauth.codex_shared_login import local_owner, reconcile_shared_login
    if local_owner(owner_user_id) is None:
        return None
    from lib.oauth.token_store import load_token
    reconcile_shared_login(owner_user_id=owner_user_id, explicit=True)
    token = load_token('codex') or {}
    if not token.get('codex_shared_reference'):
        return None
    if not token.get('access_token'):
        return {'provider': 'codex', 'status': 'error',
                'error': 'Existing Codex login is unavailable; update it in Codex, then retry',
                'auth_issue': token.get('shared_login_issue', '')}
    flow_id = call_rust('generate_state_hex')
    with _flows_lock:
        _active_flows['codex'] = {'flow_id': flow_id, 'owner_user_id': owner_user_id,
                                  'status': 'started', 'started_at': time.time()}
    from lib.oauth.manager._exchange import _finalize_login_success
    result = _finalize_login_success('codex', token, via='shared_codex',
                                     flow_id=flow_id, owner_user_id=owner_user_id)
    return {**result, 'credential_source': token.get('credential_source', '')}


def start_oauth_flow(provider: str, *, owner_user_id: int,
                     prefer_console: bool = False) -> dict:
    """Start an OAuth login flow."""
    from lib.identity import require_user_id
    owner_user_id = require_user_id(
        owner_user_id, context='OAuth flow owner')
    flow_id = call_rust('generate_state_hex')

    from lib.oauth.manager._device import stop_device_flow
    stop_device_flow(provider)
    if provider == 'codex':
        reused = try_reuse_codex_login(owner_user_id=owner_user_id)
        if reused is not None:
            return reused

    relay_server = None
    if provider == 'claude':
        from lib.oauth.claude import CLAUDE_OAUTH_CONFIG, claude_build_auth_url
        if prefer_console:
            logger.info('[OAuth] claude flow forced onto the console callback '
                        'by an explicit caller request')
        elif _loopback_callback_ok():
            relay_server = _bind_relay('claude',
                                       CLAUDE_OAUTH_CONFIG['callback_port'],
                                       '')
            if relay_server is None:
                logger.info('[OAuth] claude loopback port busy — using the '
                            'console callback (manual code paste)')
        flow = claude_build_auth_url(use_loopback=relay_server is not None)
        if relay_server is not None:
            relay_server.RequestHandlerClass.expected_state = flow['state']
    elif provider == 'codex':
        from lib.oauth.codex import codex_build_auth_url
        flow = codex_build_auth_url()
        if _loopback_callback_ok():
            relay_server = _bind_relay(
                'codex', flow['callback_port'], flow['state'])
            if relay_server is None:
                logger.info('[OAuth] codex loopback port busy — using manual '
                            'callback URL capture')
        else:
            logger.info('[OAuth] codex browser is not known to be local — '
                        'using manual callback URL capture')
    else:
        return {'error': f'Unknown provider: {provider}'}

    redirect_mode = 'loopback'
    if provider == 'claude':
        redirect_mode = 'loopback' if relay_server is not None else 'console'
    elif provider == 'codex':
        redirect_mode = 'loopback' if relay_server is not None else 'manual'

    with _flows_lock:
        _active_flows[provider] = {
            'flow_id': flow_id,
            'status': 'started',
            'auth_url': flow['auth_url'],
            'state': flow['state'],
            'pkce': flow['pkce'],
            'started_at': time.time(),
            'error': None,
            'email': None,
            'owner_user_id': owner_user_id,
            'redirect_uri': flow.get('redirect_uri', ''),
            'redirect_mode': redirect_mode,
            'exchange': flow.get('exchange'),
        }

    if relay_server is not None:
        thread = threading.Thread(
            target=_run_relay_server,
            args=(provider, flow['callback_port'], flow['state']),
            kwargs={'server': relay_server, 'flow_id': flow_id},
            daemon=True,
            name=f'oauth-relay-{provider}',
        )
        thread.start()
        logger.info('[OAuth] Started %s flow — relay on :%d, auth URL ready',
                     provider, flow['callback_port'])
    else:
        logger.info('[OAuth] Started %s flow — auth URL ready (manual callback capture required)',
                     provider)
    return {
        'auth_url': flow['auth_url'],
        'status': 'started',
        'provider': provider,
        'callback_port': flow['callback_port'],
        'redirect_mode': redirect_mode,
        'exchange': flow.get('exchange', {}),
    }


def get_oauth_status(
    provider: str, *, owner_user_id: int | None = None, provider_status=None,
) -> dict:
    """Get current OAuth status for a provider."""
    return _get_oauth_status(provider, owner_user_id=owner_user_id,
                             provider_status=provider_status)


def _get_oauth_status(
    provider: str, *, owner_user_id: int | None, provider_status=None,
) -> dict:
    from lib.oauth.token_store import load_token

    now = time.time()
    with _flows_lock:
        flow = _active_flows.get(provider, {})
        if flow and call_rust('is_flow_expired', {
            'flow': flow,
            'now': now,
            'default_timeout': float(_FLOW_TIMEOUT),
        }, sanitize=True):
            started_at = flow.get('started_at', 0)
            logger.info('[OAuth] Auto-expiring stale %s flow (started %.0fs ago)',
                        provider, now - started_at)
            _active_flows.pop(provider, None)
            flow = {}

    stored = load_token(provider)
    if (stored or {}).get('codex_shared_reference'):
        from lib.oauth.codex_shared_login import local_owner
        if local_owner(owner_user_id) != stored['codex_shared_reference'].get('owner_user_id'):
            stored = None
    if provider_status is None:
        from lib.oauth.outbound import managed_oauth_provider_status
        provider_status = managed_oauth_provider_status(
            provider, owner_user_id=owner_user_id)

    return call_rust('project_oauth_status', {
        'provider': provider,
        'flow': flow or None,
        'stored': stored,
        'provider_status': provider_status or {},
        'now': time.time(),
    }, sanitize=True)


def get_all_oauth_status(*, owner_user_id: int | None = None,
                         provider_statuses: dict | None = None) -> dict:
    """Get OAuth status for all supported providers."""
    from lib.oauth.outbound import managed_oauth_provider_statuses

    statuses = (provider_statuses if provider_statuses is not None
                else managed_oauth_provider_statuses(owner_user_id=owner_user_id))
    return {provider: _get_oauth_status(
        provider, owner_user_id=owner_user_id, provider_status=status)
        for provider, status in statuses.items()}
