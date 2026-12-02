"""Durable classification and lineage validation for accepted-attempt recovery.

Validation and receipt checks execute in `packages/tofu-conversation-sync`.
"""

from __future__ import annotations

from dataclasses import dataclass

from lib.conversation_sync import _rust_bridge as _rb

_dc = _rb.op("dispatch_contract")
_enc = _rb.encode_for_validation


@dataclass(frozen=True)
class AcceptedResumeLineage:
    owner_user_id: int
    conversation_id: str
    turn_id: str
    attempt_id: str
    task_id: str
    source_attempt_id: str
    source_task_id: str


@dataclass(frozen=True)
class ResumeSourceSnapshot:
    conversation_id: str
    turn_id: str
    attempt_id: str
    projection_revision: int
    source_status: str


def read_resume_source_snapshot(
    *, user_id: int, conversation_id: str, turn_id: str, attempt_id: str, projection_revision: int,
) -> ResumeSourceSnapshot | str:
    from lib.agent_core.storage_errors import StorageError
    from lib.identity import require_user_id
    from lib.storage import get_storage_client

    owner = require_user_id(user_id, context="prospective resume source")
    if (
        not isinstance(conversation_id, str) or not isinstance(turn_id, str)
        or not isinstance(attempt_id, str) or type(projection_revision) is not int
        or projection_revision >= 2**63
    ):
        raise ValueError("prospective resume requires an exact source pin")
    _dc("validate_resume_source_request", conversation_id=conversation_id, turn_id=turn_id,
        attempt_id=attempt_id, projection_revision=projection_revision)
    try:
        result = get_storage_client().query("turn.resume.plan.read", {
            "user_id": owner, "conversation_id": conversation_id, "turn_id": turn_id,
            "attempt_id": attempt_id, "projection_revision": projection_revision,
        })
    except StorageError as exc:
        if (exc.code in ("unknown_operation", "operation_not_implemented")
                or (exc.code == "database_protocol_error" and str(exc) == "Unknown storage operation")):
            return "source_unavailable"
        raise
    try:
        parsed = _dc("parse_resume_source_snapshot", result=_enc(result),
                     conversation_id=conversation_id, turn_id=turn_id,
                     attempt_id=attempt_id, projection_revision=projection_revision)
    except ValueError as err:
        raise StorageError("database_protocol_error", str(err)) from None
    if parsed["kind"] == "status":
        return parsed["status"]
    return ResumeSourceSnapshot(
        parsed["conversationId"], parsed["turnId"], parsed["attemptId"],
        int(parsed["projectionRevision"]), parsed["sourceStatus"],
    )


def _read_resume_source(accepted, *, owner, conversation_id, turn_id, attempt_id, task_id):
    from lib.turn_lifecycle import get_attempt
    receipt = _dc("extract_resume_source_receipt", accepted=_enc(accepted),
                  attempt_id=attempt_id, task_id=task_id)
    source = get_attempt(receipt["attemptId"], user_id=owner)
    _dc("validate_resume_source_attempt", source=_enc(source), receipt=receipt,
        conversation_id=conversation_id, turn_id=turn_id)
    return source


def read_accepted_resume_lineage(task: dict) -> AcceptedResumeLineage:
    from lib.identity import require_user_id
    from lib.turn_lifecycle import get_attempt, get_turn

    owner = require_user_id(task.get("_userId"), context="native resume lineage")
    config = task.get("config") or {}
    attempt_id = task.get("_attemptId") or config.get("_attemptId")
    turn_id = task.get("_turnId") or config.get("_turnId")
    conversation_id, task_id = task.get("convId"), task.get("id")
    if not all(isinstance(v, str) and v for v in (attempt_id, turn_id, conversation_id, task_id)):
        raise ValueError("resume lineage requires bound task identities")
    accepted = get_attempt(attempt_id, user_id=owner, include_execution_config=True)
    _dc("validate_accepted_resume_target", accepted=_enc(accepted), attempt_id=attempt_id,
        task_id=task_id, turn_id=turn_id, conversation_id=conversation_id)
    source = _read_resume_source(accepted, owner=owner, conversation_id=conversation_id,
                                 turn_id=turn_id, attempt_id=attempt_id, task_id=task_id)
    current = get_turn(conversation_id, turn_id, user_id=owner)
    _dc("validate_current_turn_running", current=_enc(current), turn_id=turn_id,
        conversation_id=conversation_id, attempt_id=attempt_id)
    return AcceptedResumeLineage(
        owner, conversation_id, turn_id, attempt_id, task_id, source["attemptId"], source["taskId"],
    )


def validate_resume_producer(task: dict, producer_task_id: str, *, byte_limit: int, check_cancelled) -> None:
    from lib.turn_lifecycle import get_attempt

    if not isinstance(producer_task_id, str) or not producer_task_id or type(byte_limit) is not int or byte_limit <= 0:
        raise ValueError("invalid resume producer proof budget")
    check_cancelled()
    relation = read_accepted_resume_lineage(task)
    attempt_id, task_id = relation.source_attempt_id, relation.source_task_id
    seen, remaining = {relation.attempt_id}, byte_limit
    while True:
        check_cancelled()
        remaining -= len(attempt_id.encode()) + len(task_id.encode()) + 128
        if attempt_id in seen or remaining < 0:
            raise ValueError("resume producer ancestry is cyclic or exceeds its byte bound")
        seen.add(attempt_id)
        if task_id == producer_task_id:
            return
        accepted = get_attempt(attempt_id, user_id=relation.owner_user_id, include_execution_config=True)
        _dc("validate_ancestry_attempt", accepted=_enc(accepted), attempt_id=attempt_id,
            task_id=task_id, turn_id=relation.turn_id, conversation_id=relation.conversation_id)
        source = _read_resume_source(accepted, owner=relation.owner_user_id,
                                     conversation_id=relation.conversation_id, turn_id=relation.turn_id,
                                     attempt_id=attempt_id, task_id=task_id)
        attempt_id, task_id = source["attemptId"], source["taskId"]


class AttemptDispatchCancelled(RuntimeError):
    """Durable cancellation won before the executor could bind its task."""


CONVERSATION_EXECUTOR_DISPATCH_MODE = "conversation_executor"
ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY = "_dispatchRequestStartedAtMs"
RESUME_MODEL_SWITCH_FROM_CONFIG_KEY = "_resumeModelSwitchFrom"
DEFERRED_INPUT_TRANSLATION_CONFIG_KEY = "_deferredInputTranslation"
ATTEMPT_DISPATCH_MODES = frozenset({"", CONVERSATION_EXECUTOR_DISPATCH_MODE})


def normalize_attempt_dispatch_mode(value: object) -> str:
    return _dc("normalize_mode", value=str(value or ""))


__all__ = [
    "AcceptedResumeLineage", "read_accepted_resume_lineage", "validate_resume_producer",
    "AttemptDispatchCancelled", "ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY",
    "RESUME_MODEL_SWITCH_FROM_CONFIG_KEY", "DEFERRED_INPUT_TRANSLATION_CONFIG_KEY",
    "ATTEMPT_DISPATCH_MODES", "CONVERSATION_EXECUTOR_DISPATCH_MODE", "normalize_attempt_dispatch_mode",
]
