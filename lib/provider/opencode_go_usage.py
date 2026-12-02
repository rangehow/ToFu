"""OpenCode Go provider usage backed by pure-Rust payload parsing & summary."""

from __future__ import annotations

import time

from lib.log import get_logger
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

PLAN_KEY = 'opencode_go'
USAGE_URL = 'https://opencode.ai/inference/go/v1/usage'
METER_ORDER = ('rolling', 'weekly', 'monthly')
_MAX_RESPONSE_BYTES = 1024 * 1024


def parse_opencode_go_usage(payload: object, *, now: float | None = None) -> dict | None:
    """Project the documented ``usage`` payload; ``None`` on shape drift."""
    return _rust_bridge.call(
        'prov_parse_opencode_go_usage',
        {'payload': payload, 'now': time.time() if now is None else now},
        sanitize=True,
    )


def _unavailable(reason: str) -> dict:
    return {'source': 'provider_api', 'status': 'unavailable', 'reason': reason}


def _read_one(api_key: str, *, now: float | None = None) -> dict:
    from lib.http_transport.client import http_get

    try:
        response = http_get(USAGE_URL, headers={
            'Authorization': f'Bearer {api_key}',
            'Accept': 'application/json',
        })
        status = int(getattr(response, 'status_code', 0) or 0)
        if status != 200:
            reason = str(_rust_bridge.call('prov_command_code_status_reason', {'status': status}))
            return _unavailable(reason)
        content = getattr(response, 'content', b'') or b''
        if len(content) > _MAX_RESPONSE_BYTES:
            return _unavailable('response_too_large')
        snapshot = parse_opencode_go_usage(response.json(), now=now)
    except Exception as error:
        logger.debug('[OpenCodeGoUsage] usage read failed: %s', error)
        return _unavailable('network_failed')
    if snapshot is None:
        return _unavailable('shape_drift')
    return {'status': 'ok', **snapshot}


def read_opencode_go_usage(repository, boundary) -> dict:
    """Read every connected Go account's meters; never raises."""
    from lib.oauth.plan_accounts import account_id_for_credential, plan_credentials
    from lib.subscription_quota import account_quota_cache_key, record_subscription_quota

    try:
        authority = repository.get(boundary)
    except Exception as error:
        logger.debug('[OpenCodeGoUsage] authority unavailable: %s', error)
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
            api_key, _oauth, _headers = decode_credential_secret(
                repository.resolve_secret(boundary, reference), kind='api_key')
        except Exception as error:
            logger.debug('[OpenCodeGoUsage] account credential unavailable: %s', error)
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


__all__ = [
    'METER_ORDER', 'PLAN_KEY', 'USAGE_URL',
    'parse_opencode_go_usage', 'read_opencode_go_usage',
]
