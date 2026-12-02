//! Pure-Rust `compat` domain module (domain 17 of 17 in `tofu-core-utils`).

pub mod anthropic;
pub mod common;
pub mod json_fmt;
pub mod openai;
pub mod platform;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    // Shared compat request/attribution/thinking ops (_common.py)
    "cmp_answer_rows",
    "cmp_attribution_unknowable",
    "cmp_responding_models",
    "cmp_apply_common_cfg",
    "cmp_extract_effort",
    "cmp_apply_thinking_cfg",
    "cmp_apply_tools_defaults",
    // Anthropic Messages API translator ops (anthropic.py)
    "cmp_anthropic_stop_reason",
    "cmp_anthropic_terminal_stop_reason",
    "cmp_anthropic_system_to_text",
    "cmp_translate_anthropic_request",
    "cmp_anthropic_content_blocks",
    "cmp_build_anthropic_response",
    "cmp_anthropic_sse_event",
    "cmp_anthropic_error_frame",
    "cmp_anthropic_terminal_frames",
    // OpenAI Chat Completions & projection ops (openai.py + openai_projection.py)
    "cmp_openai_finish_reason",
    "cmp_project_completion_usage",
    "cmp_openai_completion_chunk",
    "cmp_translate_openai_request",
    "cmp_validate_client_tools",
    "cmp_build_direct_openai_response",
    "cmp_openai_assistant_message",
    "cmp_openai_model_attribution",
    "cmp_build_openai_response",
    "cmp_openai_error_frames",
    "cmp_openai_terminal_frames",
    "cmp_openai_native_event_frame",
    "cmp_models_payload",
    // Pure platform argv / quoting / path / shlex ops (_platform.py)
    "cmp_get_shell_args",
    "cmp_powershell_args",
    "cmp_process_name_argv",
    "cmp_is_network_mount",
    "cmp_shlex_split",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "cmp_answer_rows" => common::op_answer_rows(payload),
        "cmp_attribution_unknowable" => common::op_attribution_unknowable(payload),
        "cmp_responding_models" => common::op_responding_models(payload),
        "cmp_apply_common_cfg" => common::op_apply_common_cfg(payload),
        "cmp_extract_effort" => common::op_extract_effort(payload),
        "cmp_apply_thinking_cfg" => common::op_apply_thinking_cfg(payload),
        "cmp_apply_tools_defaults" => common::op_apply_tools_defaults(payload),
        "cmp_anthropic_stop_reason" => anthropic::op_stop_reason(payload),
        "cmp_anthropic_terminal_stop_reason" => anthropic::op_terminal_stop_reason(payload),
        "cmp_anthropic_system_to_text" => anthropic::op_system_to_text(payload),
        "cmp_translate_anthropic_request" => anthropic::translate_anthropic_request(payload),
        "cmp_anthropic_content_blocks" => anthropic::op_content_blocks(payload),
        "cmp_build_anthropic_response" => anthropic::build_anthropic_response(payload),
        "cmp_anthropic_sse_event" => anthropic::op_sse_event(payload),
        "cmp_anthropic_error_frame" => anthropic::op_error_frame(payload),
        "cmp_anthropic_terminal_frames" => anthropic::build_anthropic_terminal_frames(payload),
        "cmp_openai_finish_reason" => openai::op_finish_reason(payload),
        "cmp_project_completion_usage" => openai::op_project_completion_usage(payload),
        "cmp_openai_completion_chunk" => openai::op_completion_chunk(payload),
        "cmp_translate_openai_request" => openai::translate_openai_request(payload),
        "cmp_validate_client_tools" => openai::op_validate_client_tools(payload),
        "cmp_build_direct_openai_response" => openai::build_direct_openai_response(payload),
        "cmp_openai_assistant_message" => openai::op_assistant_message(payload),
        "cmp_openai_model_attribution" => openai::model_attribution(payload),
        "cmp_build_openai_response" => openai::build_openai_response(payload),
        "cmp_openai_error_frames" => openai::op_error_frames(payload),
        "cmp_openai_terminal_frames" => openai::op_terminal_frames(payload),
        "cmp_openai_native_event_frame" => openai::op_native_event_frame(payload),
        "cmp_models_payload" => openai::op_models_payload(payload),
        "cmp_get_shell_args" => platform::op_get_shell_args(payload),
        "cmp_powershell_args" => platform::op_powershell_args(payload),
        "cmp_process_name_argv" => platform::op_process_name_argv(payload),
        "cmp_is_network_mount" => platform::op_is_network_mount(payload),
        "cmp_shlex_split" => platform::op_shlex_split(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown compat op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn all_op_names_have_cmp_prefix_and_dispatch() {
        let mut state = RpcState::new();
        for &op in OP_NAMES {
            assert!(op.starts_with("cmp_"), "op missing cmp_ prefix: {op}");
            // Dispatching with empty object should never report "unknown compat op".
            if let Err(err) = dispatch(&mut state, op, &json!({})) {
                assert!(
                    !err.message.starts_with("unknown compat op:"),
                    "op listed in OP_NAMES but not dispatched: {op}"
                );
            }
        }
        let err = dispatch(&mut state, "cmp_nonexistent", &json!({})).unwrap_err();
        assert!(err.message.contains("unknown compat op"));
    }

    #[test]
    fn translators_agree_on_shared_cfg_subset() {
        let mut state = RpcState::new();
        let req = json!({
            "body": {
                "model": "claude-x",
                "temperature": 0.3,
                "max_tokens": 512,
                "top_p": 0.8,
                "tools": [{"name": "t"}],
                "tool_choice": "auto",
                "messages": [{"role": "user", "content": "hi"}]
            },
            "is_claude_opus_47": false,
            "is_claude": true
        });
        let o = dispatch(&mut state, "cmp_translate_openai_request", &req).unwrap();
        let a = dispatch(&mut state, "cmp_translate_anthropic_request", &req).unwrap();
        for key in [
            "model",
            "preset",
            "temperature",
            "maxTokens",
            "topP",
            "tools",
            "toolChoice",
            "searchMode",
            "fetchEnabled",
            "mcpEnabled",
            "thinkingEnabled",
        ] {
            assert_eq!(o["cfg"].get(key), a["cfg"].get(key), "diverged on {key}");
        }
    }
}
