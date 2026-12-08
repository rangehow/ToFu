//! Canonical context-injection registry and working-fact context formatting.
//!
//! Single source of truth: `contracts/context_registry_v1.json` (shared with
//! `scripts/note_presentation_registry.mjs`).

use std::sync::OnceLock;

use serde_json::{json, Map, Value};

const CONTEXT_REGISTRY_JSON: &str = include_str!("../../../../contracts/context_registry_v1.json");

const WORKING_FACTS_MEANING: &str = "Source-bound observations and owner assessments, not automatic truth or execution authorization. Use the latest version of each fact. Stale/unavailable records require fresh evidence; derived records need review.";
const WORKING_FACTS_UNAVAILABLE_TEXT: &str = "Working facts are currently unavailable. Prior fact source bindings have not been revalidated; do not treat old assessments as current evidence. Retry read_working_facts.";

fn registry_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| {
        serde_json::from_str(CONTEXT_REGISTRY_JSON)
            .expect("valid contracts/context_registry_v1.json")
    })
}

/// Token budget for the `working_facts` context block from `contracts/context_registry_v1.json`.
pub fn working_facts_max_tokens() -> u64 {
    static TOKENS: OnceLock<u64> = OnceLock::new();
    *TOKENS.get_or_init(|| {
        registry_doc()["specs"]
            .as_array()
            .and_then(|specs| {
                specs
                    .iter()
                    .find(|spec| spec.get("id").and_then(Value::as_str) == Some("working_facts"))
            })
            .and_then(|spec| spec.get("max_tokens").and_then(Value::as_u64))
            .expect("working facts input token budget")
    })
}

pub fn canonical_section(block_id: &str, body: &str) -> String {
    format!("<!-- tofu-context:{block_id}:start -->\n{body}\n<!-- tofu-context:{block_id}:end -->")
}

fn py_json_escape_str(s: &str, ensure_ascii: bool, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if ensure_ascii && (c as u32) >= 0x80 => {
                use std::fmt::Write;
                let code = c as u32;
                if code <= 0xFFFF {
                    let _ = write!(out, "\\u{:04x}", code);
                } else {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        let _ = write!(out, "\\u{:04x}", unit);
                    }
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn py_json_dumps(val: &Value, sort_keys: bool, ensure_ascii: bool, compact: bool) -> String {
    fn write_py_json(
        val: &Value,
        sort_keys: bool,
        ensure_ascii: bool,
        item_sep: &str,
        kv_sep: &str,
        out: &mut String,
    ) {
        match val {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    out.push_str(&i.to_string());
                } else if let Some(u) = n.as_u64() {
                    out.push_str(&u.to_string());
                } else if let Some(f) = n.as_f64() {
                    let s = n.to_string();
                    if f.fract() == 0.0 && !s.contains('.') && !s.contains('e') && !s.contains('E')
                    {
                        out.push_str(&s);
                        out.push_str(".0");
                    } else {
                        out.push_str(&s);
                    }
                } else {
                    out.push_str(&n.to_string());
                }
            }
            Value::String(s) => py_json_escape_str(s, ensure_ascii, out),
            Value::Array(arr) => {
                out.push('[');
                for (i, item) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push_str(item_sep);
                    }
                    write_py_json(item, sort_keys, ensure_ascii, item_sep, kv_sep, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                if sort_keys {
                    let mut keys: Vec<&String> = map.keys().collect();
                    keys.sort();
                    for (i, k) in keys.iter().enumerate() {
                        if i > 0 {
                            out.push_str(item_sep);
                        }
                        py_json_escape_str(k, ensure_ascii, out);
                        out.push_str(kv_sep);
                        write_py_json(&map[*k], sort_keys, ensure_ascii, item_sep, kv_sep, out);
                    }
                } else {
                    for (i, (k, v)) in map.iter().enumerate() {
                        if i > 0 {
                            out.push_str(item_sep);
                        }
                        py_json_escape_str(k, ensure_ascii, out);
                        out.push_str(kv_sep);
                        write_py_json(v, sort_keys, ensure_ascii, item_sep, kv_sep, out);
                    }
                }
                out.push('}');
            }
        }
    }

    let mut out = String::new();
    let item_sep = if compact { "," } else { ", " };
    let kv_sep = if compact { ":" } else { ": " };
    write_py_json(val, sort_keys, ensure_ascii, item_sep, kv_sep, &mut out);
    out
}

pub fn plan_working_facts_text(payload: &Value) -> Value {
    if payload
        .get("unavailable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json!({
            "content": WORKING_FACTS_UNAVAILABLE_TEXT,
            "reason": "",
            "provenance": { "availability": "unknown" },
        });
    }
    let empty_map = Map::new();
    let view = payload
        .get("view")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let facts_in = view
        .get("facts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let revision = view.get("revision").cloned().unwrap_or(json!(0));

    let mut rows: Vec<(f64, String, Value)> = Vec::with_capacity(facts_in.len());
    for fact_v in facts_in {
        let Some(fact) = fact_v.as_object() else {
            continue;
        };
        let updated_at = fact.get("updatedAt").and_then(Value::as_f64).unwrap_or(0.0);
        let id_str = fact
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut candidate = Map::new();
        for key in ["id", "revision", "text", "kind", "status", "reasons"] {
            if let Some(v) = fact.get(key) {
                candidate.insert(key.into(), v.clone());
            }
        }
        let sources: Vec<Value> = fact
            .get("sources")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .map(|src| {
                        let mut filtered = Map::new();
                        for (k, v) in src {
                            if k != "quote" {
                                filtered.insert(k.clone(), v.clone());
                            }
                        }
                        Value::Object(filtered)
                    })
                    .collect()
            })
            .unwrap_or_default();
        candidate.insert("sources".into(), Value::Array(sources));
        rows.push((updated_at, id_str, Value::Object(candidate)));
    }
    rows.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });

    let candidates: Vec<Value> = rows.into_iter().map(|(_, _, v)| v).collect();
    let candidate_jsons: Vec<String> = candidates
        .iter()
        .map(|c| py_json_dumps(c, true, false, true))
        .collect();
    let base_obj = json!({
        "meaning": WORKING_FACTS_MEANING,
        "revision": revision,
        "facts": [],
        "omitted": facts_in.len(),
    });
    let base_json = py_json_dumps(&base_obj, true, false, true);

    if let Some(selected_count) = payload.get("selected_count").and_then(Value::as_u64) {
        let take = (selected_count as usize).min(candidates.len());
        let selected: Vec<Value> = candidates[..take].to_vec();
        let deps: Vec<Value> = selected
            .iter()
            .filter_map(Value::as_object)
            .map(|r| {
                json!({
                    "id": r.get("id").cloned().unwrap_or(Value::Null),
                    "revision": r.get("revision").cloned().unwrap_or(Value::Null),
                    "status": r.get("status").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        let final_obj = json!({
            "meaning": WORKING_FACTS_MEANING,
            "revision": revision,
            "facts": selected,
            "omitted": facts_in.len().saturating_sub(take),
        });
        let encoded = py_json_dumps(&final_obj, true, false, true);
        return json!({
            "content": encoded,
            "dependencies": deps,
        });
    }

    json!({
        "meaning": WORKING_FACTS_MEANING,
        "revision": revision,
        "total_facts": facts_in.len(),
        "base_json": base_json,
        "candidates": candidates,
        "candidate_jsons": candidate_jsons,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_working_facts_budget_and_renders_canonical_section() {
        assert_eq!(working_facts_max_tokens(), 1800);
        assert_eq!(
            canonical_section("working_facts", "{}"),
            "<!-- tofu-context:working_facts:start -->\n{}\n<!-- tofu-context:working_facts:end -->"
        );
        let plan = plan_working_facts_text(&json!({
            "view": {
                "revision": 3,
                "facts": [{
                    "id": "f1",
                    "revision": 1,
                    "text": "hello",
                    "kind": "observation",
                    "status": "fresh",
                    "updatedAt": 10.0,
                    "sources": [{"kind": "file", "quote": "strip me"}]
                }]
            },
            "selected_count": 1
        }));
        let content = plan["content"].as_str().unwrap();
        assert!(content.contains("\"revision\":3"));
        assert!(!content.contains("strip me"));
    }
}
