"""User-confirmed forward recovery, never reconciliation of missing usage."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass

from lib.conversation_sync import _rust_bridge as _rb
from lib.llm.responses_state_origin import STATE_ORIGIN_TYPE
from lib.turn_lifecycle import LifecycleConflict, get_attempt, get_turn

from .generated_contract import OPENAPI_SCHEMAS
from .validation import _SCHEMA_HANDLE, decode

_BUDGET_PROPS = OPENAPI_SCHEMAS["UsageRecoveryBudget"]["properties"]
_ur, _enc = _rb.op("usage_recovery"), _rb.encode_for_validation


@dataclass(frozen=True)
class UsageRecoveryPlan:
    source: dict
    preview: dict
    config: dict
    objective: str = ""


def fresh_recovery_model_messages(messages: list[dict]) -> list[dict]:
    return _ur("fresh_recovery_model_messages", messages=messages, state_origin_type=STATE_ORIGIN_TYPE)


def _saved_request_input_tokens(projection: Mapping) -> int:
    from lib.cost import observed_usage_totals, split_input_tokens
    from lib.token_counter.evidence import validated_admitted_input_tokens
    largest = 0
    for row in projection.get("apiRounds") or ():
        if not isinstance(row, Mapping) or not isinstance(row.get("usage"), dict):
            continue
        usage = row["usage"]
        identity = usage.get("_request_identity")
        if isinstance(identity, Mapping):
            largest = max(largest, validated_admitted_input_tokens(identity.get("admitted_input_tokens")) or 0)
        if observed_usage_totals(usage)[1]:
            largest = max(largest, split_input_tokens(usage)[1])
    return largest


def _operations_confirmed(projection: Mapping, conversation_id: str) -> bool:
    scan = _ur("scan_operations_confirmed", projection=_enc(dict(projection)), schema_set_id=_SCHEMA_HANDLE.set_id())
    if scan["status"] != "needs_inspection":
        return scan["status"] == "confirmed"
    from .tool_effects import inspect_effect_rows
    return all(
        inspect_effect_rows(scan["effectRows"], conversation_id=conversation_id, operation_id=op_id, expected_scope="attempt")[0]
        in ("file_published", "file_not_published")
        for op_id in scan["pendingOperationIds"]
    )


def prepare_usage_recovery(conversation_id: str, turn_id: str, user_id: int) -> UsageRecoveryPlan:
    source = get_turn(conversation_id, turn_id, user_id=user_id)
    projection = source.get("projection") or {}
    attempt = get_attempt(source["currentAttemptId"], user_id=user_id, include_execution_config=True) if source.get("currentAttemptId") else {}
    enc_attempt = _enc(dict(attempt))
    base = _ur("prepare_recovery_base", source=_enc(dict(source)), attempt=enc_attempt, conversation_id=conversation_id, turn_id=turn_id, budget_props=_BUDGET_PROPS)
    forward, reason, required_input = base["forward"], base["preliminaryReason"], None
    if reason == "check_operations":
        if not _operations_confirmed(projection, conversation_id):
            reason = "operation_unconfirmed"
        else:
            from lib.token_counter import count_tokens
            from lib.turn_lifecycle import build_api_messages
            messages = build_api_messages(conversation_id, turn_id, {**forward, "excludeLast": False}, user_id=user_id, allow_model_replay=False)
            if not messages:
                reason = "configuration_unavailable"
            else:
                counted = count_tokens(fresh_recovery_model_messages(messages) + [{"role": "user", "content": base["continuationPrompt"]}], model=base["model"], mode="tiktoken")["tokens"]
                required_input = max(counted, _saved_request_input_tokens(projection))
    raw_cfg = attempt.get("config")
    preview = _ur(
        "finalize_recovery_preview", conversation_id=conversation_id, turn_id=turn_id,
        source_projection_revision=int(source["projectionRevision"]),
        config=_enc(dict(raw_cfg)) if isinstance(raw_cfg, Mapping) else {}, attempt=enc_attempt,
        budget_props=_BUDGET_PROPS, input_tokens=required_input, output_reserve=int(base["outputReserve"]),
        fallback_reason=reason, fallback_budget=base["budget"],
    )
    decode("ConversationUsageRecovery", preview)
    return UsageRecoveryPlan(source, preview, forward, base["objective"])


def confirmed_recovery(plan: UsageRecoveryPlan, body: Mapping, *, now: float) -> tuple[dict, dict]:
    decode("RecoverUsageRequest", body)
    res = _ur("build_confirmed_recovery", source=_enc(dict(plan.source)), preview=plan.preview,
              plan_config=plan.config, objective=plan.objective, body=dict(body), now=float(now))
    if not res["ok"]:
        raise LifecycleConflict(res["code"], res["message"], plan.source)
    return res["result"]["config"], res["result"]["projection"]
