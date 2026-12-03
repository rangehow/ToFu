//! Pure-Rust `feishu` domain module (`fs_*` RPC operations).

mod authority;
mod commands;
mod conversation;
mod events;
mod messaging;
mod pipeline;
mod startup;
mod state;
mod user_state;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    "fs_parse_allowed_users",
    "fs_apply_config",
    "fs_evaluate_sender",
    "fs_sender_identity",
    "fs_match_registered_projects",
    "fs_session_init_config",
    "fs_validate_user_id",
    "fs_session_op",
    "fs_command_route",
    "fs_command_parse",
    "fs_command_format",
    "fs_menu_command",
    "fs_parse_message_event",
    "fs_parse_menu_event",
    "fs_strip_mentions",
    "fs_verify_signature",
    "fs_dedup_check",
    "fs_split_message",
    "fs_plan_send_text",
    "fs_prepare_exchange",
    "fs_build_exchange_task",
    "fs_pipeline_validate_input",
    "fs_pipeline_prepare_run",
    "fs_pipeline_finalize_run",
    "fs_pipeline_tool_scope",
    "fs_select_session_route",
    "fs_connection_status",
    "fs_connection_loop_step",
    "fs_extract_saved_config_block",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "fs_parse_allowed_users" => state::op_parse_allowed_users(payload),
        "fs_apply_config" => state::op_apply_config(payload),
        "fs_evaluate_sender" => authority::op_evaluate_sender(payload),
        "fs_sender_identity" => authority::op_sender_identity(payload),
        "fs_match_registered_projects" => authority::op_match_registered_projects(payload),
        "fs_session_init_config" => user_state::op_session_init_config(payload),
        "fs_validate_user_id" => user_state::op_validate_user_id(payload),
        "fs_session_op" => user_state::op_session_op(payload),
        "fs_command_route" => commands::op_command_route(payload),
        "fs_command_parse" => commands::op_command_parse(payload),
        "fs_command_format" => commands::op_command_format(payload),
        "fs_menu_command" => commands::op_menu_command(payload),
        "fs_parse_message_event" => events::op_parse_message_event(payload),
        "fs_parse_menu_event" => events::op_parse_menu_event(payload),
        "fs_strip_mentions" => events::op_strip_mentions(payload),
        "fs_verify_signature" => events::op_verify_signature(payload),
        "fs_dedup_check" => events::op_dedup_check(payload),
        "fs_split_message" => messaging::op_split_message(payload),
        "fs_plan_send_text" => messaging::op_plan_send_text(payload),
        "fs_prepare_exchange" => conversation::op_prepare_exchange(payload),
        "fs_build_exchange_task" => conversation::op_build_exchange_task(payload),
        "fs_pipeline_validate_input" => pipeline::op_pipeline_validate_input(payload),
        "fs_pipeline_prepare_run" => pipeline::op_pipeline_prepare_run(payload),
        "fs_pipeline_finalize_run" => pipeline::op_pipeline_finalize_run(payload),
        "fs_pipeline_tool_scope" => pipeline::op_pipeline_tool_scope(payload),
        "fs_select_session_route" => startup::op_select_session_route(payload),
        "fs_connection_status" => startup::op_connection_status(payload),
        "fs_connection_loop_step" => startup::op_connection_loop_step(payload),
        "fs_extract_saved_config_block" => startup::op_extract_saved_config_block(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown feishu op: {op}"
        ))),
    }
}

pub(crate) fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

pub(crate) fn opt_bool(payload: &Value, key: &str) -> Option<bool> {
    payload.get(key).and_then(Value::as_bool)
}

pub(crate) fn opt_i64(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(Value::as_i64)
}

pub(crate) fn opt_str_vec(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn char_len(s: &str) -> usize {
    s.chars().count()
}

pub(crate) fn char_slice_prefix(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

pub(crate) fn normpath_posix(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let initial_slashes = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".."
            || (initial_slashes == 0 && comps.is_empty())
            || comps.last().copied() == Some("..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let mut out = "/".repeat(initial_slashes);
    out.push_str(&comps.join("/"));
    if out.is_empty() {
        ".".to_owned()
    } else {
        out
    }
}

pub(crate) fn normpath_basename(path: &str) -> String {
    let norm = normpath_posix(path);
    norm.rsplit('/').next().unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn all_op_names_have_fs_prefix_and_dispatch() {
        let mut rpc_state = RpcState::new();
        for &op in OP_NAMES {
            assert!(op.starts_with("fs_"), "op {op} must start with fs_");
            let res = dispatch(&mut rpc_state, op, &json!({}));
            if let Err(err) = res {
                assert!(
                    !err.message.contains("unknown feishu op"),
                    "op {op} was not wired in dispatch"
                );
            }
        }
        let unknown = dispatch(&mut rpc_state, "fs_does_not_exist", &json!({})).unwrap_err();
        assert!(unknown.message.contains("unknown feishu op"));
    }

    #[test]
    fn normpath_basename_matches_posixpath() {
        assert_eq!(normpath_basename("/a/b/proj"), "proj");
        assert_eq!(normpath_basename("/a/b/proj/"), "proj");
        assert_eq!(normpath_basename("/a/b/c/../proj"), "proj");
        assert_eq!(normpath_basename("/"), "");
        assert_eq!(normpath_basename("proj/"), "proj");
    }
}
