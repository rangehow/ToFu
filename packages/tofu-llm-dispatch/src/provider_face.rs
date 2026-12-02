//! Account/wire-face resolution, dual-face host derivation, namespace folding,
//! and duplicate account-face merging.
//!
//! Pure-Rust authority for `lib/llm_dispatch/provider_face.py`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{json, Map, Value};

use crate::model_policy::routing_group;
use crate::url::hostname;

pub const DEFAULT_FACE: &str = "default";

fn host_of(url: &str) -> String {
    hostname(url).unwrap_or_default()
}

pub fn provider_faces(provider: &Value) -> Map<String, Value> {
    let obj = provider.as_object();
    let default_base = obj
        .and_then(|o| o.get("base_url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let default_proto = obj
        .and_then(|o| o.get("protocol"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let default_rprof = obj
        .and_then(|o| o.get("responses_profile"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let default_headers = obj
        .and_then(|o| o.get("extra_headers"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut faces = Map::new();
    faces.insert(
        DEFAULT_FACE.to_owned(),
        json!({
            "base_url": default_base,
            "protocol": default_proto,
            "responses_profile": default_rprof,
            "extra_headers": default_headers,
        }),
    );

    if let Some(declared) = obj.and_then(|o| o.get("faces")).and_then(Value::as_object) {
        for (raw_name, spec_val) in declared {
            let Some(spec) = spec_val.as_object() else {
                continue;
            };
            let name = raw_name.trim();
            if name.is_empty() || name == DEFAULT_FACE {
                continue;
            }
            let base = spec
                .get("base_url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&default_base)
                .to_owned();
            let proto = spec
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let rprof = spec
                .get("responses_profile")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&default_rprof)
                .to_owned();
            let headers = spec
                .get("extra_headers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            faces.insert(
                name.to_owned(),
                json!({
                    "base_url": base,
                    "protocol": proto,
                    "responses_profile": rprof,
                    "extra_headers": headers,
                }),
            );
        }
    }
    faces
}

pub fn anthropic_face(faces: &Map<String, Value>) -> String {
    for (name, spec) in faces {
        if name == DEFAULT_FACE {
            continue;
        }
        if spec.get("protocol").and_then(Value::as_str) == Some("anthropic") {
            return name.clone();
        }
    }
    if faces
        .get(DEFAULT_FACE)
        .and_then(|s| s.get("protocol"))
        .and_then(Value::as_str)
        == Some("anthropic")
    {
        return DEFAULT_FACE.to_owned();
    }
    String::new()
}

pub fn discover_dual_face_hosts(templates: &[Value]) -> Vec<String> {
    let mut hosts = BTreeSet::new();
    for tpl in templates {
        if !tpl.is_object() {
            continue;
        }
        let host = host_of(tpl.get("base_url").and_then(Value::as_str).unwrap_or(""));
        if host.is_empty() {
            continue;
        }
        if !anthropic_face(&provider_faces(tpl)).is_empty() {
            hosts.insert(host);
        }
    }
    hosts.into_iter().collect()
}

/// Pure-Rust `normalize_responses_feature_profile` matching `lib/llm/responses_features.py`.
pub fn normalize_responses_feature_profile(
    raw_profile: &str,
    protocol: &str,
    base_url: &str,
    oauth: &str,
) -> String {
    let proto = protocol.trim().to_ascii_lowercase();
    if proto != "responses" && proto != "openai_responses" {
        return String::new();
    }
    let oauth_lower = oauth.trim().to_ascii_lowercase();
    if oauth_lower == "codex" {
        return "codex".to_owned();
    }
    let normalized = raw_profile.trim().to_ascii_lowercase();
    if matches!(normalized.as_str(), "compatible" | "openai" | "codex") {
        return normalized;
    }
    if host_of(base_url) == "api.openai.com" {
        return "openai".to_owned();
    }
    "compatible".to_owned()
}

/// Resolve which wire face `model_entry` dispatches over.
/// `is_claude_entry` is computed by the caller (or passed via the Claude family predicate).
pub fn resolve_face(
    provider: &Value,
    model_entry: &Value,
    dual_face_hosts: &BTreeSet<String>,
    wire_id: &str,
    is_claude_entry: bool,
) -> Value {
    let faces = provider_faces(provider);
    let default = faces.get(DEFAULT_FACE).unwrap();
    let model_id = model_entry
        .get("model_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let provider_id = provider.get("id").and_then(Value::as_str).unwrap_or("?");
    let oauth = provider.get("oauth").and_then(Value::as_str).unwrap_or("");

    let make_resolved = |spec: &Value, face_name: &str, forced: bool| -> Value {
        let base_url = spec.get("base_url").and_then(Value::as_str).unwrap_or("");
        let protocol = spec.get("protocol").and_then(Value::as_str).unwrap_or("");
        let raw_profile = model_entry
            .get("responses_profile")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                spec.get("responses_profile")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        let extra_headers = spec
            .get("extra_headers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let responses_profile =
            normalize_responses_feature_profile(raw_profile, protocol, base_url, oauth);
        json!({
            "ok": true,
            "base_url": base_url,
            "protocol": protocol,
            "face_name": face_name,
            "forced": forced,
            "error": "",
            "responses_profile": responses_profile,
            "extra_headers": extra_headers,
        })
    };

    // 1. Explicit pin (whole entry or wire id)
    let mut pinned = model_entry
        .get("face")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if pinned.is_empty() && !wire_id.is_empty() {
        if let Some(rf) = model_entry.get("request_faces").and_then(Value::as_object) {
            if let Some(val) = rf.get(wire_id).and_then(Value::as_str) {
                pinned = val.trim().to_owned();
            }
        }
    }
    if !pinned.is_empty() {
        let Some(spec) = faces.get(&pinned) else {
            let mut known_names: Vec<&str> = faces.keys().map(String::as_str).collect();
            known_names.sort();
            let wire_note = if wire_id.is_empty() {
                String::new()
            } else {
                format!(" (wire id '{wire_id}')")
            };
            return json!({
                "ok": false,
                "base_url": "",
                "protocol": "",
                "face_name": DEFAULT_FACE,
                "forced": false,
                "error": format!(
                    "model '{model_id}'{wire_note} pins face '{pinned}', which provider '{provider_id}' does not declare (known: {})",
                    known_names.join(", ")
                ),
                "responses_profile": "",
                "extra_headers": {},
            });
        };
        return make_resolved(spec, &pinned, true);
    }

    // 2. Family rule: Claude belongs on the Anthropic wire
    if is_claude_entry {
        let anth = anthropic_face(&faces);
        if !anth.is_empty() {
            return make_resolved(&faces[&anth], &anth, false);
        }
        let default_host = host_of(
            default
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        if dual_face_hosts.contains(&default_host) {
            return json!({
                "ok": false,
                "base_url": "",
                "protocol": "",
                "face_name": DEFAULT_FACE,
                "forced": false,
                "error": format!(
                    "Claude-family model '{model_id}' on provider '{provider_id}' declares no anthropic face, but its gateway ({default_host}) offers one. Dispatching over the OpenAI-compatible wire would silently drop thinking-block signatures. Add faces.anthropic to this provider (or re-apply the template), or pin face=\"default\" to override deliberately."
                ),
                "responses_profile": "",
                "extra_headers": {},
            });
        }
    }

    // 3. Provider default
    make_resolved(default, DEFAULT_FACE, false)
}

/// Also expose the routing group names used to check `is_claude` in pure Rust.
pub fn face_routing_group_names(model_entry: &Value) -> Vec<String> {
    let mut group = routing_group(model_entry);
    if group.is_empty() {
        let mid = model_entry
            .get("model_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !mid.is_empty() {
            group.insert(mid.to_owned());
        }
    }
    group.into_iter().collect()
}

fn account_identity(provider: &Value) -> (String, BTreeSet<String>) {
    let host = host_of(
        provider
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let keys: BTreeSet<String> = provider
        .get("api_keys")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|k| !k.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    (host, keys)
}

fn account_anchor_index(providers: &[Value], idxs: &[usize]) -> Option<usize> {
    idxs.iter().copied().find(|&i| {
        providers[i].is_object()
            && providers[i]
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("")
                != "anthropic"
    })
}

pub fn account_namespace_map(providers: &[Value]) -> BTreeMap<String, String> {
    let mut mapping = BTreeMap::new();
    for p in providers {
        if !p.is_object() {
            continue;
        }
        let pid = p.get("id").and_then(Value::as_str).unwrap_or("");
        if pid.is_empty() {
            continue;
        }
        for face_name in provider_faces(p).keys() {
            if face_name != DEFAULT_FACE {
                mapping.insert(format!("{pid}_{face_name}"), pid.to_owned());
            }
        }
    }
    let mut by_account: BTreeMap<(String, BTreeSet<String>), Vec<usize>> = BTreeMap::new();
    for (idx, p) in providers.iter().enumerate() {
        if p.is_object() && !p.get("id").and_then(Value::as_str).unwrap_or("").is_empty() {
            by_account.entry(account_identity(p)).or_default().push(idx);
        }
    }
    for ((host, keys), idxs) in by_account {
        if host.is_empty() || keys.is_empty() || idxs.len() < 2 {
            continue;
        }
        let Some(anchor_idx) = account_anchor_index(providers, &idxs) else {
            continue;
        };
        let anchor_id = providers[anchor_idx]
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        for idx in idxs {
            if idx == anchor_idx {
                continue;
            }
            if providers[idx].get("protocol").and_then(Value::as_str) == Some("anthropic") {
                if let Some(pid) = providers[idx].get("id").and_then(Value::as_str) {
                    mapping.insert(pid.to_owned(), anchor_id.clone());
                }
            }
        }
    }
    mapping
}

/// Fold same-account provider cards that differ only by wire face.
/// Returns `(changed, merged_providers, dropped_count)`.
pub fn merge_duplicate_account_faces(providers: &[Value]) -> (bool, Vec<Value>, usize) {
    if providers.len() < 2 {
        return (false, providers.to_vec(), 0);
    }
    let mut out = providers.to_vec();
    let mut by_account: BTreeMap<(String, BTreeSet<String>), Vec<usize>> = BTreeMap::new();
    for (idx, p) in out.iter().enumerate() {
        if p.is_object() {
            by_account.entry(account_identity(p)).or_default().push(idx);
        }
    }

    let mut drop_idxs = HashSet::new();
    let mut changed = false;

    for ((host, keys), idxs) in by_account {
        if host.is_empty() || keys.is_empty() || idxs.len() < 2 {
            continue;
        }
        let Some(anchor_idx) = account_anchor_index(&out, &idxs) else {
            continue;
        };
        let secondaries: Vec<usize> = idxs
            .iter()
            .copied()
            .filter(|&i| out[i].get("protocol").and_then(Value::as_str) == Some("anthropic"))
            .collect();
        if secondaries.is_empty() {
            continue;
        }
        let mut faces = out[anchor_idx]
            .get("faces")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut have: HashSet<String> = out[anchor_idx]
            .get("models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|m| {
                        m.get("model_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned()
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut appended_models = Vec::new();
        for si in secondaries {
            let sec_base = out[si]
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            faces.insert(
                "anthropic".to_owned(),
                json!({
                    "base_url": sec_base,
                    "protocol": "anthropic",
                }),
            );
            if let Some(sec_models) = out[si].get("models").and_then(Value::as_array) {
                for m in sec_models {
                    let mid = m.get("model_id").and_then(Value::as_str).unwrap_or("");
                    if !have.contains(mid) {
                        have.insert(mid.to_owned());
                        appended_models.push(m.clone());
                    }
                }
            }
            drop_idxs.insert(si);
            changed = true;
        }
        if changed {
            if let Some(anchor_obj) = out[anchor_idx].as_object_mut() {
                anchor_obj.insert("faces".into(), Value::Object(faces));
                if !appended_models.is_empty() {
                    let models = anchor_obj
                        .entry("models")
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(arr) = models.as_array_mut() {
                        arr.extend(appended_models);
                    }
                }
            }
        }
    }

    if !changed {
        return (false, out, 0);
    }
    let dropped = drop_idxs.len();
    let survivors: Vec<Value> = out
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !drop_idxs.contains(i))
        .map(|(_, p)| p)
        .collect();
    (true, survivors, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_face_enforces_claude_anthropic_invariant() {
        let prov = json!({
            "id": "gw",
            "base_url": "https://gw.example.com/v1/openai",
            "protocol": "openai",
            "faces": {
                "anthropic": {
                    "base_url": "https://gw.example.com/v1/anthropic",
                    "protocol": "anthropic"
                }
            }
        });
        let entry = json!({"model_id": "claude-opus-5"});
        let res = resolve_face(&prov, &entry, &BTreeSet::new(), "", true);
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["protocol"], json!("anthropic"));
        assert_eq!(res["face_name"], json!("anthropic"));

        // Dual-face host without anthropic face refuses loudly.
        let bare = json!({
            "id": "gw",
            "base_url": "https://gw.example.com/v1/openai",
            "protocol": "openai"
        });
        let hosts: BTreeSet<String> = ["gw.example.com".to_owned()].into_iter().collect();
        let refused = resolve_face(&bare, &entry, &hosts, "", true);
        assert_eq!(refused["ok"], json!(false));
    }

    #[test]
    fn merge_duplicate_account_faces_folds_anthropic_card() {
        let providers = vec![
            json!({
                "id": "gw",
                "base_url": "https://gw.example.com/v1/openai",
                "protocol": "openai",
                "api_keys": ["k1", "k2"],
                "models": [{"model_id": "kimi-k3"}]
            }),
            json!({
                "id": "gw_anthropic",
                "base_url": "https://gw.example.com/v1/anthropic",
                "protocol": "anthropic",
                "api_keys": ["k2", "k1"],
                "models": [{"model_id": "claude-opus-5"}]
            }),
        ];
        let ns = account_namespace_map(&providers);
        assert_eq!(ns.get("gw_anthropic").map(String::as_str), Some("gw"));
        let (changed, merged, dropped) = merge_duplicate_account_faces(&providers);
        assert!(changed);
        assert_eq!(dropped, 1);
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0]["faces"]["anthropic"]["protocol"],
            json!("anthropic")
        );
        assert_eq!(merged[0]["models"].as_array().unwrap().len(), 2);
    }
}
