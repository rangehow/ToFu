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
