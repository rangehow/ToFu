"""Command Code provider usage, read from the plan key's own meters.

``GET https://api.commandcode.ai/alpha/whoami?limits=1`` proves the API key and
names the organization; ``GET /alpha/billing/credits?orgId=…`` returns that
plan's ``credits.windowLimits``: the rolling 5-hour (``fiveHour``) and
``weekly`` meters, each stating the used and cap credit value plus an epoch
millisecond ``resetAt``.  These are the same two meters the CLI's ``/usage``
view reads.  The Provider API and this control plane share one Bearer key.

Only a meter the provider reported is published.  There is no monthly
percentage here: the credits payload states remaining credits, not the plan's
monthly pool, so this module never invents a denominator.  A rejected key, an
uncovered account, an unreachable endpoint or a drifted body stays an explicit
``unavailable`` reason rather than a zero or a local estimate.
"""

from __future__ import annotations

import time
from collections.abc import Mapping
from urllib.parse import quote

from lib.log import get_logger

logger = get_logger(__name__)

PLAN_KEY = 'command_code'
API_ORIGIN = 'https://api.commandcode.ai'
WHOAMI_URL = f'{API_ORIGIN}/alpha/whoami'
CREDITS_URL = f'{API_ORIGIN}/alpha/billing/credits'
#: Provider-defined window identity and order; the documented ``/usage`` shape.
WINDOW_ORDER = (('fiveHour', 'rolling'), ('weekly', 'weekly'))
# Same response-byte bound the other provider readers apply.
_MAX_RESPONSE_BYTES = 1024 * 1024


def _number(value: object) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    parsed = float(value)
    if parsed != parsed or parsed in (float('inf'), float('-inf')):
        return None
    return parsed


def _epoch_seconds(value: object) -> int | None:
    """A provider reset instant, seconds since epoch; millis are normalized."""
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    stamp = float(value)
    if stamp != stamp or stamp <= 0 or stamp in (float('inf'), float('-inf')):
        return None
    if stamp > 100_000_000_000:  # epoch milliseconds, as the CLI compares it
        stamp /= 1000.0
    result = int(stamp)
    return result if result > 0 else None


def parse_command_code_usage(
        payload: object, *, now: float | None = None) -> dict | None:
    """Project ``/alpha/billing/credits``; ``None`` on shape drift.

    Never invents a window: only the documented rolling and weekly meters the
    provider actually reported appear, in that order.  A payload without a
    usable meter yields ``None`` rather than an empty 0%-used card.
    """
    credits = payload.get('credits') if isinstance(payload, Mapping) else None
    if not isinstance(credits, Mapping):
        return None
    limits = credits.get('windowLimits')
    if not isinstance(limits, Mapping):
        return None
    windows = []
    for source_name, name in WINDOW_ORDER:
        meter = limits.get(source_name)
        if not isinstance(meter, Mapping):
            continue
        used = _number(meter.get('used'))
        cap = _number(meter.get('cap'))
        if used is None or cap is None or cap <= 0:
            continue
        used = max(0.0, min(used, cap))
        used_percent = round(used / cap * 100.0, 3)
        window: dict = {
            'name': name,
            'used_percent': used_percent,
            'remaining_percent': round(100.0 - used_percent, 3),
        }
        resets_at = _epoch_seconds(meter.get('resetAt'))
        if resets_at is not None:
            window['resets_at'] = resets_at
        windows.append(window)
    if not windows:
        return None
    return {
        'source': 'provider_api',
        'captured_at': int(time.time() if now is None else now),
        'windows': windows,
    }


def _unavailable(reason: str) -> dict:
    return {'source': 'provider_api', 'status': 'unavailable', 'reason': reason}


def _headers(api_key: str) -> dict:
    return {'Authorization': f'Bearer {api_key}', 'Accept': 'application/json'}


def _status_reason(status: int) -> str:
    if status == 401:
        return 'unauthorized'
    if status == 403:
        return 'entitlement'
    return f'http_{status}'


def _json_body(response) -> object:
    content = getattr(response, 'content', b'') or b''
    if len(content) > _MAX_RESPONSE_BYTES:
        raise ValueError('response too large')
    return response.json()


def _org_id(payload: object) -> str:
    org = payload.get('org') if isinstance(payload, Mapping) else None
    value = org.get('id') if isinstance(org, Mapping) else None
    if isinstance(value, str) and value.strip():
        return value.strip()
    if isinstance(value, int) and not isinstance(value, bool):
        return str(value)
    return ''


def _read_one(api_key: str, *, now: float | None = None) -> dict:
    """One authenticated read of one plan key's meters; never raises."""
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
    """Read every connected Command Code account's meters; never raises.

    ``repository`` is the owner-bound model-routing repository: provider
    identity and secret references are read from the caller's own authority
    snapshot, and each plaintext key is resolved only for its own outbound
    request.  One key's failure never hides a sibling account's reading.
    """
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
        row = account_rows.get(credential_id) or {}
        if row.get('is_default'):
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
            futures = [(account_id, pool.submit(_read_one, api_key))
                       for account_id, api_key in resolvable]
            readings = [(account_id, future.result()) for account_id, future in futures]
    else:
        readings = [(account_id, _read_one(api_key)) for account_id, api_key in resolvable]
    for account_id, reading in readings:
        accounts[account_id] = reading
        if reading.get('status') == 'ok':
            record_subscription_quota(
                {'provider': PLAN_KEY, 'source': 'usage_api',
                 'captured_at': reading.get('captured_at'),
                 'windows': reading.get('windows') or []},
                cache_key=account_quota_cache_key(PLAN_KEY, account_id))
    if not accounts:
        return _unavailable('credential_unavailable')
    if len(accounts) == 1 and next(iter(accounts.values())).get('status') != 'ok':
        # An unavailable single reading keeps its historical exact shape.
        return next(iter(accounts.values()))
    summary = {
        'source': 'provider_api',
        'status': 'ok',
        'captured_at': int(time.time()),
        'accounts': accounts,
    }
    if default_account_id:
        summary['default_account_id'] = default_account_id
    # Preserve the single-account top-level projection consumed by earlier
    # clients while the per-account map serves the unified inventory.
    if len(accounts) == 1:
        only = next(iter(accounts.values()))
        summary.update({key: value for key, value in only.items()
                        if key != 'status'})
    return summary


def verify_command_code_plan_key(api_key: str) -> None:
    """Prove one Command Code API key against an endpoint that refuses it.

    The Provider API's ``/models`` listing is public, so a 200 listing does
    not prove key possession.  ``/alpha/whoami?limits=1`` is the control-plane
    identity read the CLI performs with the same Bearer key; it answers 401
    for an unknown key and 200 for a real one.
    """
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
    'API_ORIGIN',
    'CREDITS_URL',
    'PLAN_KEY',
    'WHOAMI_URL',
    'WINDOW_ORDER',
    'parse_command_code_usage',
    'read_command_code_usage',
    'verify_command_code_plan_key',
]
