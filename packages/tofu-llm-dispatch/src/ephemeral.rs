//! Ephemeral, request-scoped slot specification, preflight probe planning,
//! and route-group audit/log summarization.
//!
//! Pure-Rust authority for `lib/llm_dispatch/ephemeral.py`.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::dispatch_policy::seed_ephemeral_defaults;
use crate::url::{
    network_endpoint, normalise_ephemeral_base_url_syntax, should_bypass_proxy, Cidr,
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EphemeralSlotSpecInput {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub wire_model_id: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub handle_id: String,
    #[serde(default)]
    pub provider_pin_id: String,
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
    #[serde(default)]
    pub extra_configs: Option<Map<String, Value>>,
    #[serde(default)]
    pub inference_profile: Option<Value>,
    #[serde(default)]
    pub thinking_format: String,
    #[serde(default)]
    pub context_window: i64,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub responses_profile: String,
    #[serde(default)]
    pub oauth: String,
    #[serde(default)]
    pub routing_owner_user_id: i64,
    #[serde(default)]
    pub routing_tenant_id: String,
}

/// Validate and build the complete normalized slot specification for `prepare_ephemeral_slot`.
pub fn ephemeral_plan_slot_spec(
    inp: &EphemeralSlotSpecInput,
    cidrs: &[Cidr],
) -> Result<Value, String> {
    let model_id = inp.model_id.trim();
    if model_id.is_empty() {
        return Err("model_id is required".to_owned());
    }
    let wire_raw = if inp.wire_model_id.trim().is_empty() {
        model_id
    } else {
        inp.wire_model_id.trim()
    };
    if wire_raw.is_empty() {
        return Err("wire_model_id is required".to_owned());
    }
    let api_key = inp.api_key.trim();
    let seeded = seed_ephemeral_defaults(model_id, inp.extra_configs.as_ref());
    let capabilities: Vec<String> = match &inp.capabilities {
        Some(custom) => {
            let set: BTreeSet<String> = custom.iter().cloned().collect();
            set.into_iter().collect()
        }
        None => seeded["capabilities"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_else(|| vec!["text".to_owned()]),
    };

    let provider_id = if !inp.provider_pin_id.is_empty() {
        inp.provider_pin_id.clone()
    } else if !inp.owner.is_empty() {
        format!("ephemeral:{}:{}", inp.owner, inp.handle_id)
    } else {
        format!("ephemeral:{}", inp.handle_id)
    };
    let inference_profile = inp
        .inference_profile
        .clone()
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| json!({"reasoning": {"support": "unknown"}}));
    let self_hosted = should_bypass_proxy(&inp.base_url, cidrs);

    Ok(json!({
        "key_name": format!("ephemeral_{}", inp.handle_id),
        "api_key": api_key,
        "model": wire_raw,
        "logical_model": model_id,
        "capabilities": capabilities,
        "base_url": inp.base_url,
        "provider_id": provider_id,
        "routing_owner_user_id": inp.routing_owner_user_id,
        "routing_tenant_id": inp.routing_tenant_id,
        "request_scoped": true,
        "thinking_format": inp.thinking_format,
        "inference_profile": inference_profile,
        "context_window": inp.context_window,
        "protocol": inp.protocol,
        "responses_profile": inp.responses_profile,
        "oauth": inp.oauth,
        "rpm_limit": seeded["rpm"],
        "latency_ema": seeded["latency"],
        "cost_per_1k_tokens": seeded["cost"],
        "stream_only": false,
        "self_hosted": self_hosted,
    }))
}

/// Normalize ephemeral base URL syntax, classify self-hosted bypass, and plan the TCP preflight target.
pub fn ephemeral_plan_probe_target(
    raw_url: &str,
    cidrs: &[Cidr],
    preflight_enabled: bool,
    benchmark_mode: bool,
) -> Result<Value, String> {
    let base_url = normalise_ephemeral_base_url_syntax(raw_url)?;
    let self_hosted = should_bypass_proxy(&base_url, cidrs);
    let ep = network_endpoint(&base_url);
    let (probe_host, probe_port) = match ep {
        Some((h, Some(p))) => (Some(h), Some(p)),
        Some((h, None)) => {
            let default_port = if base_url.to_ascii_lowercase().starts_with("https://") {
                443
            } else {
                80
            };
            (Some(h), Some(default_port))
        }
        None => (None, None),
    };
    let should_probe = self_hosted && preflight_enabled;
    let skip_benchmark_log = self_hosted && !preflight_enabled && benchmark_mode;

    Ok(json!({
        "base_url": base_url,
        "self_hosted": self_hosted,
        "should_probe": should_probe,
        "skip_benchmark_log": skip_benchmark_log,
        "probe_host": probe_host,
        "probe_port": probe_port,
    }))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EphemeralGroupHandleInput {
    #[serde(default)]
    pub handle_id: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub has_api_key: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub minted_at: f64,
    #[serde(default)]
    pub removed: bool,
}

/// Group ephemeral handles by `(owner, provider_id)` in insertion order and produce
/// exact audit payloads and info/debug log lines for `mint` or `dispose`.
pub fn ephemeral_summarize_groups(
    mode: &str,
    handles: &[EphemeralGroupHandleInput],
    now: f64,
) -> Value {
    let mut keys: Vec<(String, String)> = Vec::new();
    let mut buckets: Vec<Vec<&EphemeralGroupHandleInput>> = Vec::new();
    for h in handles {
        let key = (h.owner.clone(), h.provider_id.clone());
        if let Some(pos) = keys.iter().position(|k| k == &key) {
            buckets[pos].push(h);
        } else {
            keys.push(key);
            buckets.push(vec![h]);
        }
    }

    let mut groups_out = Vec::with_capacity(keys.len());
    for ((owner, provider_id), group) in keys.into_iter().zip(buckets) {
        let primary = group[0];
        let owner_label = if owner.is_empty() {
            "?"
        } else {
            owner.as_str()
        };
        if mode == "dispose" {
            let removed_count = group.iter().filter(|h| h.removed).count();
            let lifetime = now - primary.minted_at;
            let lifetime_ms = (lifetime * 1000.0) as i64;
            groups_out.push(json!({
                "audit_event": "ephemeral_slot_dispose",
                "audit_fields": {
                    "handle": primary.handle_id,
                    "owner": owner,
                    "provider_id": provider_id,
                    "slots": group.len(),
                    "removed": removed_count,
                    "lifetime_ms": lifetime_ms,
                },
                "info_log": format!(
                    "[Ephemeral] dispose provider={} owner={} slots={} removed={} lifetime={:.1}s",
                    provider_id, owner_label, group.len(), removed_count, lifetime
                ),
                "debug_logs": [],
            }));
        } else {
            let api_key_hint = if primary.has_api_key {
                "<configured>"
            } else {
                "<empty>"
            };
            let debug_logs: Vec<String> = group
                .iter()
                .map(|h| {
                    let mut caps: Vec<&str> = h.capabilities.iter().map(String::as_str).collect();
                    caps.sort_unstable();
                    caps.dedup();
                    format!(
                        "[Ephemeral] slot handle={} model={} url={} caps={}",
                        h.handle_id,
                        h.model,
                        h.base_url,
                        caps.join(",")
                    )
                })
                .collect();
            groups_out.push(json!({
                "audit_event": "ephemeral_slot_mint",
                "audit_fields": {
                    "handle": primary.handle_id,
                    "owner": owner,
                    "provider_id": provider_id,
                    "slots": group.len(),
                    "model": primary.model,
                    "base_url": primary.base_url,
                    "api_key_hint": api_key_hint,
                },
                "info_log": format!(
                    "[Ephemeral] mint provider={} owner={} slots={} primary={} url={} key={}",
                    provider_id, owner_label, group.len(), primary.model, primary.base_url, api_key_hint
                ),
                "debug_logs": debug_logs,
            }));
        }
    }

    json!({"groups": groups_out})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_slot_spec_builds_provider_id_and_defaults() {
        let spec = ephemeral_plan_slot_spec(
            &EphemeralSlotSpecInput {
                base_url: "http://127.0.0.1:11434/v1".into(),
                api_key: "  ".into(),
                model_id: "qwen3-coder".into(),
                owner: "user7".into(),
                handle_id: "deadbeef".into(),
                ..Default::default()
            },
            &[],
        )
        .unwrap();
        assert_eq!(spec["key_name"], json!("ephemeral_deadbeef"));
        assert_eq!(spec["provider_id"], json!("ephemeral:user7:deadbeef"));
        assert_eq!(spec["self_hosted"], json!(true));
        assert_eq!(spec["capabilities"], json!(["text"]));
    }

    #[test]
    fn plan_probe_target_detects_local_preflight() {
        let p = ephemeral_plan_probe_target("http://127.0.0.1:8080/v1/", &[], true, false).unwrap();
        assert_eq!(p["base_url"], json!("http://127.0.0.1:8080/v1"));
        assert_eq!(p["should_probe"], json!(true));
        assert_eq!(p["probe_host"], json!("127.0.0.1"));
        assert_eq!(p["probe_port"], json!(8080));
    }

    #[test]
    fn summarize_groups_formats_mint_and_dispose() {
        let handles = vec![EphemeralGroupHandleInput {
            handle_id: "h1".into(),
            owner: "u1".into(),
            provider_id: "ephemeral:u1:h1".into(),
            model: "m1".into(),
            base_url: "http://127.0.0.1:8080/v1".into(),
            has_api_key: false,
            capabilities: vec!["vision".into(), "text".into()],
            minted_at: 100.0,
            removed: true,
        }];
        let mint = ephemeral_summarize_groups("mint", &handles, 105.0);
        assert_eq!(
            mint["groups"][0]["audit_fields"]["api_key_hint"],
            json!("<empty>")
        );
        assert!(mint["groups"][0]["debug_logs"][0]
            .as_str()
            .unwrap()
            .contains("caps=text,vision"));

        let disp = ephemeral_summarize_groups("dispose", &handles, 105.5);
        assert_eq!(disp["groups"][0]["audit_fields"]["removed"], json!(1));
        assert_eq!(
            disp["groups"][0]["audit_fields"]["lifetime_ms"],
            json!(5500)
        );
    }
}
