"""OpenCode Go provider usage, read from the provider's documented endpoint.

``GET https://opencode.ai/inference/go/v1/usage`` with the same ``Bearer`` API
key the plan uses for inference.  The response carries one meter per Go limit:
``rolling`` (the 5-hour limit), ``weekly`` and ``monthly``; each states the
used percentage and its reset instant.  This is the provider's own accounting,
not a local estimate — a request without a covered key answers ``401``/``403``
and is reported as unavailable rather than converted into a zero.

The API key never leaves this module except as the upstream ``Authorization``
header: callers receive meter values and a secret-free ``reason`` only.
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


def _plan_secret_reference(document: Mapping) -> str:
    """The connected plan's enabled API-key secret reference, or ``''``."""
    access_ids = {
        row.get('provider_access_id')
        for row in document.get('provider_accesses') or ()
        if isinstance(row, Mapping) and row.get('provider_id') == PLAN_KEY
    }
    for row in document.get('credentials') or ():
        if not isinstance(row, Mapping):
            continue
        if row.get('provider_access_id') not in access_ids:
            continue
        if not row.get('enabled') or row.get('kind') != 'api_key':
            continue
        reference = str(row.get('secret_reference') or '')
        if reference:
            return reference
    return ''


def read_opencode_go_usage(repository, boundary) -> dict:
    """One authenticated read of the connected plan's meters; never raises.

    ``repository`` is the owner-bound model-routing repository: provider
    identity and the secret reference are read from the caller's own
    authority snapshot, and the plaintext key is resolved only for this one
    outbound request.
    """
    try:
        authority = repository.get(boundary)
        reference = _plan_secret_reference(authority.document)
        if not reference:
            return _unavailable('not_connected')
        from lib.model_routing.dispatch_adapter import decode_credential_secret

        api_key, _oauth, _headers = decode_credential_secret(
            repository.resolve_secret(boundary, reference), kind='api_key')
        if not api_key:
            return _unavailable('credential_unavailable')
    except Exception as error:
        # Repository/credential failures stay a typed absence, never a zero.
        logger.debug('[OpenCodeGoUsage] plan credential unavailable: %s', error)
        return _unavailable('credential_unavailable')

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
        snapshot = parse_opencode_go_usage(response.json())
    except Exception as error:
        logger.debug('[OpenCodeGoUsage] usage read failed: %s', error)
        return _unavailable('network_failed')
    if snapshot is None:
        return _unavailable('shape_drift')
    return {'status': 'ok', **snapshot}


#: Plan key → provider-usage reader. A plan without an entry keeps its local
#: record only; this is where a provider with a documented usage API joins.
PLAN_READERS = {PLAN_KEY: read_opencode_go_usage}


def load_plan_quotas(repository, boundary, plan_provider_ids) -> dict:
    """Provider usage for each connected plan that publishes an API."""
    quotas = {}
    for provider_id in plan_provider_ids:
        reader = PLAN_READERS.get(provider_id)
        if reader is None:
            continue
        quotas[provider_id] = reader(repository, boundary)
    return quotas


__all__ = [
    'METER_ORDER',
    'PLAN_KEY',
    'PLAN_READERS',
    'USAGE_URL',
    'load_plan_quotas',
    'parse_opencode_go_usage',
    'read_opencode_go_usage',
]