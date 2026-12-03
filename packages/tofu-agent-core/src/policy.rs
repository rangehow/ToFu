//! Pure-Rust personal-scope capability registry and declarative profile policy.
//!
//! Mirrors `lib/agent_core/personal_scope.py` and `lib/agent_core/profiles.py`.

use serde_json::{json, Map, Value};

#[derive(Debug, Clone)]
pub struct PersonalCapabilityDef {
    pub cfg_key: &'static str,
    pub headless_default: bool,
    pub ui_default: bool,
    pub summary: &'static str,
    pub prompt_block: &'static str,
}

pub const PERSONAL_CAPABILITIES: &[PersonalCapabilityDef] = &[
    PersonalCapabilityDef {
        cfg_key: "memoryEnabled",
        headless_default: false,
        ui_default: true,
        summary: "Proactive injection of the server-side memory store (memory-count hint + <memory_accumulation> instructions). The search_memories / create_memory TOOLS remain available whenever tools are on — this flag only controls the proactive prompt plumbing, never tool availability.",
        prompt_block: "<memory_accumulation>",
    },
    PersonalCapabilityDef {
        cfg_key: "preferencesEnabled",
        headless_default: false,
        ui_default: true,
        summary: "Injection of the operator's durable My Context document (identity facts, conditional work rules, and response preferences). Decoupled from memoryEnabled so enabling the memory store on the API does NOT splice the operator's personal context into an unrelated caller's prompt.",
        prompt_block: "[USER CONTEXT]",
    },
    PersonalCapabilityDef {
        cfg_key: "langCorrectionEnabled",
        headless_default: false,
        ui_default: true,
        summary: "The LLM-correction tier of the input language detector (lib/text_lang.detect_language). When on, an AMBIGUOUS statistical detection (low confidence / very short / thin English-vs-Latin margin) is escalated to a cheap-tier LLM call — the \"typeless\" corrector. Unlike memory/preferences this injects no operator state into the prompt; it is registered here because it can SILENTLY BILL an LLM call, so it must fail closed on headless surfaces unless the caller opts in.",
        prompt_block: "",
    },
    PersonalCapabilityDef {
        cfg_key: "paperInsightPersonalContext",
        headless_default: false,
        ui_default: true,
        summary: "The Paper Reading-Mode insight second-pass injects a 'reader context' block — the OPERATOR's paper library (prior reports) + relevant entries from their memory store — so it can build \"this connects to «a paper you already read»\" transfer bridges. That is app-personal reading history + memories; on a headless / BYO surface it would splice one operator's library into an unrelated caller's paper analysis (privacy leak + hallucination vector). Fail-closed: the insight pass still runs on headless, but WITHOUT the personal reader-context block unless the caller opts in. Not a prompt-assembly block (its own engine gates it), so prompt_block is empty.",
        prompt_block: "",
    },
    PersonalCapabilityDef {
        cfg_key: "paperInsightEnabled",
        headless_default: false,
        ui_default: true,
        summary: "The Paper Reading-Mode insight second pass itself (rubric scoring +, when the headroom gate fires, an agentic synthesis with web_search tool rounds). Injects no operator state on its own (that half is gated separately by paperInsightPersonalContext), but it SILENTLY BILLS extra LLM calls per generated report, so it must fail closed on headless / BYO surfaces unless the caller opts in. It is ON by default for the interactive reader; the interactive resolution chain (environment override → default ON) lives in insight_engine._config.insight_enabled — this registry entry only guarantees the headless fail-closed stamp. Its own engine gates it, so prompt_block is empty.",
        prompt_block: "",
    },
    PersonalCapabilityDef {
        cfg_key: "paperCheckpointsEnabled",
        headless_default: false,
        ui_default: true,
        summary: "The Paper Reading-Mode checkpoint second pass: one bounded no-tool LLM call per generated report that writes per-section self-test flip cards (active recall). Injects no operator state, but SILENTLY BILLS an LLM call per report, so it must fail closed on headless / BYO surfaces unless the caller opts in. It is ON by default for the interactive reader; the interactive chain lives in checkpoint_engine.checkpoints_enabled. Its own engine gates it, so prompt_block is empty.",
        prompt_block: "",
    },
    PersonalCapabilityDef {
        cfg_key: "paperTermfillEnabled",
        headless_default: false,
        ui_default: true,
        summary: "The Paper Reading-Mode terminology definition-backfill second pass: when the report glossary has genuine gaps (a term used in the body with no definition available to the reader), a bounded pure-body-context LLM call generates the missing definitions and appends a re-audit-gated glossary addendum, so the report becomes self-contained. Injects no operator state, but — like langCorrectionEnabled — it SILENTLY BILLS an LLM call, so it must fail closed on headless / BYO surfaces unless the caller opts in. ON by default for the interactive reader (measured: ~75% gap closure, 4.9/5 correctness). Its own engine gates it, so prompt_block is empty.",
        prompt_block: "",
    },
];

pub fn personal_capabilities_json() -> Value {
    let mut out = Map::new();
    for cap in PERSONAL_CAPABILITIES {
        out.insert(
            cap.cfg_key.to_owned(),
            json!({
                "cfg_key": cap.cfg_key,
                "headless_default": cap.headless_default,
                "ui_default": cap.ui_default,
                "summary": cap.summary,
                "prompt_block": cap.prompt_block,
            }),
        );
    }
    Value::Object(out)
}

/// Apply fail-closed headless defaults to `cfg` (returns updated map + list of filled keys).
pub fn apply_headless_personal_defaults(
    cfg: &Map<String, Value>,
) -> (Map<String, Value>, Vec<String>) {
    let mut out = cfg.clone();
    let mut filled = Vec::new();
    for cap in PERSONAL_CAPABILITIES {
        if !out.contains_key(cap.cfg_key) {
            out.insert(cap.cfg_key.to_owned(), Value::Bool(cap.headless_default));
            filled.push(cap.cfg_key.to_owned());
        }
    }
    (out, filled)
}

pub fn apply_headless_personal_defaults_in_place(cfg: &mut Map<String, Value>) -> Vec<String> {
    let mut filled = Vec::new();
    for cap in PERSONAL_CAPABILITIES {
        if !cfg.contains_key(cap.cfg_key) {
            cfg.insert(cap.cfg_key.to_owned(), Value::Bool(cap.headless_default));
            filled.push(cap.cfg_key.to_owned());
        }
    }
    filled
}

fn py_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn resolve_personal_flag(cfg: Option<&Map<String, Value>>, key: &str) -> bool {
    match cfg.and_then(|m| m.get(key)) {
        Some(v) => py_truthy(v),
        None => true,
    }
}

// ── Profiles ──────────────────────────────────────────────────────────

pub fn builtin_profiles() -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("default".into(), json!({}));
    out.insert(
        "research".into(),
        json!({
            "searchMode": "multi",
            "fetchEnabled": true,
            "memoryEnabled": true,
            "codeExecEnabled": false,
        }),
    );
    out.insert(
        "coding".into(),
        json!({
            "searchMode": "off",
            "fetchEnabled": true,
            "memoryEnabled": true,
        }),
    );
    out.insert(
        "minimal".into(),
        json!({
            "searchMode": "off",
            "fetchEnabled": false,
            "memoryEnabled": false,
            "mcpEnabled": false,
            "codeExecEnabled": false,
        }),
    );
    out
}

pub fn list_profiles(file_profiles: Option<&Map<String, Value>>) -> Map<String, Value> {
    let mut merged = builtin_profiles();
    if let Some(fp) = file_profiles {
        for (k, v) in fp {
            if v.is_object() {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    merged
}

pub fn get_profile(
    name: &str,
    file_profiles: Option<&Map<String, Value>>,
) -> (Map<String, Value>, bool) {
    if name.is_empty() {
        return (Map::new(), true);
    }
    if let Some(fp) = file_profiles {
        if let Some(obj) = fp.get(name).and_then(Value::as_object) {
            return (obj.clone(), true);
        }
    }
    let builtins = builtin_profiles();
    if let Some(obj) = builtins.get(name).and_then(Value::as_object) {
        return (obj.clone(), true);
    }
    (Map::new(), false)
}

pub fn resolve_profile_name(cfg: Option<&Map<String, Value>>) -> String {
    let Some(m) = cfg else {
        return "default".to_owned();
    };
    if let Some(s) = m.get("profile").and_then(Value::as_str) {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "default".to_owned()
}

pub fn apply_profile(
    cfg: Option<&Map<String, Value>>,
    file_profiles: Option<&Map<String, Value>>,
) -> (Map<String, Value>, String, Vec<String>, bool) {
    let base = cfg.cloned().unwrap_or_default();
    let name = resolve_profile_name(Some(&base));
    if name == "default" {
        return (base, name, Vec::new(), true);
    }
    let (defaults, known) = get_profile(&name, file_profiles);
    if defaults.is_empty() {
        return (base, name, Vec::new(), known);
    }
    let mut filled: Vec<String> = defaults
        .keys()
        .filter(|k| !base.contains_key(*k))
        .cloned()
        .collect();
    filled.sort();
    let mut effective = defaults;
    for (k, v) in base {
        effective.insert(k, v);
    }
    (effective, name, filled, known)
}

/// Read `profiles_dir/*.json` via `std::fs::read_dir` and evaluate `list`, `get`, or `apply`.
pub fn profiles_load_from_dir(
    profiles_dir: &str,
    mode: &str,
    name: Option<&str>,
    cfg: Option<&Map<String, Value>>,
) -> Value {
    let mut file_profiles = Map::new();
    let mut loaded: Vec<Value> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();

    if !profiles_dir.is_empty() {
        if let Ok(rd) = std::fs::read_dir(profiles_dir) {
            let mut paths: Vec<std::path::PathBuf> = rd
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
                .collect();
            paths.sort();
            for path in paths {
                let path_str = path.to_string_lossy().into_owned();
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_owned();
                let parsed = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
                match parsed {
                    Some(Value::Object(obj)) => {
                        file_profiles.insert(stem.clone(), Value::Object(obj));
                        loaded.push(json!([stem, path_str]));
                    }
                    _ => {
                        skipped.push(path_str);
                    }
                }
            }
        }
    }

    match mode {
        "get" => {
            let (prof, known) = get_profile(name.unwrap_or(""), Some(&file_profiles));
            json!({
                "profile": prof,
                "known": known,
                "loaded": loaded,
                "skipped": skipped,
            })
        }
        "apply" => {
            let (effective, resolved_name, filled, known) =
                apply_profile(cfg, Some(&file_profiles));
            json!({
                "effective": effective,
                "name": resolved_name,
                "filled": filled,
                "known": known,
                "loaded": loaded,
                "skipped": skipped,
            })
        }
        _ => {
            let profiles = list_profiles(Some(&file_profiles));
            json!({
                "profiles": profiles,
                "file_profiles": file_profiles,
                "loaded": loaded,
                "skipped": skipped,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_defaults_fail_closed_without_overwriting_explicit() {
        let mut cfg = Map::new();
        cfg.insert("memoryEnabled".into(), Value::Bool(true));
        let (out, filled) = apply_headless_personal_defaults(&cfg);
        assert_eq!(out.get("memoryEnabled"), Some(&Value::Bool(true)));
        assert_eq!(out.get("preferencesEnabled"), Some(&Value::Bool(false)));
        assert_eq!(filled.len(), PERSONAL_CAPABILITIES.len() - 1);
    }

    #[test]
    fn profile_defaults_underlay_explicit_cfg() {
        let mut cfg = Map::new();
        cfg.insert("profile".into(), Value::String("minimal".into()));
        cfg.insert("fetchEnabled".into(), Value::Bool(true));
        let (eff, name, filled, known) = apply_profile(Some(&cfg), None);
        assert!(known);
        assert_eq!(name, "minimal");
        assert_eq!(eff.get("fetchEnabled"), Some(&Value::Bool(true)));
        assert_eq!(eff.get("searchMode"), Some(&Value::String("off".into())));
        assert!(filled.contains(&"searchMode".to_owned()));
        assert!(!filled.contains(&"fetchEnabled".to_owned()));
    }
}
