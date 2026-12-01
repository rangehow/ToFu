//! Model display-name policy, ported from `lib/model_routing/display_names.py`.
//!
//! Full Unicode support — no Python fallback required. A Model's `display_name`
//! is presentation, never identity: the wire id stays exactly as the provider
//! spells it.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::json_util::{as_plain_object, py_text_or_empty};

const BRAND_CASING: [(&str, &str); 19] = [
    ("claude", "Claude"),
    ("codex", "Codex"),
    ("deepseek", "DeepSeek"),
    ("gemini", "Gemini"),
    ("glm", "GLM"),
    ("gpt", "GPT"),
    ("grok", "Grok"),
    ("hunyuan", "Hunyuan"),
    ("kimi", "Kimi"),
    ("longcat", "LongCat"),
    ("lyria", "Lyria"),
    ("minimax", "MiniMax"),
    ("mimo", "MiMo"),
    ("mistral", "Mistral"),
    ("muse", "Muse"),
    ("openai", "OpenAI"),
    ("qwen", "Qwen"),
    ("tts", "TTS"),
    ("veo", "Veo"),
];

const SPLIT_BRAND_VERSION_MIN: usize = 3;

fn casefold(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if c == 'ß' || c == 'ẞ' {
            out.push_str("ss");
        } else {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

fn brand_casing(word: &str) -> Option<&'static str> {
    let lower = casefold(word);
    BRAND_CASING
        .iter()
        .find(|(name, _)| *name == lower)
        .map(|(_, casing)| *casing)
}

fn is_separator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '_' | '/' | '-')
}

fn is_spelling_separator(c: char) -> bool {
    is_separator(c) || c == '.'
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(word.len());
    for uc in first.to_uppercase() {
        out.push(uc);
    }
    out.push_str(chars.as_str());
    out
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c.is_ascii_digit())
}

fn version_body(token: &str) -> Option<&str> {
    let body = token
        .strip_prefix('v')
        .or_else(|| token.strip_prefix('V'))?;
    if body.is_empty() {
        return None;
    }
    for part in body.split('.') {
        if !digits(part) {
            return None;
        }
    }
    Some(body)
}

fn alpha_with_version(token: &str) -> Option<(&str, &str)> {
    let mut split = 0;
    for (index, c) in token.char_indices() {
        if c.is_ascii_alphabetic() {
            split = index + c.len_utf8();
        } else {
            break;
        }
    }
    if split == 0 || split == token.len() {
        return None;
    }
    let rest = &token[split..];
    rest.chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit())
        .then(|| (&token[..split], rest))
}

fn canonical_token(token: &str) -> String {
    if let Some(body) = version_body(token) {
        return format!("V{body}");
    }
    if digits(token) {
        return token.to_owned();
    }
    if let Some((word, rest)) = alpha_with_version(token) {
        if let Some(casing) = brand_casing(word) {
            if word.len() >= SPLIT_BRAND_VERSION_MIN
                && rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
            {
                return format!("{casing} {rest}");
            }
            return format!("{casing}{rest}");
        }
        return format!("{}{rest}", capitalize(word));
    }
    match brand_casing(token) {
        Some(casing) => casing.to_owned(),
        None => capitalize(token),
    }
}

fn join_trailing_version(tokens: Vec<String>) -> Vec<String> {
    let mut split = tokens.len();
    while split > 0 {
        let token = &tokens[split - 1];
        if !digits(token) || token.len() > 3 {
            break;
        }
        split -= 1;
    }
    let parts = &tokens[split..];
    if parts.len() < 2 || split == 0 {
        return tokens;
    }
    let mut joined = tokens[..split].to_vec();
    joined.push(parts.join("."));
    joined
}

pub fn canonical_display_name(value: &str) -> String {
    let mut spaced = String::with_capacity(value.len());
    let mut pending_space = false;
    for c in value.trim().chars() {
        if is_separator(c) {
            pending_space = true;
        } else {
            if pending_space && !spaced.is_empty() {
                spaced.push(' ');
            }
            pending_space = false;
            spaced.push(c);
        }
    }
    let tokens = spaced
        .split_whitespace()
        .map(canonical_token)
        .collect::<Vec<_>>();
    join_trailing_version(tokens).join(" ")
}

pub fn spelling_key(value: &str) -> String {
    casefold(value)
        .chars()
        .filter(|c| !is_spelling_separator(*c))
        .collect()
}

pub fn is_placeholder(name: &str, model_id: &str) -> bool {
    name.trim().is_empty() || spelling_key(name) == spelling_key(model_id)
}

pub fn resolve_display_name(model_id: &str, declared: Option<&str>, price: Option<&str>) -> String {
    if let Some(declared) = declared {
        if !is_placeholder(declared, model_id) {
            return canonical_display_name(declared);
        }
    }
    if let Some(price) = price {
        if spelling_key(price) == spelling_key(model_id) {
            return canonical_display_name(price);
        }
    }
    canonical_display_name(model_id)
}

pub fn is_derived_display_name(name: &str, model_id: &str, price: Option<&str>) -> bool {
    if is_placeholder(name, model_id) {
        return true;
    }
    price.is_some_and(|price| spelling_key(name) == spelling_key(price))
}

pub fn display_name_issues(name: &str, model_id: &str) -> Vec<String> {
    if name.trim().is_empty() {
        return vec!["display_name.empty".to_owned()];
    }
    let mut issues = Vec::new();
    if name == model_id {
        issues.push("display_name.is_bare_wire_id".to_owned());
    }
    if name.contains('-') || name.contains('_') {
        issues.push("display_name.separator".to_owned());
    }
    if canonical_display_name(name) != name {
        issues.push("display_name.not_canonical".to_owned());
    }
    issues
}

fn model_name_source(
    model_id: &str,
    display_name: &str,
    declared: Option<&str>,
    price: Option<&str>,
) -> &'static str {
    if declared.is_some_and(|d| !is_placeholder(d, model_id)) {
        return "declared";
    }
    if let Some(price) = price {
        if spelling_key(price) == spelling_key(model_id)
            && spelling_key(display_name) == spelling_key(price)
        {
            return "pricing";
        }
    }
    "wire"
}

pub fn audit_models(
    models: &[Value],
    prices: &Map<String, Value>,
    price_names: &Map<String, Value>,
) -> Vec<Value> {
    let mut rows = Vec::with_capacity(models.len());
    for model in models {
        let Some(obj) = as_plain_object(model) else {
            continue;
        };
        let creator_id = py_text_or_empty(obj.get("creator_id"));
        let model_id = py_text_or_empty(obj.get("model_id"));
        let current_val = obj.get("display_name").cloned().unwrap_or(Value::Null);
        let current_str = current_val.as_str();
        let price_name = price_names
            .get(&spelling_key(&model_id))
            .and_then(Value::as_str);
        let resolved = resolve_display_name(&model_id, current_str, price_name);
        let price_row = prices.get(&model_id).and_then(as_plain_object);
        let input_price = price_row
            .and_then(|p| p.get("input"))
            .cloned()
            .unwrap_or(Value::Null);
        let output_price = price_row
            .and_then(|p| p.get("output"))
            .cloned()
            .unwrap_or(Value::Null);
        let issues = match current_str {
            Some(name) => display_name_issues(name, &model_id),
            None => vec!["display_name.empty".to_owned()],
        };
        let source = model_name_source(&model_id, &resolved, current_str, price_name);
        rows.push(json!({
            "creator_id": creator_id,
            "model_id": model_id,
            "display_name": current_val,
            "resolved_display_name": resolved,
            "name_source": source,
            "input_price": input_price,
            "output_price": output_price,
            "issues": issues,
        }));
    }
    rows
}

pub fn duplicate_display_names(models: &[Value]) -> Vec<Value> {
    let mut order: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for model in models {
        let Some(obj) = as_plain_object(model) else {
            continue;
        };
        let creator_id = py_text_or_empty(obj.get("creator_id"));
        let name = casefold(&py_text_or_empty(obj.get("display_name")));
        let model_id = py_text_or_empty(obj.get("model_id"));
        let key = (creator_id, name);
        if !seen.contains_key(&key) {
            order.push(key.clone());
        }
        seen.entry(key).or_default().push(model_id);
    }
    let mut out = Vec::new();
    for key in order {
        let ids = &seen[&key];
        let unique: BTreeSet<&String> = ids.iter().collect();
        if !key.1.is_empty() && unique.len() > 1 {
            let mut sorted_ids = ids.clone();
            sorted_ids.sort();
            out.push(json!({
                "creator_id": key.0,
                "display_name": key.1,
                "model_ids": sorted_ids,
            }));
        }
    }
    out
}

pub fn wire_identity_conflicts(document: &Value) -> Vec<Value> {
    let Some(doc) = as_plain_object(document) else {
        return Vec::new();
    };
    let mut offerings: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = doc.get("offerings").and_then(Value::as_array) {
        for row in arr {
            if let Some(obj) = as_plain_object(row) {
                if let Some(oid) = obj.get("offering_id").and_then(Value::as_str) {
                    offerings.insert(oid.to_owned(), obj);
                }
            }
        }
    }
    let mut order: Vec<(String, String)> = Vec::new();
    let mut bound: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    if let Some(arr) = doc.get("deployments").and_then(Value::as_array) {
        for dep in arr {
            let Some(dep_obj) = as_plain_object(dep) else {
                continue;
            };
            let Some(oid) = dep_obj.get("offering_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(offering) = offerings.get(oid) else {
                continue;
            };
            let Some(model_ref) = offering.get("model").and_then(as_plain_object) else {
                continue;
            };
            if model_ref.is_empty() {
                continue;
            }
            let dep_access = py_text_or_empty(dep_obj.get("provider_access_id"));
            let access_id = if !dep_access.is_empty() {
                dep_access
            } else {
                py_text_or_empty(offering.get("provider_access_id"))
            };
            let wire = py_text_or_empty(dep_obj.get("wire_model_id"));
            let creator = py_text_or_empty(model_ref.get("creator_id"));
            let model = py_text_or_empty(model_ref.get("model_id"));
            let key = (access_id, wire);
            if !bound.contains_key(&key) {
                order.push(key.clone());
            }
            bound
                .entry(key)
                .or_default()
                .insert(format!("{creator}/{model}"));
        }
    }
    let mut out = Vec::new();
    for key in order {
        let refs = &bound[&key];
        if !key.1.is_empty() && refs.len() > 1 {
            out.push(json!({
                "provider_access_id": key.0,
                "wire_model_id": key.1,
                "model_refs": refs.iter().cloned().collect::<Vec<_>>(),
            }));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_ids_normalize_mechanically() {
        for (wire, expected) in [
            ("deepseek-v4.1-flash", "DeepSeek V4.1 Flash"),
            ("gemini-4-carbon", "Gemini 4 Carbon"),
            ("GLM-5.3-Flash", "GLM 5.3 Flash"),
            ("qwen3.7-plus", "Qwen 3.7 Plus"),
            ("MiniMax-M2.5-highspeed", "MiniMax M2.5 Highspeed"),
            ("claude-fable-5-1", "Claude Fable 5.1"),
            ("deepseek-v4.1-flash-1017", "DeepSeek V4.1 Flash 1017"),
            ("Hy4 preview", "Hy4 Preview"),
            ("café-modèle", "Café Modèle"),
            ("模型-名称", "模型 名称"),
            ("ＡＢＣ", "ＡＢＣ"),
        ] {
            assert_eq!(canonical_display_name(wire), expected, "{wire}");
            assert_eq!(canonical_display_name(expected), expected, "{expected}");
        }
    }

    #[test]
    fn placeholders_and_owner_edits_are_distinguished() {
        assert!(is_derived_display_name(
            "gemini-4-carbon",
            "gemini-4-carbon",
            None
        ));
        assert!(is_derived_display_name("GLM-5.3", "glm-5.3", None));
        assert!(is_derived_display_name(
            "GPT-5.6 Luna",
            "gpt-5.6-luna",
            Some("GPT 5.6 Luna")
        ));
        assert!(!is_derived_display_name(
            "My House Model",
            "gemini-4-carbon",
            None
        ));
    }

    #[test]
    fn declared_names_win_and_price_aliases_do_not_rename() {
        assert_eq!(
            resolve_display_name("mistral-large-4-0", Some("Mistral Large 4"), None),
            "Mistral Large 4"
        );
        assert_eq!(
            resolve_display_name("gpt-5.6-luna", Some("GPT-5.6 Luna"), None),
            "GPT 5.6 Luna"
        );
        assert_eq!(
            resolve_display_name("deepseek-flash", None, Some("DeepSeek V4 Flash")),
            "DeepSeek Flash"
        );
    }

    #[test]
    fn issues_report_empty_bare_separator_and_noncanonical_names() {
        assert_eq!(
            display_name_issues("", "wire"),
            vec!["display_name.empty".to_owned()]
        );
        assert_eq!(
            display_name_issues("wire", "wire"),
            vec![
                "display_name.is_bare_wire_id".to_owned(),
                "display_name.not_canonical".to_owned()
            ]
        );
        assert!(display_name_issues("GLM-5.3-Flash", "wire")
            .contains(&"display_name.separator".to_owned()));
        assert!(display_name_issues("deepseek v3.2", "wire")
            .contains(&"display_name.not_canonical".to_owned()));
        assert!(display_name_issues("DeepSeek V4.1 Flash", "wire").is_empty());
    }
}
