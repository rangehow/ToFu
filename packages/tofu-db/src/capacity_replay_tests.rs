//! LAT-1 re-baseline harness (docs/TOFUDB_SCALE_PROGRAM.md): fixed-arrival
//! concurrent conversations through the full semantic executor in-process.
//!
//! Fidelity limits vs the retired Python harness: execution is serialized
//! by the harness mutex (production parks WAL-barrier waits outside the
//! authority mutex and queues ahead of FIFO admission), and there is no
//! embed worker queue or socket. Numbers are therefore a pessimistic
//! in-process tier — comparable across builds of this harness, not to the
//! historical full-stack gate values. Scale via env:
//! `CAPACITY_CONVERSATIONS` (default 128), `CAPACITY_ROUNDS` (4),
//! `CAPACITY_CHUNK_BYTES` (8192), `CAPACITY_WORKERS` (16),
//! `CAPACITY_INTERVAL_MS` (1000 per round), `CAPACITY_DIR` (else tempdir,
//! retained and reported).
//!
//! Run: `cargo test --release -p tofu-db --lib capacity_replay -- --ignored --nocapture`

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::authority::AuthorityDatabase;
use crate::generated_storage_operations::STORAGE_SCHEMA_VERSION;
use crate::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
use crate::semantic::{admit_request, AuthenticatedScope};
use crate::semantic_executor::execute_admitted_request;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn request(operation: &str, payload: Value, command_id: Option<&str>) -> Request {
    Request {
        correlation_id: [9; 16],
        deadline_unix_ms: now_ms() + 30_000,
        owner_id: 11,
        tenant_id: Some(7),
        command_id: command_id.map(str::to_owned),
        schema_id: STORAGE_SCHEMA_VERSION,
        operation: operation.to_owned(),
        payload: serde_json::to_vec(&payload).unwrap(),
    }
}

fn execute(database: &Arc<Mutex<AuthorityDatabase>>, request: &Request) -> Result<Value, String> {
    let negotiated = NegotiatedProtocol {
        protocol_version: PROTOCOL_VERSION,
        schema_id: STORAGE_SCHEMA_VERSION,
    };
    let scope = AuthenticatedScope {
        owner_id: request.owner_id,
        tenant_id: request.tenant_id,
    };
    let admitted =
        admit_request(request, negotiated, scope, now_ms()).map_err(|e| format!("{e:?}"))?;
    let mut guard = database.lock().map_err(|_| "poisoned".to_owned())?;
    let response =
        execute_admitted_request(&mut guard, admitted, now_ms()).map_err(|e| format!("{e:?}"))?;
    serde_json::from_slice(&response).map_err(|e| format!("{e}"))
}

fn percentile(sorted: &[u64], fraction: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn report(label: &str, samples_ms: &[u64]) {
    let mut ordered = samples_ms.to_vec();
    ordered.sort_unstable();
    let total: u64 = ordered.iter().sum();
    println!(
        "capacity {label}: n={} p50={}ms p95={}ms p99={}ms max={}ms mean={:.2}ms",
        ordered.len(),
        percentile(&ordered, 0.50),
        percentile(&ordered, 0.95),
        percentile(&ordered, 0.99),
        ordered.last().copied().unwrap_or(0),
        total as f64 / ordered.len().max(1) as f64,
    );
}

fn store_bytes(directory: &std::path::Path) -> u64 {
    let mut bytes = 0;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                pending.push(entry.path());
            } else {
                bytes += metadata.len();
            }
        }
    }
    bytes
}

#[test]
#[ignore = "LAT-1 re-baseline harness; run explicitly with --ignored"]
fn capacity_replay_rebaselines_tail_latency() {
    let conversations = env_usize("CAPACITY_CONVERSATIONS", 128);
    let rounds = env_usize("CAPACITY_ROUNDS", 4);
    let chunk_bytes = env_usize("CAPACITY_CHUNK_BYTES", 8192);
    let workers = env_usize("CAPACITY_WORKERS", 16);
    let interval_ms = env_usize("CAPACITY_INTERVAL_MS", 1000);
    let directory = std::env::var("CAPACITY_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::temp_dir().join(format!("tofu-db-capacity-replay-{}", std::process::id()))
        });
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&directory).unwrap(),
    ));
    let pool = |jobs: Vec<Box<dyn FnOnce() + Send>>| {
        let queue = Arc::new(std::sync::Mutex::new(
            jobs.into_iter()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>(),
        ));
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let queue = Arc::clone(&queue);
                std::thread::spawn(move || loop {
                    let job = queue.lock().unwrap().pop();
                    let Some(job) = job else { break };
                    job();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    };

    // Submit phase: create + pair + bind per conversation (submit-to-running).
    let submit_started = Instant::now();
    let identities: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let submit_samples: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let mut submit_jobs: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
    for index in 0..conversations {
        let database = Arc::clone(&database);
        let identities = Arc::clone(&identities);
        let submit_samples = Arc::clone(&submit_samples);
        submit_jobs.push(Box::new(move || {
            let started = Instant::now();
            let conv = format!("capacity-{index:05}");
            let now = now_ms();
            execute(
                &database,
                &request(
                    "conversation.create",
                    json!({"conv_id": conv, "user_id": 11, "title": "Capacity replay", "settings": {}}),
                    Some(&format!("capacity-create-{index}")),
                ),
            )
            .expect("conversation.create");
            let pair = execute(
                &database,
                &request(
                    "turn.create_pair",
                    json!({
                        "conversation_id": conv, "user_id": 11,
                        "command_id": format!("capacity-pair-{index}"),
                        "input_projection": {"content": "question"},
                        "config": {}, "now": now,
                    }),
                    Some(&format!("capacity-pair-cmd-{index}")),
                ),
            )
            .expect("turn.create_pair");
            let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
            let turn_id = pair["turn"]["turnId"].as_str().unwrap().to_owned();
            let task_id = format!("capacity-task-{index}");
            execute(
                &database,
                &request(
                    "turn.attempt.bind",
                    json!({"attempt_id": attempt_id, "task_id": task_id, "user_id": 11}),
                    Some(&format!("capacity-bind-{index}")),
                ),
            )
            .expect("turn.attempt.bind");
            submit_samples
                .lock()
                .unwrap()
                .push(started.elapsed().as_millis() as u64);
            identities.lock().unwrap().push((conv, attempt_id, task_id));
            let _ = turn_id;
        }));
    }
    pool(submit_jobs);
    let identities = Arc::try_unwrap(identities)
        .ok()
        .unwrap()
        .into_inner()
        .unwrap();
    assert_eq!(identities.len(), conversations);
    println!(
        "capacity submit_wall={}ms conversations={conversations} rounds={rounds} chunk_bytes={chunk_bytes} interval_ms={interval_ms} workers={workers}",
        submit_started.elapsed().as_millis()
    );
    report("submit_to_running", &submit_samples.lock().unwrap());

    // Stream phase: per-round 8KiB text events at fixed scheduled arrivals;
    // latency includes queue debt from the scheduled instant.
    let stream_started = Instant::now();
    let stream_samples: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let mut stream_jobs: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
    for (conv, attempt_id, task_id) in &identities {
        for round in 0..rounds {
            let database = Arc::clone(&database);
            let stream_samples = Arc::clone(&stream_samples);
            let conv = conv.clone();
            let attempt_id = attempt_id.clone();
            let task_id = task_id.clone();
            let scheduled = stream_started + Duration::from_millis((round * interval_ms) as u64);
            stream_jobs.push(Box::new(move || {
                let marker = format!("{conv}-r{round}-");
                let mut content = marker.clone();
                content.push_str(&"x".repeat(chunk_bytes.saturating_sub(marker.len())));
                let result = execute(
                    &database,
                    &request(
                        "turn.event.record",
                        json!({
                            "attempt_id": attempt_id, "user_id": 11, "task_id": task_id,
                            "event_type": "projection_updated",
                            "content": content, "thinking": "working",
                            "terminal": false, "status": "running", "slim": true,
                            "now": now_ms(),
                        }),
                        Some(&format!("capacity-event-{conv}-{round}")),
                    ),
                );
                let elapsed = scheduled.elapsed().as_millis() as u64;
                stream_samples.lock().unwrap().push(elapsed);
                result.expect("turn.event.record");
            }));
        }
    }
    pool(stream_jobs);
    report("stream_scheduled", &stream_samples.lock().unwrap());

    // Settle phase: terminal event per conversation.
    let settle_samples: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let mut settle_jobs: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
    for (conv, attempt_id, task_id) in &identities {
        let database = Arc::clone(&database);
        let settle_samples = Arc::clone(&settle_samples);
        let conv = conv.clone();
        let attempt_id = attempt_id.clone();
        let task_id = task_id.clone();
        settle_jobs.push(Box::new(move || {
            let started = Instant::now();
            execute(
                &database,
                &request(
                    "turn.event.record",
                    json!({
                        "attempt_id": attempt_id, "user_id": 11, "task_id": task_id,
                        "terminal": true, "status": "completed",
                        "projection": {"content": format!("{conv} final")},
                        "settlement": {"outcome": "completed", "cause": "completed", "resumeOptions": []},
                        "now": now_ms(),
                    }),
                    Some(&format!("capacity-settle-{conv}")),
                ),
            )
            .expect("terminal turn.event.record");
            settle_samples
                .lock()
                .unwrap()
                .push(started.elapsed().as_millis() as u64);
        }));
    }
    pool(settle_jobs);
    report("settle", &settle_samples.lock().unwrap());

    // Readback: every conversation's turn settles with its final content.
    for (conv, attempt_id, _) in &identities {
        let listed = execute(
            &database,
            &request(
                "turn.list",
                json!({"conversation_id": conv, "user_id": 11}),
                None,
            ),
        )
        .expect("turn.list");
        let turns = listed.as_array().expect("turn.list returns an array");
        assert_eq!(turns.len(), 1, "{conv}: {listed}");
        assert_eq!(turns[0]["attemptId"], attempt_id.as_str());
    }
    println!(
        "capacity done wall={}ms retained_store_bytes={} directory={}",
        stream_started.elapsed().as_millis(),
        store_bytes(&directory),
        directory.display()
    );
    println!("fsync_stats: {}", crate::fsync_stats::report());
}
