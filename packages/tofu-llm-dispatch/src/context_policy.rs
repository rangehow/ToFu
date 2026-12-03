//! Invocation-scoped native context policy, issued-group compaction evidence
//! verification, pinned context profiles, and task serving locality.
//!
//! Pure-Rust authority for:
//!   - `lib/llm_dispatch/native_context_scope.py`
//!   - `lib/llm_dispatch/context_policy.py`

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::url::{is_local_inference, Cidr};

fn exact_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

fn exact_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn exact_nonempty_str(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

// ── 1. Validate native_context_scope inputs ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ValidateNativeScopeInput {
    #[serde(default)]
    pub deadline_monotonic_ns: Value,
    #[serde(default)]
    pub task_user_id: Value,
    #[serde(default)]
    pub meta_owner_user_id: Value,
    #[serde(default)]
    pub task_id: Value,
    #[serde(default)]
    pub context_window: Value,
    #[serde(default)]
    pub output_tokens: Value,
    #[serde(default)]
    pub learned_window: Option<i64>,
}

/// Validate `native_context_scope` invariants with exact Python type discipline
/// (rejecting booleans/floats for integer fields).
pub fn validate_native_scope(inp: &ValidateNativeScopeInput) -> Result<Value, String> {
    let deadline: Option<u64> = if inp.deadline_monotonic_ns.is_null() {
        None
    } else {
        match exact_u64(&inp.deadline_monotonic_ns) {
            Some(d) => Some(d),
            None => return Err("native context deadline invalid".to_owned()),
        }
    };

    let owner = exact_i64(&inp.task_user_id);
    let meta_owner = exact_i64(&inp.meta_owner_user_id);
    let identity = exact_nonempty_str(&inp.task_id);
    let window = exact_i64(&inp.context_window);
    let output = exact_i64(&inp.output_tokens);

    let (Some(owner), Some(meta_owner), Some(identity), Some(window), Some(output)) =
        (owner, meta_owner, identity, window, output)
    else {
        return Err("native context requires owned declared window and output".to_owned());
    };
    if owner != meta_owner || window <= 0 || output <= 0 || output >= window {
        return Err("native context requires owned declared window and output".to_owned());
    }

    let effective_window = match inp.learned_window {
        Some(learned) => window.min(learned),
        None => window,
    };
    if output >= effective_window {
        return Err("native output reservation exceeds the effective route window".to_owned());
    }

    Ok(json!({
        "valid": true,
        "owner_user_id": owner,
        "task_id": identity,
        "context_window": window,
        "output_tokens": output,
        "effective_window": effective_window,
        "deadline_monotonic_ns": deadline,
    }))
}

// ── 2. Resolve native_task_context_profile ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ResolveNativeProfileInput {
    pub record_owner: i64,
    #[serde(default)]
    pub record_identity: String,
    pub output_tokens: i64,
    #[serde(default)]
    pub meta_logical_model: String,
    #[serde(default)]
    pub meta_wire_model: String,
    pub meta_context_window: i64,
    #[serde(default)]
    pub task_user_id: Value,
    #[serde(default)]
    pub task_id: Value,
    #[serde(default)]
    pub task_model: Option<String>,
    pub learned_window: i64,
}

pub fn resolve_native_profile(inp: &ResolveNativeProfileInput) -> Value {
    if exact_i64(&inp.task_user_id) != Some(inp.record_owner) {
        return Value::Null;
    }
    if inp.task_id.as_str() != Some(inp.record_identity.as_str()) {
        return Value::Null;
    }
    if let Some(m) = inp.task_model.as_deref().filter(|s| !s.is_empty()) {
        if m != inp.meta_logical_model && m != inp.meta_wire_model {
            return Value::Null;
        }
    }
    let window = inp.meta_context_window.min(inp.learned_window);
    json!({
        "window": window,
        "source": "model_routing_v2",
        "exact": true,
        "output_tokens": inp.output_tokens,
        "model": inp.meta_logical_model,
    })
}

// ── 3. Resolve native_task_local_inference ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ResolveNativeLocalityInput {
    pub record_owner: i64,
    #[serde(default)]
    pub record_identity: String,
    #[serde(default)]
    pub meta_logical_model: String,
    #[serde(default)]
    pub meta_wire_model: String,
    #[serde(default)]
    pub meta_local_inference: Value,
    #[serde(default)]
    pub meta_protocol: String,
    #[serde(default)]
    pub meta_credential_kind: String,
    #[serde(default)]
    pub meta_brand: String,
    #[serde(default)]
    pub meta_base_url: String,
    #[serde(default)]
    pub task_user_id: Value,
    #[serde(default)]
    pub task_id: Value,
    #[serde(default)]
    pub task_model: Option<String>,
}

pub fn resolve_native_locality(inp: &ResolveNativeLocalityInput, cidrs: &[Cidr]) -> Value {
    if exact_i64(&inp.task_user_id) != Some(inp.record_owner) {
        return Value::Null;
    }
    if inp.task_id.as_str() != Some(inp.record_identity.as_str()) {
        return Value::Null;
    }
    if let Some(m) = inp.task_model.as_deref().filter(|s| !s.is_empty()) {
        if m != inp.meta_logical_model && m != inp.meta_wire_model {
            return Value::Null;
        }
    }
    if let Value::Bool(b) = inp.meta_local_inference {
        return json!(b);
    }
    json!(is_local_inference(
        &inp.meta_protocol,
        &inp.meta_credential_kind,
        &inp.meta_brand,
        &inp.meta_base_url,
        cidrs,
    ))
}

// ── 4. Verify issued-group compaction evidence ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct IssuedGroupMemberInput {
    pub slot_id: u64,
    #[serde(default)]
    pub slot_provider_id: String,
    #[serde(default)]
    pub slot_request_scoped: bool,
    #[serde(default)]
    pub slot_routing_owner_user_id: Value,
    #[serde(default)]
    pub slot_routing_tenant_id: String,
    #[serde(default)]
    pub slot_logical_model: String,
    #[serde(default)]
    pub slot_model: String,
    #[serde(default)]
    pub slot_route_witness: Value,
    #[serde(default)]
    pub slot_routing_provider_id: String,
    #[serde(default)]
    pub slot_route_offering_id: String,
    #[serde(default)]
    pub slot_route_deployment_id: String,
    #[serde(default)]
    pub slot_route_connection_id: String,
    #[serde(default)]
    pub slot_route_credential_id: String,
    #[serde(default)]
    pub expected_witness: Value,
    #[serde(default)]
    pub expected_logical_model: String,
    #[serde(default)]
    pub expected_wire_model: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VerifyIssuedGroupInput {
    #[serde(default)]
    pub group_disposed: bool,
    #[serde(default)]
    pub group_pin_id: String,
    #[serde(default)]
    pub group_route_identity: Value,
    #[serde(default)]
    pub task_user_id: Value,
    pub owner: i64,
    #[serde(default)]
    pub task_tenant_id: Option<String>,
    #[serde(default)]
    pub principal_tenant_id: Option<String>,
    #[serde(default)]
    pub boundary_tenant_id: String,
    #[serde(default)]
    pub task_model: Option<String>,
    #[serde(default)]
    pub config_model: Option<String>,
    #[serde(default)]
    pub task_pin: Option<String>,
    #[serde(default)]
    pub config_pin: Option<String>,
    #[serde(default)]
    pub handles_valid: bool,
    #[serde(default)]
    pub handles_len: usize,
    #[serde(default)]
    pub candidates_len: usize,
    #[serde(default)]
    pub scope_slot_ids: Vec<u64>,
    #[serde(default)]
    pub primary_matches_model: bool,
    #[serde(default)]
    pub primary_matches_config_model: bool,
    #[serde(default)]
    pub members: Vec<IssuedGroupMemberInput>,
    #[serde(default)]
    pub metadata: Option<Value>,
    #[serde(default)]
    pub metadata_tenant_id: Option<String>,
}

pub fn verify_issued_group_evidence(inp: &VerifyIssuedGroupInput) -> Value {
    let invalid = || json!({"valid": false});

    if inp.group_disposed {
        return invalid();
    }
    let Some(group_ident) = inp.group_route_identity.as_object() else {
        return invalid();
    };
    if exact_i64(group_ident.get("owner_user_id").unwrap_or(&Value::Null)).is_none()
        || exact_i64(&inp.task_user_id).is_none()
    {
        return invalid();
    }
    let Some(revision) = exact_i64(group_ident.get("revision").unwrap_or(&Value::Null)) else {
        return invalid();
    };
    if revision < 0 {
        return invalid();
    }

    if let Some(ref tt) = inp.task_tenant_id {
        if inp.principal_tenant_id.as_deref() != Some(tt.as_str()) {
            return invalid();
        }
    }

    let pin = inp
        .task_pin
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| inp.config_pin.as_deref().filter(|s| !s.is_empty()));
    let Some(pin) = pin else {
        return invalid();
    };
    if pin != inp.group_pin_id {
        return invalid();
    }
    if let Some(cp) = inp.config_pin.as_deref().filter(|s| !s.is_empty()) {
        if cp != pin {
            return invalid();
        }
    }
    let model = inp
        .task_model
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| inp.config_model.as_deref().filter(|s| !s.is_empty()));
    if model.is_none() {
        return invalid();
    }

    if !inp.handles_valid
        || inp.handles_len == 0
        || inp.handles_len != inp.candidates_len
        || inp.members.len() != inp.handles_len
    {
        return invalid();
    }

    let member_ids: BTreeSet<u64> = inp.members.iter().map(|m| m.slot_id).collect();
    let scope_ids: BTreeSet<u64> = inp.scope_slot_ids.iter().copied().collect();
    if member_ids.len() != inp.members.len()
        || inp.scope_slot_ids.len() != inp.members.len()
        || scope_ids != member_ids
    {
        return invalid();
    }

    if !inp.primary_matches_model {
        return invalid();
    }
    if inp.config_model.as_deref().is_some_and(|s| !s.is_empty())
        && !inp.primary_matches_config_model
    {
        return invalid();
    }

    let mut identities: Vec<Value> = Vec::with_capacity(inp.members.len());
    for m in &inp.members {
        if m.slot_provider_id != pin
            || !m.slot_request_scoped
            || exact_i64(&m.slot_routing_owner_user_id) != Some(inp.owner)
            || m.slot_routing_tenant_id != inp.boundary_tenant_id
            || m.slot_logical_model != m.expected_logical_model
            || m.slot_model != m.expected_wire_model
        {
            return invalid();
        }
        let Some(sw_obj) = m.slot_route_witness.as_object() else {
            return invalid();
        };
        if exact_i64(sw_obj.get("owner_user_id").unwrap_or(&Value::Null)).is_none()
            || exact_i64(sw_obj.get("revision").unwrap_or(&Value::Null)).is_none()
        {
            return invalid();
        }
        if m.slot_route_witness != m.expected_witness {
            return invalid();
        }
        let Some(ew_obj) = m.expected_witness.as_object() else {
            return invalid();
        };
        let str_match =
            |slot_val: &str, key: &str| ew_obj.get(key).and_then(Value::as_str) == Some(slot_val);
        if !str_match(&m.slot_routing_provider_id, "providerId")
            || !str_match(&m.slot_route_offering_id, "offeringId")
            || !str_match(&m.slot_route_deployment_id, "deploymentId")
            || !str_match(&m.slot_route_connection_id, "connectionId")
            || !str_match(&m.slot_route_credential_id, "credentialId")
        {
            return invalid();
        }
        identities.push(m.expected_witness.clone());
    }

    if inp.group_route_identity != identities[0] {
        return invalid();
    }

    if let Some(ref meta) = inp.metadata {
        if !meta.is_null() {
            let Some(meta_obj) = meta.as_object() else {
                return invalid();
            };
            let Some(primary_obj) = identities[0].as_object() else {
                return invalid();
            };
            if inp.metadata_tenant_id.as_deref() != Some(inp.boundary_tenant_id.as_str())
                || meta_obj.get("logical_model").and_then(Value::as_str)
                    != Some(inp.members[0].slot_logical_model.as_str())
                || meta_obj.get("wire_model").and_then(Value::as_str)
                    != Some(inp.members[0].slot_model.as_str())
            {
                return invalid();
            }
            const META_FIELDS: [(&str, &str); 8] = [
                ("owner_user_id", "owner_user_id"),
                ("revision", "revision"),
                ("provider_id", "providerId"),
                ("provider_access_id", "providerAccessId"),
                ("offering_id", "offeringId"),
                ("deployment_id", "deploymentId"),
                ("connection_id", "connectionId"),
                ("credential_id", "credentialId"),
            ];
            for (mf, pf) in META_FIELDS {
                if meta_obj.get(mf) != primary_obj.get(pf) {
                    return invalid();
                }
            }
        }
    }

    json!({
        "valid": true,
        "evidence": {
            "pinId": pin,
            "routeIdentity": identities[0],
            "_parentRouteIdentities": identities,
        },
    })
}

// ── 5. Verify legacy compaction evidence ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LegacyScopeSlotInput {
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub logical_model: String,
    #[serde(default)]
    pub routing_owner_user_id: i64,
    #[serde(default)]
    pub routing_provider_id: String,
    #[serde(default)]
    pub route_offering_id: String,
    #[serde(default)]
    pub route_deployment_id: String,
    #[serde(default)]
    pub route_connection_id: String,
    #[serde(default)]
    pub route_credential_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VerifyLegacyCompactionInput {
    pub record_owner: i64,
    #[serde(default)]
    pub record_identity: String,
    #[serde(default)]
    pub deadline_monotonic_ns: Option<u64>,
    #[serde(default)]
    pub now_monotonic_ns: u64,
    #[serde(default)]
    pub task_user_id: Value,
    #[serde(default)]
    pub task_id: Value,
    #[serde(default)]
    pub task_model: String,
    #[serde(default)]
    pub task_pin: String,
    #[serde(default)]
    pub meta_logical_model: String,
    #[serde(default)]
    pub meta_wire_model: String,
    #[serde(default)]
    pub meta_provider_id: String,
    #[serde(default)]
    pub meta_offering_id: String,
    #[serde(default)]
    pub meta_deployment_id: String,
    #[serde(default)]
    pub meta_connection_id: String,
    #[serde(default)]
    pub meta_credential_id: String,
    #[serde(default)]
    pub scope_slots: Vec<LegacyScopeSlotInput>,
}

pub fn verify_legacy_compaction_evidence(inp: &VerifyLegacyCompactionInput) -> Value {
    if exact_i64(&inp.task_user_id) != Some(inp.record_owner)
        || inp.task_id.as_str() != Some(inp.record_identity.as_str())
    {
        return json!({"verdict": "refuse"});
    }
    if let Some(deadline) = inp.deadline_monotonic_ns {
        if inp.now_monotonic_ns >= deadline {
            return json!({
                "verdict": "timeout",
                "message": "native context deadline expired before summary",
            });
        }
    }
    if inp.task_pin.is_empty()
        || (inp.task_model != inp.meta_logical_model && inp.task_model != inp.meta_wire_model)
        || inp.meta_offering_id.is_empty()
        || inp.meta_deployment_id.is_empty()
        || inp.meta_connection_id.is_empty()
        || inp.meta_credential_id.is_empty()
    {
        return json!({"verdict": "refuse"});
    }

    let matching: Vec<&LegacyScopeSlotInput> = inp
        .scope_slots
        .iter()
        .filter(|s| {
            s.provider_id == inp.task_pin
                && (inp.task_model == s.model || inp.task_model == s.logical_model)
        })
        .collect();
    let ready = !matching.is_empty()
        && matching.iter().all(|s| {
            s.routing_owner_user_id == inp.record_owner
                && s.routing_provider_id == inp.meta_provider_id
                && s.route_offering_id == inp.meta_offering_id
                && s.route_deployment_id == inp.meta_deployment_id
                && s.route_connection_id == inp.meta_connection_id
                && s.route_credential_id == inp.meta_credential_id
        });
    json!({"verdict": if ready { "legacy_ok" } else { "refuse" }})
}

// ── 6. Pinned context profile ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PinnedProfileSlotInput {
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub routing_provider_id: String,
    #[serde(default)]
    pub routing_owner_user_id: i64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub logical_model: String,
    #[serde(default)]
    pub effective_window: i64,
    #[serde(default)]
    pub fallback_window: i64,
    #[serde(default)]
    pub fallback_exact: bool,
    #[serde(default)]
    pub clamped_output_cap: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PinnedProfileInput {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub owner_user_id: Option<i64>,
    #[serde(default)]
    pub pin: String,
    #[serde(default)]
    pub slots: Vec<PinnedProfileSlotInput>,
}

pub fn pinned_context_profile(inp: &PinnedProfileInput) -> Value {
    let owner = inp.owner_user_id.unwrap_or(0);
    if inp.model.is_empty() || (inp.pin.is_empty() && owner == 0) {
        return Value::Null;
    }
    let mut min_window: Option<i64> = None;
    let mut min_output_cap: Option<i64> = None;
    let mut exact = true;

    for slot in &inp.slots {
        if owner != 0 && slot.routing_owner_user_id != owner {
            continue;
        }
        if !inp.provider_id.is_empty()
            && inp.pin.is_empty()
            && inp.provider_id != slot.provider_id
            && inp.provider_id != slot.routing_provider_id
        {
            continue;
        }
        if inp.model != slot.model && inp.model != slot.logical_model {
            continue;
        }
        let window = if slot.effective_window > 0 {
            slot.effective_window
        } else {
            exact = exact && slot.fallback_exact;
            slot.fallback_window
        };
        if window <= 0 {
            return Value::Null;
        }
        min_window = Some(min_window.map_or(window, |cur| cur.min(window)));
        min_output_cap = Some(min_output_cap.map_or(slot.clamped_output_cap, |cur| {
            cur.min(slot.clamped_output_cap)
        }));
    }

    match (min_window, min_output_cap) {
        (Some(w), Some(cap)) => json!({
            "window": w,
            "source": "model_routing_v2",
            "exact": exact,
            "output_cap_tokens": cap,
        }),
        _ => Value::Null,
    }
}

// ── 7. Task local inference ──

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LocalInferenceSlotInput {
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub routing_provider_id: String,
    #[serde(default)]
    pub routing_owner_user_id: i64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub logical_model: String,
    #[serde(default)]
    pub local_inference: Value,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub credential_kind: String,
    #[serde(default)]
    pub base_url: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TaskLocalInferenceInput {
    #[serde(default)]
    pub owner_user_id: Value,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub pin: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub slots: Vec<LocalInferenceSlotInput>,
}

pub fn task_local_inference(inp: &TaskLocalInferenceInput, cidrs: &[Cidr]) -> Value {
    let Some(owner) = exact_i64(&inp.owner_user_id) else {
        return Value::Null;
    };
    if owner <= 0 {
        return Value::Null;
    }
    let mut found = false;
    let mut any_local = false;
    for slot in &inp.slots {
        if slot.routing_owner_user_id != owner {
            continue;
        }
        if inp.model != slot.model && inp.model != slot.logical_model {
            continue;
        }
        if !inp.provider_id.is_empty()
            && inp.pin.is_empty()
            && inp.provider_id != slot.provider_id
            && inp.provider_id != slot.routing_provider_id
        {
            continue;
        }
        found = true;
        let is_local = match slot.local_inference {
            Value::Bool(b) => b,
            _ => is_local_inference(
                &slot.protocol,
                &slot.credential_kind,
                "",
                &slot.base_url,
                cidrs,
            ),
        };
        if is_local {
            any_local = true;
        }
    }
    if found {
        json!(any_local)
    } else {
        Value::Null
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_native_scope_rejects_booleans_and_checks_bounds() {
        let bad_bool = ValidateNativeScopeInput {
            task_user_id: json!(true),
            meta_owner_user_id: json!(1),
            task_id: json!("t1"),
            context_window: json!(128000),
            output_tokens: json!(4096),
            ..Default::default()
        };
        assert!(validate_native_scope(&bad_bool).is_err());

        let ok = ValidateNativeScopeInput {
            deadline_monotonic_ns: json!(123456),
            task_user_id: json!(7),
            meta_owner_user_id: json!(7),
            task_id: json!("task-1"),
            context_window: json!(128000),
            output_tokens: json!(4096),
            learned_window: Some(64000),
        };
        let res = validate_native_scope(&ok).unwrap();
        assert_eq!(res["effective_window"], json!(64000));
    }

    #[test]
    fn pinned_profile_intersects_windows_conservatively() {
        let out = pinned_context_profile(&PinnedProfileInput {
            model: "gpt-5".into(),
            owner_user_id: Some(7),
            slots: vec![
                PinnedProfileSlotInput {
                    routing_owner_user_id: 7,
                    model: "gpt-5".into(),
                    effective_window: 200_000,
                    clamped_output_cap: 16_384,
                    ..Default::default()
                },
                PinnedProfileSlotInput {
                    routing_owner_user_id: 7,
                    model: "gpt-5".into(),
                    effective_window: 128_000,
                    clamped_output_cap: 8_192,
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        assert_eq!(out["window"], json!(128_000));
        assert_eq!(out["output_cap_tokens"], json!(8_192));
        assert_eq!(out["exact"], json!(true));
    }

    #[test]
    fn task_local_inference_returns_true_if_any_member_is_local() {
        let out = task_local_inference(
            &TaskLocalInferenceInput {
                owner_user_id: json!(3),
                model: "qwen3".into(),
                slots: vec![
                    LocalInferenceSlotInput {
                        routing_owner_user_id: 3,
                        model: "qwen3".into(),
                        base_url: "https://api.openai.com/v1".into(),
                        ..Default::default()
                    },
                    LocalInferenceSlotInput {
                        routing_owner_user_id: 3,
                        model: "qwen3".into(),
                        base_url: "http://127.0.0.1:11434/v1".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            &[],
        );
        assert_eq!(out, json!(true));
    }
}
