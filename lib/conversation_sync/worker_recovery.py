"""Physical-exit evidence on the existing conversation result authority.

Receipt hashing, record validation, cut-call scanning, recovery state-machine
decisions, carrier shaping, and error envelopes execute in `tofu-conversation-sync`.
"""

from collections.abc import Mapping
import time
import uuid

from lib.conversation_sync import _rust_bridge as _rb
from lib.durable_worker import WorkerDomainSettlementUnknown, WorkerProtocolError
from lib.log import get_logger
from lib.storage.generated_worker_job_contract import (
    WORKER_EXECUTION_CONFIG_KEY,
    WORKER_EXECUTION_EXIT_FORMAT,
    WORKER_EXECUTION_EXIT_KEY,
    WORKER_EXECUTION_EXIT_PROOFS,
    WORKER_EXECUTION_EXIT_SETTLEMENTS,
)

logger = get_logger(__name__)
_wr = _rb.op("worker_recovery")
_enc = _rb.encode_for_validation
_RECOVERY_RETENTION_KEYS = (
    "_exitReceiptPending", "_terminalTurnPending",
    "_terminalPersistencePending", "_terminalPersistenceRetryReady",
)
_EXIT_PROOFS_LIST = sorted(WORKER_EXECUTION_EXIT_PROOFS)
_EXIT_SETTLEMENTS_LIST = sorted(WORKER_EXECUTION_EXIT_SETTLEMENTS)


class WorkerExitReceiptRefused(RuntimeError):
    """The authority answered the exit receipt with a refusal, not an unknown."""


def _entry(attempt):
    from lib.storage.worker_execution import execution_witness
    witness = (attempt.get("config") or {}).get(WORKER_EXECUTION_CONFIG_KEY)
    if not isinstance(witness, Mapping):
        raise WorkerDomainSettlementUnknown("Entered conversation requires process recovery evidence")
    if witness != execution_witness(witness.get("process"), witness.get("claim")):
        raise WorkerProtocolError("Conversation entry evidence is malformed")
    return witness


def _receipt(attempt, proof, *, unknown=False):
    return _wr("build_exit_receipt", witness=dict(_entry(attempt)),
               exit_format=WORKER_EXECUTION_EXIT_FORMAT, proof=proof, unknown=bool(unknown))


def isolated_worktree(attempt):
    import os
    from lib.project_dispatch.admission import KEY
    config = attempt.get("config") if isinstance(attempt, Mapping) else None
    binding = config.get(KEY) if isinstance(config, Mapping) else None
    workspace = config.get("projectPath") if isinstance(config, Mapping) else None
    root = binding.get("projectPath") if isinstance(binding, Mapping) else None
    if not (isinstance(workspace, str) and workspace and isinstance(root, str) and root):
        return None
    workspace = os.path.realpath(os.path.expanduser(workspace))
    return workspace if workspace != os.path.realpath(os.path.expanduser(root)) else None


def classify_cut_calls(turn, attempt) -> tuple[list[dict], bool]:
    from lib.tool_results.tool_round_replay import model_tool_content
    from lib.tools.restart_effect_class import SAFE_CLASSES, cut_call_effect_class
    scanned = _wr("extract_cut_call_candidates",
                  turn=_enc(dict(turn)) if isinstance(turn, Mapping) else None,
                  attempt_id=str(attempt["attemptId"]))
    rounds = (turn.get("projection") or {}).get("toolRounds") if isinstance(turn, Mapping) else None
    worktree, found = None, []
    for item in scanned["candidates"]:
        row = rounds[item["index"]]
        if model_tool_content(row):
            continue
        if worktree is None and item["recovery"] == "reconcile":
            worktree = isolated_worktree(attempt) or ""
        effect_class = cut_call_effect_class(
            item["toolName"], row.get("toolArgs"),
            declared=item["recovery"], worktree=worktree or None,
        )
        found.append({
            "toolName": item["toolName"], "toolCallId": item["toolCallId"],
            "operationId": item["operationId"], "effectClass": effect_class,
            "decision": "resume" if effect_class in SAFE_CLASSES else "needs_decision",
        })
    return found, bool(scanned["complete"])


def has_exit_receipt(attempt, metadata):
    if not isinstance(metadata, Mapping) or WORKER_EXECUTION_EXIT_KEY not in metadata:
        return False
    return bool(_wr(
        "has_exit_receipt", witness=dict(_entry(attempt)), metadata=_enc(dict(metadata)),
        exit_key=WORKER_EXECUTION_EXIT_KEY, exit_format=WORKER_EXECUTION_EXIT_FORMAT,
        allowed_proofs=_EXIT_PROOFS_LIST, allowed_settlements=_EXIT_SETTLEMENTS_LIST,
    ))


def _result_record(context, attempt):
    from lib.storage import get_storage_client
    record = get_storage_client().query("record.get", {
        "namespace": "task_results", "key": context.claim.task_id,
    })
    try:
        res = _wr(
            "validate_result_record", record=_enc(record) if record is not None else None,
            owner_user_id=int(context.principal.owner_user_id), task_id=context.claim.task_id,
            conversation_id=attempt["conversationId"], attempt_id=attempt["attemptId"],
            turn_id=attempt["turnId"],
        )
    except ValueError as err:
        raise WorkerProtocolError(str(err)) from None
    return res["value"], res["metadata"], res["version"]


def _save_exit(context, attempt, turn, *, proof, unknown, known_terminal=False, cut_calls=None):
    from lib.storage import get_storage_client
    from lib.storage.errors import StorageError, describe_storage_failure, is_transient_storage_error
    from lib.task_replay.task_result_checkpoint_contract import (
        TASK_RESULT_CACHE_BASELINE_FIELD, TASK_RESULT_CACHE_PREFIX_HWM_FIELD,
        TASK_RESULT_CHECKPOINT_GUARD_CONTRACT, TASK_RESULT_LAST_TURN_CACHE_READ_FIELD,
    )
    context.checkpoint(allow_cancelled=True)
    value, metadata, version = _result_record(context, attempt)
    if has_exit_receipt(attempt, metadata):
        return
    owner = context.principal.require_owner(context="conversation exit receipt")
    checkpoint_val = _wr(
        "prepare_exit_checkpoint_value", value=value, metadata=metadata,
        attempt=_enc(dict(attempt)), turn=_enc(dict(turn)), witness=dict(_entry(attempt)),
        task_id=context.claim.task_id, owner_user_id=int(owner), now_ms=time.time_ns() // 1_000_000,
        proof=proof, unknown=bool(unknown), known_terminal=bool(known_terminal), cut_calls=cut_calls,
        exit_key=WORKER_EXECUTION_EXIT_KEY, exit_format=WORKER_EXECUTION_EXIT_FORMAT,
        strip_cache_fields=[
            TASK_RESULT_CACHE_PREFIX_HWM_FIELD, TASK_RESULT_LAST_TURN_CACHE_READ_FIELD,
            TASK_RESULT_CACHE_BASELINE_FIELD,
        ],
    )
    try:
        result = get_storage_client(write=True).command("task_results.checkpoint", {
            "key": context.claim.task_id, "value": checkpoint_val, "expected_version": version,
            "guard_contract": TASK_RESULT_CHECKPOINT_GUARD_CONTRACT, "require_parent": True,
            "worker_claim": context.publication_claim(terminal=True),
        }, "conversation-worker-exit:" + uuid.uuid4().hex)
    except StorageError as error:
        if error.retryable or is_transient_storage_error(error) or error.code == "database_conflict":
            raise
        raise WorkerExitReceiptRefused(describe_storage_failure(error)) from error
    if not isinstance(result, Mapping) or result.get("guard_contract") != TASK_RESULT_CHECKPOINT_GUARD_CONTRACT:
        raise WorkerExitReceiptRefused("Conversation exit receipt acknowledgement is not a guarded checkpoint")
    if result.get("owned") is not True:
        raise WorkerExitReceiptRefused("Conversation exit receipt was disowned by its task result record")


def record_joined_exit(context, attempt, turn, task):
    if task is None or task.get("_activeWorkerCount") != 0 or task.get("_terminalPersistencePending"):
        raise WorkerDomainSettlementUnknown("Conversation physical exit or persistence remains pending")
    task["_conversationWorkerExit"] = _receipt(attempt, "joined")
    _save_exit(context, attempt, turn, proof="joined", unknown=False)


def retain_preparation_exit(context, attempt, turn, *, error=None, config=None):
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    task = chat_task_runtime.get(context.claim.task_id)
    if task is not None and "_activeWorkerCount" in task:
        return
    if task is None:
        task = chat_task_runtime.create(principal=context.principal, task_id=context.claim.task_id)
    if (task.get("_userId") != context.principal.owner_user_id
            or task.get("_conversationWorkerContext") not in (None, context)):
        raise WorkerProtocolError("Preparation carrier belongs to another execution")
    task.update(
        convId=attempt["conversationId"], _attemptId=attempt["attemptId"],
        _turnId=attempt["turnId"], config=dict(attempt.get("config") or {}),
        _conversationWorkerContext=context,
        _conversationPreparationExit=_receipt(attempt, "joined", unknown=True),
        _terminalPersistencePending=True, status="error",
    )
    if error is not None:
        from lib.conversation_sync.command_service import executor_start_error_envelope
        task["_conversationPreparationError"] = executor_start_error_envelope(
            error, config or attempt.get("config") or {}
        )


def _release_superseded_carrier(task, task_context):
    task_context.mark_authority_lost()
    lane = task.get("_eventDeliveryLane")
    if lane is not None:
        from lib.tasks_pkg.event_delivery import coordinator
        coordinator().revoke(lane)
    for key in _RECOVERY_RETENTION_KEYS:
        task.pop(key, None)


def release_unrecordable_exit_carrier(context, task):
    if task is None:
        return
    task_claim = getattr(task.get("_conversationWorkerContext"), "claim", None)
    if task_claim is not None and (task_claim.worker_id, task_claim.fencing_token) != (
        context.claim.worker_id, context.fencing_token
    ):
        _release_superseded_carrier(task, task["_conversationWorkerContext"])
    for key in _RECOVERY_RETENTION_KEYS:
        task.pop(key, None)


def _preserve_live_working_view(task, turn):
    projection = turn.get("projection") or {}
    try:
        from lib.tasks_pkg.compaction._resume_projection import preserve_suspended_working_view
        preserve_suspended_working_view(
            task, turn_text=(projection.get("content"), projection.get("thinking")),
            restart_settled=True,
        )
    except Exception as error:
        from lib.storage.errors import describe_storage_failure
        logger.warning("[WorkerRecovery] task=%s working view not preserved: %s",
                       task.get("id"), describe_storage_failure(error))


def _paused_resume_error():
    from lib.conversations.restart_resume import automatic_resume_pause
    pause = automatic_resume_pause()
    if pause is None:
        return None
    from lib.error_envelope import make_envelope
    spec = _wr("build_paused_resume_error_spec", guard=pause["guard"], reason=pause["reason"])
    return make_envelope(spec["errorType"], **spec["kwargs"])


def _recovery_error(
    task, *, preparation_exited, ended_unjoined, lease_lost,
    fenced_debt, classified_calls, classification_complete,
):
    from lib.error_envelope import make_envelope
    prep_err = task.get("_conversationPreparationError") if isinstance(task, Mapping) else None
    spec = _wr(
        "build_recovery_error_spec",
        preparation_error=prep_err if isinstance(prep_err, dict) else None,
        task_status=str(task.get("status")) if isinstance(task, Mapping) and task.get("status") is not None else None,
        task_finish_reason=str(task.get("finishReason")) if isinstance(task, Mapping) and task.get("finishReason") is not None else None,
        preparation_exited=bool(preparation_exited), ended_unjoined=bool(ended_unjoined),
        lease_lost=bool(lease_lost), fenced_debt=bool(fenced_debt),
        classified_calls=list(classified_calls or ()), classification_complete=bool(classification_complete),
    )
    if spec["kind"] == "none":
        return None
    return spec["error"] if spec["kind"] == "direct" else make_envelope(spec["errorType"], **spec["kwargs"])


def recover_exited_attempt(context, attempt, turn, *, task=None):
    from lib import turn_lifecycle as turns
    from lib.process_owner import owner_state, process_owner
    witness = _entry(attempt)
    value, metadata, _version = _result_record(context, attempt)
    if has_exit_receipt(attempt, metadata):
        return attempt
    task_context = task.get("_conversationWorkerContext") if task is not None else None
    task_claim = getattr(task_context, "claim", None)
    preparation_exited = (
        task is not None and task.get("_conversationPreparationExit") == _receipt(attempt, "joined", unknown=True)
    )
    joined = (
        task is not None and (task.get("_activeWorkerCount") == 0 or preparation_exited)
        and task.get("id") == context.claim.task_id
        and task.get("_userId") == context.principal.owner_user_id
        and witness["claim"] == {
            "worker_id": getattr(task_claim, "worker_id", None),
            "fencing_token": getattr(task_claim, "fencing_token", None),
        }
        and witness["process"] in (None, process_owner())
    )
    claim_replaced = bool(joined and witness["claim"] != {
        "worker_id": context.claim.worker_id, "fencing_token": context.fencing_token,
    })
    try:
        st = _wr(
            "decide_recovery_state", joined=joined, preparation_exited=preparation_exited,
            claim_replaced=claim_replaced,
            terminal_persistence_pending=bool(task.get("_terminalPersistencePending")) if task is not None else False,
            entry_state=str(owner_state(witness.get("process"))),
            entry_token=int(witness["claim"]["fencing_token"]),
            current_token=int(context.claim.fencing_token),
            attempt_status=str(attempt["status"]), attempt_id=str(attempt["attemptId"]),
            turn_id=str(attempt["turnId"]), turn_current_attempt_id=turn.get("currentAttemptId"),
            result_status=value.get("status"), meta_attempt_id=metadata.get("attemptId"),
            meta_turn_id=metadata.get("turnId"),
            task_shutdown_set=bool(
                task_context is not None and task_context.shutdown_event is not None
                and task_context.shutdown_event.is_set()
            ),
            task_authority_lost=bool(task_context is not None and task_context.authority_lost),
            cancellation_requested=bool(context.cancellation_requested),
            context_shutdown_set=bool(context.shutdown_event is not None and context.shutdown_event.is_set()),
        )
    except ValueError as err:
        raise WorkerDomainSettlementUnknown(str(err)) from None

    cut_calls = None
    if st["needsSettlement"]:
        classified_calls, classification_complete = (
            classify_cut_calls(turn, attempt) if st["endedUnjoined"] or st["joinedFailure"] else ([], False)
        )
        cut_calls = classified_calls if st["endedUnjoined"] else None
        if cut_calls:
            logger.info("[WorkerRecovery] attempt=%s restart cut calls: %s", attempt["attemptId"],
                        ", ".join(f"{i['toolName']} {i['toolCallId']} {i['effectClass']}->{i['decision']}" for i in cut_calls))
        error = _recovery_error(
            task, preparation_exited=preparation_exited, ended_unjoined=st["endedUnjoined"],
            lease_lost=st["leaseLost"], fenced_debt=st["fencedDebt"],
            classified_calls=classified_calls, classification_complete=classification_complete,
        )
        reason, detail = ("", "")
        if st["stoppedAfterExit"]:
            from lib.conversation_sync.worker_control import decode_cancellation
            reason, detail = decode_cancellation(context.cancellation_reason)
        from lib.turn_verdict import RESTART_RECOVERY
        patch = _wr("build_recovery_carrier_patch", state=st, cancellation_reason=reason,
                    cancellation_detail=detail, restart_recovery_reason=RESTART_RECOVERY)
        carrier = {
            **(turn.get("projection") or {}),
            "id": context.claim.task_id, "convId": attempt["conversationId"],
            "_attemptId": attempt["attemptId"], "_turnId": attempt["turnId"],
            "_userId": context.principal.require_owner(context="conversation recovery"),
            "_principalContext": context.principal.to_payload(),
            "_conversationWorkerContext": context, "config": dict(attempt.get("config") or {}),
            "error": error, **patch["carrierUpdates"],
        }
        if patch["needsPausedResumeError"] and error is None:
            error = _paused_resume_error()
            carrier["error"] = error
        if patch["requeueOrphanedSteers"]:
            from lib.tasks_pkg.committed_steers import requeue_orphaned_steers
            carrier["_userSteerInjects"] = requeue_orphaned_steers(carrier, carrier.get("_userSteerInjects") or ())
        turns.record_task_event(carrier, {"type": patch["eventType"], **({"error": error} if error else {})})
        attempt = turns.get_attempt(attempt["attemptId"], user_id=context.principal.owner_user_id, include_execution_config=True)
        turn = turns.get_turn(attempt["conversationId"], attempt["turnId"], user_id=context.principal.owner_user_id)
        if st["restarted"] and joined and not preparation_exited:
            _preserve_live_working_view(task, turn)
    _save_exit(context, attempt, turn, proof=st["proof"], unknown=st["unknown"],
               known_terminal=st["knownTerminal"], cut_calls=cut_calls)
    if joined:
        task["_conversationWorkerExit"] = _receipt(attempt, st["proof"], unknown=st["unknown"])
    if claim_replaced:
        _release_superseded_carrier(task, task_context)
        from lib.tasks_pkg.manager import discard_task
        discard_task(context.claim.task_id, attempt["conversationId"])
    if preparation_exited:
        task.pop("_terminalPersistencePending", None)
        task.pop("_terminalPersistenceRetryReady", None)
        task.update(status="error", finishReason="error",
                    error=(turn.get("settlement") or {}).get("error"), _executionActualsComplete=False)
    return attempt
