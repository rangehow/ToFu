"""Durably admit an accepted conversation without constructing an executor."""

from lib.conversation_sync import _rust_bridge as _rb
from lib.storage.errors import StorageError

_wr = _rb.op("worker_recovery")


def dispatch_accepted_attempt(attempt_id, *, user_id):
    from lib import turn_lifecycle as turns
    from lib.conversation_sync.execution_identity import restore_execution_identity, restore_manual_detect_admission
    attempt = turns.get_attempt(attempt_id, user_id=user_id, include_execution_config=True)
    plan = _wr("plan_worker_dispatch", attempt=_rb.encode_for_validation(dict(attempt)) if attempt else None, attempt_id=attempt_id)
    if plan["action"] == "noop":
        return
    try:
        accepted = dict(attempt["config"], _turnOwnerUserId=user_id, _turnId=plan["turnId"], _attemptId=attempt_id)
        principal, _ = restore_execution_identity(accepted)
        restore_manual_detect_admission(accepted, principal, plan["conversationId"])
    except (PermissionError, TypeError, ValueError) as error:
        from lib.conversation_sync.command_service import AttemptStartFailure, attempt_start_error_envelope
        envelope = attempt_start_error_envelope(error)
        turns.fail_start(attempt_id, envelope, user_id=user_id)
        raise AttemptStartFailure(turns.get_turn(plan["conversationId"], plan["turnId"], user_id=user_id), envelope) from error
    try:
        return turns.dispatch_attempt_to_worker(principal, attempt_id)
    except StorageError as error:
        if error.code == "database_conflict":
            current = turns.get_attempt(attempt_id, user_id=user_id)
            if current is None or current["status"] != "pending":
                return
        raise
