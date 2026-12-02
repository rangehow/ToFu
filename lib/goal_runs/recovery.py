"""Rebind restart-interrupted chat Goals through ordinary conversation commands (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from copy import deepcopy
from dataclasses import dataclass
import time
from typing import TYPE_CHECKING

from lib.billing import _rust_bridge
from lib.conversation_sync.command_service import ConversationTurnCommandService
from lib.conversation_sync.repository import ConversationSyncRepository
from lib.goal_runs.contract import GOAL_RUN_CREATED_BY, goal_orchestration_id, goal_run_id_for_task
from lib.goal_runs.execution_journal import inspect_goal_execution
from lib.goal_runs.journal_codec import CHUNK_EVENT
from lib.goal_runs.repository import GoalRunRepositoryPort
from lib.orchestration.execution_journal import JOURNAL_EVENTS, RecoveryDeferred, RecoveryRefused

if TYPE_CHECKING:
    from lib.goal_runs.pending_recovery import PendingGoalActors

GOAL_RECOVERY_SOURCE_CONFIG_KEY = '_goalRecoverySourceRunId'


def _execution_limits(config):
    from lib.agent_core.execution_limits import validate_execution_limits
    if config is not None and not isinstance(config, Mapping):
        raise RecoveryRefused('Goal accepted execution config is invalid')
    limits = (config or {}).get('executionLimits')
    try:
        validate_execution_limits(limits)
    except ValueError as exc:
        raise RecoveryRefused('Goal accepted execution limits are invalid') from exc
    return deepcopy(limits) if limits is not None else {'max_tokens': None, 'max_tool_calls': None, 'deadline': None}


@dataclass(frozen=True)
class GoalRecoverySeed:
    source_run_id: str
    definition: dict
    metadata: dict
    records: dict
    account_snapshot: dict | None = None
    pending_actors: PendingGoalActors | None = None

    def require_settled(self):
        if self.pending_actors is not None:
            raise RecoveryRefused('Pending Goal actors require accepted atomic takeover before execution')

    def inspect_pending_inputs(self, *, maximum_bytes, abort_check=None, native_flow_library=None, task=None):
        from lib.orchestration.recovery_frontier import inspect_pending_inputs
        if self.pending_actors is None:
            raise RecoveryRefused('Goal input inspection requires its pending actor evidence')
        if task is not None and (task.get('_goalRecoverySeed') is not self or type(task.get('_userId')) is not int or task.get('_userId') != self.metadata['owner_user_id'] or task.get('convId') != self.metadata['conversation_id'] or str(task.get('_tenant_id') or '') != self.metadata['tenant_id']):
            raise RecoveryRefused('Goal input inspection task differs from its source binding')
        launch = self.launch()
        return inspect_pending_inputs(
            self.definition, initial_context=launch.initial_context, records=self.records,
            pending_agents={k: row['admission'] for k, row in self.pending_actors.actors.items()},
            maximum_bytes=maximum_bytes, max_iterations=launch.max_iterations,
            worker_context_policy='conversation', loop_budget_policy='checkpoint_extend',
            abort_check=abort_check, native_flow_library=native_flow_library, parent_task=task,
        )

    def launch(self):
        from lib.orchestration.chat_launch import OrchestrationChatFlowLaunchSpec
        fields = deepcopy(self.metadata['launch'])
        fields['tools'] = tuple(fields['tools'])
        return OrchestrationChatFlowLaunchSpec(**fields)


def _event_pages(runs, run_id):
    cursor = 0
    while True:
        page = runs.replay(run_id, cursor)
        if page is None or page.cursor_reset:
            raise RecoveryRefused('Goal recovery history disappeared')
        yield page
        if page.caught_up:
            return
        if page.next_cursor <= cursor:
            raise RecoveryRefused('Goal recovery history cursor did not advance')
        cursor = page.next_cursor


_RECOVERY_EVENTS = frozenset(JOURNAL_EVENTS) | {CHUNK_EVENT, 'execution_recovery_consumed'}


def _events(runs, run_id):
    for page in _event_pages(runs, run_id):
        yield from (e for e in page.events if e.get('type') in _RECOVERY_EVENTS)


def load_goal_recovery_seed(runs, run_id, *, owner_user_id, tenant_id='', pending_actor_bounds=None, storage=None):
    run = runs.get_execution_snapshot(run_id)
    _rust_bridge.call('goal_recovery_validate_source_run', {'run': run}, sanitize=True, strict=False)
    source_cursor = None
    if pending_actor_bounds is not None:
        events = []
        for page in _event_pages(runs, run_id):
            events.extend(e for e in page.events if e.get('type') in _RECOVERY_EVENTS)
            source_cursor = page.next_cursor
    else:
        events = _events(runs, run_id)
    evidence = inspect_goal_execution(events, run=run, owner_user_id=owner_user_id, tenant_id=tenant_id, storage=storage, source_cursor=source_cursor)
    if pending_actor_bounds is not None and evidence.journal.pending_agents:
        from lib.goal_runs.pending_recovery import preflight_pending_actors
        if storage is None:
            from lib.storage import get_storage_client
            storage = get_storage_client()
        pending = preflight_pending_actors(evidence, storage=storage, frontier_bounds=pending_actor_bounds)
        return GoalRecoverySeed(run_id, deepcopy(run['definition']), evidence.metadata, deepcopy(evidence.journal.records), pending_actors=pending)
    metadata, records, account = evidence.settled()
    return GoalRecoverySeed(run_id, deepcopy(run['definition']), metadata, records, account)


@dataclass(frozen=True)
class GoalRecoveryPorts:
    conversation_repository: ConversationSyncRepository
    goal_repository: GoalRunRepositoryPort
    get_attempt: Callable[..., dict]
    commands: ConversationTurnCommandService

    @classmethod
    def defaults(cls, owner_user_id, tenant_id):
        from lib.conversation_sync.repository import SidecarConversationSyncRepository
        from lib.conversation_sync.runtime import conversation_turn_commands
        from lib.goal_runs.repository import SidecarGoalRunRepository
        from lib.turn_lifecycle import get_attempt
        return cls(SidecarConversationSyncRepository(), SidecarGoalRunRepository(owner_user_id, tenant_id=tenant_id), get_attempt, conversation_turn_commands)


def _recovery_command_id(source, source_attempt, predecessor) -> str:
    return str(_rust_bridge.call('goal_recovery_command_id', {'source': str(source), 'source_attempt': str(source_attempt), 'predecessor': str(predecessor)}))


def _handoff_parent(repository, metadata, turn, owner):
    conv = metadata['conversation_id']
    input_turn = repository.turn(conv, turn.get('parentTurnId'), owner)
    if not input_turn or input_turn.get('actor') != 'virtual_user' or input_turn.get('kind') != 'continuation':
        raise RecoveryRefused('Goal handoff has no authoritative continuation input')
    parent = repository.turn(conv, input_turn.get('parentTurnId'), owner)
    if not parent or parent.get('laneId') != turn.get('laneId'):
        raise RecoveryRefused('Goal handoff predecessor disappeared')
    predecessor = str(parent.get('currentAttemptId') or parent.get('runId') or '')
    if not predecessor:
        raise RecoveryRefused('Goal handoff predecessor has no attempt')
    return parent, predecessor


def _unfinished_handoff(runs, ports, seed, tail, latest, owner):
    metadata = seed.metadata
    current, allowed_runs = tail, {seed.source_run_id}
    for depth in range(16):
        attempt_id = str(current.get('currentAttemptId') or current.get('runId') or '')
        if attempt_id == metadata['attempt_id']:
            break
        attempt = ports.get_attempt(attempt_id, user_id=owner, include_execution_config=True)
        accepted = attempt.get('config') or {}
        if (not isinstance(accepted, Mapping) or str(accepted.get('_turnPrincipalTenantId') or '') != metadata['tenant_id']
                or accepted.get(GOAL_RECOVERY_SOURCE_CONFIG_KEY) != seed.source_run_id
                or accepted.get('_goalObjective') != metadata['objective'] or accepted.get('_goalContinuationCommand') is not True):
            raise RecoveryRefused('The accepted attempt is not a server-authored Goal handoff')
        parent, predecessor = _handoff_parent(ports.conversation_repository, metadata, current, owner)
        if attempt.get('turnId') != current.get('turnId') or attempt.get('commandId') != _recovery_command_id(seed.source_run_id, metadata['attempt_id'], predecessor) or attempt.get('operation') != 'generate':
            raise RecoveryRefused('The lane is not an accepted Goal recovery command chain')
        if depth == 0 and attempt.get('status') in {'pending', 'running'}:
            task_id = str(attempt.get('taskId') or '')
            if task_id:
                return goal_run_id_for_task(task_id), ''
            raise RecoveryDeferred('Goal handoff is still being bound by its accepted executor')
        if attempt.get('status') != 'interrupted' or current.get('status') != 'interrupted' or (current.get('settlement') or {}).get('cause') != 'server_restart':
            raise RecoveryRefused('A human or terminal executor decision superseded the handoff')
        task_id = str(attempt.get('taskId') or '')
        successor_id = goal_run_id_for_task(task_id) if task_id else ''
        successor = runs.get_execution_snapshot(successor_id) if successor_id else None
        if successor is not None:
            err = successor.get('error') or {}
            if (successor.get('created_by') != GOAL_RUN_CREATED_BY or successor.get('orch_id') != goal_orchestration_id(metadata['conversation_id'])
                    or successor.get('input') != metadata['objective'] or successor.get('definition') != seed.definition
                    or successor.get('status') != 'error' or not isinstance(err, dict) or err.get('kind') != 'worker_lost' or err.get('source') != 'orchestration.startup_recovery'):
                raise RecoveryRefused('Goal handoff run binding or terminal decision changed')
            ready = False
            for event in _events(runs, successor_id):
                if event.get('type') == 'execution_effect_started':
                    raise RecoveryRefused('Goal handoff has admitted an unresolved new effect')
                ready = ready or event.get('type') == 'execution_journal_ready'
            if ready:
                child = load_goal_recovery_seed(runs, successor_id, owner_user_id=owner, tenant_id=metadata['tenant_id'])
                if child.launch() != seed.launch() or child.metadata['invocation_policy'] != metadata['invocation_policy']:
                    raise RecoveryRefused('Ready Goal handoff changed its frozen execution policy')
                from lib.orchestration.run_recovery import record_recovery_claim
                record_recovery_claim(runs, seed.source_run_id, successor_id)
                return successor_id, ''
        if successor_id:
            allowed_runs.add(successor_id)
        current = parent
    else:
        raise RecoveryRefused('Goal preparation crash chain exceeds its structural bound')
    if not latest or latest.get('runId') not in allowed_runs or latest.get('status') != 'failed' or latest.get('reason') != 'worker_lost':
        raise RecoveryRefused('A newer Goal or terminal decision superseded recovery')
    return '', str(tail.get('currentAttemptId') or tail.get('runId'))


def resume_chat_goal(runs, source_run_id, *, owner_user_id, tenant_id='', ports=None, pending_actor_bounds=None, storage=None, before_submit=None):
    started_at = time.time()
    ports = ports or GoalRecoveryPorts.defaults(owner_user_id, tenant_id)
    if pending_actor_bounds is None and storage is None:
        from lib.goal_runs.native_recovery import recovery_options
        options = recovery_options()
        pending_actor_bounds, storage = options.get('pending_actor_bounds'), options.get('storage')
    seed = load_goal_recovery_seed(runs, source_run_id, owner_user_id=owner_user_id, tenant_id=tenant_id, pending_actor_bounds=pending_actor_bounds, storage=storage)
    metadata, conversation_id = seed.metadata, seed.metadata['conversation_id']
    from lib.orchestration.run_recovery import recovery_claim_successor
    existing = recovery_claim_successor(runs, source_run_id)
    if existing:
        successor = runs.get_execution_snapshot(existing)
        if successor is None or successor.get('orch_id') != goal_orchestration_id(conversation_id) or successor.get('input') != metadata['objective']:
            raise RecoveryRefused('Claimed Goal successor is missing or changed')
        return existing
    latest = ports.goal_repository.latest_for_conversation(conversation_id)
    attempt = ports.get_attempt(metadata['attempt_id'], user_id=owner_user_id, include_execution_config=True)
    if attempt.get('turnId') == metadata['turn_id'] and attempt.get('taskId') == metadata['task_id'] and str(attempt.get('taskId') or '').startswith('conversation-attempt:') and attempt.get('status') in {'pending', 'running'}:
        raise RecoveryDeferred('Goal awaits its durable worker physical-exit receipt')
    if attempt.get('turnId') != metadata['turn_id'] or attempt.get('taskId') != metadata['task_id'] or attempt.get('status') != 'interrupted':
        raise RecoveryRefused('Goal source attempt binding changed')
    root = ports.conversation_repository.turn(conversation_id, metadata['turn_id'], owner_user_id)
    snapshot = ports.conversation_repository.snapshot(conversation_id, owner_user_id, turn_limit=1)
    if not root or root.get('currentAttemptId') != metadata['attempt_id'] or not snapshot:
        raise RecoveryRefused('Goal conversation or source attempt disappeared')
    tail = max((t for t in snapshot.get('turns', []) if t.get('laneId') == root.get('laneId')), key=lambda t: t['ordinal'], default=None)
    if not tail:
        raise RecoveryRefused('Goal conversation has no lane tail')
    predecessor = metadata['attempt_id']
    if tail.get('turnId') != metadata['turn_id'] and tail.get('runId') != metadata['attempt_id']:
        existing, predecessor = _unfinished_handoff(runs, ports, seed, tail, latest, owner_user_id)
        if existing:
            return existing
    elif (not latest or latest.get('runId') != source_run_id or latest.get('status') != 'failed' or latest.get('reason') != 'worker_lost'
          or tail.get('status') not in {'completed', 'failed', 'interrupted'}
          or (tail.get('status') == 'interrupted' and (tail.get('settlement') or {}).get('cause') != 'server_restart')):
        raise RecoveryRefused('The conversation advanced or the human stopped the Goal')
    command_id = _recovery_command_id(source_run_id, metadata['attempt_id'], predecessor)
    from lib.goal_runs.continuation import goal_continuation_config
    config = _rust_bridge.call('goal_recovery_prepare_config', {
        'config': goal_continuation_config(deepcopy(metadata['invocation_policy']['config'])),
        'limits': _execution_limits(attempt.get('config')), 'max_iterations': metadata['launch']['max_iterations'],
    }, sanitize=True, strict=False)
    from lib.identity import PrincipalContext
    if before_submit is not None:
        before_submit()
    outcome = ports.commands.create_turn(
        conversation_id, owner_user_id, {
            'commandId': command_id, 'config': config, 'inputActor': 'virtual_user', 'inputKind': 'continuation',
            'actor': 'assistant', 'kind': 'reply', 'laneId': root['laneId'], 'parentTurnId': tail['turnId'],
            'requireParentIsLaneTail': True, 'requireParentNotStopped': True,
            'inputTurn': {'role': 'user', 'content': 'Resume the interrupted Goal from committed evidence.', '_isVirtualUser': True, '_goalContinuation': True},
        },
        request_started_at=started_at,
        principal=PrincipalContext.user(subject_id=f'user:{owner_user_id}', owner_user_id=owner_user_id, tenant_id=tenant_id or None),
        trusted_goal_objective=metadata['objective'], trusted_goal_recovery_source=source_run_id,
        trusted_review_source=(metadata['turn_id'], metadata['attempt_id'], metadata['task_id']),
        trusted_goal_recovery_abort_after=float(attempt['createdAt']) / 1000.0,
    )
    value = outcome.value
    task_id = str((value.get('attempt') or {}).get('taskId') or '')
    if not task_id or value.get('queued') or value.get('aborted'):
        raise RecoveryRefused('Goal recovery command did not bind an executor')
    return goal_run_id_for_task(task_id)


def bind_goal_recovery_task(task, *, runs=None, conversation_repository=None, get_attempt=None, pending_actor_bounds=None, storage=None):
    source = (task.get('config') or {}).get(GOAL_RECOVERY_SOURCE_CONFIG_KEY)
    if not source:
        return None
    if pending_actor_bounds is None and storage is None:
        from lib.goal_runs.native_recovery import recovery_options
        options = recovery_options(task)
        pending_actor_bounds, storage = options.get('pending_actor_bounds'), options.get('storage')
    from lib.tasks_pkg.manager._registry import task_user_id
    owner, tenant = task_user_id(task), str(task.get('_tenant_id') or '')
    if runs is None:
        from lib.orchestration.run_service import OrchestrationRunService
        from lib.orchestration.sidecar_run_store import SidecarOrchestrationRunStore
        runs = OrchestrationRunService(SidecarOrchestrationRunStore(owner, tenant_id=tenant))
    seed = load_goal_recovery_seed(runs, source, owner_user_id=owner, tenant_id=tenant, pending_actor_bounds=pending_actor_bounds, storage=storage)
    metadata = seed.metadata
    if task.get('convId') != metadata['conversation_id'] or (task.get('config') or {}).get('_goalObjective') != metadata['objective']:
        raise RecoveryRefused('Goal recovery command changed conversation or objective')
    if conversation_repository is None:
        from lib.conversation_sync.repository import SidecarConversationSyncRepository
        conversation_repository = SidecarConversationSyncRepository()
    if get_attempt is None:
        from lib.turn_lifecycle import get_attempt
    attempt = get_attempt(task.get('_attemptId'), user_id=owner, include_execution_config=True)
    accepted = attempt.get('config') or {}
    if not isinstance(accepted, Mapping) or str(accepted.get('_turnPrincipalTenantId') or '') != metadata['tenant_id'] or accepted.get(GOAL_RECOVERY_SOURCE_CONFIG_KEY) != source:
        raise RecoveryRefused('Goal source pointer differs from the durable accepted attempt')
    if attempt.get('taskId') != task.get('id') or attempt.get('turnId') != task.get('_turnId') or attempt.get('status') not in {'pending', 'running'} or attempt.get('operation') != 'generate':
        raise RecoveryRefused('Goal recovery executor is not the accepted attempt')
    source_attempt = get_attempt(metadata['attempt_id'], user_id=owner, include_execution_config=True)
    if source_attempt.get('taskId') != metadata['task_id'] or source_attempt.get('turnId') != metadata['turn_id'] or _execution_limits(source_attempt.get('config')) != _execution_limits(accepted) or _execution_limits(task.get('config')) != _execution_limits(accepted):
        raise RecoveryRefused('Goal recovery execution limits differ from accepted source authority')
    turn = conversation_repository.turn(task['convId'], task['_turnId'], owner)
    if not turn or turn.get('currentAttemptId') != task['_attemptId']:
        raise RecoveryRefused('Goal recovery Turn no longer owns the executor')
    _, predecessor = _handoff_parent(conversation_repository, metadata, turn, owner)
    if attempt.get('commandId') != _recovery_command_id(source, metadata['attempt_id'], predecessor):
        raise RecoveryRefused('Goal recovery command is not the accepted handoff')
    task['messages'] = deepcopy(metadata['messages'])
    task['config'].pop('_goalWorkerState', None)
    task.update(deepcopy(metadata['worker_state']))
    task['_goalInvocationPolicy'] = deepcopy(metadata['invocation_policy'])
    task['_goalRecoverySeed'] = seed
    return seed
