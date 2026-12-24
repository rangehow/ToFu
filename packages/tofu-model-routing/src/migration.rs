//! One-way legacy provider/catalog migration planning and validation, ported from
//! `packages/tofu-model-routing/src`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use url::Url;

use crate::creator_identity::{creator_family, strip_routing_decoration};
use crate::display_names::{resolve_display_name, spelling_key};
use crate::domain::{
    empty_document, normalize_document, ModelRef, NativeModelSelection, ProviderOfferingRef,
    CONTRACT_VERSION, ENTITY_COLLECTIONS, MANAGED_TIER_TAGS,
};
use crate::error::RoutingError;
use crate::headers::{is_credential_header, split_header_secrecy, FORBIDDEN_EXTRA_HEADERS};
use crate::inference::{profile_from_metadata, resolve_inference_profile};
use crate::json_util::{
    as_exact_i64, as_finite_f64, as_plain_object, canonical_json_string, json_f64, py_int_or,
    py_repr_str, py_str, py_text_or_empty, py_truthy, sha256_hex, stable_id,
};
use crate::model_defaults::{
    index_spelling_identities, unique_spelling_row, ModelDefaultsTable, OFFICIAL_MODEL_FACTS,
};
use crate::offering::{inherited_model_fields_val, MODEL_METADATA_FIELDS};
use crate::selection::CompiledAuthority;
use crate::traversal::{compile_candidates, CompileOptions};

pub const DEFAULT_CONTEXT_WINDOW: i64 = 128_000;

fn clean_id(value: Option<&Value>, fallback: &str) -> String {
    let text = py_text_or_empty(value).trim().to_owned();
    if !text.is_empty() && text.chars().count() <= 256 && !text.chars().any(|c| (c as u32) < 32) {
        text
    } else {
        fallback.to_owned()
    }
}

fn clean_strings(values: Option<&Value>) -> Vec<String> {
    let Some(values) = values else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push_if = |v: &Value| {
        let t = py_text_or_empty(Some(v)).trim().to_owned();
        if !t.is_empty() && !out.iter().any(|x| x == &t) {
            out.push(t);
        }
    };
    if values.is_string() {
        push_if(values);
    } else if let Some(arr) = values.as_array() {
        for item in arr {
            push_if(item);
        }
    }
    out
}

pub fn normalize_protocol(value: Option<&Value>, base_url: &str) -> String {
    let text = py_text_or_empty(value).trim().to_lowercase();
    if matches!(
        text.as_str(),
        "responses" | "openai-responses" | "openai_responses"
    ) {
        return "openai_responses".to_owned();
    }
    if matches!(
        text.as_str(),
        "gemini" | "google" | "google_gemini" | "gemini_native" | "vertex_gemini"
    ) {
        return "gemini".to_owned();
    }
    if matches!(text.as_str(), "openai_chat" | "openai-chat") {
        return "openai".to_owned();
    }
    if matches!(text.as_str(), "local_serve" | "local-serve") {
        return "local".to_owned();
    }
    if matches!(text.as_str(), "anthropic" | "local" | "custom" | "openai") {
        return text;
    }
    let lower_url = base_url.to_lowercase();
    if lower_url.contains("anthropic") {
        return "anthropic".to_owned();
    }
    if lower_url.contains("generativelanguage.googleapis.com") {
        return "gemini".to_owned();
    }
    "openai".to_owned()
}

pub fn parse_pricing(value: Option<&Value>) -> Option<Value> {
    let obj = value.and_then(as_plain_object)?;
    let input_price = obj.get("input").and_then(as_finite_f64)?;
    let output_price = obj.get("output").and_then(as_finite_f64)?;
    let currency = py_text_or_empty(obj.get("currency"));
    let currency = if currency.is_empty() {
        "USD".to_owned()
    } else {
        currency.to_uppercase()
    };
    let mut result = Map::new();
    result.insert("input".into(), json_f64(input_price.max(0.0)));
    result.insert("output".into(), json_f64(output_price.max(0.0)));
    result.insert("currency".into(), Value::String(currency));
    result.insert("unit".into(), Value::String("per_million_tokens".into()));
    for (source, target) in [
        ("cache_read", "cache_read"),
        ("cacheRead", "cache_read"),
        ("cache_write", "cache_write"),
        ("cacheWrite", "cache_write"),
    ] {
        if let Some(amount) = obj.get(source).and_then(as_finite_f64) {
            result.insert(target.to_owned(), json_f64(amount.max(0.0)));
        }
    }
    Some(Value::Object(result))
}

fn parse_list_pricing(value: Option<&Value>) -> Option<Value> {
    let pricing = parse_pricing(value)?;
    let input = pricing.get("input").and_then(as_finite_f64).unwrap_or(0.0);
    let output = pricing.get("output").and_then(as_finite_f64).unwrap_or(0.0);
    if input <= 0.0 && output <= 0.0 {
        return None;
    }
    Some(pricing)
}

fn dated_pin_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"-(?:\d{8}|\d{4})$").expect("static dated pin regex"))
}

fn positive_list_pricing(pricing: Option<&Value>) -> bool {
    let Some(obj) = pricing.and_then(as_plain_object) else {
        return false;
    };
    let Some(inp) = obj.get("input").and_then(as_finite_f64) else {
        return false;
    };
    let Some(out) = obj.get("output").and_then(as_finite_f64) else {
        return false;
    };
    inp > 0.0 || out > 0.0
}

fn fold_dated_pin_list_pricing(document: &mut Value) {
    let Some(models) = document
        .as_object_mut()
        .and_then(|d| d.get_mut("models"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let mut priced: BTreeMap<(String, String), Value> = BTreeMap::new();
    for row in models.iter() {
        if let Some(lp) = row
            .get("list_pricing")
            .filter(|v| positive_list_pricing(Some(v)))
        {
            let key = (
                py_text_or_empty(row.get("creator_id")),
                py_text_or_empty(row.get("model_id")),
            );
            priced.insert(key, lp.clone());
        }
    }
    for row in models.iter_mut() {
        if positive_list_pricing(row.get("list_pricing")) {
            continue;
        }
        let creator = py_text_or_empty(row.get("creator_id"));
        let mid = py_text_or_empty(row.get("model_id"));
        let alias = dated_pin_suffix_re().replace(&mid, "").into_owned();
        if alias == mid {
            continue;
        }
        if let Some(inherited) = priced.get(&(creator, alias)) {
            if let Some(obj) = row.as_object_mut() {
                obj.insert("list_pricing".into(), inherited.clone());
            }
        }
    }
}

fn context_window_of(row: &Map<String, Value>) -> i64 {
    let candidate = row
        .get("context_window")
        .filter(|v| py_truthy(Some(v)))
        .or_else(|| row.get("context"));
    if let Some(val) = candidate.and_then(as_exact_i64) {
        if val > 0 {
            return val;
        }
    }
    DEFAULT_CONTEXT_WINDOW
}

pub fn quality_rank_of(row: &Map<String, Value>) -> f64 {
    if let Some(profile) = row.get("capability_profile").and_then(as_plain_object) {
        let q = profile
            .get("quality_rank")
            .filter(|v| py_truthy(Some(v)))
            .or_else(|| profile.get("intelligence"));
        if let Some(n) = q.and_then(as_finite_f64) {
            return n;
        }
        let label = py_text_or_empty(profile.get("quality")).to_lowercase();
        return match label.as_str() {
            "heavy" => 80.0,
            "medium" => 50.0,
            "light" => 25.0,
            _ => 50.0,
        };
    }
    row.get("quality_rank")
        .and_then(as_finite_f64)
        .unwrap_or(50.0)
}

pub fn creator_row(creator_id: &str) -> Value {
    if let Some(known) = crate::creator_identity::known_creator_display_name(creator_id) {
        return json!({
            "creator_id": creator_id,
            "name": known,
        });
    }
    let replaced = creator_id.replace(['_', '-'], " ");
    // Mirror Python str.title(): uppercase first cased char after non-cased char, lowercase others.
    let mut titled = String::with_capacity(replaced.len());
    let mut new_word = true;
    for c in replaced.chars() {
        if c.is_alphabetic() {
            if new_word {
                for uc in c.to_uppercase() {
                    titled.push(uc);
                }
                new_word = false;
            } else {
                for lc in c.to_lowercase() {
                    titled.push(lc);
                }
            }
        } else {
            titled.push(c);
            new_word = true;
        }
    }
    json!({
        "creator_id": creator_id,
        "name": titled,
    })
}

pub fn model_lifecycle(model_id: &str) -> &'static str {
    if model_id.to_lowercase().contains("preview") {
        return "preview";
    }
    let norm = model_id.replace('_', "-");
    if norm.split('-').any(|part| {
        !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()) && matches!(part.len(), 4 | 8)
    }) {
        return "dated_snapshot";
    }
    "stable"
}

fn redacted_legacy(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, child) in map {
                if matches!(
                    k.as_str(),
                    "api_key" | "api_keys" | "oauth" | "secret" | "token" | "password"
                ) {
                    if let Some(arr) = child.as_array() {
                        out.insert(
                            k.clone(),
                            Value::Array(vec![Value::String("***".into()); arr.len()]),
                        );
                    } else if py_truthy(Some(child)) {
                        out.insert(k.clone(), Value::String("***".into()));
                    } else {
                        out.insert(k.clone(), Value::String(String::new()));
                    }
                } else if k == "extra_headers" {
                    if let Some(hdrs) = child.as_object() {
                        let mut redacted_hdrs = Map::with_capacity(hdrs.len());
                        for (hk, hv) in hdrs {
                            let lowered = hk.trim().to_lowercase();
                            if is_credential_header(hk)
                                || FORBIDDEN_EXTRA_HEADERS.contains(&lowered.as_str())
                            {
                                let replacement = if py_truthy(Some(hv)) { "***" } else { "" };
                                redacted_hdrs.insert(hk.clone(), Value::String(replacement.into()));
                            } else {
                                redacted_hdrs.insert(hk.clone(), redacted_legacy(hv));
                            }
                        }
                        out.insert(k.clone(), Value::Object(redacted_hdrs));
                    } else {
                        out.insert(k.clone(), redacted_legacy(child));
                    }
                } else {
                    out.insert(k.clone(), redacted_legacy(child));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redacted_legacy).collect()),
        other => other.clone(),
    }
}

fn digest_json(value: &Value) -> String {
    sha256_hex(canonical_json_string(value).as_bytes())
}

fn resolve_name_with_prices(
    model_id: &str,
    declared: Option<&str>,
    price_names: &Map<String, Value>,
) -> String {
    let price = price_names
        .get(&spelling_key(model_id))
        .and_then(Value::as_str);
    resolve_display_name(model_id, declared, price)
}

struct IdentityMatch {
    state: &'static str,
    model_ref: Option<ModelRef>,
    model: Option<Value>,
    confidence: &'static str,
    candidates: Vec<Value>,
    official: bool,
}

type OfficialDirectoryIndexes = (
    BTreeMap<String, Vec<Value>>,
    BTreeMap<String, Vec<Value>>,
    BTreeMap<(String, String), Vec<Value>>,
);

fn build_official_rows(
    official_directory: &[Value],
    price_names: &Map<String, Value>,
) -> Result<OfficialDirectoryIndexes, RoutingError> {
    let mut exact: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut bare: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut rows: Vec<Value> = Vec::new();
    for source in official_directory {
        let Some(sobj) = as_plain_object(source) else {
            continue;
        };
        let mid = ["model_id", "id", "md_id"]
            .iter()
            .find_map(|k| {
                let s = py_text_or_empty(sobj.get(*k)).trim().to_owned();
                (!s.is_empty()).then_some(s)
            })
            .unwrap_or_default();
        let cid = ["creator_id", "family"]
            .iter()
            .find_map(|k| {
                let s = py_text_or_empty(sobj.get(*k)).trim().to_owned();
                (!s.is_empty()).then_some(s)
            })
            .unwrap_or_default();
        if mid.is_empty() || cid.is_empty() {
            continue;
        }
        let declared_dn = sobj
            .get("display_name")
            .filter(|v| py_truthy(Some(v)))
            .or_else(|| sobj.get("name"))
            .and_then(Value::as_str);
        let mut caps = clean_strings(sobj.get("capabilities"));
        if caps.is_empty() {
            caps.push("text".to_owned());
        }
        let mut row = Map::new();
        row.insert("creator_id".into(), Value::String(cid));
        row.insert("model_id".into(), Value::String(mid.clone()));
        row.insert(
            "display_name".into(),
            Value::String(resolve_name_with_prices(&mid, declared_dn, price_names)),
        );
        row.insert(
            "capabilities".into(),
            Value::Array(caps.into_iter().map(Value::String).collect()),
        );
        row.insert(
            "context_window".into(),
            Value::Number(context_window_of(sobj).into()),
        );
        row.insert("quality_rank".into(), json_f64(quality_rank_of(sobj)));
        if let Some(rm) = sobj.get("registration_metadata") {
            if !rm.is_null() {
                row.insert("registration_metadata".into(), rm.clone());
            }
        }
        let profile = profile_from_metadata(source, "official")?;
        if !profile.is_empty() {
            row.insert("inference_profile".into(), Value::Object(profile));
        }
        let lp_src = sobj
            .get("list_pricing")
            .filter(|v| py_truthy(Some(v)))
            .or_else(|| sobj.get("pricing"));
        if let Some(lp) = parse_list_pricing(lp_src) {
            row.insert("list_pricing".into(), lp);
        }
        if let Some(lc) = sobj.get("lifecycle").and_then(Value::as_str) {
            if matches!(lc, "stable" | "preview" | "dated_snapshot" | "retired") {
                row.insert("lifecycle".into(), Value::String(lc.to_owned()));
            }
        }
        let rval = Value::Object(row);
        exact.entry(mid.clone()).or_default().push(rval.clone());
        bare.entry(strip_routing_decoration(&mid))
            .or_default()
            .push(rval.clone());
        rows.push(rval);
    }
    let spelling = index_spelling_identities(&rows);
    Ok((exact, bare, spelling))
}

fn identity_match(
    model_id: &str,
    exact: &BTreeMap<String, Vec<Value>>,
    bare: &BTreeMap<String, Vec<Value>>,
    spelling: &BTreeMap<(String, String), Vec<Value>>,
    seed: &Map<String, Value>,
    price_names: &Map<String, Value>,
) -> IdentityMatch {
    let direct = exact.get(model_id).map(Vec::as_slice).unwrap_or(&[]);
    if direct.len() == 1 {
        let row = direct[0].clone();
        let r = ModelRef {
            creator_id: py_text_or_empty(row.get("creator_id")),
            model_id: py_text_or_empty(row.get("model_id")),
        };
        return IdentityMatch {
            state: "confirmed",
            model_ref: Some(r),
            model: Some(row),
            confidence: "high",
            candidates: Vec::new(),
            official: true,
        };
    }
    let stripped = strip_routing_decoration(model_id);
    let decorated = stripped != model_id;
    let decorated_matches = bare.get(&stripped).map(Vec::as_slice).unwrap_or(&[]);
    let mut unique_decorated: BTreeMap<(String, String), &Value> = BTreeMap::new();
    for row in decorated_matches {
        unique_decorated.insert(
            (
                py_text_or_empty(row.get("creator_id")),
                py_text_or_empty(row.get("model_id")),
            ),
            row,
        );
    }
    if decorated && unique_decorated.len() == 1 {
        if let Some((_, row_ref)) = unique_decorated.into_iter().next() {
            let row = row_ref.clone();
            let r = ModelRef {
                creator_id: py_text_or_empty(row.get("creator_id")),
                model_id: py_text_or_empty(row.get("model_id")),
            };
            return IdentityMatch {
                state: "confirmed",
                model_ref: Some(r),
                model: Some(row),
                confidence: "high",
                candidates: Vec::new(),
                official: true,
            };
        }
        return IdentityMatch {
            state: "pending_identity",
            model_ref: None,
            model: None,
            confidence: "pending",
            candidates: Vec::new(),
            official: false,
        };
    }
    let candidates: Vec<Value> = unique_decorated
        .keys()
        .map(|(c, m)| json!({"creator_id": c, "model_id": m}))
        .collect();
    if direct.len() > 1 || unique_decorated.len() > 1 {
        return IdentityMatch {
            state: "pending_identity",
            model_ref: None,
            model: None,
            confidence: "pending",
            candidates,
            official: false,
        };
    }

    if let Some(family) = creator_family(model_id) {
        let official_id = stripped;
        let mut capabilities = clean_strings(seed.get("capabilities"));
        if capabilities.is_empty() {
            capabilities.push("text".to_owned());
        }
        let mut row = Map::new();
        row.insert("creator_id".into(), Value::String(family.to_owned()));
        row.insert("model_id".into(), Value::String(official_id.clone()));
        row.insert(
            "display_name".into(),
            Value::String(resolve_name_with_prices(
                &official_id,
                seed.get("display_name").and_then(Value::as_str),
                price_names,
            )),
        );
        row.insert(
            "capabilities".into(),
            Value::Array(capabilities.iter().cloned().map(Value::String).collect()),
        );
        row.insert(
            "context_window".into(),
            Value::Number(context_window_of(seed).into()),
        );
        row.insert("quality_rank".into(), json_f64(quality_rank_of(seed)));
        if let Some(rm) = seed.get("registration_metadata") {
            if !rm.is_null() {
                row.insert("registration_metadata".into(), rm.clone());
            }
        }
        row.insert(
            "lifecycle".into(),
            Value::String(model_lifecycle(&official_id).to_owned()),
        );
        if !capabilities.iter().any(|c| c == "thinking")
            && !py_truthy(seed.get("supported_reasoning_levels"))
            && !py_truthy(seed.get("default_reasoning_level"))
            && !py_truthy(seed.get("thinking_default"))
        {
            row.insert(
                "inference_profile".into(),
                json!({"reasoning": {"support": "unsupported"}}),
            );
        }
        if let Some(lp) = parse_list_pricing(seed.get("pricing")) {
            row.insert("list_pricing".into(), lp);
        }
        let twin = unique_spelling_row(spelling, Some(family), &official_id);
        let is_official = twin.is_some();
        if let Some(twin_val) = twin {
            if let Some(twin_obj) = as_plain_object(twin_val) {
                for &fact in OFFICIAL_MODEL_FACTS {
                    row.shift_remove(fact);
                    if let Some(v) = twin_obj.get(fact) {
                        row.insert(fact.to_owned(), v.clone());
                    }
                }
                if !py_truthy(seed.get("display_name")) {
                    let twin_dn = py_text_or_empty(twin_obj.get("display_name"));
                    let twin_mid = py_text_or_empty(twin_obj.get("model_id"));
                    if !twin_dn.is_empty() && twin_dn != twin_mid {
                        row.insert("display_name".into(), Value::String(twin_dn));
                    }
                }
            }
        }
        return IdentityMatch {
            state: "confirmed",
            model_ref: Some(ModelRef {
                creator_id: family.to_owned(),
                model_id: official_id,
            }),
            model: Some(Value::Object(row)),
            confidence: "high",
            candidates: Vec::new(),
            official: is_official,
        };
    }

    IdentityMatch {
        state: "pending_identity",
        model_ref: None,
        model: None,
        confidence: "pending",
        candidates: Vec::new(),
        official: false,
    }
}

fn legacy_models_for_provider(
    provider: &Map<String, Value>,
    model_catalog: Option<&Map<String, Value>>,
) -> Vec<Map<String, Value>> {
    if let Some(models) = provider.get("models").and_then(Value::as_array) {
        if !models.is_empty() {
            return models
                .iter()
                .filter_map(|r| as_plain_object(r).cloned())
                .collect();
        }
    }
    let Some(cat) = model_catalog else {
        return Vec::new();
    };
    let pid = ["id", "key", "brand"]
        .iter()
        .find_map(|k| {
            let s = py_text_or_empty(provider.get(*k));
            (!s.is_empty()).then_some(s)
        })
        .unwrap_or_default();
    let Some(offerings) = cat.get("offerings").and_then(as_plain_object) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for offering in offerings.values() {
        let Some(oobj) = as_plain_object(offering) else {
            continue;
        };
        if py_text_or_empty(oobj.get("provider_id")) != pid {
            continue;
        }
        let mut row = oobj
            .get("configuration")
            .and_then(as_plain_object)
            .cloned()
            .unwrap_or_default();
        row.insert(
            "model_id".into(),
            Value::String(py_text_or_empty(oobj.get("model_id"))),
        );
        let enabled = oobj
            .get("enabled")
            .map(|v| py_truthy(Some(v)))
            .unwrap_or(true);
        row.insert("enabled".into(), Value::Bool(enabled));
        rows.push(row);
    }
    rows
}

fn make_issue(
    severity: &str,
    code: &str,
    message: String,
    path: String,
    candidates: Vec<Value>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("severity".into(), Value::String(severity.to_owned()));
    obj.insert("code".into(), Value::String(code.to_owned()));
    obj.insert("message".into(), Value::String(message));
    obj.insert("path".into(), Value::String(path));
    obj.insert("candidates".into(), Value::Array(candidates));
    Value::Object(obj)
}

fn doc_array<'a>(document: &'a Value, field: &str) -> Result<&'a Vec<Value>, RoutingError> {
    document
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| RoutingError::routing(format!("migration document missing array '{field}'")))
}

fn doc_array_mut<'a>(
    document: &'a mut Value,
    field: &str,
) -> Result<&'a mut Vec<Value>, RoutingError> {
    document
        .get_mut(field)
        .and_then(Value::as_array_mut)
        .ok_or_else(|| RoutingError::routing(format!("migration document missing array '{field}'")))
}

pub fn plan_legacy_migration(
    server_config: &Value,
    byo_providers: &[Value],
    official_directory: &[Value],
    price_names: &Map<String, Value>,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
) -> Result<Value, RoutingError> {
    let Some(sc_obj) = as_plain_object(server_config) else {
        return Err(RoutingError::routing("server_config must be an object"));
    };
    let redacted_backup = json!({
        "server_config": redacted_legacy(server_config),
        "byo_providers": redacted_legacy(&Value::Array(byo_providers.to_vec())),
    });
    let source_digest = digest_json(&redacted_backup);
    let mut document = empty_document(0);
    let mut issues: Vec<Value> = Vec::new();
    let mut pending_secrets: Vec<Value> = Vec::new();
    let (exact, bare, spelling_rows) = build_official_rows(official_directory, price_names)?;
    let model_catalog = sc_obj.get("model_catalog").and_then(as_plain_object);

    let mut sources: Vec<(Map<String, Value>, &str)> = Vec::new();
    if let Some(provs) = sc_obj.get("providers").and_then(Value::as_array) {
        for p in provs {
            if let Some(pobj) = as_plain_object(p) {
                sources.push((pobj.clone(), "public"));
            }
        }
    }
    for p in byo_providers {
        if let Some(pobj) = as_plain_object(p) {
            sources.push((pobj.clone(), "owner"));
        }
    }

    let mut provider_ids: BTreeSet<String> = BTreeSet::new();
    let mut provider_identity_to_access: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut creator_ids: BTreeSet<String> = BTreeSet::new();
    let mut models_by_ref: BTreeMap<ModelRef, usize> = BTreeMap::new();
    let mut wire_ids: BTreeMap<(String, String), String> = BTreeMap::new();

    for (provider_index, (legacy, scope)) in sources.iter().enumerate() {
        let legacy_id = ["id", "key"]
            .iter()
            .find_map(|k| {
                let s = py_text_or_empty(legacy.get(*k)).trim().to_owned();
                (!s.is_empty()).then_some(s)
            })
            .unwrap_or_default();
        let name = ["name", "label"]
            .iter()
            .find_map(|k| {
                let s = py_text_or_empty(legacy.get(*k)).trim().to_owned();
                (!s.is_empty()).then_some(s)
            })
            .unwrap_or_else(|| {
                if !legacy_id.is_empty() {
                    legacy_id.clone()
                } else {
                    "Provider".to_owned()
                }
            });
        let base_url = py_text_or_empty(legacy.get("base_url"))
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let host = Url::parse(&base_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_lowercase))
            .unwrap_or_default();
        let name_cf = name.to_lowercase();
        let mut identity_key = (
            (*scope).to_owned(),
            if !legacy_id.is_empty() {
                legacy_id.clone()
            } else {
                format!("{name_cf}@{host}")
            },
        );
        if provider_identity_to_access.contains_key(&identity_key) {
            issues.push(make_issue(
                "warning",
                "duplicate_provider_merged",
                format!(
                    "duplicate provider {} was folded into one ProviderAccess",
                    py_repr_str(&name)
                ),
                format!("providers[{provider_index}]"),
                Vec::new(),
            ));
            if legacy_id.is_empty() {
                identity_key = (
                    (*scope).to_owned(),
                    format!("{}#{provider_index}", identity_key.1),
                );
            } else {
                continue;
            }
        }

        let fallback_pid = stable_id("provider", &[scope, &name_cf, &host]);
        let mut provider_id = clean_id(Some(&Value::String(legacy_id.clone())), &fallback_pid);
        if provider_ids.contains(&provider_id) {
            let idx_str = provider_index.to_string();
            provider_id = stable_id("provider", &[scope, &provider_id, &idx_str]);
        }
        provider_ids.insert(provider_id.clone());
        let access_id = stable_id("access", &[&provider_id]);
        provider_identity_to_access.insert(identity_key, access_id.clone());

        let mut prov_row = Map::new();
        prov_row.insert("provider_id".into(), Value::String(provider_id.clone()));
        prov_row.insert("name".into(), Value::String(name.clone()));
        prov_row.insert("scope".into(), Value::String((*scope).to_owned()));
        if py_truthy(legacy.get("brand")) {
            prov_row.insert(
                "brand".into(),
                Value::String(py_text_or_empty(legacy.get("brand"))),
            );
        }
        doc_array_mut(&mut document, "providers")?.push(Value::Object(prov_row));

        let mut quota_policy = Map::new();
        if let Some(rpm) = legacy.get("rpm").and_then(as_exact_i64) {
            if rpm >= 0 {
                quota_policy.insert("rpm".into(), Value::Number(rpm.into()));
            }
        }
        if let Some(balance) = legacy.get("balance").and_then(as_finite_f64) {
            if balance >= 0.0 {
                quota_policy.insert("balance".into(), json_f64(balance));
            }
        }
        if legacy.get("balance").is_some_and(|v| !v.is_null()) {
            let curr = py_text_or_empty(legacy.get("currency"));
            let curr = if curr.is_empty() {
                "USD".to_owned()
            } else {
                curr.to_uppercase()
            };
            quota_policy.insert("currency".into(), Value::String(curr));
        }
        let access_enabled = !py_truthy(legacy.get("disabled"))
            && legacy
                .get("enabled")
                .map(|v| py_truthy(Some(v)))
                .unwrap_or(true);
        doc_array_mut(&mut document, "provider_accesses")?.push(json!({
            "provider_access_id": access_id,
            "provider_id": provider_id,
            "display_name": name,
            "enabled": access_enabled,
            "quota_policy": Value::Object(quota_policy),
        }));

        let mut connection_by_face: Vec<(String, String)> = Vec::new();
        let mut connection_specs: Vec<(String, Map<String, Value>)> = Vec::new();
        if !base_url.is_empty() {
            let mut spec = Map::new();
            spec.insert("base_url".into(), Value::String(base_url.clone()));
            if let Some(p) = legacy.get("protocol") {
                spec.insert("protocol".into(), p.clone());
            }
            if let Some(rp) = legacy.get("responses_profile") {
                spec.insert("responses_profile".into(), rp.clone());
            }
            connection_specs.push(("default".to_owned(), spec));
        }
        if let Some(faces) = legacy.get("faces").and_then(as_plain_object) {
            for (face_name, face_val) in faces {
                if let Some(fobj) = as_plain_object(face_val) {
                    connection_specs.push((face_name.clone(), fobj.clone()));
                }
            }
        }
        if let Some(endpoints) = legacy.get("endpoints").and_then(Value::as_array) {
            for (eidx, ep) in endpoints.iter().enumerate() {
                if let Some(s) = ep.as_str() {
                    let mut m = Map::new();
                    m.insert("base_url".into(), Value::String(s.to_owned()));
                    connection_specs.push((format!("endpoint_{eidx}"), m));
                } else if let Some(eobj) = as_plain_object(ep) {
                    let ename = ["id", "name"]
                        .iter()
                        .find_map(|k| {
                            let s = py_text_or_empty(eobj.get(*k));
                            (!s.is_empty()).then_some(s)
                        })
                        .unwrap_or_else(|| format!("endpoint_{eidx}"));
                    connection_specs.push((ename, eobj.clone()));
                }
            }
        }
        if connection_specs.is_empty() {
            let mut m = Map::new();
            m.insert("base_url".into(), Value::String("local://identity".into()));
            m.insert("protocol".into(), Value::String("local".into()));
            connection_specs.push(("default".to_owned(), m));
        }

        let empty_hdrs = Map::new();
        let legacy_hdrs = legacy
            .get("extra_headers")
            .and_then(as_plain_object)
            .unwrap_or(&empty_hdrs);
        let (envelope_headers, connection_headers) = split_header_secrecy(legacy_hdrs);
        let legacy_val = Value::Object(legacy.clone());
        let provider_profile = profile_from_metadata(&legacy_val, "configured")?;

        for (conn_idx, (mut face_name, spec)) in connection_specs.into_iter().enumerate() {
            let ep_raw = py_text_or_empty(spec.get("base_url"));
            let endpoint_url = if !ep_raw.is_empty() {
                ep_raw
            } else if !base_url.is_empty() {
                base_url.clone()
            } else {
                "local://identity".to_owned()
            }
            .trim()
            .trim_end_matches('/')
            .to_owned();
            let connection_id = stable_id("conn", &[&access_id, &face_name, &endpoint_url]);
            if connection_by_face.iter().any(|(k, _)| k == &face_name) {
                face_name = format!("{face_name}_{conn_idx}");
            }
            connection_by_face.push((face_name.clone(), connection_id.clone()));

            let face_spec_hdrs = spec
                .get("extra_headers")
                .and_then(as_plain_object)
                .unwrap_or(&empty_hdrs);
            let (face_envelope, face_connection) = split_header_secrecy(face_spec_hdrs);
            if !face_envelope.is_empty() {
                let mut sorted_keys: Vec<String> =
                    face_envelope.keys().map(|k| py_repr_str(k)).collect();
                sorted_keys.sort();
                issues.push(make_issue(
                    "warning",
                    "face_secret_headers_ignored",
                    format!(
                        "face {} declares credential-named headers [{}]; those belong on the encrypted Credential and were not applied to this Connection",
                        py_repr_str(&face_name),
                        sorted_keys.join(", ")
                    ),
                    format!("providers[{provider_index}].faces.{face_name}"),
                    Vec::new(),
                ));
            }
            let spec_val = Value::Object(spec.clone());
            let spec_prof = profile_from_metadata(&spec_val, "configured")?;
            let conn_prof = resolve_inference_profile(
                None,
                Some(&json!({"inference_profile": Value::Object(provider_profile.clone())})),
                Some(&json!({"inference_profile": Value::Object(spec_prof)})),
                None,
            )?;

            let mut merged_hdrs = connection_headers.clone();
            for (k, v) in face_connection {
                merged_hdrs.insert(k, v);
            }
            let proto_val = spec
                .get("protocol")
                .filter(|v| py_truthy(Some(v)))
                .or_else(|| legacy.get("protocol"));
            let conn_enabled = !py_truthy(spec.get("disabled"))
                && spec
                    .get("enabled")
                    .map(|v| py_truthy(Some(v)))
                    .unwrap_or(true);
            let conn_prio = if py_truthy(spec.get("priority")) {
                py_int_or(spec.get("priority"), (conn_idx as i64) * 10 + 100)
            } else {
                (conn_idx as i64) * 10 + 100
            };
            let mut conn_row = Map::new();
            conn_row.insert("connection_id".into(), Value::String(connection_id));
            conn_row.insert(
                "provider_access_id".into(),
                Value::String(access_id.clone()),
            );
            conn_row.insert("base_url".into(), Value::String(endpoint_url.clone()));
            conn_row.insert(
                "protocol".into(),
                Value::String(normalize_protocol(proto_val, &endpoint_url)),
            );
            conn_row.insert("enabled".into(), Value::Bool(conn_enabled));
            conn_row.insert("priority".into(), Value::Number(conn_prio.into()));
            conn_row.insert("extra_headers".into(), Value::Object(merged_hdrs));
            if !conn_prof.is_empty() {
                conn_row.insert("inference_profile".into(), Value::Object(conn_prof));
            }
            for key in ["thinking_format", "responses_profile"] {
                if let Some(val) = spec.get(key).or_else(|| legacy.get(key)) {
                    if py_truthy(Some(val)) {
                        conn_row.insert(key.to_owned(), val.clone());
                    }
                }
            }
            let adapter = spec
                .get("adapter")
                .filter(|v| py_truthy(Some(v)))
                .or_else(|| legacy.get("adapter").filter(|v| py_truthy(Some(v))));
            if let Some(ad) = adapter {
                conn_row.insert("adapter".into(), ad.clone());
            }
            if py_truthy(spec.get("region")) {
                conn_row.insert(
                    "region".into(),
                    Value::String(py_text_or_empty(spec.get("region"))),
                );
            }
            if face_name != "default" {
                conn_row.insert("gateway_namespace".into(), Value::String(face_name));
            }
            doc_array_mut(&mut document, "connections")?.push(Value::Object(conn_row));
        }

        let mut raw_keys: Vec<String> = Vec::new();
        if let Some(arr) = legacy.get("api_keys").and_then(Value::as_array) {
            for k in arr {
                raw_keys.push(py_text_or_empty(Some(k)).trim().to_owned());
            }
        } else if legacy.contains_key("api_key") {
            raw_keys.push(py_text_or_empty(legacy.get("api_key")).trim().to_owned());
        }
        let oauth = py_text_or_empty(legacy.get("oauth")).trim().to_owned();
        let secret_headers = envelope_headers;
        let mut credential_kind = "api_key";
        if !oauth.is_empty() {
            raw_keys = vec![String::new()];
            credential_kind = "oauth";
        } else if !secret_headers.is_empty() && raw_keys.is_empty() {
            raw_keys = vec![String::new()];
        } else if !raw_keys.iter().any(|k| !k.is_empty()) && secret_headers.is_empty() {
            raw_keys = vec![String::new()];
            credential_kind = "local_identity";
        }

        let mut sorted_conn_ids: Vec<String> = connection_by_face
            .iter()
            .map(|(_, cid)| cid.clone())
            .collect();
        sorted_conn_ids.sort();

        let mut cred_indices: Vec<usize> = Vec::new();
        for (key_index, key) in raw_keys.iter().enumerate() {
            let kidx_str = key_index.to_string();
            let credential_id = stable_id("cred", &[&access_id, &kidx_str]);
            let reference = if credential_kind == "local_identity" {
                String::new()
            } else {
                stable_id("mrs", &[&credential_id])
            };
            let hint = if !key.is_empty() {
                let chars: Vec<char> = key.chars().collect();
                if chars.len() > 8 {
                    let pre: String = chars[..4].iter().collect();
                    let suf: String = chars[chars.len() - 4..].iter().collect();
                    format!("{pre}…{suf}")
                } else {
                    "***".to_owned()
                }
            } else if !secret_headers.is_empty() {
                "headers".to_owned()
            } else {
                String::new()
            };
            let mut cred_qp = Map::new();
            if let Some(rpm) = legacy.get("rpm").and_then(as_exact_i64) {
                if rpm >= 0 {
                    cred_qp.insert("rpm".into(), Value::Number(rpm.into()));
                }
            }
            let cred_row = json!({
                "credential_id": credential_id,
                "provider_access_id": access_id,
                "kind": credential_kind,
                "secret_reference": reference,
                "key_hint": hint,
                "enabled": true,
                "authorization": {
                    "connection_ids": sorted_conn_ids,
                    "models": [],
                },
                "quota_policy": Value::Object(cred_qp),
            });
            let creds_arr = doc_array_mut(&mut document, "credentials")?;
            let pos = creds_arr.len();
            creds_arr.push(cred_row);
            cred_indices.push(pos);

            if !reference.is_empty() {
                let env_payload = json!({
                    "format": "tofu.credential-secret/v1",
                    "api_key": if credential_kind == "api_key" { key.as_str() } else { "" },
                    "oauth": if credential_kind == "oauth" { oauth.as_str() } else { "" },
                    "extra_headers": Value::Object(secret_headers.clone()),
                });
                let encrypted_value = canonical_json_string(&env_payload);
                pending_secrets.push(json!({
                    "credential_id": credential_id,
                    "secret_reference": reference,
                    "plaintext": encrypted_value,
                    "key_hint": hint,
                }));
            }
        }

        let models = legacy_models_for_provider(legacy, model_catalog);
        for (model_index, seed) in models.iter().enumerate() {
            let logical_id = ["model_id", "id"]
                .iter()
                .find_map(|k| {
                    let s = py_text_or_empty(seed.get(*k)).trim().to_owned();
                    (!s.is_empty()).then_some(s)
                })
                .unwrap_or_default();
            if logical_id.is_empty() {
                issues.push(make_issue(
                    "error",
                    "model_id_missing",
                    "legacy model has no model_id".to_owned(),
                    format!("providers[{provider_index}].models[{model_index}]"),
                    Vec::new(),
                ));
                continue;
            }
            let identity = identity_match(
                &logical_id,
                &exact,
                &bare,
                &spelling_rows,
                seed,
                price_names,
            );
            let mut capabilities = clean_strings(seed.get("capabilities"));
            if capabilities.is_empty() {
                capabilities.push("text".to_owned());
            }
            let mut context_window = context_window_of(seed);
            let (offering_model, pending_model_id, identity_state) =
                if let ("confirmed", Some(ref r_ref), Some(ref id_model)) =
                    (identity.state, &identity.model_ref, &identity.model)
                {
                    let r = r_ref.clone();
                    let canonical = identity.official;
                    if canonical {
                        if !seed.contains_key("capabilities") {
                            capabilities = id_model
                                .get("capabilities")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(str::to_owned))
                                        .collect()
                                })
                                .unwrap_or_default();
                        }
                        if !py_truthy(seed.get("context_window")) {
                            context_window = id_model
                                .get("context_window")
                                .and_then(as_exact_i64)
                                .unwrap_or(context_window);
                        }
                        let mut allowed: BTreeSet<String> = id_model
                            .get("capabilities")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default();
                        for &t in MANAGED_TIER_TAGS {
                            allowed.insert(t.to_owned());
                        }
                        capabilities = capabilities
                            .into_iter()
                            .filter(|c| allowed.contains(c))
                            .collect::<BTreeSet<_>>()
                            .into_iter()
                            .collect();
                        let official_ctx = id_model
                            .get("context_window")
                            .and_then(as_exact_i64)
                            .unwrap_or(context_window);
                        context_window = context_window.min(official_ctx);
                    }

                    if let Some(&mpos) = models_by_ref.get(&r) {
                        if !canonical {
                            let mrow = doc_array_mut(&mut document, "models")?
                                .get_mut(mpos)
                                .and_then(Value::as_object_mut)
                                .ok_or_else(|| {
                                    RoutingError::routing("migration model row missing")
                                })?;
                            let mut caps_set: BTreeSet<String> = mrow
                                .get("capabilities")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(str::to_owned))
                                        .collect()
                                })
                                .unwrap_or_default();
                            caps_set.extend(capabilities.iter().cloned());
                            mrow.insert(
                                "capabilities".into(),
                                Value::Array(caps_set.into_iter().map(Value::String).collect()),
                            );
                            let cur_ctx = mrow
                                .get("context_window")
                                .and_then(as_exact_i64)
                                .unwrap_or(0);
                            mrow.insert(
                                "context_window".into(),
                                Value::Number(cur_ctx.max(context_window).into()),
                            );
                        }
                    } else {
                        let mut mrow = id_model
                            .as_object()
                            .ok_or_else(|| {
                                RoutingError::routing("matched model must be an object")
                            })?
                            .clone();
                        if !canonical {
                            let mut caps_set: BTreeSet<String> = mrow
                                .get("capabilities")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(str::to_owned))
                                        .collect()
                                })
                                .unwrap_or_default();
                            caps_set.extend(capabilities.iter().cloned());
                            mrow.insert(
                                "capabilities".into(),
                                Value::Array(caps_set.into_iter().map(Value::String).collect()),
                            );
                            let cur_ctx = mrow
                                .get("context_window")
                                .and_then(as_exact_i64)
                                .unwrap_or(0);
                            mrow.insert(
                                "context_window".into(),
                                Value::Number(cur_ctx.max(context_window).into()),
                            );
                        }
                        if creator_ids.insert(r.creator_id.clone()) {
                            doc_array_mut(&mut document, "creators")?
                                .push(creator_row(&r.creator_id));
                        }
                        let marr = doc_array_mut(&mut document, "models")?;
                        let pos = marr.len();
                        marr.push(Value::Object(mrow));
                        models_by_ref.insert(r.clone(), pos);
                    }
                    (Some(r.public_json()), None, "confirmed")
                } else {
                    issues.push(make_issue(
                        "warning",
                        "pending_identity",
                        format!(
                            "model identity {} is not unambiguous; it remains provider-scoped",
                            py_repr_str(&logical_id)
                        ),
                        format!("providers[{provider_index}].models[{model_index}]"),
                        identity.candidates,
                    ));
                    (None, Some(logical_id.clone()), "pending_identity")
                };

            let offering_identity = match offering_model.as_ref() {
                Some(om) => format!(
                    "{}/{}",
                    py_text_or_empty(om.get("creator_id")),
                    py_text_or_empty(om.get("model_id"))
                ),
                None => format!("pending:{}", pending_model_id.as_deref().unwrap_or("")),
            };
            let offering_id = stable_id("off", &[&access_id, &offering_identity]);
            if doc_array(&document, "offerings")?
                .iter()
                .any(|r| r.get("offering_id").and_then(Value::as_str) == Some(offering_id.as_str()))
            {
                issues.push(make_issue(
                    "error",
                    "duplicate_offering",
                    format!("provider contains duplicate offering identity {offering_identity}"),
                    format!("providers[{provider_index}].models[{model_index}]"),
                    Vec::new(),
                ));
                continue;
            }

            let off_enabled = seed
                .get("enabled")
                .map(|v| py_truthy(Some(v)))
                .unwrap_or(true);
            let off_stale = py_truthy(seed.get("catalog_retired")) || py_truthy(seed.get("stale"));
            let off_prio = if py_truthy(seed.get("priority")) {
                py_int_or(seed.get("priority"), 100)
            } else {
                100
            };
            let seed_val = Value::Object(seed.clone());
            let inherited_fields = if seed.contains_key("inherited_model_fields") {
                inherited_model_fields_val(&seed_val)?
            } else {
                MODEL_METADATA_FIELDS
                    .iter()
                    .filter(|&&f| {
                        seed.get(f).is_none_or(Value::is_null)
                            && !(f == "context_window" && py_truthy(seed.get("context")))
                    })
                    .map(|&f| f.to_owned())
                    .collect()
            };
            let mut offering = Map::new();
            offering.insert("offering_id".into(), Value::String(offering_id.clone()));
            offering.insert(
                "provider_access_id".into(),
                Value::String(access_id.clone()),
            );
            offering.insert(
                "identity_state".into(),
                Value::String(identity_state.to_owned()),
            );
            offering.insert("enabled".into(), Value::Bool(off_enabled));
            offering.insert("stale".into(), Value::Bool(off_stale));
            offering.insert(
                "capabilities".into(),
                Value::Array(capabilities.into_iter().map(Value::String).collect()),
            );
            offering.insert(
                "context_window".into(),
                Value::Number(context_window.into()),
            );
            offering.insert("priority".into(), Value::Number(off_prio.into()));
            offering.insert(
                "inherited_model_fields".into(),
                Value::Array(inherited_fields.into_iter().map(Value::String).collect()),
            );
            let seed_profile = profile_from_metadata(&seed_val, "configured")?;
            if !seed_profile.is_empty() {
                offering.insert("inference_profile".into(), Value::Object(seed_profile));
            }
            if let Some(ref om) = offering_model {
                offering.insert("model".into(), om.clone());
            } else if let Some(ref pm) = pending_model_id {
                offering.insert("pending_model_id".into(), Value::String(pm.clone()));
            }
            if let Some(ap) = parse_pricing(seed.get("pricing")) {
                offering.insert("actual_pricing".into(), ap);
            }
            doc_array_mut(&mut document, "offerings")?.push(Value::Object(offering));

            let key_access = seed.get("key_access").and_then(as_plain_object);
            for (key_idx, &cred_pos) in cred_indices.iter().enumerate() {
                let authorized = match key_access {
                    Some(ka) => {
                        let cell = ka.get(&key_idx.to_string()).and_then(as_plain_object);
                        cell.is_some_and(|c| !py_truthy(c.get("disabled")))
                    }
                    None => true,
                };
                if authorized {
                    if let Some(ref om) = offering_model {
                        let auth_models = doc_array_mut(&mut document, "credentials")?
                            .get_mut(cred_pos)
                            .and_then(|c| c.get_mut("authorization"))
                            .and_then(|a| a.get_mut("models"))
                            .and_then(Value::as_array_mut)
                            .ok_or_else(|| {
                                RoutingError::routing("credential authorization.models missing")
                            })?;
                        auth_models.push(om.clone());
                    }
                }
            }

            let explicit_wire_ids = clean_strings(seed.get("request_ids"));
            let mut request_ids = if !explicit_wire_ids.is_empty() {
                explicit_wire_ids
            } else {
                let mut combined = vec![Value::String(logical_id.clone())];
                for alias in clean_strings(seed.get("aliases")) {
                    combined.push(Value::String(alias));
                }
                clean_strings(Some(&Value::Array(combined)))
            };
            if request_ids.is_empty() {
                request_ids.push(logical_id.clone());
            }

            let mut face_name = py_text_or_empty(seed.get("face"));
            if face_name.is_empty() {
                face_name = "default".to_owned();
            }
            if !py_truthy(seed.get("face"))
                && creator_family(&logical_id) == Some("anthropic")
                && connection_by_face.iter().any(|(k, _)| k == "anthropic")
            {
                face_name = "anthropic".to_owned();
            }
            let find_face_conn = |name: &str| -> Option<String> {
                connection_by_face
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, cid)| cid.clone())
            };
            let connection_id = find_face_conn(&face_name)
                .or_else(|| find_face_conn("default"))
                .unwrap_or_else(|| connection_by_face[0].1.clone());

            let request_faces = seed.get("request_faces").and_then(as_plain_object);
            for (wire_idx, wire_model_id) in request_ids.iter().enumerate() {
                let wire_face_name = request_faces
                    .and_then(|rf| rf.get(wire_model_id))
                    .map(|v| py_text_or_empty(Some(v)))
                    .unwrap_or_default();
                let wire_connection_id = if !wire_face_name.is_empty() {
                    match find_face_conn(&wire_face_name) {
                        Some(cid) => cid,
                        None => {
                            let mut known: Vec<&str> =
                                connection_by_face.iter().map(|(k, _)| k.as_str()).collect();
                            known.sort();
                            issues.push(make_issue(
                                "error",
                                "unknown_request_face",
                                format!(
                                    "wire ID {} selects undeclared face {} (known: {})",
                                    py_repr_str(wire_model_id),
                                    py_repr_str(&wire_face_name),
                                    known.join(", ")
                                ),
                                format!("providers[{provider_index}].models[{model_index}].request_faces"),
                                Vec::new(),
                            ));
                            continue;
                        }
                    }
                } else {
                    connection_id.clone()
                };
                let wire_key = (access_id.clone(), wire_model_id.clone());
                let deployment_id =
                    stable_id("dep", &[&access_id, &wire_connection_id, wire_model_id]);
                if wire_ids.contains_key(&wire_key) {
                    issues.push(make_issue(
                        "error",
                        "ambiguous_wire_model_id",
                        format!(
                            "wire ID {} maps to multiple offerings in provider {}",
                            py_repr_str(wire_model_id),
                            py_repr_str(&name)
                        ),
                        format!("providers[{provider_index}].models[{model_index}]"),
                        Vec::new(),
                    ));
                    continue;
                }
                wire_ids.insert(wire_key, deployment_id.clone());
                let dep_prio = if py_truthy(seed.get("priority")) {
                    py_int_or(seed.get("priority"), (wire_idx as i64) * 10 + 100)
                } else {
                    (wire_idx as i64) * 10 + 100
                };
                let mut dep = Map::new();
                dep.insert("deployment_id".into(), Value::String(deployment_id));
                dep.insert("offering_id".into(), Value::String(offering_id.clone()));
                dep.insert("connection_id".into(), Value::String(wire_connection_id));
                dep.insert("wire_model_id".into(), Value::String(wire_model_id.clone()));
                if let Some(mot) = seed.get("max_output_tokens") {
                    if !mot.is_null() {
                        dep.insert("max_output_tokens".into(), mot.clone());
                    }
                }
                dep.insert(
                    "identity_confidence".into(),
                    Value::String(identity.confidence.to_owned()),
                );
                dep.insert("probe_status".into(), Value::String("unprobed".into()));
                dep.insert("priority".into(), Value::Number(dep_prio.into()));
                doc_array_mut(&mut document, "deployments")?.push(Value::Object(dep));
            }
        }
    }

    let deployed_offerings: BTreeSet<String> = doc_array(&document, "deployments")?
        .iter()
        .map(|r| py_text_or_empty(r.get("offering_id")))
        .collect();
    let mut connection_by_access: BTreeMap<String, String> = BTreeMap::new();
    for conn in doc_array(&document, "connections")? {
        connection_by_access.insert(
            py_text_or_empty(conn.get("provider_access_id")),
            py_text_or_empty(conn.get("connection_id")),
        );
    }
    let mut blocked_deps: Vec<Value> = Vec::new();
    for offering in doc_array_mut(&mut document, "offerings")? {
        let oid = py_text_or_empty(offering.get("offering_id"));
        if deployed_offerings.contains(&oid) {
            continue;
        }
        offering
            .as_object_mut()
            .ok_or_else(|| RoutingError::routing("offering row must be an object"))?
            .insert("enabled".into(), Value::Bool(false));
        let fallback_wire = {
            let p = py_text_or_empty(offering.get("pending_model_id"));
            if p.is_empty() {
                oid.clone()
            } else {
                p
            }
        };
        let access_id = py_text_or_empty(offering.get("provider_access_id"));
        let conn_id = connection_by_access
            .get(&access_id)
            .cloned()
            .unwrap_or_default();
        blocked_deps.push(json!({
            "deployment_id": stable_id("dep", &[&oid, "blocked"]),
            "offering_id": oid,
            "connection_id": conn_id,
            "wire_model_id": format!("blocked/{fallback_wire}"),
            "identity_confidence": "pending",
            "probe_status": "unprobed",
            "priority": 1_000_000,
        }));
    }
    doc_array_mut(&mut document, "deployments")?.extend(blocked_deps);

    for cred in doc_array_mut(&mut document, "credentials")? {
        let models_arr = cred
            .get("authorization")
            .and_then(|a| a.get("models"))
            .and_then(Value::as_array)
            .ok_or_else(|| RoutingError::routing("credential authorization.models missing"))?;
        let mut unique: BTreeMap<(String, String), Value> = BTreeMap::new();
        for row in models_arr {
            unique.insert(
                (
                    py_text_or_empty(row.get("creator_id")),
                    py_text_or_empty(row.get("model_id")),
                ),
                row.clone(),
            );
        }
        if let Some(auth) = cred.get_mut("authorization").and_then(Value::as_object_mut) {
            auth.insert(
                "models".into(),
                Value::Array(unique.into_values().collect()),
            );
        }
    }

    fold_dated_pin_list_pricing(&mut document);

    match normalize_document(&document, None, defaults, extra_thinking_formats) {
        Ok(norm) => document = norm,
        Err(exc) => {
            issues.push(make_issue(
                "error",
                &exc.kind,
                exc.message,
                exc.field,
                Vec::new(),
            ));
        }
    }

    Ok(json!({
        "contract_version": CONTRACT_VERSION,
        "document": document,
        "issues": issues,
        "source_digest": source_digest,
        "redacted_backup": redacted_backup,
        "secrets": pending_secrets,
    }))
}

pub fn validate_migration_plan(
    document: &Value,
    has_blocking_issues: bool,
    planned_secret_references: &[String],
    existing_secret_references: &[String],
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
    now: f64,
) -> Result<Value, RoutingError> {
    if has_blocking_issues {
        return Err(RoutingError::routing("migration plan has blocking issues")
            .with_kind("model_routing_migration_blocked"));
    }
    let norm = normalize_document(document, None, defaults, extra_thinking_formats)?;
    let mut available: BTreeSet<String> = planned_secret_references.iter().cloned().collect();
    available.extend(existing_secret_references.iter().cloned());

    let missing: Vec<String> = norm
        .get("credentials")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let sr = py_text_or_empty(c.get("secret_reference"));
                    (!sr.is_empty() && !available.contains(&sr)).then_some(sr)
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        })
        .unwrap_or_default();
    if !missing.is_empty() {
        let rendered: Vec<String> = missing.iter().map(|s| py_repr_str(s)).collect();
        return Err(RoutingError::routing(format!(
            "migration references missing encrypted secrets: [{}]",
            rendered.join(", ")
        ))
        .with_kind("model_routing_migration_secret_missing"));
    }

    let compiled = CompiledAuthority::from_normalized(norm.clone())?;
    let mut provider_by_access: BTreeMap<String, String> = BTreeMap::new();
    for access in doc_array(&norm, "provider_accesses")? {
        provider_by_access.insert(
            py_text_or_empty(access.get("provider_access_id")),
            py_text_or_empty(access.get("provider_id")),
        );
    }
    let opts = CompileOptions {
        required_capabilities: Vec::new(),
        required_context: 1,
        required_protocols: Vec::new(),
        price_currency: "USD".to_owned(),
        now,
        ..CompileOptions::default()
    };
    let mut candidate_count = 0usize;
    let mut confirmed_offerings = 0usize;
    let mut pending_identities = 0usize;
    for offering in doc_array(&norm, "offerings")? {
        let state = offering
            .get("identity_state")
            .and_then(Value::as_str)
            .unwrap_or("");
        if state == "confirmed" {
            confirmed_offerings += 1;
        } else if state == "pending_identity" {
            pending_identities += 1;
        }
        let aid = py_text_or_empty(offering.get("provider_access_id"));
        let pid = provider_by_access.get(&aid).cloned().unwrap_or_default();
        let oid = py_text_or_empty(offering.get("offering_id"));
        let sel = NativeModelSelection {
            model: None,
            provider_offering: Some(ProviderOfferingRef {
                provider_id: pid,
                offering_id: oid,
            }),
            preferred_provider_id: String::new(),
        };
        let out = compile_candidates(&compiled, &sel, &opts, None)?;
        candidate_count += out.candidates.len();
    }
    if confirmed_offerings > 0 && candidate_count == 0 {
        return Err(
            RoutingError::routing("migration would enable no candidate routes")
                .with_kind("model_routing_migration_no_candidates"),
        );
    }

    let mut entity_counts = Map::new();
    for &name in ENTITY_COLLECTIONS {
        let len = norm.get(name).and_then(Value::as_array).map_or(0, Vec::len);
        entity_counts.insert(name.to_owned(), Value::Number(len.into()));
    }
    let _ = py_str(&Value::Null);
    Ok(json!({
        "entity_counts": Value::Object(entity_counts),
        "secret_references": available.len(),
        "candidate_routes": candidate_count,
        "pending_identities": pending_identities,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_helpers_normalize_protocols_pricing_lifecycle_and_quality_rank() {
        assert_eq!(
            normalize_protocol(Some(&json!("responses")), "https://api.openai.com/v1"),
            "openai_responses"
        );
        assert_eq!(
            normalize_protocol(Some(&json!("openai-responses")), "https://api.x/v1"),
            "openai_responses"
        );
        assert_eq!(
            normalize_protocol(Some(&json!("anthropic")), "https://api.x/v1"),
            "anthropic"
        );
        assert_eq!(
            normalize_protocol(None, "https://api.anthropic.com/v1"),
            "anthropic"
        );
        assert_eq!(
            normalize_protocol(None, "https://api.example.com/v1"),
            "openai"
        );

        // Pricing clamps negatives to 0, uppercases currency, supports camelCase & snake_case cache fields.
        let parsed = parse_pricing(Some(&json!({
            "currency": "usd",
            "input": 2.5,
            "output": -1.0,
            "cacheRead": 0.25,
            "cache_write": 3.0,
        })))
        .unwrap();
        assert_eq!(
            parsed,
            json!({
                "currency": "USD",
                "unit": "per_million_tokens",
                "input": 2.5,
                "output": 0.0,
                "cache_read": 0.25,
                "cache_write": 3.0,
            })
        );
        assert_eq!(parse_pricing(Some(&json!({"input": "bad"}))), None);
        assert_eq!(parse_pricing(None), None);

        assert_eq!(model_lifecycle("gemini-3-preview"), "preview");
        assert_eq!(model_lifecycle("gpt-4o-2025-11-20"), "dated_snapshot");
        assert_eq!(model_lifecycle("gpt-5.4"), "stable");

        let explicit_rank = json!({"quality_rank": 88.5}).as_object().unwrap().clone();
        assert_eq!(quality_rank_of(&explicit_rank), 88.5);
        let intel_rank = json!({"capability_profile": {"intelligence": 92}})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(quality_rank_of(&intel_rank), 92.0);
        let heavy_rank = json!({"capability_profile": {"quality": "heavy"}})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(quality_rank_of(&heavy_rank), 80.0);
        let light_rank = json!({"capability_profile": {"quality": "light"}})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(quality_rank_of(&light_rank), 25.0);
        assert_eq!(quality_rank_of(&Map::new()), 50.0);

        let cr = creator_row("meta-llama_ai");
        assert_eq!(cr["creator_id"], "meta-llama_ai");
        assert_eq!(cr["name"], "Meta Llama Ai");
    }

    fn sample_legacy_inputs() -> (Value, Vec<Value>, Vec<Value>) {
        let server_config = json!({
            "providers": [
                {
                    "id": "openai",
                    "name": "OpenAI",
                    "base_url": "https://api.openai.com/v1",
                    "protocol": "responses",
                    "api_key": "sk-live-secret-12345",
                    "extra_headers": {
                        "X-Custom-Token": "hdr-secret-xyz",
                        "X-App-Name": "Tofu"
                    },
                    "models": [
                        {
                            "id": "gpt-5.4",
                            "capabilities": ["chat"],
                            "context_window": 128_000,
                            "pricing": {"currency": "USD", "input": 3.0, "output": 15.0}
                        },
                        {
                            "id": "custom-unmapped-alpha",
                            "capabilities": ["chat"],
                            "context_window": 32_768
                        }
                    ]
                }
            ]
        });
        let byo_providers = vec![json!({
            "id": "my-byo",
            "name": "My BYO",
            "base_url": "https://byo.example.com/v1",
            "api_key": "sk-byo-secret-99999",
            "models": [
                {"id": "gpt-5.4", "capabilities": ["chat"], "context_window": 128_000}
            ]
        })];
        let official_directory = vec![json!({
            "creator_id": "openai",
            "model_id": "gpt-5.4",
            "display_name": "GPT 5.4",
            "capabilities": ["chat", "vision"],
            "context_window": 128_000,
            "quality_rank": 95,
            "pricing": {"currency": "USD", "input": 3.0, "output": 15.0}
        })];
        (server_config, byo_providers, official_directory)
    }

    #[test]
    fn plan_and_validate_legacy_migration_redacts_secrets_is_idempotent_and_enforces_gates() {
        let (server_config, byo_providers, official) = sample_legacy_inputs();
        let price_names = Map::new();
        let defaults = ModelDefaultsTable::default();

        // Malformed non-object server_config refused.
        let bad = plan_legacy_migration(
            &json!(["not-an-object"]),
            &[],
            &official,
            &price_names,
            &defaults,
            &[],
        )
        .unwrap_err();
        assert_eq!(bad.message, "server_config must be an object");

        // Run migration twice and assert full deterministic idempotency.
        let plan1 = plan_legacy_migration(
            &server_config,
            &byo_providers,
            &official,
            &price_names,
            &defaults,
            &[],
        )
        .unwrap();
        let plan2 = plan_legacy_migration(
            &server_config,
            &byo_providers,
            &official,
            &price_names,
            &defaults,
            &[],
        )
        .unwrap();
        assert_eq!(plan1["source_digest"], plan2["source_digest"]);
        assert_eq!(plan1["document"], plan2["document"]);
        assert_eq!(plan1["secrets"], plan2["secrets"]);

        // Redacted backup must NOT leak any raw API key, OAuth token, or secret header.
        let backup_str = serde_json::to_string(&plan1["redacted_backup"]).unwrap();
        assert!(!backup_str.contains("sk-live-secret-12345"));
        assert!(!backup_str.contains("sk-byo-secret-99999"));
        assert!(!backup_str.contains("hdr-secret-xyz"));
        assert!(backup_str.contains("\"***\""));
        assert!(backup_str.contains("X-App-Name"));
        assert_eq!(
            plan1["redacted_backup"]["server_config"]["providers"][0]["extra_headers"]
                ["X-Custom-Token"],
            "***"
        );
        assert_eq!(
            plan1["redacted_backup"]["server_config"]["providers"][0]["extra_headers"]
                ["X-App-Name"],
            "Tofu"
        );

        // Regression test: OAuth secret tokens and Authorization headers are also redacted in redacted_backup.
        let oauth_plan = plan_legacy_migration(
            &json!({
                "providers": [{
                    "id": "oauth-prov",
                    "name": "OAuth Prov",
                    "base_url": "https://oauth.example/v1",
                    "oauth": "raw-oauth-token-secret",
                    "extra_headers": {"Authorization": "Bearer secret-bearer", "X-Safe": "ok"},
                    "models": [{"id": "gpt-5.4"}]
                }]
            }),
            &[],
            &official,
            &price_names,
            &defaults,
            &[],
        )
        .unwrap();
        let oauth_backup = serde_json::to_string(&oauth_plan["redacted_backup"]).unwrap();
        assert!(!oauth_backup.contains("raw-oauth-token-secret"));
        assert!(!oauth_backup.contains("secret-bearer"));
        assert_eq!(
            oauth_plan["redacted_backup"]["server_config"]["providers"][0]["oauth"],
            "***"
        );
        assert_eq!(
            oauth_plan["redacted_backup"]["server_config"]["providers"][0]["extra_headers"]
                ["Authorization"],
            "***"
        );
        assert_eq!(
            oauth_plan["redacted_backup"]["server_config"]["providers"][0]["extra_headers"]
                ["X-Safe"],
            "ok"
        );

        // Document itself contains zero raw secrets; public connection header survived while secret header moved to envelope.
        let doc_str = serde_json::to_string(&plan1["document"]).unwrap();
        assert!(!doc_str.contains("sk-live-secret-12345"));
        assert!(!doc_str.contains("hdr-secret-xyz"));
        assert!(doc_str.contains("X-App-Name"));

        // Official model confirmed, unmapped model becomes pending_identity.
        let offerings = plan1["document"]["offerings"].as_array().unwrap();
        assert!(offerings.iter().any(|o| {
            o["identity_state"] == "confirmed" && o["model"]["model_id"] == "gpt-5.4"
        }));
        assert!(offerings.iter().any(|o| {
            o["identity_state"] == "pending_identity"
                && o["pending_model_id"] == "custom-unmapped-alpha"
        }));

        // Secrets contain `tofu.credential-secret/v1` envelopes with secret header extracted.
        let secrets = plan1["secrets"].as_array().unwrap();
        assert_eq!(secrets.len(), 2);
        let planned_refs: Vec<String> = secrets
            .iter()
            .map(|s| s["secret_reference"].as_str().unwrap().to_owned())
            .collect();
        let oa_secret = secrets
            .iter()
            .find(|s| {
                s["plaintext"]
                    .as_str()
                    .unwrap()
                    .contains("sk-live-secret-12345")
            })
            .unwrap();
        let oa_env: Value = serde_json::from_str(oa_secret["plaintext"].as_str().unwrap()).unwrap();
        assert_eq!(oa_env["format"], "tofu.credential-secret/v1");
        assert_eq!(oa_env["extra_headers"]["X-Custom-Token"], "hdr-secret-xyz");

        // validate_migration_plan succeeds when all planned secret refs are supplied.
        let summary = validate_migration_plan(
            &plan1["document"],
            false,
            &planned_refs,
            &[],
            &defaults,
            &[],
            1000.0,
        )
        .unwrap();
        assert_eq!(summary["secret_references"], 2);
        assert_eq!(summary["pending_identities"], 1);
        assert!(summary["candidate_routes"].as_u64().unwrap() >= 2);

        // Blocking issues refused.
        let blocked = validate_migration_plan(
            &plan1["document"],
            true,
            &planned_refs,
            &[],
            &defaults,
            &[],
            1000.0,
        )
        .unwrap_err();
        assert_eq!(blocked.kind, "model_routing_migration_blocked");

        // Missing secret references refused.
        let missing_sec =
            validate_migration_plan(&plan1["document"], false, &[], &[], &defaults, &[], 1000.0)
                .unwrap_err();
        assert_eq!(missing_sec.kind, "model_routing_migration_secret_missing");

        // Document with confirmed offering but all credentials disabled -> model_routing_migration_no_candidates.
        let mut disabled_doc = plan1["document"].clone();
        for cred in disabled_doc["credentials"].as_array_mut().unwrap() {
            cred["enabled"] = json!(false);
        }
        let no_cands = validate_migration_plan(
            &disabled_doc,
            false,
            &planned_refs,
            &[],
            &defaults,
            &[],
            1000.0,
        )
        .unwrap_err();
        assert_eq!(no_cands.kind, "model_routing_migration_no_candidates");
    }

    #[test]
    fn plan_legacy_migration_reports_blocking_issues_on_duplicate_wires_and_unknown_request_faces()
    {
        let (_, _, official) = sample_legacy_inputs();
        let bad_config = json!({
            "providers": [
                {
                    "id": "dup-prov",
                    "name": "Dup Provider",
                    "base_url": "https://dup.example.com/v1",
                    "api_key": "sk-dup-1",
                    "faces": {
                        "face-a": {
                            "base_url": "https://dup.example.com/face-a/v1",
                            "extra_headers": {"X-Auth-Secret": "leak"}
                        }
                    },
                    "models": [
                        {
                            "id": "gpt-5.4",
                            "request_ids": ["same-wire", "bad-face-wire"],
                            "request_faces": {"bad-face-wire": "missing-face"}
                        },
                        {
                            "id": "custom-other",
                            "request_ids": ["same-wire"]
                        }
                    ]
                }
            ]
        });
        let plan = plan_legacy_migration(
            &bad_config,
            &[],
            &official,
            &Map::new(),
            &ModelDefaultsTable::default(),
            &[],
        )
        .unwrap();
        let issues = plan["issues"].as_array().unwrap();
        assert!(issues
            .iter()
            .any(|i| i["code"] == "unknown_request_face" && i["severity"] == "error"));
        assert!(issues
            .iter()
            .any(|i| i["code"] == "ambiguous_wire_model_id" && i["severity"] == "error"));
        assert!(issues
            .iter()
            .any(|i| i["code"] == "face_secret_headers_ignored" && i["severity"] == "warning"));
        // Face secret header must not leak into redacted_backup either.
        let backup_str = serde_json::to_string(&plan["redacted_backup"]).unwrap();
        assert!(!backup_str.contains("leak"));
    }
}
