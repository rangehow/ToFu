"""Bind inspected pending Goal actors to the existing atomic native claim port (Rust-backed)."""

from copy import deepcopy
from dataclasses import dataclass, field
import time

from lib.agent_core.execution_budget import execution_deadline_unix_ms
from lib.billing import _rust_bridge
from lib.goal_runs.contract import goal_run_id_for_task
from lib.orchestration.execution_journal import JournalRecovery, RecoveryRefused, fingerprint
from tofu_db.generated_checkpoint_control import FORMAT, GOAL_CLAIM_FORMAT, RESPONSE_HEADROOM_BYTES


def _seed_digest(seed) -> str:
    pending = seed.pending_actors
    return str(_rust_bridge.call('goal_pending_claim_seed_digest', {'value': {
        'source_run_id': seed.source_run_id, 'definition': seed.definition, 'metadata': seed.metadata,
        'records': seed.records, 'pending': vars(pending) if pending is not None else None,
    }}))


def _task_binding(task, seed, principal):
    from lib.goal_runs.recovery import _execution_limits
    owner, metadata = principal.require_owner(context='pending Goal claim'), seed.metadata
    if (task.get('_goalRecoverySeed') is not seed or seed.pending_actors is None or type(task.get('_userId')) is not int
            or task['_userId'] != owner or metadata['owner_user_id'] != owner
            or str(task.get('_tenant_id') or '') != str(principal.tenant_id or '') or metadata['tenant_id'] != str(principal.tenant_id or '')
            or not isinstance(task.get('id'), str) or not task['id'] or task.get('id') == metadata['task_id']
            or task.get('_goalRunId') != goal_run_id_for_task(task.get('id')) or task.get('convId') != metadata['conversation_id']
            or not isinstance(task.get('_attemptId'), str) or not task['_attemptId']
            or (task.get('config') or {}).get('_goalRecoverySourceRunId') != seed.source_run_id
            or (task.get('config') or {}).get('_goalObjective') != metadata['objective']
            or _execution_limits(task.get('config')) != seed.pending_actors.account_frontier['snapshot']['limits']):
        raise RecoveryRefused('Pending Goal claim has no matching accepted task binding')
    if task.get('abort_event') is not None and task['abort_event'].is_set():
        raise RecoveryRefused('Pending Goal claim preparation was cancelled')
    expiry = execution_deadline_unix_ms(task)
    if expiry is not None and expiry <= time.time_ns() // 1000000:
        raise RecoveryRefused('Pending Goal claim execution deadline expired')
    return owner, expiry


def _request(seed, fees, task):
    pending = seed.pending_actors
    return _rust_bridge.call('goal_pending_claim_build_request', {
        'source_run_id': seed.source_run_id, 'source_launch_id': seed.metadata['launch_id'],
        'tenant_id': seed.metadata['tenant_id'], 'target_attempt_id': task['_attemptId'],
        'pending_account_frontier': pending.account_frontier, 'fees_account_frontier': fees.account_frontier,
        'fees_source_run_id': fees.source_run_id, 'fees_source_launch_id': fees.source_launch_id,
        'positions': pending.positions, 'fees_actors': fees.actors, 'pending_actors': pending.actors, 'invoice': fees.invoice,
    }, strict=False)['request']


def _verify_receipt(receipt, request, seed, task):
    expected = {obs['admission']['invocation_id']: obs['frontier']['version'] for obs in seed.pending_actors.actors.values()}
    _rust_bridge.call('goal_pending_claim_verify_receipt', {
        'receipt': receipt, 'request': request, 'goal_run_id': task['_goalRunId'],
        'target_attempt_id': task['_attemptId'], 'account_version': seed.pending_actors.account_frontier['version'],
        'expected_actors': expected,
    }, strict=False)


@dataclass(frozen=True)
class ClaimedGoalActors:
    source_digest: str
    target_task_id: str
    target_attempt_id: str
    request_digest: str
    request: dict
    receipt: dict
    principal: object = field(repr=False, compare=False)

    def require_matches(self, task, seed):
        _task_binding(task, seed, self.principal)
        if task['id'] != self.target_task_id or task['_attemptId'] != self.target_attempt_id or _seed_digest(seed) != self.source_digest or fingerprint(self.request) != self.request_digest:
            raise RecoveryRefused('Claimed Goal preparation changed its original evidence')
        _verify_receipt(self.receipt, self.request, seed, task)


def claim_pending_goal_actors(task, seed, *, principal, storage, wallet_user_id, reserved_micro, header_bytes, snapshot_bytes, evidence_bytes, io_timeout_ms):
    from lib.goal_runs.execution_journal import GoalExecutionEvidence
    from lib.goal_runs.pending_fee_evidence import preflight_pending_fees
    owner, expiry = _task_binding(task, seed, principal)
    if (any(type(v) is not int or v <= 0 for v in (header_bytes, snapshot_bytes, evidence_bytes, io_timeout_ms))
            or not callable(getattr(storage, 'native_checkpoint_control', None))
            or not callable(getattr(storage, 'native_checkpoint_available', None))
            or not storage.native_checkpoint_available(user_id=owner)):
        raise RecoveryRefused('Pending Goal claim requires the selected native authority and explicit bounds')
    attempt = storage.query('turn.attempt.get', {'attempt_id': task['_attemptId'], 'user_id': owner, 'include_execution_config': True})
    accepted = attempt.get('config') if isinstance(attempt, dict) else None
    if (not isinstance(attempt, dict) or attempt.get('taskId') != task['id'] or attempt.get('turnId') != task.get('_turnId')
            or attempt.get('conversationId') != task['convId'] or attempt.get('status') != 'running'
            or not isinstance(accepted, dict) or accepted.get('_goalRecoverySourceRunId') != seed.source_run_id
            or accepted.get('_turnPrincipalTenantId', '') != str(principal.tenant_id or '')):
        raise RecoveryRefused('Pending Goal claim accepted executor changed before submission')
    pending, digest = seed.pending_actors, _seed_digest(seed)
    evidence = GoalExecutionEvidence(seed.metadata, JournalRecovery(seed.records, {k: row['admission'] for k, row in pending.actors.items()}), pending.account_frontier, pending.positions)
    fees = preflight_pending_fees(evidence, pending, storage=storage, wallet_user_id=wallet_user_id, reserved_micro=reserved_micro)
    request = _request(seed, fees, task)
    _task_binding(task, seed, principal)
    if _seed_digest(seed) != digest:
        raise RecoveryRefused('Pending Goal claim evidence changed during preparation')
    deadline = time.time_ns() // 1000000 + io_timeout_ms
    if expiry is not None:
        deadline = min(deadline, expiry)
    response = storage.native_checkpoint_control(
        'goal_claim', {'format': FORMAT, 'goal_claim': {'owner_user_id': owner, 'header_bytes': header_bytes, 'snapshot_bytes': snapshot_bytes, 'evidence_bytes': evidence_bytes, 'request': request}},
        user_id=owner, deadline_unix_ms=deadline, response_bytes=evidence_bytes + RESPONSE_HEADROOM_BYTES,
    )
    receipt = response.get('state') if isinstance(response, dict) and response.get('accepted') is True else None
    _verify_receipt(receipt, request, seed, task)
    return ClaimedGoalActors(digest, task['id'], task['_attemptId'], fingerprint(request), deepcopy(request), deepcopy(receipt), principal)
