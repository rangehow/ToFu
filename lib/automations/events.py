"""Task-start evidence and indexed subscription probes, without a resident loop (Rust-backed)."""

from lib.billing import _rust_bridge
from lib.identity import PrincipalContext
from lib.turn_initiation import INITIATOR_HUMAN, INITIATOR_UNKNOWN, resolve_initiator
from .contract import task_started_context_is_valid
from .errors import AutomationError


def validate_start_context(value: dict) -> None:
    if not task_started_context_is_valid(value):
        raise AutomationError('invalid_task_start_context', 'Invalid task-start automation context')


def task_start_context(principal: PrincipalContext, message: dict, *, automation_chain=(), project_id: str | None = None) -> dict | None:
    principal.require_owner(context='automation task-start producer')
    initiator = resolve_initiator(message)
    if initiator == INITIATOR_UNKNOWN:
        return None
    if not isinstance(automation_chain, (tuple, list)):
        raise AutomationError('invalid_task_start_context', 'Automation lineage must be an explicit sequence')
    value = {'tenantId': principal.tenant_id or '', 'origin': 'human' if initiator == INITIATOR_HUMAN else 'automation', 'automationChain': list(automation_chain)}
    if project_id is not None:
        value['projectId'] = project_id
    validate_start_context(value)
    return value


def subscription_prefixes(owner: int, context: dict) -> tuple[str, ...]:
    validate_start_context(context)
    return tuple(_rust_bridge.call('auto_subscription_prefixes', {'owner': owner, 'context': context}, strict=True))


def task_started_job(owner: int, context: dict, *, attempt_id: str, task_id: str, conversation_id: str, turn_id: str, started_at_ms: int) -> tuple[str, dict]:
    validate_start_context(context)
    if type(started_at_ms) is not int:
        raise AutomationError('invalid_task_start_evidence', 'Invalid actual task-start timestamp')
    try:
        res = _rust_bridge.call('auto_task_started_job', {'owner': owner, 'context': context, 'attempt_id': attempt_id, 'task_id': task_id, 'conversation_id': conversation_id, 'turn_id': turn_id, 'started_at_ms': started_at_ms}, strict=True)
    except AutomationError:
        raise
    except (TypeError, ValueError) as exc:
        raise AutomationError('invalid_task_start_evidence', 'Invalid task-start event evidence') from exc
    return res['job_id'], res['document']


def initial_delivery_cursor() -> dict:
    return {'index': 0, 'afterKey': '', 'processed': 0}


def validate_event_job(owner: int, tenant: str, job_id: str, payload: dict) -> tuple[str, ...]:
    try:
        return tuple(_rust_bridge.call('auto_validate_event_job', {'owner': owner, 'tenant': tenant, 'job_id': job_id, 'payload': payload}, strict=True))
    except AutomationError:
        raise
    except (TypeError, ValueError) as exc:
        raise AutomationError('invalid_event_job', 'Invalid event-delivery payload') from exc


def validate_delivery_advance(prefixes: tuple[str, ...], current: dict, next_cursor: dict) -> None:
    try:
        _rust_bridge.call('auto_validate_delivery_advance', {'prefixes': list(prefixes), 'current': current, 'next_cursor': next_cursor}, strict=True)
    except AutomationError:
        raise
    except (TypeError, ValueError) as exc:
        raise AutomationError('invalid_event_cursor', 'Invalid event cursor') from exc
