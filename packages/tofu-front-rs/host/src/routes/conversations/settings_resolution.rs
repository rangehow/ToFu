//! Conversation config and settings resolution handlers.

use super::*;

// ── 2-4. Config & Settings Resolution ─────────────────────────────────

fn canonicalise_model_id(val: Option<&Value>) -> String {
    let Some(s) = val.and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    match s {
        "qwen" | "low" => "qwen3.6-plus",
        "gemini" | "gemini_flash" => "gemini-3-flash-preview",
        "minimax" => "MiniMax-M2.7",
        "doubao" => "Doubao-Seed-2.0-pro",
        "opus" | "medium" | "high" | "xhigh" | "max" => "aws.claude-opus-4.7",
        "gpt-5.6-pro" => "gpt-5.6",
        other => other,
    }
    .to_owned()
}

fn extract_legacy_thinking_depth(val: Option<&Value>) -> Option<String> {
    match val.and_then(Value::as_str) {
        Some(d @ ("medium" | "high" | "xhigh" | "max")) => Some(d.to_owned()),
        _ => None,
    }
}

fn coerce_bool_opt(val: Option<&Value>, default: bool) -> bool {
    match val {
        None | Some(Value::Null) => default,
        Some(v) => json_val_truthy(Some(v)),
    }
}

pub(in crate::routes) fn normalize_tool_profile(raw: Option<&Value>) -> &'static str {
    let Some(s) = raw.and_then(Value::as_str) else {
        return "full";
    };
    match s.trim().to_ascii_lowercase().as_str() {
        "minimal" | "minimal_coding" | "minimal-coding" => "minimal",
        "coding" | "coding_with_search" | "coding-with-search" => "coding",
        _ => "full",
    }
}

fn normalize_external_runtime(raw: Option<&Value>) -> Option<Value> {
    let obj = raw?.as_object()?;
    let runtime = py_truthy_str(obj.get("runtime")).trim().to_owned();
    let subscription_raw = py_truthy_str(obj.get("subscription")).trim().to_owned();
    let sub_opt = (!subscription_raw.is_empty()).then_some(subscription_raw.as_str());
    let spec = tofu_agent_runtime::registry::resolve_pair(&runtime, sub_opt)?;
    let mut out = Map::new();
    out.insert("runtime".to_owned(), Value::String(spec.driver.to_owned()));
    out.insert(
        "subscription".to_owned(),
        Value::String(spec.subscription.to_owned()),
    );
    if let Some(exe) = obj
        .get("executable")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("executable".to_owned(), Value::String(exe.to_owned()));
    }
    Some(Value::Object(out))
}

pub(in crate::routes) fn normalize_model_ref(raw: Option<&Value>) -> Option<Map<String, Value>> {
    let obj = raw?.as_object()?;
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != ["creator_id", "model_id"] && keys != ["offering_id", "provider_id"] {
        return None;
    }
    let mut out = Map::new();
    for (k, v) in obj {
        let s = value_to_py_str(v).trim().to_owned();
        if s.is_empty() {
            return None;
        }
        out.insert(k.clone(), Value::String(s));
    }
    Some(out)
}

fn parse_active_flow(val: Option<&Value>) -> (String, String) {
    let Some(s) = val.and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return (String::new(), String::new());
    };
    if let Some(name) = s.strip_prefix("builtin:") {
        if name == "autopilot" {
            return ("autopilot".to_owned(), String::new());
        }
        return (String::new(), String::new());
    }
    (String::new(), s.to_owned())
}

fn remote_worktree_enabled() -> bool {
    std::env::var("TOFU_REMOTE_WORKTREE")
        .ok()
        .map(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn parse_remote_path(project_path: &str) -> Option<(String, String)> {
    let rest = project_path.strip_prefix("remote:")?;
    let (agent_id, root) = rest.split_once(':')?;
    let a = agent_id.trim();
    let r = root.trim();
    if a.is_empty() || r.is_empty() {
        None
    } else {
        Some((a.to_owned(), r.to_owned()))
    }
}

fn normalize_interaction_mode_runtime(mut out: Map<String, Value>) -> Map<String, Value> {
    out.remove("endpointMode");
    out.remove("endpointEnabled");
    if out.get("planMode") == Some(&Value::Bool(true)) {
        out.insert("humanGuidanceEnabled".to_owned(), Value::Bool(true));
        out.insert("autopilot".to_owned(), Value::Bool(false));
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("activeFlow".to_owned(), Value::String(String::new()));
        out.insert("autopilotEnabled".to_owned(), Value::Bool(false));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
        out.remove("flowDefinition");
        out.remove("flowBuiltin");
        out.remove("flowId");
        return out;
    }
    let flow_selected = out
        .get("activeFlow")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || json_val_truthy(out.get("flowDefinition"))
        || json_val_truthy(out.get("flowBuiltin"))
        || json_val_truthy(out.get("flowId"));
    if flow_selected {
        out.insert("autopilot".to_owned(), Value::Bool(false));
        out.insert("autopilotEnabled".to_owned(), Value::Bool(false));
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
    } else if out.get("autopilot") == Some(&Value::Bool(true))
        || out.get("autopilotEnabled") == Some(&Value::Bool(true))
    {
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
    } else if out.get("delegateMode") == Some(&Value::Bool(true)) {
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
    }
    out
}

fn normalize_interaction_mode_settings(mut out: Map<String, Value>) -> Map<String, Value> {
    out.remove("endpointEnabled");
    if out.get("planMode") == Some(&Value::Bool(true)) {
        out.insert("humanGuidanceEnabled".to_owned(), Value::Bool(true));
        out.insert("autopilotEnabled".to_owned(), Value::Bool(false));
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("activeFlow".to_owned(), Value::String(String::new()));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
        return out;
    }
    if out
        .get("activeFlow")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        out.insert("autopilotEnabled".to_owned(), Value::Bool(false));
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
    } else if out.get("autopilotEnabled") == Some(&Value::Bool(true)) {
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
        out.insert("delegateMode".to_owned(), Value::Bool(false));
    } else if out.get("delegateMode") == Some(&Value::Bool(true)) {
        out.insert("imageGenMode".to_owned(), Value::Bool(false));
    }
    out
}

pub(super) fn resolve_conv_config_map(
    conv: &Map<String, Value>,
    ov: &Map<String, Value>,
    defaults: &Map<String, Value>,
    is_active: bool,
) -> Map<String, Value> {
    fn first_defined<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
        match a {
            Some(v) if !v.is_null() => Some(v),
            _ => b,
        }
    }
    fn pick_val<'a>(
        is_active: bool,
        a: Option<&'a Value>,
        b: Option<&'a Value>,
    ) -> Option<&'a Value> {
        if is_active {
            a
        } else {
            b
        }
    }
    let server_model = defaults
        .get("serverModel")
        .filter(|v| json_val_truthy(Some(v)));
    let model_active_raw = first_defined(ov.get("model"), server_model);
    let model_inactive_raw = first_defined(conv.get("model"), server_model);
    let model_raw = pick_val(is_active, model_active_raw, model_inactive_raw);
    let mut model = canonicalise_model_id(model_raw);

    let mut model_ref = normalize_model_ref(pick_val(
        is_active,
        ov.get("modelRef"),
        conv.get("modelRef"),
    ));
    let mut preferred_provider_id = py_truthy_str(pick_val(
        is_active,
        ov.get("preferredProviderId"),
        conv.get("preferredProviderId"),
    ))
    .trim()
    .to_owned();
    let external_runtime = normalize_external_runtime(pick_val(
        is_active,
        ov.get("externalRuntime"),
        conv.get("externalRuntime"),
    ));
    // Delegated-worker runtime selection for project conversations; read by
    // the engine's delegate path from stored settings, echoed here so it
    // round-trips through settings resolution like externalRuntime.
    let worker_runtime = normalize_external_runtime(pick_val(
        is_active,
        ov.get("workerRuntime"),
        conv.get("workerRuntime"),
    ));
    if external_runtime.is_some() {
        model_ref = None;
        preferred_provider_id.clear();
    } else if let Some(reference_model) = model_ref
        .as_ref()
        .and_then(|reference| reference.get("model_id"))
    {
        // A routed `{creator_id, model_id}` reference binds the canonical
        // model name even when the stored/passed name was split from it.
        model = canonicalise_model_id(Some(reference_model));
    }

    let legacy_depth = extract_legacy_thinking_depth(model_raw);
    let thinking_depth: Value = if is_active {
        ov.get("thinkingDepth")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .or_else(|| legacy_depth.clone().map(Value::String))
            .unwrap_or(Value::Null)
    } else {
        conv.get("thinkingDepth")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .or_else(|| legacy_depth.clone().map(Value::String))
            .unwrap_or(Value::Null)
    };
    let thinking_enabled_default: Value = if json_val_truthy(Some(&thinking_depth)) {
        Value::Bool(!matches!(thinking_depth.as_str(), Some("off" | "default")))
    } else {
        defaults
            .get("thinkingEnabled")
            .cloned()
            .unwrap_or(Value::Null)
    };
    let thinking_enabled: Value = match pick_val(
        is_active,
        ov.get("thinkingEnabled"),
        conv.get("thinkingEnabled"),
    ) {
        Some(v) if !v.is_null() => Value::Bool(json_val_truthy(Some(v))),
        _ => thinking_enabled_default,
    };

    let max_tokens = ov
        .get("maxTokens")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            defaults
                .get("maxTokens")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .cloned()
        .unwrap_or_else(|| json!(128_000));
    let system_prompt = ov
        .get("systemPrompt")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            defaults
                .get("systemPrompt")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let system_prompt_mode = ov
        .get("systemPromptMode")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            defaults
                .get("systemPromptMode")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .cloned()
        .unwrap_or_else(|| Value::String("append".to_owned()));
    let system_prompt_blocks = ov
        .get("systemPromptBlocks")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            defaults
                .get("systemPromptBlocks")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .cloned()
        .unwrap_or_else(|| json!({}));
    let temperature = if ov.contains_key("temperature") {
        ov.get("temperature").cloned().unwrap_or(Value::Null)
    } else {
        defaults.get("temperature").cloned().unwrap_or(Value::Null)
    };
    let search_mode = if is_active {
        ov.get("searchMode").cloned().unwrap_or(Value::Null)
    } else {
        conv.get("searchMode")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::String("multi".to_owned()))
    };
    let project_path_val = if is_active {
        if let Some(v) = ov.get("projectPath") {
            v.clone()
        } else {
            conv.get("projectPath")
                .filter(|v| json_val_truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()))
        }
    } else {
        conv.get("projectPath")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()))
    };
    let project_paths = if is_active {
        ov.get("projectPaths")
            .or_else(|| conv.get("projectPaths"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        conv.get("projectPaths")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let read_only_paths = if is_active {
        ov.get("readOnlyPaths")
            .or_else(|| conv.get("readOnlyPaths"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        conv.get("readOnlyPaths")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };

    let auto_apply = if is_active {
        coerce_bool_opt(
            ov.get("autoApply"),
            coerce_bool_opt(conv.get("autoApply"), true),
        )
    } else {
        coerce_bool_opt(conv.get("autoApply"), true)
    };
    let browser_enabled = if is_active {
        coerce_bool_opt(ov.get("browserEnabled"), true)
    } else {
        coerce_bool_opt(conv.get("browserEnabled"), false)
    };
    let auto_translate = if conv.get("autoTranslate").is_some_and(|v| !v.is_null()) {
        coerce_bool_opt(
            conv.get("autoTranslate"),
            coerce_bool_opt(ov.get("autoTranslate"), false),
        )
    } else {
        coerce_bool_opt(ov.get("autoTranslate"), false)
    };
    let lang_correction = coerce_bool_opt(
        ov.get("langCorrectionEnabled"),
        if conv
            .get("langCorrectionEnabled")
            .is_some_and(|v| !v.is_null())
        {
            coerce_bool_opt(conv.get("langCorrectionEnabled"), true)
        } else {
            true
        },
    );
    let ui_lang = pick_val(is_active, ov.get("uiLang"), conv.get("uiLang"))
        .filter(|v| json_val_truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    let active_flow_raw = pick_val(is_active, ov.get("activeFlow"), conv.get("activeFlow"));
    let (flow_builtin, flow_id) = parse_active_flow(active_flow_raw);
    let active_flow = active_flow_raw
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let plan_mode = if is_active {
        coerce_bool_opt(
            ov.get("planMode"),
            coerce_bool_opt(conv.get("planMode"), false),
        )
    } else {
        coerce_bool_opt(conv.get("planMode"), false)
    };
    let delegate_mode = if is_active {
        coerce_bool_opt(
            ov.get("delegateMode"),
            coerce_bool_opt(conv.get("delegateMode"), false),
        )
    } else {
        coerce_bool_opt(conv.get("delegateMode"), false)
    };

    let mut out = Map::new();
    out.insert("maxTokens".to_owned(), max_tokens);
    out.insert("thinkingEnabled".to_owned(), thinking_enabled);
    out.insert("model".to_owned(), Value::String(model.clone()));
    out.insert("preset".to_owned(), Value::String(model));
    out.insert(
        "modelRef".to_owned(),
        model_ref.map(Value::Object).unwrap_or(Value::Null),
    );
    out.insert(
        "preferredProviderId".to_owned(),
        Value::String(preferred_provider_id.clone()),
    );
    out.insert(
        "externalRuntime".to_owned(),
        external_runtime.clone().unwrap_or(Value::Null),
    );
    out.insert(
        "workerRuntime".to_owned(),
        worker_runtime.unwrap_or(Value::Null),
    );
    let disabled_tools: Vec<Value> = pick_val(
        is_active,
        ov.get("disabledTools"),
        conv.get("disabledTools"),
    )
    .and_then(Value::as_array)
    .map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_owned()))
            .collect()
    })
    .unwrap_or_default();
    out.insert("disabledTools".to_owned(), Value::Array(disabled_tools));
    let tool_profile = normalize_tool_profile(if is_active {
        ov.get("toolProfile")
            .filter(|v| !v.is_null())
            .or_else(|| conv.get("toolProfile"))
    } else {
        conv.get("toolProfile")
    });
    out.insert(
        "toolProfile".to_owned(),
        Value::String(tool_profile.to_owned()),
    );
    out.insert(
        "routing".to_owned(),
        if !preferred_provider_id.is_empty() {
            json!({"preferred_provider_id": preferred_provider_id})
        } else {
            json!({})
        },
    );
    out.insert("systemPrompt".to_owned(), system_prompt);
    out.insert("systemPromptMode".to_owned(), system_prompt_mode);
    out.insert("systemPromptBlocks".to_owned(), system_prompt_blocks);
    out.insert("thinkingDepth".to_owned(), thinking_depth);
    out.insert("temperature".to_owned(), temperature);
    out.insert("searchMode".to_owned(), search_mode);
    out.insert(
        "fetchEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("fetchEnabled"), true)
        } else {
            coerce_bool_opt(conv.get("fetchEnabled"), false)
        }),
    );
    let has_workspace_root = json_val_truthy(Some(&project_path_val))
        || project_paths
            .iter()
            .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()));
    out.insert(
        "codeExecEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("codeExecEnabled"), has_workspace_root)
        } else {
            coerce_bool_opt(conv.get("codeExecEnabled"), has_workspace_root)
        }),
    );
    out.insert(
        "memoryEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("memoryEnabled"), true)
        } else if conv.get("memoryEnabled").is_some_and(|v| !v.is_null()) {
            coerce_bool_opt(conv.get("memoryEnabled"), true)
        } else {
            true
        }),
    );
    out.insert(
        "schedulerEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("schedulerEnabled"), false)
        } else {
            coerce_bool_opt(conv.get("schedulerEnabled"), false)
        }),
    );
    out.insert("projectPath".to_owned(), project_path_val);
    out.insert("project_remote".to_owned(), Value::Null);
    out.insert("projectPaths".to_owned(), Value::Array(project_paths));
    out.insert("readOnlyPaths".to_owned(), Value::Array(read_only_paths));
    out.insert("autoApply".to_owned(), Value::Bool(auto_apply));
    out.insert("browserEnabled".to_owned(), Value::Bool(browser_enabled));
    out.insert(
        "desktopEnabled".to_owned(),
        Value::Bool(if is_active {
            true
        } else {
            coerce_bool_opt(conv.get("desktopEnabled"), false)
        }),
    );
    out.insert(
        "convDesktopEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("desktopEnabled"), false)),
    );
    out.insert(
        "imageGenEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("imageGenEnabled"), false)
        } else {
            coerce_bool_opt(conv.get("imageGenEnabled"), false)
        }),
    );
    out.insert(
        "humanGuidanceEnabled".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("humanGuidanceEnabled"), false)
        } else {
            coerce_bool_opt(conv.get("humanGuidanceEnabled"), false)
        }),
    );
    out.insert(
        "autopilot".to_owned(),
        Value::Bool(if is_active {
            coerce_bool_opt(ov.get("autopilot"), false)
        } else {
            coerce_bool_opt(conv.get("autopilotEnabled"), false)
        }),
    );
    out.insert("autoTranslate".to_owned(), Value::Bool(auto_translate));
    out.insert(
        "langCorrectionEnabled".to_owned(),
        Value::Bool(lang_correction),
    );
    out.insert("uiLang".to_owned(), ui_lang);
    out.insert(
        "browserClientId".to_owned(),
        if browser_enabled {
            ov.get("browserClientId")
                .filter(|v| json_val_truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    );
    out.insert("planMode".to_owned(), Value::Bool(plan_mode));
    out.insert("delegateMode".to_owned(), Value::Bool(delegate_mode));
    if let Some(cm) = pick_val(is_active, ov.get("chatMode"), conv.get("chatMode"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("chatMode".to_owned(), Value::String(cm.to_lowercase()));
    }
    out.insert("activeFlow".to_owned(), Value::String(active_flow));
    out.insert("flowBuiltin".to_owned(), Value::String(flow_builtin));
    out.insert("flowId".to_owned(), Value::String(flow_id));
    for block in CONTEXT_EXPERIMENT_BLOCKS {
        let val = ov
            .get(block)
            .filter(|v| v.is_object())
            .or_else(|| defaults.get(block).filter(|v| v.is_object()));
        if let Some(v) = val {
            out.insert(block.to_owned(), v.clone());
        }
    }
    if remote_worktree_enabled() {
        let p = py_truthy_str(out.get("projectPath"));
        if let Some((agent_id, root)) = parse_remote_path(&p) {
            out.insert(
                "project_remote".to_owned(),
                json!({"agent_id": agent_id, "root": root}),
            );
            out.insert("projectPath".to_owned(), Value::String(String::new()));
        }
    }
    normalize_interaction_mode_runtime(out)
}

pub(in crate::routes) fn resolve_conv_settings_map(
    conv: &Map<String, Value>,
    ov: &Map<String, Value>,
) -> Map<String, Value> {
    let server_model = ov.get("serverModel").filter(|v| json_val_truthy(Some(v)));
    let choice = if json_val_truthy(conv.get("model"))
        || json_val_truthy(conv.get("modelRef"))
        || json_val_truthy(conv.get("externalRuntime"))
    {
        conv
    } else {
        ov
    };
    let mut raw_model_owned = choice
        .get("model")
        .filter(|v| json_val_truthy(Some(v)))
        .or(server_model)
        .cloned();
    let external_runtime = normalize_external_runtime(choice.get("externalRuntime"));
    let model_ref = if external_runtime.is_none() {
        normalize_model_ref(choice.get("modelRef"))
    } else {
        None
    };
    if let Some(ref mr) = model_ref {
        if let Some(mid) = mr.get("model_id").filter(|v| json_val_truthy(Some(v))) {
            raw_model_owned = Some(mid.clone());
        }
    }
    let model = canonicalise_model_id(raw_model_owned.as_ref());
    let preferred_provider_id = if external_runtime.is_some() {
        String::new()
    } else {
        let explicit = py_truthy_str(choice.get("preferredProviderId"))
            .trim()
            .to_owned();
        if !explicit.is_empty() {
            explicit
        } else if !json_val_truthy(conv.get("model"))
            && !json_val_truthy(conv.get("modelRef"))
            && !json_val_truthy(conv.get("externalRuntime"))
        {
            py_truthy_str(ov.get("serverProvider")).trim().to_owned()
        } else {
            String::new()
        }
    };
    let legacy_depth = extract_legacy_thinking_depth(raw_model_owned.as_ref());
    let raw_image_count = conv
        .get("imageGenCount")
        .or_else(|| ov.get("imageGenCount"));
    let image_count = match raw_image_count {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(1),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(1),
        Some(Value::Bool(true)) => 1,
        Some(Value::Bool(false)) => 0,
        _ => 1,
    }
    .clamp(1, 16);
    let raw_aspect = conv
        .get("imageGenAspect")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            ov.get("imageGenAspect")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .map(value_to_py_str)
        .unwrap_or_else(|| "1:1".to_owned());
    let image_aspect = if matches!(raw_aspect.as_str(), "1:1" | "16:9" | "9:16" | "4:3" | "3:4") {
        raw_aspect
    } else {
        "1:1".to_owned()
    };
    let raw_res = conv
        .get("imageGenResolution")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| {
            ov.get("imageGenResolution")
                .filter(|v| json_val_truthy(Some(v)))
        })
        .map(value_to_py_str)
        .unwrap_or_else(|| "1K".to_owned())
        .to_uppercase();
    let image_resolution = if matches!(raw_res.as_str(), "1K" | "2K") {
        raw_res
    } else {
        "1K".to_owned()
    };
    let image_gen_provider_id: String = if let Some(v) = conv.get("imageGenProviderId") {
        if v.is_null() {
            py_truthy_str(ov.get("imageGenProviderId"))
        } else {
            value_to_py_str(v)
        }
    } else {
        py_truthy_str(ov.get("imageGenProviderId"))
    }
    .trim()
    .chars()
    .take(256)
    .collect();
    let thinking_depth = conv
        .get("thinkingDepth")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| ov.get("thinkingDepth").filter(|v| json_val_truthy(Some(v))))
        .cloned()
        .or_else(|| legacy_depth.map(Value::String))
        .unwrap_or(Value::Null);
    let search_mode = conv
        .get("searchMode")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| ov.get("searchMode").filter(|v| json_val_truthy(Some(v))))
        .cloned()
        .unwrap_or_else(|| Value::String("multi".to_owned()));
    let active_flow = conv
        .get("activeFlow")
        .and_then(Value::as_str)
        .or_else(|| ov.get("activeFlow").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    let auto_translate = if conv.get("autoTranslate").is_some_and(|v| !v.is_null()) {
        coerce_bool_opt(
            conv.get("autoTranslate"),
            coerce_bool_opt(ov.get("autoTranslate"), false),
        )
    } else {
        coerce_bool_opt(ov.get("autoTranslate"), false)
    };
    let mut out = Map::new();
    out.insert("model".to_owned(), Value::String(model.clone()));
    out.insert("preset".to_owned(), Value::String(model));
    out.insert(
        "modelRef".to_owned(),
        model_ref.map(Value::Object).unwrap_or(Value::Null),
    );
    out.insert(
        "preferredProviderId".to_owned(),
        Value::String(preferred_provider_id),
    );
    out.insert(
        "externalRuntime".to_owned(),
        external_runtime.unwrap_or(Value::Null),
    );
    let worker_runtime = normalize_external_runtime(
        conv.get("workerRuntime")
            .filter(|v| !v.is_null())
            .or_else(|| ov.get("workerRuntime").filter(|v| !v.is_null())),
    );
    out.insert(
        "workerRuntime".to_owned(),
        worker_runtime.unwrap_or(Value::Null),
    );
    let disabled_tools: Vec<Value> = conv
        .get("disabledTools")
        .or_else(|| ov.get("disabledTools"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_owned()))
                .collect()
        })
        .unwrap_or_default();
    out.insert("disabledTools".to_owned(), Value::Array(disabled_tools));
    let tool_profile = normalize_tool_profile(
        conv.get("toolProfile")
            .filter(|v| !v.is_null())
            .or_else(|| ov.get("toolProfile")),
    );
    out.insert(
        "toolProfile".to_owned(),
        Value::String(tool_profile.to_owned()),
    );
    out.insert("thinkingDepth".to_owned(), thinking_depth);
    out.insert("searchMode".to_owned(), search_mode);
    out.insert(
        "fetchEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("fetchEnabled"), false)),
    );
    let has_workspace_root = json_val_truthy(conv.get("projectPath"))
        || conv
            .get("projectPaths")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
            });
    out.insert(
        "codeExecEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(
            conv.get("codeExecEnabled"),
            has_workspace_root,
        )),
    );
    out.insert(
        "browserEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("browserEnabled"), false)),
    );
    out.insert(
        "desktopEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("desktopEnabled"), false)),
    );
    out.insert(
        "memoryEnabled".to_owned(),
        Value::Bool(if conv.get("memoryEnabled").is_some_and(|v| !v.is_null()) {
            coerce_bool_opt(conv.get("memoryEnabled"), true)
        } else {
            true
        }),
    );
    out.insert(
        "schedulerEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("schedulerEnabled"), false)),
    );
    out.insert(
        "autopilotEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("autopilotEnabled"), false)),
    );
    out.insert(
        "imageGenEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("imageGenEnabled"), false)),
    );
    out.insert(
        "imageGenMode".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("imageGenMode"), false)),
    );
    out.insert(
        "imageGenModel".to_owned(),
        Value::String(canonicalise_model_id(
            conv.get("imageGenModel")
                .filter(|v| json_val_truthy(Some(v)))
                .or_else(|| ov.get("imageGenModel").filter(|v| json_val_truthy(Some(v)))),
        )),
    );
    out.insert(
        "imageGenProviderId".to_owned(),
        Value::String(image_gen_provider_id),
    );
    out.insert("imageGenCount".to_owned(), Value::from(image_count));
    out.insert("imageGenAspect".to_owned(), Value::String(image_aspect));
    out.insert(
        "imageGenResolution".to_owned(),
        Value::String(image_resolution),
    );
    out.insert(
        "humanGuidanceEnabled".to_owned(),
        Value::Bool(coerce_bool_opt(conv.get("humanGuidanceEnabled"), false)),
    );
    out.insert("activeFlow".to_owned(), Value::String(active_flow));
    out.insert(
        "projectPath".to_owned(),
        conv.get("projectPath")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    out.insert(
        "projectPaths".to_owned(),
        Value::Array(
            conv.get("projectPaths")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    out.insert(
        "readOnlyPaths".to_owned(),
        Value::Array(
            conv.get("readOnlyPaths")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    out.insert("autoTranslate".to_owned(), Value::Bool(auto_translate));
    out.insert(
        "folderId".to_owned(),
        conv.get("folderId")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "autoApply".to_owned(),
        Value::Bool(coerce_bool_opt(
            conv.get("autoApply"),
            coerce_bool_opt(ov.get("autoApply"), true),
        )),
    );
    out.insert(
        "uiLang".to_owned(),
        conv.get("uiLang")
            .filter(|v| json_val_truthy(Some(v)))
            .or_else(|| ov.get("uiLang").filter(|v| json_val_truthy(Some(v))))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "planMode".to_owned(),
        Value::Bool(coerce_bool_opt(
            conv.get("planMode"),
            coerce_bool_opt(ov.get("planMode"), false),
        )),
    );
    out.insert(
        "delegateMode".to_owned(),
        Value::Bool(coerce_bool_opt(
            conv.get("delegateMode"),
            coerce_bool_opt(ov.get("delegateMode"), false),
        )),
    );
    if let Some(cm) = conv
        .get("chatMode")
        .filter(|v| json_val_truthy(Some(v)))
        .or_else(|| ov.get("chatMode").filter(|v| json_val_truthy(Some(v))))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("chatMode".to_owned(), Value::String(cm.to_lowercase()));
    }
    normalize_interaction_mode_settings(out)
}

fn optional_object_field(
    body: &Map<String, Value>,
    field: &str,
) -> Result<Option<Map<String, Value>>, String> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m.clone())),
        Some(_) => Err(format!("{field} must be an object")),
    }
}

pub(super) fn handle_resolve_config(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "conv_settings",
            "include_settings",
            "is_active",
            "overrides",
            "server_defaults",
            "settings_conv_settings",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let conv_settings = match optional_object_field(&parsed, "conv_settings") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let overrides = match optional_object_field(&parsed, "overrides") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let server_defaults = match optional_object_field(&parsed, "server_defaults") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let is_active = match parsed.get("is_active") {
        None => true,
        Some(v) => json_val_truthy(Some(v)),
    };
    let include_settings = match parsed.get("include_settings") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return v4_bad_request(
                method,
                "include_settings must be a boolean",
                path,
                request_id,
            );
        }
    };
    let mut resolved =
        resolve_conv_config_map(&conv_settings, &overrides, &server_defaults, is_active);
    if include_settings {
        let settings_conv = match optional_object_field(&parsed, "settings_conv_settings") {
            Ok(Some(m)) => m,
            Ok(None) => conv_settings,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };
        let settings_resolved = resolve_conv_settings_map(&settings_conv, &overrides);
        resolved.insert("settings".to_owned(), Value::Object(settings_resolved));
    }
    v4_json_response(method, StatusCode::OK, &Value::Object(resolved), request_id)
}

pub(super) fn handle_resolve_settings(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["conv_settings", "overrides"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let conv_settings = match optional_object_field(&parsed, "conv_settings") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let overrides = match optional_object_field(&parsed, "overrides") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let resolved = resolve_conv_settings_map(&conv_settings, &overrides);
    v4_json_response(method, StatusCode::OK, &Value::Object(resolved), request_id)
}

pub(super) async fn handle_patch_resolved_settings(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["conv_settings", "overrides"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let conv_settings = match optional_object_field(&parsed, "conv_settings") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let overrides = match optional_object_field(&parsed, "overrides") {
        Ok(m) => m.unwrap_or_default(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let mut resolved = resolve_conv_settings_map(&conv_settings, &overrides);
    // A stale composer snapshot cannot grant or revoke paired-computer
    // permission. Only the explicit per-chat settings patch changes it.
    tofu_contracts::desktop_step::clear_consent(&mut resolved);
    let filtered = public_settings(Some(&Value::Object(resolved)), false);
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), filtered);
    let cmd_id = http_idempotency_command_id(
        "conversation.settings.update",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.settings.update", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some(obj) = result.as_object() else {
        return v4_not_found(method, "Conversation not found", path, request_id);
    };
    if obj.get("missing").and_then(Value::as_bool) == Some(true) {
        return v4_not_found(method, "Conversation not found", path, request_id);
    }
    if obj.get("applied").and_then(Value::as_bool) != Some(true) {
        return v4_conflict(method, "conversation_changed", path, request_id);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_resolution_normalizes_tool_profile_values_and_defaults_to_full() {
        assert_eq!(normalize_tool_profile(None), "full");
        assert_eq!(normalize_tool_profile(Some(&Value::Null)), "full");
        assert_eq!(normalize_tool_profile(Some(&json!(42))), "full");
        assert_eq!(normalize_tool_profile(Some(&json!(""))), "full");
        assert_eq!(normalize_tool_profile(Some(&json!("unknown"))), "full");
        assert_eq!(normalize_tool_profile(Some(&json!("default"))), "full");
        assert_eq!(normalize_tool_profile(Some(&json!("FULL"))), "full");
        assert_eq!(normalize_tool_profile(Some(&json!(" coding "))), "coding");
        assert_eq!(
            normalize_tool_profile(Some(&json!("coding-with-search"))),
            "coding"
        );
        assert_eq!(
            normalize_tool_profile(Some(&json!("coding_with_search"))),
            "coding"
        );
        assert_eq!(normalize_tool_profile(Some(&json!("minimal"))), "minimal");
        assert_eq!(
            normalize_tool_profile(Some(&json!("minimal-coding"))),
            "minimal"
        );
        assert_eq!(
            normalize_tool_profile(Some(&json!("minimal_coding"))),
            "minimal"
        );
    }

    #[test]
    fn settings_resolution_adopts_and_resolves_tool_profile_across_active_and_saved_maps() {
        let defaults = Map::new();
        let empty = Map::new();
        assert_eq!(
            resolve_conv_config_map(&empty, &empty, &defaults, true)["toolProfile"],
            json!("full")
        );
        assert_eq!(
            resolve_conv_settings_map(&empty, &empty)["toolProfile"],
            json!("full")
        );

        let mut conv = Map::new();
        conv.insert("toolProfile".to_owned(), json!("coding"));
        let mut ov = Map::new();
        ov.insert("toolProfile".to_owned(), json!("minimal"));

        // Active config prefers explicit override; inactive config reads saved conversation.
        assert_eq!(
            resolve_conv_config_map(&conv, &ov, &defaults, true)["toolProfile"],
            json!("minimal")
        );
        assert_eq!(
            resolve_conv_config_map(&conv, &empty, &defaults, true)["toolProfile"],
            json!("coding")
        );
        assert_eq!(
            resolve_conv_config_map(&conv, &ov, &defaults, false)["toolProfile"],
            json!("coding")
        );

        // Persisted settings prefer conversation value, falling back to override when absent.
        assert_eq!(
            resolve_conv_settings_map(&conv, &ov)["toolProfile"],
            json!("coding")
        );
        assert_eq!(
            resolve_conv_settings_map(&empty, &ov)["toolProfile"],
            json!("minimal")
        );

        // Unknown values normalize safely to "full".
        let mut bogus = Map::new();
        bogus.insert("toolProfile".to_owned(), json!("unsafe_mode"));
        assert_eq!(
            resolve_conv_config_map(&conv, &bogus, &defaults, true)["toolProfile"],
            json!("full")
        );
        assert_eq!(
            resolve_conv_settings_map(&bogus, &ov)["toolProfile"],
            json!("full")
        );
    }

    #[test]
    fn config_resolution_heals_split_model_choice_to_its_routed_reference() {
        let model_ref = json!({"creator_id": "anthropic", "model_id": "claude-opus-5.5"});
        let mut conv = Map::new();
        conv.insert("model".to_owned(), json!("kimi-k3.1-pro"));
        conv.insert("modelRef".to_owned(), model_ref.clone());
        let empty = Map::new();
        let defaults = Map::new();

        let inactive = resolve_conv_config_map(&conv, &empty, &defaults, false);
        assert_eq!(
            (inactive["model"].clone(), inactive["preset"].clone()),
            (json!("claude-opus-5.5"), json!("claude-opus-5.5"))
        );
        assert_eq!(inactive["modelRef"], model_ref);

        let mut overrides = Map::new();
        overrides.insert("model".to_owned(), json!("deepseek-v4.1-flash-1214"));
        overrides.insert(
            "modelRef".to_owned(),
            json!({"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1017"}),
        );
        let active = resolve_conv_config_map(&empty, &overrides, &defaults, true);
        assert_eq!(
            (active["model"].clone(), active["preset"].clone()),
            (
                json!("deepseek-v4.1-flash-1017"),
                json!("deepseek-v4.1-flash-1017")
            )
        );
    }

    #[test]
    fn settings_resolution_defaults_code_exec_enabled_when_workspace_attached_unless_explicitly_disabled(
    ) {
        let empty = Map::new();
        let defaults = Map::new();

        // Bare non-workspace chat keeps codeExecEnabled=false by default.
        assert_eq!(
            resolve_conv_config_map(&empty, &empty, &defaults, false)["codeExecEnabled"],
            json!(false)
        );
        assert_eq!(
            resolve_conv_settings_map(&empty, &empty)["codeExecEnabled"],
            json!(false)
        );

        // Workspace-bound chat enables codeExecEnabled by default when omitted.
        let mut ws_conv = Map::new();
        ws_conv.insert("projectPath".to_owned(), json!("/repo/demo"));
        assert_eq!(
            resolve_conv_config_map(&ws_conv, &empty, &defaults, false)["codeExecEnabled"],
            json!(true)
        );
        assert_eq!(
            resolve_conv_settings_map(&ws_conv, &empty)["codeExecEnabled"],
            json!(true)
        );

        // Explicit opt-out (`codeExecEnabled: false`) is strictly honored.
        ws_conv.insert("codeExecEnabled".to_owned(), json!(false));
        assert_eq!(
            resolve_conv_config_map(&ws_conv, &empty, &defaults, false)["codeExecEnabled"],
            json!(false)
        );
        assert_eq!(
            resolve_conv_settings_map(&ws_conv, &empty)["codeExecEnabled"],
            json!(false)
        );
    }
}
