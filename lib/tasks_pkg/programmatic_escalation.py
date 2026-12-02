"""Task-local lifecycle for serial-read gateway escalation.

Responsibility
--------------
Turn a proven sequence of successful, reviewed read-only calls into one
single-request local gateway trial.  This module owns only the transient latch
and bounded diagnostics.  Tool visibility is projected later by
``lib.tools.gateway``; execution authority, schema validation, approval, and
settlement stay in the ordinary tool pipeline.

Entry points
------------
``activate_serial_gateway`` is called after authoritative tool receipts exist.
``resolve_programmatic_exposure`` is called before each provider request.

Dependencies
------------
The provider-neutral user-message classifier in
``tool_orchestration_policy``.  No provider, route, repository, or storage
module is imported here.
"""

from __future__ import annotations

from typing import Any

from lib.tasks_pkg import _core_rust_bridge as _bridge


PROGRAMMATIC_EXPOSURE_ADDITIVE = 'additive'
PROGRAMMATIC_EXPOSURE_SERIAL_GATEWAY = 'serial_gateway'
PROGRAMMATIC_WIRE_EXPOSURE_GATEWAY_ONLY = 'gateway_only'

_STATE_KEY = '_programmaticSerialGateway'
_EVENTS_KEY = '_programmaticSerialGatewayEvents'
_MAX_EVENTS = 8


def _set_events(task: dict[str, Any], events: list[dict[str, Any]]) -> None:
    rows = task.get(_EVENTS_KEY)
    if isinstance(rows, list):
        rows[:] = events
    else:
        task[_EVENTS_KEY] = list(events)


def activate_serial_gateway(
    task: dict[str, Any], messages: Any, *, round_num: int,
    chain: list[str],
) -> bool:
    """Latch gateway-only exposure after one proven serial read chain."""
    events = task.get(_EVENTS_KEY)
    res = _bridge.call('execution_and_rounds.activate_serial_gateway', {
        'current_policy': str(task.get('_programmaticExposurePolicy') or ''),
        'existing_state': task.get(_STATE_KEY),
        'events': events if isinstance(events, list) else [],
        'messages': messages if isinstance(messages, list) else None,
        'round_num': int(round_num),
        'chain': list(chain),
    })
    if not res.get('activated'):
        return False
    task[_STATE_KEY] = res['state']
    _set_events(task, res['events'])
    return True


def resolve_programmatic_exposure(
    task: dict[str, Any], messages: Any, *, round_num: int,
    requested_policy: str, programmatic_active: bool,
) -> tuple[str, str]:
    """Return ``(wire exposure, reason)`` and enforce reset boundaries."""
    events = task.get(_EVENTS_KEY)
    res = _bridge.call('execution_and_rounds.resolve_programmatic_exposure', {
        'existing_state': task.get(_STATE_KEY),
        'events': events if isinstance(events, list) else [],
        'messages': messages if isinstance(messages, list) else None,
        'round_num': int(round_num),
        'requested_policy': str(requested_policy or ''),
        'programmatic_active': bool(programmatic_active),
    })
    task['_programmaticExposurePolicy'] = res['normalized_policy']
    action = res.get('state_action')
    if action == 'clear':
        task.pop(_STATE_KEY, None)
    elif action == 'set':
        existing = task.get(_STATE_KEY)
        if isinstance(existing, dict):
            existing.update(res['state'])
        else:
            task[_STATE_KEY] = res['state']
    if 'events' in res:
        _set_events(task, res['events'])
    return res['exposure'], res['reason']


__all__ = [
    'PROGRAMMATIC_EXPOSURE_ADDITIVE',
    'PROGRAMMATIC_EXPOSURE_SERIAL_GATEWAY',
    'PROGRAMMATIC_WIRE_EXPOSURE_GATEWAY_ONLY',
    'activate_serial_gateway',
    'resolve_programmatic_exposure',
]
