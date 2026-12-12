//! Gate a bounded batch before any effect entry, using the shared limit rule.
use crate::engine::limits::evaluate_local_limit_reason;
use crate::engine::types::ToolCall;
use serde_json::{json, Value};
use tofu_resource_fabric::workspace::WORKSPACE_URI_PREFIX;

pub(in crate::engine) const EXHAUSTED: &str = "execution_tool_budget_exhausted";
pub(in crate::engine) const UNAVAILABLE: &str = "execution_tool_unavailable_with_budget";

pub(in crate::engine) fn advertises(name: &str) -> bool {
    name == "read_file"
}

pub(super) fn refusal(
    max_tool_calls: u64,
    admitted: u64,
    calls: &[ToolCall],
) -> Option<&'static str> {
    let limits = json!({"max_tool_calls":max_tool_calls});
    if let Some(reason) = evaluate_local_limit_reason(&limits, 0, admitted, calls.len() as u64, 0.0)
    {
        return Some(reason);
    }
    calls
        .iter()
        .any(|call| !is_flat_read(call))
        .then_some(UNAVAILABLE)
}

fn is_flat_read(call: &ToolCall) -> bool {
    if !advertises(&call.name) {
        return false;
    }
    serde_json::from_str::<Value>(&call.arguments).is_ok_and(|args| {
        args.get("reads").is_none()
            && args.get("paths").is_none()
            && args["path"].as_str().is_some_and(|path| {
                !path.trim().is_empty() && !path.starts_with(WORKSPACE_URI_PREFIX)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_flat_batches_and_rejects_nested_or_batched_read_shapes() {
        let call = |name: &str, arguments: Value| ToolCall {
            id: name.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_string(),
        };
        let read = call("read_file", json!({"path":"owned.txt"}));
        assert_eq!(refusal(1, 0, std::slice::from_ref(&read)), None);
        assert_eq!(refusal(1, 1, std::slice::from_ref(&read)), Some(EXHAUSTED));
        assert_eq!(refusal(1, 0, &[read.clone(), read]), Some(EXHAUSTED));
        for call in [
            call("spawn_agents", json!({})),
            call("execute_tools", json!({})),
            call("read_files", json!({"paths":["first","second"]})),
            call(
                "read_file",
                json!({"path":"first","paths":["first","second"]}),
            ),
            call(
                "read_file",
                json!({"path":"tofu://workspace/remote/file.txt"}),
            ),
        ] {
            assert_eq!(refusal(1, 0, &[call]), Some(UNAVAILABLE));
        }
    }
}
