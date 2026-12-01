"""Read one exact effect from an already owner-scoped authoritative Turn.

Effect-row matching and validation execute in `tofu-conversation-sync`.
"""

from lib.conversation_sync import _rust_bridge as _rb
from .validation import ContractViolation, decode


def inspect_tool_effect(stored, *, conversation_id, operation_id, producer_task_id=None):
    projection = stored.get("projection") or {}
    return inspect_effect_rows(
        projection.get("toolRounds", []),
        conversation_id=conversation_id,
        operation_id=operation_id,
        expected_scope="attempt",
        expected_task_id=producer_task_id,
    )


def inspect_effect_rows(rows, *, conversation_id, operation_id, expected_scope, expected_task_id=None):
    """Shared domain query after the caller has proven its producing owner."""
    plan = _rb.call("tool_results", {
        "action": "plan_effect_row_inspection",
        "rows": list(rows) if rows is not None else [],
        "operation_id": operation_id,
        "expected_scope": expected_scope,
        "expected_task_id": expected_task_id,
    })
    status = plan["status"]
    if status == "not_found":
        from .service import ConversationSyncNotFound
        raise ConversationSyncNotFound("Tool occurrence not found")
    if status == "verdict":
        return plan["outcome"], plan["reason"]
    try:
        reference = decode("ProjectFileWriteReconciliation", plan["reference"])
    except ContractViolation:
        return "unknown", "evidence_conflict"
    if plan["taskIdMismatch"]:
        return "unknown", "evidence_conflict"
    from lib.project_mod.effect_reconciliation import inspect_prepared_write
    return inspect_prepared_write(reference, conversation_id=conversation_id)
