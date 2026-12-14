//! Pure-Rust reproducible benchmark probe for `tofu-core-rs`:
//! 1. Pure-Rust JS PTC sandbox execution (`execute_ptc_program`, BigInt 64-bit IDs + batch aggregation).
//! 2. 6-rung drift-tolerant `edit_text::compute_diff` latency.
//! 3. Live TofuDB `AF_UNIX` vs loopback TCP point-read P50/P99 latency comparison.

#![cfg(unix)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_core_rs::engine::tools::ptc_runtime::{
    execute_ptc_program, PtcChildOutcome, PtcHostBridge,
};
use tofu_db::authority::AuthorityDatabase;
use tofu_db::daemon::derive_auth_token;
use tofu_db::listener::{LoopbackListenerConfig, LoopbackServer};
use tofu_db::semantic::AuthenticatedScope;
use tofu_db::server::{FrameAdmissionBudget, StorageV2Authenticator};
use tofu_storage_client::{ClientConfig, StorageV2Client, WriteRedactor};

struct BenchHost;
impl PtcHostBridge for BenchHost {
    fn is_read_only(&self, _tool_name: &str) -> bool {
        true
    }
    fn invoke_tool(&self, tool_name: &str, args: &Value, call_index: usize) -> PtcChildOutcome {
        let id = args
            .get("id")
            .and_then(Value::as_u64)
            .unwrap_or(call_index as u64);
        PtcChildOutcome {
            call_id: format!("c-{call_index}"),
            name: tool_name.to_owned(),
            output: format!("{{\"id\":9007199254740993,\"slot\":{id},\"ok\":true}}"),
            is_error: false,
            read_only: true,
        }
    }
    fn search_catalog(&self, _args: &Value) -> Value {
        json!({"tools": []})
    }
}

struct IdentityRedactor;
impl WriteRedactor for IdentityRedactor {
    fn redact<'a>(
        &self,
        payload: &'a Map<String, Value>,
        _owner_user_id: u64,
    ) -> std::borrow::Cow<'a, Map<String, Value>> {
        std::borrow::Cow::Borrowed(payload)
    }
}

fn percentile_us(sorted_ns: &[u128], p: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * p).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000.0
}

#[test]
fn bench_ptc_edit_and_af_unix_vs_tcp() {
    // 1. Pure-Rust JS PTC sandbox execution (BigInt 64-bit ID preservation + loop fan-out).
    let program = r#"
        let hits = 0;
        let lastId = "";
        for (let i = 0; i < 4; i++) {
            const obj = await tools.invoke("fetch_item", { id: i });
            if (obj.ok) { hits = hits + 1; lastId = String(obj.id); }
        }
        return { hits: hits, exact_64bit_id: lastId };
    "#;
    let host = BenchHost;
    let n_ptc = 200usize;
    let mut ptc_ns = Vec::with_capacity(n_ptc);
    for _ in 0..n_ptc {
        let t0 = Instant::now();
        let res = execute_ptc_program(program, &host);
        ptc_ns.push(t0.elapsed().as_nanos());
        assert_eq!(res.status, "ok", "ptc error: {:?}", res.error);
        assert_eq!(res.value["hits"], 4);
        assert_eq!(res.value["exact_64bit_id"], "9007199254740993");
    }
    ptc_ns.sort_unstable();

    // 2. 6-rung drift-tolerant edit matching throughput (Rung 5 uniform indent shift + reindent).
    let mut source = String::new();
    for i in 0..40usize {
        source.push_str(&format!(
            "fn helper_{i}() {{\n    let a = {i};\n    println!(\"{{}}\", a);\n}}\n"
        ));
    }
    source.push_str(
        "fn target_block() {\n    let x = 1;\n    let y = 2;\n    println!(\"{} {}\", x, y);\n}\n",
    );
    let anchor = "  let x = 1;\n  let y = 2;"; // 2-space indent instead of 4-space (triggers Rung 5)
    let replacement = "  let x = 10;\n  let y = 20;";
    let n_edits = 500usize;
    let mut edit_ns = Vec::with_capacity(n_edits);
    for _ in 0..n_edits {
        let t0 = Instant::now();
        let diff =
            tofu_project::edit_text::compute_diff(&source, "bench.rs", anchor, replacement, false);
        edit_ns.push(t0.elapsed().as_nanos());
        assert_eq!(diff["ok"], true, "unexpected compute_diff output: {diff}");
    }
    edit_ns.sort_unstable();

    // 3. Live TofuDB daemon AF_UNIX vs TCP loopback point-read comparison.
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let data_dir =
        std::env::temp_dir().join(format!("tofu-core-bench-{}-{stamp}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).unwrap();

    let authority = AuthorityDatabase::initialize(&data_dir).unwrap();
    let db = Arc::new(Mutex::new(authority));
    let secret = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let auth_token = derive_auth_token(secret).unwrap();
    let authenticator = Arc::new(
        StorageV2Authenticator::new(
            &auth_token,
            AuthenticatedScope {
                owner_id: 1,
                tenant_id: Some(1),
            },
        )
        .unwrap(),
    );
    let sock_path =
        std::env::temp_dir().join(format!("tofu-bench-{}-{stamp}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock_path);
    let server = LoopbackServer::bind(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        LoopbackListenerConfig {
            accept_poll_interval: Duration::from_millis(5),
            ..LoopbackListenerConfig::default()
        },
    )
    .unwrap()
    .with_unix_socket(sock_path.clone())
    .unwrap();
    let port = server.local_addr().unwrap().port();
    let running = Arc::new(AtomicBool::new(true));
    let sr = Arc::clone(&running);
    let handle = thread::spawn(move || {
        server
            .run(
                db,
                authenticator,
                FrameAdmissionBudget::maximum(),
                move || Ok(sr.load(Ordering::Acquire)),
            )
            .unwrap()
    });

    let mut uds_cfg = ClientConfig::new("127.0.0.1", port, secret, 1, Some(1));
    uds_cfg.unix_socket = Some(sock_path.clone());
    let uds_client = StorageV2Client::new(uds_cfg).unwrap();
    uds_client.set_write_redactor(Arc::new(IdentityRedactor));
    let put = json!({
        "namespace": "bench",
        "key": "k1",
        "value": {"ok": true, "n": 42},
        "expected_version": 0,
    });
    uds_client
        .command("record.put", put.as_object(), Some("bench-put-1"), None)
        .unwrap();

    let tcp_cfg = ClientConfig::new("127.0.0.1", port, secret, 1, Some(1));
    let tcp_client = StorageV2Client::new(tcp_cfg).unwrap();
    let get = json!({"namespace": "bench", "key": "k1"});

    // Warm up both connections.
    let _ = uds_client
        .query("record.get", get.as_object(), None, None)
        .unwrap();
    let _ = tcp_client
        .query("record.get", get.as_object(), None, None)
        .unwrap();

    let n_rpc = 500usize;
    let mut uds_ns = Vec::with_capacity(n_rpc);
    for _ in 0..n_rpc {
        let t0 = Instant::now();
        let r = uds_client
            .query("record.get", get.as_object(), None, None)
            .unwrap();
        uds_ns.push(t0.elapsed().as_nanos());
        assert_eq!(r["value"]["n"], 42);
    }
    uds_ns.sort_unstable();

    let mut tcp_ns = Vec::with_capacity(n_rpc);
    for _ in 0..n_rpc {
        let t0 = Instant::now();
        let r = tcp_client
            .query("record.get", get.as_object(), None, None)
            .unwrap();
        tcp_ns.push(t0.elapsed().as_nanos());
        assert_eq!(r["value"]["n"], 42);
    }
    tcp_ns.sort_unstable();

    running.store(false, Ordering::Release);
    let _ = handle.join().unwrap();
    let _ = std::fs::remove_dir_all(&data_dir);

    let report = json!({
        "suite": "tofu-core-rs",
        "bench": "ptc_edit_and_af_unix_vs_tcp",
        "ptc_runs": n_ptc,
        "ptc_p50_us": (percentile_us(&ptc_ns, 0.50) * 100.0).round() / 100.0,
        "ptc_p99_us": (percentile_us(&ptc_ns, 0.99) * 100.0).round() / 100.0,
        "edit_rung5_runs": n_edits,
        "edit_rung5_p50_us": (percentile_us(&edit_ns, 0.50) * 100.0).round() / 100.0,
        "rpc_reads": n_rpc,
        "af_unix_p50_us": (percentile_us(&uds_ns, 0.50) * 100.0).round() / 100.0,
        "af_unix_p99_us": (percentile_us(&uds_ns, 0.99) * 100.0).round() / 100.0,
        "tcp_loopback_p50_us": (percentile_us(&tcp_ns, 0.50) * 100.0).round() / 100.0,
        "tcp_loopback_p99_us": (percentile_us(&tcp_ns, 0.99) * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
}

#[test]
fn bench_stream_large_tool_call() {
    use tofu_core_rs::stream::{FeedResult, IncrementalDelta, StreamOutcome, StreamParser};
    use tofu_core_rs::wire::Protocol;

    // Build a 100 KB write_file tool-call argument payload split across 3,000 SSE chunks.
    let mut file_body = String::with_capacity(100 * 1024);
    let line = "pub fn generated_item_alpha_beta_gamma(x: u64) -> u64 { x.wrapping_mul(31).wrapping_add(7) }\n";
    while file_body.len() < 100 * 1024 {
        file_body.push_str(line);
    }
    let full_args = json!({
        "path": "src/generated_large_module.rs",
        "content": file_body,
    })
    .to_string();

    let n_chunks = 3_000usize;
    let bytes = full_args.as_bytes();
    let mut slices: Vec<&str> = Vec::with_capacity(n_chunks);
    let mut start = 0usize;
    for i in 0..n_chunks {
        let mut end = if i + 1 == n_chunks {
            bytes.len()
        } else {
            ((i + 1) * bytes.len()) / n_chunks
        };
        while end < bytes.len() && !full_args.is_char_boundary(end) {
            end += 1;
        }
        if start < end {
            slices.push(&full_args[start..end]);
            start = end;
        }
    }

    // Pre-build OpenAI Chat SSE chunks.
    let mut openai_chunks: Vec<Vec<u8>> = Vec::with_capacity(slices.len() + 2);
    openai_chunks.push(
        format!(
            "data: {}\n\n",
            json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_write_large_0",
                            "type": "function",
                            "function": {"name": "write_file", "arguments": ""}
                        }]
                    }
                }]
            })
        )
        .into_bytes(),
    );
    for piece in &slices {
        openai_chunks.push(
            format!(
                "data: {}\n\n",
                json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "function": {"arguments": *piece}
                            }]
                        }
                    }]
                })
            )
            .into_bytes(),
        );
    }
    openai_chunks.push(
        b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
            .to_vec(),
    );

    // Pre-build Anthropic SSE chunks.
    let mut anthropic_chunks: Vec<Vec<u8>> = Vec::with_capacity(slices.len() + 5);
    anthropic_chunks.push(
        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_bench_1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":100,\"output_tokens\":1}}}\n\n".to_vec(),
    );
    anthropic_chunks.push(
        b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_bench_0\",\"name\":\"write_file\",\"input\":{}}}\n\n".to_vec(),
    );
    for piece in &slices {
        anthropic_chunks.push(
            format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": *piece}
                })
            )
            .into_bytes(),
        );
    }
    anthropic_chunks.push(
        b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n"
            .to_vec(),
    );
    anthropic_chunks.push(
        b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":2500}}\n\n".to_vec(),
    );
    anthropic_chunks.push(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_vec());

    let t_openai = Instant::now();
    let mut openai_deltas = 0usize;
    let mut parser = StreamParser::new(Protocol::OpenAi, "gpt-5", Some(8192), "trace-bench-oa");
    for chunk in &openai_chunks {
        let res = parser
            .feed(chunk, &mut |d| {
                if matches!(d, IncrementalDelta::ToolCall { .. }) {
                    openai_deltas += 1;
                }
            })
            .unwrap();
        if matches!(res, FeedResult::Done) {
            break;
        }
    }
    let oa_out = parser
        .finish(&mut |d| {
            if matches!(d, IncrementalDelta::ToolCall { .. }) {
                openai_deltas += 1;
            }
        })
        .unwrap();
    let openai_ms = t_openai.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(openai_deltas, 1);
    match oa_out {
        StreamOutcome::Finished(done) => {
            assert_eq!(done.state, "provider_finished");
            let args = done.message["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap();
            assert_eq!(args.len(), full_args.len());
        }
        other => panic!("unexpected openai outcome: {other:?}"),
    }

    let t_anthropic = Instant::now();
    let mut anthropic_deltas = 0usize;
    let mut parser = StreamParser::new(
        Protocol::Anthropic,
        "claude-sonnet-4-5",
        Some(8192),
        "trace-bench-an",
    );
    for chunk in &anthropic_chunks {
        let res = parser
            .feed(chunk, &mut |d| {
                if matches!(d, IncrementalDelta::ToolCall { .. }) {
                    anthropic_deltas += 1;
                }
            })
            .unwrap();
        if matches!(res, FeedResult::Done) {
            break;
        }
    }
    let an_out = parser
        .finish(&mut |d| {
            if matches!(d, IncrementalDelta::ToolCall { .. }) {
                anthropic_deltas += 1;
            }
        })
        .unwrap();
    let anthropic_ms = t_anthropic.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(anthropic_deltas, 1);
    match an_out {
        StreamOutcome::Finished(done) => {
            assert_eq!(done.state, "provider_finished");
            let args = done.message["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap();
            assert_eq!(args.len(), full_args.len());
        }
        other => panic!("unexpected anthropic outcome: {other:?}"),
    }

    let report = json!({
        "suite": "tofu-core-rs",
        "bench": "stream_large_tool_call",
        "payload_bytes": full_args.len(),
        "chunks": slices.len(),
        "openai_ms": (openai_ms * 100.0).round() / 100.0,
        "anthropic_ms": (anthropic_ms * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
}

#[test]
fn bench_live_projection_long_turn() {
    use tofu_core_rs::engine::serve::LiveProjection;
    use tofu_core_rs::engine::storage_v2::{StorageIdentity, StorageProjection};

    let identity = StorageIdentity {
        owner_user_id: 7,
        conversation_id: "conv-bench-proj".into(),
        turn_id: "turn-bench-proj".into(),
        attempt_id: "att-bench-proj".into(),
        task_id: "task-bench-proj".into(),
    };
    let payload_10kb = "x".repeat(10 * 1024);
    let n_rounds = 100usize;
    let n_deltas = 1_000usize;

    let mut events = Vec::with_capacity(n_rounds * 3 + n_deltas + 2);
    for r in 0..n_rounds {
        let round_num = (r + 1) as i64;
        let call_id = format!("call_{r:04}");
        events.push(json!({
            "type": "tool_start",
            "roundNum": round_num,
            "llmRound": round_num,
            "toolCallId": call_id,
            "toolName": "read_files",
            "query": format!("src/mod_{r}.rs"),
            "toolArgs": {"path": format!("src/mod_{r}.rs")},
            "tStart": 1_700_000_000_000i64 + round_num * 10,
            "status": "searching",
        }));
        events.push(json!({
            "type": "tool_progress",
            "roundNum": round_num,
            "toolCallId": call_id,
            "status": "running",
            "execStartTs": 1_700_000_000_005i64 + round_num * 10,
        }));
        events.push(json!({
            "type": "tool_complete",
            "roundNum": round_num,
            "llmRound": round_num,
            "toolCallId": call_id,
            "toolName": "read_files",
            "toolContent": payload_10kb,
            "tEnd": 1_700_000_000_009i64 + round_num * 10,
            "status": "done",
        }));
    }
    let delta_event = json!({
        "type": "delta",
        "content": "token_piece ",
    });

    let proj = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
    let t_tools = Instant::now();
    for ev in &events {
        let prepared = proj.prepare(&identity, ev, None).unwrap();
        assert_eq!(prepared.status, "running");
    }
    let tools_ms = t_tools.elapsed().as_secs_f64() * 1_000.0;

    let t_deltas = Instant::now();
    for _ in 0..n_deltas {
        let prepared = proj.prepare(&identity, &delta_event, None).unwrap();
        assert_eq!(prepared.status, "running");
    }
    let reset_ev = json!({"type": "retry_reset"});
    let _ = proj.prepare(&identity, &reset_ev, None).unwrap();
    let deltas_ms = t_deltas.elapsed().as_secs_f64() * 1_000.0;

    let report = json!({
        "suite": "tofu-core-rs",
        "bench": "live_projection_long_turn",
        "tool_rounds": n_rounds,
        "text_deltas": n_deltas,
        "tools_ms": (tools_ms * 100.0).round() / 100.0,
        "deltas_ms": (deltas_ms * 100.0).round() / 100.0,
        "total_ms": ((tools_ms + deltas_ms) * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
}

#[test]
fn bench_canonical_build_body_long_history() {
    use tofu_core_rs::canonical::{build_body, BodySpec};

    let tool_result_10kb = "line: value=1234567890 status=ok module=core_runtime\n".repeat(200);
    let mut messages: Vec<Value> = Vec::with_capacity(200);
    messages.push(json!({"role": "system", "content": "You are a helpful coding assistant."}));
    messages
        .push(json!({"role": "user", "content": "Analyze the repository and inspect modules."}));
    for i in 0..99usize {
        let cid = format!("call_hist_{i:04}");
        messages.push(json!({
            "role": "assistant",
            "content": format!("Inspecting module {i}."),
            "tool_calls": [{
                "id": cid,
                "type": "function",
                "function": {
                    "name": "read_files",
                    "arguments": format!("{{\"path\":\"src/mod_{i}.rs\",\"start\":1,\"end\":200}}")
                }
            }],
            "_isMeta": false,
        }));
        messages.push(json!({
            "role": "tool",
            "tool_call_id": cid,
            "content": tool_result_10kb,
        }));
    }
    assert_eq!(messages.len(), 200);

    let spec = BodySpec {
        model: "gpt-5",
        max_tokens: 4096,
        temperature: Some(0.2),
        tools: None,
        inference_profile: None,
        reasoning: None,
    };

    let n_runs = 20usize;
    let mut run_ns = Vec::with_capacity(n_runs);
    for _ in 0..n_runs {
        let t0 = Instant::now();
        let body = build_body(&messages, &spec).unwrap();
        run_ns.push(t0.elapsed().as_nanos());
        assert_eq!(body["messages"].as_array().unwrap().len(), 200);
    }
    run_ns.sort_unstable();
    let total_ms: f64 = run_ns.iter().sum::<u128>() as f64 / 1_000_000.0;

    let report = json!({
        "suite": "tofu-core-rs",
        "bench": "canonical_build_body_long_history",
        "messages": messages.len(),
        "runs": n_runs,
        "p50_us": (percentile_us(&run_ns, 0.50) * 100.0).round() / 100.0,
        "p99_us": (percentile_us(&run_ns, 0.99) * 100.0).round() / 100.0,
        "total_ms": (total_ms * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
}

#[test]
fn bench_control_rpc_roundtrip() {
    use tofu_core_rs::engine::resident::{
        ActiveTurnRegistry, CommandControlClient, CommandControlServer, ResidentControlHandler,
    };

    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    let server = CommandControlServer::start("svc-bench-ctrl", handler, Some(registry)).unwrap();
    let ep = server.endpoint().clone();

    // Warmup.
    let warm = CommandControlClient::call(&ep, "health", "", 7, json!({}), None).unwrap();
    assert_eq!(warm["state"], "ready");

    let n_rpcs = 500usize;
    let mut rpc_ns = Vec::with_capacity(n_rpcs);
    let t_total = Instant::now();
    for _ in 0..n_rpcs {
        let t0 = Instant::now();
        let reply = CommandControlClient::call(&ep, "health", "", 7, json!({}), None).unwrap();
        rpc_ns.push(t0.elapsed().as_nanos());
        assert_eq!(reply["state"], "ready");
    }
    let total_ms = t_total.elapsed().as_secs_f64() * 1_000.0;
    rpc_ns.sort_unstable();
    server.close();

    let report = json!({
        "suite": "tofu-core-rs",
        "bench": "control_rpc_roundtrip",
        "rpcs": n_rpcs,
        "p50_us": (percentile_us(&rpc_ns, 0.50) * 100.0).round() / 100.0,
        "p99_us": (percentile_us(&rpc_ns, 0.99) * 100.0).round() / 100.0,
        "total_ms": (total_ms * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
}

#[test]
fn bench_r2a_streaming_tool_args_and_run_command() {
    use std::collections::BTreeMap;
    use tofu_core_rs::engine::cancel::CancelToken;
    use tofu_core_rs::engine::tools::command::{execute_command, CommandSpec};
    use tofu_core_rs::stream::{FeedResult, IncrementalDelta, StreamParser};
    use tofu_core_rs::wire::Protocol;

    // 1. Stream a 32 KiB `write_file` JSON tool call across 1,500 SSE deltas (OpenAI + Anthropic).
    let content_body = "let line = 42; // rust benchmark line padding!\n".repeat(700);
    let full_args = json!({
        "path": "src/generated_module.rs",
        "content": content_body,
    })
    .to_string();
    assert!(full_args.len() >= 32 * 1024, "args len {}", full_args.len());
    let n_deltas = 1500usize;
    let step = (full_args.len() + n_deltas - 1) / n_deltas;

    let mut openai_frames: Vec<Vec<u8>> = Vec::with_capacity(n_deltas + 3);
    openai_frames.push(
        format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl-bench","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_big_1","type":"function","function":{"name":"write_file","arguments":""}}]}}]})
        )
        .into_bytes(),
    );
    for chunk in full_args.as_bytes().chunks(step) {
        let s = std::str::from_utf8(chunk).unwrap();
        openai_frames.push(
            format!(
                "data: {}\n\n",
                json!({"id":"chatcmpl-bench","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":s}}]}}]})
            )
            .into_bytes(),
        );
    }
    openai_frames.push(
        format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl-bench","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})
        )
        .into_bytes(),
    );
    openai_frames.push(b"data: [DONE]\n\n".to_vec());

    let mut anthropic_frames: Vec<Vec<u8>> = Vec::with_capacity(n_deltas + 5);
    anthropic_frames.push(
        format!(
            "event: message_start\ndata: {}\n\n",
            json!({"type":"message_start","message":{"id":"msg_bench","role":"assistant","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"output_tokens":1}}})
        )
        .into_bytes(),
    );
    anthropic_frames.push(
        format!(
            "event: content_block_start\ndata: {}\n\n",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_big_1","name":"write_file","input":{}}})
        )
        .into_bytes(),
    );
    for chunk in full_args.as_bytes().chunks(step) {
        let s = std::str::from_utf8(chunk).unwrap();
        anthropic_frames.push(
            format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":s}})
            )
            .into_bytes(),
        );
    }
    anthropic_frames.push(
        b"event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n"
            .to_vec(),
    );
    anthropic_frames.push(
        format!(
            "event: message_delta\ndata: {}\n\n",
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":800}})
        )
        .into_bytes(),
    );
    anthropic_frames.push(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_vec());

    let n_stream_runs = 15usize;
    let mut openai_ns = Vec::with_capacity(n_stream_runs);
    for _ in 0..n_stream_runs {
        let t0 = Instant::now();
        let mut parser = StreamParser::new(Protocol::OpenAi, "gpt-4.1", Some(4096), "bench-oa");
        let mut tool_calls = 0usize;
        for f in &openai_frames {
            let res = parser
                .feed(f, &mut |d| {
                    if matches!(d, IncrementalDelta::ToolCall { .. }) {
                        tool_calls += 1;
                    }
                })
                .unwrap();
            if matches!(res, FeedResult::Done) {
                break;
            }
        }
        let _ = parser
            .finish(&mut |d| {
                if matches!(d, IncrementalDelta::ToolCall { .. }) {
                    tool_calls += 1;
                }
            })
            .unwrap();
        openai_ns.push(t0.elapsed().as_nanos());
        assert_eq!(tool_calls, 1);
    }
    openai_ns.sort_unstable();

    let mut anthropic_ns = Vec::with_capacity(n_stream_runs);
    for _ in 0..n_stream_runs {
        let t0 = Instant::now();
        let mut parser = StreamParser::new(
            Protocol::Anthropic,
            "claude-sonnet-4-5",
            Some(4096),
            "bench-an",
        );
        let mut tool_calls = 0usize;
        for f in &anthropic_frames {
            let res = parser
                .feed(f, &mut |d| {
                    if matches!(d, IncrementalDelta::ToolCall { .. }) {
                        tool_calls += 1;
                    }
                })
                .unwrap();
            if matches!(res, FeedResult::Done) {
                break;
            }
        }
        let _ = parser
            .finish(&mut |d| {
                if matches!(d, IncrementalDelta::ToolCall { .. }) {
                    tool_calls += 1;
                }
            })
            .unwrap();
        anthropic_ns.push(t0.elapsed().as_nanos());
        assert_eq!(tool_calls, 1);
    }
    anthropic_ns.sort_unstable();

    // 2. Foreground `run_command` executing `true`.
    let n_cmd_runs = 25usize;
    let mut cmd_ns = Vec::with_capacity(n_cmd_runs);
    let cancel = CancelToken::new();
    let cwd = std::env::temp_dir();
    for i in 0..n_cmd_runs {
        let spec = CommandSpec {
            command: "true".into(),
            cwd: cwd.clone(),
            timeout: Some(Duration::from_secs(5)),
            extra_env: BTreeMap::new(),
            owner_user_id: 1,
            task_id: format!("bench-task-{i}"),
            tool_call_id: format!("bench-call-{i}"),
            registry: None,
        };
        let t0 = Instant::now();
        let out = execute_command(&spec, &cancel);
        cmd_ns.push(t0.elapsed().as_nanos());
        assert_eq!(out.exit_code, Some(0));
    }
    cmd_ns.sort_unstable();

    let report = json!({
        "suite": "tofu-core-rs",
        "bench": "r2a_stream_32kb_and_run_command_true",
        "args_bytes": full_args.len(),
        "deltas": openai_frames.len() - 3,
        "openai_32kb_stream_p50_us": (percentile_us(&openai_ns, 0.50) * 100.0).round() / 100.0,
        "openai_32kb_stream_p99_us": (percentile_us(&openai_ns, 0.99) * 100.0).round() / 100.0,
        "anthropic_32kb_stream_p50_us": (percentile_us(&anthropic_ns, 0.50) * 100.0).round() / 100.0,
        "anthropic_32kb_stream_p99_us": (percentile_us(&anthropic_ns, 0.99) * 100.0).round() / 100.0,
        "run_command_true_runs": n_cmd_runs,
        "run_command_true_p50_ms": ((percentile_us(&cmd_ns, 0.50) / 1000.0) * 100.0).round() / 100.0,
        "run_command_true_p99_ms": ((percentile_us(&cmd_ns, 0.99) / 1000.0) * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
}
