"""Read one exact effect from an already owner-scoped authoritative Turn."""

from lib.conversation_sync import _rust_bridge as _rb
from .validation import _SCHEMA_HANDLE


def inspect_tool_effect(stored, *, conversation_id, operation_id, producer_task_id=None):
    return inspect_effect_rows((stored.get("projection") or {}).get("toolRounds", []), conversation_id=conversation_id, operation_id=operation_id, expected_scope="attempt", expected_task_id=producer_task_id)


def inspect_effect_rows(rows, *, conversation_id, operation_id, expected_scope, expected_task_id=None):
    plan = _rb.call("tool_results", {
        "action": "plan_effect_row_inspection", "rows": list(rows) if rows is not None else [],
        "operation_id": operation_id, "expected_scope": expected_scope,
        "expected_task_id": expected_task_id, "schema_set_id": _SCHEMA_HANDLE.set_id(),
    })
    if plan["status"] == "not_found":
        from .service import ConversationSyncNotFound
        raise ConversationSyncNotFound("Tool occurrence not found")
    if plan["status"] == "verdict":
        return plan["outcome"], plan["reason"]
    from lib.project_mod.effect_reconciliation import inspect_prepared_write
    return inspect_prepared_write(plan["reference"], conversation_id=conversation_id)
