//! Pure-Rust reasoning control choices, restoration tables, and composer control
//! projection — ported from `packages/tofu-model-routing/src` and the control
//! resolution rules of `packages/tofu-core-rs/src/engine`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::domain::{ModelRef, NativeModelSelection, ProviderOfferingRef};
use crate::error::RoutingError;
use crate::health::SUPPORTED_NATIVE_WIRE_PROTOCOLS;
use crate::inference::{
    candidate_inference_metadata, resolve_inference_profile, validate_inference_profile,
};
use crate::json_util::{as_plain_object, py_text_or_empty, py_truthy};
use crate::model_defaults::ModelDefaultsTable;
use crate::offering::apply_inherited_model_fields_val;
use crate::selection::CompiledAuthority;
use crate::traversal::{compile_candidates, CompileOptions};

const RESTORABLE_DEPTHS: &[&str] = &[
    "off", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "lowest", "enabled", "none",
];
const RANKED_DEPTHS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
const BUILTIN_WIRE_FORMATS: &[&str] = &[
    "thinking_type",
    "reasoning_effort",
    "enable_thinking",
    "chat_template_kwargs",
    "reasoning_split",
    "local_cli_effort_wire",
];
const CHAT_PROTOCOLS_BUF: [&str; SUPPORTED_NATIVE_WIRE_PROTOCOLS.len() + 1] = {
    let mut out = [""; SUPPORTED_NATIVE_WIRE_PROTOCOLS.len() + 1];
    let mut i = 0;
    while i < SUPPORTED_NATIVE_WIRE_PROTOCOLS.len() {
        out[i] = SUPPORTED_NATIVE_WIRE_PROTOCOLS[i];
        i += 1;
    }
    out[SUPPORTED_NATIVE_WIRE_PROTOCOLS.len()] = "local_cli";
    out
};
const CHAT_PROTOCOLS: &[&str] = &CHAT_PROTOCOLS_BUF;

fn ranked_index(depth: &str) -> Option<usize> {
    RANKED_DEPTHS.iter().position(|&d| d == depth)
}

pub fn canonical_ordering(efforts: &[String], reasoning: &Map<String, Value>) -> Vec<String> {
    let disabled = reasoning.get("disabled_effort").and_then(Value::as_str);
    let selectable: Vec<&String> = efforts
        .iter()
        .filter(|e| e.as_str() != "none" && Some(e.as_str()) != disabled)
        .collect();
    let mut known: Vec<&String> = selectable
        .iter()
        .copied()
        .filter(|e| ranked_index(e).is_some())
        .collect();
    known.sort_by_key(|e| ranked_index(e).unwrap_or(usize::MAX));
    let unknown: Vec<&String> = selectable
        .iter()
        .copied()
        .filter(|e| ranked_index(e).is_none())
        .collect();
    let mut out = Vec::with_capacity(selectable.len());
    let (mut ki, mut ui) = (0usize, 0usize);
    for e in selectable {
        if ranked_index(e).is_some() {
            out.push(known[ki].clone());
            ki += 1;
        } else {
            out.push(unknown[ui].clone());
            ui += 1;
        }
    }
    out
}

fn cheapest_rung(efforts: &[String], reasoning: &Map<String, Value>) -> Option<String> {
    canonical_ordering(efforts, reasoning).into_iter().next()
}

fn clamp_preset(value: &str, efforts: &[String], reasoning: &Map<String, Value>) -> Option<String> {
    let mapped = if efforts.iter().any(|e| e == value) {
        value.to_owned()
    } else {
        reasoning
            .get("effort_map")
            .and_then(as_plain_object)
            .and_then(|m| m.get(value))
            .and_then(Value::as_str)
            .unwrap_or(value)
            .to_owned()
    };
    if efforts.iter().any(|e| e == &mapped) {
        return Some(mapped);
    }
    let order = canonical_ordering(efforts, reasoning);
    if let Some(target_rank) = ranked_index(value) {
        let below: Vec<&String> = order
            .iter()
            .filter(|e| ranked_index(e).is_some_and(|r| r <= target_rank))
            .collect();
        if let Some(last) = below.last() {
            return Some((*last).clone());
        }
    }
    if let Some(default) = reasoning.get("default_effort").and_then(Value::as_str) {
        if efforts.iter().any(|e| e == default) {
            return Some(default.to_owned());
        }
    }
    order.into_iter().next()
}

/// Pure-Rust reasoning control resolution matching `packages/tofu-core-rs/src/engine`.
pub fn resolve_reasoning_control(
    reasoning: &Map<String, Value>,
    mode_in: &str,
    value: Option<&str>,
    registered_dialects: &BTreeSet<String>,
) -> Result<(String, bool, Option<String>, String), &'static str> {
    let fmt = reasoning
        .get("wire_format")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let support = reasoning
        .get("support")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let mut mode = mode_in.to_owned();
    let mut enabled = !matches!(mode.as_str(), "off" | "default");

    if mode == "default" {
        if support == "supported" && fmt == "reasoning_effort" {
            if let Some(default) = reasoning.get("default_effort").and_then(Value::as_str) {
                return Ok((
                    fmt.to_owned(),
                    true,
                    Some(default.to_owned()),
                    "default".to_owned(),
                ));
            }
        }
        return Ok((fmt.to_owned(), false, None, "default".to_owned()));
    }
    if support != "supported" {
        if mode == "off" && support == "unsupported" {
            return Ok(("none".to_owned(), false, None, "off".to_owned()));
        }
        return Err("unsupported_reasoning");
    }
    if reasoning.get("effort_knowledge").and_then(Value::as_str) == Some("undocumented") {
        if mode == "exact" {
            return Err("unsupported_effort");
        }
        return Ok((fmt.to_owned(), false, None, "default".to_owned()));
    }
    let cannot_disable = reasoning.get("can_disable").and_then(Value::as_bool) != Some(true);
    if mode == "off" && cannot_disable {
        mode = "lowest".to_owned();
        enabled = true;
    }
    if fmt == "none" {
        return Err("unrepresentable_reasoning");
    }
    if !BUILTIN_WIRE_FORMATS.contains(&fmt) && !registered_dialects.contains(fmt) {
        return Err("unknown_dialect");
    }

    let efforts: Vec<String> = reasoning
        .get("supported_efforts")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let resolved: Option<String> = match mode.as_str() {
        "exact" => {
            let Some(v) = value else {
                return Err("unsupported_effort");
            };
            if !efforts.iter().any(|e| e == v) {
                return Err("unsupported_effort");
            }
            Some(v.to_owned())
        }
        "preset" => clamp_preset(value.unwrap_or(""), &efforts, reasoning),
        "lowest" => cheapest_rung(&efforts, reasoning),
        "enabled" => reasoning
            .get("default_effort")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| cheapest_rung(&efforts, reasoning)),
        "off" => reasoning
            .get("disabled_effort")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| {
                if efforts.iter().any(|e| e == "none") {
                    Some("none".to_owned())
                } else {
                    None
                }
            }),
        _ => None,
    };

    if let Some(ref res) = resolved {
        if !efforts.iter().any(|e| e == res) {
            return Err("unsupported_effort");
        }
        let disabled = reasoning.get("disabled_effort").and_then(Value::as_str);
        if enabled && (res == "none" || Some(res.as_str()) == disabled) {
            return Err("unsupported_effort");
        }
    }
    if fmt == "reasoning_effort" && resolved.is_none() {
        return Err("unrepresentable_reasoning");
    }
    Ok((fmt.to_owned(), enabled, resolved, mode))
}

/// Check whether every registration reasoning intent compiles cleanly to the declared wire format.
pub fn verify_reasoning_compiles(profile: &Value, registered_dialects: &BTreeSet<String>) -> bool {
    let Ok(validated) = validate_inference_profile(profile, "inference_profile") else {
        return false;
    };
    let Some(reasoning) = validated.get("reasoning").and_then(as_plain_object) else {
        return false;
    };
    let mut intents: Vec<(&str, Option<&str>)> = vec![("enabled", None)];
    if py_truthy(reasoning.get("can_disable")) {
        intents.push(("off", None));
    }
    let disabled = reasoning.get("disabled_effort").and_then(Value::as_str);
    if let Some(efforts) = reasoning.get("supported_efforts").and_then(Value::as_array) {
        for item in efforts {
            let Some(eff) = item.as_str() else {
                return false;
            };
            if eff != "none" && Some(eff) != disabled {
                if eff.is_empty() || eff.chars().count() > 64 {
                    return false;
                }
                intents.push(("exact", Some(eff)));
            }
        }
    }
    for (mode, val) in intents {
        if resolve_reasoning_control(reasoning, mode, val, registered_dialects).is_err() {
            return false;
        }
    }
    true
}

pub fn clamp_reasoning_depth(selectable: &[String], depth: &str) -> String {
    if depth == "default" || selectable.iter().any(|s| s == depth) {
        return depth.to_owned();
    }
    let rungs: Vec<&String> = selectable
        .iter()
        .filter(|d| !matches!(d.as_str(), "default" | "off" | "lowest"))
        .collect();
    if matches!(depth, "off" | "lowest" | "none") {
        if depth == "none" && selectable.iter().any(|s| s == "off") {
            return "off".to_owned();
        }
        return rungs
            .first()
            .map(|s| (*s).clone())
            .unwrap_or_else(|| "default".to_owned());
    }
    let Some(target) = ranked_index(depth) else {
        return "default".to_owned();
    };
    let mut best: Option<(usize, &String)> = None;
    for d in rungs {
        if let Some(r) = ranked_index(d) {
            if r <= target && best.is_none_or(|(br, _)| r > br) {
                best = Some((r, d));
            }
        }
    }
    best.map(|(_, s)| s.clone())
        .unwrap_or_else(|| "default".to_owned())
}

pub fn reasoning_depth_restoration(selectable: &[String]) -> Value {
    let mut replacements = Map::new();
    for &depth in RESTORABLE_DEPTHS {
        if !selectable.iter().any(|s| s == depth) {
            replacements.insert(
                depth.to_owned(),
                Value::String(clamp_reasoning_depth(selectable, depth)),
            );
        }
    }
    json!({
        "fallback": "default",
        "replacements": replacements,
    })
}

/// Port of `controls._choices(profile)` returning `(support, can_disable, depths)`.
pub fn reasoning_choices(
    profile: &Value,
    registered_dialects: &BTreeSet<String>,
) -> (String, Option<bool>, Vec<String>) {
    let empty = Map::new();
    let reasoning = as_plain_object(profile)
        .and_then(|p| p.get("reasoning"))
        .and_then(as_plain_object)
        .unwrap_or(&empty);
    let support = reasoning
        .get("support")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let mut disable = reasoning.get("can_disable").and_then(Value::as_bool);
    let mut choices = vec!["default".to_owned()];
    if support == "unsupported" {
        return (
            support.to_owned(),
            Some(true),
            vec!["default".to_owned(), "off".to_owned()],
        );
    }
    if support != "supported"
        || !reasoning
            .get("wire_format")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        return ("unknown".to_owned(), None, choices);
    }

    let efforts: Vec<String> = reasoning
        .get("supported_efforts")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let disabled = reasoning
        .get("disabled_effort")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let depths: Vec<String> = if !efforts.is_empty() {
        let mut list = vec!["off".to_owned()];
        for e in &efforts {
            if e != "none" && e != disabled {
                list.push(e.clone());
            }
        }
        list
    } else {
        vec!["off".to_owned(), "enabled".to_owned()]
    };

    for depth in depths {
        if depth == "off" && disable != Some(true) {
            continue;
        }
        let mode = if matches!(depth.as_str(), "off" | "lowest" | "enabled") {
            depth.as_str()
        } else {
            "preset"
        };
        let Ok((_, enabled, resolved, out_mode)) =
            resolve_reasoning_control(reasoning, mode, Some(&depth), registered_dialects)
        else {
            continue;
        };
        if mode == "off" && (out_mode != "off" || enabled) {
            continue;
        }
        if mode == "preset" && resolved.as_deref() != Some(depth.as_str()) {
            continue;
        }
        if mode == "enabled" && !enabled {
            continue;
        }
        if !choices.iter().any(|c| c == &depth) {
            choices.push(depth);
        }
    }
    if disable == Some(true) && !choices.iter().any(|c| c == "off") {
        disable = None;
    }
    (support.to_owned(), disable, choices)
}

/// A long-running mode is not an effort rung. The model declaration alone
/// cannot grant it to a compatible proxy. Use this same check at send time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersistentRoute {
    OpenAi,
    Codex,
}

pub fn persistent_route(
    profile: &Value,
    protocol: &str,
    base_url: &str,
    model: &str,
) -> Option<PersistentRoute> {
    if !matches!(protocol, "responses" | "openai_responses")
        || model != "gpt-6.3-astra"
        || profile["features"]["responses_persistent_reasoning"] != "supported"
        || profile["reasoning"]["support"] != "supported"
        || profile["reasoning"]["wire_format"] != "reasoning_effort"
    {
        return None;
    }
    match base_url.trim_end_matches('/') {
        "https://api.openai.com/v1" | "https://api.openai.com/v1/responses"
            if profile["responses"]["feature_profile"] != "codex" =>
        {
            Some(PersistentRoute::OpenAi)
        }
        "https://chatgpt.com/backend-api/codex"
        | "https://chatgpt.com/backend-api/codex/responses" => {
            // The Codex ChatGPT-account endpoint rejects models outside its
            // accessible catalog (e.g. `gpt-6.3-astra`); they are API-key
            // OpenAI routes only, never a persistent Codex route.
            crate::provider_capabilities::codex_chatgpt_account_supports_model(model)
                .then_some(PersistentRoute::Codex)
        }
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct ChoiceState {
    persistent: bool,
    support: String,
    can_disable: Option<bool>,
    depths: Vec<String>,
    default_effort: Option<Value>,
}

/// Port of `controls.reasoning_controls(document)`.
/// Returns `(rows, resolved_deployments)` where `resolved_deployments` is only populated
/// when `track_resolved` is true (for monkeypatch spy tests on `resolve_inference_profile`).
pub fn reasoning_controls(
    document: &Value,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
    registered_dialects: &BTreeSet<String>,
    track_resolved: bool,
    now: f64,
) -> Result<(Vec<Value>, Vec<Value>), RoutingError> {
    reasoning_controls_with_excluded(
        document,
        defaults,
        extra_thinking_formats,
        registered_dialects,
        track_resolved,
        now,
        &BTreeSet::new(),
    )
}

/// Variant of `reasoning_controls` accepting connection IDs that are currently
/// unavailable on the host (for example, an uninstalled or outdated `local_cli`
/// runtime) so they project as `no_route` without mutating persisted user switches.
pub fn reasoning_controls_with_excluded(
    document: &Value,
    defaults: &ModelDefaultsTable,
    extra_thinking_formats: &[String],
    registered_dialects: &BTreeSet<String>,
    track_resolved: bool,
    now: f64,
    excluded_connection_ids: &BTreeSet<String>,
) -> Result<(Vec<Value>, Vec<Value>), RoutingError> {
    let authority = CompiledAuthority::build(document, false, defaults, extra_thinking_formats)?;
    reasoning_controls_with_authority(
        document,
        &authority,
        registered_dialects,
        track_resolved,
        now,
        excluded_connection_ids,
    )
}

/// Variant of [`reasoning_controls_with_excluded`] accepting a pre-compiled
/// [`CompiledAuthority`] (for example from [`CompiledAuthority::from_normalized`])
/// so callers that already normalized `raw_document` normalize only once.
pub fn reasoning_controls_with_authority(
    raw_document: &Value,
    authority: &CompiledAuthority,
    registered_dialects: &BTreeSet<String>,
    track_resolved: bool,
    now: f64,
    excluded_connection_ids: &BTreeSet<String>,
) -> Result<(Vec<Value>, Vec<Value>), RoutingError> {
    let raw_doc = as_plain_object(raw_document)
        .ok_or_else(|| RoutingError::routing("model routing document must be an object"))?;

    let mut accesses: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = raw_doc.get("provider_accesses").and_then(Value::as_array) {
        for row in arr {
            if let Some(obj) = as_plain_object(row) {
                accesses.insert(py_text_or_empty(obj.get("provider_access_id")), obj);
            }
        }
    }
    let mut models: BTreeMap<(String, String), &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = raw_doc.get("models").and_then(Value::as_array) {
        for row in arr {
            if let Some(obj) = as_plain_object(row) {
                models.insert(
                    (
                        py_text_or_empty(obj.get("creator_id")),
                        py_text_or_empty(obj.get("model_id")),
                    ),
                    obj,
                );
            }
        }
    }

    let mut selections: Vec<NativeModelSelection> = Vec::new();
    if let Some(arr) = raw_doc.get("models").and_then(Value::as_array) {
        for row in arr {
            if let Some(obj) = as_plain_object(row) {
                selections.push(NativeModelSelection {
                    model: Some(ModelRef {
                        creator_id: py_text_or_empty(obj.get("creator_id")),
                        model_id: py_text_or_empty(obj.get("model_id")),
                    }),
                    provider_offering: None,
                    preferred_provider_id: String::new(),
                });
            }
        }
    }
    if let Some(arr) = raw_doc.get("offerings").and_then(Value::as_array) {
        for offering in arr {
            if let Some(off) = as_plain_object(offering) {
                if off.get("identity_state").and_then(Value::as_str) == Some("pending_identity") {
                    let aid = py_text_or_empty(off.get("provider_access_id"));
                    let provider = accesses
                        .get(&aid)
                        .map(|a| py_text_or_empty(a.get("provider_id")))
                        .unwrap_or_default();
                    let oid = py_text_or_empty(off.get("offering_id"));
                    selections.push(NativeModelSelection {
                        model: None,
                        provider_offering: Some(ProviderOfferingRef {
                            provider_id: provider.clone(),
                            offering_id: oid,
                        }),
                        preferred_provider_id: provider,
                    });
                }
            }
        }
    }

    let chat_protocols: Vec<String> = CHAT_PROTOCOLS.iter().map(|s| (*s).to_owned()).collect();
    let req_caps: Vec<String> = vec!["text".to_owned()];
    let opts = CompileOptions {
        required_capabilities: req_caps,
        required_context: 1,
        required_protocols: chat_protocols,
        max_input_price: None,
        max_output_price: None,
        price_currency: "USD".to_owned(),
        cache_affinity_connection_id: String::new(),
        excluded_deployment_ids: BTreeSet::new(),
        excluded_connection_ids: excluded_connection_ids.clone(),
        excluded_credential_ids: BTreeSet::new(),
        one_authorization_witness: true,
        max_candidates: None,
        account_quota: BTreeMap::new(),
        now,
        health_now: None,
        track_credential_checks: false,
    };

    let mut groups: BTreeMap<(String, String, String, String), Vec<ChoiceState>> = BTreeMap::new();
    let mut auto_native: BTreeMap<(String, String), Vec<ChoiceState>> = BTreeMap::new();
    let mut auto_cli: BTreeMap<(String, String), Vec<ChoiceState>> = BTreeMap::new();
    let mut cache: BTreeMap<String, ChoiceState> = BTreeMap::new();
    let mut resolved_deployments: Vec<Value> = Vec::new();

    for selection in &selections {
        let out = compile_candidates(authority, selection, &opts, None)?;
        for cand in out.candidates {
            let dep_id = py_text_or_empty(cand.deployment.get("deployment_id"));
            let state = if let Some(cached) = cache.get(&dep_id) {
                cached.clone()
            } else {
                let meta = candidate_inference_metadata(
                    cand.model.as_ref(),
                    Some(&cand.offering),
                    Some(&cand.connection),
                    Some(&cand.deployment),
                )?;
                let profile = meta
                    .get("inference_profile")
                    .cloned()
                    .unwrap_or(Value::Null);
                let (support, can_disable, depths) =
                    reasoning_choices(&profile, registered_dialects);
                let default_effort = profile
                    .get("reasoning")
                    .and_then(as_plain_object)
                    .and_then(|r| r.get("default_effort"))
                    .cloned();
                if track_resolved {
                    resolved_deployments.push(json!({
                        "model": cand.model,
                        "offering": cand.offering,
                        "connection": cand.connection,
                        "deployment": cand.deployment,
                    }));
                }
                let st = ChoiceState {
                    persistent: persistent_route(
                        &profile,
                        cand.connection["protocol"].as_str().unwrap_or_default(),
                        cand.connection["base_url"].as_str().unwrap_or_default(),
                        cand.deployment["wire_model_id"]
                            .as_str()
                            .unwrap_or_default(),
                    )
                    .is_some(),
                    support,
                    can_disable,
                    depths,
                    default_effort,
                };
                cache.insert(dep_id, st.clone());
                st
            };
            let provider_id = py_text_or_empty(cand.provider.get("provider_id"));
            let off_id = py_text_or_empty(cand.offering.get("offering_id"));
            let is_local_cli =
                cand.connection.get("protocol").and_then(Value::as_str) == Some("local_cli");
            if let Some(model) = cand.model.as_ref() {
                let creator_id = py_text_or_empty(model.get("creator_id"));
                let model_id = py_text_or_empty(model.get("model_id"));
                if is_local_cli {
                    auto_cli
                        .entry((creator_id.clone(), model_id.clone()))
                        .or_default()
                        .push(state.clone());
                } else {
                    auto_native
                        .entry((creator_id.clone(), model_id.clone()))
                        .or_default()
                        .push(state.clone());
                }
                groups
                    .entry((
                        creator_id.clone(),
                        model_id.clone(),
                        provider_id.clone(),
                        off_id,
                    ))
                    .or_default()
                    .push(state.clone());
                groups
                    .entry((creator_id, model_id, provider_id, String::new()))
                    .or_default()
                    .push(state);
            } else {
                let model_id = py_text_or_empty(cand.offering.get("pending_model_id"));
                groups
                    .entry((String::new(), model_id, provider_id, off_id))
                    .or_default()
                    .push(state);
            }
        }
    }

    // In auto mode (`provider_id = ""`), native HTTP/OAuth routes always take
    // precedence over `local_cli` routes; only models whose sole available
    // route is `local_cli` project CLI controls into the auto slot.
    let auto_keys: BTreeSet<(String, String)> =
        auto_native.keys().chain(auto_cli.keys()).cloned().collect();
    for (creator_id, model_id) in auto_keys {
        let states = auto_native
            .remove(&(creator_id.clone(), model_id.clone()))
            .or_else(|| auto_cli.remove(&(creator_id.clone(), model_id.clone())))
            .unwrap_or_default();
        if !states.is_empty() {
            groups.insert((creator_id, model_id, String::new(), String::new()), states);
        }
    }

    let mut unavailable: BTreeMap<(String, String, String, String), Vec<ChoiceState>> =
        BTreeMap::new();
    if let Some(arr) = raw_doc.get("offerings").and_then(Value::as_array) {
        for offering in arr {
            let Some(off) = as_plain_object(offering) else {
                continue;
            };
            if !off.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                continue;
            }
            let model_ref = off.get("model").and_then(as_plain_object);
            let creator = model_ref
                .map(|r| py_text_or_empty(r.get("creator_id")))
                .unwrap_or_default();
            let model = model_ref
                .map(|r| py_text_or_empty(r.get("model_id")))
                .unwrap_or_else(|| py_text_or_empty(off.get("pending_model_id")));
            let model_row = models.get(&(creator.clone(), model.clone())).copied();
            let mut visible = off.clone();
            apply_inherited_model_fields_val(&mut visible, model_row)?;
            let has_text = visible
                .get("capabilities")
                .and_then(Value::as_array)
                .is_some_and(|caps| caps.iter().any(|c| c.as_str() == Some("text")));
            if !has_text {
                continue;
            }
            let aid = py_text_or_empty(off.get("provider_access_id"));
            let provider = accesses
                .get(&aid)
                .map(|a| py_text_or_empty(a.get("provider_id")))
                .unwrap_or_default();
            let off_id = py_text_or_empty(off.get("offering_id"));
            let mut keys = vec![(creator.clone(), model.clone(), provider.clone(), off_id)];
            if !creator.is_empty() {
                keys.push((
                    creator.clone(),
                    model.clone(),
                    provider.clone(),
                    String::new(),
                ));
                keys.push((creator.clone(), model.clone(), String::new(), String::new()));
            }
            keys.retain(|k| !groups.contains_key(k));
            if keys.is_empty() {
                continue;
            }
            let model_val = model_row.map(|m| Value::Object(m.clone()));
            let profile = Value::Object(resolve_inference_profile(
                model_val.as_ref(),
                Some(offering),
                None,
                None,
            )?);
            let (support, can_disable, depths) = reasoning_choices(&profile, registered_dialects);
            let default_effort = profile
                .get("reasoning")
                .and_then(as_plain_object)
                .and_then(|r| r.get("default_effort"))
                .cloned();
            let st = ChoiceState {
                persistent: false,
                support,
                can_disable,
                depths,
                default_effort,
            };
            for key in keys {
                unavailable.entry(key).or_default().push(st.clone());
            }
        }
    }

    let unavailable_keys: BTreeSet<(String, String, String, String)> =
        unavailable.keys().cloned().collect();
    for (k, v) in unavailable {
        groups.insert(k, v);
    }

    let mut result = Vec::with_capacity(groups.len());
    for ((creator, model, provider, offering), states) in groups {
        let supports: BTreeSet<&str> = states.iter().map(|s| s.support.as_str()).collect();
        let support = if supports.len() == 1 {
            supports
                .iter()
                .next()
                .copied()
                .unwrap_or("unknown")
                .to_owned()
        } else {
            "unknown".to_owned()
        };
        let disables: BTreeSet<Option<bool>> = states.iter().map(|s| s.can_disable).collect();
        let disable = if disables.len() == 1 {
            disables.iter().next().copied().flatten()
        } else {
            None
        };
        let mut common: BTreeSet<&str> = states[0].depths.iter().map(String::as_str).collect();
        for st in states.iter().skip(1) {
            let cur: BTreeSet<&str> = st.depths.iter().map(String::as_str).collect();
            common.retain(|d| cur.contains(d));
        }
        let depths: Vec<String> = states[0]
            .depths
            .iter()
            .filter(|d| common.contains(d.as_str()))
            .cloned()
            .collect();

        let first_def = states[0].default_effort.clone();
        let default_depth = if states.iter().all(|s| s.default_effort == first_def) {
            first_def.unwrap_or(Value::Null)
        } else {
            Value::Null
        };

        let available = !unavailable_keys.contains(&(
            creator.clone(),
            model.clone(),
            provider.clone(),
            offering.clone(),
        ));
        let mut row = Map::new();
        row.insert("creator_id".into(), Value::String(creator));
        row.insert("model_id".into(), Value::String(model));
        row.insert("provider_id".into(), Value::String(provider));
        row.insert("offering_id".into(), Value::String(offering));
        row.insert("support".into(), Value::String(support.clone()));
        row.insert(
            "can_disable".into(),
            disable.map(Value::Bool).unwrap_or(Value::Null),
        );
        row.insert(
            "availability".into(),
            Value::String(if available { "available" } else { "no_route" }.to_owned()),
        );
        row.insert("default_depth".into(), default_depth);
        row.insert(
            "depths".into(),
            Value::Array(depths.iter().cloned().map(Value::String).collect()),
        );
        if available && support == "supported" && states.iter().all(|st| st.persistent) {
            row.insert("persistent".into(), Value::Bool(true));
        }
        if available && support == "supported" && depths.len() > 1 {
            row.insert("restoration".into(), reasoning_depth_restoration(&depths));
        }
        result.push(Value::Object(row));
    }

    Ok((result, resolved_deployments))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_match_unsupported_unknown_binary_and_ladders() {
        let empty = BTreeSet::new();
        assert_eq!(
            reasoning_choices(&json!({"reasoning": {"support": "unsupported"}}), &empty),
            (
                "unsupported".into(),
                Some(true),
                vec!["default".into(), "off".into()]
            )
        );
        assert_eq!(
            reasoning_choices(&json!({"reasoning": {"support": "unknown"}}), &empty),
            ("unknown".into(), None, vec!["default".into()])
        );
        assert_eq!(
            reasoning_choices(
                &json!({"reasoning": {
                    "support": "supported",
                    "wire_format": "thinking_type",
                    "can_disable": true
                }}),
                &empty
            ),
            (
                "supported".into(),
                Some(true),
                vec!["default".into(), "off".into(), "enabled".into()]
            )
        );
        // reasoning_effort with can_disable=true but no disabled_effort/none hides 'off' and sets disable=None
        assert_eq!(
            reasoning_choices(
                &json!({"reasoning": {
                    "support": "supported",
                    "wire_format": "reasoning_effort",
                    "can_disable": true,
                    "supported_efforts": ["low", "high"]
                }}),
                &empty
            ),
            (
                "supported".into(),
                None,
                vec!["default".into(), "low".into(), "high".into()]
            )
        );
    }

    #[test]
    fn restoration_clamps_native_and_ranked_depths() {
        let depths: Vec<String> = ["default", "low", "high"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let rest = reasoning_depth_restoration(&depths);
        assert_eq!(rest["fallback"], "default");
        assert_eq!(rest["replacements"]["off"], "low");
        assert_eq!(rest["replacements"]["medium"], "low");
        assert_eq!(rest["replacements"]["ultra"], "high");
    }

    #[test]
    fn verify_compiles_rejects_uninstalled_dialect_and_accepts_valid_ladder() {
        let empty = BTreeSet::new();
        assert!(verify_reasoning_compiles(
            &json!({"reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": true,
                "disabled_effort": "none",
                "supported_efforts": ["none", "low", "high"],
                "default_effort": "high"
            }}),
            &empty
        ));
        assert!(!verify_reasoning_compiles(
            &json!({"reasoning": {
                "support": "supported",
                "wire_format": "uninstalled_plugin",
                "can_disable": false,
                "supported_efforts": ["high"],
                "default_effort": "high"
            }}),
            &empty
        ));
    }

    #[test]
    fn persistent_requires_every_eligible_route_and_is_not_a_rung() {
        let model = json!({"creator_id":"openai", "model_id":"gpt-6.3-astra"});
        let mut doc = json!({
            "contract_version":"tofu.model-routing/v2", "revision":1,
            "creators":[{"creator_id":"openai","name":"OpenAI"}],
            "models":[{"creator_id":"openai","model_id":"gpt-6.3-astra","display_name":"Astra","capabilities":["text","thinking"],"context_window":1050000,"quality_rank":1.0,"registration_state":"ready"}],
            "providers":[],"provider_accesses":[],"connections":[],"credentials":[],"offerings":[],"deployments":[]
        });
        let defaults = ModelDefaultsTable::parse(include_str!(
            "../../../lib/model_info/model_inference_defaults.json"
        ))
        .unwrap();
        for (id, url) in [
            ("official", "https://api.openai.com/v1"),
            ("proxy", "https://proxy.test/v1"),
        ] {
            for (key, row) in [
                (
                    "providers",
                    json!({"provider_id":id,"name":id,"scope":"owner"}),
                ),
                (
                    "provider_accesses",
                    json!({"provider_access_id":id,"provider_id":id,"enabled":true,"quota_policy":{}}),
                ),
                (
                    "connections",
                    json!({"connection_id":id,"provider_access_id":id,"base_url":url,"protocol":"openai_responses","enabled":true,"priority":100,"extra_headers":{}}),
                ),
                (
                    "credentials",
                    json!({"credential_id":id,"provider_access_id":id,"kind":"api_key","secret_reference":id,"enabled":true,"authorization":{"connection_ids":[id],"models":[model]},"quota_policy":{}}),
                ),
                (
                    "offerings",
                    json!({"offering_id":id,"provider_access_id":id,"identity_state":"confirmed","model":model,"enabled":true,"stale":false,"capabilities":["text","thinking"],"context_window":1050000,"priority":100}),
                ),
                (
                    "deployments",
                    json!({"deployment_id":id,"offering_id":id,"connection_id":id,"wire_model_id":model["model_id"],"identity_confidence":"high","probe_status":"unprobed","priority":100}),
                ),
            ] {
                doc[key].as_array_mut().unwrap().push(row);
            }
            let (rows, _) = reasoning_controls_with_excluded(
                &doc,
                &defaults,
                &[],
                &BTreeSet::new(),
                false,
                1_700_000_000.0,
                &BTreeSet::new(),
            )
            .unwrap();
            let get = |provider: &str| {
                rows.iter()
                    .find(|r| r["provider_id"] == provider && r["offering_id"] == "")
                    .unwrap()
            };
            assert_eq!(get("official")["persistent"], true, "{rows:?}");
            assert_eq!(get("")["persistent"] == true, id == "official");
            assert!(!get("")["depths"]
                .as_array()
                .unwrap()
                .contains(&json!("persistent")));
        }
    }

    #[test]
    fn companion_credit_openai_chat_and_anthropic_messages_project_available() {
        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [
                {"creator_id": "google", "name": "Google"},
                {"creator_id": "anthropic", "name": "Anthropic"}
            ],
            "models": [
                {"creator_id": "google", "model_id": "gemini-3-flash", "display_name": "Gemini 3 Flash", "capabilities": ["text"], "context_window": 128000, "quality_rank": 1.0, "registration_state": "ready"},
                {"creator_id": "anthropic", "model_id": "claude-sonnet-5", "display_name": "Claude Sonnet 5", "capabilities": ["text"], "context_window": 200000, "quality_rank": 1.0, "registration_state": "ready"}
            ],
            "providers": [
                {"provider_id": "sub_credit_antigravity", "name": "Antigravity Credit", "scope": "owner"},
                {"provider_id": "sub_credit_claude", "name": "Claude Credit", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_ag", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_cl", "provider_id": "sub_credit_claude", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_ag", "provider_access_id": "pa_ag", "base_url": "https://generativelanguage.googleapis.com/v1beta/openai", "protocol": "openai_chat", "enabled": true, "priority": 100, "extra_headers": {}},
                {"connection_id": "c_cl", "provider_access_id": "pa_cl", "base_url": "https://api.anthropic.com/v1", "protocol": "anthropic_messages", "enabled": true, "priority": 100, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "cr_ag", "provider_access_id": "pa_ag", "kind": "api_key", "secret_reference": "mrs_ag", "enabled": true, "authorization": {"connection_ids": ["c_ag"], "models": [{"creator_id": "google", "model_id": "gemini-3-flash"}]}, "quota_policy": {}},
                {"credential_id": "cr_cl", "provider_access_id": "pa_cl", "kind": "api_key", "secret_reference": "mrs_cl", "enabled": true, "authorization": {"connection_ids": ["c_cl"], "models": [{"creator_id": "anthropic", "model_id": "claude-sonnet-5"}]}, "quota_policy": {}}
            ],
            "offerings": [
                {"offering_id": "o_ag", "provider_access_id": "pa_ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3-flash"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 128000, "priority": 100},
                {"offering_id": "o_cl", "provider_access_id": "pa_cl", "identity_state": "confirmed", "model": {"creator_id": "anthropic", "model_id": "claude-sonnet-5"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 200000, "priority": 100}
            ],
            "deployments": [
                {"deployment_id": "d_ag", "offering_id": "o_ag", "connection_id": "c_ag", "wire_model_id": "models/gemini-3-flash", "identity_confidence": "high", "probe_status": "unprobed", "priority": 100},
                {"deployment_id": "d_cl", "offering_id": "o_cl", "connection_id": "c_cl", "wire_model_id": "claude-sonnet-5", "identity_confidence": "high", "probe_status": "unprobed", "priority": 100}
            ]
        });
        let defaults = ModelDefaultsTable::default();
        let (controls, _) = reasoning_controls_with_excluded(
            &doc,
            &defaults,
            &[],
            &BTreeSet::new(),
            false,
            1_700_000_000.0,
            &BTreeSet::new(),
        )
        .expect("controls projection");
        let ag = controls
            .iter()
            .find(|c| {
                c["provider_id"] == "sub_credit_antigravity" && c["model_id"] == "gemini-3-flash"
            })
            .expect("antigravity credit control");
        assert_eq!(ag["availability"], "available");
        let cl = controls
            .iter()
            .find(|c| c["provider_id"] == "sub_credit_claude" && c["model_id"] == "claude-sonnet-5")
            .expect("claude credit control");
        assert_eq!(cl["availability"], "available");
    }

    #[test]
    fn non_chat_model_id_inference_classifies_media_and_embeddings() {
        use crate::providers::infer_non_chat_capability;
        assert_eq!(
            infer_non_chat_capability("models/nano-banana-pro-preview"),
            Some("image_gen")
        );
        assert_eq!(
            infer_non_chat_capability("models/genie-4"),
            Some("video_gen")
        );
        assert_eq!(infer_non_chat_capability("wan3.0-video"), Some("video_gen"));
        assert_eq!(
            infer_non_chat_capability("models/gemini-2.5-flash-preview-tts"),
            Some("tts")
        );
        assert_eq!(
            infer_non_chat_capability("models/gemini-embedding-001"),
            Some("embedding")
        );
        assert_eq!(infer_non_chat_capability("gpt-5.4"), None);
    }

    #[test]
    fn chat_protocols_cover_supported_native_wire_protocols_and_local_cli() {
        for &proto in crate::health::SUPPORTED_NATIVE_WIRE_PROTOCOLS {
            assert!(
                CHAT_PROTOCOLS.contains(&proto),
                "controls::CHAT_PROTOCOLS missing {proto}"
            );
        }
        assert!(CHAT_PROTOCOLS.contains(&"local_cli"));

        // Verify Gemini and local_serve connections actually project as available.
        let doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [
                {"creator_id": "google", "name": "Google"},
                {"creator_id": "local", "name": "Local"}
            ],
            "models": [
                {"creator_id": "google", "model_id": "gemini-2.5-pro", "display_name": "Gemini 2.5 Pro", "capabilities": ["text"], "context_window": 1000000, "quality_rank": 1.0, "registration_state": "ready"},
                {"creator_id": "local", "model_id": "qwen-local", "display_name": "Qwen Local", "capabilities": ["text"], "context_window": 32768, "quality_rank": 1.0, "registration_state": "ready"}
            ],
            "providers": [
                {"provider_id": "vertex", "name": "Vertex", "scope": "owner"},
                {"provider_id": "ollama", "name": "Ollama", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_v", "provider_id": "vertex", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_l", "provider_id": "ollama", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "c_v", "provider_access_id": "pa_v", "base_url": "https://generativelanguage.googleapis.com/v1beta", "protocol": "vertex_gemini", "enabled": true, "priority": 100, "extra_headers": {}},
                {"connection_id": "c_l", "provider_access_id": "pa_l", "base_url": "http://127.0.0.1:11434/v1", "protocol": "local_serve", "enabled": true, "priority": 100, "extra_headers": {}}
            ],
            "credentials": [
                {"credential_id": "cr_v", "provider_access_id": "pa_v", "kind": "api_key", "secret_reference": "mrs_v", "enabled": true, "authorization": {"connection_ids": ["c_v"], "models": [{"creator_id": "google", "model_id": "gemini-2.5-pro"}]}, "quota_policy": {}},
                {"credential_id": "cr_l", "provider_access_id": "pa_l", "kind": "local_identity", "secret_reference": "", "enabled": true, "authorization": {"connection_ids": ["c_l"], "models": [{"creator_id": "local", "model_id": "qwen-local"}]}, "quota_policy": {}}
            ],
            "offerings": [
                {"offering_id": "o_v", "provider_access_id": "pa_v", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-2.5-pro"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 1000000, "priority": 100},
                {"offering_id": "o_l", "provider_access_id": "pa_l", "identity_state": "confirmed", "model": {"creator_id": "local", "model_id": "qwen-local"}, "enabled": true, "stale": false, "capabilities": ["text"], "context_window": 32768, "priority": 100}
            ],
            "deployments": [
                {"deployment_id": "d_v", "offering_id": "o_v", "connection_id": "c_v", "wire_model_id": "gemini-2.5-pro", "identity_confidence": "high", "probe_status": "unprobed", "priority": 100},
                {"deployment_id": "d_l", "offering_id": "o_l", "connection_id": "c_l", "wire_model_id": "qwen-local", "identity_confidence": "high", "probe_status": "unprobed", "priority": 100}
            ]
        });
        let defaults = ModelDefaultsTable::default();
        let (rows, _) = reasoning_controls_with_excluded(
            &doc,
            &defaults,
            &[],
            &BTreeSet::new(),
            false,
            1_700_000_000.0,
            &BTreeSet::new(),
        )
        .expect("controls projection");
        let vertex = rows
            .iter()
            .find(|r| r["provider_id"] == "vertex" && r["model_id"] == "gemini-2.5-pro")
            .expect("vertex row");
        assert_eq!(vertex["availability"], "available");
        let local = rows
            .iter()
            .find(|r| r["provider_id"] == "ollama" && r["model_id"] == "qwen-local")
            .expect("local_serve row");
        assert_eq!(local["availability"], "available");
    }
}
