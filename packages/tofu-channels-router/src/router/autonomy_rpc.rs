#![forbid(unsafe_code)]
//! JSON-RPC marshalling for the single-target directive gateway and the
//! three-tier autonomy gate (`router.directive.*`, `router.decision.*`,
//! `router.memo.*`) plus the physical kill-switch for the retired broadcast
//! primitive (`router.broadcast.*`).
//!
//! Responsibility: translate `serde_json` payloads at the RPC boundary into the
//! pure, deterministic functions in [`scoped_directive`] and [`decision_gate`],
//! and return both the transitioned state and the effects the caller must
//! persist/act on.
//!
//! Invariants: every timestamp comes from the caller (`now_ms`), maps are
//! ordered (`BTreeMap`), and no payload can resurrect multi-project fan-out or
//! worker mailbox injection.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use crate::error::RpcError;
use crate::router::decision_gate::{
    evaluate_decision_proposal, resolve_redline_by_owner, resolve_redline_by_owner_for,
    sweep_stale_and_expired_decisions, trigger_optimistic_memo_rework,
    trigger_optimistic_memo_rework_for, CallerRole, DecisionProposal, OptimisticDecisionMemo,
    ProjectLivenessContext, StoredRedlineDecision,
};
use crate::router::scoped_directive::{
    build_validated_scoped_directive, guard_legacy_broadcast_disabled, mark_directive_revoked,
    DirectiveOriginKind, EmitDirectiveInput, ScopedDirective,
};

fn bad(message: impl Into<String>) -> RpcError {
    RpcError::value(message)
}

fn required_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| bad(format!("missing string field {key}")))
}

fn required_i64(payload: &Value, key: &str) -> Result<i64, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| bad(format!("missing integer field {key}")))
}

fn string_list(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn string_set(payload: &Value, key: &str) -> BTreeSet<String> {
    string_list(payload, key).into_iter().collect()
}

fn from_value<T: serde::de::DeserializeOwned>(raw: &Value, what: &str) -> Result<T, RpcError> {
    serde_json::from_value(raw.clone()).map_err(|error| bad(format!("invalid {what}: {error}")))
}

/// Accept either the storage projection (object keyed by id) or an array of
/// records and return the canonical ordered map. The record's own id is
/// authoritative so a key/record mismatch can never fork one decision into two.
fn decisions_from_value(
    raw: Option<&Value>,
) -> Result<BTreeMap<String, StoredRedlineDecision>, RpcError> {
    let mut out = BTreeMap::new();
    match raw {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let record: StoredRedlineDecision = from_value(item, "redline decision")?;
                out.insert(record.decision_id.clone(), record);
            }
        }
        Some(Value::Object(map)) => {
            for value in map.values() {
                let record: StoredRedlineDecision = from_value(value, "redline decision")?;
                out.insert(record.decision_id.clone(), record);
            }
        }
        Some(_) => return Err(bad("decisions must be an object or array")),
    }
    Ok(out)
}

fn memos_from_value(
    raw: Option<&Value>,
) -> Result<BTreeMap<String, OptimisticDecisionMemo>, RpcError> {
    let mut out = BTreeMap::new();
    match raw {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let memo: OptimisticDecisionMemo = from_value(item, "optimistic memo")?;
                out.insert(memo.memo_id.clone(), memo);
            }
        }
        Some(Value::Object(map)) => {
            for value in map.values() {
                let memo: OptimisticDecisionMemo = from_value(value, "optimistic memo")?;
                out.insert(memo.memo_id.clone(), memo);
            }
        }
        Some(_) => return Err(bad("memos must be an object or array")),
    }
    Ok(out)
}

fn contexts_from_value(
    raw: Option<&Value>,
) -> Result<BTreeMap<String, ProjectLivenessContext>, RpcError> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(map)) = raw {
        for (project_path, value) in map {
            let current_dag_revision = value
                .get("current_dag_revision")
                .or_else(|| value.get("currentDagRevision"))
                .and_then(Value::as_u64)
                .ok_or_else(|| bad("project context requires current_dag_revision"))?;
            let context_sha256 = value
                .get("context_sha256")
                .or_else(|| value.get("contextSha256"))
                .and_then(Value::as_str)
                .ok_or_else(|| bad("project context requires context_sha256"))?;
            out.insert(
                project_path.clone(),
                ProjectLivenessContext {
                    current_dag_revision,
                    context_sha256: context_sha256.to_owned(),
                    revoked_current_directive: value
                        .get("revoked_current_directive")
                        .or_else(|| value.get("revokedCurrentDirective"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    terminal_node_ids: value
                        .get("terminal_node_ids")
                        .or_else(|| value.get("terminalNodeIds"))
                        .and_then(Value::as_array)
                        .map(|ids| {
                            ids.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default(),
                },
            );
        }
    }
    Ok(out)
}

fn parse_origin_kind(raw: &Value) -> Result<DirectiveOriginKind, RpcError> {
    let kind = raw
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("origin_kind requires a kind"))?;
    match kind {
        "global_router_triage" => Ok(DirectiveOriginKind::GlobalRouterTriage),
        "direct_project_chat" => Ok(DirectiveOriginKind::DirectProjectChat),
        "optimistic_memo_rework" => Ok(DirectiveOriginKind::OptimisticMemoRework {
            memo_id: raw
                .get("memo_id")
                .or_else(|| raw.get("memoId"))
                .and_then(Value::as_str)
                .ok_or_else(|| bad("optimistic_memo_rework requires memo_id"))?
                .to_owned(),
        }),
        other => Err(bad(format!("unknown origin_kind '{other}'"))),
    }
}

fn parse_caller_role(raw: &Value) -> Result<CallerRole, RpcError> {
    let role = raw
        .as_str()
        .ok_or_else(|| bad("caller_role must be a string"))?;
    match role {
        "global_router_l0" => Ok(CallerRole::GlobalRouterL0),
        "project_coordinator_l1" => Ok(CallerRole::ProjectCoordinatorL1),
        "task_worker_l2" => Ok(CallerRole::TaskWorkerL2),
        other => Err(bad(format!("unknown caller_role '{other}'"))),
    }
}

fn parse_proposal(raw: &Value) -> Result<DecisionProposal, RpcError> {
    let tier = raw
        .get("tier")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("proposal requires a tier"))?;
    let project_path = required_str(raw, "project_path")?.to_owned();
    match tier {
        "tier1_engineering" => Ok(DecisionProposal::Tier1Engineering {
            project_path,
            task_node_id: raw
                .get("task_node_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            chosen_solution: required_str(raw, "chosen_solution")?.to_owned(),
            rationale: required_str(raw, "rationale")?.to_owned(),
        }),
        "tier2_optimistic_default" => Ok(DecisionProposal::Tier2OptimisticDefault {
            project_path,
            dag_revision: raw
                .get("dag_revision")
                .and_then(Value::as_u64)
                .ok_or_else(|| bad("tier2 requires dag_revision"))?,
            task_node_id: required_str(raw, "task_node_id")?.to_owned(),
            title: required_str(raw, "title")?.to_owned(),
            applied_default_option: required_str(raw, "applied_default_option")?.to_owned(),
            alternative_options: from_value(
                raw.get("alternative_options").unwrap_or(&Value::Null),
                "alternative options",
            )?,
            rework_objective_template: required_str(raw, "rework_objective_template")?.to_owned(),
        }),
        "tier3_redline" => Ok(DecisionProposal::Tier3Redline {
            project_path,
            coordinator_conv_id: required_str(raw, "coordinator_conv_id")?.to_owned(),
            task_node_id: required_str(raw, "task_node_id")?.to_owned(),
            category: from_value(
                raw.get("category").unwrap_or(&Value::Null),
                "redline category",
            )?,
            redline_evidence: required_str(raw, "redline_evidence")?.to_owned(),
            question_title: required_str(raw, "question_title")?.to_owned(),
            options: from_value(raw.get("options").unwrap_or(&Value::Null), "options")?,
            ttl_ms: required_i64(raw, "ttl_ms")?,
            timeout_fallback: from_value(
                raw.get("timeout_fallback").unwrap_or(&Value::Null),
                "timeout fallback",
            )?,
            expected_dag_revision: raw
                .get("expected_dag_revision")
                .and_then(Value::as_u64)
                .ok_or_else(|| bad("tier3 requires expected_dag_revision"))?,
            context_sha256: required_str(raw, "context_sha256")?.to_owned(),
        }),
        other => Err(bad(format!("unknown decision tier '{other}'"))),
    }
}

fn parse_directive(raw: &Value) -> Result<ScopedDirective, RpcError> {
    from_value(raw, "scoped directive")
}

pub fn dispatch_directive(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
    match sub_op {
        "emit" => {
            let origin_raw = payload
                .get("origin_kind")
                .ok_or_else(|| bad("origin_kind is required"))?;
            let input = EmitDirectiveInput {
                owner_id: required_i64(payload, "owner_id")?,
                source_router_conv_id: required_str(payload, "source_router_conv_id")?.to_owned(),
                source_turn_id: required_str(payload, "source_turn_id")?.to_owned(),
                target_project_path: required_str(payload, "target_project_path")?.to_owned(),
                clean_objective: required_str(payload, "clean_objective")?.to_owned(),
                constraints: string_list(payload, "constraints"),
                origin_kind: parse_origin_kind(origin_raw)?,
                now_ms: required_i64(payload, "now_ms")?,
            };
            let bound = string_set(payload, "bound_project_paths");
            let reserved = string_set(payload, "reserved_system_paths");
            let (directive, receipt) = build_validated_scoped_directive(input, &bound, &reserved)
                .map_err(RpcError::value)?;
            Ok(json!({ "directive": directive, "receipt": receipt }))
        }
        "revoke" => {
            let mut directive = parse_directive(
                payload
                    .get("directive")
                    .ok_or_else(|| bad("directive is required"))?,
            )?;
            let reason = required_str(payload, "reason")?;
            let now_ms = required_i64(payload, "now_ms")?;
            let receipt =
                mark_directive_revoked(&mut directive, reason, now_ms).map_err(RpcError::value)?;
            Ok(json!({ "directive": directive, "receipt": receipt }))
        }
        other => Err(RpcError::unknown_op(format!("router.directive.{other}"))),
    }
}

pub fn dispatch_decision(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
    match sub_op {
        "evaluate" => {
            let owner_id = required_i64(payload, "owner_id")?;
            let caller_role =
                parse_caller_role(payload.get("caller_role").unwrap_or(&Value::Null))?;
            let proposal = parse_proposal(
                payload
                    .get("proposal")
                    .ok_or_else(|| bad("proposal is required"))?,
            )?;
            let now_ms = required_i64(payload, "now_ms")?;
            let mut decisions = decisions_from_value(payload.get("decisions"))?;
            let mut memos = memos_from_value(payload.get("memos"))?;
            let outcome = evaluate_decision_proposal(
                owner_id,
                caller_role,
                proposal,
                &mut decisions,
                &mut memos,
                now_ms,
            )
            .map_err(RpcError::value)?;
            Ok(json!({
                "outcome": outcome,
                "decisions": decisions,
                "memos": memos,
            }))
        }
        "resolve" => {
            let mut decisions = decisions_from_value(payload.get("decisions"))?;
            let decision_id = required_str(payload, "decision_id")?;
            let chosen_option_id = required_str(payload, "chosen_option_id")?;
            let now_ms = required_i64(payload, "now_ms")?;
            let decision =
                if let Some(owner_id) = payload.get("owner_id").and_then(Value::as_i64) {
                    resolve_redline_by_owner_for(
                        &mut decisions,
                        owner_id,
                        decision_id,
                        chosen_option_id,
                        now_ms,
                    )
                } else {
                    resolve_redline_by_owner(&mut decisions, decision_id, chosen_option_id, now_ms)
                }
                .map_err(RpcError::value)?;
            Ok(json!({ "decision": decision, "decisions": decisions }))
        }
        "sweep" => {
            let mut decisions = decisions_from_value(payload.get("decisions"))?;
            let contexts = contexts_from_value(payload.get("project_contexts"))?;
            let now_ms = required_i64(payload, "now_ms")?;
            let transitioned = sweep_stale_and_expired_decisions(&mut decisions, &contexts, now_ms);
            Ok(json!({ "transitioned": transitioned, "decisions": decisions }))
        }
        other => Err(RpcError::unknown_op(format!("router.decision.{other}"))),
    }
}

pub fn dispatch_memo(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
    match sub_op {
        "rework" => {
            let mut memos = memos_from_value(payload.get("memos"))?;
            let memo_id = required_str(payload, "memo_id")?;
            let chosen_option_id = required_str(payload, "chosen_option_id")?;
            let source_router_conv_id = required_str(payload, "source_router_conv_id")?.to_owned();
            let now_ms = required_i64(payload, "now_ms")?;
            let directive = if let Some(owner_id) = payload.get("owner_id").and_then(Value::as_i64)
            {
                trigger_optimistic_memo_rework_for(
                    &mut memos,
                    owner_id,
                    memo_id,
                    chosen_option_id,
                    source_router_conv_id,
                    now_ms,
                )
            } else {
                trigger_optimistic_memo_rework(
                    &mut memos,
                    memo_id,
                    chosen_option_id,
                    source_router_conv_id,
                    now_ms,
                )
            }
            .map_err(RpcError::value)?;
            Ok(json!({ "directive": directive, "memos": memos }))
        }
        other => Err(RpcError::unknown_op(format!("router.memo.{other}"))),
    }
}

/// The legacy multi-project/worker broadcast surface. Every call is refused by
/// the same hard gate the retired tool entry used, so no caller can reach the
/// old fan-out path through any spelling of the operation name.
pub fn dispatch_broadcast(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
    let targets: Vec<String> = match payload.get("targets") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        Some(Value::String(single)) => vec![single.clone()],
        _ => payload
            .get("target_project_path")
            .and_then(Value::as_str)
            .map(|s| vec![s.to_owned()])
            .unwrap_or_default(),
    };
    let include_workers = payload
        .get("include_workers")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let guard = guard_legacy_broadcast_disabled(&targets, include_workers);
    Err(RpcError::value(format!(
        "router.broadcast.{sub_op} is retired: {}",
        guard.expect_err("the legacy broadcast guard always refuses")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal() -> Value {
        json!({
            "tier": "tier3_redline",
            "project_path": "/workspace/p1",
            "coordinator_conv_id": "conv-c1",
            "task_node_id": "drop-col",
            "category": "destructive_data_delete",
            "redline_evidence": "DROP COLUMN legacy_blob (irreversible)",
            "question_title": "Drop legacy_blob column?",
            "options": [
                {"optionId": "keep", "label": "Keep column", "impactSummary": "Safe"},
                {"optionId": "drop", "label": "Drop column", "impactSummary": "Frees 8GB"}
            ],
            "ttl_ms": 600000,
            "timeout_fallback": {"mode": "skip_as_safe_noop", "fallback_note": "Kept intact"},
            "expected_dag_revision": 2,
            "context_sha256": "ctx-v2"
        })
    }

    #[test]
    fn evaluate_round_trips_state_through_rpc_json() {
        let evaluated = dispatch_decision(
            "evaluate",
            &json!({
                "owner_id": 1,
                "caller_role": "project_coordinator_l1",
                "proposal": proposal(),
                "decisions": {},
                "memos": {},
                "now_ms": 10_000
            }),
        )
        .unwrap();
        assert_eq!(
            evaluated["outcome"]["outcome"],
            json!("suspend_node_for_redline")
        );
        assert_eq!(evaluated["decisions"].as_object().unwrap().len(), 1);

        let decision_id = evaluated["outcome"]["decision_id"].as_str().unwrap();
        let resolved = dispatch_decision(
            "resolve",
            &json!({
                "decisions": evaluated["decisions"],
                "decision_id": decision_id,
                "chosen_option_id": "keep",
                "now_ms": 11_000
            }),
        )
        .unwrap();
        assert_eq!(
            resolved["decision"]["state"]["state"],
            json!("resolved_by_owner")
        );

        let swept = dispatch_decision(
            "sweep",
            &json!({
                "decisions": resolved["decisions"],
                "project_contexts": {},
                "now_ms": 20_000
            }),
        )
        .unwrap();
        assert_eq!(swept["transitioned"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn worker_cannot_open_a_human_question_through_the_rpc() {
        let error = dispatch_decision(
            "evaluate",
            &json!({
                "owner_id": 1,
                "caller_role": "task_worker_l2",
                "proposal": {
                    "tier": "tier1_engineering",
                    "project_path": "/workspace/p1",
                    "task_node_id": "n1",
                    "chosen_solution": "btree",
                    "rationale": "deterministic"
                },
                "now_ms": 5_000
            }),
        )
        .unwrap_err();
        assert!(error.message.contains("TaskWorkerL2 is forbidden"));
    }

    #[test]
    fn legacy_broadcast_surface_is_unreachable() {
        let error = dispatch_broadcast(
            "project_message",
            &json!({
                "targets": ["/workspace/p1", "/workspace/p2"],
                "include_workers": true,
                "now_ms": 1
            }),
        )
        .unwrap_err();
        assert!(error.message.contains("include_workers=true"));

        let error = dispatch_broadcast("send", &json!({ "targets": ["*"] })).unwrap_err();
        assert!(error.message.contains("Broadcast or wildcard target"));
    }

    #[test]
    fn directive_emit_and_revoke_are_single_target() {
        let emitted = dispatch_directive(
            "emit",
            &json!({
                "owner_id": 7,
                "source_router_conv_id": "conv-r0",
                "source_turn_id": "turn-1",
                "target_project_path": "/workspace/proj-alpha",
                "clean_objective": "Enlarge login primary CTA button",
                "constraints": ["Only touch frontend/src/auth"],
                "origin_kind": {"kind": "global_router_triage"},
                "bound_project_paths": ["/workspace/proj-alpha", "/workspace/proj-beta"],
                "reserved_system_paths": ["/workspace/_router_home"],
                "now_ms": 1000
            }),
        )
        .unwrap();
        assert_eq!(emitted["receipt"]["untouched_project_count"], json!(1));

        let revoked = dispatch_directive(
            "revoke",
            &json!({
                "directive": emitted["directive"],
                "reason": "owner changed their mind",
                "now_ms": 2000
            }),
        )
        .unwrap();
        assert_eq!(revoked["directive"]["revokedAtMs"], json!(2000));
    }
}
