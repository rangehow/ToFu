"""Command Code provider usage backed by pure-Rust payload parsing & summary."""

from __future__ import annotations

import time
from urllib.parse import quote

from lib.log import get_logger
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

PLAN_KEY = 'command_code'
API_ORIGIN = 'https://api.commandcode.ai'
WHOAMI_URL = f'{API_ORIGIN}/alpha/whoami'
CREDITS_URL = f'{API_ORIGIN}/alpha/billing/credits'
WINDOW_ORDER = (('fiveHour', 'rolling'), ('weekly', 'weekly'))
_MAX_RESPONSE_BYTES = 1024 * 1024


def parse_command_code_usage(payload: object, *, now: float | None = None) -> dict | None:
    """Project ``/alpha/billing/credits``; ``None`` on shape drift."""
    return _rust_bridge.call(
        'prov_parse_command_code_usage',
        {'payload': payload, 'now': time.time() if now is None else now},
        sanitize=True,
    )


def _unavailable(reason: str) -> dict:
    return {'source': 'provider_api', 'status': 'unavailable', 'reason': reason}


def _headers(api_key: str) -> dict:
    return {'Authorization': f'Bearer {api_key}', 'Accept': 'application/json'}


def _status_reason(status: int) -> str:
    return str(_rust_bridge.call('prov_command_code_status_reason', {'status': status}))


def _json_body(response) -> object:
    content = getattr(response, 'content', b'') or b''
    if len(content) > _MAX_RESPONSE_BYTES:
        raise ValueError('response too large')
    return response.json()


def _org_id(payload: object) -> str:
    return str(_rust_bridge.call('prov_command_code_org_id', {'payload': payload}, sanitize=True))


def _read_one(api_key: str, *, now: float | None = None) -> dict:
    from lib.http_transport.client import http_get

    try:
        whoami = http_get(WHOAMI_URL + '?limits=1', headers=_headers(api_key))
        status = int(getattr(whoami, 'status_code', 0) or 0)
        if status != 200:
            return _unavailable(_status_reason(status))
        credits_url = CREDITS_URL
        org_id = _org_id(_json_body(whoami))
        if org_id:
            credits_url = f'{credits_url}?orgId={quote(org_id, safe="")}'
        response = http_get(credits_url, headers=_headers(api_key))
        status = int(getattr(response, 'status_code', 0) or 0)
        if status != 200:
            return _unavailable(_status_reason(status))
        snapshot = parse_command_code_usage(_json_body(response), now=now)
    except Exception as error:
        logger.debug('[CommandCodeUsage] usage read failed: %s', error)
        return _unavailable('network_failed')
    if snapshot is None:
        return _unavailable('shape_drift')
    return {'status': 'ok', **snapshot}


def read_command_code_usage(repository, boundary) -> dict:
    """Read every connected Command Code account's meters; never raises."""
    from lib.oauth.plan_accounts import account_id_for_credential, plan_credentials
    from lib.subscription_quota import account_quota_cache_key, record_subscription_quota

    try:
        authority = repository.get(boundary)
    except Exception as error:
        logger.debug('[CommandCodeUsage] authority unavailable: %s', error)
        return _unavailable('credential_unavailable')
    credentials = [row for row in plan_credentials(authority.document, PLAN_KEY)
                   if row.get('enabled', True)]
    if not credentials:
        return _unavailable('not_connected')
    from lib.model_routing.dispatch_adapter import decode_credential_secret

    accounts: dict[str, dict] = {}
    default_account_id = None
    account_rows = {
        row.get('credential_id'): row
        for row in authority.document.get('subscription_accounts') or ()
        if row.get('provider') == PLAN_KEY and row.get('credential_id')
    }
    resolvable: list[tuple[str, str]] = []
    for credential in credentials:
        credential_id = str(credential.get('credential_id') or '')
        if not credential_id:
            continue
        account_id = account_id_for_credential(PLAN_KEY, credential_id)
        if (account_rows.get(credential_id) or {}).get('is_default'):
            default_account_id = account_id
        reference = str(credential.get('secret_reference') or '')
        if not reference:
            accounts[account_id] = _unavailable('credential_unavailable')
            continue
        try:
            api_key, _oauth, _headers_extra = decode_credential_secret(
                repository.resolve_secret(boundary, reference), kind='api_key')
        except Exception as error:
            logger.debug('[CommandCodeUsage] account credential unavailable: %s', error)
            accounts[account_id] = _unavailable('credential_unavailable')
            continue
        if not api_key:
            accounts[account_id] = _unavailable('credential_unavailable')
            continue
        accounts[account_id] = {}
        resolvable.append((account_id, api_key))
    if len(resolvable) > 1:
        from concurrent.futures import ThreadPoolExecutor
        with ThreadPoolExecutor(max_workers=len(resolvable)) as pool:
            futures = [(aid, pool.submit(_read_one, key)) for aid, key in resolvable]
            readings = [(aid, fut.result()) for aid, fut in futures]
    else:
        readings = [(aid, _read_one(key)) for aid, key in resolvable]
    for account_id, reading in readings:
        accounts[account_id] = reading
        if reading.get('status') == 'ok':
            record_subscription_quota(
                {'provider': PLAN_KEY, 'source': 'usage_api',
                 'captured_at': reading.get('captured_at'),
                 'windows': reading.get('windows') or []},
                cache_key=account_quota_cache_key(PLAN_KEY, account_id))
    return dict(
        _rust_bridge.call(
            'prov_summarize_plan_usage',
            {
                'accounts': accounts,
                'default_account_id': default_account_id or '',
                'now': int(time.time()),
            },
            sanitize=True,
        )
    )


def verify_command_code_plan_key(api_key: str) -> None:
    """Prove one Command Code API key against an endpoint that refuses it."""
    from lib.http_transport.client import http_get
    from lib.model_routing.domain import ModelRoutingError

    try:
        response = http_get(WHOAMI_URL + '?limits=1', headers=_headers(api_key))
        status = int(getattr(response, 'status_code', 0) or 0)
    except Exception as error:
        raise ModelRoutingError(
            'Command Code could not verify the API key',
            kind='subscription_account_unavailable') from error
    if status == 200:
        return
    if status in (401, 403):
        raise ModelRoutingError('The Command Code API key was rejected',
                                kind='subscription_account_key_rejected')
    raise ModelRoutingError(
        f'Command Code key verification answered HTTP {status}',
        kind='subscription_account_unavailable')


__all__ = [
    'API_ORIGIN', 'CREDITS_URL', 'PLAN_KEY', 'WHOAMI_URL', 'WINDOW_ORDER',
    'parse_command_code_usage', 'read_command_code_usage',
    'verify_command_code_plan_key',
]
