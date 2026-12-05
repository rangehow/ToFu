//! Stateful JSON-lines RPC dispatcher for `tofu-conversation-sync-cli` and
//! embedded pure-Rust callers.

use std::collections::{BTreeSet, HashMap};

use base64::Engine;
use serde_json::{json, Map, Value};

use crate::{
    attempt_identity, broker_state, command_policy, decode_cursor, decode_sequence_hint,
    derived_rows, dispatch_contract, encode_cursor, encode_sequence_hint, execution_identity,
    is_lineage_value, resume_plan, schema_validation, scope_fingerprint, settings_policy,
    snapshot_admission, stream_start_cursor, sync_protocol, tool_results, turn_image,
    usage_recovery, worker_control, worker_recovery, workspace, Position,
};

#[derive(Default)]
pub struct RpcState {
    next_id: u64,
    schema_sets: HashMap<u64, schema_validation::CompiledSchemaSet>,
    admissions: HashMap<u64, snapshot_admission::SnapshotAdmissionRegistry>,
    trackers: HashMap<u64, broker_state::OwnerGenerationTracker>,
    brokers: HashMap<u64, broker_state::BrokerState>,
    contracts: HashMap<u64, execution_identity::IdentityContract>,
}

fn req_str<'a>(p: &'a Map<String, Value>, k: &str) -> Result<&'a str, String> {
    p.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string field {k}"))
}

fn req_i64(p: &Map<String, Value>, k: &str) -> Result<i64, String> {
    p.get(k)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("missing integer field {k}"))
}

fn req_u64(p: &Map<String, Value>, k: &str) -> Result<u64, String> {
    p.get(k)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing unsigned integer field {k}"))
}

fn req_obj<'a>(p: &'a Map<String, Value>, k: &str) -> Result<&'a Map<String, Value>, String> {
    p.get(k)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("missing object field {k}"))
}

fn str_set(p: &Map<String, Value>, k: &str) -> BTreeSet<String> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn str_vec(p: &Map<String, Value>, k: &str) -> Vec<String> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn u64_vec(p: &Map<String, Value>, k: &str) -> Vec<u64> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default()
}

fn usize_vec(p: &Map<String, Value>, k: &str) -> Vec<usize> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .map(|v| v as usize)
                .collect()
        })
        .unwrap_or_default()
}

fn i64_vec(p: &Map<String, Value>, k: &str) -> Vec<i64> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn bool_vec(p: &Map<String, Value>, k: &str) -> Vec<bool> {
    p.get(k)
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_bool).collect())
        .unwrap_or_default()
}

fn parse_position(v: &Value) -> Result<Position, String> {
    let o = v
        .as_object()
        .ok_or_else(|| "position must be an object".to_owned())?;
    Ok(Position {
        sequence: o.get("sequence").and_then(Value::as_i64).unwrap_or(0),
        epoch: o
            .get("epoch")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        digest: o
            .get("digest")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    })
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn dispatch_op(&mut self, op: &str, payload: &Value) -> Result<Value, String> {
        let p = payload
            .as_object()
            .ok_or_else(|| "payload must be a JSON object".to_owned())?;
        let action = p.get("action").and_then(Value::as_str).unwrap_or("");
        match op {
            "cursor" => self.op_cursor(action, p),
            "turn_image" => self.op_turn_image(action, p),
            "attempt_identity" => self.op_attempt_identity(action, p),
            "worker_control" => self.op_worker_control(action, p),
            "derived_rows" => self.op_derived_rows(action, p),
            "settings_policy" => self.op_settings_policy(action, p),
            "execution_identity" => self.op_execution_identity(action, p),
            "schema" => self.op_schema(action, p),
            "tool_results" => self.op_tool_results(action, p),
            "sync_protocol" => self.op_sync_protocol(action, p),
            "snapshot_admission" => self.op_snapshot_admission(action, p),
            "broker" => self.op_broker(action, p),
            "workspace" => self.op_workspace(action, p),
            "dispatch_contract" => self.op_dispatch_contract(action, p),
            "resume_plan" => self.op_resume_plan(action, p),
            "usage_recovery" => self.op_usage_recovery(action, p),
            "worker_recovery" => self.op_worker_recovery(action, p),
            "command_policy" => self.op_command_policy(action, p),
            _ => Err(format!("unknown operation: {op}")),
        }
    }

    fn op_cursor(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "is_lineage_value" => {
                let ok = p
                    .get("value")
                    .and_then(Value::as_str)
                    .is_some_and(is_lineage_value);
                Ok(Value::Bool(ok))
            }
            "scope_fingerprint" => Ok(Value::String(scope_fingerprint(
                req_str(p, "conversation_id")?,
                req_str(p, "user_id")?,
            ))),
            "encode_cursor" => {
                let pos = Position {
                    sequence: req_i64(p, "sequence")?,
                    epoch: p
                        .get("epoch")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    digest: p
                        .get("digest")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                };
                encode_cursor(req_str(p, "conversation_id")?, req_str(p, "user_id")?, &pos)
                    .map(Value::String)
            }
            "decode_cursor" => {
                let cursor = p.get("cursor").and_then(Value::as_str);
                let pos = decode_cursor(
                    req_str(p, "conversation_id")?,
                    req_str(p, "user_id")?,
                    cursor,
                )?;
                Ok(json!([pos.sequence, pos.epoch, pos.digest]))
            }
            "encode_sequence_hint" => encode_sequence_hint(
                req_str(p, "conversation_id")?,
                req_str(p, "user_id")?,
                req_i64(p, "sequence")?,
            )
            .map(Value::String),
            "stream_start_cursor" => Ok(Value::String(stream_start_cursor(
                req_str(p, "conversation_id")?,
                req_str(p, "user_id")?,
            ))),
            "decode_sequence_hint" => {
                let hint = p.get("hint").and_then(Value::as_str);
                decode_sequence_hint(req_str(p, "conversation_id")?, req_str(p, "user_id")?, hint)
                    .map(Value::from)
            }
            _ => Err(format!("unknown cursor action: {action}")),
        }
    }

    fn op_turn_image(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "decode_stored_turn_image" => {
                let value = p.get("value").and_then(Value::as_str).unwrap_or("");
                match turn_image::decode_stored_turn_image(value) {
                    Ok(img) => {
                        let content_b64 =
                            base64::engine::general_purpose::STANDARD.encode(&img.content);
                        Ok(json!({
                            "content_b64": content_b64,
                            "media_type": img.media_type,
                            "digest": img.digest,
                        }))
                    }
                    Err(e) => Err(e.message().to_owned()),
                }
            }
            "turn_image_owner_scope" => turn_image::turn_image_owner_scope(
                req_i64(p, "user_id")?,
                req_str(p, "conversation_id")?,
            )
            .map(Value::String),
            "validate_request" => {
                turn_image::validate_turn_image_request_value(
                    p.get("conversation_id").unwrap_or(&Value::Null),
                    p.get("turn_id").unwrap_or(&Value::Null),
                    p.get("user_id").unwrap_or(&Value::Null),
                    p.get("projection_revision").unwrap_or(&Value::Null),
                    p.get("image_index").unwrap_or(&Value::Null),
                    req_i64(p, "max_turn_images")?,
                )?;
                Ok(Value::Bool(true))
            }
            _ => Err(format!("unknown turn_image action: {action}")),
        }
    }

    fn op_attempt_identity(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "is_conversation_attempt" => {
                Ok(Value::Bool(attempt_identity::is_conversation_attempt(
                    p.get("turn_id").and_then(Value::as_str),
                    p.get("attempt_id").and_then(Value::as_str),
                    p.get("inline_messages")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    p.get("virtual_user_subtask")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )))
            }
            "persisted_result_is_conversation_attempt" => Ok(Value::Bool(
                attempt_identity::persisted_result_is_conversation_attempt(
                    p.get("turn_id").and_then(Value::as_str),
                    p.get("attempt_id").and_then(Value::as_str),
                ),
            )),
            _ => Err(format!("unknown attempt_identity action: {action}")),
        }
    }

    fn op_worker_control(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "encode_cancellation" => Ok(Value::String(worker_control::encode_cancellation(
                p.get("reason").and_then(Value::as_str).unwrap_or(""),
                p.get("detail").and_then(Value::as_str).unwrap_or(""),
            ))),
            "decode_cancellation" => {
                let (reason, detail) = worker_control::decode_cancellation(req_str(p, "value")?)?;
                Ok(json!([reason, detail]))
            }
            _ => Err(format!("unknown worker_control action: {action}")),
        }
    }

    fn op_derived_rows(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "plan" => {
                let input_ids = u64_vec(p, "input_ids");
                let prev_input_ids = p
                    .get("prev_input_ids")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).collect::<Vec<_>>());
                let prev_live = usize_vec(p, "prev_live");
                let prev_distinct = p
                    .get("prev_distinct")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let plan = derived_rows::plan_derive_rows(
                    &input_ids,
                    prev_input_ids.as_deref(),
                    &prev_live,
                    prev_distinct,
                );
                Ok(json!({
                    "mode": plan.mode.as_str(),
                    "offset": plan.offset,
                    "kept": plan.kept,
                    "removed_output_indices": plan.removed_output_indices,
                    "positions": plan.positions,
                }))
            }
            "fold" => {
                let folded = derived_rows::fold_derived_rows(
                    &usize_vec(p, "positions"),
                    &u64_vec(p, "output_ids"),
                    &bool_vec(p, "input_settled"),
                    &bool_vec(p, "output_settled"),
                    &i64_vec(p, "output_bytes"),
                    &u64_vec(p, "removed_output_ids"),
                    &i64_vec(p, "removed_output_bytes"),
                    &u64_vec(p, "initial_shared"),
                    p.get("initial_charge").and_then(Value::as_i64).unwrap_or(0),
                    p.get("initial_distinct")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                )?;
                Ok(json!({
                    "live": folded.live,
                    "shared": folded.shared,
                    "charge": folded.charge,
                    "distinct": folded.distinct,
                    "weighed_positions": folded.weighed_positions,
                }))
            }
            _ => Err(format!("unknown derived_rows action: {action}")),
        }
    }

    fn op_settings_policy(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        let private = str_set(p, "private_keys");
        match action {
            "public_conversation_settings" => {
                let settings = req_obj(p, "settings")?;
                Ok(Value::Object(
                    settings_policy::public_conversation_settings(settings, &private),
                ))
            }
            "public_conversation_defaults" => {
                let defaults = p.get("defaults").and_then(Value::as_object);
                Ok(Value::Object(
                    settings_policy::public_conversation_defaults(defaults, &private),
                ))
            }
            _ => Err(format!("unknown settings_policy action: {action}")),
        }
    }

    fn op_execution_identity(
        &mut self,
        action: &str,
        p: &Map<String, Value>,
    ) -> Result<Value, String> {
        match action {
            "register_contract" => {
                let contract = execution_identity::IdentityContract::from_value(
                    p.get("contract")
                        .ok_or_else(|| "missing contract".to_owned())?,
                )?;
                let id = self.alloc_id();
                self.contracts.insert(id, contract);
                Ok(Value::from(id))
            }
            "load_contract" => {
                let (contract, meta) = execution_identity::IdentityContract::load_from_repo_root(
                    req_str(p, "repo_root")?,
                )?;
                let id = self.alloc_id();
                self.contracts.insert(id, contract);
                Ok(json!({"id": id, "meta": meta}))
            }
            "public_execution_fields" => {
                let value = req_obj(p, "value")?;
                let reserved = str_set(p, "reserved_keys");
                Ok(Value::Object(execution_identity::public_execution_fields(
                    value, &reserved,
                )))
            }
            "bind_accepted_capabilities" => {
                let config = p.get("config").unwrap_or(&Value::Null);
                let envelope_key = req_str(p, "envelope_key")?;
                let binding_field = req_str(p, "binding_field")?;
                let binding_fields = str_vec(p, "binding_fields");
                let identities = p
                    .get("identities")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let (result, changed) = execution_identity::bind_accepted_capabilities(
                    config,
                    envelope_key,
                    binding_field,
                    &binding_fields,
                    &identities,
                );
                Ok(json!({"config": result, "changed": changed}))
            }
            "capability_applicable" => Ok(Value::Bool(execution_identity::capability_applicable(
                req_str(p, "capability")?,
                req_obj(p, "config")?,
            ))),
            "capture" => {
                let cid = req_u64(p, "contract_id")?;
                let contract = self
                    .contracts
                    .get(&cid)
                    .ok_or_else(|| "unknown contract_id".to_owned())?;
                let out = execution_identity::capture_execution_identity(
                    contract,
                    req_obj(p, "config")?,
                    req_i64(p, "owner")?,
                    req_str(p, "principal_kind")?,
                    req_str(p, "subject_id")?,
                    p.get("tenant_id").and_then(Value::as_str),
                    &str_vec(p, "principal_scopes"),
                    if p.get("issue_capabilities").and_then(Value::as_bool) == Some(true) {
                        execution_identity::CapabilityIssuance::Applicable
                    } else {
                        execution_identity::CapabilityIssuance::None
                    },
                )?;
                Ok(Value::Object(out))
            }
            "validate_restore" => {
                let cid = req_u64(p, "contract_id")?;
                let contract = self
                    .contracts
                    .get(&cid)
                    .ok_or_else(|| "unknown contract_id".to_owned())?;
                execution_identity::validate_restore_execution_identity(
                    contract,
                    req_obj(p, "config")?,
                    req_i64(p, "owner")?,
                )
            }
            "validate_durable_detect" => {
                let cid = req_u64(p, "contract_id")?;
                let contract = self
                    .contracts
                    .get(&cid)
                    .ok_or_else(|| "unknown contract_id".to_owned())?;
                execution_identity::validate_durable_detect_records(
                    contract,
                    req_obj(p, "attempt")?,
                    req_obj(p, "turn")?,
                    req_str(p, "conversation_id")?,
                    req_str(p, "turn_id")?,
                    req_str(p, "attempt_id")?,
                    p.get("running_task_id").and_then(Value::as_str),
                )?;
                Ok(Value::Bool(true))
            }
            "validate_detect_worker_job" => {
                let cid = req_u64(p, "contract_id")?;
                let contract = self
                    .contracts
                    .get(&cid)
                    .ok_or_else(|| "unknown contract_id".to_owned())?;
                execution_identity::validate_detect_worker_job(
                    contract,
                    req_obj(p, "attempt")?,
                    p.get("job").and_then(Value::as_object),
                    p.get("principal_tenant_id")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                )
            }
            "validate_detect_claim_state" => {
                execution_identity::validate_detect_claim_state(
                    p.get("state").and_then(Value::as_object),
                )?;
                Ok(Value::Bool(true))
            }
            "extract_manual_detect_binding" => {
                let cid = req_u64(p, "contract_id")?;
                let contract = self
                    .contracts
                    .get(&cid)
                    .ok_or_else(|| "unknown contract_id".to_owned())?;
                match execution_identity::extract_manual_detect_binding(
                    contract,
                    req_obj(p, "config")?,
                    req_str(p, "conversation_id")?,
                )? {
                    None => Ok(Value::Null),
                    Some((c, t, a)) => Ok(json!([c, t, a])),
                }
            }
            "has_antigravity_admission" => {
                let cid = req_u64(p, "contract_id")?;
                let contract = self
                    .contracts
                    .get(&cid)
                    .ok_or_else(|| "unknown contract_id".to_owned())?;
                let ok = execution_identity::has_external_runtime_antigravity_admission(
                    contract,
                    req_obj(p, "config")?,
                    req_i64(p, "owner")?,
                    p.get("expected_principal").unwrap_or(&Value::Null),
                    p.get("conversation_id")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                );
                Ok(Value::Bool(ok))
            }
            _ => Err(format!("unknown execution_identity action: {action}")),
        }
    }

    fn op_schema(&mut self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "register" => {
                let schemas = req_obj(p, "schemas")?;
                let compiled = schema_validation::CompiledSchemaSet::compile(schemas);
                let id = self.alloc_id();
                self.schema_sets.insert(id, compiled);
                Ok(Value::from(id))
            }
            "check" => {
                let set_id = req_u64(p, "set_id")?;
                let set = self
                    .schema_sets
                    .get(&set_id)
                    .ok_or_else(|| "unknown schema set_id".to_owned())?;
                let ok = set.check(
                    req_str(p, "schema_name")?,
                    p.get("value").unwrap_or(&Value::Null),
                )?;
                Ok(Value::Bool(ok))
            }
            "validate" => {
                let set_id = req_u64(p, "set_id")?;
                let set = self
                    .schema_sets
                    .get(&set_id)
                    .ok_or_else(|| "unknown schema set_id".to_owned())?;
                let errors = set.validate(
                    req_str(p, "schema_name")?,
                    p.get("value").unwrap_or(&Value::Null),
                    p.get("path").and_then(Value::as_str).unwrap_or("$"),
                )?;
                Ok(json!(errors))
            }
            "validate_inline" => {
                let set_id = req_u64(p, "set_id")?;
                let set = self
                    .schema_sets
                    .get(&set_id)
                    .ok_or_else(|| "unknown schema set_id".to_owned())?;
                let errors = set.validate_inline(
                    p.get("schema").unwrap_or(&Value::Null),
                    p.get("value").unwrap_or(&Value::Null),
                    p.get("path").and_then(Value::as_str).unwrap_or("$"),
                );
                Ok(json!(errors))
            }
            "decode" => {
                let set_id = req_u64(p, "set_id")?;
                let set = self
                    .schema_sets
                    .get(&set_id)
                    .ok_or_else(|| "unknown schema set_id".to_owned())?;
                match set.decode(
                    req_str(p, "schema_name")?,
                    p.get("value").unwrap_or(&Value::Null),
                ) {
                    Ok(()) => Ok(json!({"valid": true, "violations": []})),
                    Err(violations) => Ok(json!({"valid": false, "violations": violations})),
                }
            }
            "json_values_equal" => Ok(Value::Bool(schema_validation::json_values_equal(
                p.get("left").unwrap_or(&Value::Null),
                p.get("right").unwrap_or(&Value::Null),
            ))),
            _ => Err(format!("unknown schema action: {action}")),
        }
    }

    fn op_tool_results(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "turns_with_lazy_tool_results" => Ok(tool_results::turns_with_lazy_tool_results(
                p.get("turns").unwrap_or(&Value::Null),
                req_str(p, "conversation_id")?,
                p.get("owner_scope").and_then(Value::as_str).unwrap_or(""),
            )),
            "tool_result_from_turn" => {
                let res = if let Some(ri) = p.get("round_index") {
                    tool_results::tool_result_from_turn_value(
                        p.get("turn").unwrap_or(&Value::Null),
                        req_str(p, "conversation_id")?,
                        req_str(p, "turn_id")?,
                        ri,
                        req_i64(p, "projection_revision")?,
                    )
                } else {
                    tool_results::tool_result_from_turn_value(
                        p.get("turn").unwrap_or(&Value::Null),
                        req_str(p, "conversation_id")?,
                        req_str(p, "turn_id")?,
                        &Value::Null,
                        req_i64(p, "projection_revision")?,
                    )
                };
                match res {
                    Ok(v) => Ok(json!({"status": "ok", "result": v})),
                    Err(tool_results::ToolResultError::Stale(rev)) => {
                        Ok(json!({"status": "stale", "currentRevision": rev}))
                    }
                    Err(tool_results::ToolResultError::NotFound) => {
                        Ok(json!({"status": "not_found"}))
                    }
                }
            }
            "plan_effect_row_inspection" => {
                let set = p
                    .get("schema_set_id")
                    .and_then(Value::as_u64)
                    .and_then(|id| self.schema_sets.get(&id));
                Ok(tool_results::plan_effect_row_inspection(
                    p.get("rows").unwrap_or(&Value::Null),
                    req_str(p, "operation_id")?,
                    req_str(p, "expected_scope")?,
                    p.get("expected_task_id").and_then(Value::as_str),
                    set,
                ))
            }
            _ => Err(format!("unknown tool_results action: {action}")),
        }
    }

    fn op_sync_protocol(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "validate_snapshot_params" => {
                sync_protocol::validate_snapshot_params(
                    req_str(p, "segment_payload")?,
                    req_str(p, "tool_payload")?,
                    req_str(p, "provider_replay_payload")?,
                    p.get("turn_limit").and_then(Value::as_i64),
                )?;
                Ok(Value::Bool(true))
            }
            "validate_turn_page_params" => {
                sync_protocol::validate_turn_page_params(
                    req_str(p, "segment_payload")?,
                    req_str(p, "tool_payload")?,
                    req_str(p, "provider_replay_payload")?,
                )?;
                Ok(Value::Bool(true))
            }
            "require_provider_replay_payload" => {
                sync_protocol::require_provider_replay_payload(
                    req_str(p, "value")?,
                    p.get("segment_payload").and_then(Value::as_str),
                )?;
                Ok(Value::Bool(true))
            }
            "without_diagnostic_body" => Ok(sync_protocol::without_diagnostic_body(
                p.get("change").unwrap_or(&Value::Null),
                p.get("evidence_ref_key")
                    .and_then(Value::as_str)
                    .unwrap_or(sync_protocol::ATTEMPT_EVIDENCE_REFERENCE_KEY),
            )),
            "backfill_legacy_observation_attempt_ids" => {
                Ok(sync_protocol::backfill_legacy_observation_attempt_ids(
                    p.get("turn").unwrap_or(&Value::Null),
                ))
            }
            "drop_legacy_last_round_usage_attribution" => {
                Ok(sync_protocol::drop_legacy_last_round_usage_attribution(
                    p.get("turn").unwrap_or(&Value::Null),
                ))
            }
            "adapt_turn_read" => Ok(sync_protocol::adapt_turn_read(
                p.get("turn").unwrap_or(&Value::Null),
            )),
            "assemble_snapshot_envelope" => {
                let lineage = sync_protocol::LineageFields::from_value(
                    p.get("lineage").unwrap_or(&Value::Null),
                )?;
                sync_protocol::assemble_snapshot_envelope(
                    req_obj(p, "stored")?,
                    req_str(p, "conversation_id")?,
                    req_i64(p, "user_id")?,
                    req_str(p, "server_boot_id")?,
                    req_i64(p, "heartbeat_interval_ms")?,
                    p.get("include_artifact_hint")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    &str_set(p, "private_setting_keys"),
                    &lineage,
                )
            }
            "assemble_turn_page_envelope" => {
                let lineage = sync_protocol::LineageFields::from_value(
                    p.get("lineage").unwrap_or(&Value::Null),
                )?;
                let pos = match p.get("position").filter(|v| !v.is_null()) {
                    Some(v) => Some(parse_position(v)?),
                    None => None,
                };
                match sync_protocol::assemble_turn_page_envelope(
                    req_obj(p, "stored")?,
                    req_str(p, "conversation_id")?,
                    req_i64(p, "user_id")?,
                    req_str(p, "lane_id")?,
                    pos.as_ref(),
                    &lineage,
                ) {
                    Ok(v) => Ok(json!({"status": "ok", "response": v})),
                    Err((kind, msg)) => Ok(json!({"status": kind, "message": msg})),
                }
            }
            "process_changes_page" => {
                let lineage = sync_protocol::LineageFields::from_value(
                    p.get("lineage").unwrap_or(&Value::Null),
                )?;
                let after = parse_position(p.get("after").unwrap_or(&Value::Null))?;
                sync_protocol::process_changes_page(
                    req_obj(p, "stored")?,
                    req_str(p, "conversation_id")?,
                    req_i64(p, "user_id")?,
                    &after,
                    req_str(p, "diagnostic_payload")?,
                    p.get("evidence_ref_key")
                        .and_then(Value::as_str)
                        .unwrap_or(sync_protocol::ATTEMPT_EVIDENCE_REFERENCE_KEY),
                    &lineage,
                )
            }
            "build_reset_required_frame" => Ok(sync_protocol::build_reset_required_frame(
                req_str(p, "conversation_id")?,
                req_str(p, "cursor")?,
                req_str(p, "reason")?,
            )),
            "build_heartbeat_frame" => Ok(sync_protocol::build_heartbeat_frame(
                req_str(p, "conversation_id")?,
                req_str(p, "cursor")?,
                req_str(p, "server_boot_id")?,
                p.get("degraded").and_then(Value::as_bool).unwrap_or(false),
                p.get("push_withheld")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )),
            "prepare_turn_read_envelope" => Ok(sync_protocol::prepare_turn_read_envelope(req_obj(
                p, "stored",
            )?)),
            "build_tool_effect_inspection_envelope" => {
                Ok(sync_protocol::build_tool_effect_inspection_envelope(
                    req_str(p, "conversation_id")?,
                    req_str(p, "turn_id")?,
                    req_str(p, "operation_id")?,
                    req_str(p, "outcome")?,
                    req_str(p, "reason")?,
                ))
            }
            "plan_snapshot_read" => sync_protocol::plan_snapshot_read(
                req_str(p, "segment_payload")?,
                req_str(p, "tool_payload")?,
                req_str(p, "provider_replay_payload")?,
                p.get("turn_limit").and_then(Value::as_i64),
                p.get("owner_cache_scope").and_then(Value::as_str),
            ),
            "decide_head_read_retry" => Ok(sync_protocol::decide_head_read_retry(
                req_obj(p, "stored")?,
                req_i64(p, "expected_sync_sequence")?,
                p.get("has_position")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("is_round_directory")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("attempt_index").and_then(Value::as_u64).unwrap_or(0) as usize,
                p.get("max_attempts").and_then(Value::as_u64).unwrap_or(4) as usize,
            )),
            "validate_snapshot_view_request" => {
                Ok(Value::Bool(sync_protocol::validate_snapshot_view_request(
                    req_str(p, "name")?,
                    p.get("has_projector")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    p.get("has_kwargs")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )?))
            }
            "validate_changes_params" => {
                sync_protocol::validate_changes_params(
                    req_str(p, "diagnostic_payload")?,
                    req_str(p, "provider_replay_payload")?,
                )?;
                Ok(Value::Bool(true))
            }
            _ => Err(format!("unknown sync_protocol action: {action}")),
        }
    }

    fn op_snapshot_admission(
        &mut self,
        action: &str,
        p: &Map<String, Value>,
    ) -> Result<Value, String> {
        match action {
            "create" => {
                let max_active = req_i64(p, "max_active")?.max(1) as usize;
                let reg = snapshot_admission::SnapshotAdmissionRegistry::new(max_active);
                let resolved_max = reg.max_active();
                let id = self.alloc_id();
                self.admissions.insert(id, reg);
                Ok(json!({"id": id, "maxActive": resolved_max}))
            }
            "identity_digest" => Ok(Value::String(
                snapshot_admission::SnapshotAdmissionRegistry::identity_hex(
                    req_i64(p, "user_id")?,
                    req_str(p, "conversation_id")?,
                    req_str(p, "page_id")?,
                    req_str(p, "representation")?,
                ),
            )),
            "enter" => {
                let id = req_u64(p, "id")?;
                let reg = self
                    .admissions
                    .get_mut(&id)
                    .ok_or_else(|| "unknown snapshot_admission id".to_owned())?;
                let d = reg.enter(
                    req_i64(p, "user_id")?,
                    req_str(p, "conversation_id")?,
                    req_str(p, "page_id")?,
                    req_str(p, "representation")?,
                );
                Ok(json!({
                    "allowed": d.allowed,
                    "reason": d.reason,
                    "lease": d.lease.map(|l| json!({"identityHex": l.identity_hex, "generation": l.generation})),
                    "shouldLog": d.should_log,
                    "rejectionCount": d.rejection_count,
                    "activeCount": d.active_count,
                }))
            }
            "release" => {
                let id = req_u64(p, "id")?;
                if let Some(reg) = self.admissions.get_mut(&id) {
                    reg.release(req_str(p, "identity_hex")?, req_u64(p, "generation")?);
                }
                Ok(Value::Bool(true))
            }
            "active_count" => {
                let id = req_u64(p, "id")?;
                let reg = self
                    .admissions
                    .get(&id)
                    .ok_or_else(|| "unknown snapshot_admission id".to_owned())?;
                Ok(Value::from(reg.active_count() as u64))
            }
            "snapshot" => {
                let id = req_u64(p, "id")?;
                let reg = self
                    .admissions
                    .get(&id)
                    .ok_or_else(|| "unknown snapshot_admission id".to_owned())?;
                Ok(reg.snapshot())
            }
            _ => Err(format!("unknown snapshot_admission action: {action}")),
        }
    }

    fn op_broker(&mut self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "create_tracker" => {
                let cap = req_i64(p, "capacity")?.max(1) as usize;
                let t = broker_state::OwnerGenerationTracker::new(cap);
                let resolved = t.capacity();
                let id = self.alloc_id();
                self.trackers.insert(id, t);
                Ok(json!({"id": id, "capacity": resolved}))
            }
            "register" => {
                let id = req_u64(p, "id")?;
                let t = self
                    .trackers
                    .get_mut(&id)
                    .ok_or_else(|| "unknown tracker id".to_owned())?;
                let (stale, superseded) = t.register(
                    req_str(p, "principal_key")?,
                    req_str(p, "conversation_id")?,
                    p.get("stream_client_id")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    req_i64(p, "stream_generation")?,
                    req_u64(p, "subscription_id")?,
                );
                Ok(json!({"stale": stale, "superseded": superseded}))
            }
            "unregister" => {
                let id = req_u64(p, "id")?;
                if let Some(t) = self.trackers.get_mut(&id) {
                    t.unregister(
                        req_str(p, "principal_key")?,
                        req_str(p, "conversation_id")?,
                        p.get("stream_client_id")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        req_u64(p, "subscription_id")?,
                    );
                }
                Ok(Value::Bool(true))
            }
            "history_len" => {
                let id = req_u64(p, "id")?;
                let t = self
                    .trackers
                    .get(&id)
                    .ok_or_else(|| "unknown tracker id".to_owned())?;
                Ok(Value::from(t.history_len() as u64))
            }
            "coalesce_committed_events" => {
                let carriers = p
                    .get("carriers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                Ok(Value::Array(broker_state::coalesce_committed_events(
                    &carriers,
                )))
            }
            "parse_delivery_frame" => {
                match broker_state::parse_delivery_frame(req_obj(p, "frame")?) {
                    Ok(None) => Ok(json!({"status": "ignore"})),
                    Ok(Some((uid, cid, seq))) => Ok(json!({
                        "status": "wake",
                        "userId": uid,
                        "conversationId": cid,
                        "sequence": seq,
                    })),
                    Err(_) => Ok(json!({"status": "invalid_cursor"})),
                }
            }
            "validate_watch_response" => {
                broker_state::validate_watch_response(
                    p.get("response").unwrap_or(&Value::Null),
                    req_str(p, "expected_format")?,
                )?;
                Ok(Value::Bool(true))
            }
            "observe_watch_cursor" => Ok(broker_state::observe_watch_cursor(
                p.get("cursor").filter(|v| !v.is_null()),
                p.get("response").unwrap_or(&Value::Null),
            )),
            "pending_abort_key" => Ok(Value::String(broker_state::pending_abort_key(
                req_str(p, "conversation_id")?,
                req_i64(p, "owner")?,
            ))),
            "validate_pending_abort_record" => broker_state::validate_pending_abort_record(
                p.get("row").unwrap_or(&Value::Null),
                req_i64(p, "owner")?,
                req_str(p, "conversation_id")?,
            )
            .map(Value::from),
            "pending_abort_is_active" => Ok(Value::Bool(broker_state::pending_abort_is_active(
                p.get("occurred_at").and_then(Value::as_f64).unwrap_or(0.0),
                p.get("request_started_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                p.get("now").and_then(Value::as_f64).unwrap_or(0.0),
            ))),
            "next_reduced_window_limit" => Ok(broker_state::next_reduced_window_limit(req_i64(
                p,
                "current_limit",
            )?)
            .map(Value::from)
            .unwrap_or(Value::Null)),
            "create_broker" => {
                let cap = req_i64(p, "capacity")?.max(1) as usize;
                let mut b = broker_state::BrokerState::new(cap);
                if let Some(entries) = p.get("resync").and_then(Value::as_array) {
                    b.resync(entries);
                }
                let resolved = b.capacity();
                let id = self.alloc_id();
                self.brokers.insert(id, b);
                Ok(json!({"id": id, "capacity": resolved}))
            }
            "broker_subscribe" => {
                let id = req_u64(p, "id")?;
                let b = self
                    .brokers
                    .get_mut(&id)
                    .ok_or_else(|| "unknown broker id".to_owned())?;
                let (stale, superseded) = b.subscribe(
                    req_str(p, "user_id")?,
                    req_str(p, "conversation_id")?,
                    req_str(p, "principal_key")?,
                    p.get("stream_client_id")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    req_i64(p, "stream_generation")?,
                    req_u64(p, "subscription_id")?,
                );
                Ok(json!({"stale": stale, "superseded": superseded}))
            }
            "broker_unsubscribe" => {
                let id = req_u64(p, "id")?;
                if let Some(b) = self.brokers.get_mut(&id) {
                    b.unsubscribe(req_u64(p, "subscription_id")?);
                }
                Ok(Value::Bool(true))
            }
            "broker_snapshot" => {
                let id = req_u64(p, "id")?;
                let b = self
                    .brokers
                    .get(&id)
                    .ok_or_else(|| "unknown broker id".to_owned())?;
                Ok(b.snapshot())
            }
            "broker_invalidate_targets" => {
                let id = req_u64(p, "id")?;
                let b = self
                    .brokers
                    .get(&id)
                    .ok_or_else(|| "unknown broker id".to_owned())?;
                let scopes = p.get("scopes").and_then(Value::as_array).map(Vec::as_slice);
                Ok(json!(b.invalidate_targets(scopes)))
            }
            "broker_wake_targets" => {
                let id = req_u64(p, "id")?;
                let b = self
                    .brokers
                    .get_mut(&id)
                    .ok_or_else(|| "unknown broker id".to_owned())?;
                Ok(json!(b.wake_targets(
                    req_str(p, "user_id")?,
                    req_str(p, "conversation_id")?,
                    p.get("sequence").and_then(Value::as_i64),
                )))
            }
            "build_pending_abort_put_record" => Ok(broker_state::build_pending_abort_put_record(
                req_str(p, "conversation_id")?,
                req_i64(p, "owner")?,
                p.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0),
            )),
            "build_repo_query_payload" => broker_state::build_repo_query_payload(
                req_str(p, "query_op")?,
                req_obj(p, "params")?,
            ),
            "should_warn_unbounded_changes" => {
                Ok(Value::Bool(broker_state::should_warn_unbounded_changes(
                    p.get("max_bytes_present")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    p.get("result").and_then(Value::as_object),
                )))
            }
            _ => Err(format!("unknown broker action: {action}")),
        }
    }

    fn op_workspace(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "workspace_path" => match workspace::workspace_path(
                req_str(p, "runtime_base")?,
                p.get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                req_i64(p, "owner_user_id")?,
            ) {
                Ok(path) => Ok(json!({"ok": true, "path": path})),
                Err((field, msg)) => Ok(json!({"ok": false, "field": field, "message": msg})),
            },
            "is_conversation_workspace" => Ok(Value::Bool(workspace::is_conversation_workspace(
                p.get("path").and_then(Value::as_str),
                req_str(p, "runtime_base")?,
                req_str(p, "conversation_id")?,
                req_i64(p, "owner_user_id")?,
            ))),
            "resolve_workspace_config" => match workspace::resolve_workspace_config(
                req_obj(p, "config")?,
                p.get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                p.get("owner_user_id").and_then(Value::as_i64),
                req_str(p, "runtime_base")?,
                p.get("chat_mode_active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ) {
                Ok(v) => Ok(v),
                Err((field, msg)) => {
                    Ok(json!({"status": "bad_request", "field": field, "message": msg}))
                }
            },
            "verify_workspace_binding" => match workspace::verify_workspace_binding(
                req_obj(p, "config")?,
                req_str(p, "runtime_base")?,
                p.get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                req_i64(p, "owner_user_id")?,
                p.get("aborted").and_then(Value::as_bool).unwrap_or(false),
            ) {
                Ok(path) => Ok(json!({"ok": true, "path": path})),
                Err((kind, msg)) => Ok(json!({"ok": false, "kind": kind, "message": msg})),
            },
            _ => Err(format!("unknown workspace action: {action}")),
        }
    }

    fn op_dispatch_contract(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "normalize_mode" => dispatch_contract::normalize_attempt_dispatch_mode(
                p.get("value").and_then(Value::as_str),
            )
            .map(Value::String),
            "validate_resume_source_request" => {
                dispatch_contract::validate_resume_source_request_value(
                    p.get("conversation_id").unwrap_or(&Value::Null),
                    p.get("turn_id").unwrap_or(&Value::Null),
                    p.get("attempt_id").unwrap_or(&Value::Null),
                    p.get("projection_revision").unwrap_or(&Value::Null),
                )?;
                Ok(Value::Bool(true))
            }
            "parse_resume_source_snapshot" => dispatch_contract::parse_resume_source_snapshot(
                p.get("result").unwrap_or(&Value::Null),
                req_str(p, "conversation_id")?,
                req_str(p, "turn_id")?,
                req_str(p, "attempt_id")?,
                req_i64(p, "projection_revision")?,
            ),
            "validate_accepted_resume_target" => {
                dispatch_contract::validate_accepted_resume_target(
                    p.get("accepted").unwrap_or(&Value::Null),
                    req_str(p, "attempt_id")?,
                    req_str(p, "task_id")?,
                    req_str(p, "turn_id")?,
                    req_str(p, "conversation_id")?,
                )?;
                Ok(Value::Bool(true))
            }
            "extract_resume_source_receipt" => dispatch_contract::extract_resume_source_receipt(
                req_obj(p, "accepted")?,
                req_str(p, "attempt_id")?,
                req_str(p, "task_id")?,
            )
            .map(Value::Object),
            "validate_resume_source_attempt" => {
                dispatch_contract::validate_resume_source_attempt(
                    p.get("source").unwrap_or(&Value::Null),
                    req_obj(p, "receipt")?,
                    req_str(p, "conversation_id")?,
                    req_str(p, "turn_id")?,
                )?;
                Ok(Value::Bool(true))
            }
            "validate_current_turn_running" => {
                dispatch_contract::validate_current_turn_running(
                    p.get("current").unwrap_or(&Value::Null),
                    req_str(p, "turn_id")?,
                    req_str(p, "conversation_id")?,
                    req_str(p, "attempt_id")?,
                )?;
                Ok(Value::Bool(true))
            }
            "validate_ancestry_attempt" => {
                dispatch_contract::validate_ancestry_attempt(
                    p.get("accepted").unwrap_or(&Value::Null),
                    req_str(p, "attempt_id")?,
                    req_str(p, "task_id")?,
                    req_str(p, "turn_id")?,
                    req_str(p, "conversation_id")?,
                )?;
                Ok(Value::Bool(true))
            }
            "classify_resume_source_error" => Ok(Value::String(
                dispatch_contract::classify_resume_source_error(
                    p.get("code").and_then(Value::as_str).unwrap_or(""),
                    p.get("message").and_then(Value::as_str).unwrap_or(""),
                )
                .to_owned(),
            )),
            "extract_task_resume_identities" => {
                dispatch_contract::extract_task_resume_identities(req_obj(p, "task")?)
            }
            "step_producer_ancestry_budget" => dispatch_contract::step_producer_ancestry_budget(
                req_str(p, "attempt_id")?,
                req_str(p, "task_id")?,
                &str_vec(p, "seen"),
                req_i64(p, "remaining")?,
            )
            .map(Value::from),
            _ => Err(format!("unknown dispatch_contract action: {action}")),
        }
    }

    fn op_resume_plan(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "selection_digest" => Ok(Value::String(resume_plan::selection_digest(
                p.get("value").unwrap_or(&Value::Null),
            ))),
            "is_valid_history_digest" => Ok(Value::Bool(
                p.get("value")
                    .and_then(Value::as_str)
                    .is_some_and(resume_plan::is_valid_history_digest),
            )),
            "validate_cold_context" => Ok(resume_plan::validate_cold_context(
                p.get("context").unwrap_or(&Value::Null),
                req_str(p, "turn_id")?,
                req_str(p, "attempt_id")?,
                req_i64(p, "projection_revision")?,
                req_str(p, "source_status")?,
                req_str(p, "history_digest")?,
            )),
            "validate_selection_inputs" => Ok(resume_plan::validate_selection_inputs(
                req_obj(p, "context")?,
                req_i64(p, "row_count")?.max(0) as usize,
            )
            .unwrap_or(Value::Null)),
            "is_plain_row" => Ok(Value::Bool(resume_plan::is_plain_row(
                p.get("row").unwrap_or(&Value::Null),
            ))),
            "closed_tool_occurrences" => {
                let msgs = p
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                Ok(Value::Bool(resume_plan::closed_tool_occurrences(&msgs)))
            }
            "classify_context_read_error" => Ok(Value::String(
                resume_plan::classify_context_read_error(
                    p.get("code").and_then(Value::as_str).unwrap_or(""),
                    p.get("message").and_then(Value::as_str).unwrap_or(""),
                )
                .to_owned(),
            )),
            "validate_text_candidate_rows" => {
                let rows = p
                    .get("rows")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                Ok(Value::Bool(resume_plan::validate_text_candidate_rows(
                    &rows,
                    &str_vec(p, "pause_causes"),
                )))
            }
            "finalize_cold_candidate_json" => {
                let msgs = p
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                Ok(resume_plan::finalize_cold_candidate_json(
                    &msgs,
                    p.get("anchor").unwrap_or(&Value::Null),
                ))
            }
            _ => Err(format!("unknown resume_plan action: {action}")),
        }
    }

    fn op_usage_recovery(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "fresh_recovery_model_messages" => {
                let msgs = p
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                Ok(Value::Array(usage_recovery::fresh_recovery_model_messages(
                    &msgs,
                    req_str(p, "state_origin_type")?,
                )))
            }
            "continuation_prompt" => Ok(Value::String(usage_recovery::continuation_prompt(
                p.get("objective").and_then(Value::as_str).unwrap_or(""),
            ))),
            "output_reserve" => Ok(Value::from(usage_recovery::output_reserve(req_obj(
                p, "config",
            )?))),
            "compute_budget" => Ok(Value::Object(usage_recovery::compute_budget(
                req_obj(p, "config")?,
                req_obj(p, "attempt")?,
                req_obj(p, "budget_props")?,
                p.get("input_tokens").and_then(Value::as_i64).unwrap_or(0),
            ))),
            "scan_operations_confirmed" => {
                let set = p
                    .get("schema_set_id")
                    .and_then(Value::as_u64)
                    .and_then(|id| self.schema_sets.get(&id));
                Ok(usage_recovery::scan_operations_confirmed(
                    req_obj(p, "projection")?,
                    set,
                ))
            }
            "prepare_recovery_base" => Ok(usage_recovery::prepare_recovery_base(
                req_obj(p, "source")?,
                req_obj(p, "attempt")?,
                req_str(p, "conversation_id")?,
                req_str(p, "turn_id")?,
                req_obj(p, "budget_props")?,
            )),
            "build_recovery_preview" => Ok(usage_recovery::build_recovery_preview(
                req_str(p, "conversation_id")?,
                req_str(p, "turn_id")?,
                req_i64(p, "source_projection_revision")?,
                req_str(p, "reason")?,
                req_obj(p, "budget")?,
            )),
            "finalize_recovery_preview" => Ok(usage_recovery::finalize_recovery_preview(
                req_str(p, "conversation_id")?,
                req_str(p, "turn_id")?,
                req_i64(p, "source_projection_revision")?,
                req_obj(p, "config")?,
                req_obj(p, "attempt")?,
                req_obj(p, "budget_props")?,
                p.get("input_tokens").and_then(Value::as_i64),
                p.get("output_reserve").and_then(Value::as_i64).unwrap_or(0),
                p.get("fallback_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("blocked"),
                req_obj(p, "fallback_budget")?,
            )),
            "build_confirmed_recovery" => match usage_recovery::build_confirmed_recovery(
                req_obj(p, "source")?,
                req_obj(p, "preview")?,
                req_obj(p, "plan_config")?,
                p.get("objective").and_then(Value::as_str).unwrap_or(""),
                req_obj(p, "body")?,
                p.get("now").and_then(Value::as_f64).unwrap_or(0.0),
            ) {
                Ok(v) => Ok(json!({"ok": true, "result": v})),
                Err((code, msg)) => Ok(json!({"ok": false, "code": code, "message": msg})),
            },
            _ => Err(format!("unknown usage_recovery action: {action}")),
        }
    }

    fn op_worker_recovery(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "build_exit_receipt" => Ok(worker_recovery::build_exit_receipt(
                p.get("witness").unwrap_or(&Value::Null),
                req_str(p, "exit_format")?,
                req_str(p, "proof")?,
                p.get("unknown").and_then(Value::as_bool).unwrap_or(false),
            )),
            "has_exit_receipt" => Ok(Value::Bool(worker_recovery::has_exit_receipt(
                p.get("witness").unwrap_or(&Value::Null),
                p.get("metadata").unwrap_or(&Value::Null),
                req_str(p, "exit_key")?,
                req_str(p, "exit_format")?,
                &str_vec(p, "allowed_proofs"),
                &str_vec(p, "allowed_settlements"),
            ))),
            "validate_result_record" => worker_recovery::validate_result_record(
                p.get("record").filter(|v| !v.is_null()),
                req_i64(p, "owner_user_id")?,
                req_str(p, "task_id")?,
                req_str(p, "conversation_id")?,
                req_str(p, "attempt_id")?,
                req_str(p, "turn_id")?,
            ),
            "prepare_exit_checkpoint_value" => Ok(worker_recovery::prepare_exit_checkpoint_value(
                req_obj(p, "value")?,
                req_obj(p, "metadata")?,
                req_obj(p, "attempt")?,
                req_obj(p, "turn")?,
                p.get("witness").unwrap_or(&Value::Null),
                req_str(p, "task_id")?,
                req_i64(p, "owner_user_id")?,
                req_i64(p, "now_ms")?,
                req_str(p, "proof")?,
                p.get("unknown").and_then(Value::as_bool).unwrap_or(false),
                p.get("known_terminal")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("cut_calls").filter(|v| !v.is_null()),
                req_str(p, "exit_key")?,
                req_str(p, "exit_format")?,
                &str_vec(p, "strip_cache_fields"),
            )),
            "build_recovery_error_spec" => Ok(worker_recovery::build_recovery_error_spec(
                p.get("preparation_error").and_then(Value::as_object),
                p.get("task_status").and_then(Value::as_str),
                p.get("task_finish_reason").and_then(Value::as_str),
                p.get("preparation_exited")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("ended_unjoined")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("lease_lost")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("fenced_debt")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("classified_calls")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                p.get("classification_complete")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )),
            "build_paused_resume_error_spec" => {
                Ok(worker_recovery::build_paused_resume_error_spec(
                    req_str(p, "guard")?,
                    req_str(p, "reason")?,
                ))
            }
            "decide_recovery_state" => worker_recovery::decide_recovery_state(
                p.get("joined").and_then(Value::as_bool).unwrap_or(false),
                p.get("preparation_exited")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("claim_replaced")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("terminal_persistence_pending")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                req_str(p, "entry_state")?,
                req_i64(p, "entry_token")?,
                req_i64(p, "current_token")?,
                req_str(p, "attempt_status")?,
                req_str(p, "attempt_id")?,
                req_str(p, "turn_id")?,
                p.get("turn_current_attempt_id").and_then(Value::as_str),
                p.get("result_status").and_then(Value::as_str),
                p.get("meta_attempt_id").and_then(Value::as_str),
                p.get("meta_turn_id").and_then(Value::as_str),
                p.get("task_shutdown_set")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("task_authority_lost")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("cancellation_requested")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("context_shutdown_set")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
            "validate_worker_accepted" => {
                worker_recovery::validate_worker_accepted(
                    req_str(p, "task_kind")?,
                    req_str(p, "task_id")?,
                    p.get("claim_payload").unwrap_or(&Value::Null),
                    p.get("payload").unwrap_or(&Value::Null),
                    p.get("attempt").filter(|v| !v.is_null()),
                )?;
                Ok(Value::Bool(true))
            }
            "evaluate_settled_outcome_unentered" => {
                worker_recovery::evaluate_settled_outcome_unentered(
                    req_str(p, "attempt_status")?,
                    p.get("has_execution_config_key")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    p.get("has_task_or_runtime")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    req_str(p, "task_id")?,
                )
            }
            "evaluate_settled_outcome_entered" => {
                worker_recovery::evaluate_settled_outcome_entered(
                    req_str(p, "attempt_status")?,
                    req_str(p, "attempt_id")?,
                    req_str(p, "turn_id")?,
                    p.get("result").filter(|v| !v.is_null()),
                    req_str(p, "exit_key")?,
                    p.get("cancellation_requested")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )
            }
            "extract_cut_call_candidates" => Ok(worker_recovery::extract_cut_call_candidates(
                p.get("turn").unwrap_or(&Value::Null),
                req_str(p, "attempt_id")?,
            )),
            "build_recovery_carrier_patch" => Ok(worker_recovery::build_recovery_carrier_patch(
                req_obj(p, "state")?,
                p.get("cancellation_reason")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                p.get("cancellation_detail")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                req_str(p, "restart_recovery_reason")?,
            )),
            "validate_exit_checkpoint_ack" => {
                worker_recovery::validate_exit_checkpoint_ack(
                    p.get("result").unwrap_or(&Value::Null),
                    req_str(p, "expected_guard_contract")?,
                )?;
                Ok(Value::Bool(true))
            }
            "plan_preparation_exit" => worker_recovery::plan_preparation_exit(
                p.get("witness").unwrap_or(&Value::Null),
                req_str(p, "exit_format")?,
                req_obj(p, "attempt")?,
                p.get("task_user_id"),
                p.get("expected_user_id").unwrap_or(&Value::Null),
                p.get("task_context_ok")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
            "evaluate_recovery_entry_and_state" => {
                worker_recovery::evaluate_recovery_entry_and_state(p)
            }
            "plan_worker_dispatch" => worker_recovery::plan_worker_dispatch(
                p.get("attempt").filter(|v| !v.is_null()),
                req_str(p, "attempt_id")?,
            ),
            "compute_claimed_abort_after_ts" => Ok(Value::from(
                worker_recovery::compute_claimed_abort_after_ts(
                    p.get("attempt_dispatch_started_ms").and_then(Value::as_f64),
                    p.get("attempt_created_at")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    p.get("goal_source_run_present")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    p.get("goal_abort_after_ts").and_then(Value::as_f64),
                ),
            )),
            "build_unentered_cancel_carrier_patch" => {
                Ok(worker_recovery::build_unentered_cancel_carrier_patch(
                    req_obj(p, "projection")?,
                    p.get("cancellation_reason")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    p.get("cancellation_detail")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                ))
            }
            "validate_unentered_cancel_receipt" => {
                worker_recovery::validate_unentered_cancel_receipt(
                    req_str(p, "attempt_status")?,
                    p.get("has_started_at")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )?;
                Ok(Value::Bool(true))
            }
            "validate_settled_preconditions" => {
                worker_recovery::validate_settled_preconditions(
                    req_str(p, "attempt_status")?,
                    p.get("terminal_persistence_pending")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )?;
                Ok(Value::Bool(true))
            }
            "plan_recovery_settlement" => worker_recovery::plan_recovery_settlement(p),
            _ => Err(format!("unknown worker_recovery action: {action}")),
        }
    }

    fn op_command_policy(&self, action: &str, p: &Map<String, Value>) -> Result<Value, String> {
        match action {
            "durable_dispatch_config" => {
                Ok(Value::Object(command_policy::durable_dispatch_config(
                    req_obj(p, "config")?,
                    p.get("request_started_at")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                )))
            }
            "owner_discard_acknowledgement" => {
                match command_policy::owner_discard_acknowledgement(
                    req_obj(p, "data")?,
                    p.get("owner_request")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ) {
                    Ok(v) => Ok(json!({"ok": true, "turnIds": v})),
                    Err((field, msg)) => Ok(json!({"ok": false, "field": field, "message": msg})),
                }
            }
            "without_client_plan_authority" => Ok(Value::Object(
                command_policy::without_client_plan_authority(
                    req_obj(p, "projection")?,
                    &str_set(p, "reserved_keys"),
                    p.get("allow_proposed_plan")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
            )),
            "steer_text_with_reply_quotes" => {
                Ok(Value::String(command_policy::steer_text_with_reply_quotes(
                    p.get("text").and_then(Value::as_str).unwrap_or(""),
                    p.get("quotes"),
                )))
            }
            "turn_holds_steer" => Ok(Value::Bool(command_policy::turn_holds_steer(
                p.get("turn").filter(|v| !v.is_null()),
                req_str(p, "block_id")?,
            ))),
            "model_routing_error_envelope_spec" => {
                Ok(command_policy::model_routing_error_envelope_spec(
                    req_str(p, "kind")?,
                    p.get("raw_error").and_then(Value::as_str).unwrap_or(""),
                    req_obj(p, "config")?,
                ))
            }
            "scrub_create_turn_config" => Ok(Value::Object(
                command_policy::scrub_create_turn_config(req_obj(p, "config")?),
            )),
            "validate_create_turn_input" => {
                match command_policy::validate_create_turn_input(req_obj(p, "data")?) {
                    Ok(cid) => Ok(json!({"ok": true, "commandId": cid})),
                    Err((field, msg)) => Ok(json!({"ok": false, "field": field, "message": msg})),
                }
            }
            "prepare_create_turn_defaults" => Ok(command_policy::prepare_create_turn_defaults(
                p.get("raw_defaults").filter(|v| !v.is_null()),
                req_obj(p, "config")?,
                p.get("raw_message").filter(|v| !v.is_null()),
                p.get("plan_mode").and_then(Value::as_bool).unwrap_or(false),
                &str_set(p, "private_setting_keys"),
            )
            .map(Value::Object)
            .unwrap_or(Value::Null)),
            "normalize_append_settled_turn" => {
                match command_policy::normalize_append_settled_turn(
                    req_obj(p, "data")?,
                    &str_set(p, "reserved_keys"),
                    &str_set(p, "private_setting_keys"),
                ) {
                    Ok(v) => Ok(json!({"ok": true, "result": v})),
                    Err((field, msg)) => Ok(json!({"ok": false, "field": field, "message": msg})),
                }
            }
            "validate_execute_plan_request" => {
                match command_policy::validate_execute_plan_request(req_obj(p, "data")?) {
                    Ok(v) => Ok(json!({"ok": true, "result": v})),
                    Err((field, msg)) => Ok(json!({"ok": false, "field": field, "message": msg})),
                }
            }
            "validate_execute_plan_source" => {
                match command_policy::validate_execute_plan_source(
                    req_obj(p, "source")?,
                    req_i64(p, "expected_revision")?,
                    req_str(p, "expected_plan_id")?,
                ) {
                    Ok(v) => Ok(json!({"ok": true, "result": v})),
                    Err((kind, msg)) => Ok(json!({"ok": false, "kind": kind, "message": msg})),
                }
            }
            "prepare_execute_plan_config" => Ok(Value::Object(
                command_policy::prepare_execute_plan_config(req_obj(p, "config")?),
            )),
            "plan_file_changes_transition" => {
                match command_policy::plan_file_changes_transition(
                    req_str(p, "operation")?,
                    req_str(p, "command_id")?,
                    req_obj(p, "turn")?,
                    p.get("local_undo_ok")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ) {
                    Ok(v) => Ok(json!({"ok": true, "plan": v})),
                    Err((kind, msg)) => Ok(json!({"ok": false, "kind": kind, "message": msg})),
                }
            }
            "merge_file_changes_settlement" => {
                match command_policy::merge_file_changes_settlement(
                    req_obj(p, "current")?,
                    req_str(p, "command_id")?,
                    req_str(p, "state")?,
                    p.get("effect"),
                    p.get("error"),
                ) {
                    Ok(proj) => Ok(json!({"ok": true, "projection": Value::Object(proj)})),
                    Err(msg) => Ok(json!({"ok": false, "message": msg})),
                }
            }
            "classify_file_mutation_outcome" => Ok(command_policy::classify_file_mutation_outcome(
                req_str(p, "operation")?,
                p.get("result").unwrap_or(&Value::Null),
            )),
            "answer_guidance_anchor" => {
                Ok(command_policy::answer_guidance_anchor(req_obj(p, "turn")?)
                    .unwrap_or(Value::Null))
            }
            "build_answered_guidance_round" => Ok(command_policy::build_answered_guidance_round(
                req_obj(p, "gap_round")?,
                req_str(p, "guidance_id")?,
                req_str(p, "response")?,
            )),
            "resume_checkpoint_file_fields" => Ok(Value::Object(
                command_policy::resume_checkpoint_file_fields(req_obj(p, "projection")?),
            )),
            "resume_checkpoint_progress_fields" => Ok(Value::Object(
                command_policy::resume_checkpoint_progress_fields(req_obj(p, "projection")?),
            )),
            "resume_checkpoint_note_fields" => Ok(Value::Object(
                command_policy::resume_checkpoint_note_fields(
                    req_obj(p, "projection")?,
                    p.get("rounds")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                ),
            )),
            "resume_checkpoint_carry_fields" => Ok(Value::Object(
                command_policy::resume_checkpoint_carry_fields(
                    req_obj(p, "projection")?,
                    p.get("rounds")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                ),
            )),
            "extract_resume_model_switch_from" => Ok(Value::String(
                command_policy::extract_resume_model_switch_from(
                    p.get("parent_turn").filter(|v| !v.is_null()),
                    p.get("new_model").and_then(Value::as_str).unwrap_or(""),
                ),
            )),
            "parse_dispatchable_attempt_row" => {
                command_policy::parse_dispatchable_attempt_row(p.get("row").unwrap_or(&Value::Null))
            }
            "resolve_task_start_policy" => Ok(command_policy::resolve_task_start_policy(req_obj(
                p, "config",
            )?)),
            "validate_create_attempt_request" => {
                match command_policy::validate_create_attempt_request(
                    req_obj(p, "data")?,
                    p.get("owner_request")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    p.get("max_live_response_len")
                        .and_then(Value::as_u64)
                        .unwrap_or(32768) as usize,
                ) {
                    Ok(v) => Ok(json!({"ok": true, "result": v})),
                    Err((field, msg)) => Ok(json!({"ok": false, "field": field, "message": msg})),
                }
            }
            "validate_answer_guidance_turn" => {
                match command_policy::validate_answer_guidance_turn(
                    req_obj(p, "answer_turn")?,
                    p.get("accepted_answer").filter(|v| !v.is_null()),
                    req_str(p, "human_response")?,
                ) {
                    Ok(v) => Ok(json!({"ok": true, "result": v})),
                    Err((field, msg)) => Ok(json!({"ok": false, "field": field, "message": msg})),
                }
            }
            "validate_update_turn_request" => {
                match command_policy::validate_update_turn_request(
                    req_obj(p, "body")?,
                    p.get("current_projection").filter(|v| !v.is_null()),
                ) {
                    Ok(v) => Ok(json!({"ok": true, "result": v})),
                    Err((field, msg)) => Ok(json!({"ok": false, "field": field, "message": msg})),
                }
            }
            "prepare_deliver_while_running" => Ok(command_policy::prepare_deliver_while_running(
                req_obj(p, "data")?,
                p.get("input_projection").unwrap_or(&Value::Null),
                p.get("raw_message").unwrap_or(&Value::Null),
                p.get("conflict_turn").filter(|v| !v.is_null()),
                req_str(p, "steer_block_prefix")?,
            )),
            "build_queue_binding_payload" => Ok(command_policy::build_queue_binding_payload(
                p.get("raw_message").unwrap_or(&Value::Null),
                p.get("input_projection").unwrap_or(&Value::Null),
                p.get("steer_fallback_reason")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                p.get("trusted_goal_objective")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                req_str(p, "kind_goal")?,
                req_str(p, "kind_real")?,
                req_str(p, "queue_id")?,
                req_i64(p, "now_ms")?,
            )),
            "validate_answer_guidance_gap_round" => {
                command_policy::validate_answer_guidance_gap_round(
                    p.get("human_answer").unwrap_or(&Value::Null),
                    p.get("gap_round").filter(|v| !v.is_null()),
                    p.get("blocked_position")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize),
                    p.get("blocked_reason").and_then(Value::as_str),
                )
            }
            "normalize_journal_resume_floor" => Ok(command_policy::normalize_journal_resume_floor(
                req_obj(p, "turn")?,
                req_obj(p, "config")?,
            )),
            "assemble_restored_attempt_config" => Ok(Value::Object(
                command_policy::assemble_restored_attempt_config(
                    req_obj(p, "accepted_config")?,
                    req_obj(p, "turn")?,
                    req_obj(p, "attempt")?,
                    p.get("user_id").unwrap_or(&Value::Null),
                ),
            )),
            "validate_create_turn_guards" => command_policy::validate_create_turn_guards(
                p.get("autopilot").and_then(Value::as_bool).unwrap_or(false),
                p.get("input_has_goal_continuation")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("request_started_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                p.get("trusted_goal_objective").and_then(Value::as_str),
                p.get("trusted_goal_recovery_source")
                    .and_then(Value::as_str),
                p.get("trusted_goal_recovery_abort_after")
                    .and_then(Value::as_f64),
                p.get("trusted_review_source_present")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("trusted_dispatch_grant_created_at")
                    .and_then(Value::as_f64),
                p.get("trusted_usage_recovery_revision_present")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
            "local_undo_available" => Ok(Value::Bool(command_policy::local_undo_available(
                p.get("files").unwrap_or(&Value::Null),
                p.get("truncated").and_then(Value::as_bool).unwrap_or(false),
            ))),
            "owes_input_translation_text" => {
                Ok(Value::Bool(command_policy::owes_input_translation_text(
                    p.get("projection").unwrap_or(&Value::Null),
                )))
            }
            "build_attempt_start_error_spec" => Ok(command_policy::build_attempt_start_error_spec(
                p.get("cause_detail").and_then(Value::as_str),
                p.get("cause_hint").and_then(Value::as_str),
                p.get("raw_error").and_then(Value::as_str),
            )),
            "plan_restore_accepted_attempt" => command_policy::plan_restore_accepted_attempt(
                req_obj(p, "accepted_config")?,
                req_obj(p, "turn")?,
                req_obj(p, "attempt")?,
                p.get("user_id").unwrap_or(&Value::Null),
                p.get("binding")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice),
                &str_vec(p, "pause_causes"),
                p.get("has_checkpoint_modified_file_list")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
            "plan_create_turn_pair_args" => Ok(command_policy::plan_create_turn_pair_args(
                req_obj(p, "data")?,
                req_str(p, "command_id")?,
                req_str(p, "output_actor")?,
                req_str(p, "output_kind")?,
                p.get("strict_lane")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("request_started_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                p.get("trusted_usage_recovery_revision")
                    .and_then(Value::as_i64),
                p.get("expected_conversation_revision")
                    .and_then(Value::as_i64),
                p.get("conversation_defaults").filter(|v| !v.is_null()),
                p.get("queue_binding").filter(|v| !v.is_null()),
            )),
            "plan_create_attempt_setup" => Ok(command_policy::plan_create_attempt_setup(
                req_str(p, "operation")?,
                p.get("auto_translate")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )),
            "plan_file_changes_command" => Ok(command_policy::plan_file_changes_command(
                req_str(p, "operation")?,
                req_obj(p, "body")?,
                req_obj(p, "turn")?,
                p.get("local_undo_override").and_then(Value::as_bool),
            )),
            "validate_create_lane_request" => {
                match command_policy::validate_create_lane_request(req_obj(p, "body")?) {
                    Ok(v) => Ok(json!({"ok": true, "result": v})),
                    Err((field, msg)) => Ok(json!({"ok": false, "field": field, "message": msg})),
                }
            }
            "plan_attempt_start" => command_policy::plan_attempt_start(
                req_obj(p, "result")?,
                req_obj(p, "request_config")?,
                p.get("abort_after_ts").and_then(Value::as_f64),
                p.get("now_ts").and_then(Value::as_f64).unwrap_or(0.0),
            ),
            "build_steer_response" => Ok(command_policy::build_steer_response(
                p.get("committed").and_then(Value::as_object),
                req_str(p, "command_id")?,
                req_str(p, "block_id")?,
                req_str(p, "conversation_id")?,
                p.get("already_committed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("fallback_revision").and_then(Value::as_i64),
            )),
            "plan_task_start_preparation" => Ok(command_policy::plan_task_start_preparation(
                req_obj(p, "config")?,
                p.get("aborted").and_then(Value::as_bool).unwrap_or(false),
                p.get("external_runtime")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("has_flow_entry")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                p.get("now_ts").and_then(Value::as_f64).unwrap_or(0.0),
                p.get("flow_selected_override").and_then(Value::as_bool),
            )),
            "extract_preserved_plan_fields" => Ok(Value::Object(
                command_policy::extract_preserved_plan_fields(
                    p.get("current_projection").filter(|v| !v.is_null()),
                ),
            )),
            "plan_execute_plan_turn_args" => Ok(command_policy::plan_execute_plan_turn_args(
                req_obj(p, "source")?,
                req_str(p, "command_id")?,
                req_str(p, "turn_id")?,
                p.get("handoff").unwrap_or(&Value::Null),
                p.get("request_started_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            )),
            "plan_create_turn_phase2" => command_policy::plan_create_turn_phase2(p),
            "plan_queued_delivery" => command_policy::plan_queued_delivery(p),
            "plan_task_start_context" => Ok(command_policy::plan_task_start_context(
                req_str(p, "conv_id")?,
                p.get("turn_id"),
                p.get("attempt_id"),
                req_i64(p, "owner_user_id")?,
            )),
            _ => Err(format!("unknown command_policy action: {action}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_round_trips_cursor_schema_and_admission() {
        let mut rpc = RpcState::new();
        let encoded = rpc
            .dispatch_op(
                "cursor",
                &json!({
                    "action": "encode_cursor",
                    "conversation_id": "conv",
                    "user_id": "7",
                    "sequence": 42,
                    "epoch": "0123456789abcdef",
                    "digest": "fedcba9876543210",
                }),
            )
            .unwrap();
        let decoded = rpc
            .dispatch_op(
                "cursor",
                &json!({
                    "action": "decode_cursor",
                    "conversation_id": "conv",
                    "user_id": "7",
                    "cursor": encoded,
                }),
            )
            .unwrap();
        assert_eq!(decoded, json!([42, "0123456789abcdef", "fedcba9876543210"]));

        let set_id = rpc
            .dispatch_op(
                "schema",
                &json!({
                    "action": "register",
                    "schemas": {"Ok": {"type": "object", "required": ["ok"], "properties": {"ok": {"const": true}}}}
                }),
            )
            .unwrap();
        let ok = rpc
            .dispatch_op(
                "schema",
                &json!({"action": "check", "set_id": set_id, "schema_name": "Ok", "value": {"ok": true}}),
            )
            .unwrap();
        assert_eq!(ok, json!(true));

        let adm = rpc
            .dispatch_op(
                "snapshot_admission",
                &json!({"action": "create", "max_active": 4}),
            )
            .unwrap();
        let enter = rpc
            .dispatch_op(
                "snapshot_admission",
                &json!({
                    "action": "enter",
                    "id": adm["id"],
                    "user_id": 1,
                    "conversation_id": "c1",
                    "page_id": "p1",
                    "representation": "full"
                }),
            )
            .unwrap();
        assert_eq!(enter["allowed"], json!(true));
    }
}
