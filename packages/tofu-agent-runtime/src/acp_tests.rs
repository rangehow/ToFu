use super::*;
use crate::approval::ApprovalDecision;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[cfg(unix)]
fn write_mock_acp(dir: &Path, name: &str, body: &str) -> PathBuf {
    let script = dir.join(name);
    let content = format!("#!/bin/sh\n{body}\n");
    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
            "_",
            script.to_str().expect("utf8 script path"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn /bin/sh to write mock acp script");
    {
        let mut stdin = child.stdin.take().expect("script writer stdin");
        stdin
            .write_all(content.as_bytes())
            .expect("write mock acp script bytes");
    }
    let output = child.wait_with_output().expect("wait for script writer");
    assert!(
        output.status.success(),
        "failed to materialize mock acp script {}: {}",
        script.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    script
}

fn make_binding(
    driver: &str,
    executable: &Path,
    cwd: &Path,
    options: BTreeMap<String, Value>,
) -> RuntimeBinding {
    RuntimeBinding {
        runtime_instance_id: "acp-test".into(),
        driver: driver.into(),
        environment_id: "local".into(),
        executable: executable.to_string_lossy().into_owned(),
        cwd: cwd.to_string_lossy().into_owned(),
        model_provider: String::new(),
        options,
    }
}

#[test]
fn constructor_and_pure_parsers_cover_available_models_config_options_and_usage() {
    let bad = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "acp-1".into(),
        driver: "codex_app_server".into(),
        environment_id: "local".into(),
        executable: String::new(),
        cwd: String::new(),
        model_provider: String::new(),
        options: BTreeMap::new(),
    });
    assert_eq!(
        bad.err(),
        Some(RuntimeError::invalid(
            "expected an ACP external runtime driver"
        ))
    );

    let avail = json!({
        "models": {
            "currentModelId": "m-2",
            "availableModels": [
                {"modelId": "m-1", "name": "Model One"},
                {"modelId": "m-2"}
            ]
        }
    });
    assert_eq!(parse_current_model(&avail).as_deref(), Some("m-2"));
    let models = parse_models(&avail);
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "m-1");
    assert_eq!(models[0].name, "Model One");
    assert_eq!(models[1].id, "m-2");
    assert_eq!(models[1].name, "m-2");

    // Grouped configOptions catalog marks currentValue as default.
    let grouped = json!({
        "configOptions": [{
            "id": "model",
            "category": "model",
            "currentValue": "grp/b",
            "options": [
                {"label": "Group 1", "options": [{"value": "grp/a", "name": "A"}, {"value": "grp/b", "name": "B"}]},
                {"value": "flat/c", "name": "C"}
            ]
        }]
    });
    assert_eq!(parse_current_model(&grouped).as_deref(), Some("grp/b"));
    let g_models = parse_models(&grouped);
    assert_eq!(g_models.len(), 3);
    assert!(!g_models[0].is_default);
    assert!(g_models[1].is_default);
    assert_eq!(g_models[2].id, "flat/c");

    // parse_usage supports camelCase, snake_case, nested cost.amount, and rejects empty.
    assert_eq!(parse_usage(&json!({"usage": {}})), None);
    let u1 = parse_usage(&json!({
        "usage": {
            "inputTokens": 11,
            "outputTokens": 7,
            "totalTokens": 18,
            "cachedReadTokens": 4,
            "thoughtTokens": 3,
            "cost": {"amount": 0.002}
        }
    }))
    .unwrap();
    assert_eq!(u1.input_tokens, Some(11));
    assert_eq!(u1.output_tokens, Some(7));
    assert_eq!(u1.total_tokens, Some(18));
    assert_eq!(u1.cached_input_tokens, Some(4));
    assert_eq!(u1.reasoning_output_tokens, Some(3));
    assert_eq!(u1.cost_usd, Some(0.002));

    let u2 = parse_usage(&json!({
        "used": 99,
        "costUsd": 0.05
    }))
    .unwrap();
    assert_eq!(u2.total_tokens, Some(99));
    assert_eq!(u2.cost_usd, Some(0.05));
}

#[test]
fn probe_reports_driver_specific_missing_cli_issue() {
    let dir = tempfile::tempdir().unwrap();
    let mut agy = AcpRuntime::new(make_binding(
        DRIVER,
        &dir.path().join("missing-agy"),
        dir.path(),
        BTreeMap::new(),
    ))
    .unwrap();
    let p_agy = agy.probe();
    assert_eq!(p_agy.state, "missing_cli");
    assert_eq!(p_agy.issue, "antigravity_cli_missing");

    let mut oc = AcpRuntime::new(make_binding(
        OPENCODE_DRIVER,
        &dir.path().join("missing-opencode"),
        dir.path(),
        BTreeMap::new(),
    ))
    .unwrap();
    let p_oc = oc.probe();
    assert_eq!(p_oc.state, "missing_cli");
    assert_eq!(p_oc.issue, "opencode_cli_missing");
}

#[cfg(unix)]
#[test]
fn full_acp_lifecycle_probe_open_resume_fork_model_select_streaming_delete_logout_and_close() {
    let dir = tempfile::tempdir().unwrap();
    let log_file = dir.path().join("acp-requests.jsonl");
    let script = write_mock_acp(
        dir.path(),
        "fake-acp-full.sh",
        &format!(
            r#"while IFS= read -r line; do
    printf '%s\n' "$line" >> "{log}"
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"resume":{{}},"fork":{{}},"list":{{}},"delete":{{}}}},"auth":{{"logout":{{}}}},"_meta":{{"antigravity":{{"systemPrompt":{{"append":true}}}}}}}},"authMethods":[{{"id":"google-oauth","type":"agent"}}]}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-1","models":{{"currentModelId":"m-1","availableModels":[{{"modelId":"m-1","name":"M1"}},{{"modelId":"m-2","name":"M2"}}]}} }}}}\n' "$id"
            ;;
        *'"method":"session/set_model"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/resume"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-1","models":{{"currentModelId":"m-2","availableModels":[{{"modelId":"m-1","name":"M1"}},{{"modelId":"m-2","name":"M2"}}]}} }}}}\n' "$id"
            ;;
        *'"method":"session/fork"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"session":{{"sessionId":"s-fork-2"}}}}}}\n' "$id"
            ;;
        *'"method":"session/list"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessions":[{{"sessionId":"s-1"}}]}}}}\n' "$id"
            ;;
        *'"method":"session/delete"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/close"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"logout"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/prompt"'*)
            case "$line" in
                *'"text":"max-with-text"'*)
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"partial"}}}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"max_tokens"}}}}\n' "$id"
                    ;;
                *'"text":"max-empty"'*)
                    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"max_tokens"}}}}\n' "$id"
                    ;;
                *'"text":"server-cancel"'*)
                    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$id"
                    ;;
                *)
                    # Cross-session update must be ignored.
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-other","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"LEAK"}}}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"agent_thought_chunk","content":{{"type":"text","text":"thinking"}}}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"plan"}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"tool_call","toolCallId":"tc-1","title":"read","status":"running"}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"tool_call_update","toolCallId":"tc-1","title":"read","status":"completed"}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"current_mode_update"}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"usage_update","inputTokens":20,"outputTokens":5,"totalTokens":25}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"hello acp"}}}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
                    ;;
            esac
            ;;
    esac
done"#,
            log = log_file.display()
        ),
    );

    let mut rt = AcpRuntime::new(make_binding(
        DRIVER,
        &script,
        dir.path(),
        BTreeMap::from([("mcp_servers".into(), json!([]))]),
    ))
    .unwrap();

    let probe = rt.probe();
    assert_eq!(probe.state, "ready");
    assert_eq!(probe.models.len(), 2);
    let caps = probe.capabilities.unwrap();
    assert!(caps.supports_native_resume);
    assert!(caps.supports_native_fork);
    assert!(caps.supports_system_prompt);
    assert!(caps.supports_mcp);
    assert!(!caps.supports_native_compaction);
    assert!(rt.offers_agent_authentication("google-oauth"));
    assert!(!rt.offers_agent_authentication("other"));

    let session = rt
        .open_session(
            "conv-1",
            dir.path().to_str().unwrap(),
            &BTreeMap::from([("system_prompt".into(), json!("Keep replies short."))]),
        )
        .unwrap();
    assert_eq!(session.external_session_id, "s-1");

    // Switching to m-2 calls session/set_model; streaming captures all update kinds + usage_update fallback.
    let mut events = Vec::new();
    let req = TurnRequest {
        text: "hi".into(),
        model: "m-2".into(),
        workspace: dir.path().to_string_lossy().into_owned(),
        approval_policy: "never".into(),
        local_images: Vec::new(),
        metadata: BTreeMap::new(),
    };
    let res = rt
        .run_turn(&session, &req, &mut |ev| events.push(ev.clone()))
        .unwrap();
    assert_eq!(res.status, TurnStatus::Completed);
    assert_eq!(res.text, "hello acp");
    assert_eq!(res.turn_id, "s-1:1");
    assert_eq!(res.usage.as_ref().and_then(|u| u.total_tokens), Some(25));
    let kinds: Vec<EventKind> = events.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        vec![
            EventKind::Reasoning,
            EventKind::Plan,
            EventKind::ToolCall,
            EventKind::ToolCall,
            EventKind::Warning,
            EventKind::AgentMessageDelta,
            EventKind::TurnCompleted,
        ]
    );

    // max_tokens with text -> Completed with stop_reason metadata; empty -> Failed; cancelled -> Cancelled.
    // Every turn must receive a distinct monotonic turn_id.
    let max_ok = rt
        .run_turn(
            &session,
            &TurnRequest {
                text: "max-with-text".into(),
                ..req.clone()
            },
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(max_ok.status, TurnStatus::Completed);
    assert_eq!(max_ok.text, "partial");
    assert_eq!(max_ok.turn_id, "s-1:2");
    assert_eq!(
        max_ok.metadata.get("stop_reason"),
        Some(&json!("max_tokens"))
    );

    let max_fail = rt
        .run_turn(
            &session,
            &TurnRequest {
                text: "max-empty".into(),
                ..req.clone()
            },
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(max_fail.status, TurnStatus::Failed);
    assert_eq!(max_fail.turn_id, "s-1:3");
    assert_eq!(max_fail.error, "ACP turn stopped: max_tokens");

    let srv_cancel = rt
        .run_turn(
            &session,
            &TurnRequest {
                text: "server-cancel".into(),
                ..req.clone()
            },
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(srv_cancel.status, TurnStatus::Cancelled);
    assert_eq!(srv_cancel.turn_id, "s-1:4");

    // Resume, fork (nested session.sessionId + generation increment), list, delete, compact refusal, logout, close.
    let resumed = rt.resume(&session).unwrap();
    assert_eq!(resumed.external_session_id, "s-1");
    let forked = rt.fork(&session).unwrap();
    assert_eq!(forked.external_session_id, "s-fork-2");
    assert_eq!(forked.generation, 2);
    assert_eq!(
        rt.list_sessions(),
        Ok(json!({"sessions": [{"sessionId": "s-1"}]}))
    );
    assert_eq!(rt.delete_session(&session), Ok(()));
    assert_eq!(
        rt.compact(&session),
        Err(RuntimeError::unsupported("supports_native_compaction"))
    );
    assert_eq!(rt.logout(Duration::from_secs(5)), Ok(()));
    assert_eq!(rt.close_session(&session), Ok(()));
    rt.close();

    let recorded = std::fs::read_to_string(&log_file).unwrap();
    assert!(recorded.contains("\"systemPrompt\":{\"append\":\"Keep replies short.\"}"));
    assert!(recorded.contains("\"method\":\"session/set_model\""));
    assert!(recorded.contains("\"modelId\":\"m-2\""));
    assert!(recorded.contains("\"method\":\"logout\""));
}

#[cfg(unix)]
#[test]
fn auth_required_authenticate_and_probe_and_missing_capabilities_behave_per_contract() {
    let dir = tempfile::tempdir().unwrap();
    let auth_flag = dir.path().join("authed");
    let auth_script = write_mock_acp(
        dir.path(),
        "fake-acp-auth.sh",
        &format!(
            r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{}},"authMethods":[{{"id":"google-agent","type":"agent"}},{{"id":"browser-only","type":"browser"}}]}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            if [ -f "{flag}" ]; then
                printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-authed","models":{{"availableModels":[{{"modelId":"m-auth","name":"AuthModel"}}]}} }}}}\n' "$id"
            else
                printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32000,"message":"login required"}}}}\n' "$id"
            fi
            ;;
        *'"method":"authenticate"'*)
            : > "{flag}"
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/close"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
    esac
done"#,
            flag = auth_flag.display()
        ),
    );

    let mut rt = AcpRuntime::new(make_binding(
        DRIVER,
        &auth_script,
        dir.path(),
        BTreeMap::new(),
    ))
    .unwrap();
    let p0 = rt.probe();
    assert_eq!(p0.state, "login_required");
    assert_eq!(p0.issue, "runtime_auth_required");
    assert!(rt.offers_agent_authentication("google-agent"));
    assert!(!rt.offers_agent_authentication("browser-only"));

    // Unadvertised method returns login_required without calling authenticate.
    let p_skip = rt.authenticate_and_probe(
        "browser-only",
        Duration::from_secs(5),
        Instant::now() + Duration::from_secs(5),
    );
    assert_eq!(p_skip.state, "login_required");
    assert!(!auth_flag.exists());

    // Advertised method authenticates and re-probes into ready.
    let p_ready = rt.authenticate_and_probe(
        "google-agent",
        Duration::from_secs(5),
        Instant::now() + Duration::from_secs(5),
    );
    assert_eq!(p_ready.state, "ready");
    assert_eq!(p_ready.models.len(), 1);
    assert_eq!(p_ready.models[0].id, "m-auth");

    // Capabilities omitted from handshake refuse resume/fork/list/delete/logout cleanly.
    let session = rt
        .open_session("conv-a", dir.path().to_str().unwrap(), &BTreeMap::new())
        .unwrap();
    assert_eq!(
        rt.resume(&session),
        Err(RuntimeError::unsupported("supports_native_resume"))
    );
    assert_eq!(
        rt.fork(&session),
        Err(RuntimeError::unsupported("supports_native_fork"))
    );
    assert_eq!(
        rt.list_sessions(),
        Err(RuntimeError::unsupported("session/list"))
    );
    assert_eq!(
        rt.delete_session(&session),
        Err(RuntimeError::unsupported("session/delete"))
    );
    assert_eq!(
        rt.logout(Duration::from_secs(5)),
        Err(RuntimeError::unsupported("acp_logout"))
    );
    rt.close();

    // Unsupported protocolVersion fails initialize cleanly.
    let bad_proto = write_mock_acp(
        dir.path(),
        "bad-proto.sh",
        r#"IFS= read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":99,"agentCapabilities":{}}}\n' "$id""#,
    );
    let mut rt_bad = AcpRuntime::new(make_binding(
        DRIVER,
        &bad_proto,
        dir.path(),
        BTreeMap::new(),
    ))
    .unwrap();
    let p_bad = rt_bad.probe();
    assert_eq!(p_bad.state, "unavailable");
    assert_eq!(p_bad.issue, "runtime_protocol_error");
    rt_bad.close();

    // Invalid mcp_servers (non-array) fails open_session with RuntimeError::InvalidInput.
    let mut rt_mcp = AcpRuntime::new(make_binding(
        DRIVER,
        &auth_script,
        dir.path(),
        BTreeMap::from([("mcp_servers".into(), json!({"not": "an array"}))]),
    ))
    .unwrap();
    assert_eq!(
        rt_mcp.open_session("c", dir.path().to_str().unwrap(), &BTreeMap::new()),
        Err(RuntimeError::invalid("mcp_servers must be an array"))
    );
    rt_mcp.close();
}

#[cfg(unix)]
#[test]
fn permission_forwarding_and_client_cancellation_send_expected_acp_frames() {
    let dir = tempfile::tempdir().unwrap();
    let cancel_log = dir.path().join("cancel.log");
    let perm_script = write_mock_acp(
        dir.path(),
        "fake-acp-perm.sh",
        &format!(
            r#"prompt_id=""
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-p"}}}}\n' "$id"
            ;;
        *'"method":"session/prompt"'*)
            prompt_id="$id"
            case "$line" in
                *'"text":"cancel-me"'*)
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-p","update":{{"sessionUpdate":"plan"}}}}}}\n'
                    ;;
                *)
                    printf '{{"jsonrpc":"2.0","id":801,"method":"session/request_permission","params":{{"sessionId":"s-p","toolCall":{{"toolCallId":"tc-9","title":"bash"}},"options":[{{"optionId":"opt-allow","kind":"allow_once","name":"Allow once"}},{{"optionId":"opt-always","kind":"allow_always","name":"Always"}},{{"optionId":"opt-deny","kind":"reject_once","name":"Deny"}}]}}}}\n'
                    ;;
            esac
            ;;
        *'"id":801'*)
            opt=$(printf '%s' "$line" | sed -n 's/.*"optionId":"\([^"]*\)".*/\1/p')
            printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-p","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"chosen=%s"}}}}}}}}\n' "$opt"
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$prompt_id"
            ;;
        *'"method":"session/cancel"'*)
            printf '%s\n' "$line" > "{}"
            ;;
    esac
done"#,
            cancel_log.display()
        ),
    );

    let mut rt = AcpRuntime::new(make_binding(
        OPENCODE_DRIVER,
        &perm_script,
        dir.path(),
        BTreeMap::from([("approval_mode".into(), json!("forward"))]),
    ))
    .unwrap();
    let session = rt
        .open_session("conv-p", dir.path().to_str().unwrap(), &BTreeMap::new())
        .unwrap();
    let handle = rt.cancel_handle().expect("cancel handle");
    let req = TurnRequest {
        text: "need approval".into(),
        model: String::new(),
        workspace: dir.path().to_string_lossy().into_owned(),
        approval_policy: "on-request".into(),
        local_images: Vec::new(),
        metadata: BTreeMap::new(),
    };
    let res = rt
        .run_turn(&session, &req, &mut |ev| {
            if ev.kind == EventKind::ApprovalRequested {
                assert_eq!(ev.payload["method"], json!("session/request_permission"));
                assert_eq!(ev.payload["summary"]["tool_call_id"], json!("tc-9"));
                let aid = ev.payload["approval_id"].as_u64().unwrap();
                assert!(handle
                    .resolve_approval(aid, ApprovalDecision::Select("opt-always".to_string())));
            }
        })
        .unwrap();
    assert_eq!(res.status, TurnStatus::Completed);
    assert_eq!(res.text, "chosen=opt-always");
    assert_eq!(res.turn_id, "s-p:1");

    // Trigger cancellation upon receiving the first streaming update.
    let cancel_req = TurnRequest {
        text: "cancel-me".into(),
        ..req
    };
    let cancel_res = rt
        .run_turn(&session, &cancel_req, &mut |ev| {
            if ev.kind == EventKind::Plan {
                handle.request_cancel();
            }
        })
        .unwrap();
    assert_eq!(cancel_res.status, TurnStatus::Cancelled);
    assert_eq!(cancel_res.turn_id, "s-p:2");
    let cancel_frame = std::fs::read_to_string(&cancel_log).unwrap();
    assert!(cancel_frame.contains("\"method\":\"session/cancel\""));
    assert!(cancel_frame.contains("\"sessionId\":\"s-p\""));
    rt.close();
}

#[cfg(unix)]
#[test]
fn cancellation_under_deadline_emits_session_cancel_and_closes_transport_without_bleed() {
    let dir = tempfile::tempdir().unwrap();
    let cancel_log = dir.path().join("deadline-cancel.log");
    let script = write_mock_acp(
        dir.path(),
        "fake-acp-deadline-cancel.sh",
        &format!(
            r#"prompt_id=""
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"sessionCapabilities":{{"resume":{{}}}}}}}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-dl"}}}}\n' "$id"
            ;;
        *'"method":"session/resume"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-dl"}}}}\n' "$id"
            ;;
        *'"method":"session/prompt"'*)
            prompt_id="$id"
            case "$line" in
                *'"text":"turn-1-cancel"'*)
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-dl","update":{{"sessionUpdate":"plan"}}}}}}\n'
                    ;;
                *'"text":"turn-2-clean"'*)
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-dl","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"fresh-turn-2"}}}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
                    ;;
            esac
            ;;
        *'"method":"session/cancel"'*)
            printf '%s\n' "$line" > "{}"
            # Emit a trailing frame that must NEVER bleed into a later turn.
            printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-dl","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"STALE_BLEED"}}}}}}}}\n'
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$prompt_id"
            ;;
    esac
done"#,
            cancel_log.display()
        ),
    );

    let mut rt =
        AcpRuntime::new(make_binding(DRIVER, &script, dir.path(), BTreeMap::new())).unwrap();
    let session = rt
        .open_session_until(
            Instant::now() + Duration::from_secs(5),
            "conv-dl",
            dir.path().to_str().unwrap(),
            &BTreeMap::new(),
        )
        .unwrap();
    let handle = rt.cancel_handle().expect("cancel handle");
    let req1 = TurnRequest {
        text: "turn-1-cancel".into(),
        model: String::new(),
        workspace: dir.path().to_string_lossy().into_owned(),
        approval_policy: "never".into(),
        local_images: Vec::new(),
        metadata: BTreeMap::new(),
    };
    let cancel_res = rt
        .with_request_deadline(Instant::now() + Duration::from_secs(5), |runtime| {
            runtime.run_turn(&session, &req1, &mut |ev| {
                if ev.kind == EventKind::Plan {
                    handle.request_cancel();
                }
            })
        })
        .unwrap();
    assert_eq!(cancel_res.status, TurnStatus::Cancelled);
    assert_eq!(cancel_res.turn_id, "s-dl:1");

    // session/cancel must be emitted even when request_deadline was set.
    let cancel_frame = std::fs::read_to_string(&cancel_log)
        .expect("session/cancel must be emitted under a request deadline");
    assert!(cancel_frame.contains("\"method\":\"session/cancel\""));
    assert!(cancel_frame.contains("\"sessionId\":\"s-dl\""));

    // Transport is closed after cancellation so no stale frame can bleed into a direct reuse.
    let req2 = TurnRequest {
        text: "turn-2-clean".into(),
        ..req1
    };
    assert_eq!(
        rt.run_turn(&session, &req2, &mut |_| {}),
        Err(RuntimeError::unavailable("agent_cli_closed"))
    );

    // Resuming boots a clean transport with a distinct monotonic turn_id and zero stale bleed.
    let resumed = rt
        .resume_session_until(Instant::now() + Duration::from_secs(5), &session)
        .unwrap();
    let res2 = rt.run_turn(&resumed, &req2, &mut |_| {}).unwrap();
    assert_eq!(res2.status, TurnStatus::Completed);
    assert_eq!(res2.text, "fresh-turn-2");
    assert!(!res2.text.contains("STALE_BLEED"));
    assert_ne!(res2.turn_id, cancel_res.turn_id);
    rt.close();
}

#[cfg(unix)]
#[test]
fn load_session_only_agent_resumes_via_session_load() {
    let dir = tempfile::tempdir().unwrap();
    let rpc_log = dir.path().join("load-only.jsonl");
    let script = write_mock_acp(
        dir.path(),
        "fake-acp-load-only.sh",
        &format!(
            r#"while IFS= read -r line; do
    printf '%s\n' "$line" >> "{rpc}"
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true}}}}}}\n' "$id"
            ;;
        *'"method":"session/load"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-loaded"}}}}\n' "$id"
            ;;
    esac
done"#,
            rpc = rpc_log.display()
        ),
    );
    let mut rt =
        AcpRuntime::new(make_binding(DRIVER, &script, dir.path(), BTreeMap::new())).unwrap();
    let prior = RuntimeSession {
        runtime_instance_id: "acp-test".into(),
        external_session_id: "s-loaded".into(),
        conversation_id: "conv-load".into(),
        environment_id: "local".into(),
        workspace_id: dir.path().to_string_lossy().into_owned(),
        generation: 1,
        metadata: BTreeMap::new(),
    };
    let resumed = rt
        .resume_session_until(Instant::now() + Duration::from_secs(5), &prior)
        .unwrap();
    assert_eq!(resumed.external_session_id, "s-loaded");
    rt.close();
    let recorded = std::fs::read_to_string(&rpc_log).unwrap();
    assert!(recorded.contains("\"method\":\"session/load\""));
    assert!(!recorded.contains("\"method\":\"session/resume\""));
}

#[cfg(unix)]
#[test]
fn generic_acp_drivers_auto_select_model_method_accept_custom_args_and_resume_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let args_log = dir.path().join("args.txt");
    let rpc_log = dir.path().join("rpc.jsonl");
    let script = write_mock_acp(
        dir.path(),
        "fake-generic-acp.sh",
        &format!(
            r#"printf '%s\n' "$*" > "{args}"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "{rpc}"
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"resume":{{}}}}}}}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"cmd-s1","configOptions":[{{"id":"model","category":"model","currentValue":"m-default","options":[{{"value":"m-default","name":"Default"}},{{"value":"m-fast","name":"Fast"}}]}}]}}}}\n' "$id"
            ;;
        *'"method":"session/resume"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"cmd-s1","configOptions":[{{"id":"model","category":"model","currentValue":"m-fast","options":[{{"value":"m-default","name":"Default"}},{{"value":"m-fast","name":"Fast"}}]}}]}}}}\n' "$id"
            ;;
        *'"method":"session/set_config_option"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/prompt"'*)
            printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"cmd-s1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"ok-acp"}}}}}}}}\n'
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
            ;;
        *'"method":"session/close"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
    esac
done"#,
            args = args_log.display(),
            rpc = rpc_log.display(),
        ),
    );

    // 1. Command Code ACP (`command_code_acp`) launches with `acp`, auto-detects
    //    `configOptions` and selects model via `session/set_config_option`.
    let mut rt1 = AcpRuntime::new(make_binding(
        "command_code_acp",
        &script,
        dir.path(),
        BTreeMap::new(),
    ))
    .unwrap();
    let sess = rt1
        .open_session_until(
            Instant::now() + Duration::from_secs(5),
            "conv-cmd",
            dir.path().to_str().unwrap(),
            &BTreeMap::new(),
        )
        .unwrap();
    assert_eq!(sess.external_session_id, "cmd-s1");
    assert_eq!(std::fs::read_to_string(&args_log).unwrap().trim(), "acp");
    let res1 = rt1
        .run_turn(
            &sess,
            &TurnRequest {
                text: "first".into(),
                model: "m-fast".into(),
                workspace: dir.path().to_string_lossy().into_owned(),
                approval_policy: "never".into(),
                local_images: Vec::new(),
                metadata: BTreeMap::new(),
            },
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(res1.status, TurnStatus::Completed);
    assert_eq!(res1.text, "ok-acp");
    rt1.close();

    // 2. A fresh `acp_custom` process with custom `acp_args` resumes `cmd-s1`
    //    via `resume_session_until` without calling `session/new`.
    let mut rt2 = AcpRuntime::new(make_binding(
        crate::registry::CUSTOM_ACP_DRIVER,
        &script,
        dir.path(),
        BTreeMap::from([("acp_args".into(), json!(["--acp", "--stdio"]))]),
    ))
    .unwrap();
    let resumed = rt2
        .resume_session_until(Instant::now() + Duration::from_secs(5), &sess)
        .unwrap();
    assert_eq!(resumed.external_session_id, "cmd-s1");
    assert_eq!(
        std::fs::read_to_string(&args_log).unwrap().trim(),
        "--acp --stdio"
    );
    rt2.close();

    let rpc_lines = std::fs::read_to_string(&rpc_log).unwrap();
    assert!(rpc_lines.contains("\"method\":\"session/set_config_option\""));
    assert!(rpc_lines.contains("\"method\":\"session/resume\""));
}

#[test]
fn acp_tool_updates_forward_raw_input_output_and_content() {
    let mut text = String::new();
    let mut seq = 0u64;
    let mut usage = None;
    let mut events = Vec::new();
    let mut push = |event: &RuntimeEvent| events.push(event.clone());
    let call = json!({"method":"session/update","params":{"sessionId":"s-1","update":{
        "sessionUpdate":"tool_call","toolCallId":"tc-1","title":"$","kind":"execute",
        "status":"in_progress","rawInput":{"command":"echo hi"}
    }}});
    notification(
        &call, "s-1", "turn-1", &mut text, &mut seq, &mut usage, &mut push,
    );
    let done = json!({"method":"session/update","params":{"sessionId":"s-1","update":{
        "sessionUpdate":"tool_call_update","toolCallId":"tc-1","title":"$",
        "status":"completed",
        "content":[{"type":"content","content":{"type":"text","text":"hi\n"}}],
        "rawOutput":{"output":"hi\n","isError":false}
    }}});
    notification(
        &done, "s-1", "turn-1", &mut text, &mut seq, &mut usage, &mut push,
    );
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].payload["session_update"], json!("tool_call"));
    assert_eq!(events[0].payload["raw_input"]["command"], json!("echo hi"));
    assert_eq!(events[0].payload["kind"], json!("execute"));
    assert_eq!(
        events[1].payload["session_update"],
        json!("tool_call_update")
    );
    assert_eq!(events[1].payload["raw_output"]["output"], json!("hi\n"));
    assert_eq!(
        events[1].payload["content"][0]["content"]["text"],
        json!("hi\n")
    );
}
