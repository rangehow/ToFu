"""Bind a claimed conversation job to the existing invocation and Turn owners."""
from lib.durable_worker import WorkerExecutionContext
from lib.identity import PrincipalContext
from lib.tasks_pkg import _core_rust_bridge as _bridge


def _raise_check(res: dict) -> None:
    if not res['ok']:
        err_cls = PermissionError if res.get('error_type') == 'PermissionError' else ValueError
        raise err_cls(res['message'])


def worker_task_identity(context, *, conversation_id, attempt_id, turn_id, principal,
                         allow_cancelled=False):
    if not isinstance(context, WorkerExecutionContext):
        raise TypeError('conversation worker requires WorkerExecutionContext')
    claim = context.claim
    _raise_check(_bridge.call('lifecycle_and_delivery.worker_validate_identity', {
        'task_kind': claim.task_kind,
        'task_id': claim.task_id,
        'claim_payload': claim.payload,
        'conversation_id': conversation_id,
        'attempt_id': attempt_id,
        'turn_id': turn_id,
        'principals_equal': isinstance(principal, PrincipalContext) and principal == claim.principal,
        'principal_payload': principal.to_payload() if isinstance(principal, PrincipalContext) else None,
    }, sanitize=True))
    context.checkpoint(allow_cancelled=allow_cancelled)
    return claim.task_id


def bind_conversation_worker(task, context):
    """Install one inherited control source without replacing another owner."""
    principal = PrincipalContext.from_payload(task['_principalContext'])
    if task.get('_userId') != principal.require_owner(context='conversation worker'):
        raise PermissionError('conversation worker task owner differs from principal')
    identity = worker_task_identity(context, conversation_id=task.get('convId'),
        attempt_id=task.get('_attemptId'), turn_id=task.get('_turnId'), principal=principal)
    if task.get('id') != identity:
        raise ValueError('conversation worker task identity differs from claim')
    if any(key in task for key in (
            '_conversationWorkerContext', '_invocationAbortCheck',
            '_executionModelDispatchAuthority', '_executionBudget')):
        raise ValueError('conversation worker cannot replace existing invocation control')
    from lib.tasks_pkg.invocation_cancellation import ChildCancellationScope

    def aborted():
        context.checkpoint(allow_cancelled=True)
        if not context.cancellation_requested:
            return False
        from lib.conversation_sync.worker_control import decode_cancellation
        from lib.tasks_pkg.manager.runtime import chat_task_runtime
        reason, detail = decode_cancellation(context.cancellation_reason)
        chat_task_runtime.abort_owned(identity, user_id=task['_userId'], expected_task=task,
            source='durable_conversation_cancel', reason=reason or None, reason_detail=detail or None)
        return True

    task['_conversationWorkerContext'] = context
    task['_exitReceiptPending'] = True
    task['_invocationAbortCheck'] = ChildCancellationScope(aborted)
    task['_executionModelDispatchAuthority'] = lambda actor: admit_model_dispatch(actor, context)


def record_worker_entry(task, started):
    """Hand the claim's committed ``turn.attempt.start`` receipt to the physical worker."""
    context = task.get('_conversationWorkerContext')
    if not isinstance(context, WorkerExecutionContext):
        raise ValueError('conversation worker entry differs from its claimed task')
    _raise_check(_bridge.call('lifecycle_and_delivery.worker_validate_entry_and_lineage', {
        'mode': 'record_entry',
        'task_id': task.get('id'),
        'claim_task_id': context.claim.task_id,
        'attempt_id': task.get('_attemptId'),
        'started': started if isinstance(started, dict) else None,
    }, sanitize=True))
    task['_conversationWorkerEntry'] = dict(started)


def recorded_worker_entry(task):
    """The durable entry this carrier's claim already committed, or ``None``."""
    return task.get('_conversationWorkerEntry')


def admit_model_dispatch(task, context):
    """Revalidate the committed root entry at the final shared model boundary."""
    from lib.durable_worker import WorkerCancellationRequested, WorkerLeaseLost
    from lib.llm.llm_errors import AbortedError, ModelAdmissionRefused
    from lib.storage.errors import StorageError
    from lib.tasks_pkg.persistence_wait import wait_for_persistence
    from lib.turn_lifecycle import mark_task_started
    if (task.get('_conversationWorkerContext') is not context
            or task.get('_userId') != context.principal.require_owner(context='model execution authority')
            or task.get('convId') != context.claim.payload['conversationId']):
        raise ModelAdmissionRefused('Model execution authority differs from its invocation')
    try:
        context.checkpoint()
        def admit():
            return mark_task_started(context.claim.payload['attemptId'], context.claim.task_id,
                user_id=task['_userId'], worker_claim=context.publication_claim())
        try:
            result = wait_for_persistence(task, admit, label='worker model admission', effect_free=True)
        except StorageError as error:
            if error.code == 'database_conflict':
                _observe_current_claim(task, context)
            raise
        if result is None and task.get('id') != context.claim.task_id:
            _observe_current_claim(task, context)
            return
        if (not isinstance(result, dict) or result.get('status') != 'running'
                or result.get('taskId') != context.claim.task_id
                or result.get('attemptId') != context.claim.payload['attemptId']):
            raise ModelAdmissionRefused('Model execution entry was not acknowledged')
        context.checkpoint()
    except WorkerCancellationRequested as error:
        raise AbortedError(str(error)) from error
    except (WorkerLeaseLost, StorageError) as error:
        raise ModelAdmissionRefused('Model execution authority ended') from error


def _observe_current_claim(task, context):
    from lib.durable_worker import StorageWorkerJobStore
    from lib.tasks_pkg.persistence_wait import wait_for_persistence
    import time
    store = StorageWorkerJobStore()
    state = wait_for_persistence(task,
        lambda: store.claim_state(context.claim, now_ms=time.time_ns() // 1_000_000),
        label='worker claim proof', effect_free=True)
    context.observe_claim_state(state)
    context.checkpoint()


def share_conversation_worker(parent, carrier):
    """Lend the parent's root claim to a parent-shaped carrier of the same task."""
    context = parent.get('_conversationWorkerContext')
    if context is None:
        return
    if not isinstance(context, WorkerExecutionContext):
        raise TypeError('invalid conversation worker context')
    _raise_check(_bridge.call('lifecycle_and_delivery.worker_validate_entry_and_lineage', {
        'mode': 'share',
        'carrier_id': carrier.get('id'), 'parent_id': parent.get('id'),
        'carrier_conv_id': carrier.get('convId'), 'parent_conv_id': parent.get('convId'),
        'carrier_user_id': carrier.get('_userId'), 'parent_user_id': parent.get('_userId'),
    }, sanitize=True))
    carrier['_conversationWorkerContext'] = context


def inherit_conversation_worker(parent, child):
    """Share the trusted root claim; the existing child scope owns cancellation."""
    context = parent.get('_conversationWorkerContext')
    if context is None:
        return
    if not isinstance(context, WorkerExecutionContext):
        raise TypeError('invalid conversation worker context')
    principal = PrincipalContext.from_payload(parent['_principalContext'])
    child_principal = PrincipalContext.from_payload(child['_principalContext'])
    principal_matches = (
        principal == context.principal and child_principal == principal
        and child.get('_userId') == principal.require_owner(context='worker child')
    )
    _raise_check(_bridge.call('lifecycle_and_delivery.worker_validate_entry_and_lineage', {
        'mode': 'inherit',
        'principal_matches': principal_matches,
        'child_parent_task_id': child.get('_parentTaskId'),
        'parent_id': parent.get('id'),
        'child_id': child.get('id'),
        'child_conv_id': child.get('convId'),
        'parent_conv_id': parent.get('convId'),
        'claim_conv_id': context.claim.payload.get('conversationId'),
        'child_has_context': '_conversationWorkerContext' in child,
    }, sanitize=True))
    context.checkpoint()
    child['_conversationWorkerContext'] = context


def publication_arguments(task, *, terminal=False):
    context = task.get('_conversationWorkerContext')
    if context is None:
        return {}
    if not isinstance(context, WorkerExecutionContext):
        raise TypeError('invalid conversation worker context')
    return {'worker_claim': context.publication_claim(terminal=terminal, draining=True)}


def replay_publication_arguments(task, *, terminal=False):
    proof = publication_arguments(task, terminal=terminal)
    if not proof:
        return {}
    return {**proof, 'user_id': task['_conversationWorkerContext'].principal.require_owner(
        context='conversation replay publication')}
