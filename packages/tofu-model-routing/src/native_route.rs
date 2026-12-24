//! Pure-Rust native route binding, transport validation, capability route listing,
//! and dispatch candidate finalization — ported from `native_route`,
//! `capability_adapter`, and `dispatch_adapter`.

use std::collections::{BTreeMap, BTreeSet};

use percent_encoding::percent_decode_str;
use serde_json::{json, Map, Value};
use url::{Host, Url};

use crate::auto_discovery::{
    is_auto_admitted_offering, is_chat_picker_excluded, is_unverified_offering,
};
use crate::capability_rank::{
    annotate_pool_dominance, build_capability_entry, compare_capability, AaCapabilitySnapshot,
    CapabilityEntry, CapabilityGoal,
};
use crate::domain::{ModelRef, NativeModelSelection, ProviderOfferingRef};
use crate::envelope::decode_credential_secret;
use crate::error::RoutingError;
use crate::headers::{merge_header_layers, sanitise_extra_headers};
use crate::health::{
    GEMINI_WIRE_PROTOCOLS, OPENAI_COMPAT_WIRE_PROTOCOLS, SUPPORTED_NATIVE_WIRE_PROTOCOLS,
};
use crate::inference::candidate_inference_metadata;
use crate::json_util::{
    as_exact_i64, as_plain_object, canonical_json_string, py_int_or, py_text_or_empty, sha256_hex,
};
use crate::locality::is_local_inference;
use crate::selection::CompiledAuthority;
use crate::traversal::{compile_candidates, CompileOptions};

const NATIVE_PROTOCOLS: &[&str] = SUPPORTED_NATIVE_WIRE_PROTOCOLS;
const NATIVE_HEADER_NAME_MAX_BYTES: usize = (1 << 16) - 1;
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Wire protocols that materialize a Chat completion (see `ProviderDialect`).
const CHAT_PROTOCOLS: &[&str] = SUPPORTED_NATIVE_WIRE_PROTOCOLS;
const OPENAI_OP_PROTOCOLS: &[&str] = OPENAI_COMPAT_WIRE_PROTOCOLS;

fn native_err(kind: &str) -> RoutingError {
    RoutingError::native_route(kind)
}

/// Freeze selected route semantics excluding `revision`.
pub fn route_binding_sha256(metadata: &Map<String, Value>) -> String {
    let mut filtered = Map::new();
    for (k, v) in metadata {
        if k != "revision" {
            filtered.insert(k.clone(), v.clone());
        }
    }
    let raw = canonical_json_string(&Value::Object(filtered));
    sha256_hex(raw.as_bytes())
}

fn is_valid_header_name_byte(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.'
            | b'^' | b'_' | b'`' | b'|' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
    )
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NATIVE_HEADER_NAME_MAX_BYTES
        && name.bytes().all(is_valid_header_name_byte)
}

fn is_valid_header_value(value: &str) -> bool {
    !value.chars().any(|c| {
        let cp = c as u32;
        cp <= 0x08 || (0x0a..=0x1f).contains(&cp) || cp == 0x7f
    })
}

fn has_forbidden_domain_codepoint(s: &str) -> bool {
    s.chars().any(|c| {
        let cp = c as u32;
        cp <= 0x20
            || cp == 0x7f
            || matches!(
                c,
                '%' | '#' | '/' | ':' | '<' | '>' | '?' | '@' | '[' | '\\' | ']' | '^' | '|'
            )
    })
}

/// Validate endpoint URL and merged Connection/Deployment headers before secret read.
pub fn native_transport_validate(
    base_url: &str,
    conn_headers: &Map<String, Value>,
    dep_headers: &Map<String, Value>,
) -> Result<(String, Map<String, Value>), RoutingError> {
    if base_url.contains('?') || base_url.contains('#') {
        return Err(native_err("native_route_endpoint"));
    }
    let normalized = if let Some((scheme, rest)) = base_url.split_once("://") {
        format!("{scheme}://{}", rest.replace('\\', "/"))
    } else {
        return Err(native_err("native_route_endpoint"));
    };
    let parsed = Url::parse(&normalized).map_err(|_| native_err("native_route_endpoint"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(native_err("native_route_endpoint"));
    }
    match parsed.host() {
        None => return Err(native_err("native_route_endpoint")),
        Some(Host::Ipv6(_)) | Some(Host::Ipv4(_)) => {}
        Some(Host::Domain(domain)) => {
            if domain.is_empty() {
                return Err(native_err("native_route_endpoint"));
            }
            let decoded = percent_decode_str(domain)
                .decode_utf8()
                .map_err(|_| native_err("native_route_endpoint"))?;
            if has_forbidden_domain_codepoint(&decoded) {
                return Err(native_err("native_route_endpoint"));
            }
        }
    }

    let merged = merge_header_layers(&[conn_headers, dep_headers]);
    let clean = sanitise_extra_headers(Some(&Value::Object(merged)))
        .map_err(|_| native_err("native_route_headers"))?;
    for (name, value) in &clean {
        let Some(vs) = value.as_str() else {
            return Err(native_err("native_route_headers"));
        };
        if !is_valid_header_name(name) || !is_valid_header_value(vs) {
            return Err(native_err("native_route_headers"));
        }
    }
    Ok((base_url.to_owned(), clean))
}

fn route_is_supported(
    candidate: &Map<String, Value>,
    resolver_present: bool,
    metadata: &Value,
) -> bool {
    let proto = candidate
        .get("connection")
        .and_then(as_plain_object)
        .and_then(|c| c.get("protocol"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !NATIVE_PROTOCOLS.contains(&proto) {
        return false;
    }
    let kind = candidate
        .get("credential")
        .and_then(as_plain_object)
        .and_then(|c| c.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(kind, "api_key" | "local_identity" | "oauth") {
        return false;
    }
    if kind == "oauth" {
        let rp = metadata
            .get("responses_profile")
            .and_then(Value::as_str)
            .unwrap_or("");
        return resolver_present && proto == "openai_responses" && rp == "codex";
    }
    true
}

fn issued_identity_json(
    candidate: &Map<String, Value>,
    owner_user_id: i64,
    tenant_id: &str,
    revision: i64,
) -> Value {
    json!({
        "owner_user_id": owner_user_id,
        "tenant_id": tenant_id,
        "revision": revision,
        "providerId": candidate.get("provider").and_then(|p| p.get("provider_id")).cloned().unwrap_or(Value::String(String::new())),
        "providerAccessId": candidate.get("provider_access").and_then(|p| p.get("provider_access_id")).cloned().unwrap_or(Value::String(String::new())),
        "offeringId": candidate.get("offering").and_then(|p| p.get("offering_id")).cloned().unwrap_or(Value::String(String::new())),
        "deploymentId": candidate.get("deployment").and_then(|p| p.get("deployment_id")).cloned().unwrap_or(Value::String(String::new())),
        "connectionId": candidate.get("connection").and_then(|p| p.get("connection_id")).cloned().unwrap_or(Value::String(String::new())),
        "credentialId": candidate.get("credential").and_then(|p| p.get("credential_id")).cloned().unwrap_or(Value::String(String::new())),
    })
}

/// Phase 1 of `compile_native_route`: filter by expected_route_identity, verify
/// protocol/credential admissibility, and validate transport before reading secrets.
pub fn native_route_prepare(
    candidates: &[Value],
    owner_user_id: i64,
    tenant_id: &str,
    revision: i64,
    resolver_present: bool,
    expected_route_identity: Option<&Value>,
) -> Result<Value, RoutingError> {
    let mut filtered: Vec<(usize, &Map<String, Value>)> = candidates
        .iter()
        .enumerate()
        .filter_map(|(i, c)| as_plain_object(c).map(|m| (i, m)))
        .collect();
    if let Some(expected) = expected_route_identity {
        filtered.retain(|(_, c)| {
            issued_identity_json(c, owner_user_id, tenant_id, revision) == *expected
        });
        if filtered.is_empty() {
            return Err(native_err("native_route_changed"));
        }
    }
    if filtered.is_empty() {
        return Err(native_err("native_route_unavailable"));
    }
    let meta_of = |c: &Map<String, Value>| -> Result<Value, RoutingError> {
        candidate_inference_metadata(
            c.get("model").filter(|v| !v.is_null()),
            c.get("offering"),
            c.get("connection"),
            c.get("deployment"),
        )
    };
    let (_, first) = filtered[0];
    let first_meta = meta_of(first)?;
    if !route_is_supported(first, resolver_present, &first_meta) {
        let proto = first
            .get("connection")
            .and_then(|c| c.get("protocol"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !NATIVE_PROTOCOLS.contains(&proto) {
            return Err(native_err("native_route_protocol_unsupported"));
        }
        return Err(native_err("native_route_credential_unsupported"));
    }
    let mut chosen: Option<(usize, &Map<String, Value>, Value)> = None;
    for (idx, cand) in filtered {
        let meta = if idx == 0 {
            first_meta.clone()
        } else {
            meta_of(cand)?
        };
        if route_is_supported(cand, resolver_present, &meta) {
            chosen = Some((idx, cand, meta));
            break;
        }
    }
    let Some((chosen_index, cand, metadata)) = chosen else {
        return Err(native_err("native_route_unavailable"));
    };
    let conn = cand
        .get("connection")
        .and_then(as_plain_object)
        .ok_or_else(|| native_err("native_route_endpoint"))?;
    let dep = cand
        .get("deployment")
        .and_then(as_plain_object)
        .ok_or_else(|| native_err("native_route_endpoint"))?;
    let base_url = py_text_or_empty(conn.get("base_url"));
    let empty = Map::new();
    let conn_headers = conn
        .get("extra_headers")
        .and_then(as_plain_object)
        .unwrap_or(&empty);
    let dep_headers = dep
        .get("extra_headers")
        .and_then(as_plain_object)
        .unwrap_or(&empty);
    let (base, headers) = native_transport_validate(&base_url, conn_headers, dep_headers)?;
    let cred = cand.get("credential").and_then(as_plain_object);
    let kind = cred
        .and_then(|c| c.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let reference = cred
        .map(|c| py_text_or_empty(c.get("secret_reference")))
        .unwrap_or_default();
    let proto = py_text_or_empty(conn.get("protocol"));
    let wire_model = py_text_or_empty(dep.get("wire_model_id"));

    Ok(json!({
        "chosen_index": chosen_index,
        "base_url": base,
        "headers": Value::Object(headers),
        "metadata": metadata,
        "oauth_selected": kind == "oauth",
        "credential_kind": kind,
        "secret_reference": reference,
        "protocol": proto,
        "wire_model": wire_model,
    }))
}

fn anthropic_messages_url(base_url: &str) -> String {
    let u = base_url.trim_end_matches('/');
    if u.ends_with("/messages") {
        u.to_owned()
    } else if u.ends_with("/v1") {
        format!("{u}/messages")
    } else {
        format!("{u}/v1/messages")
    }
}

fn anthropic_base_headers(api_key: &str) -> Map<String, Value> {
    let mut hdrs = Map::new();
    hdrs.insert(
        "Content-Type".into(),
        Value::String("application/json".into()),
    );
    hdrs.insert(
        "anthropic-version".into(),
        Value::String(ANTHROPIC_VERSION.into()),
    );
    if !api_key.is_empty() {
        hdrs.insert("x-api-key".into(), Value::String(api_key.to_owned()));
        hdrs.insert(
            "Authorization".into(),
            Value::String(format!("Bearer {api_key}")),
        );
    }
    hdrs
}

/// Mirror `tofu_core_rs::wire::gemini_stream_url` without a reverse crate edge.
fn gemini_stream_url(base_url: &str, wire_model: &str) -> Option<String> {
    let u = base_url.trim_end_matches('/');
    if u.contains(":streamGenerateContent") {
        return Some(if u.contains("alt=sse") {
            u.to_owned()
        } else if u.contains('?') {
            format!("{u}&alt=sse")
        } else {
            format!("{u}?alt=sse")
        });
    }
    if u.contains(":generateContent") {
        return Some(u.to_owned());
    }
    let model_path = wire_model.trim();
    let model_path = model_path.strip_prefix("models/").unwrap_or(model_path);
    if model_path.is_empty() {
        return None;
    }
    if u.ends_with("/v1beta") || u.ends_with("/v1") || u.ends_with("/v1alpha") {
        Some(format!(
            "{u}/models/{model_path}:streamGenerateContent?alt=sse"
        ))
    } else {
        Some(format!(
            "{u}/v1beta/models/{model_path}:streamGenerateContent?alt=sse"
        ))
    }
}

fn gemini_base_headers(api_key: &str) -> Map<String, Value> {
    let mut hdrs = Map::new();
    hdrs.insert(
        "Content-Type".into(),
        Value::String("application/json".into()),
    );
    if !api_key.is_empty() {
        hdrs.insert("x-goog-api-key".into(), Value::String(api_key.to_owned()));
    }
    hdrs
}

/// Phase 2 of `compile_native_route`: decode secret, assemble private transport
/// payload and complete secret-free route metadata.
pub fn native_route_finalize(
    candidate: &Value,
    base_url: &str,
    headers_in: &Map<String, Value>,
    metadata_in: &Map<String, Value>,
    secret_plaintext: Option<&str>,
    owner_user_id: i64,
    tenant_id: &str,
    revision: i64,
    local_cidrs: &[String],
    responses_reasoning_replay: bool,
    chat_preserve_text_parts: Option<bool>,
) -> Result<Value, RoutingError> {
    let cand = as_plain_object(candidate).ok_or_else(|| native_err("native_route_unavailable"))?;
    let conn = cand
        .get("connection")
        .and_then(as_plain_object)
        .ok_or_else(|| native_err("native_route_endpoint"))?;
    let cred = cand
        .get("credential")
        .and_then(as_plain_object)
        .ok_or_else(|| native_err("native_route_credential_missing"))?;
    let dep = cand
        .get("deployment")
        .and_then(as_plain_object)
        .ok_or_else(|| native_err("native_route_unavailable"))?;
    let off = cand
        .get("offering")
        .and_then(as_plain_object)
        .ok_or_else(|| native_err("native_route_unavailable"))?;
    let access = cand
        .get("provider_access")
        .and_then(as_plain_object)
        .ok_or_else(|| native_err("native_route_unavailable"))?;
    let prov = cand
        .get("provider")
        .and_then(as_plain_object)
        .ok_or_else(|| native_err("native_route_unavailable"))?;

    let cred_kind = py_text_or_empty(cred.get("kind"));
    let oauth_selected = cred_kind == "oauth";
    let reference = py_text_or_empty(cred.get("secret_reference"));
    let mut headers = headers_in.clone();
    let mut api_key = String::new();

    let proto = py_text_or_empty(conn.get("protocol"));
    let is_gemini = GEMINI_WIRE_PROTOCOLS.contains(&proto.as_str());
    let wire_model = py_text_or_empty(dep.get("wire_model_id"));

    if !reference.is_empty() {
        let plaintext = secret_plaintext.unwrap_or("");
        let (decoded_key, oauth, secret_headers) = decode_credential_secret(plaintext, &cred_kind)?;
        if !oauth.is_empty() && (!oauth_selected || oauth != "codex" || !decoded_key.is_empty()) {
            return Err(native_err("native_route_credential_unsupported"));
        }
        if oauth_selected && oauth != "codex" {
            return Err(native_err("native_route_credential_unsupported"));
        }
        if cred_kind == "api_key" && decoded_key.is_empty() && secret_headers.is_empty() {
            return Err(native_err("native_route_credential_missing"));
        }
        api_key = decoded_key;
        let mut auth_layer = Map::new();
        if !api_key.is_empty() && !is_gemini {
            auth_layer.insert(
                "Authorization".into(),
                Value::String(format!("Bearer {api_key}")),
            );
        }
        headers = merge_header_layers(&[&headers, &secret_headers, &auth_layer]);
    } else if matches!(cred_kind.as_str(), "api_key" | "oauth") {
        return Err(native_err("native_route_credential_missing"));
    }

    let mut private = Map::new();
    match proto.as_str() {
        "anthropic" | "anthropic_messages" => {
            let anth = anthropic_base_headers(&api_key);
            private.insert(
                "endpoint".into(),
                Value::String(anthropic_messages_url(base_url)),
            );
            private.insert(
                "headers".into(),
                Value::Object(merge_header_layers(&[&anth, &headers])),
            );
            private.insert(
                "provider_protocol".into(),
                Value::String("anthropic".into()),
            );
        }
        "openai_responses" => {
            private.insert(
                "endpoint".into(),
                Value::String(format!("{}/responses", base_url.trim_end_matches('/'))),
            );
            private.insert("headers".into(), Value::Object(headers));
            private.insert(
                "provider_protocol".into(),
                Value::String("responses".into()),
            );
            let rp = metadata_in
                .get("responses_profile")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("compatible");
            private.insert("responses_profile".into(), Value::String(rp.to_owned()));
            private.insert(
                "responses_reasoning_replay".into(),
                Value::Bool(responses_reasoning_replay),
            );
        }
        p if GEMINI_WIRE_PROTOCOLS.contains(&p) => {
            let endpoint = gemini_stream_url(base_url, &wire_model)
                .ok_or_else(|| native_err("native_route_endpoint"))?;
            let gem = gemini_base_headers(&api_key);
            private.insert("endpoint".into(), Value::String(endpoint));
            private.insert(
                "headers".into(),
                Value::Object(merge_header_layers(&[&gem, &headers])),
            );
            private.insert("provider_protocol".into(), Value::String("gemini".into()));
        }
        p if OPENAI_OP_PROTOCOLS.contains(&p) => {
            private.insert(
                "endpoint".into(),
                Value::String(format!(
                    "{}/chat/completions",
                    base_url.trim_end_matches('/')
                )),
            );
            private.insert("headers".into(), Value::Object(headers));
        }
        _ => return Err(native_err("native_route_protocol_unsupported")),
    }

    let mut metadata = metadata_in.clone();
    if oauth_selected {
        private.insert("oauth".into(), Value::String("codex".into()));
        private.insert("secret_reference".into(), Value::String(reference));
        if let Some(fps) = cand
            .get("codex_account_fingerprints")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            let fp_strs: Vec<String> = fps
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            private.insert(
                "codex_account_fingerprints".into(),
                Value::Array(fp_strs.iter().cloned().map(Value::String).collect()),
            );
            metadata.insert(
                "codex_account_grants_sha256".into(),
                Value::String(sha256_hex(fp_strs.join("|").as_bytes())),
            );
        }
    }

    let local = is_local_inference(
        &proto,
        &cred_kind,
        &py_text_or_empty(prov.get("brand")),
        base_url,
        local_cidrs,
    );
    let model_obj = cand.get("model").and_then(as_plain_object);
    let model_ref = model_obj.map(|m| {
        json!({
            "creator_id": py_text_or_empty(m.get("creator_id")),
            "model_id": py_text_or_empty(m.get("model_id")),
        })
    });
    let logical_model = model_obj
        .map(|m| py_text_or_empty(m.get("model_id")))
        .unwrap_or_else(|| py_text_or_empty(off.get("pending_model_id")));

    metadata.insert("local_inference".into(), Value::Bool(local));
    metadata.insert("owner_user_id".into(), json!(owner_user_id));
    metadata.insert("base_url".into(), Value::String(base_url.to_owned()));
    metadata.insert("protocol".into(), Value::String(proto.clone()));
    metadata.insert("revision".into(), json!(revision));
    metadata.insert("tenant_id".into(), Value::String(tenant_id.to_owned()));
    metadata.insert("model_ref".into(), model_ref.unwrap_or(Value::Null));
    metadata.insert(
        "provider_access_id".into(),
        Value::String(py_text_or_empty(access.get("provider_access_id"))),
    );
    metadata.insert(
        "provider_id".into(),
        Value::String(py_text_or_empty(prov.get("provider_id"))),
    );
    metadata.insert(
        "offering_id".into(),
        Value::String(py_text_or_empty(off.get("offering_id"))),
    );
    metadata.insert(
        "deployment_id".into(),
        Value::String(py_text_or_empty(dep.get("deployment_id"))),
    );
    metadata.insert(
        "connection_id".into(),
        Value::String(py_text_or_empty(conn.get("connection_id"))),
    );
    metadata.insert(
        "credential_id".into(),
        Value::String(py_text_or_empty(cred.get("credential_id"))),
    );
    metadata.insert("logical_model".into(), Value::String(logical_model));
    metadata.insert(
        "actual_pricing".into(),
        off.get("actual_pricing").cloned().unwrap_or(Value::Null),
    );
    metadata.insert("wire_model".into(), Value::String(wire_model));
    metadata.insert(
        "max_output_tokens".into(),
        json!(py_int_or(dep.get("max_output_tokens"), 0)),
    );
    if matches!(proto.as_str(), "openai" | "openai_chat") {
        if let Some(preserve) = chat_preserve_text_parts {
            private.insert("chat_preserve_text_parts".into(), Value::Bool(preserve));
        }
    }
    if oauth_selected {
        metadata.insert("credential_kind".into(), Value::String("oauth".into()));
    }
    Ok(json!({
        "metadata": Value::Object(metadata),
        "private": Value::Object(private),
    }))
}

/// Validate a prepared generation template and clamp its output limit to `max_output_tokens`.
pub fn native_route_validate_template(
    template: &Value,
    wire_model: &str,
    max_output_tokens: i64,
) -> Result<Value, RoutingError> {
    let Some(obj) = as_plain_object(template) else {
        return Err(native_err("native_route_template"));
    };
    if obj.get("model").and_then(Value::as_str) != Some(wire_model)
        || obj.contains_key("messages")
        || obj.contains_key("tools")
        || obj.keys().any(|k| k.starts_with('_'))
    {
        return Err(native_err("native_route_template"));
    }
    let fields: Vec<&str> = ["max_tokens", "max_completion_tokens"]
        .into_iter()
        .filter(|k| obj.contains_key(*k))
        .collect();
    if fields.len() != 1 {
        return Err(native_err("native_route_output_limit"));
    }
    let field = fields[0];
    let Some(limit) = obj.get(field).and_then(as_exact_i64) else {
        return Err(native_err("native_route_output_limit"));
    };
    if limit <= 0 {
        return Err(native_err("native_route_output_limit"));
    }
    let mut out = obj.clone();
    if max_output_tokens > 0 {
        out.insert(field.to_owned(), json!(limit.min(max_output_tokens)));
    }
    Ok(Value::Object(out))
}

/// Strip internal `x-tofu-freeform` hint from portable function tools.
pub fn native_route_strip_wire_tools(wire_tools: &Value) -> Result<Value, RoutingError> {
    let Some(arr) = wire_tools.as_array() else {
        return Err(native_err("native_route_wire_binding"));
    };
    let mut out = Vec::with_capacity(arr.len());
    for tool in arr {
        if let Some(tobj) = as_plain_object(tool) {
            if let Some(func) = tobj.get("function").and_then(as_plain_object) {
                if func.contains_key("x-tofu-freeform") {
                    let mut next_tool = tobj.clone();
                    let mut next_func = func.clone();
                    next_func.shift_remove("x-tofu-freeform");
                    next_tool.insert("function".into(), Value::Object(next_func));
                    out.push(Value::Object(next_tool));
                    continue;
                }
            }
        }
        out.push(tool.clone());
    }
    Ok(Value::Array(out))
}

// ---------------------------------------------------------------------------
// Capability adapter (`packages/tofu-model-routing/src`)
// ---------------------------------------------------------------------------

fn protocols_for_capability(cap: &str) -> &'static [&'static str] {
    match cap {
        "text" | "vision" | "video" | "thinking" | "cheap" | "audio_chat" => CHAT_PROTOCOLS,
        "image_gen" | "video_gen" | "audio_gen" | "embedding" | "transcription" | "tts" => {
            OPENAI_OP_PROTOCOLS
        }
        _ => &[],
    }
}

pub fn capability_routes_for_authority(
    authority: &CompiledAuthority,
    capability: &str,
    required_protocols: &[String],
    now: f64,
) -> Result<Vec<Value>, RoutingError> {
    capability_routes_for_authority_with_intelligence(
        authority,
        capability,
        required_protocols,
        now,
        None,
    )
}

/// Intelligence-aware variant of [`capability_routes_for_authority`] powered by
/// [`crate::capability_rank`]: excludes non-chat/auxiliary models (`-decision`,
/// `computer-use`, `deep-research`, media/embedding) on chat capabilities,
/// applies live AA intelligence, same-lineage version supersession, and
/// objective Pareto dominance so obsolete legacy models never outrank stronger
/// and cheaper modern peers.
pub fn capability_routes_for_authority_with_intelligence(
    authority: &CompiledAuthority,
    capability: &str,
    required_protocols: &[String],
    now: f64,
    aa: Option<&AaCapabilitySnapshot>,
) -> Result<Vec<Value>, RoutingError> {
    let req_cap = capability.trim();
    if req_cap.is_empty() {
        return Err(RoutingError::routing("capability is required").with_field("capability"));
    }
    let installed = protocols_for_capability(req_cap);
    let executable: Vec<String> = if required_protocols.is_empty() {
        installed.iter().map(|s| (*s).to_owned()).collect()
    } else {
        let req_set: BTreeSet<&str> = required_protocols.iter().map(String::as_str).collect();
        installed
            .iter()
            .filter(|p| req_set.contains(*p))
            .map(|s| (*s).to_owned())
            .collect()
    };
    if executable.is_empty() {
        return Ok(Vec::new());
    }
    let require_chat = matches!(req_cap, "text" | "cheap" | "thinking" | "vision");
    let opts = CompileOptions {
        required_capabilities: vec![req_cap.to_owned()],
        required_context: 1,
        required_protocols: executable,
        max_input_price: None,
        max_output_price: None,
        price_currency: "USD".to_owned(),
        cache_affinity_connection_id: String::new(),
        excluded_deployment_ids: BTreeSet::new(),
        excluded_connection_ids: BTreeSet::new(),
        excluded_credential_ids: BTreeSet::new(),
        one_authorization_witness: false,
        max_candidates: None,
        account_quota: BTreeMap::new(),
        now,
        health_now: None,
        track_credential_checks: false,
    };

    struct CapabilityRouteRow {
        entry: CapabilityEntry,
        score: crate::traversal::CandidateScore,
        model_id_lower: String,
        provider_id: String,
        row: Value,
    }

    let mut rows: Vec<CapabilityRouteRow> = Vec::new();
    let offerings = authority
        .document
        .get("offerings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for offering in &offerings {
        let Some(off) = as_plain_object(offering) else {
            continue;
        };
        let aid = py_text_or_empty(off.get("provider_access_id"));
        let Some(access) = authority.accesses.get(&aid).and_then(as_plain_object) else {
            continue;
        };
        let pid = py_text_or_empty(access.get("provider_id"));
        let Some(provider) = authority.providers.get(&pid).and_then(as_plain_object) else {
            continue;
        };
        let oid = py_text_or_empty(off.get("offering_id"));
        let is_pending =
            off.get("identity_state").and_then(Value::as_str) == Some("pending_identity");
        let selection = if is_pending {
            NativeModelSelection {
                model: None,
                provider_offering: Some(ProviderOfferingRef {
                    provider_id: pid.clone(),
                    offering_id: oid.clone(),
                }),
                preferred_provider_id: pid.clone(),
            }
        } else {
            let mref = ModelRef::from_value(off.get("model"), "model")?;
            NativeModelSelection {
                model: Some(mref),
                provider_offering: None,
                preferred_provider_id: pid.clone(),
            }
        };
        let out = compile_candidates(authority, &selection, &opts, None)?;
        let Some(cand) = out
            .candidates
            .into_iter()
            .find(|c| py_text_or_empty(c.offering.get("offering_id")) == oid)
        else {
            continue;
        };
        let mut model_id = py_text_or_empty(off.get("pending_model_id"));
        let mut display_name = model_id.clone();
        let mut creator_id = String::new();
        let mut model_row_val = Value::Null;
        if let Some(mref_obj) = off.get("model").and_then(as_plain_object) {
            model_id = py_text_or_empty(mref_obj.get("model_id"));
            creator_id = py_text_or_empty(mref_obj.get("creator_id"));
            if let Some(mrow) = authority.models.get(&ModelRef {
                creator_id: creator_id.clone(),
                model_id: model_id.clone(),
            }) {
                let dn = py_text_or_empty(mrow.get("display_name"));
                display_name = if dn.is_empty() { model_id.clone() } else { dn };
                model_row_val = mrow.clone();
            } else {
                display_name = model_id.clone();
            }
        }
        if require_chat {
            let model_kind = off
                .get("model_kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    model_row_val
                        .get("kind")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("");
            if !model_kind.is_empty() && model_kind != "chat" && model_kind != "llm" {
                continue;
            }
            let cap_strings: Vec<String> = off
                .get("capabilities")
                .and_then(Value::as_array)
                .or_else(|| model_row_val.get("capabilities").and_then(Value::as_array))
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if is_chat_picker_excluded(&model_id, &cap_strings) {
                continue;
            }
        }
        let provider_name = {
            let adn = py_text_or_empty(access.get("display_name"));
            if !adn.is_empty() {
                adn
            } else {
                let pn = py_text_or_empty(provider.get("name"));
                if !pn.is_empty() {
                    pn
                } else {
                    pid.clone()
                }
            }
        };
        let wire_model_id = py_text_or_empty(cand.deployment.get("wire_model_id"));
        let sel_json = json!({
            "model": selection.model.as_ref().map(ModelRef::public_json),
            "provider_offering": selection.provider_offering.as_ref().map(ProviderOfferingRef::public_json),
            "preferred_provider_id": selection.preferred_provider_id,
        });
        let row = json!({
            "selection": sel_json,
            "provider_id": pid,
            "provider_name": provider_name,
            "offering_id": oid,
            "model_id": model_id,
            "display_name": display_name,
            "wire_model_id": wire_model_id,
            "creator_id": creator_id,
            "model_row": model_row_val,
        });
        let is_unverified = is_unverified_offering(&cand.offering, cand.model.as_ref());
        let is_auto_admitted = is_auto_admitted_offering(&cand.offering);
        let is_speed_premium = crate::traversal::is_speed_premium_candidate(
            &model_id,
            &cand.offering,
            cand.model.as_ref(),
        );
        let model_obj = cand.model.as_ref().and_then(as_plain_object);
        let offering_obj = as_plain_object(&cand.offering);
        let context_window = offering_obj
            .and_then(|o| o.get("context_window"))
            .and_then(as_exact_i64)
            .or_else(|| {
                model_obj
                    .and_then(|m| m.get("context_window"))
                    .and_then(as_exact_i64)
            })
            .unwrap_or(0);
        let weighted_price = (cand.score.price_score.is_finite() && cand.score.price_score >= 0.0)
            .then_some(cand.score.price_score);
        let entry = build_capability_entry(
            &creator_id,
            &model_id,
            Some(&display_name),
            offering_obj,
            model_obj,
            is_unverified,
            is_auto_admitted,
            is_speed_premium,
            false,
            cand.score.channel_tier,
            context_window,
            weighted_price,
            aa,
            now,
        );
        rows.push(CapabilityRouteRow {
            entry,
            score: cand.score,
            model_id_lower: model_id.to_lowercase(),
            provider_id: pid,
            row,
        });
    }

    let mut entries: Vec<CapabilityEntry> = rows.iter().map(|r| r.entry.clone()).collect();
    annotate_pool_dominance(&mut entries, CapabilityGoal::ValueFirst);
    let any_aa = entries.iter().any(|e| e.aa_intelligence.is_some());
    for (row, entry) in rows.iter_mut().zip(entries) {
        row.entry = entry;
    }

    rows.sort_by(|a, b| {
        compare_capability(&a.entry, &b.entry, CapabilityGoal::ValueFirst, any_aa)
            .then_with(|| a.score.cmp_score(&b.score))
            .then_with(|| a.model_id_lower.cmp(&b.model_id_lower))
            .then_with(|| a.provider_id.cmp(&b.provider_id))
    });
    Ok(rows.into_iter().map(|r| r.row).collect())
}

// ---------------------------------------------------------------------------
// Dispatch adapter candidate error classification & deduplication
// ---------------------------------------------------------------------------

pub fn dispatch_classify_empty_primary(rejections: &Map<String, Value>) -> RoutingError {
    if rejections
        .get("model_registration_incomplete")
        .and_then(as_exact_i64)
        .is_some_and(|n| n > 0)
    {
        return RoutingError::routing(
            "模型资料待补全或待验证，请在模型设置中查看缺项 / Model registration is incomplete; inspect missing metadata in Model settings",
        )
        .with_kind("model_registration_incomplete");
    }
    if rejections
        .get("model_identity_pending")
        .and_then(as_exact_i64)
        .is_some_and(|n| n > 0)
    {
        return RoutingError::routing(
            "服务商模型尚未绑定已注册的官方模型 / Model identity is pending: no registered official Model is bound to this provider model",
        )
        .with_kind("model_identity_pending");
    }
    let mut parts: Vec<String> = rejections
        .iter()
        .map(|(k, v)| format!("{k}={}", py_int_or(Some(v), 0)))
        .collect();
    parts.sort();
    let msg = if parts.is_empty() {
        "no authorized, healthy Deployment satisfies the request".to_owned()
    } else {
        format!(
            "no authorized, healthy Deployment satisfies the request; rejected: {}",
            parts.join(", ")
        )
    };
    RoutingError::routing(msg).with_kind("model_route_unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_transport_rejects_bad_urls_and_headers_and_accepts_valid() {
        let empty = Map::new();
        assert_eq!(
            native_transport_validate("https://a.example/v1?", &empty, &empty)
                .unwrap_err()
                .kind,
            "native_route_endpoint"
        );
        assert_eq!(
            native_transport_validate("https://a.example/v1#", &empty, &empty)
                .unwrap_err()
                .kind,
            "native_route_endpoint"
        );
        assert_eq!(
            native_transport_validate("https://bad%20host.example/v1", &empty, &empty)
                .unwrap_err()
                .kind,
            "native_route_endpoint"
        );
        let (ipv6_url, ipv6_hdrs) =
            native_transport_validate("http://[::1]:8000/v1", &empty, &empty).unwrap();
        assert_eq!(ipv6_url, "http://[::1]:8000/v1");
        assert!(ipv6_hdrs.is_empty());

        let (spaced_url, spaced_hdrs) = native_transport_validate(
            "https://under_score.example/path with space/%3F/%23",
            &empty,
            &empty,
        )
        .unwrap();
        assert_eq!(
            spaced_url,
            "https://under_score.example/path with space/%3F/%23"
        );
        assert!(spaced_hdrs.is_empty());

        let mut bad_hdr = Map::new();
        bad_hdr.insert("X-Bad Name".into(), json!("val"));
        assert_eq!(
            native_transport_validate("https://a.example/v1", &bad_hdr, &empty)
                .unwrap_err()
                .kind,
            "native_route_headers"
        );
        let mut nl_hdr = Map::new();
        nl_hdr.insert("X-Ok".into(), json!("a\nb"));
        assert_eq!(
            native_transport_validate("https://a.example/v1", &nl_hdr, &empty)
                .unwrap_err()
                .kind,
            "native_route_headers"
        );
    }

    #[test]
    fn route_binding_sha256_excludes_revision() {
        let mut a = Map::new();
        a.insert("revision".into(), json!(1));
        a.insert("wire_model".into(), json!("gpt-5"));
        let mut b = Map::new();
        b.insert("revision".into(), json!(99));
        b.insert("wire_model".into(), json!("gpt-5"));
        assert_eq!(route_binding_sha256(&a), route_binding_sha256(&b));
    }

    #[test]
    fn template_validation_and_tool_stripping() {
        let ok =
            native_route_validate_template(&json!({"model": "m1", "max_tokens": 2000}), "m1", 512)
                .unwrap();
        assert_eq!(ok["max_tokens"], 512);
        assert_eq!(
            native_route_validate_template(
                &json!({"model": "m1", "messages": [], "max_tokens": 10}),
                "m1",
                0
            )
            .unwrap_err()
            .kind,
            "native_route_template"
        );
        let stripped = native_route_strip_wire_tools(&json!([
            {"type": "function", "function": {"name": "f", "x-tofu-freeform": true}}
        ]))
        .unwrap();
        assert!(stripped[0]["function"].get("x-tofu-freeform").is_none());
    }

    #[test]
    fn capability_routes_include_local_serve_vision_connections() {
        let authority = CompiledAuthority::from_normalized(json!({
            "revision": 1,
            "contract_version": "tofu.model-routing/v2",
            "creators": [{"creator_id": "local", "name": "Local"}],
            "models": [{"creator_id": "local", "model_id": "vision",
                "capabilities": ["vision"], "context_window": 16384}],
            "providers": [{"provider_id": "ollama", "name": "Ollama", "scope": "local"}],
            "provider_accesses": [{"provider_access_id": "local", "provider_id": "ollama",
                "enabled": true}],
            "connections": [{"connection_id": "local", "provider_access_id": "local",
                "base_url": "http://127.0.0.1:1/v1", "protocol": "local_serve",
                "priority": 1, "enabled": true}],
            "credentials": [{"credential_id": "local", "provider_access_id": "local",
                "kind": "local_identity", "enabled": true, "secret_reference": "",
                "authorization": {"connection_ids": ["local"],
                    "models": [{"creator_id": "local", "model_id": "vision"}]},
                "quota_policy": {}}],
            "offerings": [{"offering_id": "local", "provider_access_id": "local",
                "identity_state": "confirmed",
                "model": {"creator_id": "local", "model_id": "vision"},
                "capabilities": ["vision"], "context_window": 16384, "enabled": true,
                "stale": false, "priority": 1,
                "actual_pricing": {"currency": "USD", "unit": "per_million_tokens",
                    "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}}],
            "deployments": [{"deployment_id": "local", "offering_id": "local",
                "connection_id": "local", "wire_model_id": "vision-wire", "priority": 1,
                "max_output_tokens": 256, "identity_confidence": "high",
                "probe_status": "passed"}],
            "revocation_history": []
        }))
        .unwrap();
        let protocols = [
            "openai".to_owned(),
            "local".to_owned(),
            "local_serve".to_owned(),
        ];
        let routes =
            capability_routes_for_authority(&authority, "vision", &protocols, 100.0).unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0]["offering_id"], "local");
    }

    #[test]
    fn supported_native_wire_protocols_are_accepted_and_gemini_is_explicitly_routed() {
        use crate::health::{GEMINI_WIRE_PROTOCOLS, SUPPORTED_NATIVE_WIRE_PROTOCOLS};

        let make_candidate = |proto: &str, base_url: &str, wire_model: &str| {
            let is_local = proto == "local" || proto == "local_serve";
            json!({
                "provider": {"provider_id": "p1", "name": "P1", "brand": if is_local { "local" } else { "" }},
                "provider_access": {"provider_access_id": "pa1", "provider_id": "p1"},
                "model": {"creator_id": "c1", "model_id": "m1"},
                "offering": {"offering_id": "o1", "provider_access_id": "pa1", "actual_pricing": null},
                "connection": {"connection_id": "cn1", "provider_access_id": "pa1", "base_url": base_url, "protocol": proto, "extra_headers": {}},
                "deployment": {"deployment_id": "d1", "offering_id": "o1", "connection_id": "cn1", "wire_model_id": wire_model, "max_output_tokens": 1024, "extra_headers": {}},
                "credential": if is_local {
                    json!({"credential_id": "cr1", "kind": "local_identity", "secret_reference": ""})
                } else {
                    json!({"credential_id": "cr1", "kind": "api_key", "secret_reference": "sec1"})
                },
            })
        };

        for &proto in SUPPORTED_NATIVE_WIRE_PROTOCOLS {
            assert!(
                NATIVE_PROTOCOLS.contains(&proto),
                "NATIVE_PROTOCOLS missing {proto}"
            );
            assert!(
                CHAT_PROTOCOLS.contains(&proto),
                "CHAT_PROTOCOLS missing {proto}"
            );
            let base = if GEMINI_WIRE_PROTOCOLS.contains(&proto) {
                "https://generativelanguage.googleapis.com/v1beta"
            } else {
                "https://api.example.com/v1"
            };
            let cand = make_candidate(proto, base, "models/gemini-2.5-pro");
            let prepared = native_route_prepare(std::slice::from_ref(&cand), 1, "", 1, false, None)
                .unwrap_or_else(|e| panic!("prepare failed for {proto}: {e:?}"));
            let secret = if proto == "local" || proto == "local_serve" {
                None
            } else {
                Some("sk-test")
            };
            let finalized = native_route_finalize(
                &cand,
                prepared["base_url"].as_str().unwrap(),
                prepared["headers"].as_object().unwrap(),
                prepared["metadata"].as_object().unwrap(),
                secret,
                1,
                "",
                1,
                &[],
                false,
                None,
            )
            .unwrap_or_else(|e| panic!("finalize failed for {proto}: {e:?}"));
            let endpoint = finalized["private"]["endpoint"].as_str().unwrap();
            if GEMINI_WIRE_PROTOCOLS.contains(&proto) {
                assert_eq!(finalized["private"]["provider_protocol"], "gemini");
                assert!(
                    !endpoint.ends_with("/chat/completions"),
                    "{proto} fell through to /chat/completions: {endpoint}"
                );
                assert_eq!(
                    endpoint,
                    "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
                );
                assert_eq!(finalized["private"]["headers"]["x-goog-api-key"], "sk-test");
                assert!(finalized["private"]["headers"]
                    .get("Authorization")
                    .is_none());
            } else if matches!(proto, "anthropic" | "anthropic_messages") {
                assert_eq!(finalized["private"]["provider_protocol"], "anthropic");
                assert!(endpoint.ends_with("/messages"), "{proto}: {endpoint}");
            } else if proto == "openai_responses" {
                assert_eq!(finalized["private"]["provider_protocol"], "responses");
                assert!(endpoint.ends_with("/responses"), "{proto}: {endpoint}");
            } else {
                assert!(
                    OPENAI_OP_PROTOCOLS.contains(&proto),
                    "OPENAI_OP_PROTOCOLS missing {proto}"
                );
                assert!(
                    endpoint.ends_with("/chat/completions"),
                    "{proto}: {endpoint}"
                );
            }
        }

        // Unrecognized protocol fails closed in both prepare and finalize.
        let bogus = make_candidate("bogus_proto", "https://api.example.com/v1", "m1");
        assert_eq!(
            native_route_prepare(std::slice::from_ref(&bogus), 1, "", 1, false, None)
                .unwrap_err()
                .kind,
            "native_route_protocol_unsupported"
        );
        assert_eq!(
            native_route_finalize(
                &bogus,
                "https://api.example.com/v1",
                &Map::new(),
                &Map::new(),
                Some("sk-test"),
                1,
                "",
                1,
                &[],
                false,
                None,
            )
            .unwrap_err()
            .kind,
            "native_route_protocol_unsupported"
        );

        // Gemini without a wire model ID and without an explicit action suffix rejects cleanly.
        let gem_empty_model = make_candidate(
            "gemini",
            "https://generativelanguage.googleapis.com/v1beta",
            "",
        );
        assert_eq!(
            native_route_finalize(
                &gem_empty_model,
                "https://generativelanguage.googleapis.com/v1beta",
                &Map::new(),
                &Map::new(),
                Some("sk-test"),
                1,
                "",
                1,
                &[],
                false,
                None,
            )
            .unwrap_err()
            .kind,
            "native_route_endpoint"
        );
    }

    #[test]
    fn capability_routes_rank_priced_standard_ahead_of_expensive_unpriced_and_fast_variants() {
        let authority = CompiledAuthority::from_normalized(json!({
            "revision": 1,
            "contract_version": "tofu.model-routing/v2",
            "creators": [
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "moonshot", "name": "Moonshot"}
            ],
            "models": [
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-fast", "capabilities": ["text"], "context_window": 1000000},
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "capabilities": ["text"], "context_window": 1048576, "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}},
                {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro", "capabilities": ["text"], "context_window": 1048576, "list_pricing": {"input": 2.0, "output": 10.0, "currency": "USD"}},
                {"creator_id": "moonshot", "model_id": "kimi-unpriced", "capabilities": ["text"], "context_window": 200000}
            ],
            "providers": [{"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"}],
            "provider_accesses": [{"provider_access_id": "pa-1", "provider_id": "opencode_go", "enabled": true}],
            "connections": [{"connection_id": "c-1", "provider_access_id": "pa-1", "base_url": "https://opencode.ai/v1", "protocol": "openai", "priority": 10, "enabled": true}],
            "credentials": [{
                "credential_id": "k-1",
                "provider_access_id": "pa-1",
                "kind": "api_key",
                "enabled": true,
                "secret_reference": "sec-1",
                "authorization": {
                    "connection_ids": ["c-1"],
                    "models": [
                        {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-fast"},
                        {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                        {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro"},
                        {"creator_id": "moonshot", "model_id": "kimi-unpriced"}
                    ]
                },
                "quota_policy": {}
            }],
            "offerings": [
                {"offering_id": "off-fast", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-fast"}, "capabilities": ["text"], "context_window": 1000000, "enabled": true, "stale": false, "priority": 1},
                {"offering_id": "off-unpriced", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-unpriced"}, "capabilities": ["text"], "context_window": 200000, "enabled": true, "stale": false, "priority": 2},
                {"offering_id": "off-exp", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "moonshot", "model_id": "kimi-k3.1-pro"}, "capabilities": ["text"], "context_window": 1048576, "enabled": true, "stale": false, "priority": 5},
                {"offering_id": "off-cheap", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text"], "context_window": 1048576, "enabled": true, "stale": false, "priority": 100}
            ],
            "deployments": [
                {"deployment_id": "d-fast", "offering_id": "off-fast", "connection_id": "c-1", "wire_model_id": "deepseek-v4.1-flash-fast", "priority": 1},
                {"deployment_id": "d-unpriced", "offering_id": "off-unpriced", "connection_id": "c-1", "wire_model_id": "kimi-unpriced", "priority": 2},
                {"deployment_id": "d-exp", "offering_id": "off-exp", "connection_id": "c-1", "wire_model_id": "kimi-k3.1-pro", "priority": 5},
                {"deployment_id": "d-cheap", "offering_id": "off-cheap", "connection_id": "c-1", "wire_model_id": "deepseek-v4.1-flash", "priority": 100}
            ],
            "revocation_history": []
        }))
        .unwrap();
        let routes =
            capability_routes_for_authority(&authority, "text", &["openai".to_owned()], 100.0)
                .unwrap();
        let ids: Vec<&str> = routes
            .iter()
            .filter_map(|r| r["model_id"].as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "deepseek-v4.1-flash-1214",
                "kimi-k3.1-pro",
                "kimi-unpriced",
                "deepseek-v4.1-flash-fast",
            ]
        );
    }

    #[test]
    fn capability_routes_with_intelligence_exclude_auxiliary_and_demote_superseded_legacy() {
        let now = 1_800_000_000.0;
        let aa = AaCapabilitySnapshot::from_rows(
            vec![
                json!({
                    "aa_slug": "muse-ember-1-1",
                    "aa_name": "Muse Ember 1.1",
                    "aa_creator": "Meta",
                    "intelligence": 37.0,
                    "release_date": "2026-12-08"
                }),
                json!({
                    "aa_slug": "deepseek-v4-1-flash-1214",
                    "aa_name": "DeepSeek V4.1 Flash 1214",
                    "aa_creator": "DeepSeek",
                    "intelligence": 38.0,
                    "release_date": "2026-12-14"
                }),
            ],
            now,
        );
        let authority = CompiledAuthority::from_normalized(json!({
            "revision": 1,
            "contract_version": "tofu.model-routing/v2",
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "google", "name": "Google"},
                {"creator_id": "deepseek", "name": "DeepSeek"},
                {"creator_id": "meta", "name": "Meta"}
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-6-luna-decision", "capabilities": ["text"], "context_window": 128_000, "list_pricing": {"input": 0.01, "output": 0.01, "currency": "USD"}},
                {"creator_id": "google", "model_id": "gemini-decision-1", "capabilities": ["text"], "context_window": 128_000, "list_pricing": {"input": 0.01, "output": 0.01, "currency": "USD"}},
                {"creator_id": "google", "model_id": "gemini-3.5-flash", "capabilities": ["text"], "context_window": 1_048_576, "list_pricing": {"input": 1.49, "output": 8.95, "currency": "USD"}, "registration_metadata": {"release_date": "2026-05-19"}},
                {"creator_id": "google", "model_id": "gemini-3.6-flash", "capabilities": ["text"], "context_window": 1_048_576, "list_pricing": {"input": 1.49, "output": 8.95, "currency": "USD"}, "registration_metadata": {"release_date": "2026-06-15"}},
                {"creator_id": "google", "model_id": "gemini-3.8-flash", "capabilities": ["text"], "context_window": 1_000_000, "list_pricing": {"input": 1.50, "output": 7.50, "currency": "USD"}, "registration_metadata": {"release_date": "2026-09-02"}},
                {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "capabilities": ["text"], "context_window": 131_072, "list_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-14"}},
                {"creator_id": "meta", "model_id": "muse-ember-1.1", "capabilities": ["text"], "context_window": 131_072, "list_pricing": {"input": 0.07, "output": 0.35, "currency": "USD"}, "registration_metadata": {"release_date": "2026-12-08"}}
            ],
            "providers": [{"provider_id": "relay", "name": "Relay", "scope": "public"}],
            "provider_accesses": [{"provider_access_id": "pa-1", "provider_id": "relay", "enabled": true}],
            "connections": [{"connection_id": "c-1", "provider_access_id": "pa-1", "base_url": "https://relay.example/v1", "protocol": "openai", "priority": 10, "enabled": true}],
            "credentials": [{
                "credential_id": "k-1",
                "provider_access_id": "pa-1",
                "kind": "api_key",
                "enabled": true,
                "secret_reference": "sec-1",
                "authorization": {
                    "connection_ids": ["c-1"],
                    "models": [
                        {"creator_id": "openai", "model_id": "gpt-6-luna-decision"},
                        {"creator_id": "google", "model_id": "gemini-decision-1"},
                        {"creator_id": "google", "model_id": "gemini-3.5-flash"},
                        {"creator_id": "google", "model_id": "gemini-3.6-flash"},
                        {"creator_id": "google", "model_id": "gemini-3.8-flash"},
                        {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"},
                        {"creator_id": "meta", "model_id": "muse-ember-1.1"}
                    ]
                },
                "quota_policy": {}
            }],
            "offerings": [
                {"offering_id": "o-ld", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6-luna-decision"}, "capabilities": ["text"], "context_window": 128_000, "enabled": true, "stale": false, "priority": 1},
                {"offering_id": "o-gd", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-decision-1"}, "capabilities": ["text"], "context_window": 128_000, "enabled": true, "stale": false, "priority": 1},
                {"offering_id": "o-35", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash"}, "capabilities": ["text"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 2},
                {"offering_id": "o-36", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.6-flash"}, "capabilities": ["text"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 3},
                {"offering_id": "o-38", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.8-flash"}, "capabilities": ["text"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 10},
                {"offering_id": "o-ds", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text"], "context_window": 131_072, "enabled": true, "stale": false, "priority": 20},
                {"offering_id": "o-muse", "provider_access_id": "pa-1", "identity_state": "confirmed", "model": {"creator_id": "meta", "model_id": "muse-ember-1.1"}, "capabilities": ["text"], "context_window": 131_072, "enabled": true, "stale": false, "priority": 20}
            ],
            "deployments": [
                {"deployment_id": "d-ld", "offering_id": "o-ld", "connection_id": "c-1", "wire_model_id": "gpt-6-luna-decision", "priority": 1},
                {"deployment_id": "d-gd", "offering_id": "o-gd", "connection_id": "c-1", "wire_model_id": "gemini-decision-1", "priority": 1},
                {"deployment_id": "d-35", "offering_id": "o-35", "connection_id": "c-1", "wire_model_id": "gemini-3.5-flash", "priority": 2},
                {"deployment_id": "d-36", "offering_id": "o-36", "connection_id": "c-1", "wire_model_id": "gemini-3.6-flash", "priority": 3},
                {"deployment_id": "d-38", "offering_id": "o-38", "connection_id": "c-1", "wire_model_id": "gemini-3.8-flash", "priority": 10},
                {"deployment_id": "d-ds", "offering_id": "o-ds", "connection_id": "c-1", "wire_model_id": "deepseek-v4.1-flash-1214", "priority": 20},
                {"deployment_id": "d-muse", "offering_id": "o-muse", "connection_id": "c-1", "wire_model_id": "muse-ember-1.1", "priority": 20}
            ],
            "revocation_history": []
        }))
        .unwrap();

        let routes = capability_routes_for_authority_with_intelligence(
            &authority,
            "text",
            &["openai".to_owned()],
            now,
            Some(&aa),
        )
        .unwrap();
        let ids: Vec<&str> = routes
            .iter()
            .filter_map(|r| r["model_id"].as_str())
            .collect();
        assert!(!ids.contains(&"gpt-6-luna-decision"));
        assert!(!ids.contains(&"gemini-decision-1"));
        assert_eq!(ids[0], "muse-ember-1.1");
        assert_eq!(ids[1], "deepseek-v4.1-flash-1214");
        assert_eq!(ids[2], "gemini-3.8-flash");
        assert!(ids[3..].contains(&"gemini-3.6-flash"));
        assert!(ids[3..].contains(&"gemini-3.5-flash"));
    }
}
