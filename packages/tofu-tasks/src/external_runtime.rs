//! External runtime admission checks, prompt/handoff extraction, error mapping,
//! and delegated worker prompt construction.

use serde_json::{json, Map, Value};

use crate::util::{is_truthy, truncate_chars, truthy_str_or_empty};

const HANDOFF_MAX_PRIOR_TURNS: usize = 12;
const HANDOFF_MAX_TURN_CHARS: usize = 2000;
const HANDOFF_MAX_TOTAL_CHARS: usize = 12000;

fn external_message_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for block in blocks {
                if let Some(m) = block.as_object() {
                    if m.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(t) = m.get("text").and_then(Value::as_str) {
                            let trimmed = t.trim();
                            if !trimmed.is_empty() {
                                parts.push(trimmed);
                            }
                        }
                    }
                }
            }
            parts.join("\n").trim().to_string()
        }
        _ => String::new(),
    }
}

/// Extract the latest user prompt and bounded prior-turn handoff for an external runtime.
pub fn extract_turn_prompt_and_handoff(messages: &[Value]) -> Value {
    let last_user_idx = messages.iter().rposition(|msg| {
        msg.as_object()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("user")
    });
    let Some(last_idx) = last_user_idx else {
        return json!({
            "error": {
                "kind": "external_runtime_empty_prompt",
                "detail": "没有找到可发送给 Antigravity 的用户消息。",
                "hint": "",
            }
        });
    };
    let prompt_text = external_message_text(messages[last_idx].get("content"));
    if prompt_text.is_empty() {
        return json!({
            "error": {
                "kind": "external_runtime_empty_prompt",
                "detail": "Antigravity 当前仅支持发送非空文本消息。",
                "hint": "请输入文字说明后再发送。",
            }
        });
    }
    let prior_messages: Vec<&Map<String, Value>> = messages[..last_idx]
        .iter()
        .filter_map(Value::as_object)
        .filter(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("user" | "assistant")
            )
        })
        .collect();
    let start = prior_messages.len().saturating_sub(HANDOFF_MAX_PRIOR_TURNS);
    let mut prior_lines: Vec<String> = Vec::new();
    let mut covered_ids: Vec<String> = Vec::new();
    let mut total_chars: usize = 0;

    for (index, msg) in prior_messages[start..].iter().enumerate() {
        let mut text = external_message_text(msg.get("content"));
        if text.is_empty() {
            continue;
        }
        if text.chars().count() > HANDOFF_MAX_TURN_CHARS {
            text = format!("{}…", truncate_chars(&text, HANDOFF_MAX_TURN_CHARS));
        }
        let role = if msg.get("role").and_then(Value::as_str) == Some("user") {
            "User"
        } else {
            "Assistant"
        };
        let line = format!("{role}: {text}");
        let line_len = line.chars().count();
        if total_chars + line_len > HANDOFF_MAX_TOTAL_CHARS {
            break;
        }
        prior_lines.push(line);
        total_chars += line_len;
        let turn_id = {
            let mid = truthy_str_or_empty(msg.get("_msgId"));
            if mid.is_empty() {
                format!("msg-{index}")
            } else {
                mid
            }
        };
        covered_ids.push(turn_id);
    }
    let handoff = if prior_lines.is_empty() {
        Value::Null
    } else {
        json!({
            "objective": "Continue the existing conversation using the prior turns below.",
            "completed": prior_lines,
            "covered_turn_ids": covered_ids,
        })
    };
    json!({
        "prompt": prompt_text,
        "handoff": handoff,
    })
}

/// Map an external runtime error kind into a user-safe structured envelope payload.
pub fn map_external_runtime_error(kind: &str, message: &str) -> Value {
    match kind {
        "runtime_auth_required" | "antigravity_login_required" | "login_required" => json!({
            "kind": "antigravity_login_required",
            "detail": "Antigravity 本机登录已失效或未完成认证。",
            "hint": "请前往「设置 → 订阅登录 → Antigravity」重新连接，或在宿主机运行 `agy acp --login` 后重试。\nReconnect Antigravity in Settings → Subscription Login, or run `agy acp --login` on the host.",
        }),
        "antigravity_cli_missing" | "missing_cli" => json!({
            "kind": "antigravity_cli_missing",
            "detail": "宿主机未检测到 Antigravity CLI (`agy`)。",
            "hint": "请前往「设置 → 订阅登录 → Antigravity」安装官方 CLI 后重试。\nInstall the official Antigravity CLI in Settings → Subscription Login and retry.",
        }),
        "runtime_unsupported" => json!({
            "kind": "external_runtime_unsupported",
            "detail": format!("Antigravity 运行时不支持当前操作：{}", if message.is_empty() { kind } else { message }),
            "hint": "",
        }),
        _ => {
            let label = if kind.is_empty() { "unavailable" } else { kind };
            let suffix = if message.is_empty() {
                String::new()
            } else {
                format!("：{message}")
            };
            json!({
                "kind": "external_runtime_unavailable",
                "detail": format!("Antigravity 运行时调用失败（{label}）{suffix}"),
                "hint": "请检查本机 `agy` 状态或稍后重试。\nCheck local `agy` CLI health in Settings → Subscription Login and retry.",
            })
        }
    }
}

/// Return `true` when the Turn configuration violates the interactive-only external runtime gate.
pub fn check_external_runtime_interactive_only(
    config: &Map<String, Value>,
    is_child: bool,
    transient: bool,
) -> bool {
    is_child
        || transient
        || is_truthy(config.get("autopilot"))
        || is_truthy(config.get("flowDefinition"))
        || is_truthy(config.get("flowBuiltin"))
        || is_truthy(config.get("flowId"))
        || is_truthy(config.get("activeFlow"))
        || is_truthy(config.get("_coordinatorSource"))
        || is_truthy(config.get("_projectDispatchAdmission"))
        || is_truthy(config.get("_scheduledJob"))
}

/// Assemble the user objective message for a delegated child worker.
pub fn build_child_objective_content(
    objective: &str,
    context: &str,
    output_contract: &str,
) -> String {
    let mut out = objective.to_string();
    if !context.is_empty() {
        out.push_str("\n\n## Context\n");
        out.push_str(context);
    }
    if !output_contract.is_empty() {
        out.push_str("\n\n## Result contract\n");
        out.push_str(output_contract);
    }
    out
}

/// Assemble the system policy message for a delegated child worker.
pub fn build_child_worker_policy_text(role_policy: &str, team_guidance: &str) -> String {
    let team = if team_guidance.is_empty() {
        String::new()
    } else {
        format!("\n{team_guidance}")
    };
    format!(
        "{role_policy}{team}\n\nWork only on the delegated objective. The supplied \
         tool catalog is your authority; never emulate missing privileged tools. \
         You share a workspace: preserve changes made by the user and other agents. \
         You cannot ask the human or delegate further; report missing capabilities \
         in your result. Return findings, evidence, artifact paths and remaining work."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_only_gate_flags_automated_contexts() {
        assert!(!check_external_runtime_interactive_only(
            &Map::new(),
            false,
            false
        ));
        assert!(check_external_runtime_interactive_only(
            &Map::new(),
            true,
            false
        ));
        assert!(check_external_runtime_interactive_only(
            &Map::new(),
            false,
            true
        ));
        let cfg = json!({"_scheduledJob": {"id": "j1"}})
            .as_object()
            .unwrap()
            .clone();
        assert!(check_external_runtime_interactive_only(&cfg, false, false));
    }

    #[test]
    fn extracts_prompt_and_handoff_from_prior_turns() {
        let missing =
            extract_turn_prompt_and_handoff(&[json!({"role": "assistant", "content": "hi"})]);
        assert_eq!(missing["error"]["kind"], "external_runtime_empty_prompt");

        let extracted = extract_turn_prompt_and_handoff(&[
            json!({"role": "user", "content": "first", "_msgId": "m1"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "reply"}]}),
            json!({"role": "user", "content": "  next step  "}),
        ]);
        assert_eq!(extracted["prompt"], "next step");
        assert_eq!(
            extracted["handoff"]["completed"],
            json!(["User: first", "Assistant: reply"])
        );
        assert_eq!(
            extracted["handoff"]["covered_turn_ids"],
            json!(["m1", "msg-1"])
        );
    }

    #[test]
    fn maps_external_runtime_errors_and_builds_worker_prompts() {
        assert_eq!(
            map_external_runtime_error("runtime_auth_required", "")["kind"],
            "antigravity_login_required"
        );
        assert_eq!(
            map_external_runtime_error("missing_cli", "")["kind"],
            "antigravity_cli_missing"
        );
        assert_eq!(
            map_external_runtime_error("timeout", "slow")["kind"],
            "external_runtime_unavailable"
        );
        assert_eq!(
            build_child_objective_content("Do X", "Prior Y", "JSON"),
            "Do X\n\n## Context\nPrior Y\n\n## Result contract\nJSON"
        );
        let policy = build_child_worker_policy_text("Role.", "Team.");
        assert!(policy.starts_with("Role.\nTeam.\n\nWork only on the delegated objective."));
    }
}
