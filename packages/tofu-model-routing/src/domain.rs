//! Canonical `tofu.model-routing/v2` aggregate normalization and selection parsing,
//! ported from `packages/tofu-model-routing/src`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use url::Url;

use crate::creator_identity::{
    creator_family, infer_model_kind_from_id, merge_keys, strip_creator_namespace,
    strip_region_display_tag, strip_routing_decoration, VALID_ENABLEMENT_SOURCES,
    VALID_MODEL_KINDS, VALID_SERVICE_TIERS,
};
use crate::error::RoutingError;
use crate::headers::{is_credential_header, sanitise_extra_headers};
use crate::inference::{
    validate_inference_profile, validate_media_pricing, validate_media_profile,
};
use crate::json_util::{
    as_exact_i64, as_finite_f64, as_plain_object, json_f64, py_repr_str, py_truthy,
    validate_identifier, validate_non_negative_int, validate_positive_int, validate_string_set,
};
use crate::model_defaults::{apply_model_defaults, ModelDefaultsTable};
use crate::offering::apply_inherited_model_fields_val;
use crate::registration::validate_registration_metadata;
use crate::subscriptions::{normalize_accounts, normalize_subscription_tiers};

pub const CONTRACT_VERSION: &str = "tofu.model-routing/v2";
pub const MANAGED_TIER_TAGS: &[&str] = &["cheap"];
pub const BUILTIN_THINKING_FORMATS: &[&str] = &[
    "",
    "chat_template_kwargs",
    "enable_thinking",
    "none",
    "reasoning_effort",
    "reasoning_split",
    "thinking_type",
];

pub const ENTITY_COLLECTIONS: &[&str] = &[
    "creators",
    "models",
    "providers",
    "provider_accesses",
    "connections",
    "credentials",
    "offerings",
    "deployments",
];

const FORBIDDEN_LEGACY_FIELDS: &[&str] = &["aliases", "request_ids", "routes"];
const FORBIDDEN_SECRET_FIELDS: &[&str] = &[
    "api_key",
    "api_keys",
    "secret",
    "ciphertext",
    "password",
    "token",
];

pub fn empty_document(revision: i64) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "contract_version".into(),
        Value::String(CONTRACT_VERSION.into()),
    );
    obj.insert("revision".into(), Value::Number(revision.into()));
    for &name in ENTITY_COLLECTIONS {
        obj.insert(name.to_owned(), Value::Array(Vec::new()));
    }
    Value::Object(obj)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelRef {
    pub creator_id: String,
    pub model_id: String,
}

impl ModelRef {
    pub fn from_value(value: Option<&Value>, field: &str) -> Result<Self, RoutingError> {
        let Some(obj) = value.and_then(as_plain_object) else {
            return Err(
                RoutingError::routing(format!("{field} must be an object")).with_field(field)
            );
        };
        Ok(Self {
            creator_id: validate_identifier(obj.get("creator_id"), &format!("{field}.creator_id"))?,
            model_id: validate_identifier(obj.get("model_id"), &format!("{field}.model_id"))?,
        })
    }

    pub fn public_json(&self) -> Value {
        json!({
            "creator_id": self.creator_id,
            "model_id": self.model_id,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderOfferingRef {
    pub provider_id: String,
    pub offering_id: String,
}

impl ProviderOfferingRef {
    pub fn public_json(&self) -> Value {
        json!({
            "provider_id": self.provider_id,
            "offering_id": self.offering_id,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeModelSelection {
    pub model: Option<ModelRef>,
    pub provider_offering: Option<ProviderOfferingRef>,
    pub preferred_provider_id: String,
}

impl NativeModelSelection {
    pub fn to_json(&self) -> Value {
        json!({
            "model": self.model.as_ref().map(ModelRef::public_json),
            "provider_offering": self.provider_offering.as_ref().map(ProviderOfferingRef::public_json),
            "preferred_provider_id": self.preferred_provider_id,
        })
    }
}

pub fn parse_native_model_selection(payload: &Value) -> Result<NativeModelSelection, RoutingError> {
    let Some(obj) = as_plain_object(payload) else {
        return Err(RoutingError::routing("request body must be an object"));
    };
    if obj.contains_key("provider") {
        return Err(RoutingError::routing(
            "inline provider blocks were removed; configure a ProviderAccess and use routing",
        )
        .with_kind("legacy_inline_provider_removed")
        .with_field("provider"));
    }
    let raw = obj.get("model");
    if let Some(raw_str) = raw.and_then(Value::as_str) {
        if raw_str.contains('@') {
            return Err(RoutingError::routing(
                "model@provider selectors were removed; use a structured model reference",
            )
            .with_kind("legacy_model_selector_removed")
            .with_field("model"));
        }
        return Err(RoutingError::routing("native model must be an object")
            .with_kind("structured_model_ref_required")
            .with_field("model"));
    }
    let Some(raw_obj) = raw.and_then(as_plain_object) else {
        return Err(RoutingError::routing("model must be an object").with_field("model"));
    };
    let (model, provider_offering) = if raw_obj.len() == 2
        && raw_obj.contains_key("creator_id")
        && raw_obj.contains_key("model_id")
    {
        (Some(ModelRef::from_value(raw, "model")?), None)
    } else if raw_obj.len() == 2
        && raw_obj.contains_key("provider_id")
        && raw_obj.contains_key("offering_id")
    {
        (
            None,
            Some(ProviderOfferingRef {
                provider_id: validate_identifier(raw_obj.get("provider_id"), "model.provider_id")?,
                offering_id: validate_identifier(raw_obj.get("offering_id"), "model.offering_id")?,
            }),
        )
    } else {
        return Err(RoutingError::routing(
            "model must contain exactly creator_id+model_id or provider_id+offering_id",
        )
        .with_field("model"));
    };

    let routing_empty = Map::new();
    let routing_obj = match obj.get("routing") {
        None | Some(Value::Null) => &routing_empty,
        Some(v) => {
            if !py_truthy(Some(v)) && v.as_object().is_some() {
                &routing_empty
            } else {
                as_plain_object(v).ok_or_else(|| {
                    RoutingError::routing("routing must be an object").with_field("routing")
                })?
            }
        }
    };
    let mut unknown: Vec<&str> = routing_obj
        .keys()
        .map(String::as_str)
        .filter(|k| {
            !matches!(
                *k,
                "preferred_provider_id"
                    | "required_context"
                    | "price_budget"
                    | "cache_affinity_connection_id"
            )
        })
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(RoutingError::routing(format!(
            "unknown routing fields: {}",
            unknown.join(", ")
        ))
        .with_field("routing"));
    }
    let preferred = match routing_obj.get("preferred_provider_id") {
        None | Some(Value::Null) => String::new(),
        Some(v) => validate_identifier(Some(v), "routing.preferred_provider_id")?,
    };
    if let Some(ref po) = provider_offering {
        if !preferred.is_empty() && preferred != po.provider_id {
            return Err(RoutingError::routing(
                "a provider-scoped offering cannot prefer a different provider",
            )
            .with_kind("provider_scope_violation")
            .with_field("routing.preferred_provider_id"));
        }
    }
    Ok(NativeModelSelection {
        model,
        provider_offering,
        preferred_provider_id: preferred,
    })
}

fn scan_for_forbidden_fields(value: &Value, path: &str) -> Result<(), RoutingError> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if FORBIDDEN_LEGACY_FIELDS.contains(&key.as_str()) {
                    return Err(RoutingError::routing(format!(
                        "legacy field {} is not part of {CONTRACT_VERSION}",
                        py_repr_str(key)
                    ))
                    .with_kind("legacy_model_routing_state_removed")
                    .with_field(format!("{path}.{key}")));
                }
                if FORBIDDEN_SECRET_FIELDS.contains(&key.as_str()) {
                    return Err(RoutingError::routing(format!(
                        "secret material is forbidden at {path}.{key}; store a secret_reference"
                    ))
                    .with_kind("secret_material_forbidden")
                    .with_field(format!("{path}.{key}")));
                }
                scan_for_forbidden_fields(child, &format!("{path}.{key}"))?;
            }
        }
        Value::Array(items) => {
            for (idx, child) in items.iter().enumerate() {
                scan_for_forbidden_fields(child, &format!("{path}[{idx}]"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn extract_rows(
    doc: &Map<String, Value>,
    name: &str,
) -> Result<Vec<Map<String, Value>>, RoutingError> {
    let Some(arr) = doc.get(name).and_then(Value::as_array) else {
        return Err(RoutingError::routing(format!("{name} must be an array")).with_field(name));
    };
    let mut rows = Vec::with_capacity(arr.len());
    for (index, item) in arr.iter().enumerate() {
        let Some(obj) = as_plain_object(item) else {
            return Err(
                RoutingError::routing(format!("{name}[{index}] must be an object"))
                    .with_field(format!("{name}[{index}]")),
            );
        };
        rows.push(obj.clone());
    }
    Ok(rows)
}

fn unique_index(
    rows: &mut [Map<String, Value>],
    field: &str,
    collection: &str,
) -> Result<BTreeMap<String, usize>, RoutingError> {
    let mut result = BTreeMap::new();
    for (index, row) in rows.iter_mut().enumerate() {
        let value = validate_identifier(row.get(field), &format!("{collection}[{index}].{field}"))?;
        if result.contains_key(&value) {
            return Err(RoutingError::routing(format!("duplicate {field}: {value}"))
                .with_field(format!("{collection}.{field}")));
        }
        row.insert(field.to_owned(), Value::String(value.clone()));
        result.insert(value, index);
    }
    Ok(result)
}

fn alias_date_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:^|[^a-z0-9])(20\d{6}|\d{6}|20\d{2}|(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01]))(?:[^a-z0-9]|$)",
        )
        .expect("static alias date token regex")
    })
}

fn ensure_reasoning_thinking_capability(model: &mut Map<String, Value>) {
    let supports_reasoning = model
        .get("inference_profile")
        .and_then(as_plain_object)
        .and_then(|ip| ip.get("reasoning"))
        .and_then(as_plain_object)
        .and_then(|r| r.get("support"))
        .and_then(Value::as_str)
        == Some("supported");
    if !supports_reasoning {
        return;
    }
    let model_id = model.get("model_id").and_then(Value::as_str).unwrap_or("");
    let explicit_kind = model.get("model_kind").and_then(Value::as_str);
    let mut caps: BTreeSet<String> = model
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let effective_kind = explicit_kind.unwrap_or_else(|| {
        let by_caps = crate::registration::model_kind_for_caps(&caps);
        if by_caps != "chat" {
            by_caps
        } else {
            infer_model_kind_from_id(model_id)
        }
    });
    if effective_kind != "chat" {
        return;
    }
    if caps.insert("thinking".to_owned()) {
        model.insert(
            "capabilities".into(),
            Value::Array(caps.into_iter().map(Value::String).collect()),
        );
    }
}

fn alias_quant_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)[-.](?:fp8|fp16|fp32|bf16|int4|int8|awq|gptq)$")
            .expect("static alias quant suffix regex")
    })
}

fn alias_survivor_rank(row: &Map<String, Value>) -> (i32, isize, String) {
    let model_id = row.get("model_id").and_then(Value::as_str).unwrap_or("");
    let lowered = model_id.to_lowercase();
    let mut penalty = 0i32;
    if strip_routing_decoration(&lowered) != lowered {
        penalty += 4;
    }
    if alias_quant_suffix_re().is_match(&lowered) {
        penalty += 2;
    }
    // Note: in Python `finditer` matches non-overlapping occurrences, where boundary
    // chars are consumed. Mirror exact `finditer` semantics cleanly.
    for caps in alias_date_token_re().captures_iter(&lowered) {
        if let Some(m) = caps.get(1) {
            penalty += if m.as_str().len() >= 6 { 2 } else { 1 };
        }
    }
    (penalty, -(model_id.chars().count() as isize), lowered)
}

fn merge_trained_model_alias_rows(
    model_by_ref: &mut BTreeMap<ModelRef, Map<String, Value>>,
) -> BTreeMap<ModelRef, ModelRef> {
    let refs: Vec<ModelRef> = model_by_ref.keys().cloned().collect();
    let mut parent: BTreeMap<ModelRef, ModelRef> =
        refs.iter().map(|r| (r.clone(), r.clone())).collect();

    fn find(parent: &mut BTreeMap<ModelRef, ModelRef>, mut r: ModelRef) -> ModelRef {
        while parent[&r] != r {
            let p = parent[&r].clone();
            let gp = parent[&p].clone();
            parent.insert(r.clone(), gp.clone());
            r = gp;
        }
        r
    }

    let mut key_owner: BTreeMap<(String, String), ModelRef> = BTreeMap::new();
    for (r, row) in model_by_ref.iter() {
        let display_name = row.get("display_name").and_then(Value::as_str);
        for key in merge_keys(&r.model_id, display_name) {
            let idx = (r.creator_id.clone(), key);
            if let Some(owner) = key_owner.get(&idx).cloned() {
                let first_root = find(&mut parent, r.clone());
                let second_root = find(&mut parent, owner);
                if first_root != second_root {
                    if first_root < second_root {
                        parent.insert(second_root, first_root);
                    } else {
                        parent.insert(first_root, second_root);
                    }
                }
            } else {
                key_owner.insert(idx, r.clone());
            }
        }
    }

    let mut groups: BTreeMap<ModelRef, Vec<ModelRef>> = BTreeMap::new();
    for r in &refs {
        let root = find(&mut parent, r.clone());
        groups.entry(root).or_default().push(r.clone());
    }

    let mut alias: BTreeMap<ModelRef, ModelRef> = BTreeMap::new();
    for mut members in groups.into_values() {
        if members.len() < 2 {
            continue;
        }
        members.sort_by_key(|r| alias_survivor_rank(&model_by_ref[r]));
        let survivor = members[0].clone();
        let member_rows: Vec<Map<String, Value>> =
            members.iter().map(|r| model_by_ref[r].clone()).collect();
        let mut caps_set: BTreeSet<String> = BTreeSet::new();
        let mut max_ctx: i64 = 0;
        let mut max_qual: f64 = f64::NEG_INFINITY;
        for row in &member_rows {
            if let Some(arr) = row.get("capabilities").and_then(Value::as_array) {
                for c in arr {
                    if let Some(s) = c.as_str() {
                        caps_set.insert(s.to_owned());
                    }
                }
            }
            if let Some(ctx) = row.get("context_window").and_then(as_exact_i64) {
                max_ctx = max_ctx.max(ctx);
            }
            if let Some(q) = row.get("quality_rank").and_then(as_finite_f64) {
                max_qual = max_qual.max(q);
            }
        }
        let Some(survivor_row) = model_by_ref.get_mut(&survivor) else {
            continue;
        };
        survivor_row.insert(
            "capabilities".into(),
            Value::Array(caps_set.into_iter().map(Value::String).collect()),
        );
        survivor_row.insert("context_window".into(), Value::Number(max_ctx.into()));
        survivor_row.insert("quality_rank".into(), json_f64(max_qual));
        if survivor_row.get("display_name") == survivor_row.get("model_id") {
            for row in &member_rows[1..] {
                let raw_dn = row
                    .get("display_name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mid = row.get("model_id").and_then(Value::as_str).unwrap_or("");
                let display = strip_region_display_tag(raw_dn);
                if !display.is_empty() && display != mid {
                    survivor_row.insert("display_name".into(), Value::String(display));
                    break;
                }
            }
        }
        for row in &member_rows[1..] {
            for (k, v) in row {
                survivor_row.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        for absorbed in &members[1..] {
            alias.insert(absorbed.clone(), survivor.clone());
        }
    }
    alias
}

fn is_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn normalize_codex_account_grants(
    raw: &Value,
    field: &str,
) -> Result<Map<String, Value>, RoutingError> {
    let Some(obj) = as_plain_object(raw) else {
        return Err(RoutingError::routing(format!("{field} must be an object")).with_field(field));
    };
    let mut entries: Vec<(String, Value)> = Vec::new();
    for (account, grants_val) in obj {
        if !is_hex_64(account) {
            return Err(RoutingError::routing(format!(
                "{field} contains an invalid account fingerprint"
            ))
            .with_field(field));
        }
        let Some(grants) = grants_val.as_array() else {
            return Err(
                RoutingError::routing(format!("{field} grants must be arrays")).with_field(field),
            );
        };
        let mut by_wire: BTreeMap<String, Value> = BTreeMap::new();
        for grant in grants {
            let Some(gobj) = as_plain_object(grant) else {
                return Err(RoutingError::routing(format!(
                    "{field} requires exact OpenAI wire grants"
                ))
                .with_field(field));
            };
            if gobj.len() != 3
                || !gobj.contains_key("creator_id")
                || !gobj.contains_key("model_id")
                || !gobj.contains_key("wire_model_id")
                || gobj.get("creator_id").and_then(Value::as_str) != Some("openai")
            {
                return Err(RoutingError::routing(format!(
                    "{field} requires exact OpenAI wire grants"
                ))
                .with_field(field));
            }
            let model_id = validate_identifier(gobj.get("model_id"), field)?;
            let wire_id = validate_identifier(gobj.get("wire_model_id"), field)?;
            if gobj.get("model_id").and_then(Value::as_str) != Some(model_id.as_str())
                || gobj.get("wire_model_id").and_then(Value::as_str) != Some(wire_id.as_str())
                || by_wire.contains_key(&wire_id)
            {
                return Err(RoutingError::routing(format!(
                    "{field} contains invalid or duplicate wire grants"
                ))
                .with_field(field));
            }
            by_wire.insert(
                wire_id.clone(),
                json!({
                    "creator_id": "openai",
                    "model_id": model_id,
                    "wire_model_id": wire_id,
                }),
            );
        }
        if !by_wire.is_empty() {
            entries.push((
                account.clone(),
                Value::Array(by_wire.into_values().collect()),
            ));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Map::with_capacity(entries.len());
    for (k, v) in entries {
        out.insert(k, v);
    }
    Ok(out)
}

fn normalize_revocation_history(doc: &Map<String, Value>) -> Result<Vec<Value>, RoutingError> {
    let entries = extract_rows(doc, "revocation_history")?;
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut normalized: Vec<((String, String, String), Value)> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let field = format!("revocation_history[{index}]");
        if entry.len() != 5
            || !entry.contains_key("credential_id")
            || !entry.contains_key("creator_id")
            || !entry.contains_key("model_id")
            || !entry.contains_key("model_revoked")
            || !entry.contains_key("excluded_wire_model_ids")
        {
            return Err(
                RoutingError::routing(format!("{field} has missing or unknown fields"))
                    .with_field(field),
            );
        }
        let cid = validate_identifier(
            entry.get("credential_id"),
            &format!("{field}.credential_id"),
        )?;
        let crid = validate_identifier(entry.get("creator_id"), &format!("{field}.creator_id"))?;
        let mid = validate_identifier(entry.get("model_id"), &format!("{field}.model_id"))?;
        let identity = (cid.clone(), crid.clone(), mid.clone());
        if !seen.insert(identity.clone()) {
            return Err(
                RoutingError::routing(format!("{field} duplicates a revocation identity"))
                    .with_field(field),
            );
        }
        let Some(model_revoked) = entry.get("model_revoked").and_then(Value::as_bool) else {
            return Err(
                RoutingError::routing(format!("{field}.model_revoked must be boolean"))
                    .with_field(field),
            );
        };
        let excluded = validate_string_set(
            entry.get("excluded_wire_model_ids"),
            &format!("{field}.excluded_wire_model_ids"),
            None,
        )?;
        normalized.push((
            identity,
            json!({
                "credential_id": cid,
                "creator_id": crid,
                "model_id": mid,
                "model_revoked": model_revoked,
                "excluded_wire_model_ids": excluded,
            }),
        ));
    }
    normalized.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(normalized.into_iter().map(|(_, v)| v).collect())
}

fn normalize_codex_seen_history(doc: &Map<String, Value>) -> Result<Vec<Value>, RoutingError> {
    let entries = extract_rows(doc, "codex_seen_history")?;
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut rows: Vec<((String, String, String), Value)> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let field = format!("codex_seen_history[{index}]");
        if entry.len() != 7
            || !entry.contains_key("provider_access_id")
            || !entry.contains_key("credential_id")
            || !entry.contains_key("account_fingerprint")
            || !entry.contains_key("complete")
            || !entry.contains_key("wire_model_ids")
            || !entry.contains_key("models")
            || !entry.contains_key("pending_wire_model_ids")
        {
            return Err(
                RoutingError::routing(format!("{field} has missing or unknown fields"))
                    .with_field(field),
            );
        }
        let access = validate_identifier(
            entry.get("provider_access_id"),
            &format!("{field}.provider_access_id"),
        )?;
        let credential = validate_identifier(
            entry.get("credential_id"),
            &format!("{field}.credential_id"),
        )?;
        let Some(account) = entry.get("account_fingerprint").and_then(Value::as_str) else {
            return Err(
                RoutingError::routing(format!("{field}.account_fingerprint is invalid"))
                    .with_field(field),
            );
        };
        if !is_hex_64(account) {
            return Err(
                RoutingError::routing(format!("{field}.account_fingerprint is invalid"))
                    .with_field(field),
            );
        }
        let identity = (access.clone(), credential.clone(), account.to_owned());
        let Some(complete) = entry.get("complete").and_then(Value::as_bool) else {
            return Err(RoutingError::routing(format!(
                "{field} has duplicate identity or invalid completeness"
            ))
            .with_field(field));
        };
        if !seen.insert(identity.clone()) {
            return Err(RoutingError::routing(format!(
                "{field} has duplicate identity or invalid completeness"
            ))
            .with_field(field));
        }
        let wires = validate_string_set(
            entry.get("wire_model_ids"),
            &format!("{field}.wire_model_ids"),
            None,
        )?;
        let pending = validate_string_set(
            entry.get("pending_wire_model_ids"),
            &format!("{field}.pending_wire_model_ids"),
            None,
        )?;
        let wire_set: BTreeSet<&str> = wires.iter().map(String::as_str).collect();
        if pending.iter().any(|p| !wire_set.contains(p.as_str()))
            || (!pending.is_empty() && !complete)
        {
            return Err(
                RoutingError::routing(format!("{field} has invalid pending reservations"))
                    .with_field(field),
            );
        }
        let raw_models = extract_rows(entry, "models")?;
        let mut model_keys: BTreeSet<(String, String)> = BTreeSet::new();
        let mut models: Vec<((String, String), Value)> = Vec::with_capacity(raw_models.len());
        for m in &raw_models {
            if m.len() != 2 || !m.contains_key("creator_id") || !m.contains_key("model_id") {
                return Err(
                    RoutingError::routing(format!("{field}.models has invalid identity"))
                        .with_field(field),
                );
            }
            let c =
                validate_identifier(m.get("creator_id"), &format!("{field}.models.creator_id"))?;
            let mid = validate_identifier(m.get("model_id"), &format!("{field}.models.model_id"))?;
            let key = (c.clone(), mid.clone());
            if !model_keys.insert(key.clone()) {
                return Err(RoutingError::routing(format!(
                    "{field}.models has duplicate identity"
                ))
                .with_field(field));
            }
            models.push((key, json!({"creator_id": c, "model_id": mid})));
        }
        models.sort_by(|a, b| a.0.cmp(&b.0));
        rows.push((
            identity,
            json!({
                "provider_access_id": access,
                "credential_id": credential,
                "account_fingerprint": account,
                "complete": complete,
                "wire_model_ids": wires,
                "models": models.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
                "pending_wire_model_ids": pending,
            }),
        ));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(rows.into_iter().map(|(_, v)| v).collect())
}

fn explicit_url_port(base_url: &str, parsed: &Url) -> Option<u16> {
    if let Some(port) = parsed.port() {
        return Some(port);
    }
    // `url::Url::port()` strips default ports (`:80` for http). Check authority explicitly.
    let after_scheme = base_url.split_once("://")?.1;
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (_, tail) = after_bracket.split_once(']')?;
        let port_str = tail.strip_prefix(':')?;
        port_str.parse::<u16>().ok()
    } else {
        let (_, port_str) = host_port.rsplit_once(':')?;
        port_str.parse::<u16>().ok()
    }
}

/// Canonicalize and validate a `tofu.model-routing/v2` aggregate document.
pub fn normalize_document(
    raw: &Value,
    revision: Option<i64>,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
) -> Result<Value, RoutingError> {
    let Some(raw_obj) = as_plain_object(raw) else {
        return Err(RoutingError::routing(
            "model routing document must be an object",
        ));
    };
    let mut unknown: Vec<&str> = raw_obj
        .keys()
        .map(String::as_str)
        .filter(|k| {
            !matches!(
                *k,
                "contract_version"
                    | "revision"
                    | "migration"
                    | "revocation_history"
                    | "codex_seen_history"
                    | "subscription_accounts"
                    | "subscription_tiers"
            ) && !ENTITY_COLLECTIONS.contains(k)
        })
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(RoutingError::routing(format!(
            "unknown model routing fields: {}",
            unknown.join(", ")
        )));
    }
    if raw_obj.get("contract_version").and_then(Value::as_str) != Some(CONTRACT_VERSION) {
        return Err(RoutingError::routing(format!(
            "contract_version must be '{}'",
            CONTRACT_VERSION
        ))
        .with_field("contract_version"));
    }
    let normalized_revision = match revision {
        Some(rev) => {
            if rev < 0 {
                return Err(
                    RoutingError::routing("revision must be a non-negative integer")
                        .with_field("revision"),
                );
            }
            rev
        }
        None => validate_non_negative_int(raw_obj.get("revision"), "revision")?,
    };
    scan_for_forbidden_fields(raw, "document")?;

    let mut creators = extract_rows(raw_obj, "creators")?;
    let mut models = extract_rows(raw_obj, "models")?;
    let mut providers = extract_rows(raw_obj, "providers")?;
    let mut accesses = extract_rows(raw_obj, "provider_accesses")?;
    let mut connections = extract_rows(raw_obj, "connections")?;
    let mut credentials = extract_rows(raw_obj, "credentials")?;
    let mut offerings = extract_rows(raw_obj, "offerings")?;
    let mut deployments = extract_rows(raw_obj, "deployments")?;

    let creator_by_id = unique_index(&mut creators, "creator_id", "creators")?;
    for (index, creator) in creators.iter_mut().enumerate() {
        let name = validate_identifier(creator.get("name"), &format!("creators[{index}].name"))?;
        creator.insert("name".into(), Value::String(name));
    }

    for (collection, entities) in [
        ("models", &mut models),
        ("offerings", &mut offerings),
        ("connections", &mut connections),
        ("deployments", &mut deployments),
    ] {
        for (index, entity) in entities.iter_mut().enumerate() {
            if let Some(ip) = entity.get("inference_profile") {
                let validated = validate_inference_profile(
                    ip,
                    &format!("{collection}[{index}].inference_profile"),
                )?;
                entity.insert("inference_profile".into(), Value::Object(validated));
            }
        }
    }

    for connection in &connections {
        if let Some(rp) = connection.get("responses_profile") {
            if !matches!(rp.as_str(), Some("compatible" | "openai" | "codex")) {
                return Err(RoutingError::routing("invalid responses_profile")
                    .with_field("connections.responses_profile"));
            }
        }
        if let Some(tf) = connection.get("thinking_format") {
            let valid = tf.as_str().is_some_and(|s| {
                BUILTIN_THINKING_FORMATS.contains(&s)
                    || extra_thinking_formats.iter().any(|e| e == s)
            });
            if !valid {
                return Err(RoutingError::routing("invalid thinking_format")
                    .with_field("connections.thinking_format"));
            }
        }
    }

    let mut model_by_ref: BTreeMap<ModelRef, Map<String, Value>> = BTreeMap::new();
    for (index, mut model) in models.into_iter().enumerate() {
        let mval = Value::Object(model.clone());
        let model_ref = ModelRef::from_value(Some(&mval), &format!("models[{index}]"))?;
        if !creator_by_id.contains_key(&model_ref.creator_id) {
            return Err(RoutingError::routing(format!(
                "model references unknown creator {}",
                model_ref.creator_id
            ))
            .with_field(format!("models[{index}].creator_id")));
        }
        if model_by_ref.contains_key(&model_ref) {
            return Err(RoutingError::routing(format!(
                "duplicate model identity: {}/{}",
                model_ref.creator_id, model_ref.model_id
            ))
            .with_field("models"));
        }
        model.insert(
            "creator_id".into(),
            Value::String(model_ref.creator_id.clone()),
        );
        model.insert("model_id".into(), Value::String(model_ref.model_id.clone()));
        let dn = validate_identifier(
            model.get("display_name"),
            &format!("models[{index}].display_name"),
        )?;
        model.insert("display_name".into(), Value::String(dn));
        let caps = validate_string_set(
            model.get("capabilities"),
            &format!("models[{index}].capabilities"),
            Some(64),
        )?;
        model.insert(
            "capabilities".into(),
            Value::Array(caps.into_iter().map(Value::String).collect()),
        );
        let ctx = validate_positive_int(
            model.get("context_window"),
            &format!("models[{index}].context_window"),
        )?;
        model.insert("context_window".into(), Value::Number(ctx.into()));
        let Some(quality) = model.get("quality_rank").and_then(as_finite_f64) else {
            return Err(RoutingError::routing(format!(
                "models[{index}].quality_rank must be numeric"
            ))
            .with_field(format!("models[{index}].quality_rank")));
        };
        model.insert("quality_rank".into(), json_f64(quality));

        for derived in [
            "release_date",
            "official_pricing",
            "official_media_pricing",
            "official_media_profile",
        ] {
            model.shift_remove(derived);
        }
        if let Some(mp) = model.get("media_pricing") {
            let validated = validate_media_pricing(mp, &format!("models[{index}].media_pricing"))?;
            model.insert("media_pricing".into(), validated);
        }
        if let Some(mp) = model.get("media_profile") {
            let validated = validate_media_profile(mp, &format!("models[{index}].media_profile"))?;
            model.insert("media_profile".into(), validated);
        }
        validate_registration_metadata(&Value::Object(model.clone()))?;
        if let Some(mot) = model.get("max_output_tokens") {
            let validated =
                validate_positive_int(Some(mot), &format!("models[{index}].max_output_tokens"))?;
            model.insert("max_output_tokens".into(), Value::Number(validated.into()));
        }
        if let Some(prov) = model.get("metadata_provenance") {
            if !matches!(
                prov.as_str(),
                Some("official_catalog" | "upstream_reported" | "owner_override" | "unverified")
            ) {
                return Err(RoutingError::routing("invalid metadata_provenance")
                    .with_field(format!("models[{index}].metadata_provenance")));
            }
        }
        if let Some(rs) = model.get("registration_state") {
            if !matches!(
                rs.as_str(),
                Some("pending_metadata" | "pending_validation" | "ready" | "disabled")
            ) {
                return Err(RoutingError::routing("invalid registration_state")
                    .with_field(format!("models[{index}].registration_state")));
            }
        }
        if let Some(mk) = model.get("model_kind") {
            let valid_mk = mk.as_str().is_some_and(|s| VALID_MODEL_KINDS.contains(&s));
            if !valid_mk {
                return Err(RoutingError::routing("invalid model_kind")
                    .with_field(format!("models[{index}].model_kind")));
            }
        }
        if let Some(issues) = model.get("registration_issues") {
            let valid_issues = issues.as_array().is_some_and(|arr| {
                arr.len() <= 64
                    && arr
                        .iter()
                        .all(|item| item.as_str().is_some_and(|s| s.chars().count() <= 256))
            });
            if !valid_issues {
                return Err(RoutingError::routing("invalid registration_issues")
                    .with_field(format!("models[{index}].registration_issues")));
            }
        }
        apply_model_defaults(&mut model, None, defaults)?;
        ensure_reasoning_thinking_capability(&mut model);
        model_by_ref.insert(model_ref, model);
    }

    let mut alias_map = merge_trained_model_alias_rows(&mut model_by_ref);
    if !alias_map.is_empty() {
        model_by_ref.retain(|r, _| !alias_map.contains_key(r));
    }

    // Re-key sole legacy publisher-namespaced rows.
    let current_refs: Vec<ModelRef> = model_by_ref.keys().cloned().collect();
    for r in current_refs {
        let bare = strip_creator_namespace(&r.model_id);
        if bare == r.model_id || creator_family(&r.model_id) != Some(r.creator_id.as_str()) {
            continue;
        }
        let canonical = ModelRef {
            creator_id: r.creator_id.clone(),
            model_id: bare.clone(),
        };
        if canonical == r || model_by_ref.contains_key(&canonical) {
            continue;
        }
        let Some(mut row) = model_by_ref.remove(&r) else {
            continue;
        };
        row.insert("model_id".into(), Value::String(bare.clone()));
        if row.get("display_name").and_then(Value::as_str) == Some(r.model_id.as_str()) {
            row.insert("display_name".into(), Value::String(bare));
        }
        apply_model_defaults(&mut row, None, defaults)?;
        ensure_reasoning_thinking_capability(&mut row);
        model_by_ref.insert(canonical.clone(), row);
        for target in alias_map.values_mut() {
            if *target == r {
                *target = canonical.clone();
            }
        }
        alias_map.insert(r, canonical);
    }

    let provider_by_id = unique_index(&mut providers, "provider_id", "providers")?;
    for (index, provider) in providers.iter_mut().enumerate() {
        let name = validate_identifier(provider.get("name"), &format!("providers[{index}].name"))?;
        provider.insert("name".into(), Value::String(name));
        if !matches!(
            provider.get("scope").and_then(Value::as_str),
            Some("public" | "owner")
        ) {
            return Err(RoutingError::routing(format!(
                "providers[{index}].scope must be public or owner"
            ))
            .with_field(format!("providers[{index}].scope")));
        }
    }

    let access_by_id = unique_index(&mut accesses, "provider_access_id", "provider_accesses")?;
    let mut access_by_provider: BTreeSet<String> = BTreeSet::new();
    for (index, access) in accesses.iter_mut().enumerate() {
        let provider_id = validate_identifier(
            access.get("provider_id"),
            &format!("provider_accesses[{index}].provider_id"),
        )?;
        if !provider_by_id.contains_key(&provider_id) {
            return Err(RoutingError::routing(format!(
                "provider access references unknown provider {provider_id}"
            ))
            .with_field(format!("provider_accesses[{index}].provider_id")));
        }
        if !access_by_provider.insert(provider_id.clone()) {
            return Err(RoutingError::routing(format!(
                "an owner may have only one ProviderAccess for {provider_id}"
            ))
            .with_kind("duplicate_provider_access")
            .with_field("provider_accesses"));
        }
        access.insert("provider_id".into(), Value::String(provider_id));
        let enabled = py_truthy(access.get("enabled"));
        access.insert("enabled".into(), Value::Bool(enabled));
        if access
            .get("quota_policy")
            .and_then(as_plain_object)
            .is_none()
        {
            return Err(RoutingError::routing(format!(
                "provider_accesses[{index}].quota_policy must be an object"
            ))
            .with_field(format!("provider_accesses[{index}].quota_policy")));
        }
    }

    let connection_by_id = unique_index(&mut connections, "connection_id", "connections")?;
    for (index, connection) in connections.iter_mut().enumerate() {
        let access_id = validate_identifier(
            connection.get("provider_access_id"),
            &format!("connections[{index}].provider_access_id"),
        )?;
        if !access_by_id.contains_key(&access_id) {
            return Err(RoutingError::routing(format!(
                "connection references unknown provider access {access_id}"
            ))
            .with_field(format!("connections[{index}].provider_access_id")));
        }
        connection.insert("provider_access_id".into(), Value::String(access_id));
        let base_url = match connection.get("base_url").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() && s.chars().count() <= 2048 => {
                s.trim().trim_end_matches('/').to_owned()
            }
            _ => {
                return Err(RoutingError::routing(format!(
                    "connections[{index}].base_url is invalid"
                ))
                .with_field(format!("connections[{index}].base_url")));
            }
        };
        connection.insert("base_url".into(), Value::String(base_url.clone()));
        let priority = match connection.get("priority") {
            None => 100,
            Some(v) => {
                validate_non_negative_int(Some(v), &format!("connections[{index}].priority"))?
            }
        };
        connection.insert("priority".into(), Value::Number(priority.into()));
        let enabled = py_truthy(connection.get("enabled"));
        connection.insert("enabled".into(), Value::Bool(enabled));
        let normalized_headers =
            sanitise_extra_headers(connection.get("extra_headers")).map_err(|err| {
                RoutingError::routing(err).with_field(format!("connections[{index}].extra_headers"))
            })?;
        connection.insert("extra_headers".into(), Value::Object(normalized_headers));
        if let Some(loc_val) = connection.get("location").cloned() {
            if !loc_val.is_null() {
                let Some(loc) = as_plain_object(&loc_val) else {
                    return Err(RoutingError::routing(format!(
                        "connections[{index}].location must contain only node_id, service_id and transport"
                    ))
                    .with_field(format!("connections[{index}].location")));
                };
                if loc.len() != 3
                    || !loc.contains_key("node_id")
                    || !loc.contains_key("service_id")
                    || !loc.contains_key("transport")
                {
                    return Err(RoutingError::routing(format!(
                        "connections[{index}].location must contain only node_id, service_id and transport"
                    ))
                    .with_field(format!("connections[{index}].location")));
                }
                let node_id = validate_identifier(
                    loc.get("node_id"),
                    &format!("connections[{index}].location.node_id"),
                )?;
                let service_id = validate_identifier(
                    loc.get("service_id"),
                    &format!("connections[{index}].location.service_id"),
                )?;
                let transport = loc.get("transport").and_then(Value::as_str).unwrap_or("");
                if !matches!(transport, "direct" | "node_service" | "egress") {
                    return Err(RoutingError::routing(format!(
                        "connections[{index}].location.transport must be direct, node_service or egress"
                    ))
                    .with_field(format!("connections[{index}].location.transport")));
                }
                connection.insert(
                    "location".into(),
                    json!({
                        "node_id": node_id,
                        "service_id": service_id,
                        "transport": transport,
                    }),
                );
            }
        }
        if let Some(ext_val) = connection.get("external_runtime").cloned() {
            if !ext_val.is_null() {
                let Some(ext) = as_plain_object(&ext_val) else {
                    return Err(RoutingError::routing(format!(
                        "connections[{index}].external_runtime must contain only runtime and subscription"
                    ))
                    .with_field(format!("connections[{index}].external_runtime")));
                };
                if ext.len() != 2
                    || !ext.contains_key("runtime")
                    || !ext.contains_key("subscription")
                {
                    return Err(RoutingError::routing(format!(
                        "connections[{index}].external_runtime must contain only runtime and subscription"
                    ))
                    .with_field(format!("connections[{index}].external_runtime")));
                }
                if connection.get("protocol").and_then(Value::as_str) != Some("local_cli") {
                    return Err(RoutingError::routing(
                        "connections.external_runtime requires protocol local_cli",
                    )
                    .with_field(format!("connections[{index}].external_runtime")));
                }
                let runtime = validate_identifier(
                    ext.get("runtime"),
                    &format!("connections[{index}].external_runtime.runtime"),
                )?;
                let subscription = validate_identifier(
                    ext.get("subscription"),
                    &format!("connections[{index}].external_runtime.subscription"),
                )?;
                connection.insert(
                    "external_runtime".into(),
                    json!({
                        "runtime": runtime,
                        "subscription": subscription,
                    }),
                );
            }
        }
        if let Some(adapter_val) = connection.get("adapter").cloned() {
            if !adapter_val.is_null() {
                let Some(adapter) = as_plain_object(&adapter_val) else {
                    return Err(RoutingError::routing(format!(
                        "connections[{index}].adapter must contain only agent_id and port"
                    ))
                    .with_field(format!("connections[{index}].adapter")));
                };
                if adapter.len() != 2
                    || !adapter.contains_key("agent_id")
                    || !adapter.contains_key("port")
                {
                    return Err(RoutingError::routing(format!(
                        "connections[{index}].adapter must contain only agent_id and port"
                    ))
                    .with_field(format!("connections[{index}].adapter")));
                }
                let agent_id = validate_identifier(
                    adapter.get("agent_id"),
                    &format!("connections[{index}].adapter.agent_id"),
                )?;
                let Some(port) = adapter.get("port").and_then(as_exact_i64) else {
                    return Err(RoutingError::routing(format!(
                        "connections[{index}].adapter.port is invalid"
                    ))
                    .with_field(format!("connections[{index}].adapter.port")));
                };
                if !(1..=65_535).contains(&port) {
                    return Err(RoutingError::routing(format!(
                        "connections[{index}].adapter.port is invalid"
                    ))
                    .with_field(format!("connections[{index}].adapter.port")));
                }
                let parsed = Url::parse(&base_url).map_err(|_| {
                    RoutingError::routing(format!(
                        "connections[{index}].base_url has an invalid port"
                    ))
                    .with_field(format!("connections[{index}].base_url"))
                })?;
                let base_port = explicit_url_port(&base_url, &parsed).map(i64::from);
                let host = parsed
                    .host_str()
                    .map(|h| h.trim_start_matches('[').trim_end_matches(']'));
                let protocol_ok = matches!(
                    connection.get("protocol").and_then(Value::as_str),
                    Some("openai" | "openai_chat")
                );
                if parsed.scheme() != "http"
                    || !matches!(host, Some("127.0.0.1" | "localhost" | "::1"))
                    || base_port != Some(port)
                    || !protocol_ok
                {
                    return Err(RoutingError::routing(
                        "desktop adapter connections require an OpenAI loopback URL whose port matches adapter.port",
                    )
                    .with_kind("desktop_adapter_connection_invalid")
                    .with_field(format!("connections[{index}]")));
                }
                connection.insert(
                    "adapter".into(),
                    json!({"agent_id": agent_id, "port": port}),
                );
            }
        }
    }

    unique_index(&mut credentials, "credential_id", "credentials")?;
    for (index, credential) in credentials.iter_mut().enumerate() {
        let access_id = validate_identifier(
            credential.get("provider_access_id"),
            &format!("credentials[{index}].provider_access_id"),
        )?;
        let Some(&access_idx) = access_by_id.get(&access_id) else {
            return Err(RoutingError::routing(format!(
                "credential references unknown provider access {access_id}"
            ))
            .with_field(format!("credentials[{index}].provider_access_id")));
        };
        credential.insert(
            "provider_access_id".into(),
            Value::String(access_id.clone()),
        );
        credential.shift_remove("experiment_reserved_for");
        let kind = credential
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !matches!(
            kind.as_str(),
            "api_key" | "oauth" | "local_identity" | "subscription"
        ) {
            return Err(
                RoutingError::routing(format!("credentials[{index}].kind is invalid"))
                    .with_field(format!("credentials[{index}].kind")),
            );
        }
        let enabled = py_truthy(credential.get("enabled"));
        credential.insert("enabled".into(), Value::Bool(enabled));
        let secret_reference = match credential.get("secret_reference") {
            None => String::new(),
            Some(Value::String(s)) if s.chars().count() <= 256 => s.clone(),
            _ => {
                return Err(RoutingError::routing(format!(
                    "credentials[{index}].secret_reference is invalid"
                ))
                .with_field(format!("credentials[{index}].secret_reference")));
            }
        };
        if secret_reference.trim().starts_with("oauth_") {
            return Err(RoutingError::routing(
                "Private subscription reference is not a generic route credential",
            ));
        }
        if kind != "local_identity" && secret_reference.is_empty() {
            return Err(RoutingError::routing(format!(
                "credentials[{index}] requires a secret_reference"
            ))
            .with_field(format!("credentials[{index}].secret_reference")));
        }
        let auth_val = credential.get("authorization").cloned();
        let Some(authorization) = auth_val.as_ref().and_then(as_plain_object) else {
            return Err(RoutingError::routing(format!(
                "credentials[{index}].authorization must be an object"
            ))
            .with_field(format!("credentials[{index}].authorization")));
        };
        let connection_ids = validate_string_set(
            authorization.get("connection_ids"),
            &format!("credentials[{index}].authorization.connection_ids"),
            None,
        )?;
        for cid in &connection_ids {
            let valid = connection_by_id.get(cid).is_some_and(|&cidx| {
                connections[cidx]
                    .get("provider_access_id")
                    .and_then(Value::as_str)
                    == Some(access_id.as_str())
            });
            if !valid {
                return Err(RoutingError::routing(format!(
                    "credential authorization crosses provider access at {cid}"
                ))
                .with_kind("credential_authorization_scope_violation")
                .with_field(format!("credentials[{index}].authorization.connection_ids")));
            }
        }
        let Some(raw_models) = authorization.get("models").and_then(Value::as_array) else {
            return Err(RoutingError::routing(format!(
                "credentials[{index}].authorization.models must be an array"
            ))
            .with_field(format!("credentials[{index}].authorization.models")));
        };
        let mut seen_sources: BTreeSet<ModelRef> = BTreeSet::new();
        let mut seen_models: BTreeMap<ModelRef, Map<String, Value>> = BTreeMap::new();
        for (model_index, raw_grant) in raw_models.iter().enumerate() {
            let Some(gobj) = as_plain_object(raw_grant) else {
                return Err(RoutingError::routing(format!(
                    "credentials[{index}].authorization.models[{model_index}] must be an object"
                ))
                .with_field(format!(
                    "credentials[{index}].authorization.models[{model_index}]"
                )));
            };
            let mut unknown_keys: Vec<String> = gobj
                .keys()
                .filter(|k| {
                    !matches!(
                        k.as_str(),
                        "creator_id" | "model_id" | "excluded_wire_model_ids"
                    )
                })
                .map(|k| py_repr_str(k))
                .collect();
            if !unknown_keys.is_empty() {
                unknown_keys.sort();
                return Err(RoutingError::routing(format!(
                    "credentials[{index}].authorization.models[{model_index}] carries unknown fields: [{}]",
                    unknown_keys.join(", ")
                ))
                .with_field(format!(
                    "credentials[{index}].authorization.models[{model_index}]"
                )));
            }
            let source_ref = ModelRef::from_value(
                Some(raw_grant),
                &format!("credentials[{index}].authorization.models[{model_index}]"),
            )?;
            if !seen_sources.insert(source_ref.clone()) {
                return Err(RoutingError::routing(
                    "credential authorization contains a duplicate model",
                )
                .with_field(format!("credentials[{index}].authorization.models")));
            }
            let resolved_ref = alias_map.get(&source_ref).unwrap_or(&source_ref).clone();
            if !model_by_ref.contains_key(&resolved_ref) {
                return Err(RoutingError::routing(format!(
                    "credential authorization references unknown model ModelRef(creator_id={}, model_id={})",
                    py_repr_str(&source_ref.creator_id),
                    py_repr_str(&source_ref.model_id)
                ))
                .with_field(format!(
                    "credentials[{index}].authorization.models[{model_index}]"
                )));
            }
            let empty_arr = Value::Array(Vec::new());
            let raw_excl = match gobj.get("excluded_wire_model_ids") {
                None | Some(Value::Null) => &empty_arr,
                Some(v) => v,
            };
            let excluded = validate_string_set(
                Some(raw_excl),
                &format!(
                    "credentials[{index}].authorization.models[{model_index}].excluded_wire_model_ids"
                ),
                None,
            )?;
            if let Some(existing) = seen_models.get_mut(&resolved_ref) {
                let mut merged: BTreeSet<String> = existing
                    .get("excluded_wire_model_ids")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                merged.extend(excluded);
                if !merged.is_empty() {
                    existing.insert(
                        "excluded_wire_model_ids".into(),
                        Value::Array(merged.into_iter().map(Value::String).collect()),
                    );
                }
                continue;
            }
            let mut grant = Map::new();
            grant.insert(
                "creator_id".into(),
                Value::String(resolved_ref.creator_id.clone()),
            );
            grant.insert(
                "model_id".into(),
                Value::String(resolved_ref.model_id.clone()),
            );
            if !excluded.is_empty() {
                grant.insert(
                    "excluded_wire_model_ids".into(),
                    Value::Array(excluded.into_iter().map(Value::String).collect()),
                );
            }
            seen_models.insert(resolved_ref, grant);
        }
        let sorted_models: Vec<Value> = seen_models.into_values().map(Value::Object).collect();
        let mut new_auth = Map::new();
        new_auth.insert(
            "connection_ids".into(),
            Value::Array(connection_ids.into_iter().map(Value::String).collect()),
        );
        new_auth.insert("models".into(), Value::Array(sorted_models));
        if let Some(raw_offering_ids) = authorization.get("offering_ids") {
            if !raw_offering_ids.is_null() {
                let offering_ids = validate_string_set(
                    Some(raw_offering_ids),
                    &format!("credentials[{index}].authorization.offering_ids"),
                    None,
                )?;
                new_auth.insert(
                    "offering_ids".into(),
                    Value::Array(offering_ids.into_iter().map(Value::String).collect()),
                );
            }
        }
        if let Some(cag) = authorization.get("codex_account_grants") {
            let field = format!("credentials[{index}].authorization.codex_account_grants");
            let access_provider = accesses[access_idx]
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if access_provider != "oauth_codex" || kind != "oauth" {
                return Err(RoutingError::routing(format!(
                    "{field} requires the managed Codex OAuth credential"
                ))
                .with_field(field));
            }
            let scoped = normalize_codex_account_grants(cag, &field)?;
            if !scoped.is_empty() {
                new_auth.insert("codex_account_grants".into(), Value::Object(scoped));
            }
        }
        credential.insert("authorization".into(), Value::Object(new_auth));
        if credential
            .get("quota_policy")
            .and_then(as_plain_object)
            .is_none()
        {
            return Err(RoutingError::routing(format!(
                "credentials[{index}].quota_policy must be an object"
            ))
            .with_field(format!("credentials[{index}].quota_policy")));
        }
    }

    let offering_by_id = unique_index(&mut offerings, "offering_id", "offerings")?;
    for (index, offering) in offerings.iter_mut().enumerate() {
        let access_id = validate_identifier(
            offering.get("provider_access_id"),
            &format!("offerings[{index}].provider_access_id"),
        )?;
        let Some(&access_idx) = access_by_id.get(&access_id) else {
            return Err(RoutingError::routing(format!(
                "offering references unknown provider access {access_id}"
            ))
            .with_field(format!("offerings[{index}].provider_access_id")));
        };
        offering.insert(
            "provider_access_id".into(),
            Value::String(access_id.clone()),
        );
        let state = offering
            .get("identity_state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !matches!(state.as_str(), "confirmed" | "pending_identity") {
            return Err(RoutingError::routing(format!(
                "offerings[{index}].identity_state is invalid"
            ))
            .with_field(format!("offerings[{index}].identity_state")));
        }
        let mut capabilities = validate_string_set(
            offering.get("capabilities"),
            &format!("offerings[{index}].capabilities"),
            Some(64),
        )?;
        let mut context_window = validate_positive_int(
            offering.get("context_window"),
            &format!("offerings[{index}].context_window"),
        )?;
        apply_inherited_model_fields_val(offering, None)?;
        let mut official_caps_set: BTreeSet<String> = BTreeSet::new();
        if state == "confirmed" {
            if offering.contains_key("pending_model_id") {
                return Err(RoutingError::routing(
                    "confirmed offering cannot carry pending_model_id",
                )
                .with_field(format!("offerings[{index}].pending_model_id")));
            }
            let source_ref =
                ModelRef::from_value(offering.get("model"), &format!("offerings[{index}].model"))?;
            let resolved_ref = alias_map.get(&source_ref).unwrap_or(&source_ref).clone();
            let Some(official) = model_by_ref.get(&resolved_ref) else {
                return Err(RoutingError::routing(format!(
                    "offering references unknown model {}/{}",
                    source_ref.creator_id, source_ref.model_id
                ))
                .with_field(format!("offerings[{index}].model")));
            };
            apply_inherited_model_fields_val(offering, Some(official))?;
            capabilities = validate_string_set(
                offering.get("capabilities"),
                &format!("offerings[{index}].capabilities"),
                Some(64),
            )?;
            context_window = offering
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(context_window);
            if let Some(arr) = official.get("capabilities").and_then(Value::as_array) {
                for c in arr {
                    if let Some(s) = c.as_str() {
                        official_caps_set.insert(s.to_owned());
                    }
                }
            }
            let unsupported: Vec<String> = capabilities
                .iter()
                .filter(|c| {
                    !official_caps_set.contains(*c) && !MANAGED_TIER_TAGS.contains(&c.as_str())
                })
                .map(|c| py_repr_str(c))
                .collect();
            if !unsupported.is_empty() {
                return Err(RoutingError::routing(format!(
                    "offering claims capabilities absent from the official model: [{}]",
                    unsupported.join(", ")
                ))
                .with_kind("offering_capability_expansion")
                .with_field(format!("offerings[{index}].capabilities")));
            }
            let official_ctx = official
                .get("context_window")
                .and_then(as_exact_i64)
                .unwrap_or(0);
            if context_window > official_ctx {
                return Err(RoutingError::routing(
                    "offering context_window exceeds the official model limit",
                )
                .with_kind("offering_context_expansion")
                .with_field(format!("offerings[{index}].context_window")));
            }
            offering.insert("model".into(), resolved_ref.public_json());
        } else {
            if offering.contains_key("model") {
                return Err(RoutingError::routing(
                    "pending_identity offering cannot carry an official model reference",
                )
                .with_field(format!("offerings[{index}].model")));
            }
            let pending = validate_identifier(
                offering.get("pending_model_id"),
                &format!("offerings[{index}].pending_model_id"),
            )?;
            offering.insert("pending_model_id".into(), Value::String(pending));
        }
        offering.insert(
            "capabilities".into(),
            Value::Array(capabilities.into_iter().map(Value::String).collect()),
        );
        let provider_id = accesses[access_idx]
            .get("provider_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(cc) = offering.get("catalog_capabilities").cloned() {
            if provider_id != "oauth_codex" {
                return Err(RoutingError::routing(
                    "catalog_capabilities belongs only to managed Codex Offerings",
                )
                .with_field(format!("offerings[{index}].catalog_capabilities")));
            }
            let catalog_caps = validate_string_set(
                Some(&cc),
                &format!("offerings[{index}].catalog_capabilities"),
                Some(64),
            )?;
            if state == "confirmed" && catalog_caps.iter().any(|c| !official_caps_set.contains(c)) {
                return Err(RoutingError::routing(
                    "catalog capabilities exceed the official model",
                )
                .with_kind("offering_capability_expansion")
                .with_field(format!("offerings[{index}].catalog_capabilities")));
            }
            offering.insert(
                "catalog_capabilities".into(),
                Value::Array(catalog_caps.into_iter().map(Value::String).collect()),
            );
        }
        offering.insert(
            "context_window".into(),
            Value::Number(context_window.into()),
        );
        if let Some(ccw) = offering.get("catalog_context_window").cloned() {
            if provider_id != "oauth_codex" {
                return Err(RoutingError::routing(
                    "catalog_context_window belongs only to managed Codex Offerings",
                )
                .with_field(format!("offerings[{index}].catalog_context_window")));
            }
            let validated_ccw = validate_positive_int(
                Some(&ccw),
                &format!("offerings[{index}].catalog_context_window"),
            )?;
            offering.insert(
                "catalog_context_window".into(),
                Value::Number(validated_ccw.into()),
            );
        }
        let enabled = py_truthy(offering.get("enabled"));
        let stale = py_truthy(offering.get("stale"));
        offering.insert("enabled".into(), Value::Bool(enabled));
        offering.insert("stale".into(), Value::Bool(stale));
        if let Some(ft) = offering.get("free_tier") {
            let Some(ft_bool) = ft.as_bool() else {
                return Err(RoutingError::routing(format!(
                    "offerings[{index}].free_tier must be a boolean"
                ))
                .with_field(format!("offerings[{index}].free_tier")));
            };
            offering.insert("free_tier".into(), Value::Bool(ft_bool));
        }
        if let Some(st) = offering.get("service_tier") {
            let Some(st_str) = st.as_str().filter(|s| VALID_SERVICE_TIERS.contains(s)) else {
                return Err(RoutingError::routing(format!(
                    "offerings[{index}].service_tier is invalid"
                ))
                .with_field(format!("offerings[{index}].service_tier")));
            };
            let st_owned = st_str.to_owned();
            if st_owned == "free" {
                offering.insert("free_tier".into(), Value::Bool(true));
            } else if offering.get("free_tier").and_then(Value::as_bool) == Some(true) {
                return Err(RoutingError::routing(format!(
                    "offerings[{index}].service_tier '{st_owned}' conflicts with free_tier=true"
                ))
                .with_kind("service_tier_conflict")
                .with_field(format!("offerings[{index}].service_tier")));
            }
        }
        if let Some(es) = offering.get("enablement_source") {
            let valid_es = es
                .as_str()
                .is_some_and(|s| VALID_ENABLEMENT_SOURCES.contains(&s));
            if !valid_es {
                return Err(RoutingError::routing(format!(
                    "offerings[{index}].enablement_source is invalid"
                ))
                .with_field(format!("offerings[{index}].enablement_source")));
            }
        }
        if let Some(mk) = offering.get("model_kind") {
            let valid_mk = mk.as_str().is_some_and(|s| VALID_MODEL_KINDS.contains(&s));
            if !valid_mk {
                return Err(RoutingError::routing(format!(
                    "offerings[{index}].model_kind is invalid"
                ))
                .with_field(format!("offerings[{index}].model_kind")));
            }
        }
        if let Some(mot) = offering.get("max_output_tokens") {
            let validated =
                validate_positive_int(Some(mot), &format!("offerings[{index}].max_output_tokens"))?;
            offering.insert("max_output_tokens".into(), Value::Number(validated.into()));
        }
        if let Some(prov) = offering.get("metadata_provenance") {
            if !matches!(
                prov.as_str(),
                Some("official_catalog" | "upstream_reported" | "owner_override" | "unverified")
            ) {
                return Err(RoutingError::routing("invalid metadata_provenance")
                    .with_field(format!("offerings[{index}].metadata_provenance")));
            }
        }
        if let Some(udn) = offering.get("upstream_display_name") {
            let Some(s) = udn
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().count() <= 256)
            else {
                return Err(RoutingError::routing(format!(
                    "offerings[{index}].upstream_display_name must be a non-empty string <= 256 chars"
                ))
                .with_field(format!("offerings[{index}].upstream_display_name")));
            };
            offering.insert("upstream_display_name".into(), Value::String(s.to_owned()));
        }
        let priority = match offering.get("priority") {
            None => 100,
            Some(v) => validate_non_negative_int(Some(v), &format!("offerings[{index}].priority"))?,
        };
        offering.insert("priority".into(), Value::Number(priority.into()));
    }

    for (index, credential) in credentials.iter().enumerate() {
        let access_id = credential
            .get("provider_access_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(offering_ids) = credential
            .get("authorization")
            .and_then(as_plain_object)
            .and_then(|a| a.get("offering_ids"))
            .and_then(Value::as_array)
        {
            for oid_val in offering_ids {
                let oid = oid_val.as_str().unwrap_or("");
                let valid = offering_by_id.get(oid).is_some_and(|&oidx| {
                    offerings[oidx]
                        .get("provider_access_id")
                        .and_then(Value::as_str)
                        == Some(access_id)
                });
                if !valid {
                    return Err(RoutingError::routing(format!(
                        "credential authorization references unknown or cross-access offering {oid}"
                    ))
                    .with_kind("credential_authorization_scope_violation")
                    .with_field(format!("credentials[{index}].authorization.offering_ids")));
                }
            }
        }
    }

    unique_index(&mut deployments, "deployment_id", "deployments")?;
    let mut wire_ids_by_access: BTreeSet<(String, String)> = BTreeSet::new();
    for (index, deployment) in deployments.iter_mut().enumerate() {
        let offering_id = validate_identifier(
            deployment.get("offering_id"),
            &format!("deployments[{index}].offering_id"),
        )?;
        let connection_id = validate_identifier(
            deployment.get("connection_id"),
            &format!("deployments[{index}].connection_id"),
        )?;
        let (Some(&oidx), Some(&cidx)) = (
            offering_by_id.get(&offering_id),
            connection_by_id.get(&connection_id),
        ) else {
            return Err(RoutingError::routing(
                "deployment references unknown offering or connection",
            )
            .with_field(format!("deployments[{index}]")));
        };
        let off_access = offerings[oidx]
            .get("provider_access_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let conn_access = connections[cidx]
            .get("provider_access_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if off_access != conn_access {
            return Err(RoutingError::routing(
                "deployment connection and offering belong to different ProviderAccess resources",
            )
            .with_kind("deployment_scope_violation")
            .with_field(format!("deployments[{index}]")));
        }
        let wire_model_id = validate_identifier(
            deployment.get("wire_model_id"),
            &format!("deployments[{index}].wire_model_id"),
        )?;
        let wire_key = (off_access.to_owned(), wire_model_id.clone());
        if !wire_ids_by_access.insert(wire_key) {
            return Err(RoutingError::routing(format!(
                "wire_model_id {} maps to more than one Deployment in a provider",
                py_repr_str(&wire_model_id)
            ))
            .with_kind("duplicate_wire_model_id")
            .with_field(format!("deployments[{index}].wire_model_id")));
        }
        deployment.insert("offering_id".into(), Value::String(offering_id));
        deployment.insert("connection_id".into(), Value::String(connection_id));
        deployment.insert("wire_model_id".into(), Value::String(wire_model_id));
        if let Some(ft) = deployment.get("free_tier") {
            let Some(ft_bool) = ft.as_bool() else {
                return Err(RoutingError::routing(format!(
                    "deployments[{index}].free_tier must be a boolean"
                ))
                .with_field(format!("deployments[{index}].free_tier")));
            };
            deployment.insert("free_tier".into(), Value::Bool(ft_bool));
        }
        if let Some(st) = deployment.get("service_tier") {
            let Some(st_str) = st.as_str().filter(|s| VALID_SERVICE_TIERS.contains(s)) else {
                return Err(RoutingError::routing(format!(
                    "deployments[{index}].service_tier is invalid"
                ))
                .with_field(format!("deployments[{index}].service_tier")));
            };
            let st_owned = st_str.to_owned();
            if st_owned == "free" {
                deployment.insert("free_tier".into(), Value::Bool(true));
            } else if deployment.get("free_tier").and_then(Value::as_bool) == Some(true) {
                return Err(RoutingError::routing(format!(
                    "deployments[{index}].service_tier '{st_owned}' conflicts with free_tier=true"
                ))
                .with_kind("service_tier_conflict")
                .with_field(format!("deployments[{index}].service_tier")));
            }
        }
        if let Some(ew_val) = deployment.get("effort_wire_ids").cloned() {
            if ew_val.is_null() {
                deployment.shift_remove("effort_wire_ids");
            } else {
                let Some(ew_obj) = as_plain_object(&ew_val) else {
                    return Err(RoutingError::routing(format!(
                        "deployments[{index}].effort_wire_ids must be an object"
                    ))
                    .with_field(format!("deployments[{index}].effort_wire_ids")));
                };
                if ew_obj.len() > 16 {
                    return Err(RoutingError::routing(format!(
                        "deployments[{index}].effort_wire_ids exceeds maximum 16 entries"
                    ))
                    .with_field(format!("deployments[{index}].effort_wire_ids")));
                }
                let mut normalized_ew = Map::new();
                for (ek, ev) in ew_obj {
                    let valid_key = !ek.is_empty()
                        && ek.len() <= 64
                        && ek
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
                    if !valid_key {
                        return Err(RoutingError::routing(format!(
                            "deployments[{index}].effort_wire_ids key is invalid"
                        ))
                        .with_field(format!("deployments[{index}].effort_wire_ids")));
                    }
                    let wire = validate_identifier(
                        Some(ev),
                        &format!("deployments[{index}].effort_wire_ids.{ek}"),
                    )?;
                    normalized_ew.insert(ek.clone(), Value::String(wire));
                }
                if normalized_ew.is_empty() {
                    deployment.shift_remove("effort_wire_ids");
                } else {
                    deployment.insert("effort_wire_ids".into(), Value::Object(normalized_ew));
                }
            }
        }
        if let Some(mot) = deployment.get("max_output_tokens").cloned() {
            if !mot.is_null() {
                let v = validate_positive_int(
                    Some(&mot),
                    &format!("deployments[{index}].max_output_tokens"),
                )?;
                if v > 1_000_000 {
                    return Err(RoutingError::routing(
                        "deployment max_output_tokens exceeds the hard ceiling",
                    )
                    .with_field(format!("deployments[{index}].max_output_tokens")));
                }
                deployment.insert("max_output_tokens".into(), Value::Number(v.into()));
            }
        }
        let priority = match deployment.get("priority") {
            None => 100,
            Some(v) => {
                validate_non_negative_int(Some(v), &format!("deployments[{index}].priority"))?
            }
        };
        deployment.insert("priority".into(), Value::Number(priority.into()));
        let dep_headers =
            sanitise_extra_headers(deployment.get("extra_headers")).map_err(|err| {
                RoutingError::routing(err).with_field(format!("deployments[{index}].extra_headers"))
            })?;
        for name in dep_headers.keys() {
            if is_credential_header(name) {
                return Err(RoutingError::routing(format!(
                    "Deployment header {} carries credential material; store it on the encrypted Credential instead",
                    py_repr_str(name)
                ))
                .with_field(format!("deployments[{index}].extra_headers")));
            }
        }
        if dep_headers.is_empty() {
            deployment.shift_remove("extra_headers");
        } else {
            deployment.insert("extra_headers".into(), Value::Object(dep_headers));
        }
        if let Some(en) = deployment.get("enabled") {
            if !en.is_boolean() {
                return Err(
                    RoutingError::routing("legacy Deployment.enabled must be a boolean")
                        .with_field(format!("deployments[{index}].enabled")),
                );
            }
            deployment.shift_remove("enabled");
        }
        if !matches!(
            deployment
                .get("identity_confidence")
                .and_then(Value::as_str),
            Some("high" | "medium" | "low" | "pending")
        ) {
            return Err(RoutingError::routing(format!(
                "deployments[{index}].identity_confidence is invalid"
            ))
            .with_field(format!("deployments[{index}].identity_confidence")));
        }
        if !matches!(
            deployment.get("probe_status").and_then(Value::as_str),
            Some("passed" | "failed" | "unprobed" | "stale")
        ) {
            return Err(RoutingError::routing(format!(
                "deployments[{index}].probe_status is invalid"
            ))
            .with_field(format!("deployments[{index}].probe_status")));
        }
    }

    creators.sort_by(|a, b| {
        a.get("creator_id")
            .and_then(Value::as_str)
            .cmp(&b.get("creator_id").and_then(Value::as_str))
    });
    providers.sort_by(|a, b| {
        a.get("provider_id")
            .and_then(Value::as_str)
            .cmp(&b.get("provider_id").and_then(Value::as_str))
    });
    accesses.sort_by(|a, b| {
        a.get("provider_access_id")
            .and_then(Value::as_str)
            .cmp(&b.get("provider_access_id").and_then(Value::as_str))
    });
    connections.sort_by(|a, b| {
        a.get("connection_id")
            .and_then(Value::as_str)
            .cmp(&b.get("connection_id").and_then(Value::as_str))
    });
    credentials.sort_by(|a, b| {
        a.get("credential_id")
            .and_then(Value::as_str)
            .cmp(&b.get("credential_id").and_then(Value::as_str))
    });
    offerings.sort_by(|a, b| {
        a.get("offering_id")
            .and_then(Value::as_str)
            .cmp(&b.get("offering_id").and_then(Value::as_str))
    });
    deployments.sort_by(|a, b| {
        a.get("deployment_id")
            .and_then(Value::as_str)
            .cmp(&b.get("deployment_id").and_then(Value::as_str))
    });

    let mut result = Map::new();
    result.insert(
        "contract_version".into(),
        Value::String(CONTRACT_VERSION.into()),
    );
    result.insert("revision".into(), Value::Number(normalized_revision.into()));
    result.insert(
        "creators".into(),
        Value::Array(creators.into_iter().map(Value::Object).collect()),
    );
    result.insert(
        "models".into(),
        Value::Array(model_by_ref.into_values().map(Value::Object).collect()),
    );
    result.insert(
        "providers".into(),
        Value::Array(providers.into_iter().map(Value::Object).collect()),
    );
    result.insert(
        "provider_accesses".into(),
        Value::Array(accesses.into_iter().map(Value::Object).collect()),
    );
    result.insert(
        "connections".into(),
        Value::Array(connections.into_iter().map(Value::Object).collect()),
    );
    result.insert(
        "credentials".into(),
        Value::Array(credentials.into_iter().map(Value::Object).collect()),
    );
    result.insert(
        "offerings".into(),
        Value::Array(offerings.into_iter().map(Value::Object).collect()),
    );
    result.insert(
        "deployments".into(),
        Value::Array(deployments.into_iter().map(Value::Object).collect()),
    );

    if let Some(sa) = raw_obj.get("subscription_accounts") {
        result.insert(
            "subscription_accounts".into(),
            Value::Array(normalize_accounts(sa)?),
        );
    }
    if let Some(st) = raw_obj.get("subscription_tiers") {
        result.insert(
            "subscription_tiers".into(),
            Value::Object(normalize_subscription_tiers(st)?),
        );
    }
    if raw_obj.contains_key("revocation_history") {
        result.insert(
            "revocation_history".into(),
            Value::Array(normalize_revocation_history(raw_obj)?),
        );
    }
    if raw_obj.contains_key("codex_seen_history") {
        result.insert(
            "codex_seen_history".into(),
            Value::Array(normalize_codex_seen_history(raw_obj)?),
        );
    }
    if let Some(mig) = raw_obj.get("migration") {
        let Some(mobj) = as_plain_object(mig) else {
            return Err(
                RoutingError::routing("migration must be an object").with_field("migration")
            );
        };
        result.insert("migration".into(), Value::Object(mobj.clone()));
    }

    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_doc() -> Value {
        json!({
            "contract_version": CONTRACT_VERSION,
            "revision": 1,
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"}
            ],
            "models": [
                {
                    "creator_id": "openai",
                    "model_id": "gpt-5.4",
                    "display_name": "GPT 5.4",
                    "capabilities": ["vision", "chat"],
                    "context_window": 128_000,
                    "quality_rank": 95,
                    "release_date": "2026-01-01",
                    "official_pricing": {"input": 1.0}
                }
            ],
            "providers": [
                {"provider_id": "openai", "name": "OpenAI", "scope": "public"},
                {"provider_id": "openrouter", "name": "OpenRouter", "scope": "public"},
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-oa", "provider_id": "openai", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true, "quota_policy": {}},
            ],
            "connections": [
                {
                    "connection_id": "c-oa",
                    "provider_access_id": "pa-oa",
                    "base_url": "https://api.openai.com/v1/",
                    "protocol": "openai",
                    "enabled": true,
                    "extra_headers": {"X-App": "Tofu"}
                },
                {
                    "connection_id": "c-or",
                    "provider_access_id": "pa-or",
                    "base_url": "https://openrouter.ai/api/v1",
                    "protocol": "openai",
                    "enabled": true,
                    "extra_headers": {}
                }
            ],
            "credentials": [
                {
                    "credential_id": "k-oa",
                    "provider_access_id": "pa-oa",
                    "kind": "api_key",
                    "secret_reference": "mrs_oa_1",
                    "enabled": true,
                    "experiment_reserved_for": "stale-field",
                    "quota_policy": {},
                    "authorization": {
                        "connection_ids": ["c-oa"],
                        "models": [{"creator_id": "openai", "model_id": "gpt-5.4"}]
                    }
                }
            ],
            "offerings": [
                {
                    "offering_id": "off-oa",
                    "provider_access_id": "pa-oa",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": "gpt-5.4"},
                    "inherited_model_fields": ["context_window", "capabilities"],
                    "capabilities": ["chat"],
                    "context_window": 32_768,
                    "enabled": true
                }
            ],
            "deployments": [
                {
                    "deployment_id": "dep-oa",
                    "offering_id": "off-oa",
                    "connection_id": "c-oa",
                    "wire_model_id": "gpt-5.4",
                    "identity_confidence": "high",
                    "probe_status": "passed",
                    "priority": 1
                }
            ]
        })
    }

    #[test]
    fn parse_native_model_selection_accepts_structured_refs_and_rejects_legacy_and_scope_errors() {
        let model_sel = parse_native_model_selection(&json!({
            "model": {"creator_id": "openai", "model_id": "gpt-5.4"},
            "routing": {"preferred_provider_id": "openai", "required_context": 32000}
        }))
        .unwrap();
        assert_eq!(
            model_sel.model,
            Some(ModelRef {
                creator_id: "openai".into(),
                model_id: "gpt-5.4".into(),
            })
        );
        assert_eq!(model_sel.provider_offering, None);
        assert_eq!(model_sel.preferred_provider_id, "openai");

        let off_sel = parse_native_model_selection(&json!({
            "model": {"provider_id": "openrouter", "offering_id": "off-1"},
            "routing": {"preferred_provider_id": "openrouter"}
        }))
        .unwrap();
        assert_eq!(off_sel.model, None);
        assert_eq!(
            off_sel.provider_offering,
            Some(ProviderOfferingRef {
                provider_id: "openrouter".into(),
                offering_id: "off-1".into(),
            })
        );

        // Legacy inline provider block rejected.
        let inline_err = parse_native_model_selection(&json!({
            "provider": {"base_url": "https://x"},
            "model": {"creator_id": "openai", "model_id": "gpt-5.4"}
        }))
        .unwrap_err();
        assert_eq!(inline_err.kind, "legacy_inline_provider_removed");
        assert_eq!(inline_err.field, "provider");

        // Legacy model@provider string rejected.
        let at_err = parse_native_model_selection(&json!({"model": "gpt-5@openai"})).unwrap_err();
        assert_eq!(at_err.kind, "legacy_model_selector_removed");
        assert_eq!(at_err.field, "model");

        // Bare string model rejected.
        let str_err = parse_native_model_selection(&json!({"model": "gpt-5"})).unwrap_err();
        assert_eq!(str_err.kind, "structured_model_ref_required");
        assert_eq!(str_err.field, "model");

        // Mixed or extra keys in model rejected.
        let mix_err = parse_native_model_selection(&json!({
            "model": {"creator_id": "openai", "model_id": "gpt-5", "provider_id": "openai"}
        }))
        .unwrap_err();
        assert_eq!(mix_err.field, "model");
        assert!(mix_err.message.contains("creator_id+model_id"));

        // Unknown routing field rejected.
        let unk_routing = parse_native_model_selection(&json!({
            "model": {"creator_id": "openai", "model_id": "gpt-5"},
            "routing": {"secret_knob": 1}
        }))
        .unwrap_err();
        assert_eq!(unk_routing.field, "routing");
        assert_eq!(unk_routing.message, "unknown routing fields: secret_knob");

        // Provider-scoped offering preferring a different provider -> provider_scope_violation.
        let scope_err = parse_native_model_selection(&json!({
            "model": {"provider_id": "openrouter", "offering_id": "off-1"},
            "routing": {"preferred_provider_id": "openai"}
        }))
        .unwrap_err();
        assert_eq!(scope_err.kind, "provider_scope_violation");
        assert_eq!(scope_err.field, "routing.preferred_provider_id");
    }

    #[test]
    fn normalize_document_canonicalizes_strips_derived_fields_and_refuses_secrets_and_legacy() {
        let defaults = ModelDefaultsTable::default();
        let norm = normalize_document(&valid_doc(), Some(7), &defaults, &[]).unwrap();
        assert_eq!(norm["revision"], 7);
        // Trailing slash stripped from base_url.
        assert_eq!(
            norm["connections"][0]["base_url"],
            "https://api.openai.com/v1"
        );
        // Derived fields stripped from model; legacy experiment_reserved_for stripped from credential.
        assert!(norm["models"][0].get("release_date").is_none());
        assert!(norm["models"][0].get("official_pricing").is_none());
        assert!(norm["credentials"][0]
            .get("experiment_reserved_for")
            .is_none());
        // Inherited fields refreshed from model (capabilities sorted, context_window upgraded to 128000).
        assert_eq!(
            norm["offerings"][0]["capabilities"],
            json!(["chat", "vision"])
        );
        assert_eq!(norm["offerings"][0]["context_window"], 128_000);
        assert_eq!(
            norm["offerings"][0]["inherited_model_fields"],
            json!(["capabilities", "context_window"])
        );

        // Forbidden secret material anywhere in tree is refused.
        let mut with_secret = valid_doc();
        with_secret["credentials"][0]
            .as_object_mut()
            .unwrap()
            .insert("api_key".into(), json!("sk-raw-leak"));
        let sec_err = normalize_document(&with_secret, None, &defaults, &[]).unwrap_err();
        assert_eq!(sec_err.kind, "secret_material_forbidden");
        assert_eq!(sec_err.field, "document.credentials[0].api_key");

        // Forbidden legacy fields anywhere in tree are refused.
        let mut with_legacy = valid_doc();
        with_legacy["models"][0]
            .as_object_mut()
            .unwrap()
            .insert("aliases".into(), json!(["gpt5"]));
        let leg_err = normalize_document(&with_legacy, None, &defaults, &[]).unwrap_err();
        assert_eq!(leg_err.kind, "legacy_model_routing_state_removed");
        assert_eq!(leg_err.field, "document.models[0].aliases");

        // Unknown top-level field & negative revision refused.
        let mut with_unknown = valid_doc();
        with_unknown
            .as_object_mut()
            .unwrap()
            .insert("rogue_key".into(), json!(true));
        let unk_err = normalize_document(&with_unknown, None, &defaults, &[]).unwrap_err();
        assert_eq!(unk_err.message, "unknown model routing fields: rogue_key");

        let neg_rev = normalize_document(&valid_doc(), Some(-1), &defaults, &[]).unwrap_err();
        assert_eq!(neg_rev.field, "revision");
    }

    #[test]
    fn normalize_document_enforces_scope_secret_ref_adapter_headers_and_offering_bounds() {
        let defaults = ModelDefaultsTable::default();

        // Duplicate ProviderAccess for the same provider refused.
        let mut dup_acc = valid_doc();
        dup_acc["provider_accesses"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "provider_access_id": "pa-oa-dup",
                "provider_id": "openai",
                "enabled": true,
                "quota_policy": {}
            }));
        let err = normalize_document(&dup_acc, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.kind, "duplicate_provider_access");

        // Credential using `oauth_` secret_reference refused.
        let mut bad_ref = valid_doc();
        bad_ref["credentials"][0]["secret_reference"] = json!("oauth_private");
        let err = normalize_document(&bad_ref, None, &defaults, &[]).unwrap_err();
        assert_eq!(
            err.message,
            "Private subscription reference is not a generic route credential"
        );

        // Non-local_identity credential without secret_reference refused.
        let mut missing_ref = valid_doc();
        missing_ref["credentials"][0]["secret_reference"] = json!("");
        let err = normalize_document(&missing_ref, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.field, "credentials[0].secret_reference");

        // Credential crossing provider_access via connection_ids refused.
        let mut cross_conn = valid_doc();
        cross_conn["credentials"][0]["authorization"]["connection_ids"] = json!(["c-or"]);
        let err = normalize_document(&cross_conn, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.kind, "credential_authorization_scope_violation");

        // Desktop adapter connection pointing to non-loopback host refused.
        let mut bad_adapter = valid_doc();
        bad_adapter["connections"][0]["adapter"] = json!({"agent_id": "ag1", "port": 8080});
        let err = normalize_document(&bad_adapter, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.kind, "desktop_adapter_connection_invalid");

        // Valid loopback desktop adapter succeeds.
        let mut ok_adapter = valid_doc();
        ok_adapter["connections"][0]["base_url"] = json!("http://127.0.0.1:8080/v1");
        ok_adapter["connections"][0]["adapter"] = json!({"agent_id": "ag1", "port": 8080});
        let norm_ok = normalize_document(&ok_adapter, None, &defaults, &[]).unwrap();
        assert_eq!(norm_ok["connections"][0]["adapter"]["port"], 8080);

        // Offering claiming capabilities absent from official model refused.
        let mut cap_expand = valid_doc();
        cap_expand["offerings"][0]
            .as_object_mut()
            .unwrap()
            .shift_remove("inherited_model_fields");
        cap_expand["offerings"][0]["capabilities"] = json!(["chat", "video_gen"]);
        let err = normalize_document(&cap_expand, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.kind, "offering_capability_expansion");

        // Offering context_window exceeding official model refused.
        let mut ctx_expand = valid_doc();
        ctx_expand["offerings"][0]
            .as_object_mut()
            .unwrap()
            .shift_remove("inherited_model_fields");
        ctx_expand["offerings"][0]["context_window"] = json!(999_999);
        let err = normalize_document(&ctx_expand, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.kind, "offering_context_expansion");

        // Deployment crossing provider_access between offering and connection refused.
        let mut dep_scope = valid_doc();
        dep_scope["deployments"][0]["connection_id"] = json!("c-or");
        let err = normalize_document(&dep_scope, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.kind, "deployment_scope_violation");

        // Duplicate wire_model_id within same provider_access refused.
        let mut dup_wire = valid_doc();
        dup_wire["deployments"].as_array_mut().unwrap().push(json!({
            "deployment_id": "dep-oa-2",
            "offering_id": "off-oa",
            "connection_id": "c-oa",
            "wire_model_id": "gpt-5.4",
            "identity_confidence": "high",
            "probe_status": "passed",
            "priority": 2
        }));
        let err = normalize_document(&dup_wire, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.kind, "duplicate_wire_model_id");

        // Invalid identity_confidence and probe_status on deployment refused.
        let mut bad_conf = valid_doc();
        bad_conf["deployments"][0]["identity_confidence"] = json!("bogus");
        let err = normalize_document(&bad_conf, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.field, "deployments[0].identity_confidence");

        let mut bad_probe = valid_doc();
        bad_probe["deployments"][0]["probe_status"] = json!("bogus");
        let err = normalize_document(&bad_probe, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.field, "deployments[0].probe_status");

        // Deployment carrying credential header in extra_headers refused.
        let mut dep_cred_hdr = valid_doc();
        dep_cred_hdr["deployments"][0]["extra_headers"] = json!({"X-Client-Token": "leak"});
        let err = normalize_document(&dep_cred_hdr, None, &defaults, &[]).unwrap_err();
        assert_eq!(err.field, "deployments[0].extra_headers");

        // Sole publisher-namespaced model (`openai/gpt-5.4`) is re-keyed to bare `gpt-5.4`.
        let mut namespaced = valid_doc();
        namespaced["models"][0]["model_id"] = json!("openai/gpt-5.4");
        namespaced["models"][0]["display_name"] = json!("openai/gpt-5.4");
        namespaced["credentials"][0]["authorization"]["models"][0]["model_id"] =
            json!("openai/gpt-5.4");
        namespaced["offerings"][0]["model"]["model_id"] = json!("openai/gpt-5.4");
        let rekeyed = normalize_document(&namespaced, None, &defaults, &[]).unwrap();
        assert_eq!(rekeyed["models"][0]["model_id"], "gpt-5.4");
        assert_eq!(rekeyed["models"][0]["display_name"], "gpt-5.4");
        assert_eq!(rekeyed["offerings"][0]["model"]["model_id"], "gpt-5.4");
        assert_eq!(
            rekeyed["credentials"][0]["authorization"]["models"][0]["model_id"],
            "gpt-5.4"
        );
    }
}
