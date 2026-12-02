"""Archive a chat Goal's launch and effects through the shared Flow journal (Rust-backed)."""

from __future__ import annotations

from copy import deepcopy
from dataclasses import asdict, dataclass
import uuid

from lib.billing import _rust_bridge
from lib.goal_runs.contract import GOAL_ACCOUNT_FRONTIER_FORMAT, GOAL_EXECUTION_LAUNCH_FORMAT
from lib.goal_runs.objective import objective_from_task
from lib.goal_runs.service import GoalRunLifecycleError
from lib.goal_runs.worker_context import GoalWorkerContext
from lib.orchestration.execution_journal import ExecutionJournal, JOURNAL_EVENTS, JournalRecovery, RecoveryRefused, inspect_journal
from lib.tasks_pkg.persistence_wait import wait_for_persistence


def _runs_for_task(task):
    from lib.orchestration.run_service import OrchestrationRunService
    from lib.orchestration.sidecar_run_store import SidecarOrchestrationRunStore
    from lib.tasks_pkg.manager._registry import task_user_id
    return OrchestrationRunService(SidecarOrchestrationRunStore(task_user_id(task), tenant_id=task.get('_tenant_id')))


def _validate(metadata):
    try:
        _rust_bridge.call('goal_validate_launch_metadata', {'metadata': metadata})
    except GoalRunLifecycleError:
        raise
    except Exception as exc:
        raise GoalRunLifecycleError('Goal execution launch is invalid') from exc


def create_goal_execution_journal(task, definition, launch, *, runs=None, native_claim=None, account_handoff_factory=None):
    from lib.goal_runs.fee_account import from_task as fee_account_from_task
    from lib.orchestration.recovery_account import prepare_recovery_account
    from lib.tasks_pkg.child_invocation import snapshot_conversation_child_policy
    from lib.tasks_pkg.manager._registry import task_user_id
    run_id, owner, seed = str(task.get('_goalRunId') or ''), task_user_id(task), task.get('_goalRecoverySeed')
    pending = seed is not None and seed.pending_actors is not None
    if pending:
        from lib.goal_runs.pending_claim import ClaimedGoalActors
        if not isinstance(native_claim, ClaimedGoalActors) or not callable(account_handoff_factory):
            seed.require_settled()
        native_claim.require_matches(task, seed)
    elif native_claim is not None or account_handoff_factory is not None:
        raise GoalRunLifecycleError('Native Goal claim requires a pending recovery seed')
    elif seed is not None:
        seed.require_settled()
    if seed is not None and (seed.definition != definition or seed.launch() != launch):
        raise GoalRunLifecycleError('Goal recovery launch changed its archived definition or policy')
    if pending:
        from lib.agent_core.execution_budget import _ensure_execution_budget
        budget = _ensure_execution_budget(task)

        def restore_account():
            native_claim.require_matches(task, seed)
            budget.restore_pending_frontier(task, seed.pending_actors.account_frontier, owner=owner)
    else:
        restore_account = prepare_recovery_account(task, seed.records, snapshot=seed.account_snapshot) if seed is not None else None
    metadata = {
        'format': GOAL_EXECUTION_LAUNCH_FORMAT, 'account_frontier_format': GOAL_ACCOUNT_FRONTIER_FORMAT,
        'fee_account': fee_account_from_task(task), 'launch_id': uuid.uuid4().hex, 'run_id': run_id,
        'task_id': str(task.get('id') or ''), 'conversation_id': str(task.get('convId') or ''),
        'owner_user_id': owner, 'tenant_id': str(task.get('_tenant_id') or ''),
        'turn_id': str(task.get('_turnId') or ''), 'attempt_id': str(task.get('_attemptId') or ''),
        'objective': objective_from_task(task), 'launch': asdict(launch), 'messages': deepcopy(task.get('messages') or []),
        'worker_state': GoalWorkerContext.initial_state(task),
        'invocation_policy': deepcopy(seed.metadata['invocation_policy']) if seed is not None else snapshot_conversation_child_policy(
            task, model=launch.model, tools=list(launch.tools), project_path=launch.project_path, thinking_enabled=launch.thinking_enabled,
        ),
    }
    metadata['launch']['tools'] = list(metadata['launch']['tools'])
    if pending:
        metadata['account_seed'] = deepcopy(seed.pending_actors.account_frontier['snapshot'])
    elif seed is not None and seed.account_snapshot is not None:
        metadata['account_seed'] = deepcopy(seed.account_snapshot)
    elif seed is None:
        from lib.agent_core.execution_budget import _ensure_execution_budget
        metadata['account_seed'] = _ensure_execution_budget(task).capture_replay_snapshot(task, owner=owner)
    _validate(metadata)
    runs = runs if runs is not None else _runs_for_task(task)
    _rust_bridge.call('goal_validate_run_binding', {'mode': 'create', 'run_id': run_id, 'metadata': metadata, 'run': runs.get_execution_snapshot(run_id), 'definition': definition}, sanitize=True, strict=False)
    cursor = 0
    while True:
        page = runs.replay(run_id, cursor)
        if page is None or page.cursor_reset:
            raise GoalRunLifecycleError('Goal execution history is unavailable')
        if any(e.get('type') in JOURNAL_EVENTS for e in page.events):
            raise GoalRunLifecycleError('Goal execution already has a journal; replay was refused')
        if page.caught_up:
            cursor = page.next_cursor
            break
        if page.next_cursor <= cursor:
            raise GoalRunLifecycleError('Goal execution history cursor did not advance')
        cursor = page.next_cursor
    from lib.goal_runs.account_journal import install_account_journal
    from lib.goal_runs.journal_publication import GoalJournalPublisher
    publish = GoalJournalPublisher(task, runs, metadata, cursor=cursor)
    journal = ExecutionJournal(publish, records=seed.records if seed is not None else None, worker_context_policy='conversation', account_handoff_commit=publish.commit_account_handoff)
    journal.begin(definition, launch.initial_context, launch_metadata=metadata, parent_run_id=seed.source_run_id if seed is not None else '')
    if seed is not None and not pending:
        from lib.orchestration.run_recovery import record_recovery_claim
        wait_for_persistence(task, lambda: record_recovery_claim(runs, seed.source_run_id, run_id), label=f'Goal recovery acknowledgement {seed.source_run_id}')
    if seed is not None:
        restore_account()
    try:
        handoff = account_handoff_factory(journal) if pending else None
        if pending:
            from lib.tasks_pkg.native_goal_handoff import NativeGoalHandoff
            if not isinstance(handoff, NativeGoalHandoff):
                raise GoalRunLifecycleError('Pending Goal preparation requires its native whole-actor sink')
            handoff.bind_recovery_claim(native_claim, seed)
        install_account_journal(task, journal, metadata, native_handoff=handoff)
    except BaseException:
        journal.revoke()
        raise
    task['_goalInvocationPolicy'] = deepcopy(metadata['invocation_policy'])
    return journal


@dataclass(frozen=True)
class GoalExecutionEvidence:
    metadata: dict
    journal: JournalRecovery
    account_frontier: dict | None
    positions: dict | None = None
    consumed_actors: dict | None = None

    def settled(self):
        from lib.goal_runs.account_journal import settled_account_snapshot
        records, parent = self.journal.settled()
        if parent:
            raise RecoveryRefused('Goal execution requires its archived parent')
        return deepcopy(self.metadata), records, settled_account_snapshot(self.account_frontier, self.metadata)


def inspect_goal_execution(events, *, run, owner_user_id, tenant_id='', storage=None, source_cursor=None):
    from lib.goal_runs.account_journal import read_account_frontier
    from lib.goal_runs.journal_codec import decode_events
    from lib.goal_runs.prepared_recovery import join_consumed_preparations
    from lib.orchestration.invocation_recovery import completion_resolver
    positioned = list(decode_events(events, include_positions=True)) if source_cursor is not None else None
    events = [e for _, e in positioned] if positioned is not None else list(decode_events(events))
    headers = [e for e in events if e.get('type') == 'execution_journal_start']
    if len(headers) != 1:
        raise RecoveryRefused('Goal execution has no unambiguous launch')
    metadata = headers[0].get('launch_metadata')
    try:
        _validate(metadata)
    except GoalRunLifecycleError as exc:
        raise RecoveryRefused('Goal execution launch is invalid') from exc
    _rust_bridge.call('goal_validate_run_binding', {'mode': 'inspect', 'metadata': metadata, 'run': run, 'owner_user_id': owner_user_id, 'tenant_id': str(tenant_id or '')}, sanitize=True, strict=False)
    journal = inspect_journal(events, definition=run['definition'], initial_context=metadata['launch']['initial_context'], reconcile_agent=completion_resolver(owner_user_id, conversation_id=metadata['conversation_id'], parent_task_id=metadata['task_id'], allow_missing=True, storage=storage))
    if journal.parent_run_id:
        raise RecoveryRefused('Goal execution requires its archived parent')
    journal, consumed = join_consumed_preparations(events, journal)
    if any(r['kind'] == 'agent' and 'worker_context' not in r['result'] for r in journal.records.values()):
        raise RecoveryRefused('Goal execution receipt has no worker context')
    frontier = read_account_frontier(events, metadata)
    positions = None
    if positioned is not None and journal.pending_agents:
        from lib.goal_runs.pending_recovery import journal_positions
        positions = journal_positions(positioned, journal=journal, source_cursor=source_cursor)
    return GoalExecutionEvidence(deepcopy(metadata), journal, frontier, positions, consumed)


def read_goal_execution(events, *, run, owner_user_id, tenant_id='', include_account=False):
    metadata, records, account = inspect_goal_execution(events, run=run, owner_user_id=owner_user_id, tenant_id=tenant_id).settled()
    return (metadata, records, account) if include_account else (metadata, records)
