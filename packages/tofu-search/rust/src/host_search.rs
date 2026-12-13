//! Pure-Rust host search domain logic powering `packages/tofu-search/rust/src/**` single-path cutover.
//!
//! Ports pure-domain logic from:
//!   - `packages/tofu-search/rust/src`
//!   - `packages/tofu-search/rust/src`
//!   - `packages/tofu-search/rust/src`
//!   - `packages/tofu-search/rust/src` & `packages/tofu-search/rust/src`
//!   - `packages/tofu-search/rust/src`
//!   - `packages/tofu-search/rust/src`
//!   - `packages/tofu-search/rust/src`

use std::collections::BTreeSet;

use crate::json_lite::{self, JsonValue};
use crate::pyurl;
use crate::safety::{blocked_url, same_blocklist_entry, valid_blocklist_entry};

// ═══════════════════════════════════════════════════════
//  Saved domain lists (packages/tofu-search/rust/src)
// ═══════════════════════════════════════════════════════

pub const SKIP_DOMAINS_SCHEMA_KEY: &str = "skip_domains_schema";
pub const SKIP_DOMAINS_SCHEMA: i64 = 2;

const SCHEMA_1_SEEDED_HOSTS: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "twitter.com",
    "x.com",
    "facebook.com",
    "instagram.com",
    "tiktok.com",
    "linkedin.com",
    "discord.com",
];

fn saved_list_from_section(search_section: Option<&JsonValue>, key: &str) -> Vec<String> {
    let Some(sec) = search_section.filter(|v| v.as_object().is_some()) else {
        return Vec::new();
    };
    let Some(arr) = sec.get_array(key) else {
        return Vec::new();
    };
    let mut set = BTreeSet::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            set.insert(s.to_string());
        }
    }
    set.into_iter().collect()
}

pub fn saved_skip_domains(search_section: Option<&JsonValue>) -> Vec<String> {
    let mut entries = saved_list_from_section(search_section, "skip_domains");
    let is_schema_2 = search_section
        .and_then(|s| s.get(SKIP_DOMAINS_SCHEMA_KEY))
        .is_some_and(|v| matches!(v, JsonValue::Int(SKIP_DOMAINS_SCHEMA)));
    if !entries.is_empty() && !is_schema_2 {
        entries.retain(|e| !SCHEMA_1_SEEDED_HOSTS.contains(&e.as_str()));
    }
    entries
}

pub fn saved_fetch_skip_domains(search_section: Option<&JsonValue>) -> Vec<String> {
    saved_list_from_section(search_section, "fetch_skip_domains")
}

pub fn strict_saved_skip_domains(settings: &JsonValue) -> Result<Vec<String>, String> {
    if settings.as_object().is_none() {
        return Err("settings store must be an object".to_string());
    }
    let Some(search) = settings.get("search") else {
        return Ok(Vec::new());
    };
    if matches!(search, JsonValue::Null) {
        return Ok(Vec::new());
    }
    if search.as_object().is_none() {
        return Err("search settings must be an object".to_string());
    }
    if let Some(schema) = search.get(SKIP_DOMAINS_SCHEMA_KEY) {
        if !matches!(schema, JsonValue::Int(SKIP_DOMAINS_SCHEMA)) {
            return Err("unsupported search.skip_domains_schema".to_string());
        }
    }
    let Some(entries) = search.get("skip_domains") else {
        return Ok(Vec::new());
    };
    let Some(arr) = entries.as_array() else {
        return Err("search.skip_domains must be a list of strings".to_string());
    };
    if arr.iter().any(|item| item.as_str().is_none()) {
        return Err("search.skip_domains must be a list of strings".to_string());
    }
    Ok(saved_skip_domains(Some(search)))
}

// ═══════════════════════════════════════════════════════
//  Search settings (packages/tofu-search/rust/src)
// ═══════════════════════════════════════════════════════

pub fn normalise_domain(domain: &str) -> String {
    let mut dom = domain.trim().to_lowercase();
    if let Some(rest) = dom
        .strip_prefix("http://")
        .or_else(|| dom.strip_prefix("https://"))
    {
        dom = rest.to_string();
    }
    if let Some(rest) = dom.strip_prefix("www.") {
        dom = rest.to_string();
    }
    if let Some((before, _)) = dom.split_once('?') {
        dom = before.to_string();
    }
    if let Some((before, _)) = dom.split_once('#') {
        dom = before.to_string();
    }
    if let Some((host, path)) = dom.split_once('/') {
        let clean_host = host.split(':').next().unwrap_or("");
        return format!("{clean_host}/{}", path.trim_matches('/'));
    }
    if let Some((host, _)) = dom.split_once(':') {
        return host.to_string();
    }
    dom
}

pub fn plan_settings_updates(changes: &JsonValue) -> JsonValue {
    let mut to_block: Vec<String> = Vec::new();
    let mut to_unblock: Vec<String> = Vec::new();
    let mut errors: Vec<(String, JsonValue)> = Vec::new();

    if let Some(obj) = changes.as_object() {
        for (key, val) in obj {
            if key == "block_domain" || key == "unblock_domain" {
                if matches!(val, JsonValue::Null) {
                    continue;
                }
                let items: Vec<&JsonValue> = match val {
                    JsonValue::Array(arr) => arr.iter().collect(),
                    other => vec![other],
                };
                for item in items {
                    let dom_raw = match item {
                        JsonValue::Null => String::new(),
                        JsonValue::Str(s) => s.clone(),
                        JsonValue::Int(n) => n.to_string(),
                        JsonValue::Float(f) => f.to_string(),
                        JsonValue::Bool(b) => if *b { "True" } else { "False" }.to_string(),
                        other => other.to_json_string(),
                    };
                    let dom = dom_raw.trim().to_string();
                    if valid_blocklist_entry(&dom) {
                        if key == "block_domain" {
                            to_block.push(dom);
                        } else {
                            to_unblock.push(dom);
                        }
                    } else {
                        let repr = match item {
                            JsonValue::Str(s) => format!("'{s}'"),
                            JsonValue::Null => "None".to_string(),
                            other => other.to_json_string(),
                        };
                        let msg = format!("invalid domain: {repr}");
                        if let Some((_, existing)) = errors.iter_mut().find(|(k, _)| k == key) {
                            *existing = JsonValue::Str(msg);
                        } else {
                            errors.push((key.clone(), JsonValue::Str(msg)));
                        }
                    }
                }
            } else {
                errors.push((
                    key.clone(),
                    JsonValue::Str(format!(
                        "'{key}' is not adjustable: search limits are fixed defaults (allowed: block_domain, unblock_domain)"
                    )),
                ));
            }
        }
    }

    JsonValue::Object(vec![
        (
            "domains_to_block".into(),
            JsonValue::Array(to_block.into_iter().map(JsonValue::Str).collect()),
        ),
        (
            "domains_to_unblock".into(),
            JsonValue::Array(to_unblock.into_iter().map(JsonValue::Str).collect()),
        ),
        ("errors".into(), JsonValue::Object(errors)),
    ])
}

pub fn mutate_skip_domains(
    current: &[String],
    to_block: &[String],
    to_unblock: &[String],
) -> Vec<String> {
    let mut merged: BTreeSet<String> = current.iter().cloned().collect();
    for b in to_block {
        merged.insert(b.clone());
    }
    merged
        .into_iter()
        .filter(|entry| {
            !to_unblock
                .iter()
                .any(|req| same_blocklist_entry(entry, req))
        })
        .collect()
}

// ═══════════════════════════════════════════════════════
//  Search gateway settings (packages/tofu-search/rust/src)
// ═══════════════════════════════════════════════════════

pub const SEARCH_GATEWAY_VAULT_ENTRY: &str = "search_gateway_key";
const FREE_ENGINE_POLICIES: &[&str] = &["fallback", "free_first", "parallel", "off"];
const MAX_SOURCES: usize = 32;
const MAX_KEY_BYTES: usize = 8192;

fn valid_gateway_id(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b[1..].iter().all(|&c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'.' | b'-')
        })
}

fn valid_source_id(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b':' | b'-'))
}

pub fn gateway_valid_endpoint(value: &str) -> Result<String, String> {
    let endpoint = value.trim().to_string();
    let parsed = pyurl::urlsplit(&endpoint, "")
        .map_err(|_| "endpoint must be an http(s) URL without credentials".to_string())?;
    let scheme = parsed.scheme.to_lowercase();
    let host = pyurl::hostname(&parsed.netloc).unwrap_or_default();
    if !(scheme == "http" || scheme == "https")
        || host.is_empty()
        || parsed.netloc.contains('@')
        || endpoint.len() > 2048
    {
        return Err("endpoint must be an http(s) URL without credentials".to_string());
    }
    Ok(endpoint)
}

pub fn gateway_normalize_catalog_entry(raw: &JsonValue) -> Result<JsonValue, String> {
    if raw.as_object().is_none() {
        return Err("gateway description must be an object".to_string());
    }
    let gateway_id = raw.get_str("id").unwrap_or("").trim();
    if !valid_gateway_id(gateway_id) {
        return Err("gateway id must be a lowercase identifier".to_string());
    }
    let raw_sources = raw.get_array("sources").unwrap_or(&[]);
    let mut sources = Vec::new();
    for source in raw_sources {
        if source.as_object().is_none() {
            return Err("every source needs a valid id".to_string());
        }
        let sid = source.get_str("id").unwrap_or("");
        if !valid_source_id(sid) {
            return Err("every source needs a valid id".to_string());
        }
        let sname: String = source
            .get_str("name")
            .filter(|s| !s.is_empty())
            .unwrap_or(sid)
            .chars()
            .take(40)
            .collect();
        let snote: String = source
            .get_str("note")
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        sources.push(JsonValue::Object(vec![
            ("id".into(), JsonValue::Str(sid.to_string())),
            ("name".into(), JsonValue::Str(sname)),
            (
                "default".into(),
                JsonValue::Bool(source.get_bool("default").unwrap_or(false)),
            ),
            ("note".into(), JsonValue::Str(snote)),
        ]));
    }
    if sources.is_empty() {
        return Err("gateway declares no sources".to_string());
    }
    let endpoint = gateway_valid_endpoint(raw.get_str("endpoint").unwrap_or(""))?;
    let name: String = raw
        .get_str("name")
        .filter(|s| !s.is_empty())
        .unwrap_or(gateway_id)
        .chars()
        .take(80)
        .collect();
    let key_label: String = raw
        .get_str("key_label")
        .filter(|s| !s.is_empty())
        .unwrap_or("API Key")
        .chars()
        .take(40)
        .collect();
    let key_hint: String = raw
        .get_str("key_hint")
        .unwrap_or("")
        .chars()
        .take(200)
        .collect();
    let docs_url: String = raw
        .get_str("docs_url")
        .unwrap_or("")
        .chars()
        .take(2048)
        .collect();
    Ok(JsonValue::Object(vec![
        ("id".into(), JsonValue::Str(gateway_id.to_string())),
        ("name".into(), JsonValue::Str(name)),
        ("endpoint".into(), JsonValue::Str(endpoint)),
        ("key_label".into(), JsonValue::Str(key_label)),
        ("key_hint".into(), JsonValue::Str(key_hint)),
        ("docs_url".into(), JsonValue::Str(docs_url)),
        ("sources".into(), JsonValue::Array(sources)),
    ]))
}

pub fn gateway_prepare_update(
    incoming: &JsonValue,
    catalog_ids: &[String],
) -> Result<(JsonValue, String), (String, Option<String>)> {
    if incoming.as_object().is_none() {
        return Err(("must be an object".to_string(), None));
    }
    let gateway_id = incoming.get_str("id").unwrap_or("").trim().to_string();
    if !gateway_id.is_empty() && !valid_gateway_id(&gateway_id) {
        return Err((
            "id must be a lowercase identifier".to_string(),
            Some("id".to_string()),
        ));
    }
    let raw_sources = match incoming.get("sources") {
        None | Some(JsonValue::Null) => &[][..],
        Some(JsonValue::Array(arr)) => arr.as_slice(),
        _ => {
            return Err((
                "sources must be a list".to_string(),
                Some("sources".to_string()),
            ))
        }
    };
    let mut sources: Vec<String> = Vec::new();
    for s in raw_sources {
        let txt = match s {
            JsonValue::Str(st) => st.trim().to_string(),
            JsonValue::Null => String::new(),
            other => other.to_json_string().trim().to_string(),
        };
        if !txt.is_empty() && !sources.contains(&txt) {
            sources.push(txt);
        }
    }
    if sources.len() > MAX_SOURCES || sources.iter().any(|s| !valid_source_id(s)) {
        return Err((
            format!("sources must be at most {MAX_SOURCES} valid source ids"),
            Some("sources".to_string()),
        ));
    }
    let free_engines = incoming
        .get_str("free_engines")
        .filter(|s| !s.is_empty())
        .unwrap_or("fallback")
        .trim()
        .to_string();
    if !FREE_ENGINE_POLICIES.contains(&free_engines.as_str()) {
        return Err((
            format!(
                "free_engines must be one of {}",
                FREE_ENGINE_POLICIES.join(", ")
            ),
            Some("free_engines".to_string()),
        ));
    }
    let mut enabled_val = false;
    let mut full_content_val = false;
    for flag in ["enabled", "full_content"] {
        match incoming.get(flag) {
            None => {}
            Some(JsonValue::Bool(b)) => {
                if flag == "enabled" {
                    enabled_val = *b;
                } else {
                    full_content_val = *b;
                }
            }
            _ => {
                return Err((format!("{flag} must be a boolean"), Some(flag.to_string())));
            }
        }
    }
    let mut persisted_fields = vec![
        ("enabled".into(), JsonValue::Bool(enabled_val)),
        ("id".into(), JsonValue::Str(gateway_id.clone())),
        (
            "sources".into(),
            JsonValue::Array(sources.into_iter().map(JsonValue::Str).collect()),
        ),
        ("full_content".into(), JsonValue::Bool(full_content_val)),
        ("free_engines".into(), JsonValue::Str(free_engines)),
        (
            "credential_vault".into(),
            JsonValue::Str(SEARCH_GATEWAY_VAULT_ENTRY.to_string()),
        ),
    ];
    let in_catalog = catalog_ids.iter().any(|id| id == &gateway_id);
    if !in_catalog {
        if let Some(ep_val) = incoming.get("endpoint") {
            let ep_str = ep_val.as_str().unwrap_or("");
            if !ep_str.is_empty() {
                match gateway_valid_endpoint(ep_str) {
                    Ok(valid_ep) => {
                        persisted_fields.push(("endpoint".into(), JsonValue::Str(valid_ep)));
                    }
                    Err(msg) => return Err((msg, Some("endpoint".to_string()))),
                }
            }
        }
    }
    let key = match incoming.get("api_key") {
        None | Some(JsonValue::Null) => String::new(),
        Some(JsonValue::Str(s)) => s.trim().to_string(),
        _ => {
            return Err((
                "api_key must be a string".to_string(),
                Some("api_key".to_string()),
            ))
        }
    };
    if key.len() > MAX_KEY_BYTES {
        return Err((
            format!("api_key exceeds {MAX_KEY_BYTES} bytes"),
            Some("api_key".to_string()),
        ));
    }
    Ok((JsonValue::Object(persisted_fields), key))
}

pub fn gateway_public_settings(saved_search: Option<&JsonValue>, hint: &str) -> JsonValue {
    let gw = saved_search
        .and_then(|s| s.get("gateway"))
        .filter(|v| v.as_object().is_some());
    let enabled = gw.and_then(|g| g.get_bool("enabled")).unwrap_or(false);
    let id = gw.and_then(|g| g.get_str("id")).unwrap_or("");
    let endpoint = gw.and_then(|g| g.get_str("endpoint")).unwrap_or("");
    let sources: Vec<JsonValue> = gw
        .and_then(|g| g.get_array("sources"))
        .map(|arr| {
            arr.iter()
                .map(|v| {
                    JsonValue::Str(
                        v.as_str()
                            .map(String::from)
                            .unwrap_or_else(|| v.to_json_string()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let full_content = gw.and_then(|g| g.get_bool("full_content")).unwrap_or(false);
    let raw_policy = gw.and_then(|g| g.get_str("free_engines")).unwrap_or("");
    let free_engines = if FREE_ENGINE_POLICIES.contains(&raw_policy) {
        raw_policy
    } else {
        "fallback"
    };
    JsonValue::Object(vec![
        ("enabled".into(), JsonValue::Bool(enabled)),
        ("id".into(), JsonValue::Str(id.to_string())),
        ("endpoint".into(), JsonValue::Str(endpoint.to_string())),
        ("sources".into(), JsonValue::Array(sources)),
        ("full_content".into(), JsonValue::Bool(full_content)),
        ("free_engines".into(), JsonValue::Str(free_engines.into())),
        ("has_key".into(), JsonValue::Bool(!hint.is_empty())),
        ("key_hint".into(), JsonValue::Str(hint.to_string())),
    ])
}

pub fn gateway_engine_settings(
    saved_search: Option<&JsonValue>,
    catalog_endpoint: Option<&str>,
    vault_key: &str,
) -> (JsonValue, Option<String>) {
    let gw = saved_search
        .and_then(|s| s.get("gateway"))
        .filter(|v| v.as_object().is_some());
    let raw_policy = gw.and_then(|g| g.get_str("free_engines")).unwrap_or("");
    let free_engines = if FREE_ENGINE_POLICIES.contains(&raw_policy) {
        raw_policy
    } else {
        "fallback"
    };
    let full_content = gw.and_then(|g| g.get_bool("full_content")).unwrap_or(false);
    let enabled = gw.and_then(|g| g.get_bool("enabled")).unwrap_or(false);
    let sources: Vec<String> = gw
        .and_then(|g| g.get_array("sources"))
        .map(|arr| {
            arr.iter()
                .filter_map(JsonValue::as_str)
                .filter(|s| valid_source_id(s))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let inactive = || {
        JsonValue::Object(vec![
            ("gateway_url".into(), JsonValue::Str(String::new())),
            ("gateway_api_key".into(), JsonValue::Str(String::new())),
            ("gateway_sources".into(), JsonValue::Array(Vec::new())),
            ("gateway_full_content".into(), JsonValue::Bool(full_content)),
            ("free_engines".into(), JsonValue::Str(free_engines.into())),
        ])
    };
    if !enabled || sources.is_empty() {
        return (inactive(), None);
    }
    let endpoint = match catalog_endpoint.filter(|s| !s.is_empty()) {
        Some(ep) => ep.to_string(),
        None => gw
            .and_then(|g| g.get_str("endpoint"))
            .and_then(|ep| gateway_valid_endpoint(ep).ok())
            .unwrap_or_default(),
    };
    if endpoint.is_empty() || vault_key.is_empty() {
        let reason = if endpoint.is_empty() {
            "no endpoint"
        } else {
            "no key in the credential vault"
        };
        return (inactive(), Some(reason.to_string()));
    }
    (
        JsonValue::Object(vec![
            ("gateway_url".into(), JsonValue::Str(endpoint)),
            (
                "gateway_api_key".into(),
                JsonValue::Str(vault_key.to_string()),
            ),
            (
                "gateway_sources".into(),
                JsonValue::Array(sources.into_iter().map(JsonValue::Str).collect()),
            ),
            ("gateway_full_content".into(), JsonValue::Bool(full_content)),
            ("free_engines".into(), JsonValue::Str(free_engines.into())),
        ]),
        None,
    )
}

// ═══════════════════════════════════════════════════════
//  Extraction contract (packages/tofu-search/rust/src)
// ═══════════════════════════════════════════════════════

fn find_char_offset(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    let byte_pos = haystack.find(needle)?;
    let char_pos = haystack[..byte_pos].chars().count();
    let char_len = needle.chars().count();
    Some((char_pos, char_len))
}

fn extract_markdown_links(excerpt: &str) -> Vec<String> {
    // \[[^\]\n]{1,160}\]\(https?://[^\s)]+\)
    let mut out = Vec::new();
    let bytes = excerpt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let start = i;
            i += 1;
            let label_start = i;
            while i < bytes.len() && bytes[i] != b']' && bytes[i] != b'\n' {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b']' {
                let label_chars = excerpt[label_start..i].chars().count();
                if (1..=160).contains(&label_chars) && i + 2 < bytes.len() && bytes[i + 1] == b'(' {
                    let url_start = i + 2;
                    let rest = &excerpt[url_start..];
                    if rest.starts_with("http://") || rest.starts_with("https://") {
                        let mut j = url_start;
                        while j < bytes.len() && !bytes[j].is_ascii_whitespace() && bytes[j] != b')'
                        {
                            j += 1;
                        }
                        if j > url_start && j < bytes.len() && bytes[j] == b')' {
                            let link = excerpt[start..=j].to_string();
                            if !out.contains(&link) {
                                out.push(link);
                                if out.len() >= 8 {
                                    break;
                                }
                            }
                            i = j + 1;
                            continue;
                        }
                    }
                }
            }
        } else {
            let ch = excerpt[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
    }
    out
}

pub fn project_extraction(
    reply: &str,
    source: &str,
    excerpt: &str,
    exhaustive: bool,
) -> Result<String, String> {
    if reply.chars().count() > 48_000 {
        return Err("extraction exceeds response contract".to_string());
    }
    let payload = json_lite::parse(reply).map_err(|e| format!("invalid JSON: {e}"))?;
    let Some(obj) = payload.as_object() else {
        return Err("extraction requires findings and unresolved".to_string());
    };
    let keys: BTreeSet<&str> = obj.iter().map(|(k, _)| k.as_str()).collect();
    if keys.len() != 2 || !keys.contains("findings") || !keys.contains("unresolved") {
        return Err("extraction requires findings and unresolved".to_string());
    }
    let Some(findings) = payload.get_array("findings") else {
        return Err("extraction item count violates contract".to_string());
    };
    let Some(unresolved) = payload.get_array("unresolved") else {
        return Err("extraction item count violates contract".to_string());
    };
    if findings.len() > 12 || unresolved.len() > 12 {
        return Err("extraction item count violates contract".to_string());
    }
    let mut validated_findings: Vec<(&str, &str)> = Vec::new();
    for item in findings {
        let Some(fobj) = item.as_object() else {
            return Err("each finding requires fact and quote".to_string());
        };
        let fkeys: BTreeSet<&str> = fobj.iter().map(|(k, _)| k.as_str()).collect();
        if fkeys.len() != 2 || !fkeys.contains("fact") || !fkeys.contains("quote") {
            return Err("each finding requires fact and quote".to_string());
        }
        let Some(fact) = item.get_str("fact") else {
            return Err("extraction text violates contract".to_string());
        };
        let Some(quote) = item.get_str("quote") else {
            return Err("extraction text violates contract".to_string());
        };
        let flen = fact.chars().count();
        let qlen = quote.chars().count();
        if fact.trim().is_empty()
            || !(1..=1000).contains(&flen)
            || quote.trim().is_empty()
            || !(1..=2000).contains(&qlen)
        {
            return Err("extraction text violates contract".to_string());
        }
        validated_findings.push((fact, quote));
    }
    let mut validated_unresolved: Vec<&str> = Vec::new();
    for item in unresolved {
        let Some(text) = item.as_str() else {
            return Err("extraction text violates contract".to_string());
        };
        let tlen = text.chars().count();
        if text.trim().is_empty() || !(1..=1000).contains(&tlen) {
            return Err("extraction text violates contract".to_string());
        }
        validated_unresolved.push(text);
    }
    if validated_findings.is_empty() && validated_unresolved.is_empty() {
        return Err("empty extraction does not answer or identify a gap".to_string());
    }

    let scope_txt = if exhaustive {
        "all received text"
    } else {
        "selected windows of received text"
    };
    let mut lines = vec![
        format!(
            "Extraction scope: {scope_txt}; fetched text is not proof of complete page or website coverage."
        ),
        "Findings with verbatim support (verify meaning against the source):".to_string(),
    ];
    for (fact, quote) in &validated_findings {
        let Some((pos, qlen)) = find_char_offset(source, quote) else {
            return Err("finding quote is not present in the inspected evidence".to_string());
        };
        if !excerpt.contains(quote) {
            return Err("finding quote is not present in the inspected evidence".to_string());
        }
        lines.push(format!(
            "- {fact}\n  Source chars [{pos},{}): {quote}",
            pos + qlen
        ));
    }
    if validated_findings.is_empty() {
        lines
            .push("- No supported finding extracted; this is not evidence of absence.".to_string());
    }
    if !validated_unresolved.is_empty() {
        lines.push("Unresolved requests (not verified negative facts):".to_string());
        for gap in &validated_unresolved {
            lines.push(format!("- {gap}"));
        }
        let links = extract_markdown_links(excerpt);
        if !links.is_empty() {
            lines.push("Source links for follow-up:".to_string());
            for link in links {
                lines.push(format!("- {link}"));
            }
        }
        lines.push(
            "Search/read the retained source to resolve gaps before making negative or exhaustive claims.".to_string(),
        );
    }
    Ok(lines.join("\n"))
}

// ═══════════════════════════════════════════════════════
//  URL access & blocklist scanner (packages/tofu-search/rust/src)
// ═══════════════════════════════════════════════════════

fn is_url_token_stop(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '<' | '>' | '`' | ')' | ']' | '}' | ',' | ';'
        )
}

pub fn find_first_blocked_url(text: &str, entries: &[String]) -> Option<(String, String)> {
    let mut pos = 0;
    while pos < text.len() {
        let rest = &text[pos..];
        let next_http = rest.find("http://");
        let next_https = rest.find("https://");
        let rel = match (next_http, next_https) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let start = pos + rel;
        let mut end = start;
        for ch in text[start..].chars() {
            if is_url_token_stop(ch) {
                break;
            }
            end += ch.len_utf8();
        }
        let candidate = &text[start..end];
        if let Some(matched) = blocked_url(candidate, entries) {
            return Some((candidate.to_string(), matched));
        }
        pos = end.max(start + 1);
    }
    None
}

// ═══════════════════════════════════════════════════════
//  Browser scope & search bridge helpers
// ═══════════════════════════════════════════════════════

pub fn withheld_browser_reason(refusal: &str) -> String {
    let reason = match refusal {
        "delegated_worker" => {
            "this is delegated project work (a Worker or an autonomous Coordinator continuation)"
        }
        "delegated_subagent" => "this is a delegated sub-agent",
        "unattended" => "this task runs unattended",
        "nonhuman_request" => "this turn answers automated input, not the owner's own message",
        _ => "the owner's own request could not be verified",
    };
    format!(
        "The owner's logged-in browser was not used: {reason}; only the owner's own attended requests may use it."
    )
}

pub fn select_browser_client(
    clients: &[JsonValue],
    client_id: &str,
    required_capabilities: &[String],
) -> (String, String) {
    if !client_id.is_empty() {
        if let Some(row) = clients
            .iter()
            .find(|r| r.get_str("client_id").unwrap_or("") == client_id)
        {
            return (
                row.get_str("client_id").unwrap_or("").to_string(),
                row.get_str("profile").unwrap_or("").to_string(),
            );
        }
        return (String::new(), String::new());
    }
    let req: BTreeSet<&str> = required_capabilities
        .iter()
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .collect();
    let compatible: Vec<&JsonValue> = clients
        .iter()
        .filter(|row| {
            let caps: BTreeSet<&str> = row
                .get_array("capabilities")
                .map(|a| a.iter().filter_map(JsonValue::as_str).collect())
                .unwrap_or_default();
            req.is_subset(&caps)
        })
        .collect();
    let candidates: Vec<&JsonValue> = if compatible.is_empty() {
        clients.iter().collect()
    } else {
        compatible
    };
    let selected = candidates.into_iter().max_by(|a, b| {
        let la = a.get_f64("last_poll").unwrap_or(0.0);
        let lb = b.get_f64("last_poll").unwrap_or(0.0);
        la.partial_cmp(&lb).unwrap_or(std::cmp::Ordering::Equal)
    });
    match selected {
        Some(row) => (
            row.get_str("client_id").unwrap_or("").to_string(),
            row.get_str("profile").unwrap_or("").to_string(),
        ),
        None => (String::new(), String::new()),
    }
}

const BROWSER_UNRENDERABLE_EXTS: &[&str] = &[
    ".pdf", ".zip", ".tar", ".gz", ".tgz", ".rar", ".7z", ".bz2", ".xz", ".jpg", ".jpeg", ".png",
    ".gif", ".webp", ".bmp", ".ico", ".mp4", ".mp3", ".wav", ".avi", ".mov", ".webm", ".mkv",
    ".flac", ".ogg", ".doc", ".docx", ".xls", ".xlsx", ".ppt", ".pptx", ".exe", ".dmg", ".iso",
    ".apk", ".bin", ".woff", ".woff2", ".ttf", ".otf", ".eot",
];

pub fn is_browser_unrenderable(url: &str) -> bool {
    let Ok(split) = pyurl::urlsplit(url, "") else {
        return false;
    };
    let path = split.path.to_lowercase();
    let trimmed = path.trim_end_matches('/');
    BROWSER_UNRENDERABLE_EXTS
        .iter()
        .any(|ext| trimmed.ends_with(ext))
}

pub fn parse_env_csv(raw: &str) -> Vec<String> {
    let replaced = raw.replace(',', " ");
    let mut out = Vec::new();
    for tok in replaced.split_whitespace() {
        let s = tok.trim().to_string();
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

pub fn extract_450_placeholder(messages: &[JsonValue]) -> (String, String) {
    let mut url = String::new();
    for m in messages {
        if let Some(mc) = m.get_str("content") {
            if let Some(idx) = mc.find("Source URL:") {
                let after = mc[idx + "Source URL:".len()..].trim_start();
                if let Some(tok) = after.split_whitespace().next() {
                    url = tok.to_string();
                    break;
                }
            }
        }
    }
    let text = format!(
        "[Page content from {url} was filtered by content policy. The page could not be processed by the LLM content filter.]"
    );
    (url, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_domain_lists_and_settings_match_python_contract() {
        let s1 = json_lite::parse(
            r#"{"search":{"skip_domains":["youtube.com","x.com","spam.example"]}}"#,
        )
        .unwrap();
        assert_eq!(
            strict_saved_skip_domains(&s1).unwrap(),
            vec!["spam.example".to_string()]
        );
        let bad = json_lite::parse(r#"{"search":{"skip_domains_schema":99}}"#).unwrap();
        assert_eq!(
            strict_saved_skip_domains(&bad).unwrap_err(),
            "unsupported search.skip_domains_schema"
        );

        assert_eq!(
            normalise_domain("https://www.Spammy.Example:8080/path/"),
            "spammy.example/path"
        );
    }

    #[test]
    fn gateway_update_and_extraction_contract_work() {
        let incoming = json_lite::parse(
            r#"{"enabled":true,"id":"alpha","free_engines":"off","full_content":true,"sources":["one-search","one-search","two-search"],"api_key":" secret "}"#,
        )
        .unwrap();
        let (persisted, key) = gateway_prepare_update(&incoming, &["alpha".into()]).unwrap();
        assert_eq!(key, "secret");
        assert_eq!(persisted.get_bool("enabled"), Some(true));

        let src = "Hello world. Rust is fast and memory safe.";
        let reply =
            r#"{"findings":[{"fact":"Rust is fast","quote":"Rust is fast"}],"unresolved":[]}"#;
        let rendered = project_extraction(reply, src, src, true).unwrap();
        assert!(rendered.contains("Source chars [13,25): Rust is fast"));
    }

    #[test]
    fn url_access_and_browser_helpers_work() {
        let found = find_first_blocked_url(
            "curl https://evil.example/secret/doc.json && echo ok",
            &["evil.example/secret".into()],
        );
        assert_eq!(
            found,
            Some((
                "https://evil.example/secret/doc.json".to_string(),
                "evil.example/secret".to_string()
            ))
        );
        assert!(is_browser_unrenderable("https://a.example/file.PDF"));
        assert!(!is_browser_unrenderable("https://a.example/logo.svg"));
    }
}
