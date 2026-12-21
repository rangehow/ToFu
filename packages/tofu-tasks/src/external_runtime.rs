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
                "detail": "没有找到可发送给外部 CLI 运行时的用户消息。",
                "hint": "",
            }
        });
    };
    let prompt_text = external_message_text(messages[last_idx].get("content"));
    if prompt_text.is_empty() {
        return json!({
            "error": {
                "kind": "external_runtime_empty_prompt",
                "detail": "外部 CLI 运行时当前仅支持发送非空文本消息。",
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
    let mut selected = Vec::new();
    let mut total_chars: usize = 0;

    // Budget newest first, keeping fallback IDs relative to the original window.
    for (index, msg) in prior_messages[start..].iter().enumerate().rev() {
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
        total_chars += line_len;
        let turn_id = {
            let mid = truthy_str_or_empty(msg.get("_msgId"));
            if mid.is_empty() {
                format!("msg-{index}")
            } else {
                mid
            }
        };
        selected.push((line, turn_id));
    }
    let handoff = if selected.is_empty() {
        Value::Null
    } else {
        let (prior_lines, covered_ids): (Vec<_>, Vec<_>) = selected.into_iter().rev().unzip();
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
    map_external_runtime_error_for("antigravity", kind, message)
}

/// Vendor-parameterized variant: `vendor` is the subscription id
/// (`antigravity`, `opencode`, `codex`, `claude`, `command_code`, `qwen`,
/// `kiro`, `copilot`, `gemini`, ...) and only selects user-facing labels.
pub fn map_external_runtime_error_for(vendor: &str, kind: &str, message: &str) -> Value {
    let normalized = vendor.trim().to_ascii_lowercase();
    let (canonical_vendor, name, cli) = match normalized.as_str() {
        "opencode" => ("opencode", "OpenCode", "opencode"),
        "antigravity" | "" => ("antigravity", "Antigravity", "agy"),
        "codex" | "openai" => ("codex", "Codex", "codex"),
        "claude" | "anthropic" => ("claude", "Claude Code", "claude"),
        "command_code" | "command-code" | "cmd" => ("command_code", "Command Code", "cmd"),
        "qwen" | "qwen-code" | "qwen_code" => ("qwen", "Qwen Code", "qwen"),
        "kiro" | "kiro-cli" | "kiro_cli" => ("kiro", "Kiro", "kiro-cli"),
        "copilot" | "github-copilot" | "github_copilot" => ("copilot", "GitHub Copilot", "copilot"),
        "gemini" | "gemini-cli" | "gemini_cli" => ("gemini", "Gemini CLI", "gemini"),
        other => (other, other, other),
    };
    let is_auth = matches!(kind, "runtime_auth_required" | "login_required")
        || kind.ends_with("_login_required");
    let is_missing_cli = kind == "missing_cli" || kind.ends_with("_cli_missing");
    if is_auth {
        return json!({
            "kind": format!("{canonical_vendor}_login_required"),
            "detail": format!("{name} 本机登录已失效或未完成认证。"),
            "hint": format!("请前往「设置 → 订阅登录 → {name}」重新连接，或在宿主机完成登录后重试。\nReconnect {name} in Settings → Subscription Login, or complete sign-in on the host and retry."),
        });
    }
    if is_missing_cli {
        return json!({
            "kind": format!("{canonical_vendor}_cli_missing"),
            "detail": format!("宿主机未检测到 {name} CLI (`{cli}`)。"),
            "hint": format!("请前往「设置 → 订阅登录 → {name}」或宿主机安装官方 `{cli}` CLI 后重试。\nInstall the official `{cli}` CLI on the host and retry."),
        });
    }
    match kind {
        "free_limit_exceeded" => json!({
            "kind": "free_limit_exceeded",
            "detail": format!("{name} 免费额度已用完（Free usage limit reached）。"),
            "hint": "请等待额度重置、切换到其他模型或可用 CLI/订阅路线。\nWait for the free quota to reset, switch models, or fall back to another healthy route.",
        }),
        "go_limit_exceeded" => json!({
            "kind": "go_limit_exceeded",
            "detail": format!("{name} Go 用量已达上限（5 小时/周/月窗口之一）。"),
            "hint": "请等待对应窗口重置，或在 Console 开启 Extra Usage。\nWait for the Go window to reset, or enable Extra Usage in Console.",
        }),
        "budget_limit_exceeded" => json!({
            "kind": "budget_limit_exceeded",
            "detail": format!("{name} Console 预算已用完。"),
            "hint": "请在 Console 提高预算或充值后重试。\nRaise the Console budget or add credit and retry.",
        }),
        "runtime_unsupported" => json!({
            "kind": "external_runtime_unsupported",
            "detail": format!("{name} 运行时不支持当前操作：{}", if message.is_empty() { kind } else { message }),
            "hint": "",
        }),
        _ => {
            let label = if kind.is_empty() { "unavailable" } else { kind };
            json!({
                "kind": "external_runtime_unavailable",
                "detail": format!("{name} 运行时调用失败（{label}）"),
                "hint": format!("请检查本机 `{cli}` 状态或稍后重试。\nCheck local `{cli}` CLI health in Settings → Subscription Login and retry."),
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
    fn full_handoff_keeps_the_latest_retry_boundary_and_failure_in_order() {
        let mut messages = Vec::new();
        for _ in 0..3 {
            messages.push(json!({"role": "user", "content": "文".repeat(HANDOFF_MAX_TURN_CHARS)}));
            messages
                .push(json!({"role": "assistant", "content": "a".repeat(HANDOFF_MAX_TURN_CHARS)}));
        }
        messages.extend([
            json!({"role": "user", "_msgId": "retry", "content": "Skip committed batches."}),
            json!({"role": "assistant", "content": "Batch 17 committed. Batch 18 failed before writing."}),
            json!({"role": "user", "content": "Continue."}),
        ]);

        let extracted = extract_turn_prompt_and_handoff(&messages);
        assert_eq!(extracted["prompt"], "Continue.");
        let handoff = &extracted["handoff"];
        assert_eq!(
            handoff["covered_turn_ids"],
            json!(["msg-1", "msg-2", "msg-3", "msg-4", "msg-5", "retry", "msg-7"])
        );
        let lines = handoff["completed"].as_array().unwrap();
        assert_eq!(
            &lines[5..],
            &[
                "User: Skip committed batches.",
                "Assistant: Batch 17 committed. Batch 18 failed before writing.",
            ]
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
            map_external_runtime_error_for("opencode", "opencode_cli_missing", "")["kind"],
            "opencode_cli_missing"
        );
        assert_eq!(
            map_external_runtime_error_for("opencode", "runtime_auth_required", "")["kind"],
            "opencode_login_required"
        );
        assert_eq!(
            map_external_runtime_error_for("opencode", "opencode_login_required", "")["kind"],
            "opencode_login_required"
        );
        assert_eq!(
            map_external_runtime_error_for("opencode", "free_limit_exceeded", "")["kind"],
            "free_limit_exceeded"
        );
        assert_eq!(
            map_external_runtime_error_for("opencode", "go_limit_exceeded", "")["kind"],
            "go_limit_exceeded"
        );
        assert!(
            map_external_runtime_error_for("opencode", "free_limit_exceeded", "")["detail"]
                .as_str()
                .unwrap()
                .contains("OpenCode")
        );
        let codex_missing = map_external_runtime_error_for("codex", "codex_cli_missing", "");
        assert_eq!(codex_missing["kind"], "codex_cli_missing");
        assert!(codex_missing["detail"].as_str().unwrap().contains("Codex"));
        let claude_auth = map_external_runtime_error_for("claude", "runtime_auth_required", "");
        assert_eq!(claude_auth["kind"], "claude_login_required");
        assert!(claude_auth["detail"]
            .as_str()
            .unwrap()
            .contains("Claude Code"));
        let cmd_missing =
            map_external_runtime_error_for("command_code", "command_code_cli_missing", "");
        assert_eq!(cmd_missing["kind"], "command_code_cli_missing");
        assert!(cmd_missing["detail"]
            .as_str()
            .unwrap()
            .contains("Command Code"));
        assert_eq!(
            map_external_runtime_error_for("qwen", "qwen_cli_missing", "")["kind"],
            "qwen_cli_missing"
        );
        assert_eq!(
            build_child_objective_content("Do X", "Prior Y", "JSON"),
            "Do X\n\n## Context\nPrior Y\n\n## Result contract\nJSON"
        );
        let policy = build_child_worker_policy_text("Role.", "Team.");
        assert!(policy.starts_with("Role.\nTeam.\n\nWork only on the delegated objective."));
    }
}
