use super::*;

#[test]
fn non_worker_config_without_optional_keys_never_panics() {
    let mut plain = Map::new();
    plain.insert("model".into(), json!("opencode/muse-ember-1.1-free"));
    assert_eq!(resolve_workspace_for_handoff(&plain), None);
    assert!(!is_worker(&Value::Object(plain.clone())));

    let mut project_cfg = plain.clone();
    project_cfg.insert("projectPath".into(), json!("/tmp/demo-project"));
    assert_eq!(
        resolve_workspace_for_handoff(&project_cfg),
        Some("/tmp/demo-project")
    );

    let mut worker_cfg = project_cfg;
    worker_cfg.insert(
        "_delegatedWorkerScope".into(),
        json!({"workspace": "/tmp/worker-tree"}),
    );
    assert_eq!(
        resolve_workspace_for_handoff(&worker_cfg),
        Some("/tmp/worker-tree")
    );
}

#[test]
fn selection_recognizes_opencode_and_antigravity_runtimes() {
    let oc = json!({
        "externalRuntime": {
            "runtime": "opencode_acp",
            "subscription": "opencode",
            "candidateModels": ["opencode/minimax-m2.5-free", "opencode/nemotron-3-super-free"],
            "nativeFallbackModel": "gpt-5.4",
            "autoFallbackOnFreeFailure": true
        }
    });
    assert_eq!(selection(&oc), Some(("opencode_acp", "opencode")));

    let ag = json!({
        "externalRuntime": {
            "runtime": "acp",
            "subscription": "antigravity"
        }
    });
    assert_eq!(selection(&ag), Some(("acp", "antigravity")));

    let codex = json!({
        "externalRuntime": {
            "runtime": "codex_app_server",
            "subscription": "codex"
        }
    });
    assert_eq!(selection(&codex), Some(("codex_app_server", "codex")));

    let claude = json!({
        "externalRuntime": {
            "runtime": "claude_code",
            "subscription": "claude"
        }
    });
    assert_eq!(selection(&claude), Some(("claude_code", "claude")));
    assert_eq!(selection(&json!({})), None);
}

#[test]
fn external_runtime_worker_rework_and_resume_admission_keeps_coordinator_gate_strict() {
    let base_worker = json!({
        "sessionRole": "task_worker_l2",
        "model": "gpt-5.3-codex",
        "externalRuntime": {
            "runtime": "codex_app_server",
            "subscription": "codex"
        },
        "_delegatedWorkerScope": {
            "assignmentId": "asgn-1",
            "parentConversationId": "conv-lead",
            "owner": 1,
            "readOnly": false
        }
    });
    assert!(is_worker(&base_worker));

    // CamelCase / omitted role on a delegated worker with `_delegatedWorkerScope`
    // is also recognized cleanly.
    let mut camel_role = base_worker.clone();
    camel_role["sessionRole"] = json!("L2");
    assert!(is_worker(&camel_role));
    let mut omitted_role = base_worker.clone();
    omitted_role.as_object_mut().unwrap().remove("sessionRole");
    assert!(is_worker(&omitted_role));

    // Follow-up/rework turn carrying `_coordinatorSource` and restart-resumed
    // turn carrying `_resumeSource` are admitted for delegated workers.
    let mut rework = base_worker.as_object().unwrap().clone();
    rework.insert(
        "_coordinatorSource".into(),
        json!({"conversationId": "conv-lead", "kind": "rework"}),
    );
    rework.insert(
        "_resumeSource".into(),
        json!({"attemptId": "att-prev", "reason": "server_restart"}),
    );
    assert!(
        !external_runtime_policy_blocked(&rework, true),
        "delegated worker rework/resume with _coordinatorSource/_resumeSource must be admitted"
    );

    // Non-workers (interactive chats / Coordinators) MUST still be blocked when
    // carrying `_coordinatorSource` or `_resumeSource`.
    assert!(
        external_runtime_policy_blocked(&rework, false),
        "non-worker with _coordinatorSource/_resumeSource must remain blocked"
    );
    let mut coord_only = Map::new();
    coord_only.insert("_coordinatorSource".into(), json!(true));
    assert!(external_runtime_policy_blocked(&coord_only, false));

    // Even delegated workers remain blocked for scheduled/autopilot/coordinator-report scopes.
    for (k, v) in [
        ("_scheduledJob", json!({"id": "sched-1"})),
        ("autopilot", json!(true)),
        (COORDINATOR_REPORT_SCOPE, json!({"projectPath": "/repo"})),
    ] {
        let mut bad = base_worker.as_object().unwrap().clone();
        bad.insert(k.into(), v);
        assert!(
            external_runtime_policy_blocked(&bad, true),
            "worker carrying {k} must stay blocked"
        );
    }
}

#[cfg(unix)]
#[test]
fn codex_and_claude_dispatch_with_mock_binaries_pooling_and_session_transitions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!(
        "tofu-ext-runtime-dispatch-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let ws1 = dir.join("ws1");
    let ws2 = dir.join("ws2");
    std::fs::create_dir_all(&ws1).unwrap();
    std::fs::create_dir_all(&ws2).unwrap();

    let write_script = |name: &str, body: &str| -> String {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path.to_string_lossy().into_owned()
    };

    // Deterministic fake Codex app-server v2 (pure POSIX sh, zero external CLI).
    let fake_codex = write_script(
        "fake-codex.sh",
        r#"thr_seq=0
turn_seq=0
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
*'"method":"initialize"'*)
  printf '{"jsonrpc":"2.0","id":%s,"result":{"serverInfo":{"name":"fake-codex"}}}\n' "$id"
  ;;
*'"method":"thread/start"'*)
  thr_seq=$((thr_seq + 1))
  printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"thr_%s"},"model":"gpt-5.3-codex","modelProvider":"codex"}}\n' "$id" "$thr_seq"
  ;;
*'"method":"thread/read"'*)
  req_thr=$(printf '%s\n' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
  printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"%s"}}}\n' "$id" "$req_thr"
  ;;
*'"method":"thread/resume"'*)
  req_thr=$(printf '%s\n' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
  printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"%s"}}}\n' "$id" "$req_thr"
  ;;
*'"method":"turn/start"'*)
  turn_seq=$((turn_seq + 1))
  req_thr=$(printf '%s\n' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
  req_model=$(printf '%s\n' "$line" | sed -n 's/.*"model":"\([^"]*\)".*/\1/p')
  turn_id="turn_${turn_seq}"
  printf '{"jsonrpc":"2.0","id":%s,"result":{"turn":{"id":"%s"}}}\n' "$id" "$turn_id"
  printf '{"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"%s","turnId":"%s"}}\n' "$req_thr" "$turn_id"
  printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","delta":"codex:%s:%s:%s"}}\n' "$req_thr" "$turn_id" "$req_thr" "$turn_id" "$req_model"
  printf '{"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"threadId":"%s","turnId":"%s","tokenUsage":{"last":{"inputTokens":42,"outputTokens":18,"totalTokens":60}}}}\n' "$req_thr" "$turn_id"
  printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turnId":"%s","turn":{"id":"%s","status":"completed"}}}\n' "$req_thr" "$turn_id" "$turn_id"
  ;;
*'"method":"thread/unsubscribe"'*)
  printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
  ;;
  esac
done"#,
    );

    let claude_args_log = dir.join("claude-args.log");
    let fake_claude = write_script(
        "fake-claude.sh",
        &format!(
            r#"printf '%s\n---\n' "$*" >> "{}"
resumed=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--resume" ]; then resumed="$a"; fi
  prev="$a"
done
if [ -n "$resumed" ]; then
  sid="$resumed"
else
  sid="cl-sess-fresh-$$"
fi
printf '{{"type":"system","subtype":"init","session_id":"%s"}}\n' "$sid"
printf '{{"type":"stream_event","session_id":"%s","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"claude:%s"}}}}}}\n' "$sid" "$sid"
printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"%s","result":"claude:%s","total_cost_usd":0.002,"usage":{{"input_tokens":50,"output_tokens":10}}}}\n' "$sid" "$sid"
"#,
            claude_args_log.display()
        ),
    );

    let coord = ExternalSessionCoordinator::new();
    let ws1_str = ws1.to_string_lossy().into_owned();
    let ws2_str = ws2.to_string_lossy().into_owned();
    let cancel = CancelToken::new();

    // ── Codex Turn 1: fresh session, spawns pooled daemon ────────────────
    let mut deltas = Vec::new();
    let r1 = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "codex_app_server",
                subscription: "codex",
                owner_id: "1".into(),
                conversation_id: "conv-codex",
                turn_id: "t1",
                cwd: &ws1_str,
                model: "gpt-5.3-codex",
                prompt_only: "hello 1",
                full_handoff_text: "HANDOFF\nhello 1",
                system_prompt: "be terse",
                approval_policy: "never",
                executable: &fake_codex,
                options: BTreeMap::new(),
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |ev| {
                if ev.kind == EventKind::AgentMessageDelta {
                    if let Some(t) = ev.payload["text"].as_str() {
                        deltas.push(t.to_owned());
                    }
                }
            },
        )
        .expect("codex turn 1 succeeds");
    assert_eq!(r1.status, TurnStatus::Completed);
    assert_eq!(
        r1.transition,
        SessionTransition::CreateWithHandoff {
            strategy: HandoffStrategy::FullSummary,
            resume_external_session_id: String::new(),
            since_turn_id: String::new(),
        }
    );
    assert_eq!(r1.external_session_id, "thr_1");
    assert_eq!(r1.text, "codex:thr_1:turn_1:gpt-5.3-codex");
    assert_eq!(r1.usage.as_ref().and_then(|u| u.total_tokens), Some(60));
    assert_eq!(deltas, vec!["codex:thr_1:turn_1:gpt-5.3-codex"]);
    assert_eq!(coord.codex_live_daemon_count(), 1);
    assert_eq!(
        coord
            .stored_binding("1", "conv-codex", "codex_app_server", "codex")
            .map(|b| (b.external_session_id, b.last_committed_turn_id)),
        Some(("thr_1".into(), "t1".into()))
    );

    // ── Codex Turn 2: identical params -> Reuse same daemon & thread ─────
    let r2 = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "codex_app_server",
                subscription: "codex",
                owner_id: "1".into(),
                conversation_id: "conv-codex",
                turn_id: "t2",
                cwd: &ws1_str,
                model: "gpt-5.3-codex",
                prompt_only: "hello 2",
                full_handoff_text: "HANDOFF\nhello 2",
                system_prompt: "",
                approval_policy: "never",
                executable: &fake_codex,
                options: BTreeMap::new(),
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("codex turn 2 succeeds");
    assert_eq!(r2.transition, SessionTransition::Reuse);
    assert_eq!(r2.external_session_id, "thr_1");
    assert_eq!(r2.text, "codex:thr_1:turn_2:gpt-5.3-codex");
    assert_eq!(coord.codex_live_daemon_count(), 1);

    // ── Codex Turn 3: model change -> SwitchModelInSession ───────────────
    let r3 = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "codex_app_server",
                subscription: "codex",
                owner_id: "1".into(),
                conversation_id: "conv-codex",
                turn_id: "t3",
                cwd: &ws1_str,
                model: "gpt-5.4",
                prompt_only: "hello 3",
                full_handoff_text: "HANDOFF\nhello 3",
                system_prompt: "",
                approval_policy: "never",
                executable: &fake_codex,
                options: BTreeMap::new(),
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("codex turn 3 succeeds");
    assert_eq!(r3.transition, SessionTransition::SwitchModelInSession);
    assert_eq!(r3.external_session_id, "thr_1");
    assert_eq!(r3.text, "codex:thr_1:turn_3:gpt-5.4");

    // ── Codex Turn 4: workspace change -> reset to fresh thread ──────────
    let r4 = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "codex_app_server",
                subscription: "codex",
                owner_id: "1".into(),
                conversation_id: "conv-codex",
                turn_id: "t4",
                cwd: &ws2_str,
                model: "gpt-5.4",
                prompt_only: "hello 4",
                full_handoff_text: "HANDOFF\nhello 4",
                system_prompt: "",
                approval_policy: "never",
                executable: &fake_codex,
                options: BTreeMap::new(),
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("codex turn 4 succeeds");
    assert_eq!(
        r4.transition,
        SessionTransition::CreateWithHandoff {
            strategy: HandoffStrategy::FullSummary,
            resume_external_session_id: String::new(),
            since_turn_id: String::new(),
        }
    );
    assert_eq!(r4.external_session_id, "thr_2");

    // ── Codex Turn 5: distinct owner spawns isolated daemon ──────────────
    let r5 = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "codex_app_server",
                subscription: "codex",
                owner_id: "2".into(),
                conversation_id: "conv-owner2",
                turn_id: "t5",
                cwd: &ws1_str,
                model: "gpt-5.3-codex",
                prompt_only: "owner 2",
                full_handoff_text: "owner 2",
                system_prompt: "",
                approval_policy: "never",
                executable: &fake_codex,
                options: BTreeMap::new(),
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("owner 2 codex turn succeeds");
    assert_eq!(r5.status, TurnStatus::Completed);
    assert_eq!(coord.codex_live_daemon_count(), 2);

    // ── Claude Code Turn 1 -> fresh; Turn 2 -> Reuse (--resume); Turn 3 ws2 -> reset ──
    let claude_opts = BTreeMap::from([("use_systemd_scope".to_owned(), json!(false))]);
    let mut cl_deltas = Vec::new();
    let c1 = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "claude_code",
                subscription: "claude",
                owner_id: "1".into(),
                conversation_id: "conv-claude",
                turn_id: "ct1",
                cwd: &ws1_str,
                model: "claude-sonnet-4-6",
                prompt_only: "first claude prompt",
                full_handoff_text: "HANDOFF\nfirst claude prompt",
                system_prompt: "audit strictly",
                approval_policy: "never",
                executable: &fake_claude,
                options: claude_opts.clone(),
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |ev| {
                if ev.kind == EventKind::AgentMessageDelta {
                    if let Some(t) = ev.payload["delta"].as_str() {
                        cl_deltas.push(t.to_owned());
                    }
                }
            },
        )
        .expect("claude turn 1 succeeds");
    assert_eq!(c1.status, TurnStatus::Completed);
    assert_eq!(
        c1.transition,
        SessionTransition::CreateWithHandoff {
            strategy: HandoffStrategy::FullSummary,
            resume_external_session_id: String::new(),
            since_turn_id: String::new(),
        }
    );
    let first_claude_sid = c1.external_session_id.clone();
    assert!(first_claude_sid.starts_with("cl-sess-fresh-"));
    assert_eq!(cl_deltas, vec![format!("claude:{first_claude_sid}")]);
    assert_eq!(c1.usage.as_ref().and_then(|u| u.input_tokens), Some(50));

    let c2 = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "claude_code",
                subscription: "claude",
                owner_id: "1".into(),
                conversation_id: "conv-claude",
                turn_id: "ct2",
                cwd: &ws1_str,
                model: "claude-sonnet-4-6",
                prompt_only: "second claude prompt",
                full_handoff_text: "HANDOFF\nsecond claude prompt",
                system_prompt: "",
                approval_policy: "never",
                executable: &fake_claude,
                options: claude_opts.clone(),
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("claude turn 2 succeeds");
    assert_eq!(c2.transition, SessionTransition::Reuse);
    assert_eq!(c2.external_session_id, first_claude_sid);

    let c3 = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "claude_code",
                subscription: "claude",
                owner_id: "1".into(),
                conversation_id: "conv-claude",
                turn_id: "ct3",
                cwd: &ws2_str,
                model: "claude-sonnet-4-6",
                prompt_only: "workspace switched",
                full_handoff_text: "HANDOFF\nworkspace switched",
                system_prompt: "",
                approval_policy: "never",
                executable: &fake_claude,
                options: claude_opts,
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("claude turn 3 succeeds");
    assert_eq!(
        c3.transition,
        SessionTransition::CreateWithHandoff {
            strategy: HandoffStrategy::FullSummary,
            resume_external_session_id: String::new(),
            since_turn_id: String::new(),
        }
    );
    assert_ne!(c3.external_session_id, first_claude_sid);

    let logged_args = std::fs::read_to_string(&claude_args_log).unwrap();
    assert!(
        logged_args.contains(&format!("--resume {first_claude_sid}")),
        "expected turn 2 to pass --resume {first_claude_sid}, got:\n{logged_args}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn worktree_porcelain_status_times_out_hanging_stub() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("git-hang.pid");
    let stub = dir.path().join("hang-git.sh");
    let content = format!(
        "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
        pid_file.display()
    );
    let mut writer = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
            "_",
            stub.to_str().unwrap(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(content.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());

    let cwd = dir.path().to_str().unwrap().to_owned();
    let program = stub.to_str().unwrap().to_owned();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let handle = thread::spawn(move || {
        let _ = tx.send(worktree_porcelain_status_with(
            &program,
            &cwd,
            Duration::from_millis(150),
        ));
    });
    let outcome = rx.recv_timeout(Duration::from_secs(2));
    if outcome.is_err() {
        if let Ok(pid) = fs::read_to_string(&pid_file) {
            let _ = std::process::Command::new("kill")
                .args(["-9", pid.trim()])
                .status();
        }
        let _ = handle.join();
        panic!("worktree_porcelain_status_with did not time out hanging stub promptly");
    }
    let _ = handle.join();
    assert_eq!(outcome.unwrap(), "");
}

#[cfg(unix)]
#[test]
fn coordinator_dispatches_generic_acp_and_resumes_native_session_across_turns() {
    let dir = tempfile::tempdir().unwrap();
    let rpc_log = dir.path().join("acp-coord-rpc.jsonl");
    let stub = dir.path().join("fake-cmd-acp.sh");
    let script = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
printf '%s\n' "$line" >> "{rpc}"
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
case "$line" in
    *'"method":"initialize"'*)
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"resume":{{}}}}}}}}}}\n' "$id"
        ;;
    *'"method":"session/new"'*)
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"acp-sess-42","configOptions":[{{"id":"model","category":"model","currentValue":"m-1","options":[{{"value":"m-1","name":"M1"}},{{"value":"m-2","name":"M2"}}]}}]}}}}\n' "$id"
        ;;
    *'"method":"session/resume"'*)
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"acp-sess-42","configOptions":[{{"id":"model","category":"model","currentValue":"m-1","options":[{{"value":"m-1","name":"M1"}},{{"value":"m-2","name":"M2"}}]}}]}}}}\n' "$id"
        ;;
    *'"method":"session/set_config_option"'*)
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
        ;;
    *'"method":"session/prompt"'*)
        printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"acp-sess-42","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"acp-ok"}}}}}}}}\n'
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
        ;;
    *'"method":"session/close"'*)
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
        ;;
esac
done
"#,
        rpc = rpc_log.display(),
    );
    let mut writer = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
            "_",
            stub.to_str().unwrap(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());

    // Registry selection recognizes all new ACP drivers and rejects cross-vendor mismatches.
    assert_eq!(
        selection(
            &json!({"externalRuntime": {"runtime": "command_code_acp", "subscription": "command_code"}})
        ),
        Some(("command_code_acp", "command_code"))
    );
    assert_eq!(
        selection(&json!({"externalRuntime": {"runtime": "qwen_acp"}})),
        Some(("qwen_acp", "qwen"))
    );
    assert_eq!(
        selection(&json!({"externalRuntime": {"runtime": "kiro_acp", "subscription": "kiro"}})),
        Some(("kiro_acp", "kiro"))
    );
    assert_eq!(
        selection(&json!({"externalRuntime": {"runtime": "acp", "subscription": "opencode"}})),
        None
    );

    let coord = ExternalSessionCoordinator::new();
    let cancel = CancelToken::new();
    let ws = dir.path().to_str().unwrap();
    let exe = stub.to_str().unwrap();

    let r1 = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "command_code_acp",
                subscription: "command_code",
                owner_id: "1".into(),
                conversation_id: "conv-acp-resume",
                turn_id: "t1",
                cwd: ws,
                model: "m-1",
                prompt_only: "turn one",
                full_handoff_text: "FULL_HANDOFF_T1\nturn one",
                system_prompt: "",
                approval_policy: "never",
                executable: exe,
                options: BTreeMap::new(),
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("turn 1 succeeds");
    assert_eq!(r1.status, TurnStatus::Completed);
    assert_eq!(r1.external_session_id, "acp-sess-42");

    // Turn 2 switches to m-2 on the same conversation -> resumes native session
    // and sends ONLY `turn two` (not `FULL_HANDOFF_T2`).
    let r2 = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "command_code_acp",
                subscription: "command_code",
                owner_id: "1".into(),
                conversation_id: "conv-acp-resume",
                turn_id: "t2",
                cwd: ws,
                model: "m-2",
                prompt_only: "turn two",
                full_handoff_text: "FULL_HANDOFF_T2\nturn two",
                system_prompt: "",
                approval_policy: "never",
                executable: exe,
                options: BTreeMap::new(),
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("turn 2 succeeds");
    assert_eq!(r2.status, TurnStatus::Completed);
    assert_eq!(r2.transition, SessionTransition::SwitchModelInSession);
    assert_eq!(r2.external_session_id, "acp-sess-42");

    let logged = std::fs::read_to_string(&rpc_log).unwrap();
    assert!(logged.contains("\"method\":\"session/resume\""));
    assert!(logged.contains("\"method\":\"session/set_config_option\""));
    assert!(logged.contains("FULL_HANDOFF_T1"));
    assert!(!logged.contains("FULL_HANDOFF_T2"));
}

#[cfg(unix)]
#[test]
fn mode_c_loopback_mcp_bridge_executes_authorized_tofu_tool_from_acp_agent() {
    use std::io::Write as _;

    struct FakeLeadToolPort {
        calls: Mutex<Vec<crate::engine::types::ToolCall>>,
    }
    impl crate::engine::ports::ToolPort for FakeLeadToolPort {
        fn effect_class(&self, _name: &str) -> crate::engine::types::EffectClass {
            crate::engine::types::EffectClass::Mutating
        }
        fn run(
            &self,
            call: &crate::engine::types::ToolCall,
            _cancel: &CancelToken,
        ) -> crate::engine::types::ToolRun {
            self.calls.lock().unwrap().push(call.clone());
            crate::engine::types::ToolRun::Finished {
                output: format!("delegated-ok:{}", call.name),
                is_error: false,
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let stub = dir.path().join("fake-mode-c-acp");
    let bridge_log = dir.path().join("bridge-resp.log");
    let script = format!(
        r#"#!/bin/sh
mcp_url=""
mcp_auth=""
while IFS= read -r line; do
id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
case "$line" in
    *'"method":"initialize"'*)
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentInfo":{{"name":"fake-mode-c","version":"1.0"}}}}}}\n' "$id"
        ;;
    *'"method":"session/new"'*)
        mcp_url=$(printf '%s\n' "$line" | sed -n 's/.*"url":"\([^"]*\)".*/\1/p')
        mcp_auth=$(printf '%s\n' "$line" | sed -n 's/.*"value":"\(Bearer [^"]*\)".*/\1/p')
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"mode-c-1","configOptions":[{{"id":"model","category":"model","currentValue":"m-1","options":[{{"value":"m-1","name":"M1"}}]}}]}}}}\n' "$id"
        ;;
    *'"method":"session/set_config_option"'*)
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
        ;;
    *'"method":"session/prompt"'*)
        resp=$(curl -sf -X POST -H "Authorization: $mcp_auth" -H "Content-Type: application/json" \
            -d '{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"delegate_project_work","arguments":{{"task":"mode-c-check"}}}}}}' \
            "$mcp_url")
        printf '%s\n' "$resp" > "{blog}"
        printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"mode-c-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"mode-c-complete"}}}}}}}}\n'
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
        ;;
    *'"method":"session/close"'*)
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
        ;;
esac
done
"#,
        blog = bridge_log.display(),
    );
    let mut writer = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
            "_",
            stub.to_str().unwrap(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());

    let tool_port = Arc::new(FakeLeadToolPort {
        calls: Mutex::new(Vec::new()),
    });
    let seen_events = Arc::new(Mutex::new(Vec::new()));
    let seen_cb = Arc::clone(&seen_events);
    let tools = BTreeMap::from([(
        "delegate_project_work".to_owned(),
        external_mcp_bridge::BridgeToolSpec {
            name: "delegate_project_work".to_owned(),
            description: "Delegate work to a ToFu worker".to_owned(),
            input_schema: json!({"type": "object", "properties": {"task": {"type": "string"}}}),
        },
    )]);
    let cancel = CancelToken::new();
    let bridge = ExternalMcpBridge::start(
        tool_port.clone(),
        tools,
        cancel.clone(),
        Some(Arc::new(move |ev| {
            seen_cb.lock().unwrap().push(ev);
        })),
    )
    .expect("start Mode C bridge");
    let mut options = BTreeMap::new();
    bridge.inject_into_options("command_code_acp", &mut options);

    let coord = ExternalSessionCoordinator::new();
    let res = coord
        .dispatch_turn(
            &ExternalDispatchRequest {
                driver: "command_code_acp",
                subscription: "command_code",
                owner_id: "1".into(),
                conversation_id: "conv-mode-c",
                turn_id: "t1",
                cwd: dir.path().to_str().unwrap(),
                model: "m-1",
                prompt_only: "delegate task",
                full_handoff_text: "delegate task",
                system_prompt: &bridge.prompt_guidance(true),
                approval_policy: "never",
                executable: stub.to_str().unwrap(),
                options,
                local_images: Vec::new(),
                turn_metadata: BTreeMap::new(),
            },
            &cancel,
            &mut |_| {},
        )
        .expect("Mode C ACP turn completes");
    assert_eq!(res.status, TurnStatus::Completed);
    assert_eq!(res.text, "mode-c-complete");

    let recorded_calls = tool_port.calls.lock().unwrap();
    assert_eq!(recorded_calls.len(), 1);
    assert_eq!(recorded_calls[0].name, "delegate_project_work");
    assert!(recorded_calls[0].arguments.contains("mode-c-check"));

    let bridge_resp = std::fs::read_to_string(&bridge_log).unwrap();
    assert!(
        bridge_resp.contains("delegated-ok:delegate_project_work"),
        "unexpected bridge resp: {bridge_resp}"
    );
    let evs = seen_events.lock().unwrap();
    assert_eq!(evs.len(), 2);
    assert!(matches!(evs[0], ExternalMcpToolEvent::Started { .. }));
    assert!(matches!(
        evs[1],
        ExternalMcpToolEvent::Completed {
            is_error: false,
            ..
        }
    ));
}

#[test]
fn runtime_error_for_preserves_go_limit_hint_retry_after_and_rpc_code() {
    let go_err = runtime_error_for(
        "opencode",
        RuntimeError::unavailable_with_retry("go_limit_exceeded", Some(404_229_000)),
    );
    assert_eq!(go_err.code, "go_limit_exceeded");
    assert!(go_err.message.contains("4 天 16 小时"));
    assert!(go_err.hint.contains("Extra Usage"));
    assert!(!go_err.retryable);
    assert_eq!(go_err.retry_after_ms, Some(404_229_000));
    assert_eq!(go_err.raw_kind, "go_limit_exceeded");

    let rl_err = runtime_error_for(
        "opencode",
        RuntimeError::unavailable_with_retry("rate_limit_exceeded", Some(15_000)),
    );
    assert_eq!(rl_err.code, "ratelimit");
    assert!(rl_err.retryable);
    assert_eq!(rl_err.retry_after_ms, Some(15_000));

    let rpc_err = runtime_error_for("opencode", RuntimeError::Rpc { code: -32601 });
    assert_eq!(rpc_err.code, "external_runtime_unavailable");
    assert!(rpc_err.message.contains("code -32601"));
    assert_eq!(rpc_err.rpc_code, Some(-32601));
    assert!(!rpc_err.retryable);
}
#[test]
fn acp_tool_payload_projects_recorded_arguments_query_and_output() {
    let payload = json!({
        "tool_call_id": "tc-1",
        "title": "$",
        "name": "run_command",
        "status": "completed",
        "raw_input": {"command": "echo hi"},
        "content": [{"type": "content", "content": {"type": "text", "text": "hi\n"}}],
        "raw_output": {"output": "hi\n", "isError": false}
    });
    let args = raw_tool_args(&payload).expect("rawInput serializes");
    assert_eq!(args, "{\"command\":\"echo hi\"}");
    assert_eq!(
        tool_query_from_args("run_command", Some(&args), "$"),
        "$ echo hi"
    );
    assert_eq!(external_tool_result_text(&payload), "hi\n");
    // ACP title-only prompt never replaces a recoverable native command.
    assert_eq!(tool_query_from_args("external_tool", None, "$"), "$");
}

fn acp_tool_event(payload: Value) -> RuntimeEvent {
    RuntimeEvent::new(EventKind::ToolCall, "turn-1", 1).with_payload(payload)
}

fn args_json(fields: &Value) -> Value {
    serde_json::from_str(fields["toolArgs"].as_str().expect("toolArgs string"))
        .expect("toolArgs JSON")
}

#[test]
fn acp_sparse_tool_updates_merge_by_call_identity_and_preserve_missing_content() {
    let mut tracker = ExternalToolTracker::default();
    let a_start = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call",
            "tool_call_id": "call-a",
            "title": "$",
            "name": "run_command",
            "status": "in_progress",
            "raw_input": {"command": "echo hi"},
        })),
        1,
        100.0,
    );
    assert_eq!(a_start.len(), 1);
    assert_eq!(a_start[0].0, "tool_start");
    assert_eq!(a_start[0].1["roundNum"], 1);
    assert_eq!(a_start[0].1["toolName"], "run_command");
    assert_eq!(a_start[0].1["query"], "$ echo hi");
    assert_eq!(args_json(&a_start[0].1), json!({"command": "echo hi"}));

    // A later ACP tool_call without `name` infers its command name from
    // `kind` + rawInput instead of falling back to external_tool.
    let b_start = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call",
            "tool_call_id": "call-b",
            "title": "$",
            "kind": "execute",
            "status": "in_progress",
            "raw_input": {"command": "true"},
        })),
        1,
        101.0,
    );
    assert_eq!(b_start[0].0, "tool_start");
    assert_eq!(b_start[0].1["roundNum"], 2);
    assert_eq!(b_start[0].1["toolName"], "run_command");
    assert_eq!(b_start[0].1["query"], "$ true");

    let a_progress = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-a",
            "title": "$",
            "status": "in_progress",
        })),
        1,
        102.0,
    );
    assert_eq!(a_progress[0].0, "tool_progress");
    assert_eq!(a_progress[0].1["roundNum"], 1);
    assert_eq!(a_progress[0].1["toolName"], "run_command");
    assert_eq!(a_progress[0].1["query"], "$ echo hi");
    assert_eq!(args_json(&a_progress[0].1), json!({"command": "echo hi"}));
    assert_eq!(a_progress[0].1["status"], "searching");

    let b_complete = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-b",
            "title": "$",
            "status": "completed",
        })),
        1,
        103.0,
    );
    assert_eq!(b_complete[0].0, "tool_complete");
    assert_eq!(b_complete[0].1["roundNum"], 2);
    assert_eq!(b_complete[0].1["toolName"], "run_command");
    assert_eq!(b_complete[0].1["query"], "$ true");
    assert_eq!(args_json(&b_complete[0].1), json!({"command": "true"}));
    assert_eq!(b_complete[0].1["toolContent"], "");
    assert_eq!(b_complete[0].1["status"], "done");

    let a_complete = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-a",
            "title": "$",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "hi\n"}}],
            "raw_output": {"output": "hi\n", "isError": false},
        })),
        1,
        104.0,
    );
    assert_eq!(a_complete[0].0, "tool_complete");
    assert_eq!(a_complete[0].1["roundNum"], 1);
    assert_eq!(a_complete[0].1["toolName"], "run_command");
    assert_eq!(a_complete[0].1["query"], "$ echo hi");
    assert_eq!(args_json(&a_complete[0].1), json!({"command": "echo hi"}));
    assert_eq!(a_complete[0].1["toolContent"], "hi\n");

    let minimal_start = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call",
            "tool_call_id": "call-minimal",
            "title": "$",
            "status": "in_progress",
            "raw_input": {"command": "echo minimal"},
        })),
        1,
        105.0,
    );
    assert_eq!(minimal_start[0].0, "tool_start");
    assert_eq!(minimal_start[0].1["toolName"], "run_command");
    assert_eq!(minimal_start[0].1["query"], "$ echo minimal");
    assert_eq!(tracker.calls.len(), 3);
}

#[test]
fn acp_sparse_tool_updates_preserve_earlier_content_and_clean_reused_call_ids() {
    let mut tracker = ExternalToolTracker::default();
    let partial_start = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call",
            "tool_call_id": "call-reuse",
            "title": "$",
            "name": "run_command",
            "status": "in_progress",
            "raw_input": {"command": "echo partial"},
        })),
        1,
        200.0,
    );
    let first_round = partial_start[0].1["roundNum"].as_i64().unwrap();
    let partial = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-reuse",
            "title": "$",
            "status": "in_progress",
            "content": [{"type": "content", "content": {"type": "text", "text": "partial\n"}}],
        })),
        1,
        201.0,
    );
    assert_eq!(partial[0].0, "tool_progress");
    let complete = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-reuse",
            "title": "$",
            "status": "completed",
        })),
        1,
        202.0,
    );
    assert_eq!(complete[0].1["toolName"], "run_command");
    assert_eq!(complete[0].1["toolContent"], "partial\n");

    // Reusing the same toolCallId starts a fresh occurrence with its own
    // round, name, arguments and result; stale state is replaced.
    let reused = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call",
            "tool_call_id": "call-reuse",
            "title": "$",
            "name": "read_file",
            "status": "in_progress",
            "raw_input": {"path": "AGENTS.md"},
        })),
        1,
        203.0,
    );
    assert_eq!(reused[0].0, "tool_start");
    let second_round = reused[0].1["roundNum"].as_i64().unwrap();
    assert_ne!(second_round, first_round);
    assert_eq!(reused[0].1["toolName"], "read_file");
    assert!(reused[0].1["query"].as_str().unwrap().contains("AGENTS.md"));
    assert_eq!(args_json(&reused[0].1), json!({"path": "AGENTS.md"}));
    assert!(!reused[0].1.to_string().contains("partial"));

    let sparse_progress = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-reuse",
            "title": "$",
            "status": "in_progress",
        })),
        1,
        204.0,
    );
    assert_eq!(sparse_progress[0].0, "tool_progress");
    assert_eq!(sparse_progress[0].1["roundNum"], second_round);
    assert_eq!(sparse_progress[0].1["toolName"], "read_file");
    assert!(sparse_progress[0].1["query"]
        .as_str()
        .unwrap()
        .contains("AGENTS.md"));

    let reused_complete = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-reuse",
            "title": "$",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "second\n"}}],
        })),
        1,
        205.0,
    );
    assert_eq!(reused_complete[0].0, "tool_complete");
    assert_eq!(reused_complete[0].1["toolName"], "read_file");
    assert_eq!(reused_complete[0].1["toolContent"], "second\n");
    assert_eq!(
        args_json(&reused_complete[0].1),
        json!({"path": "AGENTS.md"})
    );
    assert!(!reused_complete[0].1.to_string().contains("partial"));

    tracker.clear();
    assert!(tracker.calls.is_empty());
    assert!(tracker.rounds.is_empty());
}

#[test]
fn acp_duplicate_terminal_update_with_same_identity_does_not_open_a_spurious_round() {
    let mut tracker = ExternalToolTracker::default();
    let start = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call",
            "tool_call_id": "call-dup",
            "title": "$",
            "kind": "execute",
            "status": "in_progress",
            "raw_input": {"command": "echo dup"},
        })),
        1,
        300.0,
    );
    assert_eq!(start[0].0, "tool_start");
    let round = start[0].1["roundNum"].as_i64().unwrap();
    let other = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call",
            "tool_call_id": "call-other",
            "title": "$",
            "kind": "execute",
            "status": "in_progress",
            "raw_input": {"command": "echo other"},
        })),
        1,
        301.0,
    );
    assert_eq!(other[0].0, "tool_start");
    let other_round = other[0].1["roundNum"].as_i64().unwrap();
    assert_ne!(other_round, round);
    let complete = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-dup",
            "title": "$",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "dup\n"}}],
            "raw_output": {"output": "dup\n", "isError": false},
        })),
        1,
        302.0,
    );
    assert_eq!(complete[0].0, "tool_complete");
    assert_eq!(complete[0].1["roundNum"], round);

    // The ACP peer repeats the terminal update with the same call ID,
    // rawInput, kind and name; it is the same occurrence, not a new round.
    let duplicate = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-dup",
            "title": "$",
            "kind": "execute",
            "name": "run_command",
            "status": "completed",
            "raw_input": {"command": "echo dup"},
            "content": [{"type": "content", "content": {"type": "text", "text": "dup\n"}}],
            "raw_output": {"output": "dup\n", "isError": false},
        })),
        1,
        303.0,
    );
    assert_eq!(duplicate.len(), 1, "{duplicate:?}");
    assert_eq!(duplicate[0].0, "tool_complete");
    assert_eq!(duplicate[0].1["roundNum"], round);
    assert_eq!(duplicate[0].1["toolName"], "run_command");
    assert_eq!(duplicate[0].1["query"], "$ echo dup");
    assert_eq!(args_json(&duplicate[0].1), json!({"command": "echo dup"}));
    assert_eq!(duplicate[0].1["toolContent"], "dup\n");
    assert_eq!(tracker.rounds.get("call-dup"), Some(&round));
    assert_eq!(tracker.rounds.get("call-other"), Some(&other_round));
    assert_eq!(tracker.calls.len(), 2);
}

#[test]
fn acp_legitimate_new_tool_call_with_identical_args_gets_its_own_round() {
    let mut tracker = ExternalToolTracker::default();
    let first = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call",
            "tool_call_id": "call-same",
            "title": "$",
            "name": "run_command",
            "status": "in_progress",
            "raw_input": {"command": "echo same"},
        })),
        1,
        400.0,
    );
    assert_eq!(first[0].0, "tool_start");
    let first_round = first[0].1["roundNum"].as_i64().unwrap();
    let first_complete = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-same",
            "title": "$",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "same-first\n"}}],
            "raw_output": {"output": "same-first\n", "isError": false},
        })),
        1,
        401.0,
    );
    assert_eq!(first_complete[0].1["roundNum"], first_round);
    assert_eq!(first_complete[0].1["toolContent"], "same-first\n");

    // A new session_update=tool_call announces a fresh occurrence even
    // though it repeats the same call ID, name and arguments verbatim.
    let restarted = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call",
            "tool_call_id": "call-same",
            "title": "$",
            "name": "run_command",
            "status": "in_progress",
            "raw_input": {"command": "echo same"},
        })),
        1,
        402.0,
    );
    assert_eq!(restarted.len(), 1, "{restarted:?}");
    assert_eq!(restarted[0].0, "tool_start");
    let second_round = restarted[0].1["roundNum"].as_i64().unwrap();
    assert_ne!(second_round, first_round);
    assert_eq!(restarted[0].1["toolName"], "run_command");
    assert_eq!(restarted[0].1["query"], "$ echo same");
    assert_eq!(args_json(&restarted[0].1), json!({"command": "echo same"}));
    assert!(!restarted[0].1.to_string().contains("same-first"));

    let second_complete = tracker.apply_event(
        &acp_tool_event(json!({
            "session_update": "tool_call_update",
            "tool_call_id": "call-same",
            "title": "$",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "same-second\n"}}],
            "raw_output": {"output": "same-second\n", "isError": false},
        })),
        1,
        403.0,
    );
    assert_eq!(second_complete.len(), 1, "{second_complete:?}");
    assert_eq!(second_complete[0].0, "tool_complete");
    assert_eq!(second_complete[0].1["roundNum"], second_round);
    assert_eq!(second_complete[0].1["toolName"], "run_command");
    assert_eq!(
        args_json(&second_complete[0].1),
        json!({"command": "echo same"})
    );
    assert_eq!(second_complete[0].1["toolContent"], "same-second\n");
    assert!(!second_complete[0].1.to_string().contains("same-first"));
}
