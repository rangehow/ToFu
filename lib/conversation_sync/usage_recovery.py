"""User-confirmed forward recovery, never reconciliation of missing usage.

Message sanitization, budget sizing, receipt confirmation scanning, preview
building, and confirmation validation execute in `packages/tofu-conversation-sync`.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass

from lib.conversation_sync import _rust_bridge as _rb
from lib.llm.responses_state_origin import STATE_ORIGIN_TYPE
from lib.turn_lifecycle import LifecycleConflict, get_attempt, get_turn

from .generated_contract import OPENAPI_SCHEMAS
from .validation import _SCHEMA_HANDLE, decode

_BUDGET_PROPS = OPENAPI_SCHEMAS["UsageRecoveryBudget"]["properties"]


@dataclass(frozen=True)
class UsageRecoveryPlan:
    source: dict
    preview: dict
    config: dict
    objective: str = ""


def fresh_recovery_model_messages(messages: list[dict]) -> list[dict]:
    return _rb.call("usage_recovery", {
        "action": "fresh_recovery_model_messages",
        "messages": messages,
        "state_origin_type": STATE_ORIGIN_TYPE,
    })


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
            admitted = validated_admitted_input_tokens(identity.get("admitted_input_tokens"))
            largest = max(largest, admitted or 0)
        _, complete = observed_usage_totals(usage)
        if complete:
            largest = max(largest, split_input_tokens(usage)[1])
    return largest


def _operations_confirmed(projection: Mapping, conversation_id: str) -> bool:
    scan = _rb.call("usage_recovery", {
        "action": "scan_operations_confirmed",
        "projection": _rb.encode_for_validation(dict(projection)),
        "schema_set_id": _SCHEMA_HANDLE.set_id(),
    })
    if scan["status"] == "confirmed":
        return True
    if scan["status"] != "needs_inspection":
        return False
    from .tool_effects import inspect_effect_rows

    effect_rows = scan["effectRows"]
    for op_id in scan["pendingOperationIds"]:
        outcome, _ = inspect_effect_rows(
            effect_rows, conversation_id=conversation_id,
            operation_id=op_id, expected_scope="attempt",
        )
        if outcome not in ("file_published", "file_not_published"):
            return False
    return True


def prepare_usage_recovery(
    conversation_id: str, turn_id: str, user_id: int,
) -> UsageRecoveryPlan:
    source = get_turn(conversation_id, turn_id, user_id=user_id)
    projection = source.get("projection") or {}
    attempt_id = source.get("currentAttemptId")
    attempt = (
        get_attempt(attempt_id, user_id=user_id, include_execution_config=True)
        if attempt_id else {}
    )
    base = _rb.call("usage_recovery", {
        "action": "prepare_recovery_base",
        "source": _rb.encode_for_validation(dict(source)),
        "attempt": _rb.encode_for_validation(dict(attempt)),
        "conversation_id": conversation_id,
        "turn_id": turn_id,
        "budget_props": _BUDGET_PROPS,
    })
    forward = base["forward"]
    objective = base["objective"]
    budget = base["budget"]
    reason = base["preliminaryReason"]
    if reason == "check_operations":
        if not _operations_confirmed(projection, conversation_id):
            reason = "operation_unconfirmed"
        else:
            from lib.token_counter import count_tokens
            from lib.turn_lifecycle import build_api_messages

            messages = build_api_messages(
                conversation_id, turn_id, {**forward, "excludeLast": False},
                user_id=user_id, allow_model_replay=False,
            )
            if not messages:
                reason = "configuration_unavailable"
            else:
                counted = count_tokens(
                    fresh_recovery_model_messages(messages)
                    + [{"role": "user", "content": base["continuationPrompt"]}],
                    model=base["model"], mode="tiktoken",
                )["tokens"]
                required_input = max(counted, _saved_request_input_tokens(projection))
                raw_cfg = attempt.get("config")
                budget = _rb.call("usage_recovery", {
                    "action": "compute_budget",
                    "config": _rb.encode_for_validation(dict(raw_cfg)) if isinstance(raw_cfg, Mapping) else {},
                    "attempt": _rb.encode_for_validation(dict(attempt)),
                    "budget_props": _BUDGET_PROPS,
                    "input_tokens": required_input,
                })
                reason = (
                    "budget_insufficient"
                    if budget["maxTokens"] < required_input + int(base["outputReserve"])
                    else "ready"
                )
    preview = _rb.call("usage_recovery", {
        "action": "build_recovery_preview",
        "conversation_id": conversation_id,
        "turn_id": turn_id,
        "source_projection_revision": int(source["projectionRevision"]),
        "reason": reason,
        "budget": budget,
    })
    decode("ConversationUsageRecovery", preview)
    return UsageRecoveryPlan(source, preview, forward, objective)


def confirmed_recovery(
    plan: UsageRecoveryPlan, body: Mapping, *, now: float,
) -> tuple[dict, dict]:
    decode("RecoverUsageRequest", body)
    res = _rb.call("usage_recovery", {
        "action": "build_confirmed_recovery",
        "source": _rb.encode_for_validation(dict(plan.source)),
        "preview": plan.preview,
        "plan_config": plan.config,
        "objective": plan.objective,
        "body": dict(body),
        "now": float(now),
    })
    if not res["ok"]:
        raise LifecycleConflict(res["code"], res["message"], plan.source)
    return res["result"]["config"], res["result"]["projection"]
