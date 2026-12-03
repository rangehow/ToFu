"""Reconstruct claimed conversation work through the ordinary task executor."""

from collections.abc import Mapping
from functools import partial
import threading

from lib.conversation_sync import _rust_bridge as _rb
from lib.conversation_sync.worker_recovery import _worker_carrier, _wr_or
from lib.durable_worker import (
    WorkerDomainSettlementUnknown, WorkerExecutionContext, WorkerJobOutcome, WorkerProtocolError,
)
from lib.log import get_logger

logger = get_logger(__name__)
_wr, _enc = _rb.op("worker_recovery"), _rb.encode_for_validation


def _accepted(context, payload):
    from lib.turn_lifecycle import get_attempt, get_turn
    if not isinstance(context, WorkerExecutionContext):
        raise TypeError("conversation execution requires WorkerExecutionContext")
    if not isinstance(payload, Mapping) or dict(payload) != dict(context.claim.payload):
        raise WorkerProtocolError("conversation payload differs from the owned claim")
    if context.claim.task_kind != "conversation-attempt" or payload.get("contract") != "tofu.conversation-attempt-job/v1":
        raise WorkerProtocolError("unsupported conversation worker contract")
    owner = context.principal.require_owner(context="conversation worker execution")
    attempt = get_attempt(payload.get("attemptId"), user_id=owner, include_execution_config=True)
    _wr_or(WorkerProtocolError, "validate_worker_accepted", task_kind=context.claim.task_kind, task_id=context.claim.task_id,
           claim_payload=_enc(dict(context.claim.payload)), payload=_enc(dict(payload)), attempt=_enc(dict(attempt)) if isinstance(attempt, Mapping) else None)
    if not isinstance(turn := get_turn(attempt["conversationId"], attempt["turnId"], user_id=owner), Mapping):
        raise WorkerProtocolError("conversation worker Turn disappeared")
    return owner, attempt, turn


def _accepted_attempt_removed(context, payload):
    from lib.turn_lifecycle import LifecycleNotFound, get_attempt, get_turn
    owner = context.principal.require_owner(context="conversation worker removal")
    try:
        get_attempt(payload.get("attemptId"), user_id=owner)
        return False
    except LifecycleNotFound:
        pass
    try:
        get_turn(payload.get("conversationId"), payload.get("turnId"), user_id=owner, include_projection=False)
        return False
    except LifecycleNotFound:
        return True


def _terminal_error_outcome(context, *, status, code, task, detail=None):
    from lib.conversation_sync.worker_recovery import release_unrecordable_exit_carrier
    release_unrecordable_exit_carrier(context, task)
    err = {"code": code, "retryable": False, **({"detail": detail} if detail is not None else {})}
    return WorkerJobOutcome(status=status, result_ref=context.claim.task_id, error=err, replay_cursor=context.replay_cursor)


def _removed_outcome(context, payload, *, status):
    if not _accepted_attempt_removed(context, payload):
        return None
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    logger.warning("[ConversationWorker] accepted Attempt was removed with its Turn; job settles %s task=%s", status, context.claim.task_id)
    return _terminal_error_outcome(context, status=status, code="worker_attempt_removed", task=chat_task_runtime.get(context.claim.task_id))


def _settled_outcome(context, attempt, *, task=None):
    context.checkpoint(allow_cancelled=True)
    status = str(attempt.get("status") or "")
    _wr_or(WorkerDomainSettlementUnknown, "validate_settled_preconditions", attempt_status=status,
           terminal_persistence_pending=bool(task is not None and task.get("_terminalPersistencePending")))
    if attempt.get("startedAt") is None:
        from lib.storage.generated_worker_job_contract import WORKER_EXECUTION_CONFIG_KEY
        from lib.tasks_pkg.manager.runtime import chat_task_runtime
        res = _wr_or(WorkerDomainSettlementUnknown, "evaluate_settled_outcome_unentered", attempt_status=status,
                     has_execution_config_key=WORKER_EXECUTION_CONFIG_KEY in (attempt.get("config") or {}),
                     has_task_or_runtime=task is not None or chat_task_runtime.get(context.claim.task_id) is not None, task_id=context.claim.task_id)
        return WorkerJobOutcome(status=res["status"], result_ref=res["resultRef"], replay_cursor=context.replay_cursor, error=res["error"])
    from lib.conversation_sync.worker_recovery import has_exit_receipt, record_joined_exit
    from lib.storage import get_storage_client
    from lib.storage.generated_worker_job_contract import WORKER_EXECUTION_EXIT_KEY
    result = get_storage_client().query("task_results.replay_get", {
        "key": context.claim.task_id, "user_id": context.principal.require_owner(context="conversation worker settlement"), "include_metadata": True,
    })
    res = _wr_or(WorkerDomainSettlementUnknown, "evaluate_settled_outcome_entered", attempt_status=status,
                 attempt_id=str(attempt["attemptId"]), turn_id=str(attempt["turnId"]),
                 result=_enc(dict(result)) if isinstance(result, Mapping) else None,
                 exit_key=WORKER_EXECUTION_EXIT_KEY, cancellation_requested=bool(context.cancellation_requested))
    if not has_exit_receipt(attempt, (result.get("metadata") or {}) if isinstance(result, Mapping) else {}):
        from lib.turn_lifecycle import get_turn
        record_joined_exit(context, attempt, get_turn(attempt["conversationId"], attempt["turnId"], user_id=context.principal.owner_user_id), task)
    if task is not None:
        task.pop("_exitReceiptPending", None)
    return WorkerJobOutcome(status=res["status"], result_ref=res["resultRef"], error=res["error"], replay_cursor=context.replay_cursor)


def _recover_entered(context, attempt, turn, *, status):
    from lib.conversation_sync.worker_recovery import WorkerExitReceiptRefused, recover_exited_attempt
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    task = chat_task_runtime.get(context.claim.task_id)
    try:
        return _settled_outcome(context, recover_exited_attempt(context, attempt, turn, task=task), task=task)
    except WorkerExitReceiptRefused as refusal:
        logger.error("[ConversationWorker] exit receipt refused; job settles %s task=%s: %s", status, context.claim.task_id, refusal)
        return _terminal_error_outcome(context, status=status, code="worker_exit_receipt_refused", task=task, detail=str(refusal))


def execute_claimed_attempt(context, payload, *, application=None):
    from lib.turn_lifecycle import LifecycleNotFound
    try:
        outcome, resume_detached = _run_claimed_attempt(context, payload, application=application)
    except LifecycleNotFound:
        if (removed := _removed_outcome(context, payload, status="failed")) is not None:
            return removed
        raise
    from lib.swarm.turn_handoff import own_detached_swarm
    own_detached_swarm(context, resume=resume_detached)
    return outcome


def _run_claimed_attempt(context, payload, *, application=None):
    from lib.observability import measure_task_startup
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    from lib.turn_lifecycle import attempt_dispatch_lock, get_attempt, mark_task_started
    if not isinstance(context, WorkerExecutionContext):
        raise TypeError("conversation execution requires WorkerExecutionContext")
    context.checkpoint(allow_cancelled=True)
    with attempt_dispatch_lock(context.claim.task_id):
        with context.startup.measure("claim_accepted"):
            owner, attempt, turn = _accepted(context, payload)
        if attempt["status"] != "pending":
            if attempt.get("startedAt") is None:
                return _settled_outcome(context, attempt), False
            from lib.conversation_sync.worker_recovery import recover_exited_attempt
            task = chat_task_runtime.get(context.claim.task_id)
            attempt = recover_exited_attempt(context, attempt, turn, task=task)
            outcome = _settled_outcome(context, attempt, task=task)
            if not context.cancellation_requested:
                from lib.goal_runs.worker_recovery import resume_after_worker_exit
                resume_after_worker_exit(context, attempt, application=application)
            return outcome, not context.cancellation_requested
        if turn.get("currentAttemptId") != attempt["attemptId"]:
            raise WorkerProtocolError("conversation attempt was superseded before execution")
        timing_identity = {"conversation_id": turn["conversationId"], "turn_id": turn["turnId"],
                           "attempt_id": attempt["attemptId"], "task_id": context.claim.task_id, "user_id": owner}
        context.startup.publish(timing_identity)
        with measure_task_startup("dispatch", identity=timing_identity):
            from lib.conversation_sync.command_service import restore_accepted_attempt_config
            from lib.conversation_sync.execution_identity import restore_execution_identity
            from lib.process_owner import process_owner
            from lib.project_dispatch.admission import KEY, TrustedDispatch, wait_for_dispatch
            from lib.storage.worker_execution import WORKER_EXECUTION_CONFIG_KEY, execution_witness
            from lib.tasks_pkg.worker_binding import record_worker_entry, worker_task_identity
            config = restore_accepted_attempt_config(turn, attempt, user_id=owner, accepted_config=attempt.get("config"))
            principal, _ = restore_execution_identity(config)
            task_id = worker_task_identity(context, conversation_id=turn["conversationId"], attempt_id=attempt["attemptId"], turn_id=turn["turnId"], principal=principal)
            if chat_task_runtime.get(task_id) is not None:
                raise WorkerDomainSettlementUnknown("Conversation already has a physical task carrier")
            if KEY in config:
                with measure_task_startup("dispatch_binding"):
                    wait_for_dispatch({"id": task_id, "abort_event": context.shutdown_event or threading.Event(), "_invocationAbortCheck": lambda: context.cancellation_requested},
                                      lambda: TrustedDispatch(config[KEY]).continue_execution(turn["turnId"], attempt["attemptId"]),
                                      label="project dispatch claimed attempt binding", stopping=lambda: context.authority_lost)
            with measure_task_startup("dispatch_entry"):
                process = process_owner()
                started = mark_task_started(attempt["attemptId"], task_id, user_id=owner, worker_claim=context.publication_claim(), worker_process=process)
                if not started or started.get("status") != "running":
                    raise WorkerProtocolError("conversation worker entry was refused")
                entered = get_attempt(attempt["attemptId"], user_id=owner, include_execution_config=True)
                if ((entered or {}).get("config") or {}).get(WORKER_EXECUTION_CONFIG_KEY) != execution_witness(process, context.publication_claim()):
                    raise WorkerProtocolError("conversation worker process entry was not acknowledged")
        registered_task = None

        def registered(identity):
            nonlocal registered_task
            if identity != task_id:
                raise WorkerProtocolError("conversation executor changed the claimed task identity")
            if (registered_task := chat_task_runtime.get(identity)) is None:
                raise WorkerProtocolError("conversation executor did not retain its task carrier")
            record_worker_entry(registered_task, started)

        from lib.conversation_sync.dispatch_contract import ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY
        from lib.conversation_sync.task_start import start_conversation_attempt_executor
        raw_disp = (attempt.get("config") or {}).get(ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY)
        abort_after_ts = float(_wr(
            "compute_claimed_abort_after_ts", attempt_dispatch_started_ms=float(raw_disp) if raw_disp is not None else None,
            attempt_created_at=float(attempt["createdAt"]), goal_source_run_present=bool(config.get("_goalRecoverySourceRunId")),
            goal_abort_after_ts=float(config["_goalRecoveryAbortAfterTs"]) if config.get("_goalRecoveryAbortAfterTs") else None,
        ))
        try:
            identity, reason = start_conversation_attempt_executor(
                turn["conversationId"], config, abort_after_ts=abort_after_ts, on_task_registered=registered,
                worker_context=context, **({"application": application} if application is not None else {}),
            )
            if identity != task_id or reason is not None:
                raise WorkerDomainSettlementUnknown("Conversation executor startup did not settle")
        except BaseException as error:
            from lib.llm.llm_errors import AbortedError
            if isinstance(error, AbortedError):
                from lib.durable_worker import WorkerCancellationRequested
                raise WorkerCancellationRequested() from None
            from lib.conversation_sync.worker_recovery import retain_preparation_exit
            retain_preparation_exit(context, entered, turn, error=error, config=config)
            raise
        return _settled_outcome(context, get_attempt(attempt["attemptId"], user_id=owner, include_execution_config=True), task=registered_task), False


def settle_claimed_failure(context, payload, error):
    from lib.turn_lifecycle import LifecycleNotFound, attempt_dispatch_lock
    context.checkpoint(allow_cancelled=True)
    with attempt_dispatch_lock(context.claim.task_id):
        try:
            owner, attempt, turn = _accepted(context, payload)
        except LifecycleNotFound:
            if (removed := _removed_outcome(context, payload, status="failed")) is not None:
                return removed
            raise
        if attempt.get("startedAt") is not None:
            return _recover_entered(context, attempt, turn, status="failed")
        if attempt["status"] == "pending":
            from lib import turn_lifecycle as turns
            from lib.conversation_sync.command_service import executor_start_error_envelope
            env = executor_start_error_envelope(error, attempt.get("config") or {})
            turns.record_task_event(_worker_carrier(context, attempt, owner, turn.get("projection") or {},
                                                    config=dict(attempt.get("config") or {}), status="error", error=env, finishReason="error"),
                                    {"type": "error", "error": env})
            attempt = turns.get_attempt(attempt["attemptId"], user_id=owner, include_execution_config=True)
        return _settled_outcome(context, attempt)


def conversation_registration(*, application=None):
    from lib.durable_worker import WorkerKindRegistration, WorkerKindSafety
    return WorkerKindRegistration(
        "conversation-attempt", partial(execute_claimed_attempt, application=application),
        WorkerKindSafety(True, True, True, True), cancel_handler=cancel_claimed_attempt, failure_handler=settle_claimed_failure,
    )


def cancel_claimed_attempt(context, payload):
    from lib.tasks_pkg.worker_binding import worker_task_identity
    from lib.turn_lifecycle import LifecycleNotFound, attempt_dispatch_lock, get_attempt, record_task_event
    if not isinstance(context, WorkerExecutionContext):
        raise TypeError("conversation cancellation requires WorkerExecutionContext")
    context.checkpoint(allow_cancelled=True)
    if not context.cancellation_requested:
        raise WorkerProtocolError("conversation cancellation has no durable request")
    with attempt_dispatch_lock(context.claim.task_id):
        try:
            owner, attempt, turn = _accepted(context, payload)
        except LifecycleNotFound:
            if (removed := _removed_outcome(context, payload, status="cancelled")) is not None:
                return removed
            raise
        if attempt.get("startedAt") is not None:
            return _recover_entered(context, attempt, turn, status="cancelled")
        if attempt["status"] == "pending":
            from lib.conversation_sync.worker_control import decode_cancellation
            worker_task_identity(context, conversation_id=turn["conversationId"], attempt_id=attempt["attemptId"],
                                 turn_id=turn["turnId"], principal=context.principal, allow_cancelled=True)
            reason, detail = decode_cancellation(context.cancellation_reason)
            patch = _wr("build_unentered_cancel_carrier_patch", projection=_enc(dict(turn.get("projection") or {})), cancellation_reason=reason, cancellation_detail=detail)
            record_task_event(_worker_carrier(context, attempt, owner, patch, config=dict(attempt.get("config") or {}, _turnOwnerUserId=owner)), {"type": "aborted"})
            attempt = get_attempt(attempt["attemptId"], user_id=owner)
        _wr_or(WorkerDomainSettlementUnknown, "validate_unentered_cancel_receipt",
               attempt_status=str(attempt.get("status") or ""), has_started_at=attempt.get("startedAt") is not None)
        return WorkerJobOutcome(status="cancelled", result_ref=context.claim.task_id, replay_cursor=context.replay_cursor)
