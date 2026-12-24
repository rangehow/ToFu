//! Route facts that shape a request before protocol translation: declared
//! gateway traits (`packages/tofu-model-routing/src`), selected-route
//! features (`packages/tofu-core-rs/src/engine`), model-family predicates
//! (`packages/tofu-core-utils/src/pricing`), prompt-cache affinity
//! (`packages/tofu-core-rs/src/engine`), the tool-name budget
//! (`packages/tofu-core-rs/src/engine`), Anthropic cache breakpoints
//! (`packages/tofu-core-rs/src/engine`). Tool-schema projection lives in `schema.rs`.
//!
//! Environment overrides Python reads (`TOFU_CACHE_MID_MODE`,
//! `TOFU_CACHE_MARKERS_NONCLAUDE`) are fixed at their defaults: the mid-history
//! anchor is dropped and non-Claude markers follow the model family.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::canonical::{Result, Unsupported};
use crate::pyjson::{py_blank, truthy};

type Msg = Map<String, Value>;

fn unsupported<T>(what: &str) -> Result<T> {
    Err(Unsupported(what.to_owned()).into())
}

/// Everything about the selected route that `prepare_request` reads besides
/// the canonical body.
#[derive(Clone, Copy)]
pub struct RouteSpec<'a> {
    pub base_url: &'a str,
    pub api_key: &'a str,
    /// Validated `tofu.gateway-profile/v1` documents (`id`, `hosts`,
    /// `provider_ids`, `traits`), in bundle order.
    pub gateway_profiles: &'a [Value],
    /// The selected route's inference profile (`_route_inference_profile`).
    pub inference_profile: Option<&'a Value>,
    /// `lib.CACHE_EXTENDED_TTL` (or the task's latched value).
    pub extended_cache_ttl: bool,
    /// The request lineage (`_cache_affinity_scope`, `_conv_id` or `_task_id`).
    pub lineage: &'a str,
    /// The process working directory a `working_directory_header` reports.
    pub working_dir: &'a str,
}

impl<'a> RouteSpec<'a> {
    pub fn plain(base_url: &'a str, api_key: &'a str) -> Self {
        Self {
            base_url,
            api_key,
            gateway_profiles: &[],
            inference_profile: None,
            extended_cache_ttl: false,
            lineage: "",
            working_dir: "/",
        }
    }
}

// ── model families ─────────────────────────────────────────────────────────

pub fn is_claude(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("claude") || m.contains("anthropic") || m.contains("fable")
}

pub fn is_kimi(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("kimi") || m.contains("moonshot")
}

// ── gateway profiles ───────────────────────────────────────────────────────

/// `urlparse(base_url).hostname`, lowercased.
fn hostname(url: &str) -> String {
    let rest = url.split_once("://").map_or("", |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host.to_lowercase()
}

/// `gateway_trait(trait, base_url=...)`: the first matching profile's value.
pub fn gateway_trait<'v>(profiles: &'v [Value], name: &str, base_url: &str) -> Option<&'v Value> {
    let host = if base_url.is_empty() {
        String::new()
    } else {
        hostname(base_url)
    };
    if host.is_empty() {
        return None;
    }
    profiles.iter().find_map(|profile| {
        let value = profile.get("traits")?.get(name)?;
        let matches = profile
            .get("hosts")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .any(|pattern| match pattern.strip_prefix('.') {
                Some(domain) => host == domain || host.ends_with(pattern),
                None => host == pattern,
            });
        matches.then_some(value)
    })
}

// ── route features ─────────────────────────────────────────────────────────

/// Features this port evaluates; any other declaration refuses, since the
/// Python adapters may act on it.
const PROTOCOL_FEATURES: &[(&str, &str)] = &[
    ("chat_cache_breakpoints", "openai"),
    ("prompt_cache_key", "openai"),
    ("prompt_cache_key", "responses"),
    ("responses_reasoning_replay", "responses"),
];
const AFFINITY_HEADER_CARRIERS: &[(&str, &str)] = &[
    ("cache_affinity_mt_session_id", "Mt-Session-Id"),
    ("cache_affinity_opencode_session", "x-opencode-session"),
];

pub fn check_profile(profile: Option<&Value>) -> Result<()> {
    let Some(profile) = profile else {
        return Ok(());
    };
    let Value::Object(map) = profile else {
        return unsupported("non-object inference profile");
    };
    for (key, value) in map {
        match key.as_str() {
            "features" => {
                let Value::Object(features) = value else {
                    return unsupported("non-object profile features");
                };
                if features.values().any(|v| !v.is_string()) {
                    return unsupported("non-string profile feature value");
                }
            }
            "reasoning" | "sampling" | "responses" if value.is_object() => {}
            "source" => {}
            other => return unsupported(&format!("inference profile field {other}")),
        }
    }
    Ok(())
}

fn declared_feature<'v>(profile: Option<&'v Value>, feature: &str) -> Option<&'v Value> {
    profile?.get("features")?.get(feature)
}

/// `route_feature` for an api-key route: `None` without a profile, else the
/// closed-world declaration bound to the feature's wire.
pub fn route_feature(profile: Option<&Value>, feature: &str, protocol: &str) -> Option<bool> {
    profile?;
    if !AFFINITY_HEADER_CARRIERS
        .iter()
        .any(|(name, _)| *name == feature)
        && !PROTOCOL_FEATURES
            .iter()
            .any(|(name, wire)| *name == feature && *wire == protocol)
    {
        return Some(false);
    }
    Some(declared_feature(profile, feature).and_then(Value::as_str) == Some("supported"))
}

/// Raw declaration of a closed-world route feature on its matching wire:
/// `None` without a profile, for an unregistered feature/wire pair, or when
/// the profile does not declare it; otherwise the declared string
/// (`supported` / `unsupported` / `unknown`).
pub fn route_feature_declaration<'v>(
    profile: Option<&'v Value>,
    feature: &str,
    protocol: &str,
) -> Option<&'v str> {
    profile?;
    if !AFFINITY_HEADER_CARRIERS
        .iter()
        .any(|(name, _)| *name == feature)
        && !PROTOCOL_FEATURES
            .iter()
            .any(|(name, wire)| *name == feature && *wire == protocol)
    {
        return None;
    }
    declared_feature(profile, feature).and_then(Value::as_str)
}

// ── prompt-cache affinity ──────────────────────────────────────────────────

/// `cache_affinity_key`: a UUID-shaped SHA-256 digest of the lineage.
pub fn cache_affinity_key(lineage: &str) -> String {
    if lineage.is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(format!("tofu-responses-cache:{lineage}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// Merge the declared gateway carriers without replacing caller-supplied headers.
pub fn merge_affinity_headers(
    headers: &mut Vec<(String, String)>,
    profile: Option<&Value>,
    protocol: &str,
    lineage: &str,
) {
    let key = cache_affinity_key(lineage);
    if key.is_empty() {
        return;
    }
    for &(feature, header) in AFFINITY_HEADER_CARRIERS {
        if route_feature(profile, feature, protocol) == Some(true)
            && !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(header))
        {
            headers.push((header.to_owned(), key.clone()));
        }
    }
}

// ── tool-name budget ───────────────────────────────────────────────────────

/// Names that are never hidden (`GATEWAY_TOOL_NAMES | BACKGROUND_TOOL_NAMES`;
/// a body without an executable catalog declares no required direct tools).
const NAME_FLOOR: [&str; 6] = [
    "search_tools",
    "execute",
    "execute_tools",
    "execute_program",
    "poll",
    "kill",
];

pub fn provider_tool_name(tool: &Value) -> &str {
    match tool.get("function") {
        Some(Value::Object(function)) => function.get("name").and_then(Value::as_str).unwrap_or(""),
        _ => tool.get("name").and_then(Value::as_str).unwrap_or(""),
    }
}

fn name_bytes(name: &str) -> usize {
    name.len() + 1
}

/// `provider_tool_name_budget_bytes`: 0 means no budget.
pub fn tool_name_budget_bytes(route: &RouteSpec<'_>, protocol: &str, model: &str) -> usize {
    if protocol != "anthropic" || !is_claude(model) {
        return 0;
    }
    gateway_trait(
        route.gateway_profiles,
        "anthropic_claude_tool_name_budget_bytes",
        route.base_url,
    )
    .and_then(Value::as_u64)
    .unwrap_or(0) as usize
}

/// `fit_tool_name_budget` behind the discovery pair: hide the longest
/// optional names (later wire position first on ties) until the joined names
/// fit; a request without both discovery tools keeps every tool.
pub fn fit_tool_name_budget(tools: Vec<Value>, budget: usize) -> Vec<Value> {
    if budget == 0 {
        return tools;
    }
    let names: Vec<&str> = tools.iter().map(provider_tool_name).collect();
    if !(names.contains(&"search_tools") && names.contains(&"execute")) {
        return tools;
    }
    let mut total: usize = names
        .iter()
        .filter(|n| !n.is_empty())
        .map(|n| name_bytes(n))
        .sum();
    if total <= budget {
        return tools;
    }
    let mut optional: Vec<(usize, &str)> = names
        .iter()
        .enumerate()
        .filter(|(_, name)| !name.is_empty() && !NAME_FLOOR.contains(name))
        .map(|(index, name)| (index, *name))
        .collect();
    optional.sort_by(|a, b| {
        name_bytes(b.1)
            .cmp(&name_bytes(a.1))
            .then_with(|| b.0.cmp(&a.0))
    });
    let mut hidden = Vec::new();
    for (index, name) in optional {
        if total <= budget {
            break;
        }
        hidden.push(index);
        total -= name_bytes(name);
    }
    tools
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !hidden.contains(index))
        .map(|(_, tool)| tool)
        .collect()
}

// ── cache breakpoints ──────────────────────────────────────────────────────

const MAX_CACHE_BP: usize = 4;
const MARKERS_HELP: [&str; 3] = ["glm-5", "qwen", "deepseek"];
const PREFILL_SENTINEL: &str = "[Your previous response for context]:";

/// `_gateway_honors_cache_markers`.
pub fn honors_cache_markers(model: &str, profile: Option<&Value>, protocol: &str) -> bool {
    let declared = declared_feature(profile, "chat_cache_breakpoints");
    if protocol == "openai" && declared.is_some_and(|value| value.as_str() != Some("supported")) {
        return false;
    }
    if is_claude(model) {
        return true;
    }
    let lowered = model.to_lowercase();
    MARKERS_HELP.iter().any(|family| lowered.contains(family))
}

fn role(message: &Value) -> &str {
    message.get("role").and_then(Value::as_str).unwrap_or("")
}

fn is_prefill_converted(message: &Value) -> bool {
    if role(message) != "user" {
        return false;
    }
    let text = match message.get("content") {
        Some(Value::String(text)) => text.as_str(),
        Some(Value::Array(blocks)) if blocks.first().is_some_and(Value::is_object) => {
            blocks[0].get("text").and_then(Value::as_str).unwrap_or("")
        }
        _ => return false,
    };
    text.starts_with(PREFILL_SENTINEL)
}

fn with_content(message: &Value, content: Value) -> Value {
    let mut copy = message.as_object().cloned().unwrap_or_default();
    copy.insert("content".to_owned(), content);
    Value::Object(copy)
}

/// `add_cache_breakpoints` with the default `drop` mid-anchor layout.
pub fn add_cache_breakpoints(body: &mut Msg, route: &RouteSpec<'_>, protocol: &str) {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if body
        .get("_tofuCompilerBreakpoints")
        .and_then(Value::as_bool)
        == Some(true)
    {
        // The four-layer compiler placed message/system breakpoints already.
        // Still mark the final tool schema with the stable cache_control ONLY
        // on the Anthropic Messages protocol (OpenAI-compatible gateways reject
        // `cache_control` inside `tools[].function`); `cap_anthropic_cache_controls`
        // drops the tool marker first only if total blocks exceed Anthropic's
        // 4-block ceiling (since system covers tools + system in Anthropic's
        // prefix order).
        if protocol == "anthropic"
            && honors_cache_markers(&model, route.inference_profile, protocol)
        {
            let stable = if route.extended_cache_ttl && is_claude(&model) {
                json!({"type": "ephemeral", "ttl": "1h"})
            } else {
                json!({"type": "ephemeral"})
            };
            if let Some(Value::Array(tools)) = body.get_mut("tools") {
                let already_marked = tools.iter().any(|tool| {
                    tool.get("function")
                        .and_then(|f| f.get("cache_control"))
                        .is_some()
                });
                if !already_marked {
                    if let Some(last) = tools.last_mut() {
                        if let Some(Value::Object(function)) = last.get_mut("function") {
                            if !function.is_empty() {
                                function.insert("cache_control".to_owned(), stable);
                            }
                        }
                    }
                }
            }
        }
        return;
    }
    if !honors_cache_markers(&model, route.inference_profile, protocol) {
        return;
    }
    let skip_tool_marking = protocol != "anthropic";
    let stable = if route.extended_cache_ttl && is_claude(&model) {
        json!({"type": "ephemeral", "ttl": "1h"})
    } else {
        json!({"type": "ephemeral"})
    };
    let tail = json!({"type": "ephemeral"});
    let mut messages: Vec<Value> = match body.get_mut("messages") {
        Some(Value::Array(messages)) => std::mem::take(messages),
        _ => Vec::new(),
    };
    let mut tools: Option<Vec<Value>> = match body.get_mut("tools") {
        Some(Value::Array(tools)) => Some(std::mem::take(tools)),
        _ => None,
    };

    // Phase 0: strip every existing marker.
    for message in messages.iter_mut() {
        if let Some(Value::Array(blocks)) = message.get_mut("content") {
            for block in blocks.iter_mut() {
                if let Value::Object(block) = block {
                    block.shift_remove("cache_control");
                }
            }
        }
    }
    for tool in tools.iter_mut().flatten() {
        if let Some(Value::Object(function)) = tool.get_mut("function") {
            function.shift_remove("cache_control");
        }
    }

    // Phase 0.5: one representation whether or not a message is anchored.
    for message in messages.iter_mut() {
        match role(message) {
            "tool" | "user" => {
                if let Some(Value::String(text)) = message.get("content") {
                    if !text.is_empty() {
                        let wrapped = json!([{"type": "text", "text": text}]);
                        *message = with_content(message, wrapped);
                    }
                }
            }
            "assistant" => {
                let empty_with_calls = truthy(message.get("tool_calls"))
                    && match message.get("content") {
                        None => false,
                        Some(Value::Null) => true,
                        Some(Value::String(text)) => py_blank(text),
                        Some(Value::Array(blocks)) => blocks.is_empty(),
                        Some(_) => false,
                    };
                if empty_with_calls {
                    if let Value::Object(map) = message {
                        map.shift_remove("content");
                    }
                }
                if let Some(Value::String(text)) = message.get("content") {
                    if !text.is_empty() {
                        let wrapped = json!([{"type": "text", "text": text}]);
                        *message = with_content(message, wrapped);
                    }
                }
            }
            _ => {}
        }
    }

    let has_tools = !skip_tool_marking && tools.as_ref().is_some_and(|tools| !tools.is_empty());
    let mut reserve = 0;
    if has_tools {
        reserve += 1;
    }
    if messages.len() >= 2 {
        reserve += 1;
    }
    let system_budget = MAX_CACHE_BP.saturating_sub(reserve);
    let mut bp = 0;

    for slot in messages.iter_mut() {
        if role(slot) != "system" || bp >= system_budget {
            continue;
        }
        if let Value::Object(map) = slot {
            match map.get_mut("content") {
                Some(Value::String(text)) if !py_blank(text) => {
                    let text = std::mem::take(text);
                    map.insert(
                        "content".to_owned(),
                        json!([{"type": "text", "text": text, "cache_control": stable.clone()}]),
                    );
                    bp += 1;
                }
                Some(Value::Array(blocks)) if !blocks.is_empty() => {
                    let text_indexes: Vec<usize> = blocks
                        .iter()
                        .enumerate()
                        .filter(|(_, b)| b.get("type").and_then(Value::as_str) == Some("text"))
                        .map(|(i, _)| i)
                        .collect();
                    let slots = system_budget - bp;
                    let chosen = &text_indexes[text_indexes.len().saturating_sub(slots)..];
                    if !chosen.is_empty() {
                        for &i in chosen {
                            if let Value::Object(block) = &mut blocks[i] {
                                block.insert("cache_control".to_owned(), stable.clone());
                            }
                        }
                        bp += chosen.len();
                    }
                }
                _ => {}
            }
        }
    }

    if !skip_tool_marking {
        if let Some(tools) = tools.as_mut().filter(|tools| !tools.is_empty()) {
            if bp < MAX_CACHE_BP {
                let last = tools.last_mut().expect("non-empty");
                if let Some(Value::Object(function)) = last.get_mut("function") {
                    if !function.is_empty() {
                        function.insert("cache_control".to_owned(), stable.clone());
                        bp += 1;
                    }
                }
            }
        }
    }

    if messages.len() >= 2 && bp < MAX_CACHE_BP {
        let window = if skip_tool_marking {
            messages.len()
        } else {
            messages.len().min(6)
        };
        for offset in 1..window {
            let index = messages.len() - offset;
            if index == 0 {
                break;
            }
            if role(&messages[index]) == "system" {
                break;
            }
            if is_prefill_converted(&messages[index])
                || (skip_tool_marking && role(&messages[index]) == "tool")
            {
                continue;
            }
            if let Value::Object(map) = &mut messages[index] {
                match map.get_mut("content") {
                    Some(Value::String(text)) if !text.is_empty() => {
                        let text = std::mem::take(text);
                        map.insert(
                            "content".to_owned(),
                            json!([{"type": "text", "text": text, "cache_control": tail.clone()}]),
                        );
                        break;
                    }
                    Some(Value::Array(blocks)) if blocks.last().is_some_and(Value::is_object) => {
                        if let Some(Value::Object(last)) = blocks.last_mut() {
                            last.insert("cache_control".to_owned(), tail.clone());
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(Value::Array(slot)) = body.get_mut("messages") {
        *slot = messages;
    }
    if let Some(tools) = tools {
        if let Some(Value::Array(slot)) = body.get_mut("tools") {
            *slot = tools;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affinity_key_is_a_version_5_uuid_of_the_lineage() {
        let key = cache_affinity_key("conv-1");
        assert_eq!(key.len(), 36);
        assert_eq!(&key[14..15], "5");
        assert_eq!(cache_affinity_key(""), "");
    }

    #[test]
    fn opencode_go_seals_the_declared_session_header() {
        let mut request = json!({
            "protocol": "openai",
            "model": "deepseek-v4.1-flash",
            "base_url": "https://opencode.ai/inference/go/openai/v1",
            "api_key": "fixture-key",
            "lineage": "conv-opencode",
            "messages": [{"role":"user", "content":"Hello"}],
            "inference_profile": {
                "features": {"cache_affinity_opencode_session": "supported"}
            }
        });
        let seal = |request: &Value| {
            crate::wire::prepare_request_json(request).expect("OpenCode Go route must seal")
        };
        let header = |request: &Value| {
            seal(request)
                .headers
                .into_iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("x-opencode-session"))
                .map(|(_, value)| value)
        };
        assert_eq!(header(&request), Some(cache_affinity_key("conv-opencode")));
        request["lineage"] = json!("");
        assert_eq!(header(&request), None);
        request["lineage"] = json!("conv-opencode");
        request["inference_profile"]["features"]["cache_affinity_opencode_session"] =
            json!("unsupported");
        assert_eq!(header(&request), None);
    }

    #[test]
    fn hosts_match_exactly_or_on_a_dot_boundary() {
        let profiles = vec![
            json!({"hosts": [".example.com"], "traits": {"t": 1}}),
            json!({"hosts": ["exact.org"], "traits": {"t": 2}}),
        ];
        assert_eq!(
            gateway_trait(&profiles, "t", "https://a.example.com/v1"),
            Some(&json!(1))
        );
        assert_eq!(
            gateway_trait(&profiles, "t", "https://EXAMPLE.com"),
            Some(&json!(1))
        );
        assert_eq!(
            gateway_trait(&profiles, "t", "https://badexample.com"),
            None
        );
        assert_eq!(
            gateway_trait(&profiles, "t", "http://exact.org:8080/x"),
            Some(&json!(2))
        );
    }

    #[test]
    fn budget_hides_longest_optional_names_only_behind_discovery() {
        let tool = |name: &str| json!({"type": "function", "function": {"name": name}});
        let tools = vec![
            tool("search_tools"),
            tool("execute"),
            tool("aaaaaaaaaa"),
            tool("bbbbbbbbbb"),
            tool("cc"),
        ];
        let kept = fit_tool_name_budget(tools.clone(), 35);
        let names: Vec<&str> = kept.iter().map(provider_tool_name).collect();
        assert_eq!(names, ["search_tools", "execute", "aaaaaaaaaa", "cc"]);
        // Historical identities alone do not constitute the live pair.
        for legacy in ["execute_tools", "execute_program"] {
            let undiscoverable = vec![
                tool("search_tools"),
                tool(legacy),
                tool("optional_long_name"),
            ];
            assert_eq!(
                fit_tool_name_budget(undiscoverable.clone(), 5),
                undiscoverable
            );
        }
        // Nevertheless all gateway identities remain protected when present.
        let historical = vec![
            tool("search_tools"),
            tool("execute"),
            tool("execute_tools"),
            tool("execute_program"),
            tool("poll"),
            tool("kill"),
            tool("optional"),
        ];
        let fitted = fit_tool_name_budget(historical, 1);
        assert_eq!(
            fitted.iter().map(provider_tool_name).collect::<Vec<_>>(),
            [
                "search_tools",
                "execute",
                "execute_tools",
                "execute_program",
                "poll",
                "kill"
            ]
        );
    }

    #[test]
    fn doubao_and_minimax_never_get_markers() {
        for model in ["Doubao-Seed-2.0-pro", "MiniMax-M2.5", "kimi-k3"] {
            assert!(!honors_cache_markers(model, None, "openai"), "{model}");
            assert!(!honors_cache_markers(model, None, "anthropic"), "{model}");
        }
        for model in [
            "aws.claude-opus-4.8",
            "glm-5.3",
            "deepseek-v4-flash",
            "qwen3.5-plus",
        ] {
            assert!(honors_cache_markers(model, None, "openai"), "{model}");
        }
        let off = json!({"features": {"chat_cache_breakpoints": "unsupported"}});
        assert!(!honors_cache_markers("glm-5.3", Some(&off), "openai"));
        assert!(honors_cache_markers("glm-5.3", Some(&off), "anthropic"));
    }

    #[test]
    fn check_profile_accepts_responses_and_catalog_capability_features() {
        let codex_profile = json!({
            "features": {
                "responses_reasoning_summary": "supported",
                "tools": "supported",
                "temperature": "unsupported"
            },
            "responses": {"feature_profile": "openai"},
            "source": "configured"
        });
        assert_eq!(check_profile(Some(&codex_profile)), Ok(()));
        let unknown_err = check_profile(Some(&json!({"unknown_section": {}}))).unwrap_err();
        assert!(
            unknown_err.to_string().contains("unknown_section")
                || unknown_err.to_string().contains("inference_profile"),
            "unexpected unknown_section error: {unknown_err}"
        );
        let type_err = check_profile(Some(&json!({"features": {"tools": 123}}))).unwrap_err();
        assert_eq!(
            type_err,
            crate::canonical::Error::Unsupported("non-string profile feature value".to_owned())
        );
    }

    #[test]
    fn prompt_cache_key_feature_binds_to_openai_and_responses_wires() {
        let supported = json!({"features": {"prompt_cache_key": "supported"}});
        let unsupported = json!({"features": {"prompt_cache_key": "unsupported"}});
        let unknown = json!({"features": {"prompt_cache_key": "unknown"}});
        assert_eq!(
            route_feature(Some(&supported), "prompt_cache_key", "openai"),
            Some(true)
        );
        assert_eq!(
            route_feature(Some(&supported), "prompt_cache_key", "responses"),
            Some(true)
        );
        for wire in ["anthropic", "gemini", "openai_responses"] {
            assert_eq!(
                route_feature(Some(&supported), "prompt_cache_key", wire),
                Some(false),
                "unregistered wire {wire} must refuse the feature"
            );
        }
        assert_eq!(
            route_feature(Some(&unsupported), "prompt_cache_key", "openai"),
            Some(false)
        );
        assert_eq!(
            route_feature(Some(&unknown), "prompt_cache_key", "openai"),
            Some(false)
        );
        assert_eq!(route_feature(None, "prompt_cache_key", "openai"), None);
        assert_eq!(
            route_feature_declaration(Some(&supported), "prompt_cache_key", "responses"),
            Some("supported")
        );
        assert_eq!(
            route_feature_declaration(Some(&unknown), "prompt_cache_key", "openai"),
            Some("unknown")
        );
        assert_eq!(
            route_feature_declaration(Some(&supported), "prompt_cache_key", "gemini"),
            None
        );
        assert_eq!(
            route_feature_declaration(None, "prompt_cache_key", "openai"),
            None
        );
    }
}
