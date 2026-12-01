"""Reconstruct claimed conversation work through the ordinary task executor.

Claim validation and settled-outcome classification execute in
`packages/tofu-conversation-sync`.
"""

from collections.abc import Mapping
from functools import partial
import threading

from lib.conversation_sync import _rust_bridge as _rb
from lib.durable_worker import (
    WorkerDomainSettlementUnknown,
    WorkerExecutionContext,
    WorkerJobOutcome,
    WorkerProtocolError,
)
from lib.log import get_logger

logger = get_logger(__name__)
_wr = _rb.op("worker_recovery")
_enc = _rb.encode_for_validation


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
    try:
        _wr("validate_worker_accepted", task_kind=context.claim.task_kind, task_id=context.claim.task_id,
            claim_payload=_enc(dict(context.claim.payload)), payload=_enc(dict(payload)),
            attempt=_enc(dict(attempt)) if isinstance(attempt, Mapping) else None)
    except ValueError as err:
        raise WorkerProtocolError(str(err)) from None
    turn = get_turn(attempt["conversationId"], attempt["turnId"], user_id=owner)
    if not isinstance(turn, Mapping):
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
    except LifecycleNotFound:
        return True
    return False


def _removed_attempt_outcome(context, *, status):
    logger.warning("[ConversationWorker] accepted Attempt was removed with its Turn; job settles %s task=%s",
                   status, context.claim.task_id)
    from lib.conversation_sync.worker_recovery import release_unrecordable_exit_carrier
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    release_unrecordable_exit_carrier(context, chat_task_runtime.get(context.claim.task_id))
    return WorkerJobOutcome(
        status=status, result_ref=context.claim.task_id,
        error={"code": "worker_attempt_removed", "retryable": False}, replay_cursor=context.replay_cursor,
    )


def _settled_outcome(context, attempt, *, task=None):
    context.checkpoint(allow_cancelled=True)
    status = attempt.get("status")
    if status not in ("completed", "truncated", "failed", "interrupted"):
        raise WorkerDomainSettlementUnknown("Conversation invocation has no terminal Turn receipt")
    if task is not None and task.get("_terminalPersistencePending"):
        raise WorkerDomainSettlementUnknown("Conversation terminal persistence is still pending")
    if attempt.get("startedAt") is None:
        from lib.storage.generated_worker_job_contract import WORKER_EXECUTION_CONFIG_KEY
        from lib.tasks_pkg.manager.runtime import chat_task_runtime
        try:
            res = _wr("evaluate_settled_outcome_unentered", attempt_status=status,
                      has_execution_config_key=WORKER_EXECUTION_CONFIG_KEY in (attempt.get("config") or {}),
                      has_task_or_runtime=task is not None or chat_task_runtime.get(context.claim.task_id) is not None,
                      task_id=context.claim.task_id)
        except ValueError as err:
            raise WorkerDomainSettlementUnknown(str(err)) from None
        return WorkerJobOutcome(status=res["status"], result_ref=res["resultRef"],
                                replay_cursor=context.replay_cursor, error=res["error"])
    from lib.conversation_sync.worker_recovery import has_exit_receipt, record_joined_exit
    from lib.storage import get_storage_client
    from lib.storage.generated_worker_job_contract import WORKER_EXECUTION_EXIT_KEY
    result = get_storage_client().query("task_results.replay_get", {
        "key": context.claim.task_id,
        "user_id": context.principal.require_owner(context="conversation worker settlement"),
        "include_metadata": True,
    })
    try:
        res = _wr("evaluate_settled_outcome_entered", attempt_status=status,
                  attempt_id=str(attempt["attemptId"]), turn_id=str(attempt["turnId"]),
                  result=_enc(dict(result)) if isinstance(result, Mapping) else None,
                  exit_key=WORKER_EXECUTION_EXIT_KEY,
                  cancellation_requested=bool(context.cancellation_requested))
    except ValueError as err:
        raise WorkerDomainSettlementUnknown(str(err)) from None
    metadata = (result.get("metadata") or {}) if isinstance(result, Mapping) else {}
    if not has_exit_receipt(attempt, metadata):
        from lib.turn_lifecycle import get_turn
        turn = get_turn(attempt["conversationId"], attempt["turnId"], user_id=context.principal.owner_user_id)
        record_joined_exit(context, attempt, turn, task)
    if task is not None:
        task.pop("_exitReceiptPending", None)
    return WorkerJobOutcome(status=res["status"], result_ref=res["resultRef"],
                            error=res["error"], replay_cursor=context.replay_cursor)


def execute_claimed_attempt(context, payload, *, application=None):
    from lib.turn_lifecycle import LifecycleNotFound
    try:
        outcome, resume_detached = _run_claimed_attempt(context, payload, application=application)
    except LifecycleNotFound:
        if not _accepted_attempt_removed(context, payload):
            raise
        return _removed_attempt_outcome(context, status="failed")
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
        timing_identity = {
            "conversation_id": turn["conversationId"], "turn_id": turn["turnId"],
            "attempt_id": attempt["attemptId"], "task_id": context.claim.task_id, "user_id": owner,
        }
        context.startup.publish(timing_identity)
        with measure_task_startup("dispatch", identity=timing_identity):
            from lib.conversation_sync.command_service import restore_accepted_attempt_config
            from lib.conversation_sync.execution_identity import restore_execution_identity
            from lib.project_dispatch.admission import KEY, TrustedDispatch, wait_for_dispatch
            from lib.tasks_pkg.worker_binding import record_worker_entry, worker_task_identity
            config = restore_accepted_attempt_config(turn, attempt, user_id=owner, accepted_config=attempt.get("config"))
            principal, _attended = restore_execution_identity(config)
            task_id = worker_task_identity(context, conversation_id=turn["conversationId"],
                                           attempt_id=attempt["attemptId"], turn_id=turn["turnId"], principal=principal)
            if chat_task_runtime.get(task_id) is not None:
                raise WorkerDomainSettlementUnknown("Conversation already has a physical task carrier")
            if KEY in config:
                with measure_task_startup("dispatch_binding"):
                    wait_for_dispatch({
                        "id": task_id, "abort_event": context.shutdown_event or threading.Event(),
                        "_invocationAbortCheck": lambda: context.cancellation_requested,
                    }, lambda: TrustedDispatch(config[KEY]).continue_execution(turn["turnId"], attempt["attemptId"]),
                        label="project dispatch claimed attempt binding", stopping=lambda: context.authority_lost)
            with measure_task_startup("dispatch_entry"):
                from lib.process_owner import process_owner
                from lib.storage.worker_execution import WORKER_EXECUTION_CONFIG_KEY, execution_witness
                process = process_owner()
                started = mark_task_started(attempt["attemptId"], task_id, user_id=owner,
                                            worker_claim=context.publication_claim(), worker_process=process)
                if not started or started.get("status") != "running":
                    raise WorkerProtocolError("conversation worker entry was refused")
                entered = get_attempt(attempt["attemptId"], user_id=owner, include_execution_config=True)
                if ((entered or {}).get("config") or {}).get(WORKER_EXECUTION_CONFIG_KEY) != execution_witness(
                    process, context.publication_claim()
                ):
                    raise WorkerProtocolError("conversation worker process entry was not acknowledged")
        registered_task = None

        def registered(identity):
            nonlocal registered_task
            if identity != task_id:
                raise WorkerProtocolError("conversation executor changed the claimed task identity")
            registered_task = chat_task_runtime.get(identity)
            if registered_task is None:
                raise WorkerProtocolError("conversation executor did not retain its task carrier")
            record_worker_entry(registered_task, started)

        from lib.conversation_sync.dispatch_contract import ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY
        from lib.conversation_sync.task_start import start_conversation_attempt_executor
        accepted_at = (attempt.get("config") or {}).get(ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY, attempt["createdAt"])
        abort_after_ts = float(accepted_at) / 1000
        if config.get("_goalRecoverySourceRunId") and config.get("_goalRecoveryAbortAfterTs"):
            abort_after_ts = min(abort_after_ts, float(config["_goalRecoveryAbortAfterTs"]))
        try:
            identity, reason = start_conversation_attempt_executor(
                turn["conversationId"], config, abort_after_ts=abort_after_ts,
                on_task_registered=registered, worker_context=context,
                **({"application": application} if application is not None else {}),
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
        settled = get_attempt(attempt["attemptId"], user_id=owner, include_execution_config=True)
        return _settled_outcome(context, settled, task=registered_task), False


def _refused_receipt_outcome(context, refusal, *, status, task):
    logger.error("[ConversationWorker] exit receipt refused; job settles %s task=%s: %s",
                 status, context.claim.task_id, refusal)
    from lib.conversation_sync.worker_recovery import release_unrecordable_exit_carrier
    release_unrecordable_exit_carrier(context, task)
    return WorkerJobOutcome(
        status=status, result_ref=context.claim.task_id,
        error={"code": "worker_exit_receipt_refused", "retryable": False, "detail": str(refusal)},
        replay_cursor=context.replay_cursor,
    )


def settle_claimed_failure(context, payload, error):
    from lib.conversation_sync.worker_recovery import WorkerExitReceiptRefused, recover_exited_attempt
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    from lib.turn_lifecycle import LifecycleNotFound, attempt_dispatch_lock
    context.checkpoint(allow_cancelled=True)
    with attempt_dispatch_lock(context.claim.task_id):
        try:
            owner, attempt, turn = _accepted(context, payload)
        except LifecycleNotFound:
            if not _accepted_attempt_removed(context, payload):
                raise
            return _removed_attempt_outcome(context, status="failed")
        if attempt.get("startedAt") is None:
            from lib import turn_lifecycle as turns
            from lib.conversation_sync.command_service import executor_start_error_envelope
            if attempt["status"] == "pending":
                envelope = executor_start_error_envelope(error, attempt.get("config") or {})
                carrier = {
                    **(turn.get("projection") or {}),
                    "id": context.claim.task_id, "convId": attempt["conversationId"],
                    "_attemptId": attempt["attemptId"], "_turnId": attempt["turnId"], "_userId": owner,
                    "_principalContext": context.principal.to_payload(), "_conversationWorkerContext": context,
                    "config": dict(attempt.get("config") or {}), "status": "error", "error": envelope,
                    "finishReason": "error",
                }
                turns.record_task_event(carrier, {"type": "error", "error": envelope})
                attempt = turns.get_attempt(attempt["attemptId"], user_id=owner, include_execution_config=True)
            return _settled_outcome(context, attempt)
        task = chat_task_runtime.get(context.claim.task_id)
        try:
            attempt = recover_exited_attempt(context, attempt, turn, task=task)
            return _settled_outcome(context, attempt, task=task)
        except WorkerExitReceiptRefused as refusal:
            return _refused_receipt_outcome(context, refusal, status="failed", task=task)


def conversation_registration(*, application=None):
    from lib.durable_worker import WorkerKindRegistration, WorkerKindSafety
    handler = partial(execute_claimed_attempt, application=application)
    return WorkerKindRegistration(
        "conversation-attempt", handler, WorkerKindSafety(True, True, True, True),
        cancel_handler=cancel_claimed_attempt, failure_handler=settle_claimed_failure,
    )


def cancel_claimed_attempt(context, payload):
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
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
            if not _accepted_attempt_removed(context, payload):
                raise
            return _removed_attempt_outcome(context, status="cancelled")
        if attempt.get("startedAt") is not None:
            from lib.conversation_sync.worker_recovery import WorkerExitReceiptRefused, recover_exited_attempt
            task = chat_task_runtime.get(context.claim.task_id)
            try:
                attempt = recover_exited_attempt(context, attempt, turn, task=task)
                return _settled_outcome(context, attempt, task=task)
            except WorkerExitReceiptRefused as refusal:
                return _refused_receipt_outcome(context, refusal, status="cancelled", task=task)
        if attempt["status"] == "pending":
            config = dict(attempt.get("config") or {}, _turnOwnerUserId=owner)
            principal = context.principal
            worker_task_identity(context, conversation_id=turn["conversationId"],
                                 attempt_id=attempt["attemptId"], turn_id=turn["turnId"],
                                 principal=principal, allow_cancelled=True)
            projection = turn.get("projection") or {}
            task = {
                **{k: projection[k] for k in ("content", "thinking", "toolRounds", "segments", "model", "usage", "usageComplete") if k in projection},
                "id": context.claim.task_id, "convId": turn["conversationId"],
                "_attemptId": attempt["attemptId"], "_turnId": attempt["turnId"], "_userId": owner,
                "_principalContext": principal.to_payload(), "_conversationWorkerContext": context,
                "config": config, "status": "aborted", "aborted": True, "finishReason": "aborted",
            }
            from lib.conversation_sync.worker_control import decode_cancellation
            reason, detail = decode_cancellation(context.cancellation_reason)
            if reason:
                task.update(_abort_reason=reason, _abortReasonDetail=detail)
            record_task_event(task, {"type": "aborted"})
            attempt = get_attempt(attempt["attemptId"], user_id=owner)
        if attempt["status"] not in ("interrupted", "failed") or attempt.get("startedAt") is not None:
            raise WorkerDomainSettlementUnknown("Unentered cancellation has no terminal receipt")
        return WorkerJobOutcome(status="cancelled", result_ref=context.claim.task_id, replay_cursor=context.replay_cursor)
