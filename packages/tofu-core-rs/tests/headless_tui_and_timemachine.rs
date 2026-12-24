//! End-to-end behavioral regression tests for:
//! 1. Standalone `AgentRunner` in-memory L1 Context Ledger (100% OpenAI wire
//!    prefix immutability below high-water mark + deterministic L1 superseding
//!    tombstones + lossless `recall_span` recovery on sweep).
//! 2. Structured `tofu chat /compact` wired through `tofu-compaction`
//!    (`SUMMARY_SYSTEM_PROMPT`, preserving Modified Files, Errors & Blockers,
//!    Ruled Out / Dead Ends, plus lossless fallback when offline).
//! 3. Unified Shadow-Git Time Machine (`jsonl_session::SessionEntry.workspace_checkpoint_id`,
//!    `/diff`, `/rewind`, `/tree --sync-workspace`, `tofu run --diff/--rewind`,
//!    reusable `ShadowGitCheckpointService`, and zero pollution of real `.git`).
//! 4. Interactive TUI v2 (`MarkdownStreamFormatter`, colored inline diffs,
//!    `/` & `@path` fuzzy completion + confined injection, bottom status bar,
//!    non-TTY graceful degradation, real multi-turn SSE `--server`, and
//!    single-turn `SIGINT` cancellation that returns cleanly to the prompt).

use std::io::{Cursor, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_core_rs::engine::agent_runner::{
    synthesize_structured_compaction_fallback, AgentRunner, StandaloneRunConfig,
};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::headless_cli::{
    complete_slash_commands, execute_diff_command, execute_rewind_command,
    expand_at_file_references, fuzzy_match_workspace_paths, render_colored_unified_diff,
    render_edit_file_inline_diff, run_chat_cli_with_reader, run_headless_cli_code,
    ChatStatusMetrics, MarkdownStreamFormatter,
};
use tofu_core_rs::engine::jsonl_session::JsonlTreeSession;
use tofu_core_rs::engine::tools::checkpoint_git::WorkspaceCheckpointPort;
use tofu_core_rs::engine::tools::surface::ToolProfile;
use tofu_core_rs::engine::types::{Message, Role, ToolCall};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("tofu-tui-tm-{tag}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn spawn_mock_http_server(
    handler: impl Fn(usize, &str, &Value) -> (u16, &'static str, String) + Send + Sync + 'static,
    expected_requests: usize,
) -> (String, Arc<Mutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock server");
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);
    let idx = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(handler);

    let handle = thread::spawn(move || {
        listener.set_nonblocking(false).ok();
        for _ in 0..expected_requests {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(_) => break,
            };
            stream.set_read_timeout(Some(Duration::from_secs(15))).ok();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let hdrs = String::from_utf8_lossy(&raw[..pos]);
                                for line in hdrs.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(he) = header_end {
                            if raw.len() >= he + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let req_line = header_end
                .map(|he| {
                    String::from_utf8_lossy(&raw[..he])
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_owned()
                })
                .unwrap_or_default();
            let body = header_end
                .and_then(|he| {
                    let slice = &raw[he..raw.len().min(he + content_len)];
                    serde_json::from_slice::<Value>(slice).ok()
                })
                .unwrap_or(Value::Null);
            captured_bg.lock().unwrap().push(body.clone());
            let step = idx.fetch_add(1, Ordering::SeqCst);
            let (status, content_type, resp_body) = handler(step, &req_line, &body);
            let reason = if status == 200 { "OK" } else { "ERROR" };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    (
        format!("http://127.0.0.1:{}", addr.port()),
        captured,
        handle,
    )
}

fn openai_tool_call_sse(call_id: &str, name: &str, args: &Value) -> String {
    let args_str = serde_json::to_string(args).unwrap();
    let c1 = json!({
        "id": "chatcmpl-tool",
        "object": "chat.completion.chunk",
        "model": "mock-coder",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": { "name": name, "arguments": args_str }
                }]
            },
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": "chatcmpl-tool",
        "object": "chat.completion.chunk",
        "model": "mock-coder",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
        "usage": { "prompt_tokens": 500, "completion_tokens": 40, "total_tokens": 540 }
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

fn openai_text_sse(text: &str) -> String {
    let c1 = json!({
        "id": "chatcmpl-text",
        "object": "chat.completion.chunk",
        "model": "mock-coder",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": null
        }]
    });
    let c2 = json!({
        "id": "chatcmpl-text",
        "object": "chat.completion.chunk",
        "model": "mock-coder",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": {
            "prompt_tokens": 600,
            "completion_tokens": 30,
            "total_tokens": 630,
            "prompt_tokens_details": { "cached_tokens": 450 }
        }
    });
    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
}

#[test]
fn agent_runner_l1_ledger_keeps_openai_prefix_byte_identical_and_tombstones_superseded_reads() {
    let ws = unique_temp_dir("l1-ledger");
    // Create a file sized (~5.5 KB, ~1,450 tokens) so a single read stays
    // verbatim in L0 below `b_l0_high` (~2,457 tokens on a 10K context window),
    // keeping Round 1 -> Round 2 prefixes 100% byte-identical, while the
    // second read crosses `b_l0_high` and triggers the real high-water sweep
    // that tombstones the superseded Round-1 read into a 24-token
    // `SupersededReceipt`.
    let initial_body = (0..90)
        .map(|i| format!("pub fn line_{i:03}() -> usize {{ /* OLD_BODY_TOKEN */ {i} }}\n"))
        .collect::<String>();
    std::fs::write(ws.join("lib.rs"), &initial_body).unwrap();
    std::fs::write(ws.join("other.rs"), "pub fn helper() -> i32 { 42 }\n").unwrap();

    // Part A: Below watermark (200K window), multi-round OpenAI wire prefixes MUST
    // remain 100% byte-identical and emit ZERO `cache_control`.
    let (base_url_a, captured_a, server_a) = spawn_mock_http_server(
        move |step, _, _| {
            let sse = match step {
                0 => openai_tool_call_sse("c1", "read_file", &json!({"path": "other.rs"})),
                1 => openai_tool_call_sse(
                    "c2",
                    "edit_file",
                    &json!({"path": "other.rs", "target": "42", "replacement": "99"}),
                ),
                _ => openai_text_sse("Updated helper to 99."),
            };
            (200, "text/event-stream", sse)
        },
        3,
    );
    let mut cfg_a = StandaloneRunConfig::new(
        ws.clone(),
        "deepseek-v4.1-flash".into(),
        format!("{base_url_a}/v1"),
        "sk-test".into(),
    );
    cfg_a.context_window = Some(200_000);
    let runner_a = AgentRunner::new(cfg_a);
    let res_a = runner_a
        .run_turn(
            &[Message::text(
                Role::User,
                "Read other.rs and update 42 to 99.",
            )],
            None,
            None,
            &CancelToken::new(),
        )
        .expect("run_turn succeeds");
    server_a.join().unwrap();
    assert_eq!(res_a.output, "Updated helper to 99.");
    let reqs_a = captured_a.lock().unwrap();
    assert_eq!(reqs_a.len(), 3);
    for (r_idx, req) in reqs_a.iter().enumerate() {
        assert!(
            !req.to_string().contains("cache_control"),
            "OpenAI wire round {r_idx} must emit zero cache_control: {req}"
        );
    }
    for r in 1..reqs_a.len() {
        let prev_msgs = reqs_a[r - 1]["messages"].as_array().unwrap();
        let cur_msgs = reqs_a[r]["messages"].as_array().unwrap();
        assert!(cur_msgs.len() > prev_msgs.len());
        for (i, prev_m) in prev_msgs.iter().enumerate() {
            assert_eq!(
                serde_json::to_vec(prev_m).unwrap(),
                serde_json::to_vec(&cur_msgs[i]).unwrap(),
                "OpenAI prefix message[{i}] mutated between round {} and {}",
                r,
                r + 1
            );
        }
    }

    // Part B: Under a compact window (10K context, 2K max_tokens => b_hist ~4.1K,
    // b_l0_high ~2.4K), repeated full reads + edit of `lib.rs` sweep older rounds
    // into L1 and tombstone the superseded initial `read_file` into a 24-token
    // `SupersededReceipt` while `recall_span` still recovers verbatim content!
    let (base_url_b, captured_b, server_b) = spawn_mock_http_server(
        move |step, _, _| {
            let sse = match step {
                0 => openai_tool_call_sse("r1", "read_file", &json!({"path": "lib.rs"})),
                1 => openai_tool_call_sse(
                    "e1",
                    "edit_file",
                    &json!({
                        "path": "lib.rs",
                        "target": "pub fn line_000() -> usize { /* OLD_BODY_TOKEN */ 0 }",
                        "replacement": "pub fn line_000() -> usize { /* UPDATED_BODY_TOKEN */ 1000 }"
                    }),
                ),
                2 => openai_tool_call_sse("r2", "read_file", &json!({"path": "lib.rs"})),
                3 => openai_tool_call_sse("r3", "read_file", &json!({"path": "other.rs"})),
                _ => openai_text_sse("Completed with L1 ledger active."),
            };
            (200, "text/event-stream", sse)
        },
        5,
    );
    let mut cfg_b = StandaloneRunConfig::new(
        ws.clone(),
        "mock-coder".into(),
        format!("{base_url_b}/v1"),
        "sk-test".into(),
    );
    cfg_b.profile = ToolProfile::Full;
    cfg_b.context_window = Some(10_000);
    cfg_b.max_tokens = 2_048;
    let runner_b = AgentRunner::new(cfg_b);
    let res_b = runner_b
        .run_turn(
            &[Message::text(Role::User, "Read, edit, and re-read lib.rs.")],
            None,
            None,
            &CancelToken::new(),
        )
        .expect("run_turn with L1 sweep succeeds");
    server_b.join().unwrap();
    assert_eq!(res_b.output, "Completed with L1 ledger active.");

    // Full profile must expose `recall_span` and `rule_board` when ledger_active=true.
    assert!(
        res_b
            .wire_tools
            .iter()
            .any(|t| t["function"]["name"] == "recall_span"),
        "Full profile with active ledger must expose recall_span"
    );

    let reqs_b = captured_b.lock().unwrap();
    assert_eq!(reqs_b.len(), 5);
    // Below high-water mark (Round 2 -> Round 3): previously sent prefix stays
    // 100% byte-identical while `r1` remains verbatim in L0!
    {
        let r2_msgs = reqs_b[1]["messages"].as_array().unwrap();
        let r3_msgs = reqs_b[2]["messages"].as_array().unwrap();
        assert!(r3_msgs.len() > r2_msgs.len());
        for (i, prev_m) in r2_msgs.iter().enumerate() {
            assert_eq!(
                serde_json::to_vec(prev_m).unwrap(),
                serde_json::to_vec(&r3_msgs[i]).unwrap(),
                "pre-sweep prefix message[{i}] must stay byte-identical"
            );
        }
    }
    // After the high-water sweep triggered by `r2` (Round 4 -> Round 5):
    // post-sweep prefix stays 100% byte-identical again!
    {
        let r4_msgs = reqs_b[3]["messages"].as_array().unwrap();
        let r5_msgs = reqs_b[4]["messages"].as_array().unwrap();
        assert!(r5_msgs.len() > r4_msgs.len());
        for (i, prev_m) in r4_msgs.iter().enumerate() {
            assert_eq!(
                serde_json::to_vec(prev_m).unwrap(),
                serde_json::to_vec(&r5_msgs[i]).unwrap(),
                "post-sweep prefix message[{i}] must stay byte-identical"
            );
        }
    }
    let final_req_msgs = reqs_b[4]["messages"].as_array().unwrap();
    let stale_r1 = final_req_msgs
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "r1")
        .and_then(|m| m["content"].as_str())
        .expect("r1 tool result on final wire request");
    assert!(
        stale_r1.contains("SupersededReceipt"),
        "superseded round-1 read_file(lib.rs) must fold into a SupersededReceipt tombstone, got: {stale_r1}"
    );
    let meta = runner_b
        .context_ledger()
        .frame_meta(&runner_b.ledger_frame())
        .expect("ledger frame meta");
    assert!(
        !meta.pinned_tombstones.is_empty(),
        "ledger FrameMeta must record frozen pinned_tombstones"
    );
    let tombstoned_seq = *meta.pinned_tombstones.keys().next().unwrap();
    let recalled = runner_b
        .context_ledger()
        .recall_span(
            &runner_b.ledger_frame(),
            &json!({"seq_start": tombstoned_seq}),
        )
        .expect("lossless recall_span recovers tombstoned span");
    assert!(
        recalled.contains("OLD_BODY_TOKEN"),
        "recall_span must recover verbatim superseded file content: {recalled}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn tofu_chat_compact_uses_summary_system_prompt_and_preserves_errors_and_modified_files() {
    let ws = unique_temp_dir("chat-compact");
    std::fs::write(ws.join("auth.rs"), "pub fn login() -> bool { false }\n").unwrap();
    let session_path = ws.join("chat-compact.jsonl");

    let (base_url, captured, server) = spawn_mock_http_server(
        move |step, _, _| {
            let sse = match step {
                0 => openai_tool_call_sse("call_read", "read_file", &json!({"path": "auth.rs"})),
                1 => openai_tool_call_sse(
                    "call_edit",
                    "edit_file",
                    &json!({
                        "path": "auth.rs",
                        "target": "false",
                        "replacement": "true"
                    }),
                ),
                2 => openai_tool_call_sse(
                    "call_cmd",
                    "run_command",
                    &json!({
                        "command": "printf 'error[E0308]: mismatched types in auth.rs:1\\n'; exit 1"
                    }),
                ),
                3 => openai_text_sse(
                    "Edited auth.rs, but type check failed with E0308. [END_TURN: blocked]",
                ),
                // Step 4 is the `/compact` provider summary call using SUMMARY_SYSTEM_PROMPT.
                _ => openai_text_sse(
                    "<analysis>Private scratchpad must be stripped.</analysis>\n\
                     ### Objective\nFix login in auth.rs.\n\n\
                     ### Current Working State\n- Modified Files: `auth.rs`\n\n\
                     ### Errors & Blockers\n- `error[E0308]: mismatched types in auth.rs:1`\n\n\
                     ### Ruled Out / Dead Ends\n- Returning untyped literal failed check.\n\n\
                     ### Pending / Next Steps\n- Fix return type in auth.rs.",
                ),
            };
            (200, "text/event-stream", sse)
        },
        5,
    );

    std::env::set_var("TOFU_TEST_COMPACT_KEY", "sk-test-compact");
    let script = "Fix login in auth.rs and verify.\n/compact\n/exit\n";
    let mut cursor = Cursor::new(script.as_bytes());
    let code = run_chat_cli_with_reader(
        &[
            "--cwd".into(),
            ws.to_string_lossy().into_owned(),
            "--model".into(),
            "mock-coder".into(),
            "--provider-url".into(),
            format!("{base_url}/v1"),
            "--api-key-env".into(),
            "TOFU_TEST_COMPACT_KEY".into(),
            "--profile".into(),
            "minimal".into(),
            "--resume".into(),
            session_path.to_string_lossy().into_owned(),
        ],
        &mut cursor,
        false,
    );
    server.join().unwrap();
    assert_eq!(code, 0, "tofu chat with /compact must exit 0");

    // 1. Verify `/compact` sent `SUMMARY_SYSTEM_PROMPT` and tool evidence (NOT 200-char slicing).
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 5);
    let compact_msgs = reqs[4]["messages"].as_array().unwrap();
    let sys_text = compact_msgs[0]["content"].as_str().unwrap();
    assert!(
        sys_text.contains("### Current Working State")
            && sys_text.contains("### Errors & Blockers")
            && sys_text.contains("### Ruled Out / Dead Ends"),
        "/compact must use canonical tofu-compaction SUMMARY_SYSTEM_PROMPT: {sys_text}"
    );
    let user_payload = compact_msgs[1]["content"].as_str().unwrap();
    assert!(
        user_payload.contains("auth.rs") && user_payload.contains("E0308"),
        "/compact input must preserve tool evidence, modified paths, and error text: {user_payload}"
    );

    // 2. Verify persisted compaction summary strips <analysis> and keeps all structured sections.
    let reloaded = JsonlTreeSession::load(session_path.clone()).unwrap();
    let active = reloaded.active_branch_messages();
    assert_eq!(active.len(), 1);
    let summary_text = &active[0].content;
    assert!(
        !summary_text.contains("<analysis>"),
        "private <analysis> scratchpad must be stripped: {summary_text}"
    );
    assert!(summary_text.contains("### Current Working State"));
    assert!(summary_text.contains("auth.rs"));
    assert!(summary_text.contains("### Errors & Blockers"));
    assert!(summary_text.contains("E0308"));
    assert!(summary_text.contains("### Ruled Out / Dead Ends"));

    // 3. Verify offline deterministic fallback ALSO preserves modified files, errors, and dead ends.
    let mut asst1 = Message::text(Role::Assistant, "");
    asst1.tool_calls = vec![
        ToolCall {
            id: "c1".into(),
            name: "edit_file".into(),
            arguments: json!({"path": "src/payments.rs", "target": "a", "replacement": "b"})
                .to_string(),
        },
        ToolCall {
            id: "c2".into(),
            name: "run_command".into(),
            arguments: json!({"command": "cargo test"}).to_string(),
        },
    ];
    let fallback_history = vec![
        Message::text(
            Role::User,
            "Implement idempotent billing in src/payments.rs",
        ),
        asst1,
        Message::tool_result("c1", "Edited src/payments.rs"),
        Message::tool_result(
            "c2",
            "compiling...\nerror[E0599]: no method named `charge` found\n[exit code: 101]",
        ),
    ];
    let fallback = synthesize_structured_compaction_fallback(&fallback_history);
    assert!(fallback.contains("### Current Working State"), "{fallback}");
    assert!(fallback.contains("Modified Files"), "{fallback}");
    assert!(fallback.contains("src/payments.rs"), "{fallback}");
    assert!(fallback.contains("### Errors & Blockers"), "{fallback}");
    assert!(fallback.contains("E0599"), "{fallback}");
    assert!(fallback.contains("### Ruled Out / Dead Ends"), "{fallback}");

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn unified_time_machine_binds_checkpoints_to_session_tree_and_rewinds_without_dirtying_real_git() {
    let ws = unique_temp_dir("time-machine");
    let store_root = unique_temp_dir("time-machine-store");
    let session_path = store_root.join("tm-session.jsonl");

    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(&ws)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // Initialize a real git repo with a committed file AND a staged edit so we can
    // prove shadow-git checkpoints + rewinds NEVER mutate `.git/HEAD` or `.git/index`.
    git(&["init", "-b", "main"]);
    std::fs::write(ws.join("app.rs"), "pub fn version() -> u32 { 1 }\n").unwrap();
    git(&["add", "app.rs"]);
    git(&["commit", "-m", "initial"]);
    std::fs::write(ws.join("staged.rs"), "pub fn staged() -> bool { true }\n").unwrap();
    git(&["add", "staged.rs"]);

    let head_before = std::fs::read(ws.join(".git/HEAD")).unwrap();
    let index_before = std::fs::read(ws.join(".git/index")).unwrap();
    let status_before = git(&["status", "--porcelain"]);

    // Turn 1: edits app.rs (1 -> 2). Turn 2: edits app.rs (2 -> 3) and creates extra.rs.
    let (base_url, _, server) = spawn_mock_http_server(
        move |step, _, _| {
            let sse = match step {
                0 => openai_tool_call_sse("t1_r", "read_file", &json!({"path": "app.rs"})),
                1 => openai_tool_call_sse(
                    "t1_e",
                    "edit_file",
                    &json!({"path": "app.rs", "target": "{ 1 }", "replacement": "{ 2 }"}),
                ),
                2 => openai_text_sse("Bumped app.rs to version 2."),
                3 => openai_tool_call_sse(
                    "t2_e",
                    "edit_file",
                    &json!({"path": "app.rs", "target": "{ 2 }", "replacement": "{ 3 }"}),
                ),
                4 => openai_tool_call_sse(
                    "t2_w",
                    "write_file",
                    &json!({"path": "extra.rs", "content": "pub fn extra() {}\n"}),
                ),
                _ => openai_text_sse("Bumped app.rs to version 3 and created extra.rs."),
            };
            (200, "text/event-stream", sse)
        },
        6,
    );

    let mut cfg = StandaloneRunConfig::new(
        ws.clone(),
        "mock-coder".into(),
        format!("{base_url}/v1"),
        "sk-test".into(),
    );
    cfg.checkpoint_store_root = Some(store_root.clone());
    let mut runner = AgentRunner::new(cfg);
    let service = runner.checkpoint_service();
    let mut session =
        JsonlTreeSession::open_or_create(&session_path, &ws, "mock-coder", "minimal").unwrap();

    // Run Turn 1
    let u1 = Message::text(Role::User, "Bump app.rs to v2");
    let res1 = runner
        .run_turn(std::slice::from_ref(&u1), None, None, &CancelToken::new())
        .unwrap();
    let pre1 = res1
        .pre_turn_checkpoint
        .as_ref()
        .expect("Turn 1 pre-turn checkpoint")
        .id
        .clone();
    let post1 = res1
        .workspace_checkpoint
        .as_ref()
        .expect("Turn 1 post-turn checkpoint")
        .id
        .clone();
    let n_u1 = session
        .append_message_with_checkpoint(&u1, Some(pre1))
        .unwrap();
    let non_sys1: Vec<Message> = res1
        .outcome
        .messages
        .into_iter()
        .filter(|m| m.role != Role::System)
        .collect();
    let mut n_turn1_leaf = String::new();
    let new1: Vec<&Message> = non_sys1.iter().skip(1).collect();
    for (idx, m) in new1.iter().enumerate() {
        let cp = (idx + 1 == new1.len()).then(|| post1.clone());
        n_turn1_leaf = session.append_message_with_checkpoint(m, cp).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(ws.join("app.rs")).unwrap(),
        "pub fn version() -> u32 { 2 }\n"
    );

    // Run Turn 2
    runner.config_mut().task_id = "turn-2".into();
    let mut h2 = session.active_branch_messages();
    let u2 = Message::text(Role::User, "Bump app.rs to v3 and add extra.rs");
    h2.push(u2.clone());
    let prior2 = h2.len();
    let res2 = runner
        .run_turn(&h2, None, None, &CancelToken::new())
        .unwrap();
    server.join().unwrap();
    let pre2 = res2
        .pre_turn_checkpoint
        .as_ref()
        .expect("Turn 2 pre-turn checkpoint")
        .id
        .clone();
    let post2 = res2
        .workspace_checkpoint
        .as_ref()
        .expect("Turn 2 post-turn checkpoint")
        .id
        .clone();
    session
        .append_message_with_checkpoint(&u2, Some(pre2))
        .unwrap();
    let non_sys2: Vec<Message> = res2
        .outcome
        .messages
        .into_iter()
        .filter(|m| m.role != Role::System)
        .collect();
    let new2: Vec<&Message> = non_sys2.iter().skip(prior2).collect();
    for (idx, m) in new2.iter().enumerate() {
        let cp = (idx + 1 == new2.len()).then(|| post2.clone());
        session.append_message_with_checkpoint(m, cp).unwrap();
    }

    assert_eq!(
        std::fs::read_to_string(ws.join("app.rs")).unwrap(),
        "pub fn version() -> u32 { 3 }\n"
    );
    assert!(ws.join("extra.rs").is_file());

    // 1. Session tree renders `[cp: ...]` markers and reloads losslessly from JSONL.
    let mut reloaded = JsonlTreeSession::load(session_path.clone()).unwrap();
    let tree_text = reloaded.render_tree();
    assert!(
        tree_text.contains("[cp: cp-"),
        "tree must display checkpoint badges:\n{tree_text}"
    );
    assert_eq!(
        reloaded.checkpoint_for_node(&n_turn1_leaf),
        Some(post1.as_str())
    );

    // 2. `/diff <turn1_leaf>` returns the real net diff of Turn 2 (`app.rs` 2->3 + `extra.rs`).
    let diff_out = execute_diff_command(
        &ws,
        Some(&reloaded),
        &service,
        Some(&n_turn1_leaf),
        None,
        false,
    )
    .expect("execute_diff_command succeeds");
    assert!(
        diff_out.contains("app.rs") && diff_out.contains("extra.rs"),
        "{diff_out}"
    );
    assert!(
        diff_out.contains("-pub fn version() -> u32 { 2 }"),
        "{diff_out}"
    );
    assert!(
        diff_out.contains("+pub fn version() -> u32 { 3 }"),
        "{diff_out}"
    );

    // 3. Backend/Web Diff Drawer structured `WorkspaceCheckpointPort::diff_checkpoint` works directly.
    let structured_diff = service
        .diff_checkpoint(&ws, &post1, None, &[])
        .expect("structured diff");
    assert!(structured_diff.has_changes);
    assert!(structured_diff
        .files
        .iter()
        .any(|f| f.path == "extra.rs" && f.status == "added"));
    assert!(structured_diff
        .files
        .iter()
        .any(|f| f.path == "app.rs" && f.additions == 1 && f.deletions == 1));

    // 4. `/rewind <turn1_leaf>` atomically restores disk to v2, deletes extra.rs, and switches branch!
    let (rewound_v2, active_v2) =
        execute_rewind_command(&ws, &mut reloaded, &service, &n_turn1_leaf)
            .expect("rewind to turn 1 leaf");
    assert_eq!(rewound_v2.checkpoint_id, post1);
    assert_eq!(reloaded.leaf_id(), Some(n_turn1_leaf.as_str()));
    assert_eq!(
        std::fs::read_to_string(ws.join("app.rs")).unwrap(),
        "pub fn version() -> u32 { 2 }\n"
    );
    assert!(
        !ws.join("extra.rs").exists(),
        "post-checkpoint extra.rs must be removed"
    );
    assert!(
        active_v2.iter().all(|m| !m.content.contains("version 3")),
        "rewound conversation history must not contain Turn 2 messages"
    );

    // 5. `/rewind <n_u1>` restores workspace all the way back to initial v1 state!
    let (_rewound_v1, _) =
        execute_rewind_command(&ws, &mut reloaded, &service, &n_u1).expect("rewind to initial v1");
    assert_eq!(
        std::fs::read_to_string(ws.join("app.rs")).unwrap(),
        "pub fn version() -> u32 { 1 }\n"
    );

    // 6. Real `.git/HEAD`, `.git/index`, and `git status --porcelain` MUST be 100% byte-identical!
    assert_eq!(std::fs::read(ws.join(".git/HEAD")).unwrap(), head_before);
    assert_eq!(std::fs::read(ws.join(".git/index")).unwrap(), index_before);
    assert_eq!(git(&["status", "--porcelain"]), status_before);

    // 7. `tofu run --session ... --diff` & `--tree` work directly without calling any LLM.
    let diff_cli_code = run_headless_cli_code(&[
        "--cwd".into(),
        ws.to_string_lossy().into_owned(),
        "--session".into(),
        session_path.to_string_lossy().into_owned(),
        "--tree".into(),
    ]);
    assert_eq!(diff_cli_code, 0);

    let _ = std::fs::remove_dir_all(&ws);
    let _ = std::fs::remove_dir_all(&store_root);
}

#[test]
fn tui_v2_markdown_inline_diff_completions_at_path_statusbar_and_non_tty_degradation() {
    let ws = unique_temp_dir("tui-v2-utils");
    std::fs::create_dir_all(ws.join("src/auth")).unwrap();
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::write(
        ws.join("src/auth/login.rs"),
        "pub fn ok() -> bool { true }\n",
    )
    .unwrap();
    std::fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(ws.join(".git/config"), "[core]\n").unwrap();

    // 1. Streaming ANSI Markdown + syntax highlighting (TTY) vs clean passthrough (non-TTY).
    let sample_md = "## Summary\n- Checked `login.rs` with **tests**\n```rust\npub fn ok() -> bool { true }\n```\n";
    let mut colored = MarkdownStreamFormatter::new(true);
    let mut ansi_out = String::new();
    for ch in sample_md.chars() {
        ansi_out.push_str(&colored.push(&ch.to_string()));
    }
    ansi_out.push_str(&colored.finish());
    assert!(
        ansi_out.contains("\x1b["),
        "TTY formatter must emit ANSI styles"
    );
    assert!(ansi_out.contains("Summary") && ansi_out.contains("pub"));

    let mut plain = MarkdownStreamFormatter::new(false);
    let plain_out = format!("{}{}", plain.push(sample_md), plain.finish());
    assert!(
        !plain_out.contains("\x1b["),
        "non-TTY output must contain zero ANSI codes"
    );
    assert_eq!(plain_out, sample_md);

    // 2. Colored inline `edit_file` unified diff & `render_colored_unified_diff`.
    let edit_args = json!({
        "path": "src/auth/login.rs",
        "target": "pub fn ok() -> bool { false }",
        "replacement": "pub fn ok() -> bool { true }"
    })
    .to_string();
    let inline_ansi = render_edit_file_inline_diff("edit_file", &edit_args, true).unwrap();
    assert!(inline_ansi.contains("\x1b[31m- ") && inline_ansi.contains("\x1b[32m+ "));
    let inline_plain = render_edit_file_inline_diff("edit_file", &edit_args, false).unwrap();
    assert!(!inline_plain.contains("\x1b["));
    assert!(inline_plain.contains("- pub fn ok() -> bool { false }"));
    assert!(inline_plain.contains("+ pub fn ok() -> bool { true }"));

    let diff_sample = "diff --git a/a.rs b/a.rs\n@@ -1 +1 @@\n-old\n+new";
    assert!(render_colored_unified_diff(diff_sample, true).contains("\x1b[32m+new"));
    assert_eq!(render_colored_unified_diff(diff_sample, false), diff_sample);

    // 3. `/` slash command completion & `@path` fuzzy matching + confined file injection.
    let all_cmds = complete_slash_commands("/");
    for required in [
        "/diff",
        "/rewind",
        "/tree",
        "/compact",
        "/model",
        "/reasoning",
        "/cost",
        "/help",
    ] {
        assert!(
            all_cmds.iter().any(|c| c.name == required),
            "slash menu missing {required}"
        );
    }
    let re_cmds: Vec<&str> = complete_slash_commands("/re")
        .into_iter()
        .map(|c| c.name)
        .collect();
    assert!(re_cmds.contains(&"/rewind") && re_cmds.contains(&"/reasoning"));

    let files = vec![
        "src/main.rs".to_owned(),
        "src/auth/login.rs".to_owned(),
        "README.md".to_owned(),
    ];
    let matched = fuzzy_match_workspace_paths("lgn", &files);
    assert_eq!(
        matched.first().map(String::as_str),
        Some("src/auth/login.rs")
    );

    let (expanded, attached) = expand_at_file_references(
        "Review @src/auth/login.rs (email dev@example.com) ignore @../etc/passwd and @.git/config",
        &ws,
    );
    assert_eq!(attached, vec!["src/auth/login.rs".to_owned()]);
    assert!(expanded.contains("<attached_file path=\"src/auth/login.rs\">"));
    assert!(expanded.contains("pub fn ok() -> bool { true }"));
    assert!(
        !expanded.contains("[core]"),
        ".git paths must never be attached"
    );

    // 4. Bottom status bar & `/cost` report.
    let mut metrics =
        ChatStatusMetrics::new("deepseek-v4.1-flash".into(), Some("low".into()), 100_000);
    metrics.record_raw_usage(&json!({
        "prompt_tokens": 20_000,
        "completion_tokens": 1_000,
        "prompt_tokens_details": { "cached_tokens": 16_000 }
    }));
    let bar = metrics.format_status_bar(20_000, false);
    assert!(bar.contains("deepseek-v4.1-flash"), "{bar}");
    assert!(bar.contains("reasoning:low"), "{bar}");
    assert!(bar.contains("ctx 20%"), "{bar}");
    assert!(bar.contains("cache 80%"), "{bar}");
    assert!(bar.contains('$'), "{bar}");

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn tofu_chat_server_mode_streams_sse_and_preserves_multiturn_history() {
    let ws = unique_temp_dir("chat-server-sse");
    let session_path = ws.join("remote-sse.jsonl");

    let (server_url, captured, server) = spawn_mock_http_server(
        move |step, req_line, body| {
            assert!(
                req_line.contains("/api/v4/agent/run"),
                "expected POST /api/v4/agent/run, got {req_line}"
            );
            assert_eq!(
                body["stream"],
                json!(true),
                "tofu chat --server must request real SSE streaming (stream=true): {body}"
            );
            let reply = if step == 0 {
                openai_text_sse("Acknowledged secret alpha-42.")
            } else {
                openai_text_sse("Your secret from Turn 1 was alpha-42.")
            };
            (200, "text/event-stream", reply)
        },
        2,
    );

    let script = "Remember secret alpha-42\nWhat was the secret?\n/cost\n/exit\n";
    let mut cursor = Cursor::new(script.as_bytes());
    let code = run_chat_cli_with_reader(
        &[
            "--server".into(),
            server_url,
            "--model".into(),
            "mock-coder".into(),
            "--resume".into(),
            session_path.to_string_lossy().into_owned(),
        ],
        &mut cursor,
        false,
    );
    server.join().unwrap();
    assert_eq!(code, 0, "tofu chat --server SSE must exit 0");

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0]["messages"].as_array().unwrap().len(), 1);
    let turn2_msgs = reqs[1]["messages"].as_array().unwrap();
    assert_eq!(
        turn2_msgs.len(),
        3,
        "Turn 2 against --server MUST include Turn 1 user + assistant + Turn 2 user: {turn2_msgs:?}"
    );
    assert_eq!(turn2_msgs[0]["role"], "user");
    assert_eq!(turn2_msgs[0]["content"], "Remember secret alpha-42");
    assert_eq!(turn2_msgs[1]["role"], "assistant");
    assert_eq!(turn2_msgs[1]["content"], "Acknowledged secret alpha-42.");
    assert_eq!(turn2_msgs[2]["role"], "user");
    assert_eq!(turn2_msgs[2]["content"], "What was the secret?");
    assert_eq!(reqs[0]["conversation_id"], reqs[1]["conversation_id"]);

    let reloaded = JsonlTreeSession::load(session_path).unwrap();
    assert_eq!(reloaded.active_branch_messages().len(), 4);

    let _ = std::fs::remove_dir_all(&ws);
}

#[cfg(unix)]
#[test]
fn single_turn_ctrl_c_sigint_cancels_only_active_turn_and_returns_to_prompt() {
    // SIGINT disposition is process-wide. A concurrent chat test could own
    // HeadlessSignalGuard and lose a request its mock server is waiting for.
    const CHILD: &str = "TOFU_TEST_CHAT_SIGINT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let current = thread::current();
        let test = current.name().expect("named libtest thread");
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .expect("run isolated SIGINT test");
        assert!(
            output.status.success(),
            "isolated SIGINT test exited with {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    // Drive `run_chat_cli_with_reader` where Turn 1 stalls on the upstream provider,
    // receives a real OS `SIGINT` (`libc::raise(libc::SIGINT)`), cancels ONLY Turn 1
    // via `HeadlessSignalGuard`, returns cleanly to the prompt, and completes Turn 2!
    let ws = unique_temp_dir("chat-sigint-single-turn");
    let session_path = ws.join("sigint-session.jsonl");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalling mock server");
    let addr = listener.local_addr().unwrap();
    let captured_count = Arc::new(AtomicUsize::new(0));
    let captured_count_bg = Arc::clone(&captured_count);

    let server = thread::spawn(move || {
        // Request 1: read request, send SSE headers + partial chunk, then stall until client closes.
        if let Ok((mut s1, _)) = listener.accept() {
            s1.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut buf = [0u8; 4096];
            assert!(s1.read(&mut buf).unwrap() > 0);
            captured_count_bg.fetch_add(1, Ordering::SeqCst);
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
            let _ = s1.write_all(hdr.as_bytes());
            let _ = s1.flush();
            // The request itself proves Turn 1 is active under HeadlessSignalGuard.
            assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
            // Hold stream open with periodic SSE comments until client cancels & closes socket.
            let ping_chunk = b"6\r\n: ok\n\n\r\n";
            for _ in 0..80 {
                thread::sleep(Duration::from_millis(25));
                if s1.write_all(ping_chunk).is_err() || s1.flush().is_err() {
                    break;
                }
            }
        }
        // Request 2: fast normal completion after Turn 1 returned to prompt!
        if let Ok((mut s2, _)) = listener.accept() {
            s2.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut buf = [0u8; 4096];
            let _ = s2.read(&mut buf);
            captured_count_bg.fetch_add(1, Ordering::SeqCst);
            let body = openai_text_sse("Turn 2 completed cleanly after single-turn Ctrl-C!");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s2.write_all(resp.as_bytes());
            let _ = s2.flush();
        }
    });

    let mut reader = Cursor::new(b"Stalled turn 1\nHealthy turn 2\n/exit\n");

    std::env::set_var("TOFU_TEST_SIGINT_KEY", "sk-test-sigint");
    let code = run_chat_cli_with_reader(
        &[
            "--cwd".into(),
            ws.to_string_lossy().into_owned(),
            "--model".into(),
            "mock-coder".into(),
            "--provider-url".into(),
            format!("http://127.0.0.1:{}/v1", addr.port()),
            "--api-key-env".into(),
            "TOFU_TEST_SIGINT_KEY".into(),
            "--profile".into(),
            "minimal".into(),
            "--resume".into(),
            session_path.to_string_lossy().into_owned(),
        ],
        &mut reader,
        false,
    );
    assert_eq!(
        code, 0,
        "single-turn SIGINT must NOT terminate tofu chat; Turn 2 + /exit must exit 0"
    );
    assert_eq!(
        captured_count.load(Ordering::SeqCst),
        2,
        "both stalled Turn 1 and follow-up Turn 2 must have been dispatched"
    );
    server.join().unwrap();
    let reloaded = JsonlTreeSession::load(session_path).unwrap();
    let msgs = reloaded.active_branch_messages();
    assert!(
        msgs.iter().any(|m| m
            .content
            .contains("Turn 2 completed cleanly after single-turn Ctrl-C!")),
        "Turn 2 reply must be persisted after recovering from Turn 1 SIGINT: {msgs:?}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn tofu_chat_persists_layer4_meta_before_user_in_wire_order_and_resume_keeps_prefix() {
    use tofu_memory::project_memory::{ActorClass, ProjectMemoryStore, UpdateStateRequest};

    let ws = unique_temp_dir("chat-layer4-order");
    let session_path = ws.join("chat-layer4.jsonl");
    let pm = ProjectMemoryStore::new(&ws);
    pm.update_state(
        UpdateStateRequest {
            expected_revision: None,
            objective: Some("keep CHAT_TURN1_STATE marker".into()),
            active_focus: None,
            open_threads: None,
            blockers: None,
            recent_milestones: None,
            compaction_snapshot: None,
        },
        ActorClass::Owner,
    )
    .unwrap();

    let (base_url, captured, server) = spawn_mock_http_server(
        move |step, _, _| match step {
            0 => (200, "text/event-stream", openai_text_sse("Chat reply 1.")),
            1 => (200, "text/event-stream", openai_text_sse("Chat reply 2.")),
            _ => (200, "text/event-stream", openai_text_sse("Chat reply 3.")),
        },
        3,
    );
    std::env::set_var("TOFU_TEST_CHAT_LAYER4_KEY", "sk-test-chat-layer4");
    let chat_args = || -> Vec<String> {
        vec![
            "--cwd".into(),
            ws.to_string_lossy().into_owned(),
            "--model".into(),
            "mock-coder".into(),
            "--provider-url".into(),
            format!("{base_url}/v1"),
            "--api-key-env".into(),
            "TOFU_TEST_CHAT_LAYER4_KEY".into(),
            "--profile".into(),
            "coding".into(),
            "--no-hooks".into(),
            "--resume".into(),
            session_path.to_string_lossy().into_owned(),
        ]
    };

    let mut cursor1 = Cursor::new(b"First chat prompt\nSecond chat prompt\n/exit\n".as_slice());
    let code1 = run_chat_cli_with_reader(&chat_args(), &mut cursor1, false);
    assert_eq!(code1, 0, "chat turn 1/2 session exits 0");

    let after_two = JsonlTreeSession::load(session_path.clone())
        .expect("reload session after chat turns")
        .active_branch_messages();
    let shape2: Vec<(bool, String)> = after_two
        .iter()
        .map(|m| (m.is_meta, m.content.clone()))
        .collect();
    assert_eq!(
        after_two.len(),
        6,
        "chat session must persist [meta,user,assistant] per turn in wire order: {shape2:?}"
    );
    assert!(
        after_two[0].is_meta
            && after_two[0].role == Role::User
            && after_two[0].content.starts_with("<system_turn_context")
            && after_two[0].content.contains("CHAT_TURN1_STATE"),
        "turn 1 meta must be persisted BEFORE its user prompt: {:?}",
        after_two[0]
    );
    assert!(!after_two[1].is_meta && after_two[1].content == "First chat prompt");
    assert!(!after_two[2].is_meta && after_two[2].content == "Chat reply 1.");
    assert!(
        after_two[3].is_meta
            && after_two[3].content.starts_with("<system_turn_context")
            && after_two[3].content.contains("CHAT_TURN1_STATE"),
        "turn 2 meta must precede its user prompt: {:?}",
        after_two[3]
    );
    assert!(!after_two[4].is_meta && after_two[4].content == "Second chat prompt");
    assert!(!after_two[5].is_meta && after_two[5].content == "Chat reply 2.");
    assert_eq!(
        after_two
            .iter()
            .filter(|m| m.content == "First chat prompt")
            .count(),
        1,
        "first user prompt must not be duplicated: {shape2:?}"
    );
    assert_eq!(
        after_two
            .iter()
            .filter(|m| m.content == "Second chat prompt")
            .count(),
        1,
        "second user prompt must not be duplicated: {shape2:?}"
    );

    // Advance project state and resume the JSONL session for a third turn.
    let rev = pm.read_state().unwrap().revision;
    pm.update_state(
        UpdateStateRequest {
            expected_revision: Some(rev),
            objective: Some("keep CHAT_TURN3_STATE marker".into()),
            active_focus: None,
            open_threads: None,
            blockers: None,
            recent_milestones: None,
            compaction_snapshot: None,
        },
        ActorClass::Owner,
    )
    .unwrap();
    let mut cursor2 = Cursor::new(b"Third chat prompt\n/exit\n".as_slice());
    let code2 = run_chat_cli_with_reader(&chat_args(), &mut cursor2, false);
    server.join().expect("mock provider finished");
    assert_eq!(code2, 0, "resumed chat turn exits 0");

    let after_three = JsonlTreeSession::load(session_path.clone())
        .expect("reload session after resume")
        .active_branch_messages();
    let shape3: Vec<(bool, String)> = after_three
        .iter()
        .map(|m| (m.is_meta, m.content.clone()))
        .collect();
    assert_eq!(
        after_three.len(),
        9,
        "resumed chat session must append [meta,user,assistant] after prior 6: {shape3:?}"
    );
    assert!(
        after_three[6].is_meta
            && after_three[6].role == Role::User
            && after_three[6].content.starts_with("<system_turn_context")
            && after_three[6].content.contains("CHAT_TURN3_STATE"),
        "resumed fresh meta must precede third user prompt: {:?}",
        after_three[6]
    );
    assert!(!after_three[7].is_meta && after_three[7].content == "Third chat prompt");
    assert!(!after_three[8].is_meta && after_three[8].content == "Chat reply 3.");
    assert_eq!(
        shape3,
        vec![
            (true, shape3[0].1.clone()),
            (false, "First chat prompt".to_owned()),
            (false, "Chat reply 1.".to_owned()),
            (true, shape3[3].1.clone()),
            (false, "Second chat prompt".to_owned()),
            (false, "Chat reply 2.".to_owned()),
            (true, shape3[6].1.clone()),
            (false, "Third chat prompt".to_owned()),
            (false, "Chat reply 3.".to_owned()),
        ],
        "resumed chat session must append [meta,user,assistant] after prior two ordered turns"
    );
    assert_eq!(
        after_three
            .iter()
            .filter(|m| !m.is_meta && m.content == "Third chat prompt")
            .count(),
        1,
        "third prompt must appear once: {shape3:?}"
    );

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3, "expected 3 provider requests");
    let m1 = reqs[0]["messages"].as_array().unwrap();
    let m2 = reqs[1]["messages"].as_array().unwrap();
    let m3 = reqs[2]["messages"].as_array().unwrap();
    // Turn wire order is meta+user coalesced before assistant; resume replays it.
    assert_eq!(
        m2.len(),
        4,
        "Turn 2 wire must be [system, meta1+u1, a1, meta2+u2]: {m2:?}"
    );
    assert_eq!(
        m2[..m1.len()],
        m1[..],
        "Turn 2 wire must extend Turn 1's exact prefix"
    );
    assert_eq!(
        m3.len(),
        6,
        "Resumed Turn 3 wire must replay ordered meta+user prefix: {m3:?}"
    );
    assert_eq!(
        m3[..m2.len()],
        m2[..],
        "resumed Turn 3 wire must extend Turn 2's exact sent prefix"
    );
    let wire3 = serde_json::to_string(m3).unwrap();
    assert!(
        wire3.contains("CHAT_TURN1_STATE") && wire3.contains("CHAT_TURN3_STATE"),
        "resumed wire must replay old meta and append fresh meta: {wire3}"
    );
    let last_user = m3.last().and_then(|m| m["content"].as_str()).unwrap();
    assert!(
        last_user.starts_with("<system_turn_context") && last_user.ends_with("Third chat prompt"),
        "resumed Turn 3 tail must be fresh layer4 + current prompt: {last_user}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}
