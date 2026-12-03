//! Pure-Rust Anthropic prompt-caching breakpoint planner.
//!
//! Computes exact strip / normalize / mark operations over compact message and
//! tool metadata so Python callers can preserve settled-row object identity
//! while Rust owns all cache policy, lookback arithmetic, and placement rules.

use serde_json::{json, Value};

pub const CACHE_FIX_GEN: usize = 10;
pub const CACHE_MARKERS_HELP: &[&str] = &["glm-5", "qwen", "deepseek"];
pub const MAX_CACHE_BP: usize = 4;
pub const TAIL_RESERVED_BP: usize = 1;
pub const TOOL_RESERVED_BP: usize = 1;
pub const MID_RESERVED_BP: usize = 1;
pub const MID_LOOKBACK: usize = 20;
pub const MID_STEP: usize = 8;
pub const MID_TRAIL: usize = 4;

pub fn mid_placement_mode(raw_env: &str) -> &'static str {
    let raw = raw_env.trim().to_ascii_lowercase();
    if raw == "current" {
        "current"
    } else {
        "drop"
    }
}

pub fn is_prefill_converted(msg: &Value, sentinel: &str) -> bool {
    let Some(obj) = msg.as_object() else {
        return false;
    };
    if obj.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let text = match obj.get("content") {
        Some(Value::String(s)) => s.as_str(),
        Some(Value::Array(arr)) => arr
            .first()
            .and_then(Value::as_object)
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        _ => return false,
    };
    text.starts_with(sentinel)
}

pub fn gateway_honors_cache_markers(
    model: &str,
    model_is_claude: bool,
    inference_profile: Option<&Value>,
    protocol: &str,
    nonclaude_env: &str,
) -> bool {
    let declared = inference_profile
        .and_then(Value::as_object)
        .and_then(|p| p.get("features"))
        .and_then(Value::as_object)
        .and_then(|f| f.get("chat_cache_breakpoints"));
    if protocol == "openai" {
        if let Some(d) = declared {
            if !d.is_null() && d.as_str() != Some("supported") {
                return false;
            }
        }
    }
    if model_is_claude {
        return true;
    }
    let enabled = nonclaude_env.trim().to_ascii_lowercase();
    if matches!(enabled.as_str(), "0" | "false" | "no" | "off" | "") {
        return false;
    }
    let lowered = model.to_ascii_lowercase();
    CACHE_MARKERS_HELP.iter().any(|k| lowered.contains(k))
}

#[derive(Clone, Debug)]
pub struct MsgMeta {
    pub role: String,
    pub has_content_key: bool,
    pub content_is_none: bool,
    pub content_is_str: bool,
    pub str_non_empty: bool,
    pub str_non_ws: bool,
    pub content_is_list: bool,
    pub list_non_empty: bool,
    pub list_has_cc: bool,
    pub list_text_indices: Vec<usize>,
    pub list_last_is_dict: bool,
    pub has_tool_calls: bool,
    pub is_prefill: bool,
}

impl MsgMeta {
    pub fn from_value(v: &Value) -> Self {
        let obj = v.as_object();
        let get_str = |k: &str| {
            obj.and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let get_bool = |k: &str| {
            obj.and_then(|m| m.get(k))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let list_text_indices = obj
            .and_then(|m| m.get("list_text_indices"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_u64().map(|u| u as usize))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            role: get_str("role"),
            has_content_key: get_bool("has_content_key"),
            content_is_none: get_bool("content_is_none"),
            content_is_str: get_bool("content_is_str"),
            str_non_empty: get_bool("str_non_empty"),
            str_non_ws: get_bool("str_non_ws"),
            content_is_list: get_bool("content_is_list"),
            list_non_empty: get_bool("list_non_empty"),
            list_has_cc: get_bool("list_has_cc"),
            list_text_indices,
            list_last_is_dict: get_bool("list_last_is_dict"),
            has_tool_calls: get_bool("has_tool_calls"),
            is_prefill: get_bool("is_prefill"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ToolMeta {
    pub is_dict: bool,
    pub has_fn_dict: bool,
    pub fn_truthy: bool,
    pub fn_has_cc: bool,
}

impl ToolMeta {
    pub fn from_value(v: &Value) -> Self {
        let obj = v.as_object();
        let get_bool = |k: &str| {
            obj.and_then(|m| m.get(k))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        Self {
            is_dict: get_bool("is_dict"),
            has_fn_dict: get_bool("has_fn_dict"),
            fn_truthy: get_bool("fn_truthy"),
            fn_has_cc: get_bool("fn_has_cc"),
        }
    }
}

/// Plan every strip / normalize / breakpoint operation for `add_cache_breakpoints`.
pub fn plan_cache_breakpoints(
    mut msgs: Vec<MsgMeta>,
    tools: &[ToolMeta],
    api_protocol: &str,
    mid_mode_raw: &str,
) -> Value {
    let skip_tool_marking = api_protocol != "anthropic";
    let tools_non_empty = !tools.is_empty();

    // Phase 0: Strip existing cache_control
    let any_marker = msgs.iter().any(|m| m.content_is_list && m.list_has_cc)
        || tools
            .iter()
            .any(|t| t.is_dict && t.has_fn_dict && t.fn_has_cc);
    let mut strip_msg_indices: Vec<usize> = Vec::new();
    let mut strip_tool_indices: Vec<usize> = Vec::new();
    if any_marker {
        for (i, m) in msgs.iter_mut().enumerate() {
            if m.content_is_list && m.list_has_cc {
                strip_msg_indices.push(i);
                m.list_has_cc = false;
            }
        }
        for (i, t) in tools.iter().enumerate() {
            if t.is_dict && t.fn_truthy && t.fn_has_cc {
                strip_tool_indices.push(i);
            }
        }
    }

    // Phase 0.5: Representation invariance (omit empty assistant+tool_calls content;
    // wrap non-empty str content for tool/user/assistant).
    let needs_normalize = msgs.iter().any(|m| {
        if matches!(m.role.as_str(), "tool" | "user" | "assistant") {
            if m.content_is_str && m.str_non_empty {
                return true;
            }
            if m.role == "assistant"
                && m.has_tool_calls
                && m.has_content_key
                && (m.content_is_none
                    || (m.content_is_str && !m.str_non_ws)
                    || (m.content_is_list && !m.list_non_empty))
            {
                return true;
            }
        }
        false
    });

    let mut omit_content_indices: Vec<usize> = Vec::new();
    let mut wrap_indices: Vec<usize> = Vec::new();
    if needs_normalize {
        for (i, m) in msgs.iter_mut().enumerate() {
            match m.role.as_str() {
                "tool" | "user" => {
                    if m.content_is_str && m.str_non_empty {
                        wrap_indices.push(i);
                        m.content_is_str = false;
                        m.str_non_empty = false;
                        m.str_non_ws = false;
                        m.content_is_list = true;
                        m.list_non_empty = true;
                        m.list_text_indices = vec![0];
                        m.list_last_is_dict = true;
                    }
                }
                "assistant" => {
                    if m.has_tool_calls
                        && m.has_content_key
                        && (m.content_is_none
                            || (m.content_is_str && !m.str_non_ws)
                            || (m.content_is_list && !m.list_non_empty))
                    {
                        omit_content_indices.push(i);
                        m.has_content_key = false;
                        m.content_is_none = true;
                        m.content_is_str = false;
                        m.str_non_empty = false;
                        m.str_non_ws = false;
                        m.content_is_list = false;
                        m.list_non_empty = false;
                        m.list_text_indices.clear();
                        m.list_last_is_dict = false;
                    }
                    if m.content_is_str && m.str_non_empty {
                        wrap_indices.push(i);
                        m.content_is_str = false;
                        m.str_non_empty = false;
                        m.str_non_ws = false;
                        m.content_is_list = true;
                        m.list_non_empty = true;
                        m.list_text_indices = vec![0];
                        m.list_last_is_dict = true;
                    }
                }
                _ => {}
            }
        }
    }

    let mut bp: usize = 0;
    let n_msgs = msgs.len();
    let nonsys_msgs = msgs.iter().filter(|m| m.role != "system").count();
    let n_sys = n_msgs - nonsys_msgs;
    let head_floor = n_sys + 1;
    let mid_target: isize = (n_msgs as isize) - (MID_TRAIL as isize);
    let mid_mode = mid_placement_mode(mid_mode_raw);
    let mid_armed = mid_mode != "drop" && mid_target >= (head_floor + MID_LOOKBACK) as isize;

    let mut reserve: usize = 0;
    if tools_non_empty {
        reserve += TOOL_RESERVED_BP;
    }
    if n_msgs >= 2 {
        reserve += TAIL_RESERVED_BP;
    }
    if mid_armed {
        reserve += MID_RESERVED_BP;
    }
    let system_bp_budget = MAX_CACHE_BP.saturating_sub(reserve);

    let mut mark_ops: Vec<Value> = Vec::new();

    // System phase
    for (i, m) in msgs.iter().enumerate() {
        if m.role != "system" || bp >= system_bp_budget {
            continue;
        }
        if m.content_is_str && m.str_non_ws {
            mark_ops.push(json!({
                "kind": "mark-text",
                "index": i,
                "stable": true,
            }));
            bp += 1;
        } else if m.content_is_list && m.list_non_empty {
            let slots = system_bp_budget - bp;
            if slots > 0 && !m.list_text_indices.is_empty() {
                let start = m.list_text_indices.len().saturating_sub(slots);
                let chosen = &m.list_text_indices[start..];
                if !chosen.is_empty() {
                    mark_ops.push(json!({
                        "kind": "mark-blocks",
                        "index": i,
                        "chosen": chosen,
                        "stable": true,
                    }));
                    bp += chosen.len();
                }
            }
        }
    }

    // Last tool definition
    let mut mark_last_tool = false;
    if tools_non_empty && bp < MAX_CACHE_BP {
        if let Some(last) = tools.last() {
            if last.fn_truthy {
                mark_last_tool = true;
                bp += 1;
            }
        }
    }

    // Mid-history stepping-stone
    let mut mid_not_placed_idx: Option<usize> = None;
    if mid_armed && bp < MAX_CACHE_BP {
        let snapped = (mid_target.div_euclid(MID_STEP as isize) * (MID_STEP as isize)) as usize;
        let mid_idx = head_floor.max(snapped);
        let mut placed_mid = false;
        let end = n_msgs.saturating_sub(3);
        for (i, m) in msgs.iter().enumerate().take(end).skip(mid_idx) {
            if m.role == "system" {
                continue;
            }
            if skip_tool_marking && m.role == "tool" {
                continue;
            }
            if m.is_prefill {
                continue;
            }
            if m.content_is_str && m.str_non_empty {
                mark_ops.push(json!({
                    "kind": "mark-text",
                    "index": i,
                    "stable": true,
                }));
                bp += 1;
                placed_mid = true;
                break;
            } else if m.content_is_list && m.list_non_empty && m.list_last_is_dict {
                mark_ops.push(json!({
                    "kind": "mark-last",
                    "index": i,
                    "stable": true,
                }));
                bp += 1;
                placed_mid = true;
                break;
            }
        }
        if !placed_mid {
            mid_not_placed_idx = Some(mid_idx);
        }
    }

    // Conversation tail (BP4)
    let mut bp4_not_placed = false;
    if n_msgs >= 2 && bp < MAX_CACHE_BP {
        let mut bp4_placed = false;
        let bp4_window = if skip_tool_marking {
            n_msgs
        } else {
            6.min(n_msgs)
        };
        for offset in 1..bp4_window {
            let idx = n_msgs - offset;
            if idx == 0 {
                break;
            }
            let m = &msgs[idx];
            if m.role == "system" {
                break;
            }
            if m.is_prefill {
                continue;
            }
            if skip_tool_marking && m.role == "tool" {
                continue;
            }
            if m.content_is_str && m.str_non_empty {
                mark_ops.push(json!({
                    "kind": "mark-text",
                    "index": idx,
                    "stable": false,
                }));
                bp += 1;
                bp4_placed = true;
                break;
            } else if m.content_is_list && m.list_non_empty && m.list_last_is_dict {
                mark_ops.push(json!({
                    "kind": "mark-last",
                    "index": idx,
                    "stable": false,
                }));
                bp += 1;
                bp4_placed = true;
                break;
            }
        }
        if !bp4_placed {
            bp4_not_placed = true;
        }
    }

    json!({
        "strip_msg_indices": strip_msg_indices,
        "strip_tool_indices": strip_tool_indices,
        "omit_content_indices": omit_content_indices,
        "wrap_indices": wrap_indices,
        "mark_ops": mark_ops,
        "mark_last_tool": mark_last_tool,
        "bp": bp,
        "mid_not_placed_idx": mid_not_placed_idx,
        "bp4_not_placed": bp4_not_placed,
    })
}

fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Derive `MsgMeta` directly from a raw message JSON value.
pub fn msg_meta_from_raw(msg: &Value, prefill_sentinel: &str) -> MsgMeta {
    let Some(obj) = msg.as_object() else {
        return MsgMeta {
            role: String::new(),
            has_content_key: false,
            content_is_none: true,
            content_is_str: false,
            str_non_empty: false,
            str_non_ws: false,
            content_is_list: false,
            list_non_empty: false,
            list_has_cc: false,
            list_text_indices: Vec::new(),
            list_last_is_dict: false,
            has_tool_calls: false,
            is_prefill: false,
        };
    };
    let role = obj
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let has_content_key = obj.contains_key("content");
    let content = obj.get("content");
    let content_is_none = matches!(content, None | Some(Value::Null));
    let content_is_str = matches!(content, Some(Value::String(_)));
    let str_non_empty = content
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let str_non_ws = content
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let content_is_list = matches!(content, Some(Value::Array(_)));
    let list_slice = content.and_then(Value::as_array);
    let list_non_empty = list_slice.is_some_and(|a| !a.is_empty());
    let mut list_has_cc = false;
    let mut list_text_indices = Vec::new();
    let mut list_last_is_dict = false;
    if let Some(arr) = list_slice {
        if !arr.is_empty() {
            list_last_is_dict = arr.last().is_some_and(Value::is_object);
            for (j, blk) in arr.iter().enumerate() {
                if let Some(bobj) = blk.as_object() {
                    if bobj.contains_key("cache_control") {
                        list_has_cc = true;
                    }
                    if bobj.get("type").and_then(Value::as_str) == Some("text") {
                        list_text_indices.push(j);
                    }
                }
            }
        }
    }
    let is_prefill = if role == "user" {
        if let Some(s) = content.and_then(Value::as_str) {
            s.starts_with(prefill_sentinel)
        } else if let Some(first_text) = list_slice
            .and_then(|a| a.first())
            .and_then(Value::as_object)
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str)
        {
            first_text.starts_with(prefill_sentinel)
        } else {
            false
        }
    } else {
        false
    };
    let has_tool_calls = obj.get("tool_calls").is_some_and(value_is_truthy);
    MsgMeta {
        role,
        has_content_key,
        content_is_none,
        content_is_str,
        str_non_empty,
        str_non_ws,
        content_is_list,
        list_non_empty,
        list_has_cc,
        list_text_indices,
        list_last_is_dict,
        has_tool_calls,
        is_prefill,
    }
}

/// Derive `ToolMeta` directly from a raw tool JSON value.
pub fn tool_meta_from_raw(tool: &Value) -> ToolMeta {
    let Some(obj) = tool.as_object() else {
        return ToolMeta {
            is_dict: false,
            has_fn_dict: false,
            fn_truthy: false,
            fn_has_cc: false,
        };
    };
    let fn_val = obj.get("function");
    let fn_obj = fn_val.and_then(Value::as_object);
    ToolMeta {
        is_dict: true,
        has_fn_dict: fn_obj.is_some(),
        fn_truthy: fn_val.is_some_and(value_is_truthy),
        fn_has_cc: fn_obj.is_some_and(|f| f.contains_key("cache_control")),
    }
}

/// End-to-end cache-breakpoint planning and application for unsettled messages/tools.
pub fn apply_unsettled(
    messages_in: &[Value],
    tools_in: Option<&[Value]>,
    api_protocol: &str,
    mid_mode_raw: &str,
    prefill_sentinel: &str,
    use_extended_ttl: bool,
) -> Value {
    let msg_metas: Vec<MsgMeta> = messages_in
        .iter()
        .map(|m| msg_meta_from_raw(m, prefill_sentinel))
        .collect();
    let tool_metas: Vec<ToolMeta> = tools_in
        .map(|ts| ts.iter().map(tool_meta_from_raw).collect())
        .unwrap_or_default();

    let plan = plan_cache_breakpoints(msg_metas, &tool_metas, api_protocol, mid_mode_raw);

    let cc_stable = if use_extended_ttl {
        json!({"type": "ephemeral", "ttl": "1h"})
    } else {
        json!({"type": "ephemeral"})
    };
    let cc_tail = json!({"type": "ephemeral"});

    let mut messages: Vec<Value> = messages_in.to_vec();
    let mut tools: Option<Vec<Value>> = tools_in.map(|ts| ts.to_vec());

    if let Some(indices) = plan.get("strip_msg_indices").and_then(Value::as_array) {
        for idx in indices
            .iter()
            .filter_map(|v| v.as_u64().map(|u| u as usize))
        {
            if let Some(Value::Object(obj)) = messages.get_mut(idx) {
                if let Some(Value::Array(blocks)) = obj.get_mut("content") {
                    for blk in blocks.iter_mut() {
                        if let Some(bobj) = blk.as_object_mut() {
                            bobj.remove("cache_control");
                        }
                    }
                }
            }
        }
    }

    if let Some(ref mut ts) = tools {
        if let Some(indices) = plan.get("strip_tool_indices").and_then(Value::as_array) {
            for idx in indices
                .iter()
                .filter_map(|v| v.as_u64().map(|u| u as usize))
            {
                if let Some(Value::Object(tobj)) = ts.get_mut(idx) {
                    if let Some(Value::Object(fobj)) = tobj.get_mut("function") {
                        fobj.remove("cache_control");
                    }
                }
            }
        }
    }

    if let Some(indices) = plan.get("omit_content_indices").and_then(Value::as_array) {
        for idx in indices
            .iter()
            .filter_map(|v| v.as_u64().map(|u| u as usize))
        {
            if let Some(Value::Object(obj)) = messages.get_mut(idx) {
                obj.remove("content");
            }
        }
    }

    if let Some(indices) = plan.get("wrap_indices").and_then(Value::as_array) {
        for idx in indices
            .iter()
            .filter_map(|v| v.as_u64().map(|u| u as usize))
        {
            if let Some(Value::Object(obj)) = messages.get_mut(idx) {
                if let Some(text) = obj
                    .get("content")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                {
                    obj.insert(
                        "content".to_owned(),
                        json!([{"type": "text", "text": text}]),
                    );
                }
            }
        }
    }

    if let Some(ops) = plan.get("mark_ops").and_then(Value::as_array) {
        for op in ops {
            let Some(op_obj) = op.as_object() else {
                continue;
            };
            let Some(idx) = op_obj
                .get("index")
                .and_then(Value::as_u64)
                .map(|u| u as usize)
            else {
                continue;
            };
            let stable = op_obj
                .get("stable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let marker = if stable { &cc_stable } else { &cc_tail };
            let kind = op_obj.get("kind").and_then(Value::as_str).unwrap_or("");
            let Some(Value::Object(msg_obj)) = messages.get_mut(idx) else {
                continue;
            };
            match kind {
                "mark-text" => {
                    if let Some(text) = msg_obj
                        .get("content")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                    {
                        msg_obj.insert(
                            "content".to_owned(),
                            json!([{"type": "text", "text": text, "cache_control": marker.clone()}]),
                        );
                    }
                }
                "mark-blocks" => {
                    if let (Some(chosen), Some(Value::Array(blocks))) = (
                        op_obj.get("chosen").and_then(Value::as_array),
                        msg_obj.get_mut("content"),
                    ) {
                        for bidx in chosen.iter().filter_map(|v| v.as_u64().map(|u| u as usize)) {
                            if let Some(Value::Object(bobj)) = blocks.get_mut(bidx) {
                                bobj.insert("cache_control".to_owned(), marker.clone());
                            }
                        }
                    }
                }
                "mark-last" => {
                    if let Some(Value::Array(blocks)) = msg_obj.get_mut("content") {
                        if let Some(Value::Object(last)) = blocks.last_mut() {
                            last.insert("cache_control".to_owned(), marker.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if plan.get("mark_last_tool").and_then(Value::as_bool) == Some(true) {
        if let Some(ref mut ts) = tools {
            if let Some(Value::Object(last_tool)) = ts.last_mut() {
                if let Some(Value::Object(fn_obj)) = last_tool.get_mut("function") {
                    if !fn_obj.is_empty() {
                        fn_obj.insert("cache_control".to_owned(), cc_stable);
                    }
                }
            }
        }
    }

    json!({
        "messages": messages,
        "tools": tools,
        "bp": plan.get("bp").cloned().unwrap_or(json!(0)),
        "mid_not_placed_idx": plan.get("mid_not_placed_idx").cloned().unwrap_or(Value::Null),
        "bp4_not_placed": plan.get("bp4_not_placed").cloned().unwrap_or(json!(false)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mid_placement_mode_rules() {
        assert_eq!(mid_placement_mode(""), "drop");
        assert_eq!(mid_placement_mode("drop"), "drop");
        assert_eq!(mid_placement_mode("current"), "current");
        assert_eq!(mid_placement_mode(" CURRENT "), "current");
        assert_eq!(mid_placement_mode("smooth"), "drop");
        assert_eq!(mid_placement_mode("cascade"), "drop");
        assert_eq!(mid_placement_mode("bogus"), "drop");
    }

    #[test]
    fn test_gateway_honors_cache_markers() {
        assert!(gateway_honors_cache_markers(
            "claude-opus-4-7",
            true,
            None,
            "anthropic",
            "1"
        ));
        assert!(!gateway_honors_cache_markers(
            "claude-opus-4-7",
            true,
            Some(&json!({"features": {"chat_cache_breakpoints": "unsupported"}})),
            "openai",
            "1"
        ));
        assert!(gateway_honors_cache_markers(
            "glm-5", false, None, "openai", "1"
        ));
        assert!(!gateway_honors_cache_markers(
            "glm-5", false, None, "openai", "0"
        ));
    }
}
