"""Scheduler authority: row scopes, role actors and project-row grants.

Pure row/grant/scope/control/attribution logic executes exclusively in Rust
(`tofu-scheduler-cli`). Live task, repository and actor lookups stay here.
"""
from __future__ import annotations

from dataclasses import dataclass
import json
import math
from typing import Any

from lib.conversation_sync.execution_identity import ManualDetectAdmission
from lib.identity import PrincipalContext, require_user_id
from lib.log import get_logger
from lib.scheduler.tool_defs import (
    CREATOR_GRANT_KEY, OWNER_PAUSE_KEY, PROJECT_WAKE_TYPE, ROLE_CREATE_TASK_TYPES,
    SCHEDULABLE_TASK_TYPES,
)

from ._rust_bridge import call as _rust_call

logger = get_logger(__name__)

BUILTIN_TASK_TYPES = frozenset({
    'optimizer', 'storage_backup', 'provider_probe_daily', 'model_intelligence_daily',
    'daily_report_backfill', 'reserve_reclaim', 'proactive_digest', 'proactive_quiet_release',
})
SERVICE_TASK_TYPES = frozenset({'router_watchdog_review', 'coordinator_commitment_due'})
ROLES = ('owner', 'worker', 'coordinator', 'router')
_GRANT_VERSION = 1
_CREATOR_ROLES = frozenset({'worker', 'coordinator', 'router'})


class SchedulerRefused(PermissionError):
    """A scheduler tool call the caller's grant does not cover; nothing changed."""

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


@dataclass(frozen=True)
class SchedulerActor:
    """Who calls a scheduler tool, with the grant facts a project row records."""

    role: str
    owner: int
    tenant: str | None
    conversation_id: str
    task_id: str
    turn_id: str | None = None
    attempt_id: str | None = None
    project_path: str | None = None
    coordinator_id: str | None = None
    binding_revision: int | None = None
    assignment_id: str | None = None
    scope: dict | None = None
    code_execution: bool = False
    request_attempt_id: str | None = None
    invocation_principal: PrincipalContext | None = None
    manual_detect_admission: ManualDetectAdmission | None = None

    def project_row_creation_principal(self) -> PrincipalContext:
        """Narrow a validated project scheduling grant for the row-creation port."""
        return PrincipalContext.user(
            subject_id=f'scheduler-{self.role}:{self.conversation_id or self.owner}',
            owner_user_id=self.owner, tenant_id=self.tenant, scopes={'agents:scheduler'})


def _sanitize_row(row: Any) -> dict[str, Any]:
    """Normalize only the fields authority inspects before crossing the JSON boundary."""
    if not hasattr(row, 'get'):
        raise AttributeError(f'{type(row).__name__!r} object has no attribute \'get\'')
    out: dict[str, Any] = {}
    for key in ('id', 'task_type', 'command', 'tools_config'):
        val = row.get(key)
        if key == 'command' and isinstance(val, (bytes, bytearray)):
            try:
                val = val.decode('utf-8')
            except UnicodeDecodeError:
                val = None
        elif key == 'tools_config' and isinstance(val, str):
            out[key] = val
            continue
        if val is not None:
            # Guard against non-JSON-serializable values in arbitrary row fields
            try:
                json.dumps(val, allow_nan=False)
                out[key] = val
            except (TypeError, ValueError):
                out[key] = None
    return out


def _float_literal(value: float) -> str:
    if math.isnan(value):
        return 'NaN'
    if math.isinf(value):
        return 'Infinity' if value > 0 else '-Infinity'
    return repr(value)


def _json_key(key: Any) -> str:
    if isinstance(key, str):
        return key
    if isinstance(key, bool):
        return 'true' if key else 'false'
    if isinstance(key, int):
        return str(key)
    if isinstance(key, float):
        return _float_literal(key)
    if key is None:
        return 'null'
    raise TypeError(f'keys must be str, int, float, bool or None, not {type(key).__name__}')


def _to_tagged_node(value: Any) -> dict[str, Any]:
    if value is None:
        return {'t': 'null'}
    if isinstance(value, bool):
        return {'t': 'bool', 'v': value}
    if isinstance(value, str):
        return {'t': 'str', 'v': value}
    if isinstance(value, int):
        return {'t': 'num', 'v': str(value)}
    if isinstance(value, float):
        return {'t': 'num', 'v': _float_literal(value)}
    if isinstance(value, (list, tuple)):
        return {'t': 'arr', 'v': [_to_tagged_node(item) for item in value]}
    if isinstance(value, dict):
        ordered = sorted(value.items(), key=lambda pair: pair[0])
        return {'t': 'obj', 'v': [[_json_key(k), _to_tagged_node(v)] for k, v in ordered]}
    raise TypeError(f'Object of type {type(value).__name__} is not JSON serializable')


def row_scope(row: dict) -> str:
    """``system``, ``service``, ``owner`` or ``project``; an unknown type is ``system``."""
    return str(_rust_call('authority.row_scope', {
        'row': _sanitize_row(row),
        'project_wake_type': PROJECT_WAKE_TYPE,
        'service_task_types': list(SERVICE_TASK_TYPES),
        'schedulable_task_types': list(SCHEDULABLE_TASK_TYPES),
        'role_create_task_types': list(ROLE_CREATE_TASK_TYPES),
        'creator_grant_key': CREATOR_GRANT_KEY,
        'grant_version': _GRANT_VERSION,
        'creator_roles': list(_CREATOR_ROLES),
    }))


def resolve_actor(task: dict) -> SchedulerActor:
    """The scheduler actor of a live task. Lookup failures propagate (fail closed)."""
    from lib.tasks_pkg.manager import task_user_id
    payload = task.get('_principalContext')
    owner = require_user_id(task_user_id(task), context='scheduler tool')
    principal = PrincipalContext.from_payload(payload) if payload is not None else None
    base = dict(owner=owner, tenant=principal.tenant_id if principal else None,
                invocation_principal=principal, conversation_id=str(task.get('convId') or ''),
                task_id=str(task.get('id') or ''), turn_id=task.get('_turnId'),
                attempt_id=task.get('_attemptId'))
    from lib.project_dispatch.admission import is_dispatch_task, profile_for, validated_dispatch
    if is_dispatch_task(task):
        validated = validated_dispatch(task)
        if validated is None:
            raise SchedulerRefused('scheduler_grant_unavailable',
                                   'This task has no project dispatch grant to schedule under. Ask your '
                                   'Coordinator to schedule it.')
        binding, assignment = validated
        profile = profile_for(assignment)
        mode = profile['mode']
        if mode == 'project':
            from lib.project_dispatch.scope import granted_tools
            request = assignment['request']
            return SchedulerActor(role='worker', project_path=request['projectPath'],
                                  coordinator_id=request['coordinatorId'],
                                  binding_revision=assignment['grant'].get('bindingRevision'),
                                  assignment_id=binding['assignmentId'],
                                  code_execution='run_command' in granted_tools(profile),
                                  request_attempt_id=(request.get('delegation') or {}).get('attemptId'),
                                  **base)
        if mode != 'coordinator':
            raise SchedulerRefused('scheduler_role_unsupported',
                                   f'A {mode} assignment cannot use the scheduler. Ask your Coordinator to '
                                   'schedule it.')
    from lib.tasks_pkg.coordinator_policy import coordinator_scope
    scope = coordinator_scope(task)
    if not scope:
        admission = task.get('_manualDetectAdmission')
        if (not isinstance(admission, ManualDetectAdmission)
                or admission.task_id != base['task_id']
                or admission.conversation_id != base['conversation_id']
                or admission.turn_id != base['turn_id']
                or admission.attempt_id != base['attempt_id']
                or admission.principal != principal or task.get('_attended') is not True
                or task.get('aborted')
                or (task.get('abort_event') is not None and task['abort_event'].is_set())):
            admission = None
        return SchedulerActor(role='owner', manual_detect_admission=admission, **base)
    from lib.router.watchdog.binding import is_watchdog_scope
    if is_watchdog_scope(scope):
        raise SchedulerRefused('scheduler_role_unsupported',
                               'The Watchdog arms its re-checks with watchdog_schedule_recheck.')
    from lib.router.policy import is_router_scope
    from lib.tasks_pkg.coordinator_policy import coordinator_tool_ceiling
    base['conversation_id'] = scope['conversation_id']
    return SchedulerActor(role='router' if is_router_scope(scope) else 'coordinator',
                          project_path=scope['project_path'], coordinator_id=scope['conversation_id'],
                          binding_revision=scope['binding_revision'], scope=dict(scope),
                          code_execution='run_command' in coordinator_tool_ceiling(scope, task),
                          **base)


def project_grant(actor: SchedulerActor, reason: str, *, workspace: str | None = None) -> dict:
    """The grant a project row records: who created it, for which Coordinator and why."""
    return _rust_call('authority.project_grant', {
        'actor': {
            'role': actor.role,
            'conversation_id': actor.conversation_id,
            'task_id': actor.task_id,
            'turn_id': actor.turn_id,
            'attempt_id': actor.attempt_id,
            'project_path': actor.project_path,
            'coordinator_id': actor.coordinator_id,
            'binding_revision': actor.binding_revision,
            'assignment_id': actor.assignment_id,
            'request_attempt_id': actor.request_attempt_id,
        },
        'reason': reason,
        'workspace': workspace,
    })


def encode_grant(grant: Any) -> str:
    """Canonical grant JSON: sorted keys, compact separators, raw Unicode."""
    return str(_rust_call('authority.encode_grant', {'node': _to_tagged_node(grant)}))


def read_grant(row: dict) -> dict | None:
    """A project row's grant, or None when the row is not a well-formed project row."""
    sanitized = _sanitize_row(row)
    result = _rust_call('authority.read_grant', {
        'row': sanitized,
        'project_wake_type': PROJECT_WAKE_TYPE,
        'role_create_task_types': list(ROLE_CREATE_TASK_TYPES),
        'creator_grant_key': CREATOR_GRANT_KEY,
        'grant_version': _GRANT_VERSION,
        'creator_roles': list(_CREATOR_ROLES),
    })
    if result is not None and isinstance(row.get('tools_config'), dict):
        embedded = row['tools_config'].get(CREATOR_GRANT_KEY)
        if embedded == result:
            return embedded
    return result


def project_wake_task_id(owner: int, creator_conversation_id: str, idempotency_key: str) -> str:
    """One wake per owner, creating conversation and idempotency key."""
    return str(_rust_call('authority.project_wake_task_id', {
        'owner': int(owner),
        'creator_conversation_id': creator_conversation_id,
        'idempotency_key': idempotency_key,
    }))


def agent_task_id(owner: int, creator_conversation_id: str, idempotency_key: str) -> str:
    """One prompt or code task per owner, creating conversation and idempotency key."""
    return str(_rust_call('authority.agent_task_id', {
        'owner': int(owner),
        'creator_conversation_id': creator_conversation_id,
        'idempotency_key': idempotency_key,
    }))


def _same_project(left: str | None, right: str | None) -> bool:
    from lib.conversations.project_identity import normalize_project_path
    return bool(left) and normalize_project_path(left) == normalize_project_path(right or '')


def controls(actor: SchedulerActor, row: dict) -> bool:
    """Whether ``actor`` may pause, resume, cancel, run or update ``row`` with its own grant."""
    try:
        require_control(actor, row)
    except SchedulerRefused:
        return False
    return True


def require_control(actor: SchedulerActor, row: dict) -> dict:
    """Return the project grant ``actor`` controls ``row`` under, else raise SchedulerRefused."""
    same_project: bool | None = None
    if actor.role != 'router':
        grant = read_grant(row)
        if grant is not None:
            same_project = _same_project(grant.get('projectPath'), actor.project_path)
    return _rust_call('authority.require_control', {
        'actor_role': actor.role,
        'actor_project_path': actor.project_path,
        'actor_assignment_id': actor.assignment_id,
        'row': _sanitize_row(row),
        'same_project': same_project,
    })


def owner_paused(row: dict) -> bool:
    """Whether the owner paused this agent-created task; then only the owner resumes it."""
    return bool(_rust_call('authority.owner_paused', {
        'row': _sanitize_row(row),
        'owner_pause_key': OWNER_PAUSE_KEY,
    }))


def attribution(row: dict | None) -> dict | None:
    """Who created an agent-created row and why, for the owner's views; None otherwise."""
    if row is None:
        return None
    return _rust_call('authority.attribution', {'row': _sanitize_row(row)})


def creator_fields(row: dict | None) -> dict:
    """The audit fields naming an agent-created row's creator and purpose."""
    if row is None:
        return {}
    return _rust_call('authority.creator_fields', {'row': _sanitize_row(row)})


def creator_state(owner: int, row: dict) -> dict:
    """Whether an agent-created row's creator is still active, from its live records."""
    grant = read_grant(row)
    if grant is None:
        return {'state': 'unknown', 'reason': 'no_grant'}
    creator = grant['creator']
    try:
        if creator['role'] == 'worker':
            from lib.project_dispatch.repository import ProjectDispatchRepository
            record = ProjectDispatchRepository(owner, grant['projectPath']).read(creator['assignmentId'])
        else:
            from lib.conversations.project_coordination import ProjectCoordinationRepository
            record = ProjectCoordinationRepository(owner).read(grant['projectPath'])
        return _rust_call('authority.evaluate_creator_state', {
            'role': creator['role'],
            'record': record,
            'creator_conversation_id': creator.get('conversationId'),
        })
    except Exception as error:
        logger.debug('creator state lookup failed for scheduler row %s', row.get('id'), exc_info=True)
        return {'state': 'unknown', 'reason': type(error).__name__}


__all__ = [
    'BUILTIN_TASK_TYPES', 'PROJECT_WAKE_TYPE', 'ROLES', 'SERVICE_TASK_TYPES', 'SchedulerActor',
    'SchedulerRefused', 'agent_task_id', 'attribution', 'controls', 'creator_fields', 'creator_state',
    'encode_grant', 'owner_paused', 'project_grant', 'project_wake_task_id', 'read_grant',
    'require_control', 'resolve_actor', 'row_scope',
]
