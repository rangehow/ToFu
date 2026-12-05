//! A late ACP reply cannot complete another request after a deadline expires.
#![cfg(unix)]

use serde_json::json;
use std::time::{Duration, Instant};
use tofu_agent_runtime::approval::ApprovalMode;
use tofu_agent_runtime::process::JsonLineProcess;

#[test]
fn an_expired_rpc_discards_its_late_response() {
    let child = r#"
while IFS= read -r frame; do
    case "$frame" in
        *'"method":"initialize"'*) ;;
        *'"method":"logout"'*)
            printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":"late-init"}'
            printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":"signed-out"}'
            ;;
        *) exit 70 ;;
    esac
done
"#;
    let cwd = std::env::current_dir().unwrap();
    let process = JsonLineProcess::spawn(
        "/bin/sh",
        &["-c".into(), child.into()],
        &cwd.to_string_lossy(),
        None,
        Some("2.0"),
        None,
        ApprovalMode::Deny,
    )
    .unwrap();
    let error = process
        .request_until(
            "initialize",
            json!({}),
            Instant::now() + Duration::from_millis(100),
        )
        .unwrap_err();
    assert_eq!(error.kind(), "agent_cli_request_timeout");
    let result = process
        .request_until("logout", json!({}), Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert_eq!(result, json!("signed-out"));
}
