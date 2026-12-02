//! Pure-Rust legacy name-based reasoning parameter ladder for unconfigured direct callers.

use serde_json::{json, Map, Value};

#[derive(Clone, Debug, Default)]
pub struct LegacyModelFacts {
    pub glm_line_version: Option<(i64, i64)>,
    pub is_grok: bool,
    pub is_gemini: bool,
    pub is_longcat: bool,
    pub is_qwen: bool,
    pub is_ernie: bool,
    pub is_doubao: bool,
    pub is_glm: bool,
    pub is_kimi: bool,
    pub is_kimi_k3: bool,
    pub is_kimi_k27_code: bool,
    pub is_minimax: bool,
    pub is_muse_spark: bool,
    pub is_gpt5: bool,
    pub is_claude: bool,
    pub is_claude_opus_47: bool,
    pub gemini_effort: Option<String>,
    pub glm_effort: Option<String>,
    pub kimi_k3_effort: Option<String>,
    pub muse_spark_effort: Option<String>,
    pub grok_effort: Option<String>,
    pub gpt_effort: Option<String>,
    pub has_assistant_reasoning_content: bool,
}

impl LegacyModelFacts {
    pub fn from_value(v: &Value) -> Self {
        let obj = v.as_object();
        let b = |k: &str| {
            obj.and_then(|m| m.get(k))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let opt_s = |k: &str| {
            obj.and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        };
        let glm_line_version = obj
            .and_then(|m| m.get("glm_line_version"))
            .and_then(Value::as_array)
            .and_then(|a| {
                if a.len() == 2 {
                    Some((a[0].as_i64()?, a[1].as_i64()?))
                } else {
                    None
                }
            });
        Self {
            glm_line_version,
            is_grok: b("is_grok"),
            is_gemini: b("is_gemini"),
            is_longcat: b("is_longcat"),
            is_qwen: b("is_qwen"),
            is_ernie: b("is_ernie"),
            is_doubao: b("is_doubao"),
            is_glm: b("is_glm"),
            is_kimi: b("is_kimi"),
            is_kimi_k3: b("is_kimi_k3"),
            is_kimi_k27_code: b("is_kimi_k27_code"),
            is_minimax: b("is_minimax"),
            is_muse_spark: b("is_muse_spark"),
            is_gpt5: b("is_gpt5"),
            is_claude: b("is_claude"),
            is_claude_opus_47: b("is_claude_opus_47"),
            gemini_effort: opt_s("gemini_effort"),
            glm_effort: opt_s("glm_effort"),
            kimi_k3_effort: opt_s("kimi_k3_effort"),
            muse_spark_effort: opt_s("muse_spark_effort"),
            grok_effort: opt_s("grok_effort"),
            gpt_effort: opt_s("gpt_effort"),
            has_assistant_reasoning_content: b("has_assistant_reasoning_content"),
        }
    }
}

fn temp_or_default(temperature: Option<&Value>, default: f64) -> Value {
    match temperature {
        Some(Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                Value::from(default)
            } else {
                Value::Number(n.clone())
            }
        }
        Some(Value::Bool(true)) => Value::Bool(true),
        Some(v) if !v.is_null() && *v != Value::Bool(false) => v.clone(),
        _ => Value::from(default),
    }
}

fn temp_if_not_none(temperature: Option<&Value>, default: f64) -> Value {
    match temperature {
        Some(v) if !v.is_null() => v.clone(),
        _ => Value::from(default),
    }
}

pub fn compute_legacy_reasoning(
    model: &str,
    thinking_format: &str,
    thinking_enabled: bool,
    temperature: Option<&Value>,
    effort: Option<&str>,
    existing_chat_template_kwargs: Option<&Value>,
    facts: &LegacyModelFacts,
) -> Value {
    let mut tf = thinking_format;
    if tf == "enable_thinking"
        && (facts.glm_line_version.is_some_and(|v| v >= (5, 2)) || facts.is_grok)
    {
        tf = "";
    }

    let mut set = Map::new();
    let mut pop: Vec<String> = Vec::new();
    let mut log_infos: Vec<String> = Vec::new();

    if tf == "none" {
        set.insert("temperature".to_owned(), temp_if_not_none(temperature, 1.0));
    } else if tf == "chat_template_kwargs" {
        let mut kw = existing_chat_template_kwargs
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        kw.insert("enable_thinking".to_owned(), Value::Bool(thinking_enabled));
        set.insert("chat_template_kwargs".to_owned(), Value::Object(kw));
        set.insert("temperature".to_owned(), temp_if_not_none(temperature, 0.7));
    } else if tf == "reasoning_effort" || (tf.is_empty() && facts.is_gemini) {
        if let Some(e) = &facts.gemini_effort {
            set.insert("reasoning_effort".to_owned(), Value::String(e.clone()));
        } else {
            set.insert("reasoning_effort".to_owned(), Value::Null);
        }
    } else if tf == "enable_thinking"
        || (tf.is_empty() && (facts.is_longcat || facts.is_qwen || facts.is_ernie))
    {
        set.insert("enable_thinking".to_owned(), Value::Bool(thinking_enabled));
        if facts.is_longcat {
            if thinking_enabled {
                set.insert("temperature".to_owned(), Value::from(1.0));
            } else {
                set.insert("temperature".to_owned(), temp_or_default(temperature, 0.7));
            }
        } else {
            set.insert("temperature".to_owned(), temp_or_default(temperature, 0.7));
        }
    } else if tf == "thinking_type" || (tf.is_empty() && facts.is_doubao) {
        let kind = if thinking_enabled {
            "enabled"
        } else {
            "disabled"
        };
        set.insert("thinking".to_owned(), json!({"type": kind}));
        set.insert("temperature".to_owned(), temp_or_default(temperature, 0.7));
    } else if tf.is_empty() && facts.is_glm {
        let glm_forced = facts.glm_line_version.is_some_and(|v| v >= (5, 3));
        if thinking_enabled || glm_forced {
            let mut thinking = Map::new();
            thinking.insert("type".to_owned(), Value::String("enabled".to_owned()));
            if facts.glm_line_version.is_some_and(|v| v >= (5, 2))
                && facts.has_assistant_reasoning_content
            {
                thinking.insert("clear_thinking".to_owned(), Value::Bool(false));
            }
            set.insert("thinking".to_owned(), Value::Object(thinking));
            set.insert("temperature".to_owned(), Value::from(1.0));
            if facts.glm_line_version.is_some_and(|v| v >= (5, 2)) {
                if let Some(e) = &facts.glm_effort {
                    set.insert("reasoning_effort".to_owned(), Value::String(e.clone()));
                } else {
                    set.insert("reasoning_effort".to_owned(), Value::Null);
                }
            }
        } else {
            set.insert("thinking".to_owned(), json!({"type": "disabled"}));
            let t = match temperature.and_then(Value::as_f64) {
                Some(v) if v != 0.0 => v.max(0.01),
                _ => 0.7,
            };
            set.insert("temperature".to_owned(), Value::from(t));
        }
    } else if tf.is_empty() && facts.is_kimi {
        if facts.is_kimi_k3 {
            if let Some(e) = &facts.kimi_k3_effort {
                set.insert("reasoning_effort".to_owned(), Value::String(e.clone()));
            } else {
                set.insert("reasoning_effort".to_owned(), Value::Null);
            }
        } else if facts.is_kimi_k27_code {
            if thinking_enabled {
                set.insert(
                    "thinking".to_owned(),
                    json!({"type": "enabled", "keep": "all"}),
                );
            } else {
                pop.push("thinking".to_owned());
            }
            set.insert("temperature".to_owned(), Value::from(1.0));
        } else {
            let lowered = model.to_ascii_lowercase();
            let is_k2_thinking = lowered.contains("k2-thinking") && !lowered.contains("turbo");
            if is_k2_thinking || thinking_enabled {
                set.insert("thinking".to_owned(), json!({"type": "enabled"}));
                set.insert("temperature".to_owned(), Value::from(1.0));
            } else {
                set.insert("thinking".to_owned(), json!({"type": "disabled"}));
                set.insert("temperature".to_owned(), Value::from(0.6));
            }
        }
        pop.push("top_p".to_owned());
        pop.push("presence_penalty".to_owned());
        pop.push("frequency_penalty".to_owned());
    } else if tf.is_empty() && facts.is_minimax {
        set.insert("temperature".to_owned(), temp_or_default(temperature, 0.7));
        set.insert("reasoning_split".to_owned(), Value::Bool(true));
    } else if tf.is_empty() && facts.is_muse_spark {
        if let Some(e) = &facts.muse_spark_effort {
            set.insert("reasoning_effort".to_owned(), Value::String(e.clone()));
        } else {
            set.insert("reasoning_effort".to_owned(), Value::Null);
        }
    } else if tf.is_empty() && facts.is_grok {
        if let Some(e) = &facts.grok_effort {
            set.insert("reasoning_effort".to_owned(), Value::String(e.clone()));
        } else {
            set.insert("reasoning_effort".to_owned(), Value::Null);
        }
        set.insert(
            "temperature".to_owned(),
            temperature.cloned().unwrap_or(Value::Null),
        );
    } else if tf.is_empty() && facts.is_gpt5 {
        if let Some(e) = &facts.gpt_effort {
            set.insert("reasoning_effort".to_owned(), Value::String(e.clone()));
        } else {
            set.insert("reasoning_effort".to_owned(), Value::Null);
        }
    } else if tf.is_empty() && facts.is_claude && thinking_enabled {
        let mut thinking = Map::new();
        thinking.insert("type".to_owned(), Value::String("adaptive".to_owned()));
        if facts.is_claude_opus_47 {
            thinking.insert("display".to_owned(), Value::String("summarized".to_owned()));
        }
        set.insert("thinking".to_owned(), Value::Object(thinking));
        if !facts.is_claude_opus_47 {
            set.insert("temperature".to_owned(), Value::from(1.0));
        }

        let omit_medium = !facts.is_claude_opus_47;
        if let Some(mut eff) = effort.filter(|s| !s.is_empty()) {
            if !(omit_medium && eff == "medium") {
                if eff == "xhigh" && !facts.is_claude_opus_47 {
                    log_infos.push(format!(
                        "[build_body] effort=xhigh not supported on {model} — downgrading to high"
                    ));
                    eff = "high";
                } else if eff == "ultra" {
                    log_infos.push(format!(
                        "[build_body] effort=ultra has no Claude tier on {model} — mapping to max"
                    ));
                    eff = "max";
                }
                set.insert("effort".to_owned(), Value::String(eff.to_owned()));
            }
        }
    } else if tf.is_empty() && facts.is_claude_opus_47 {
        set.insert("thinking".to_owned(), json!({"type": "disabled"}));
    } else {
        set.insert(
            "temperature".to_owned(),
            temperature.cloned().unwrap_or(Value::Null),
        );
    }

    if facts.is_kimi_k3 || facts.is_gpt5 || facts.is_gemini || facts.is_muse_spark {
        set.remove("temperature");
        pop.push("temperature".to_owned());
    }
    if facts.is_claude_opus_47 {
        for key in ["temperature", "top_p", "top_k"] {
            set.remove(key);
            pop.push(key.to_owned());
        }
    }
    if facts.is_grok {
        for key in ["presence_penalty", "frequency_penalty", "stop"] {
            set.remove(key);
            pop.push(key.to_owned());
        }
    }

    json!({
        "set": Value::Object(set),
        "pop": pop,
        "log_infos": log_infos,
    })
}

/// Prune family-disallowed sampling parameters directly on `body`.
/// Mirrors `lib/llm/_reasoning_legacy.py::_prune_family_params`.
pub fn prune_family_params(body: &mut Map<String, Value>, facts: &LegacyModelFacts) -> Vec<String> {
    let mut removed: Vec<String> = Vec::new();
    if (facts.is_kimi_k3 || facts.is_gpt5 || facts.is_gemini || facts.is_muse_spark)
        && body.remove("temperature").is_some()
    {
        removed.push("temperature".to_owned());
    }
    if facts.is_claude_opus_47 {
        for key in ["temperature", "top_p", "top_k"] {
            if body.remove(key).is_some() {
                removed.push(key.to_owned());
            }
        }
    }
    if facts.is_grok {
        for key in ["presence_penalty", "frequency_penalty", "stop"] {
            if body.remove(key).is_some() {
                removed.push(key.to_owned());
            }
        }
    }
    removed
}

/// Apply legacy name-based reasoning directly onto `body` and return `log_infos`.
pub fn apply_legacy_to_body(
    body: &mut Map<String, Value>,
    model: &str,
    thinking_format: &str,
    thinking_enabled: bool,
    temperature: Option<&Value>,
    effort: Option<&str>,
    facts: &LegacyModelFacts,
) -> Vec<String> {
    let existing_kw = body.get("chat_template_kwargs").cloned();
    let res = compute_legacy_reasoning(
        model,
        thinking_format,
        thinking_enabled,
        temperature,
        effort,
        existing_kw.as_ref().filter(|v| v.is_object()),
        facts,
    );
    if let Some(pop_arr) = res.get("pop").and_then(Value::as_array) {
        for k in pop_arr.iter().filter_map(Value::as_str) {
            body.remove(k);
        }
    }
    if let Some(set_obj) = res.get("set").and_then(Value::as_object) {
        for (k, v) in set_obj {
            body.insert(k.clone(), v.clone());
        }
    }
    res.get("log_infos")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
