"""OpenCode Go provider usage, read from the provider's documented endpoint.

``GET https://opencode.ai/inference/go/v1/usage`` with the same ``Bearer`` API
key the plan uses for inference.  The response carries one meter per Go limit:
``rolling`` (the 5-hour limit), ``weekly`` and ``monthly``; each states the
used percentage and its reset instant.  This is the provider's own accounting,
not a local estimate — a request without a covered key answers ``401``/``403``
and is reported as unavailable rather than converted into a zero.

The API key never leaves this module except as the upstream ``Authorization``
header: callers receive meter values and a secret-free ``reason`` only.  The
plan-provider registry itself (which plans publish a usage API at all) is owned
by ``lib.provider.plan_quota``.
"""

from __future__ import annotations

import datetime
import time
from collections.abc import Mapping

from lib.log import get_logger

logger = get_logger(__name__)

PLAN_KEY = 'opencode_go'
USAGE_URL = 'https://opencode.ai/inference/go/v1/usage'
# Provider-defined meter identity and order; the documented response shape.
METER_ORDER = ('rolling', 'weekly', 'monthly')
# Same response-byte bound the Codex control-plane reader applies.
_MAX_RESPONSE_BYTES = 1024 * 1024


def _number(value: object) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    parsed = float(value)
    if parsed != parsed or parsed in (float('inf'), float('-inf')):
        return None
    return parsed


def _epoch(value: object) -> int | None:
    text = str(value or '').strip()
    if not text:
        return None
    try:
        parsed = datetime.datetime.fromisoformat(text.replace('Z', '+00:00'))
    except (TypeError, ValueError, OverflowError):
        return None
    if parsed.tzinfo is None:
        return None
    stamp = int(parsed.astimezone(datetime.timezone.utc).timestamp())
    return stamp if stamp > 0 else None


def parse_opencode_go_usage(
        payload: object, *, now: float | None = None) -> dict | None:
    """Project the documented ``usage`` payload; ``None`` on shape drift.

    Never invents a meter: only meters the provider reports appear, in the
    provider's documented order.  A missing ``used_percent`` makes that meter
    absent, and a payload with no usable meter yields ``None``.
    """
    usage = payload.get('usage') if isinstance(payload, Mapping) else None
    if not isinstance(usage, Mapping):
        return None
    windows = []
    for name in METER_ORDER:
        meter = usage.get(name)
        if not isinstance(meter, Mapping):
            continue
        used = _number(meter.get('percent'))
        if used is None:
            continue
        used = round(max(0.0, min(used, 100.0)), 3)
        window: dict = {
            'name': name,
            'used_percent': used,
            'remaining_percent': round(100.0 - used, 3),
        }
        resets_at = _epoch(meter.get('resetsAt'))
        if resets_at is not None:
            window['resets_at'] = resets_at
        status = str(meter.get('status') or '').strip()
        if status:
            window['status'] = status[:32]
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


def _read_one(api_key: str, *, now: float | None = None) -> dict:
    """One authenticated read of one plan key's meters; never raises."""
    from lib.http_transport.client import http_get

    try:
        response = http_get(USAGE_URL, headers={
            'Authorization': f'Bearer {api_key}',
            'Accept': 'application/json',
        })
        status = int(getattr(response, 'status_code', 0) or 0)
        if status == 401:
            return _unavailable('unauthorized')
        if status == 403:
            return _unavailable('entitlement')
        if status != 200:
            return _unavailable(f'http_{status}')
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
    """Read every connected Go account's meters; never raises.

    ``repository`` is the owner-bound model-routing repository: provider
    identity and secret references are read from the caller's own authority
    snapshot, and each plaintext key is resolved only for its own outbound
    request. One key's failure never hides a sibling account's reading.
    """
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
        row = account_rows.get(credential_id) or {}
        if row.get('is_default'):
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


__all__ = [
    'METER_ORDER',
    'PLAN_KEY',
    'USAGE_URL',
    'parse_opencode_go_usage',
    'read_opencode_go_usage',
]