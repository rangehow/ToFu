#![cfg(unix)]
//! Black-box proof that the production entrypoint serves one storage-backed
//! native route through the real storage.v2 client, with no Python child and no
//! `server.py` process anywhere in the tree.
//!
//! The fake authority answers the exact frame protocol (`tofu_db::protocol`);
//! the test asserts the route's request actually reached it, so a hard-coded
//! HTTP response could not satisfy the check.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tofu_db::authority::AuthorityDatabase;
use tofu_db::protocol::{read_frame, write_frame, Message, Response};
use tofu_db::semantic::{admit_request, AuthenticatedScope};
use tofu_db::semantic_executor::execute_admitted_request;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const FIXTURE_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounded hang guard for fixture responses, not a product latency target:
/// heavy storage/resident cases can exceed ten seconds under parallel load.
/// Keep it separate from `HTTP_RESPONSE_TIMEOUT`, which some tests use as a
/// semantic execution deadline.
const HTTP_FIXTURE_RESPONSE_GUARD: Duration = Duration::from_secs(120);
const PAUSED_STORAGE_TIMEOUT: Duration = Duration::from_secs(20);

/// Checks that a wire `user` message delivers `expected` verbatim, either alone
/// or immediately after a well-formed Layer-4 ephemeral `<system_turn_context>`
/// block merged by canonical same-role coalescing.
fn user_message_delivers(message: &Value, expected: &str) -> bool {
    message["role"] == "user"
        && message["content"].as_str().is_some_and(|content| {
            content == expected
                || (content.starts_with("<system_turn_context ")
                    && content.ends_with(&format!("</system_turn_context>\n\n{expected}")))
        })
}

struct PausedStorageCommand {
    operation: &'static str,
    kind: Option<&'static str>,
    disconnect: bool,
    arrived: mpsc::Sender<Option<String>>,
    release: mpsc::Receiver<()>,
}

struct FakeAuthority {
    port: u16,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
    pause: Arc<Mutex<Option<PausedStorageCommand>>>,
    listener: Option<(Arc<AtomicBool>, thread::JoinHandle<()>)>,
}

impl Drop for FakeAuthority {
    fn drop(&mut self) {
        if let Some((stopping, listener)) = self.listener.take() {
            stopping.store(true, Ordering::Release);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            let _ = listener.join();
        }
    }
}

#[path = "support/archived_turn_read.rs"]
mod archived_turn_read;
#[path = "support/automation_reads.rs"]
mod automation_reads;
#[path = "support/client_log_relay.rs"]
mod client_log_relay;
#[path = "support/compaction_working_view.rs"]
mod compaction_working_view;
#[path = "support/conversation_diagnostic.rs"]
mod conversation_diagnostic;
#[path = "support/conversation_wire.rs"]
mod conversation_wire;
#[path = "support/coordinator_attempts.rs"]
mod coordinator_attempts;
#[path = "support/coordinator_due_witness.rs"]
mod coordinator_due_witness;
#[path = "support/coordinator_report_authority.rs"]
mod coordinator_report_authority;
#[path = "support/coordinator_report_publication.rs"]
mod coordinator_report_publication;
#[path = "support/coordinator_report_relay.rs"]
mod coordinator_report_relay;
#[path = "support/database_backend.rs"]
mod database_backend;
#[path = "support/log_digest.rs"]
mod log_digest;
#[path = "support/manual_compaction_sql.rs"]
mod manual_compaction_sql;
#[path = "support/mcp_settings_save.rs"]
mod mcp_settings_save;
#[path = "support/myday_linked.rs"]
mod myday_linked;
#[path = "support/myday_sqlite.rs"]
mod myday_sqlite;
#[path = "support/orchestration_control.rs"]
mod orchestration_control;
#[path = "support/orchestration_historical_layout.rs"]
mod orchestration_historical_layout;
#[path = "support/project_lead_deliverables.rs"]
mod project_lead_deliverables;
#[path = "support/provider_settings.rs"]
mod provider_settings;
#[path = "support/router_reads.rs"]
mod router_reads;
#[path = "support/scheduled_compaction.rs"]
mod scheduled_compaction;
#[path = "support/skill_zip.rs"]
mod skill_zip;
#[path = "support/subscription_usage.rs"]
mod subscription_usage;
#[path = "support/swarm_dependency.rs"]
mod swarm_dependency;
#[path = "support/swarm_dispatch.rs"]
mod swarm_dispatch;
#[path = "support/swarm_status.rs"]
mod swarm_status;
#[path = "support/trading_holdings_clear.rs"]
mod trading_holdings_clear;
#[path = "support/trading_market_coverage.rs"]
mod trading_market_coverage;
#[path = "support/trading_replay_activity.rs"]
mod trading_replay_activity;
#[cfg(target_os = "linux")]
#[path = "support/trading_replay_job.rs"]
mod trading_replay_job;
#[path = "support/trading_replay_performance.rs"]
mod trading_replay_performance;
#[path = "support/trading_sim_archive.rs"]
mod trading_sim_archive;

#[cfg(target_os = "linux")]
#[path = "support/attended_deadline.rs"]
mod attended_deadline;
#[path = "support/document_attachments.rs"]
mod document_attachments;
#[cfg(target_os = "linux")]
#[cfg(unix)]
#[path = "support/managed_file_write_history.rs"]
mod managed_file_write_history;
#[cfg(target_os = "linux")]
#[path = "support/plan_execution.rs"]
mod plan_execution;
#[path = "support/usage_recovery_read.rs"]
mod usage_recovery_read;

#[path = "support/file_history_refusal.rs"]
mod file_history_refusal;

#[path = "support/admin_user_read.rs"]
mod admin_user_read;
#[path = "support/antigravity_conversation.rs"]
mod antigravity_conversation;
#[path = "support/antigravity_install.rs"]
mod antigravity_install;
#[cfg(unix)]
#[path = "support/antigravity_status.rs"]
mod antigravity_status;
#[cfg(unix)]
#[path = "support/antigravity_verify.rs"]
mod antigravity_verify;
#[path = "support/artifact_owner_reads.rs"]
mod artifact_owner_reads;
#[path = "support/artifact_pptx_preview.rs"]
mod artifact_pptx_preview;
#[cfg(target_os = "linux")]
#[path = "support/attended_token_budget.rs"]
mod attended_token_budget;
#[cfg(target_os = "linux")]
#[path = "support/attended_tool_budget.rs"]
mod attended_tool_budget;
#[path = "support/automation_action_approval.rs"]
mod automation_action_approval;
#[path = "support/automation_project_put.rs"]
mod automation_project_put;
#[path = "support/billing_reads.rs"]
mod billing_reads;
#[path = "support/browser_extension_download.rs"]
mod browser_extension_download;
#[path = "support/channel_outbox_images.rs"]
mod channel_outbox_images;
#[path = "support/channel_outbox_reads.rs"]
mod channel_outbox_reads;
#[path = "support/channel_outbox_workspace.rs"]
mod channel_outbox_workspace;
#[path = "support/conversation_search.rs"]
mod conversation_search;
#[path = "support/cost_experiment_report.rs"]
mod cost_experiment_report;
#[path = "support/daily_report_activity.rs"]
mod daily_report_activity;
#[path = "support/desktop_device_wait_list.rs"]
mod desktop_device_wait_list;
#[path = "support/desktop_registry_reads.rs"]
mod desktop_registry_reads;
#[path = "support/flat_memory_yaml.rs"]
mod flat_memory_yaml;
#[path = "support/folder_metadata.rs"]
mod folder_metadata;
#[path = "support/image_attachments.rs"]
mod image_attachments;
#[path = "support/knowledge_asset.rs"]
mod knowledge_asset;
#[path = "support/knowledge_batch_upload.rs"]
mod knowledge_batch_upload;
#[path = "support/knowledge_library_delete.rs"]
mod knowledge_library_delete;
#[path = "support/knowledge_reindex.rs"]
mod knowledge_reindex;
#[cfg(unix)]
#[path = "support/legacy_subscription_directory.rs"]
mod legacy_subscription_directory;
#[path = "support/native_resource_manifest.rs"]
mod native_resource_manifest;
#[path = "support/oauth_account_metadata.rs"]
mod oauth_account_metadata;
#[path = "support/owned_video.rs"]
mod owned_video;
#[cfg(target_os = "linux")]
#[path = "support/paper_cached_overleaf.rs"]
mod paper_cached_overleaf;
#[path = "support/paper_library_reads.rs"]
mod paper_library_reads;
#[path = "support/paper_local_discovery.rs"]
mod paper_local_discovery;
#[path = "support/paper_podcast_reads.rs"]
mod paper_podcast_reads;
#[path = "support/paper_podcast_script.rs"]
mod paper_podcast_script;
#[cfg(target_os = "linux")]
#[path = "support/paper_reading_state.rs"]
mod paper_reading_state;
#[path = "support/paper_report_cache.rs"]
mod paper_report_cache;
#[path = "support/paper_shelf_pdfs.rs"]
mod paper_shelf_pdfs;
#[path = "support/password_session.rs"]
mod password_session;
#[path = "support/planner_turn.rs"]
mod planner_turn;
#[path = "support/project_router_bootstrap.rs"]
mod project_router_bootstrap;
#[path = "support/project_router_replacement.rs"]
mod project_router_replacement;
#[cfg(target_os = "linux")]
#[path = "support/project_shared_files.rs"]
mod project_shared_files;
#[path = "support/research_analysis_resume.rs"]
mod research_analysis_resume;
#[path = "support/research_direction_reads.rs"]
mod research_direction_reads;
#[path = "support/research_discovery_birth.rs"]
mod research_discovery_birth;
#[cfg(target_os = "linux")]
#[path = "support/research_discovery_budget.rs"]
mod research_discovery_budget;

#[path = "support/research_ideate_transitions.rs"]
mod research_ideate_transitions;
#[path = "support/research_manuscript_scaffold.rs"]
mod research_manuscript_scaffold;
#[path = "support/research_mcp_capabilities.rs"]
mod research_mcp_capabilities;
#[path = "support/research_protocol_draft.rs"]
mod research_protocol_draft;
#[path = "support/research_workspace_history.rs"]
mod research_workspace_history;
#[path = "support/research_workspace_save.rs"]
mod research_workspace_save;
#[cfg(target_os = "linux")]
#[path = "support/resident_background_activity.rs"]
mod resident_background_activity;
#[path = "support/response_document_publish.rs"]
mod response_document_publish;
#[path = "support/response_surfaces.rs"]
mod response_surfaces;
#[path = "support/scheduler_creator_view.rs"]
mod scheduler_creator_view;
#[path = "support/scheduler_owner_control.rs"]
mod scheduler_owner_control;
#[path = "support/skill_package_metadata.rs"]
mod skill_package_metadata;
#[path = "support/slides_editor_html.rs"]
mod slides_editor_html;
#[path = "support/slides_editor_patch.rs"]
mod slides_editor_patch;
#[path = "support/slides_page_elements.rs"]
mod slides_page_elements;
#[path = "support/slides_template_import.rs"]
mod slides_template_import;
#[path = "support/subscription_credit_rotation.rs"]
mod subscription_credit_rotation;
#[path = "support/timer_due.rs"]
mod timer_due;
#[path = "support/timer_evaluation.rs"]
mod timer_evaluation;
#[path = "support/timer_literal.rs"]
mod timer_literal;
#[path = "support/timer_model_payer.rs"]
mod timer_model_payer;
#[path = "support/timer_recovery.rs"]
mod timer_recovery;
#[path = "support/timer_sqlite.rs"]
mod timer_sqlite;
#[path = "support/ui_language.rs"]
mod ui_language;

fn png_crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn png_chunk(chunk_type: &[u8; 4], data: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    out.extend_from_slice(&png_crc32(chunk_type, data).to_be_bytes());
}

fn solid_grayscale_png_data_uri(tone: u8, size: usize) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use flate2::{write::ZlibEncoder, Compression};
    use std::io::Write as _;

    let px = if tone != 0 { 0u8 } else { 255u8 };
    let mut raw_scanlines = Vec::with_capacity(size * (1 + size));
    for _ in 0..size {
        raw_scanlines.push(0u8);
        raw_scanlines.extend(std::iter::repeat_n(px, size));
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
    enc.write_all(&raw_scanlines).unwrap();
    let compressed = enc.finish().unwrap();

    let mut png = Vec::with_capacity(64 + compressed.len());
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(size as u32).to_be_bytes());
    ihdr.extend_from_slice(&(size as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
    png_chunk(b"IHDR", &ihdr, &mut png);
    png_chunk(b"IDAT", &compressed, &mut png);
    png_chunk(b"IEND", &[], &mut png);
    format!("data:image/png;base64,{}", STANDARD.encode(&png))
}

fn take_matching_pause(
    pause: &Mutex<Option<PausedStorageCommand>>,
    operation: &str,
    payload: &Value,
) -> Option<PausedStorageCommand> {
    let mut pending = pause.lock().unwrap();
    pending
        .as_ref()
        .is_some_and(|fault| {
            operation == fault.operation
                && fault.kind.is_none_or(|kind| {
                    payload["kind"] == kind
                        || (operation == "turn.event.record"
                            && payload["task_event"]["event"]["type"] == "tool_effect"
                            && payload["task_event"]["event"]["executionEffect"]["state"]
                                == "entered"
                            && payload["task_event"]["event"]["executionEffect"]["reconciliation"]
                                ["kind"]
                                == kind)
                        || (operation == "turn.projection.update"
                            && payload["projection"]["fileChanges"]["state"] == kind)
                        || (operation == "turn.event.record_batch"
                            && payload["entries"].as_array().is_some_and(|entries| {
                                entries.iter().any(|entry| {
                                    let event = &entry["task_event"]["event"];
                                    event["type"] == "round_end" && event["reason"] == kind
                                })
                            }))
                })
        })
        .then(|| pending.take())
        .flatten()
}

fn pause_before_command(
    pause: &Mutex<Option<PausedStorageCommand>>,
    operation: &str,
    payload: &Value,
    command_id: Option<String>,
) -> bool {
    if let Some(fault) = take_matching_pause(pause, operation, payload) {
        let _ = fault.arrived.send(command_id);
        let _ = fault.release.recv_timeout(PAUSED_STORAGE_TIMEOUT);
        return fault.disconnect;
    }
    false
}

fn fake_authority() -> FakeAuthority {
    fake_authority_for_project(None)
}

fn fake_authority_for_project(project: Option<PathBuf>) -> FakeAuthority {
    let database =
        project.map(|root| Arc::new(Mutex::new(AuthorityDatabase::initialize(&root).unwrap())));
    authority_with_database(database)
}

fn authority_with_database(database: Option<Arc<Mutex<AuthorityDatabase>>>) -> FakeAuthority {
    authority_with_owner(database, 1)
}

fn authority_with_owner(
    database: Option<Arc<Mutex<AuthorityDatabase>>>,
    owner: u64,
) -> FakeAuthority {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake authority");
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let shared = Arc::clone(&seen);
    let pause = Arc::new(Mutex::new(None));
    let paused_commands = pause.clone();
    let stopping = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&stopping);
    let accept = thread::spawn(move || {
        for stream in listener.incoming() {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let Ok(stream) = stream else { return };
            let shared = Arc::clone(&shared);
            let database = database.clone();
            let pause = paused_commands.clone();
            thread::spawn(move || serve(stream, shared, database, owner, &pause));
        }
    });
    FakeAuthority {
        port,
        seen,
        pause,
        listener: Some((stopping, accept)),
    }
}

#[test]
fn dropped_fixture_authority_releases_the_accept_thread() {
    let authority = fake_authority();
    let observation = Arc::downgrade(&authority.seen);
    drop(authority);
    assert!(observation.upgrade().is_none());
}

fn execute_fake_authority_request(
    request: tofu_db::protocol::Request,
    payload: Value,
    protocol: tofu_db::protocol::NegotiatedProtocol,
    database: Option<&Mutex<AuthorityDatabase>>,
    owner: u64,
) -> Message {
    if let Some(database) = database {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let scope = AuthenticatedScope {
            owner_id: owner,
            tenant_id: Some(1),
        };
        let result = admit_request(&request, protocol, scope, now)
            .map_err(|error| error.code())
            .and_then(|admitted| {
                execute_admitted_request(&mut database.lock().unwrap(), admitted, now).map_err(
                    |error| {
                        eprintln!(
                            "fixture authority failed to execute {}: {error:?}",
                            request.operation
                        );
                        error.code()
                    },
                )
            });
        let (status, payload, error_code) = match result {
            Ok(payload) => (0, payload, None),
            Err(code) => (1, Vec::new(), Some(code.to_owned())),
        };
        return Message::Response(Response {
            correlation_id: request.correlation_id,
            schema_id: request.schema_id,
            payload,
            status,
            error_message: error_code.clone(),
            error_code,
            retryable: false,
        });
    }
    let answer = match request.operation.as_str() {
        "credential.exists" => json!({"exists": false}),
        "credential.validate" => {
            use sha2::{Digest, Sha256};
            let motion_hash = format!("{:x}", Sha256::digest(b"tofu_live_motion_reader"));
            let scopes = if payload["secret_hash"].as_str() == Some(motion_hash.as_str()) {
                json!(["tasks"])
            } else {
                json!(["usage"])
            };
            json!({"id":"reader","scopes":scopes,"owner_user_id":1})
        }
        "credential.touch" => json!({"ok": true}),
        "scheduler.task.get" => match payload["task_id"].as_str() {
            Some("scheduled") => json!({
                "task_type": "agent", "target_conv_id": "conversation",
                "tools_config": {"search": true},
            }),
            Some("command") => json!({"task_type": "command"}),
            Some("legacy") => json!({"name": "Legacy task"}),
            _ => Value::Null,
        },
        "conversation.get" => json!({
            "metadata": {"rev": 7, "settings": {"model": "gpt-4.1"}},
        }),
        "scheduler.task.update" => json!({
            "outcome": "started", "execution_task_id": "resident-task",
        }),
        other => json!({"ok": true, "operation": other}),
    };
    Message::Response(Response {
        correlation_id: request.correlation_id,
        schema_id: request.schema_id,
        payload: serde_json::to_vec(&answer).unwrap(),
        status: 0,
        error_code: None,
        error_message: None,
        retryable: false,
    })
}

fn serve(
    stream: TcpStream,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
    database: Option<Arc<Mutex<AuthorityDatabase>>>,
    owner: u64,
    pause: &Mutex<Option<PausedStorageCommand>>,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let writer = Arc::new(Mutex::new(stream));
    let Ok(Message::Hello(hello)) = read_frame(&mut reader) else {
        return;
    };
    let protocol = hello.negotiate(&hello.schema_ids).unwrap();
    let ack = Message::Response(Response {
        correlation_id: hello.correlation_id,
        schema_id: hello.schema_ids[0],
        payload: Vec::new(),
        status: 0,
        error_code: None,
        error_message: None,
        retryable: false,
    });
    if write_frame(&mut *writer.lock().unwrap(), &ack).is_err() {
        return;
    }
    loop {
        let Ok(Message::Request(request)) = read_frame(&mut reader) else {
            return;
        };
        let payload: Value = serde_json::from_slice(&request.payload).unwrap_or(Value::Null);
        seen.lock()
            .unwrap()
            .push((request.operation.clone(), payload.clone()));
        if let Some(fault) = take_matching_pause(pause, &request.operation, &payload) {
            // Execute paused commands off the reader thread so concurrent
            // requests multiplexed on the same AsyncMuxSession socket continue
            // making progress instead of deadlocking behind the injected pause.
            let writer = Arc::clone(&writer);
            let database = database.clone();
            thread::spawn(move || {
                let _ = fault.arrived.send(request.command_id.clone());
                let _ = fault.release.recv_timeout(PAUSED_STORAGE_TIMEOUT);
                if fault.disconnect {
                    let _ = writer.lock().unwrap().shutdown(std::net::Shutdown::Both);
                    return;
                }
                let response = execute_fake_authority_request(
                    request,
                    payload,
                    protocol,
                    database.as_deref(),
                    owner,
                );
                let _ = write_frame(&mut *writer.lock().unwrap(), &response);
            });
            continue;
        }
        let response =
            execute_fake_authority_request(request, payload, protocol, database.as_deref(), owner);
        if write_frame(&mut *writer.lock().unwrap(), &response).is_err() {
            return;
        }
    }
}

struct RunningServer {
    child: Child,
    address: SocketAddr,
    data_dir: PathBuf,
    stderr: Arc<Mutex<String>>,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(target_os = "linux")]
enum NativeAuthorityBackend {
    External {
        child: Child,
    },
    InProcess {
        lease: Option<std::os::unix::net::UnixStream>,
        worker: Option<thread::JoinHandle<()>>,
    },
}

struct NativeAuthority {
    #[cfg(target_os = "linux")]
    backend: NativeAuthorityBackend,
    address: SocketAddr,
    #[allow(dead_code)]
    data_dir: PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for NativeAuthority {
    fn drop(&mut self) {
        match &mut self.backend {
            NativeAuthorityBackend::External { child } => {
                let _ = child.kill();
                let _ = child.wait();
            }
            NativeAuthorityBackend::InProcess { lease, worker } => {
                lease.take();
                if let Some(worker) = worker.take() {
                    let _ = worker.join();
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn start_native_authority(root: &Path, enable_search_projection: bool) -> NativeAuthority {
    start_native_authority_for_owner(root, 1, enable_search_projection)
}

#[cfg(target_os = "linux")]
fn start_native_authority_for_owner(
    root: &Path,
    owner: u64,
    enable_search_projection: bool,
) -> NativeAuthority {
    drop(AuthorityDatabase::initialize(&root.join("authority")).unwrap());
    serve_native_authority_for_owner(root, owner, enable_search_projection)
}

#[cfg(target_os = "linux")]
fn serve_native_authority_for_owner(
    root: &Path,
    owner: u64,
    enable_search_projection: bool,
) -> NativeAuthority {
    if let Some(raw_binary) =
        std::env::var_os("TOFUDB_CERTIFICATION_BIN").filter(|value| !value.is_empty())
    {
        let binary = PathBuf::from(raw_binary);
        assert!(binary.is_absolute() && binary.is_file());
        let data = root.join("authority");
        let mut command = Command::new(binary);
        command
            .args(["serve", "--data-dir"])
            .arg(data)
            .arg("--owner-id")
            .arg(owner.to_string())
            .args(["--tenant-id", "1"])
            .env("TOFU_STORAGE_TOKEN", TOKEN)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if enable_search_projection {
            command
                .arg("--search-projection-dir")
                .arg(root.join("search-projection"));
        }
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, received) = mpsc::channel();
        thread::spawn(move || {
            let mut readiness = String::new();
            let _ = BufReader::new(stdout).read_line(&mut readiness);
            let _ = send.send(serde_json::from_str::<Value>(&readiness));
        });
        let mut authority = NativeAuthority {
            backend: NativeAuthorityBackend::External { child },
            address: "127.0.0.1:0".parse().unwrap(),
            data_dir: root.to_path_buf(),
        };
        let readiness = received
            .recv_timeout(Duration::from_secs(15))
            .unwrap()
            .unwrap();
        assert_eq!(readiness["type"], "storage.ready", "{readiness}");
        authority
            .address
            .set_port(readiness["port"].as_u64().unwrap().try_into().unwrap());
        return authority;
    }

    let data = root.join("authority");
    let mut secret = TOKEN.as_bytes().to_vec();
    let mut config =
        tofu_db::daemon::DaemonConfig::new(&data, owner, Some(1), &mut secret).unwrap();
    let durability = tofu_db::resource_probe::automatic_wal_durability(&data);
    config = config
        .with_wal_durability(durability, tofu_db::daemon::DEFAULT_WAL_FLUSH_INTERVAL)
        .unwrap();
    if enable_search_projection {
        config = config
            .with_search_projection_dir(&root.join("search-projection"))
            .unwrap();
    }
    let (lease, reader) = std::os::unix::net::UnixStream::pair().unwrap();
    let (ready, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
    ready
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let worker = thread::spawn(move || {
        tofu_db::daemon::serve_supervised(config, reader, &mut writer).unwrap();
    });
    let mut line = String::new();
    BufReader::new(ready).read_line(&mut line).unwrap();
    let readiness: Value = serde_json::from_str(line.trim()).unwrap_or_else(|error| {
        panic!("in-process tofu-db failed to emit storage.ready ({error}): {line:?}")
    });
    assert_eq!(readiness["type"], "storage.ready", "{readiness}");
    let mut address: SocketAddr = "127.0.0.1:0".parse().unwrap();
    address.set_port(readiness["port"].as_u64().unwrap().try_into().unwrap());
    NativeAuthority {
        backend: NativeAuthorityBackend::InProcess {
            lease: Some(lease),
            worker: Some(worker),
        },
        address,
        data_dir: root.to_path_buf(),
    }
}

fn binary() -> PathBuf {
    std::env::var_os("TOFU_SERVER_CERTIFICATION_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_tofu-server")))
}

fn scratch(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_SCRATCH: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "tofu-server-storage-route-{}-{sequence}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(path.join("data")).expect("create data dir");
    // The server and storage authorities use canonical paths as durable identities.
    let path = path.canonicalize().expect("resolve test scratch directory");
    std::fs::write(path.join("index.html"), "<!doctype html><title>t</title>")
        .expect("write index");
    path
}

fn start_server(name: &str, authority_port: u16) -> RunningServer {
    start_server_with(name, authority_port, |_, _| {})
}

fn start_server_with(
    name: &str,
    authority_port: u16,
    configure: impl FnOnce(&std::path::Path, &mut Command),
) -> RunningServer {
    start_server_in(scratch(name), authority_port, configure)
}

fn start_server_in(
    root: PathBuf,
    authority_port: u16,
    configure: impl FnOnce(&std::path::Path, &mut Command),
) -> RunningServer {
    start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1","port":authority_port,"token":TOKEN,"tenantId":1,
        }),
        configure,
    )
}

fn start_server_at_connection(
    root: PathBuf,
    storage_connection: Value,
    configure: impl FnOnce(&Path, &mut Command),
) -> RunningServer {
    start_server_at_connection_using(binary(), root, storage_connection, configure)
}

fn start_server_at_connection_using(
    executable: PathBuf,
    root: PathBuf,
    storage_connection: Value,
    configure: impl FnOnce(&Path, &mut Command),
) -> RunningServer {
    let connection = root.join("storage-connection.json");
    std::fs::write(&connection, storage_connection.to_string()).expect("write connection document");
    let data_dir = root.join("data");
    let mut command = Command::new(executable);
    command
        .arg("serve")
        .env_remove("TOFU_INTEGRATION_CHECKOUT")
        .env_remove("TOFU_FRONT_UPSTREAM")
        .env_remove("TOFU_PUSH_SECRET")
        .env_remove("TOFU_TLS")
        .env_remove("TLS_CERTFILE")
        .env_remove("TLS_KEYFILE")
        .env("TOFU_FRONT_LISTEN", "127.0.0.1:0")
        .env("TOFU_FRONT_STATIC", root.join("static"))
        .env("TOFU_FRONT_INDEX", root.join("index.html"))
        .env("TOFU_DATA_DIR", &data_dir)
        .env("TOFU_STORAGE_CONNECTION_FILE", &connection)
        .env("TOFUDB_OWNER_ID", "1")
        .env("TOFU_AUTH_MODE", "open")
        .env("HOME", &root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure(&root, &mut command);
    let mut child = command.spawn().expect("spawn tofu-server");

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let stderr_text = Arc::new(Mutex::new(String::new()));
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    {
        let stderr_text = Arc::clone(&stderr_text);
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            let mut signaled = false;
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if !signaled && line.contains("event=server.composition") {
                    signaled = true;
                    let _ = ready_tx.send(());
                }
                if let Ok(mut sink) = stderr_text.lock() {
                    sink.push_str(&line);
                }
                line.clear();
            }
        });
    }
    let (sender, receiver) = mpsc::channel::<String>();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    let address = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining) {
            Ok(line) => {
                if let Some(raw) = line.strip_prefix("tofu-server listening on http://") {
                    break raw.parse::<SocketAddr>().expect("listener address");
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let diagnostics = stderr_text.lock().map(|t| t.clone()).unwrap_or_default();
                panic!("server did not report a listener; stderr:\n{diagnostics}");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let diagnostics = stderr_text.lock().map(|t| t.clone()).unwrap_or_default();
                panic!("server exited before listening; stderr:\n{diagnostics}");
            }
        }
    };
    // Wait for `event=server.composition` (logged right after storage
    // readiness, personal admin key bootstrap, `recover_orphaned_turns_on_boot`,
    // and `LifecycleState::Ready`) so tests never race boot recovery.
    let remaining = deadline.saturating_duration_since(Instant::now());
    match ready_rx.recv_timeout(remaining) {
        Ok(()) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let diagnostics = stderr_text.lock().map(|t| t.clone()).unwrap_or_default();
            panic!(
                "server did not complete boot composition before deadline; stderr:\n{diagnostics}"
            );
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let diagnostics = stderr_text.lock().map(|t| t.clone()).unwrap_or_default();
            panic!("server exited before completing boot composition; stderr:\n{diagnostics}");
        }
    }
    RunningServer {
        child,
        address,
        data_dir,
        stderr: stderr_text,
    }
}

fn get(address: SocketAddr, path: &str) -> String {
    request(address, "GET", path)
}

fn request(address: SocketAddr, method: &str, path: &str) -> String {
    request_with_token(address, method, path, None)
}

fn request_with_token(
    address: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
) -> String {
    request_with_body(address, method, path, token, "")
}

fn request_with_body(
    address: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> String {
    String::from_utf8_lossy(&request_with_body_bytes(address, method, path, token, body))
        .into_owned()
}

fn request_with_body_bytes(
    address: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> Vec<u8> {
    request_with_body_bytes_timeout(
        address,
        method,
        path,
        token,
        body,
        HTTP_FIXTURE_RESPONSE_GUARD,
    )
}

fn request_with_body_bytes_timeout(
    address: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
    response_timeout: Duration,
) -> Vec<u8> {
    let mut stream =
        TcpStream::connect_timeout(&address, Duration::from_secs(5)).expect("connect server");
    stream.set_read_timeout(Some(response_timeout)).unwrap();
    let authorization = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    stream
        .write_all(format!(
            "{method} {path} HTTP/1.1\r\nHost: test\r\n{authorization}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
        ).as_bytes())
        .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    response
}

#[test]
fn open_mode_routes_use_the_selected_native_owner() {
    let root = scratch("native-open-mode-owner");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let owner = 7;
    let authority = authority_with_owner(Some(database), owner);
    let server = start_server_in(root, authority.port, |_, command| {
        command.env("TOFUDB_OWNER_ID", owner.to_string());
    });

    let response = get(server.address, "/api/v4/model-routing");
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    let seen = authority.seen.lock().unwrap();
    assert!(seen.iter().any(|(operation, payload)| {
        operation == "model_routing.get"
            && payload["owner_user_id"] == owner
            && payload["tenant_id"] == ""
    }));
    assert!(!seen.iter().any(|(operation, payload)| {
        operation == "model_routing.get" && payload["owner_user_id"] == 1
    }));
}

#[test]
fn uploads_and_reads_a_native_composer_document_from_tofu_db() {
    let root = scratch("native-document-upload-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let server = start_server_in(root, authority.port, |_, _| {});
    assert_document_attachment_lifecycle(&server);
    let seen = authority.seen.lock().unwrap();
    let (plain_text, word): (Vec<&Value>, Vec<&Value>) = seen
        .iter()
        .filter(|(operation, _)| operation == "knowledge.document.create")
        .map(|(_, payload)| &payload["document"])
        .partition(|document| document["kind"] == "txt");
    assert!((1..=2).contains(&plain_text.len()));
    assert_eq!(plain_text[0]["scope"], "draft");
    assert_eq!(
        plain_text[0]["chunks"][0]["content"],
        "Durable attachment text."
    );
    assert_eq!(word.len(), 1);
    assert_eq!(word[0]["scope"], "draft");
    assert_eq!(word[0]["kind"], "docx");
    assert_eq!(
        word[0]["chunks"][0]["content"],
        "Quarterly revenue & operating costs"
    );
}

#[test]
fn uploads_and_reads_a_native_composer_document_from_the_sqlite_sidecar() {
    let root = scratch("native-document-upload-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |_, _| {},
    );
    assert_document_attachment_lifecycle(&server);
    let seen = sidecar.authority.seen.lock().unwrap();
    let indexed = seen
        .iter()
        .find(|(operation, _)| operation == "knowledge.document.create")
        .unwrap();
    assert_eq!(indexed.1["user_id"], 1);
    assert_eq!(
        indexed.1["document"]["chunks"][0]["content"],
        "Durable attachment text."
    );
}

fn assert_document_attachment_lifecycle(server: &RunningServer) {
    let upload = |name: &str, contents: &[u8]| {
        let mut body = format!(
            "--tofu-upload-fixture\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\r\n"
        ).into_bytes();
        body.extend_from_slice(contents);
        body.extend_from_slice(b"\r\n--tofu-upload-fixture--\r\n");
        let mut socket = TcpStream::connect(server.address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(
            socket,
            "POST /api/v4/media/attachments HTTP/1.1\r\nHost: test\r\nContent-Type: multipart/form-data; boundary=tofu-upload-fixture\r\nIdempotency-Key: composer-source-fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ).unwrap();
        socket.write_all(&body).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        response
    };
    let unsupported = upload("opaque.pdf", b"%PDF-1.7");
    assert!(unsupported.starts_with("HTTP/1.1 415 "), "{unsupported}");
    let original = "Durable attachment text.\n";
    let send = || {
        let response = upload("source.txt", original.as_bytes());
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let (left, right) = thread::scope(|scope| {
        let peer = scope.spawn(send);
        (send(), peer.join().unwrap())
    });
    let (first, duplicate) = if left["data"]["duplicate"] == false {
        (&left["data"], &right["data"])
    } else {
        (&right["data"], &left["data"])
    };
    let attachment = &first["attachment"];
    assert_eq!(attachment["kind"], "document");
    assert_eq!(attachment["status"], "ready");
    assert_eq!(attachment["name"], "source.txt");
    assert_eq!(first["duplicate"], false);
    let id = attachment["attachmentId"].as_str().unwrap();
    let source = attachment["sourceUrl"].as_str().unwrap();
    assert_eq!(duplicate["attachment"]["attachmentId"], id);
    assert_eq!(duplicate["duplicate"], true);
    let sources = server.data_dir.join("knowledge-files/1/sources");
    assert_eq!(std::fs::read_dir(sources).unwrap().count(), 1);
    let downloaded = get(server.address, source);
    assert!(downloaded.starts_with("HTTP/1.1 200 "), "{downloaded}");
    assert_eq!(downloaded.split_once("\r\n\r\n").unwrap().1, original);
    let removed = request(
        server.address,
        "DELETE",
        &format!("/api/v4/media/attachments/{id}?draft=1"),
    );
    assert!(removed.starts_with("HTTP/1.1 200 "), "{removed}");
    assert!(get(server.address, source).starts_with("HTTP/1.1 404 "));

    let word_document = include_bytes!("fixtures/composer-document.docx");
    let uploaded = upload("quarterly-budget.docx", word_document);
    assert!(uploaded.starts_with("HTTP/1.1 200 "), "{uploaded}");
    let (_, uploaded_json) = uploaded.split_once("\r\n\r\n").unwrap();
    let document: Value = serde_json::from_str(uploaded_json).unwrap();
    assert_eq!(document["data"]["method"], "docx-local");
    let source_url = document["data"]["attachment"]["sourceUrl"]
        .as_str()
        .unwrap();
    let mut socket = TcpStream::connect(server.address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        socket,
        "GET {source_url} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).unwrap();
    let end_of_headers = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap();
    let headers = std::str::from_utf8(&response[..end_of_headers]).unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{headers}");
    assert!(
        headers.contains("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "{headers}"
    );
    assert_eq!(&response[end_of_headers + 4..], word_document);
    let word_id = document["data"]["attachment"]["attachmentId"]
        .as_str()
        .unwrap();
    let reindexed = request_with_body(
        server.address,
        "POST",
        &format!("/api/v4/knowledge/documents/{word_id}/reindex"),
        None,
        "{}",
    );
    assert!(reindexed.starts_with("HTTP/1.1 200 "), "{reindexed}");
    assert!(
        reindexed.contains("\"method\":\"docx-local\""),
        "{reindexed}"
    );
}

#[test]
fn debug_messages_projects_owned_storage_without_an_execution_host() {
    use tofu_db::generated_storage_operations::STORAGE_SCHEMA_VERSION;
    use tofu_db::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};

    let directory = scratch("debug-messages");
    let mut database = AuthorityDatabase::initialize(&directory.join("db")).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let storage_protocol = NegotiatedProtocol {
        protocol_version: PROTOCOL_VERSION,
        schema_id: STORAGE_SCHEMA_VERSION,
    };
    let mut seed = |owner_id, operation: &str, command_id: &str, payload: Value| {
        let request = Request {
            correlation_id: [11; 16],
            deadline_unix_ms: now + 60_000,
            owner_id,
            tenant_id: Some(1),
            command_id: Some(command_id.to_owned()),
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: operation.to_owned(),
            payload: serde_json::to_vec(&payload).unwrap(),
        };
        let scope = AuthenticatedScope {
            owner_id,
            tenant_id: Some(1),
        };
        let admitted = admit_request(&request, storage_protocol, scope, now).unwrap();
        execute_admitted_request(&mut database, admitted, now).unwrap();
    };
    seed(
        1,
        "turn.append_settled",
        "owned-debug-message",
        json!({
            "conversation_id":"owned-debug","user_id":1,"command_id":"owned-debug-message",
            "actor":"human","turn_id":"owned-debug-message",
            "projection":{"content":"A saved owner message.","images":[{
                "mediaType":"image/png","base64":"HIDDEN_IMAGE_BYTES"
            }]},
            "conversation_defaults":{"allowCreate":true,"settings":{"systemPrompt":"HIDDEN_OWNED_SETTING"}}
        }),
    );
    seed(
        2,
        "turn.append_settled",
        "foreign-debug-message",
        json!({
            "conversation_id":"foreign-debug","user_id":2,"command_id":"foreign-debug-message",
            "actor":"human","turn_id":"foreign-debug-message",
            "projection":{"content":"HIDDEN_FOREIGN_TRANSCRIPT"},
            "conversation_defaults":{"allowCreate":true}
        }),
    );
    seed(
        1,
        "conversation.create",
        "owned-empty-debug",
        json!({
            "conv_id":"owned-empty-debug","user_id":1
        }),
    );
    let authority = authority_with_database(Some(Arc::new(Mutex::new(database))));
    let server = start_server_in(directory, authority.port, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let url = "/api/v4/conversations/owned-debug/debug-messages?systemPrompt=Owner%20request";
    let response = get(server.address, url);
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(response
        .to_ascii_lowercase()
        .contains("cache-control: private, no-cache"));
    let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    let snapshot = &body["data"];
    assert_eq!(snapshot["approx"], true);
    assert_eq!(snapshot["count"], 2);
    assert_eq!(
        snapshot["messages"][0],
        json!({"role":"system","content":"Owner request"})
    );
    assert_eq!(snapshot["messages"][1]["role"], "user");
    assert!(snapshot["messages"][1]["content"]
        .to_string()
        .contains("A saved owner message."));
    assert!(!response.contains("HIDDEN_"));

    let head = request(server.address, "HEAD", url);
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");
    let empty = get(
        server.address,
        "/api/v4/conversations/owned-empty-debug/debug-messages",
    );
    assert!(empty.starts_with("HTTP/1.1 200 "), "{empty}");
    let empty_body: Value = serde_json::from_str(empty.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(empty_body["data"]["messages"], json!([]));
    assert_eq!(empty_body["data"]["count"], 0);
    let foreign = get(
        server.address,
        "/api/v4/conversations/foreign-debug/debug-messages",
    );
    assert!(foreign.starts_with("HTTP/1.1 404 "), "{foreign}");
    assert!(!foreign.contains("HIDDEN_FOREIGN_TRANSCRIPT"));
    let seen = authority.seen.lock().unwrap();
    assert!(seen.iter().any(|(operation, payload)| {
        operation == "conversation.get"
            && payload["conv_id"] == "owned-debug"
            && payload["user_id"] == 1
            && payload["derive_messages"] == true
    }));
    assert!(seen.iter().all(|(operation, _)| !matches!(
        operation.as_str(),
        "turn.append_settled" | "turn.create_pair" | "record.put"
    )));
}

#[test]
fn licensing_routes_are_authenticated_and_reach_the_native_handlers() {
    let authority = fake_authority();
    let server = start_server("licensing", authority.port);
    for (method, path, status) in [
        ("GET", "/api/v4/licensing/status", 200),
        ("GET", "/api/v4/licensing/workflows", 403),
        ("GET", "/api/v4/licensing/admin/mint", 405),
    ] {
        let response = request(server.address, method, path);
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{response}"
        );
    }
    for _ in 0..2 {
        let open = get(server.address, "/api/v4/licensing/admin/overview");
        assert!(open.starts_with("HTTP/1.1 200"), "{open}");
        assert!(open.contains("\"auth_mode\":\"open\""), "{open}");
    }
    let denied = request_with_token(
        server.address,
        "GET",
        "/api/v4/licensing/admin/overview",
        Some("tofu_live_licensing_reader"),
    );
    assert!(denied.starts_with("HTTP/1.1 403"), "{denied}");
}

#[test]
fn licensing_routes_allow_personal_open_and_private_modes_with_owner_admin_access() {
    let path = "/api/v4/licensing/admin/overview";
    for mode in ["open", "private"] {
        let root = scratch("licensing-preflight");
        let authority = fake_authority_for_project(Some(root.join("authority")));
        let server = start_server_in(root.clone(), authority.port, |_, command| {
            command.env("TOFU_AUTH_MODE", mode);
        });
        let token_path = root.join("data/config/.first_run_token");
        let ready_deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
        let key = loop {
            if let Ok(token) = std::fs::read_to_string(&token_path) {
                if !token.trim().is_empty() {
                    break token;
                }
            }
            assert!(
                Instant::now() < ready_deadline,
                "mode={mode}: .first_run_token never materialized; ready={}",
                get(server.address, "/api/ready")
            );
            thread::sleep(Duration::from_millis(25));
        };
        for _ in 0..2 {
            let overview = request_with_token(server.address, "GET", path, Some(key.trim()));
            let (status, body) = roundtrip_json(overview.as_bytes());
            assert_eq!(status, 200, "mode={mode}: {overview}");
            let check = &body["data"]["preflight"];
            assert_eq!(check["auth_mode"], mode);
            assert_eq!(check["issuer"], "missing");
            assert!(overview
                .to_ascii_lowercase()
                .contains("cache-control: private, no-store"));
            if mode == "private" {
                assert!(get(server.address, path).starts_with("HTTP/1.1 401"));
            } else {
                let open_overview = get(server.address, path);
                let (open_status, open_body) = roundtrip_json(open_overview.as_bytes());
                assert_eq!(open_status, 200, "mode={mode}: {open_overview}");
                assert_eq!(open_body["data"]["preflight"]["auth_mode"], "open");
            }
        }
    }
}

#[test]
fn core_read_routes_are_storage_wired_on_a_fresh_authority() {
    let root = scratch("core-read-contract");
    let authority = fake_authority_for_project(Some(root.join("authority")));
    let server = start_server_in(root, authority.port, |_, _| {});
    // Every core read must reach the real storage authority and return a
    // typed result. A 5xx here means a route still addresses an operation or
    // response shape the authority does not serve.
    for path in [
        "/api/v4/boot",
        "/api/v4/users/me",
        "/api/v4/users",
        "/api/v4/conversations",
        "/api/v4/automations/definitions",
        "/api/v4/automations/projects",
        "/api/v4/billing/wallet",
        "/api/v4/billing/ledger",
        "/api/v4/knowledge",
        "/api/v4/paper/library",
        "/api/v4/scheduler/tasks",
        "/api/v4/orchestrations",
        "/api/v4/resources/hub/items",
        "/api/v4/router/instructions",
        "/api/v4/desktop/device-waits",
        "/api/v4/desktop/nodes",
        "/api/v4/desktop/devices",
        "/api/v4/myday/requests",
        "/api/v4/research/list",
        "/api/v4/artifacts",
        "/api/v4/keys",
        "/api/v4/timer/list",
    ] {
        let response = get(server.address, path);
        let status = response
            .split_whitespace()
            .nth(1)
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(0);
        eprintln!("{status} GET {path}");
        assert_eq!(
            status, 200,
            "GET {path} must be storage-wired on a fresh authority: {response}"
        );
    }
}

fn fill_census_path_params(template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let param = &rest[start + 1..start + end];
        if param.starts_with("int:") {
            if param.contains("year") {
                out.push_str("2026");
            } else if param.contains("month") {
                out.push_str("12");
            } else if param.contains("day") {
                out.push('8');
            } else {
                out.push('1');
            }
        } else if param.starts_with("path:") {
            out.push_str("nested/resource");
        } else if param.contains("document_id") || param.contains("build_id") {
            // Paper document/build identities are 64-char lower-hex hashes;
            // the real authority rejects any other shape as invalid payload.
            out.push_str(&"0".repeat(64));
        } else if param.contains("date") {
            out.push_str("2026-12-08");
        } else if param.contains("domain") {
            out.push_str("example.com");
        } else if param.contains("filename") || param.contains("name") {
            out.push_str("sample.pdf");
        } else {
            out.push_str("test-id-1");
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

fn census_get(address: SocketAddr, path: &str) -> (u16, Option<String>) {
    let mut stream = match TcpStream::connect_timeout(&address, Duration::from_secs(5)) {
        Ok(stream) => stream,
        Err(_) => return (0, None),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    if stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .is_err()
    {
        return (0, None);
    }
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                buffer.extend_from_slice(&chunk[..count]);
                if buffer.len() >= 256 * 1024 {
                    break;
                }
            }
        }
    }
    let text = String::from_utf8_lossy(&buffer);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let code = text
        .split("\"code\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .map(str::to_owned);
    (status, code)
}

/// Explicit environment-owned refusals on a fresh authority. Everything else
/// at 5xx is a storage-wiring defect the census must surface.
fn census_accepted_refusal(status: u16, template: &str, code: Option<&str>) -> bool {
    (status == 503 && template == "/api/v4/browser/test")
        || (status == 502 && template.starts_with("/api/v4/trading/"))
        || (status == 503 && code == Some("colab_configuration_missing"))
}

#[test]
fn every_v4_get_is_storage_wired_on_a_fresh_authority() {
    let root = scratch("v4-get-census");
    let isolated_bin = root.join("empty-bin");
    std::fs::create_dir_all(&isolated_bin).expect("create isolated PATH dir");
    let authority = fake_authority_for_project(Some(root.join("authority")));
    let isolated_home = root.join("isolated-home");
    std::fs::create_dir_all(&isolated_home).unwrap();
    let server = start_server_in(root, authority.port, |_, cmd| {
        // Isolate HOME, PATH, and outbound proxy so local-CLI and internet probes
        // fail fast deterministically instead of invoking live host binaries or DNS/TLS.
        cmd.env("HOME", &isolated_home)
            .env("PATH", &isolated_bin)
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "127.0.0.1,localhost");
    });
    let index: Value = serde_json::from_str(include_str!(
        "../../../contracts/api_endpoint_index_v1.json"
    ))
    .expect("endpoint index");
    let mut failures = Vec::new();
    let mut accepted = 0usize;
    let mut checked = 0usize;
    for endpoint in index["endpoints"].as_array().expect("endpoints") {
        if endpoint["transport"].as_str() != Some("http")
            || endpoint["method"].as_str() != Some("GET")
        {
            continue;
        }
        let template = endpoint["path"].as_str().expect("path");
        if !template.starts_with("/api/v4/") {
            continue;
        }
        // Streaming surfaces never terminate on their own; the auth census
        // already covers their admission behavior.
        if template.contains("events")
            || template.ends_with("/stream")
            || template.contains("/stream/")
        {
            continue;
        }
        checked += 1;
        let concrete = fill_census_path_params(template);
        let (status, code) = census_get(server.address, &concrete);
        if status >= 500 {
            if census_accepted_refusal(status, template, code.as_deref()) {
                accepted += 1;
                eprintln!("accepted {status} GET {template} code={code:?}");
            } else {
                failures.push(format!("GET {template} answered {status} code={code:?}"));
            }
        } else if status == 0 || status == 405 {
            failures.push(format!("GET {template} answered {status}"));
        }
    }
    eprintln!("checked {checked} v4 GET operations, accepted {accepted} environment refusals");
    assert!(
        failures.is_empty(),
        "v4 GET operations not storage-wired on a fresh authority:\n{}",
        failures.join("\n")
    );
}

fn census_mutation(address: SocketAddr, method: &str, path: &str) -> (u16, Option<String>) {
    let mut stream = match TcpStream::connect_timeout(&address, Duration::from_secs(5)) {
        Ok(stream) => stream,
        Err(_) => return (0, None),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let body = b"{}";
    if stream
        .write_all(
            format!(
                "{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .is_err()
    {
        return (0, None);
    }
    if stream.write_all(body).is_err() {
        return (0, None);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if Instant::now() >= deadline {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                buffer.extend_from_slice(&chunk[..count]);
                if buffer.len() >= 256 * 1024 {
                    break;
                }
            }
            Err(ref error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buffer);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let code = text
        .split("\"code\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .map(str::to_owned);
    (status, code)
}

/// Explicit environment-owned mutation refusals on a fresh authority.
fn census_mutation_accepted(status: u16, template: &str, code: Option<&str>) -> bool {
    (status == 502 && template.starts_with("/api/v4/trading/"))
        || (status == 503 && code == Some("colab_configuration_missing"))
        || (status == 503
            && code == Some("unavailable")
            && template.starts_with("/api/v4/auth-sources/"))
        // Typed refusals from handlers whose optional runtime port is not
        // composed in this fixture (resident engine / MCP settings snapshot).
        // They are explicit service contracts, not storage-wiring failures.
        || (status == 503 && code == Some("execution_host_unavailable"))
        || (status == 503 && code == Some("mcp_runtime_unavailable"))
}

#[test]
fn every_v4_mutation_is_storage_wired_on_a_fresh_authority() {
    let root = scratch("v4-mutation-census");
    let isolated_bin = root.join("empty-bin");
    std::fs::create_dir_all(&isolated_bin).expect("create isolated PATH dir");
    let authority = fake_authority_for_project(Some(root.join("authority")));
    let isolated_home = root.join("isolated-home");
    std::fs::create_dir_all(&isolated_home).unwrap();
    let server = start_server_in(root, authority.port, |_, cmd| {
        // Isolate HOME, PATH, and outbound proxy so local-CLI and internet-facing
        // probes fail fast within the 1s census budget.
        cmd.env("HOME", &isolated_home)
            .env("PATH", &isolated_bin)
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "127.0.0.1,localhost");
    });
    let index: Value = serde_json::from_str(include_str!(
        "../../../contracts/api_endpoint_index_v1.json"
    ))
    .expect("endpoint index");
    let mut failures = Vec::new();
    let mut accepted = 0usize;
    let mut checked = 0usize;
    for endpoint in index["endpoints"].as_array().expect("endpoints") {
        if endpoint["transport"].as_str() != Some("http") {
            continue;
        }
        let method = endpoint["method"].as_str().expect("method");
        if method == "GET" || method == "HEAD" {
            continue;
        }
        let template = endpoint["path"].as_str().expect("path");
        if !template.starts_with("/api/v4/") {
            continue;
        }
        if template.contains("events")
            || template.ends_with("/stream")
            || template.contains("/stream/")
        {
            continue;
        }
        checked += 1;
        let concrete = fill_census_path_params(template);
        let (status, code) = census_mutation(server.address, method, &concrete);
        if method == "POST" && template == "/api/v4/desktop/build" {
            // Only the external workflow builds desktop artifacts.
            assert_eq!(
                (status, code.as_deref()),
                (501, Some("desktop_builder_unavailable"))
            );
            accepted += 1;
        } else if status >= 500 {
            if census_mutation_accepted(status, template, code.as_deref()) {
                accepted += 1;
                eprintln!("accepted {status} {method} {template} code={code:?}");
            } else {
                failures.push(format!(
                    "{method} {template} answered {status} code={code:?}"
                ));
            }
        } else if status == 0 || status == 405 {
            failures.push(format!("{method} {template} answered {status}"));
        }
    }
    let stderr = server
        .stderr
        .lock()
        .map(|text| {
            let tail_start = text.len().saturating_sub(3000);
            text[tail_start..].to_owned()
        })
        .unwrap_or_default();
    eprintln!(
        "checked {checked} v4 mutation operations, accepted {accepted} environment refusals\nserver stderr tail:\n{stderr}"
    );
    assert!(
        failures.is_empty(),
        "v4 mutation operations not storage-wired on a fresh authority:\n{}",
        failures.join("\n")
    );
}

#[test]
fn paper_layout_rejects_malformed_document_id_as_bad_request() {
    let root = scratch("paper-layout-malformed-id");
    let authority = fake_authority_for_project(Some(root.join("authority")));
    let server = start_server_in(root, authority.port, |_, _| {});
    let (status, code) = census_mutation(
        server.address,
        "POST",
        "/api/v4/paper/builds/test-id-1/test-id-1/layout",
    );
    assert_eq!(
        status, 400,
        "malformed paper ids must be a client error, got code={code:?}"
    );
}

fn roundtrip_json(bytes: &[u8]) -> (u16, Value) {
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response headers");
    let header_text = String::from_utf8_lossy(&bytes[..split]).into_owned();
    let status = header_text
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body: &[u8] = &bytes[split + 4..];
    let mut decoded = Vec::new();
    if header_text
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        while let Some(line_end) = body.windows(2).position(|window| window == b"\r\n") {
            let size_text = String::from_utf8_lossy(&body[..line_end]);
            let Some(size) = usize::from_str_radix(size_text.trim(), 16)
                .ok()
                .filter(|size| *size > 0)
            else {
                break;
            };
            let start = line_end + 2;
            let end = (start + size).min(body.len());
            decoded.extend_from_slice(&body[start..end]);
            let next = (end + 2).min(body.len());
            body = &body[next..];
        }
        let value = serde_json::from_slice(&decoded).unwrap_or(Value::Null);
        return (status, value);
    }
    (status, serde_json::from_slice(body).unwrap_or(Value::Null))
}

fn roundtrip_request(address: SocketAddr, method: &str, path: &str, body: &str) -> (u16, Value) {
    let raw = request_with_body_bytes(address, method, path, None, body);
    roundtrip_json(&raw)
}

fn find_by_id<'a>(value: &'a Value, id: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => {
            if map.get("id").and_then(Value::as_str) == Some(id)
                || map.get("credential_id").and_then(Value::as_str) == Some(id)
            {
                return Some(value);
            }
            map.values().find_map(|child| find_by_id(child, id))
        }
        Value::Array(items) => items.iter().find_map(|child| find_by_id(child, id)),
        _ => None,
    }
}

fn find_u64(value: &Value, key: &str) -> Option<i64> {
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(key).and_then(Value::as_i64) {
                return Some(found);
            }
            map.values().find_map(|child| find_u64(child, key))
        }
        Value::Array(items) => items.iter().find_map(|child| find_u64(child, key)),
        _ => None,
    }
}

fn contains_amount(value: &Value, key: &str, amount: i64) -> bool {
    match value {
        Value::Object(map) => {
            map.get(key).and_then(Value::as_i64) == Some(amount)
                || map
                    .values()
                    .any(|child| contains_amount(child, key, amount))
        }
        Value::Array(items) => items
            .iter()
            .any(|child| contains_amount(child, key, amount)),
        _ => false,
    }
}

#[test]
fn write_path_roundtrips_are_consistent_on_a_fresh_authority() {
    let root = scratch("roundtrip-census");
    let proj_a = root.join("proj-a");
    let proj_b = root.join("proj-b");
    for dir in [&proj_a, &proj_b] {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
    }
    let proj_a = std::fs::canonicalize(&proj_a)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let proj_b = std::fs::canonicalize(&proj_b)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let authority = fake_authority_for_project(Some(root.join("authority")));
    let server = start_server_in(root, authority.port, |_, _| {});
    let addr = server.address;

    // Billing money movement is visible in both wallet and ledger reads. A
    // deposit needs a real tenant user, so create one over HTTP first.
    let (status, user_created) = roundtrip_request(
        addr,
        "POST",
        "/api/v4/users",
        &json!({
            "email": "roundtrip-census@example.com",
            "password": "roundtrip-census-password",
            "display_name": "Roundtrip Census",
            "role": "user",
        })
        .to_string(),
    );
    assert_eq!(status, 201, "user create: {user_created}");
    let billing_user = user_created["data"]["id"]
        .as_str()
        .or_else(|| user_created["data"]["user"]["id"].as_str())
        .or_else(|| user_created["data"]["user_id"].as_str())
        .unwrap_or_else(|| panic!("created user id in {user_created}"))
        .to_owned();
    let wallet_path = format!("/api/v4/billing/wallet?user_id={billing_user}");
    let ledger_path = format!("/api/v4/billing/ledger?user_id={billing_user}");
    let (status, wallet_before) = roundtrip_request(addr, "GET", &wallet_path, "");
    assert_eq!(status, 200, "wallet before: {wallet_before}");
    let balance_before = find_u64(&wallet_before, "balance_micro").expect("wallet balance");
    let (status, deposit) = roundtrip_request(
        addr,
        "POST",
        "/api/v4/billing/deposit",
        &json!({"user_id": billing_user, "amount_micro": 1_000_000, "note": "roundtrip-census"})
            .to_string(),
    );
    assert_eq!(status, 201, "deposit: {deposit}");
    let (status, wallet_after) = roundtrip_request(addr, "GET", &wallet_path, "");
    assert_eq!(status, 200, "wallet after: {wallet_after}");
    assert_eq!(
        find_u64(&wallet_after, "balance_micro"),
        Some(balance_before + 1_000_000),
        "wallet must reflect the deposit"
    );
    let (status, ledger) = roundtrip_request(addr, "GET", &ledger_path, "");
    assert_eq!(status, 200, "ledger: {ledger}");
    assert!(
        contains_amount(&ledger, "amount_micro", 1_000_000),
        "ledger must contain the deposit entry: {ledger}"
    );

    // Project recent entries survive add -> relink -> clear state transitions.
    let (status, recent_add) = roundtrip_request(
        addr,
        "POST",
        "/api/v4/project/recent",
        &json!({"path": proj_a}).to_string(),
    );
    assert_eq!(status, 200, "recent add: {recent_add}");
    let (status, recent_list) = roundtrip_request(addr, "GET", "/api/v4/project/recent", "");
    assert_eq!(status, 200, "recent list: {recent_list}");
    assert!(
        recent_list.to_string().contains(&proj_a),
        "recent list must contain the added path: {recent_list}"
    );
    let (status, relink) = roundtrip_request(
        addr,
        "POST",
        "/api/v4/project/recent/relink",
        &json!({"oldPath": proj_a, "newPath": proj_b}).to_string(),
    );
    assert_eq!(status, 200, "relink: {relink}");
    assert_eq!(
        relink["data"]["project"]["path"], proj_b,
        "relink must report the new path: {relink}"
    );
    let (status, recent_list) = roundtrip_request(addr, "GET", "/api/v4/project/recent", "");
    assert_eq!(status, 200, "recent after relink: {recent_list}");
    let recent_text = recent_list.to_string();
    assert!(
        recent_text.contains(&proj_b),
        "recent must contain relinked path"
    );
    assert!(
        !recent_text.contains(&proj_a),
        "recent must not contain the old path after relink: {recent_list}"
    );
    let (status, recent_clear) = roundtrip_request(addr, "DELETE", "/api/v4/project/recent", "");
    assert_eq!(status, 200, "recent clear: {recent_clear}");
    let (status, recent_list) = roundtrip_request(addr, "GET", "/api/v4/project/recent", "");
    assert_eq!(status, 200, "recent after clear: {recent_list}");
    assert!(
        !recent_list.to_string().contains(&proj_b),
        "recent must be empty after clear: {recent_list}"
    );

    // API keys are listable after creation and gone after deletion.
    let (status, key_created) = roundtrip_request(
        addr,
        "POST",
        "/api/v4/keys",
        r#"{"name":"roundtrip-census-key","scopes":["chat"]}"#,
    );
    assert_eq!(status, 201, "key create: {key_created}");
    let key_id = key_created["data"]["key"]["id"]
        .as_str()
        .or_else(|| key_created["data"]["key"]["credential_id"].as_str())
        .unwrap_or_else(|| panic!("created key id in {key_created}"))
        .to_owned();
    assert!(
        key_created["data"]["token"]
            .as_str()
            .is_some_and(|token| token.starts_with("tofu_live_")),
        "created key must carry its one-time token: {key_created}"
    );
    let (status, keys_list) = roundtrip_request(addr, "GET", "/api/v4/keys", "");
    assert_eq!(status, 200, "keys list: {keys_list}");
    assert!(
        find_by_id(&keys_list, &key_id).is_some(),
        "keys list must contain the created key: {keys_list}"
    );
    let (status, key_deleted) =
        roundtrip_request(addr, "DELETE", &format!("/api/v4/keys/{key_id}"), "");
    assert_eq!(status, 200, "key delete: {key_deleted}");
    let (status, keys_list) = roundtrip_request(addr, "GET", "/api/v4/keys", "");
    assert_eq!(status, 200, "keys after delete: {keys_list}");
    assert!(
        find_by_id(&keys_list, &key_id).is_none(),
        "deleted key must not be listed: {keys_list}"
    );

    // Automation definitions survive publish -> read back -> pause -> retire.
    let definition = json!({
        "schemaVersion": 1,
        "id": "def-roundtrip-1",
        "name": "Roundtrip Definition",
        "enabled": true,
        "trigger": {"kind": "manual"},
        "steps": [{"id": "step-1", "action": "task.show_time", "arguments": {}, "after": []}],
        "policy": {
            "maxRuntimeSeconds": 60,
            "maxModelTokens": 1000,
            "overlap": "serialize",
            "permissionMode": "manual"
        }
    });
    let (status, published) = roundtrip_request(
        addr,
        "PUT",
        "/api/v4/automations/definitions/def-roundtrip-1",
        &json!({
            "definition": definition,
            "expectedRevision": 0,
            "requestId": "roundtrip-publish-1",
        })
        .to_string(),
    );
    assert_eq!(status, 200, "definition publish: {published}");
    assert_eq!(
        published["data"]["id"], "def-roundtrip-1",
        "publish: {published}"
    );
    assert_eq!(
        published["data"]["status"], "published",
        "publish: {published}"
    );
    let digest = published["data"]["digest"]
        .as_str()
        .expect("published digest")
        .to_owned();
    assert!(!digest.is_empty());
    let revision = published["data"]["revision"]
        .as_i64()
        .expect("published revision");
    let (status, fetched) = roundtrip_request(
        addr,
        "GET",
        "/api/v4/automations/definitions/def-roundtrip-1",
        "",
    );
    assert_eq!(status, 200, "definition get: {fetched}");
    assert_eq!(
        fetched["data"]["digest"], digest,
        "stored digest: {fetched}"
    );
    assert_eq!(
        fetched["data"]["definition"]["name"], "Roundtrip Definition",
        "stored definition: {fetched}"
    );
    let (status, definitions_list) =
        roundtrip_request(addr, "GET", "/api/v4/automations/definitions", "");
    assert_eq!(status, 200, "definitions list: {definitions_list}");
    assert!(
        find_by_id(&definitions_list, "def-roundtrip-1").is_some(),
        "definitions list must contain the published definition: {definitions_list}"
    );
    let (status, paused) = roundtrip_request(
        addr,
        "POST",
        "/api/v4/automations/definitions/def-roundtrip-1/pause",
        &json!({"expectedRevision": revision, "requestId": "roundtrip-pause-1"}).to_string(),
    );
    assert_eq!(status, 200, "definition pause: {paused}");
    let paused_revision = paused["data"]["revision"].as_i64().unwrap_or(revision + 1);
    let (status, fetched) = roundtrip_request(
        addr,
        "GET",
        "/api/v4/automations/definitions/def-roundtrip-1",
        "",
    );
    assert_eq!(status, 200, "definition after pause: {fetched}");
    assert_eq!(
        fetched["data"]["definition"]["enabled"], false,
        "paused definition must be disabled: {fetched}"
    );
    let (status, retired) = roundtrip_request(
        addr,
        "DELETE",
        "/api/v4/automations/definitions/def-roundtrip-1",
        &json!({"expectedRevision": paused_revision, "requestId": "roundtrip-delete-1"})
            .to_string(),
    );
    assert_eq!(status, 200, "definition delete: {retired}");
    let (status, fetched) = roundtrip_request(
        addr,
        "GET",
        "/api/v4/automations/definitions/def-roundtrip-1",
        "",
    );
    assert!(
        status == 404 || fetched["data"]["status"] == "retired",
        "retired definition must be gone or retired, got {status}: {fetched}"
    );
    let (status, definitions_list) =
        roundtrip_request(addr, "GET", "/api/v4/automations/definitions", "");
    assert_eq!(status, 200, "definitions after delete: {definitions_list}");
    if let Some(entry) = find_by_id(&definitions_list, "def-roundtrip-1") {
        assert_eq!(
            entry["status"], "retired",
            "listed definition after delete must be retired: {definitions_list}"
        )
    }

    // Memory items survive create -> update -> toggle -> delete.
    let (status, memory_created) = roundtrip_request(
        addr,
        "POST",
        "/api/v4/memory",
        r#"{"name":"Roundtrip Lesson","body":"Check error codes carefully.","scope":"global"}"#,
    );
    assert_eq!(status, 201, "memory create: {memory_created}");
    let memory_id = memory_created["data"]["id"]
        .as_str()
        .expect("created memory id")
        .to_owned();
    let (status, memory_updated) = roundtrip_request(
        addr,
        "PUT",
        &format!("/api/v4/memory/{memory_id}"),
        r#"{"name":"Roundtrip Lesson Updated","body":"Check RFC 7807 codes."}"#,
    );
    assert_eq!(status, 200, "memory update: {memory_updated}");
    assert_eq!(
        memory_updated["data"]["name"], "Roundtrip Lesson Updated",
        "memory update response: {memory_updated}"
    );
    let (status, memory_toggled) = roundtrip_request(
        addr,
        "POST",
        &format!("/api/v4/memory/{memory_id}/toggle"),
        "{}",
    );
    assert_eq!(status, 200, "memory toggle: {memory_toggled}");
    assert_eq!(
        memory_toggled["data"]["enabled"], false,
        "toggle result: {memory_toggled}"
    );
    let (status, memory_list) = roundtrip_request(addr, "GET", "/api/v4/memory", "");
    assert_eq!(status, 200, "memory list: {memory_list}");
    let stored = find_by_id(&memory_list, &memory_id).expect("memory must be listed");
    assert_eq!(
        stored["name"], "Roundtrip Lesson Updated",
        "stored memory: {stored}"
    );
    assert_eq!(
        stored["enabled"], false,
        "stored memory must reflect toggle: {stored}"
    );
    let (status, memory_deleted) =
        roundtrip_request(addr, "DELETE", &format!("/api/v4/memory/{memory_id}"), "");
    assert_eq!(status, 200, "memory delete: {memory_deleted}");
    let (status, memory_list) = roundtrip_request(addr, "GET", "/api/v4/memory", "");
    assert_eq!(status, 200, "memory list after delete: {memory_list}");
    assert!(
        find_by_id(&memory_list, &memory_id).is_none(),
        "deleted memory must not be listed: {memory_list}"
    );
}

#[test]
fn scheduler_manual_trigger_reaches_the_authority_through_the_standalone_server() {
    let authority = fake_authority();
    let server = start_server("scheduler-trigger", authority.port);
    for (task, status) in [
        ("missing", 404),
        ("command", 400),
        ("legacy", 400),
        ("scheduled", 200),
    ] {
        let path = format!("/api/v4/scheduler/tasks/{task}/trigger");
        let response = request(server.address, "POST", &path);
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{response}"
        );
        if status == 200 {
            assert!(
                response.contains("\"execution_task_id\":\"resident-task\""),
                "{response}"
            );
        }
    }
    let seen = authority.seen.lock().unwrap();
    let mut writes = seen.iter().filter(|(op, _)| op == "scheduler.task.update");
    let (_, payload) = writes.next().expect("manual delivery reached storage");
    assert!(writes.next().is_none());
    assert_eq!(payload["user_id"], 1);
    assert_eq!(payload["task_id"], "scheduled");
    let delivery = &payload["manual_delivery"];
    assert_eq!(delivery["target"], "conversation");
    assert_eq!(delivery["expected_revision"], 7);
    assert_eq!(delivery["tools_config"], json!({"search": true}));
    assert_eq!(delivery["config"]["model"], "gpt-4.1");
}

fn process_children(pid: u32) -> Vec<(u32, String)> {
    let mut children = Vec::new();
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return children;
    };
    for entry in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path().join("children")) else {
            continue;
        };
        for raw in text.split_whitespace() {
            let Ok(child_pid) = raw.parse::<u32>() else {
                continue;
            };
            let cmdline = std::fs::read_to_string(format!("/proc/{child_pid}/cmdline"))
                .unwrap_or_default()
                .replace('\0', " ");
            children.push((child_pid, cmdline.trim().to_owned()));
        }
    }
    children.sort();
    children.dedup();
    children
}

#[test]
fn serves_a_storage_backed_native_route_without_python_or_server_py() {
    let authority = fake_authority();
    let server = start_server("route", authority.port);
    let address = server.address;

    let health = get(address, "/api/health");
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    let (_, body) = health.split_once("\r\n\r\n").unwrap();
    let health: Value = serde_json::from_str(body).unwrap();
    let fingerprint = &health["codeFingerprint"];
    assert_eq!(fingerprint["kind"], "executable");
    let digest = fingerprint["digest"].as_str().unwrap();
    assert_eq!(digest.len(), 64);
    assert!(digest
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));

    // `/api/v4/auth/mode` is public and its body is built from a real
    // `credential.exists` storage.v2 round trip.
    let mode = get(address, "/api/v4/auth/mode");
    assert!(
        mode.starts_with("HTTP/1.1 200"),
        "storage route failed:\n{mode}"
    );
    assert!(
        mode.contains("\"has_any_key\":false"),
        "the storage answer is rendered:\n{mode}"
    );
    let seen = authority.seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|(operation, payload)| operation == "credential.exists"
                && payload.get("owner_user_id").and_then(Value::as_u64) == Some(1)),
        "the native route did not reach the storage authority: {seen:?}"
    );

    // The instance lock is the one the manager and stop script already read.
    let lock_path = server.data_dir.join(".server.lock");
    let lock = std::fs::read_to_string(&lock_path)
        .unwrap_or_else(|error| panic!("missing {}: {error}", lock_path.display()));
    assert!(
        lock.trim().starts_with(&format!("{}@", server.child.id())),
        "unexpected lock owner: {lock:?}"
    );

    // No Python fallback: no child process, no libpython mapping, and no
    // `server.py` argv anywhere in this process tree.
    let pid = server.child.id();
    let children = process_children(pid);
    assert!(
        children.is_empty(),
        "tofu-server spawned children: {children:?}"
    );
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(!maps.contains("libpython"), "libpython is mapped");
    let own_cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
        .unwrap_or_default()
        .replace('\0', " ");
    assert!(
        !own_cmdline.contains("server.py"),
        "the serving process still runs server.py: {own_cmdline}"
    );
    let stderr = server.stderr.lock().map(|t| t.clone()).unwrap_or_default();
    assert!(
        stderr.contains("storage.mode=native-client") || stderr.contains("native-client"),
        "boot report does not name the native storage client:\n{stderr}"
    );
}

#[test]
fn standalone_server_drains_checkpoints_and_dispatches_repairs_through_storage() {
    use tofu_project::git_landing_engine::queue::LandingQueue;

    fn git(path: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    let fixture = scratch("native-integration-repo");
    let canonical = fixture.join("project");
    let target = fixture.join("integration");
    let writer = fixture.join("writer");
    let ready = fixture.join("ready");
    std::fs::create_dir(&canonical).unwrap();
    git(&canonical, &["init", "-qb", "development"]);
    git(&canonical, &["config", "user.name", "Integration Test"]);
    git(
        &canonical,
        &["config", "user.email", "tests@example.invalid"],
    );
    std::fs::write(canonical.join("file.txt"), "base\n").unwrap();
    git(&canonical, &["add", "."]);
    git(&canonical, &["commit", "-qm", "base"]);
    for (branch, path) in [("main", &target), ("writer", &writer)] {
        git(
            &canonical,
            &["worktree", "add", "-qb", branch, path.to_str().unwrap()],
        );
    }
    git(
        &canonical,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            ready.to_str().unwrap(),
        ],
    );
    std::fs::write(target.join("file.txt"), "target edit\n").unwrap();
    git(&target, &["commit", "-qam", "target edit"]);
    std::fs::write(writer.join("file.txt"), "writer edit\n").unwrap();
    git(&writer, &["commit", "-qam", "writer edit"]);
    std::fs::write(ready.join("independent.txt"), "ready\n").unwrap();
    git(&ready, &["add", "."]);
    git(&ready, &["commit", "-qm", "independent"]);

    let authority = fake_authority_for_project(Some(fixture.join("authority")));
    let server = start_server_with("native-integration-driver", authority.port, |_, command| {
        command.env("TOFU_INTEGRATION_CHECKOUT", &target);
    });
    assert!(get(server.address, "/api/health").starts_with("HTTP/1.1 200"));
    let storage = tofu_front_host::storage_auth::open_storage_client(
        &server
            .data_dir
            .parent()
            .unwrap()
            .join("storage-connection.json"),
        1,
    )
    .unwrap();
    let create = json!({"conv_id":"conversation","user_id":1,"settings":{
        "model":"gpt-4.1","projectPath":canonical,
    }});
    storage
        .command(
            "conversation.create",
            create.as_object(),
            Some("integration-conversation"),
            None,
        )
        .unwrap();
    let env = || std::env::vars().collect();
    assert!(LandingQueue::checkpoint(&canonical, "conversation", 1, env()).is_err());
    let submitted = LandingQueue::checkpoint(&writer, "conversation", 1, env()).unwrap();
    assert_eq!(submitted["sourceTip"], git(&writer, &["rev-parse", "HEAD"]));
    let independent = LandingQueue::checkpoint(&ready, "conversation", 1, env()).unwrap();
    assert!(independent["branch"]
        .as_str()
        .unwrap()
        .starts_with("tofu/checkpoints/"));

    let deadline = Instant::now() + Duration::from_secs(15);
    let queue = LandingQueue::open(&target, env()).unwrap();
    let (request, task) = loop {
        let dispatch = authority
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|(operation, _)| operation == "turn.create_pair")
            .map(|(_, body)| body.clone());
        let state = queue.status().unwrap();
        if let Some(request) = dispatch.filter(|_| target.join("independent.txt").exists()) {
            if let Some(task) = state["records"]["writer"]["repair"]["taskId"].as_str() {
                break (request, task.to_owned());
            }
        }
        assert!(
            Instant::now() < deadline,
            "integration service did not dispatch and drain: {}",
            server.stderr.lock().unwrap()
        );
        thread::sleep(Duration::from_millis(30));
    };
    assert_eq!(request["conversation_id"], "conversation");
    assert_eq!(request["input_actor"], "virtual_user");
    assert_eq!(request["config"]["workspace"], json!(writer));
    assert_eq!(request["dispatch_worker"], true);
    assert_eq!(request["require_lane_idle"], true);
    let key = json!({"task_id":task,"user_id":1});
    let job = storage
        .query("worker_job.get", key.as_object(), None, None)
        .unwrap();
    assert_eq!(job["status"], "queued", "{job}");
    assert!(request["config"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "integration_checkpoint"));
    assert_eq!(
        std::fs::read_to_string(target.join("file.txt")).unwrap(),
        "target edit\n"
    );

    drop(server);
    std::fs::remove_dir_all(fixture).unwrap();
}

#[cfg(unix)]
#[test]
fn subtitle_revision_uses_native_http_replay_and_cancels_the_codec() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    let authority = fake_authority();

    fn executable(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn seeded_job(root: &Path, name: &str, owner: i64) {
        let job = root.join("data/motion_video/jobs").join(name);
        std::fs::create_dir_all(&job).unwrap();
        std::fs::write(
            job.join("job.json"),
            json!({
                "user_id": owner, "state": "done", "burn_in": true, "width": 640, "height": 360,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(job.join("final.mp4"), "previous film").unwrap();
        std::fs::write(job.join("final_silent.mp4"), "silent master").unwrap();
        std::fs::write(
            job.join("final.srt"),
            "1\n00:00:00,000 --> 00:00:01,500\nCaption text\n",
        )
        .unwrap();
    }

    fn decoded(response: &str, status: u16) -> Value {
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        let (_, payload) = response.split_once("\r\n\r\n").unwrap();
        serde_json::from_str(payload).unwrap()
    }

    let server = start_server_with("motion-subtitle", authority.port, |root, command| {
        for (job, owner) in [("film", 1), ("slow", 1), ("foreign", 2)] {
            seeded_job(root, job, owner);
        }
        let ffprobe = root.join("probe-fixture");
        let ffmpeg = root.join("codec-fixture");
        executable(
            &ffprobe,
            r#"#!/bin/sh
printf '%s\n' '{"streams":[{"codec_type":"video","codec_name":"h264","r_frame_rate":"30/1","width":640,"height":360,"duration":"1.5"},{"codec_type":"audio","codec_name":"aac","duration":"1.5"}]}'
"#,
        );
        executable(
            &ffmpeg,
            r#"#!/bin/sh
for out do :; done
case "$out" in
    */subtitle-master.gray)
        head -c 230400 /dev/zero > "$out" ;;
    */subtitle-candidate.gray)
        head -c 230400 /dev/zero > "$out"
        printf '\377' | dd of="$out" bs=1 seek=320 conv=notrunc 2>/dev/null ;;
    */slow/*)
        printf '%s\n' "$$" > ../codec.pid
        sleep 30
        exit 1 ;;
    *)
        printf '%s' 'revised film' > "$out" ;;
esac
"#,
        );
        command
            .env("TOFU_FFMPEG", ffmpeg)
            .env("TOFU_FFPROBE", ffprobe);
    });
    let submit = |parent| {
        request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/motion/videos/{parent}/subtitle-style"),
            None,
            r#"{"style":{"font_px":20}}"#,
        )
    };
    let poll = |id, cursor| format!("/api/v4/motion/videos/poll/{id}?cursor={cursor}");
    let abort = |id| format!("/api/v4/motion/videos/abort/{id}");
    let deadline = Instant::now() + Duration::from_secs(15);
    let await_result = |id| loop {
        let view = decoded(&get(server.address, &poll(id, 0)), 200);
        if view["data"]["done"] == true {
            break view["data"].clone();
        }
        assert!(
            Instant::now() < deadline,
            "subtitle worker did not settle: {view}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    decoded(&submit("foreign"), 404);
    let receipt = decoded(&submit("film"), 200);
    let id = receipt["data"]["task_id"].as_str().unwrap();
    assert_eq!(receipt["data"]["edit_of"], "film");
    let replay = await_result(id);
    assert_eq!(replay["status"], "done");
    assert_eq!(replay["result"]["applied"], true);
    assert_eq!(replay["events"][1]["type"], "final");
    assert_eq!(replay["next_cursor"], 3);
    let incremental = decoded(&get(server.address, &poll(id, 2)), 200);
    assert_eq!(incremental["data"]["events"].as_array().unwrap().len(), 1);
    decoded(&request(server.address, "POST", &abort(id)), 409);
    assert_eq!(
        std::fs::read_to_string(server.data_dir.join("motion_video/jobs/film/final.mp4")).unwrap(),
        "revised film"
    );

    let receipt = decoded(&submit("slow"), 200);
    let id = receipt["data"]["task_id"].as_str().unwrap();
    let slow = server.data_dir.join("motion_video/jobs/slow");
    let pid = loop {
        if let Ok(value) = std::fs::read_to_string(slow.join("codec.pid")) {
            if !value.trim().is_empty() {
                break value;
            }
        }
        assert!(Instant::now() < deadline, "codec did not start");
        thread::sleep(Duration::from_millis(20));
    };
    decoded(&request(server.address, "POST", &abort(id)), 200);
    let stopped = await_result(id);
    assert_eq!(stopped["status"], "aborted");
    assert_eq!(
        std::fs::read_to_string(slow.join("final.mp4")).unwrap(),
        "previous film"
    );
    assert!(!slow.join("subtitle_style.json").exists());
    assert!(!slow.join(format!(".{id}")).exists());
    #[cfg(target_os = "linux")]
    assert!(
        !Path::new("/proc").join(pid.trim()).exists(),
        "codec child was not reaped"
    );
}

#[cfg(unix)]
#[test]
fn scene_regeneration_and_revert_reach_the_native_owner_over_http() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    let authority = fake_authority();
    let server = start_server_with("motion-scene", authority.port, |root, command| {
        let job = root.join("data/motion_video/jobs/film");
        let scene = job.join("scenes/s1");
        std::fs::create_dir_all(scene.join(".versions")).unwrap();
        for (path, contents) in [
            (
                "job.json",
                r#"{"user_id":1,"state":"done","width":640,"height":360}"#,
            ),
            ("scenes.json", r#"[{"id":"s1","start":0,"end":1.5}]"#),
            ("scenes/s1/index.html", "current scene"),
            ("scenes/s1/s1.mp4", "prior clip"),
            ("scenes/s1/.versions/1.html", "archived scene"),
            ("scenes/s1/.versions/versions.json", r#"[{"version":1}]"#),
            ("final.mp4", "prior film"),
        ] {
            std::fs::write(job.join(path), contents).unwrap();
        }
        let install_fixture = |name: &str, contents: &str| {
            let path = root.join(name);
            std::fs::write(&path, contents).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            path
        };
        let render = install_fixture(
            "render-fixture",
            r#"#!/bin/sh
for out do :; done
cat index.html > "$out"
"#,
        );
        let ffprobe = install_fixture(
            "probe-fixture",
            r#"#!/bin/sh
printf '%s\n' '{"streams":[{"codec_type":"video","codec_name":"h264","r_frame_rate":"30/1","width":640,"height":360,"duration":"1.5"}]}'
"#,
        );
        let ffmpeg = install_fixture(
            "codec-fixture",
            r#"#!/bin/sh
while [ "$1" != -i ]; do shift; done
src=$2
for out do :; done
cat "$src" > "$out"
"#,
        );
        command
            .env("TOFU_FFMPEG", ffmpeg)
            .env("TOFU_FFPROBE", ffprobe)
            .env("TOFU_HYPERFRAMES_BIN", render);
    });

    let send = |parent, scene, op, body| {
        request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/motion/videos/{parent}/scenes/{scene}/{op}"),
            None,
            body,
        )
    };
    let parse = |response: &str| {
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let wait = |receipt: Value| {
        let task = receipt["data"]["task_id"].as_str().unwrap();
        let path = format!("/api/v4/motion/videos/poll/{task}?cursor=0");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let view = parse(&get(server.address, &path));
            if view["data"]["done"] == true {
                assert_eq!(view["data"]["status"], "done", "{view}");
                break view;
            }
            assert!(
                Instant::now() < deadline,
                "motion task did not settle: {view}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    let missing = send("film", "missing", "regen", "{}");
    assert!(missing.starts_with("HTTP/1.1 404 "), "{missing}");
    let invalid = send("film", "s1", "revert", r#"{"version":0}"#);
    assert!(invalid.starts_with("HTTP/1.1 400 "), "{invalid}");

    let file = |name: &str| {
        server
            .data_dir
            .join(Path::new("motion_video/jobs/film"))
            .join(name)
    };
    let regen = wait(parse(&send("film", "s1", "regen", "{}")));
    assert_eq!(regen["data"]["result"]["regen_of"], "film");
    assert_eq!(
        std::fs::read_to_string(file("final.mp4")).unwrap(),
        "current scene"
    );
    let revert = wait(parse(&send("film", "s1", "revert", r#"{"version":1}"#)));
    assert_eq!(revert["data"]["result"]["version"], 1);
    assert_eq!(
        std::fs::read_to_string(file("final.mp4")).unwrap(),
        "archived scene"
    );
    assert_eq!(
        std::fs::read_to_string(file("scenes/s1/index.html")).unwrap(),
        "archived scene"
    );
}

#[cfg(unix)]
#[test]
fn conversation_stop_fences_a_send_that_has_no_attempt_yet() {
    use sha2::{Digest, Sha256};
    use tofu_db::generated_storage_operations::STORAGE_SCHEMA_VERSION;
    use tofu_db::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};

    let root = scratch("conversation-stop");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(Arc::clone(&database)));
    let server = start_server_in(root, authority.port, |_, _| {});
    let conversation = "stop-before-first-send";
    let route = format!("/api/v4/chat/abort-conv/{conversation}");
    let response = request_with_body(server.address, "POST", &route, None, "");
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let receipt: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    let stop = &receipt["data"];
    assert_eq!(stop["aborted"], 0);
    assert_eq!(stop["convId"], conversation);
    let cutoff = stop["timestamp"].as_f64().unwrap() * 1000.0;
    drop(server);

    let call = |operation: &str, payload: Value, command: Option<&str>| -> Value {
        let schema = STORAGE_SCHEMA_VERSION;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let request = Request {
            correlation_id: [7; 16],
            deadline_unix_ms: now + 300_000,
            owner_id: 1,
            tenant_id: Some(1),
            command_id: command.map(str::to_owned),
            schema_id: schema,
            operation: operation.to_owned(),
            payload: serde_json::to_vec(&payload).unwrap(),
        };
        let protocol = NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: schema,
        };
        let scope = AuthenticatedScope {
            owner_id: 1,
            tenant_id: Some(1),
        };
        let admitted = admit_request(&request, protocol, scope, now).unwrap();
        let bytes = execute_admitted_request(&mut database.lock().unwrap(), admitted, now).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    };
    let key = format!("1:{:x}", Sha256::digest(conversation.as_bytes()));
    let fence = call(
        "record.get",
        json!({"namespace":"conversation.pending_abort.v1","key":key}),
        None,
    );
    assert_eq!(fence["value"]["occurredAt"], stop["timestamp"]);
    let birth = |command: &str, started: u64| {
        json!({
            "conversation_id":conversation, "user_id":1, "command_id":command,
            "input_projection":{"content":command},
            "config":{"model":"fixture", "_dispatchRequestStartedAtMs":started},
            "conversation_defaults":{"allowCreate":true},
            "now":cutoff.ceil() as u64 + 1,
        })
    };
    let before = call(
        "turn.create_pair",
        birth("older-send", cutoff.floor() as u64 - 1),
        Some("older-send"),
    );
    assert_eq!(before, json!({"aborted":true}));
    assert!(call(
        "conversation.get",
        json!({"conv_id":conversation,"user_id":1}),
        None
    )
    .is_null());
    let after = call(
        "turn.create_pair",
        birth("newer-send", cutoff.ceil() as u64 + 1),
        Some("newer-send"),
    );
    assert_eq!(
        after["submittedTurn"]["projection"]["content"],
        "newer-send"
    );
}

#[cfg(unix)]
#[test]
fn supervision_intervene_stop_persists_durable_stop_fence() {
    use sha2::{Digest, Sha256};
    use tofu_db::generated_storage_operations::STORAGE_SCHEMA_VERSION;
    use tofu_db::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};

    let root = scratch("supervision-intervene-stop");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(Arc::clone(&database)));
    let server = start_server_in(root, authority.port, |_, _| {});
    let conversation = "conv-supervision-stop-fence";

    let call = |operation: &str, payload: Value, command: Option<&str>| -> Value {
        let schema = STORAGE_SCHEMA_VERSION;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let request = Request {
            correlation_id: [8; 16],
            deadline_unix_ms: now + 300_000,
            owner_id: 1,
            tenant_id: Some(1),
            command_id: command.map(str::to_owned),
            schema_id: schema,
            operation: operation.to_owned(),
            payload: serde_json::to_vec(&payload).unwrap(),
        };
        let protocol = NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: schema,
        };
        let scope = AuthenticatedScope {
            owner_id: 1,
            tenant_id: Some(1),
        };
        let admitted = admit_request(&request, protocol, scope, now).unwrap();
        let bytes = execute_admitted_request(&mut database.lock().unwrap(), admitted, now).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    };

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    call(
        "conversation.create",
        json!({
            "conv_id": conversation,
            "user_id": 1,
            "title": "Supervision Stop Test",
            "created_at": now_ms,
            "settings": {},
        }),
        Some("create-conv-sup-stop"),
    );

    let route = format!("/api/v4/conversations/{conversation}/intervene");
    let body = json!({"action": "stop", "reason": "stale_ship"}).to_string();
    let response = request_with_body(server.address, "POST", &route, None, &body);
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    drop(server);

    let key = format!("1:{:x}", Sha256::digest(conversation.as_bytes()));
    let fence = call(
        "record.get",
        json!({"namespace": "conversation.pending_abort.v1", "key": key}),
        None,
    );
    assert!(
        fence["value"]["occurredAt"].as_f64().is_some(),
        "tofu conv stop must persist conversation.pending_abort.v1 fence, got: {fence}"
    );
    assert_eq!(fence["value"]["owner"], 1);
    assert_eq!(fence["value"]["conversationId"], conversation);
}

#[test]
fn conversation_stop_fences_an_older_send_while_its_http_body_is_in_flight() {
    let root = scratch("conversation-stop-inflight-body");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let server = start_server_in(root, authority.port, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let conversation = "stop-during-body";
    let route = format!("/api/v4/conversations/{conversation}/turns");
    let body = |id| {
        json!({"commandId":id,"message":{"text":"Plain input"},
            "config":{"model":"fixture"},"conversation":{"allowCreate":true}})
        .to_string()
    };
    let older = body("received-before-stop");
    let mut pending = BufReader::new(
        TcpStream::connect_timeout(&server.address, Duration::from_secs(5)).unwrap(),
    );
    pending
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        pending.get_mut(),
        "POST {route} HTTP/1.1\r\nHost: test\r\nExpect: 100-continue\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        older.len(),
    ).unwrap();
    let mut interim = String::new();
    pending.read_line(&mut interim).unwrap();
    assert!(interim.starts_with("HTTP/1.1 100 Continue"), "{interim}");
    pending.read_line(&mut interim).unwrap();
    assert!(interim.ends_with("\r\n\r\n"), "{interim}");
    let stop = request_with_body(
        server.address,
        "POST",
        &format!("/api/v4/chat/abort-conv/{conversation}"),
        None,
        "",
    );
    assert!(stop.starts_with("HTTP/1.1 200 "), "{stop}");
    // Separate the two observations even when the server rounds its timestamps
    // to milliseconds. The interim response establishes the earlier ordering.
    thread::sleep(Duration::from_millis(2));
    pending.get_mut().write_all(older.as_bytes()).unwrap();
    let mut rejected = String::new();
    pending.read_to_string(&mut rejected).unwrap();
    assert!(rejected.starts_with("HTTP/1.1 200 "), "{rejected}");
    let rejected: Value = serde_json::from_str(rejected.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(rejected["data"]["aborted"], true, "{rejected}");
    assert!(rejected["data"].get("attempt").is_none());

    let fresh = request_with_body(
        server.address,
        "POST",
        &route,
        None,
        &body("received-after-stop"),
    );
    assert!(fresh.starts_with("HTTP/1.1 200 "), "{fresh}");
    let fresh: Value = serde_json::from_str(fresh.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        fresh["data"]["submittedTurn"]["projection"]["content"], "Plain input",
        "{fresh}"
    );
    assert!(fresh["data"]["attempt"]["taskId"].is_string(), "{fresh}");
}

#[test]
fn ordinary_browser_send_persists_a_worker_job_through_native_storage() {
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    let root = scratch("native-browser-send");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let server = start_server_in(root, authority.port, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let conversation = "native-browser-conversation";
    let route = format!("/api/v4/conversations/{conversation}/turns");
    let submit = |command_id: &str, status: u16| -> Value {
        let response = request_with_body(
            server.address, "POST", &route, None,
            &json!({
                "commandId":command_id,"inputTurn":null,"actor":"assistant","kind":"reply","laneId":"main",
                "message":{"text":"Run this native Turn","images":[],"_msgId":command_id,"ctx":{"roots":[]}},
                "config":{"model":"fixture","modelRef":null,"projectPaths":[],"projectPath":"","autopilot":false},
                "conversation":{"allowCreate":true,"title":"Native browser fixture","settings":{}}
            }).to_string(),
        );
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let accepted = submit("stable-send", 200)["data"].clone();
    assert_eq!(accepted["conversationId"], conversation);
    assert_eq!(
        accepted["submittedTurn"]["projection"]["content"],
        "Run this native Turn"
    );
    let task = accepted["attempt"]["taskId"].as_str().unwrap();
    let attempt = accepted["attempt"]["attemptId"].as_str().unwrap();
    assert_eq!(task, format!("conversation-attempt:{attempt}"));
    assert!(!accepted["turn"]["turnId"].as_str().unwrap().is_empty());
    let replay = submit("stable-send", 200)["data"].clone();
    assert_eq!(replay["idempotentReplay"], true);
    assert_eq!(replay["attempt"]["attemptId"], attempt);
    assert_eq!(replay["attempt"]["taskId"], task);
    assert_eq!(submit("competing-send", 409)["code"], "turn_in_progress");
    let query = json!({"user_id":1,"task_id":task});
    let job = client
        .query("worker_job.get", query.as_object(), None, None)
        .unwrap();
    assert_eq!(job["status"], "queued");
    assert_eq!(job["payload"]["attemptId"], attempt);
    assert_eq!(job["payload"]["principal"]["owner_user_id"], 1);
    assert_eq!(job["payload"]["principal"]["tenant_id"], "1");

    // This is the generated browser's actual default snapshot query when the
    // page reloads while an admitted Attempt is still waiting for the resident worker.
    let snapshot = get(
        server.address,
        &format!("/api/v4/conversations/{conversation}/sync?segmentPayload=refs&toolPayload=lazy&turnWindow=tail-96&artifactHint=has-any&providerReplayPayload=none"),
    );
    assert!(snapshot.starts_with("HTTP/1.1 200 "), "{snapshot}");
    let snapshot: Value = serde_json::from_str(snapshot.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(snapshot["contract"], "tofu.conversation-sync.snapshot/v1");
    assert_eq!(snapshot["conversationId"], conversation);
    assert_eq!(snapshot["scope"]["ownerId"], 1);
    assert_eq!(snapshot["attempts"][0]["attemptId"], attempt);
    assert_eq!(snapshot["attempts"][0]["taskId"], task);
    assert!(
        snapshot["cursor"].as_str().unwrap().starts_with("c2."),
        "{snapshot}"
    );
    assert_eq!(
        snapshot["turns"][0]["projection"]["content"],
        "Run this native Turn"
    );
    let page = get(
        server.address,
        &format!(
            "/api/v4/conversations/{conversation}/turns/history?segmentPayload=refs&toolPayload=lazy&providerReplayPayload=none&laneId=main&beforeOrdinal=1&limit=1&syncSeq={}&cursor={}",
            snapshot["syncSeq"].as_i64().unwrap(),
            snapshot["cursor"].as_str().unwrap(),
        ),
    );
    assert!(page.starts_with("HTTP/1.1 200 "), "{page}");
    let page: Value = serde_json::from_str(page.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(page["contract"], "tofu.conversation-sync.turn-page/v1");
    assert_eq!(page["cursor"], snapshot["cursor"]);
    assert_eq!(page["turns"][0]["turnId"], snapshot["turns"][0]["turnId"]);
    assert_eq!(page["turns"].as_array().unwrap().len(), 1);
}

#[test]
fn ordinary_browser_regenerate_persists_one_attempt_on_the_existing_reply() {
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    let root = scratch("native-browser-regenerate");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let store = |operation: &str, receipt: &str, body: Value| {
        client
            .command(operation, body.as_object(), Some(receipt), None)
            .unwrap()
    };
    let conversation = "native-browser-regenerate";
    store(
        "conversation.create",
        "regenerate-fixture",
        json!({
            "conv_id":conversation,"user_id":1,"settings":{"model":"fixture"},
        }),
    );
    let original = store(
        "turn.append_settled",
        "input-fixture",
        json!({
            "conversation_id":conversation,"user_id":1,"command_id":"input","turn_id":"original-input",
            "actor":"human","kind":"input","projection":{"content":"Original input","timestamp":123},
        }),
    );
    let source = store(
        "turn.append_settled",
        "reply-fixture",
        json!({
            "conversation_id":conversation,"user_id":1,"command_id":"answer","turn_id":"original-answer",
            "actor":"assistant","kind":"reply","projection":{"content":"Previous response"},
        }),
    );
    let tail = store(
        "turn.append_settled",
        "later-fixture",
        json!({
            "conversation_id":conversation,"user_id":1,"command_id":"later","turn_id":"original-later",
            "actor":"human","kind":"input","projection":{"content":"Text to keep until reviewed"},
        }),
    );
    let server = start_server_in(root, authority.port, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let route = format!("/api/v4/conversations/{conversation}/turns/original-answer/attempts");
    let body = json!({
        "commandId":"browser-regenerate","operation":"regenerate",
        "expectedProjectionRevision":source["turn"]["projectionRevision"],
        "config":{"model":"fixture","modelRef":null},
    });
    let submit = |body: &Value, status| {
        let response = request_with_body(server.address, "POST", &route, None, &body.to_string());
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let mut editing = body;
    editing["inputUpdate"] = json!({
        "content":"Edited input","images":[],"timestamp":999,
        "segments":[{"type":"text","blockId":"text:terminal","text":"Original input"}],
        "contextSnapshot":{"blockId":"turn-context","snapshot":{"model":"fixture"}},
    });
    assert_eq!(submit(&editing, 400)["code"], "bad_request");
    editing["expectedInputProjectionRevision"] = original["turn"]["projectionRevision"].clone();
    let mut deleting = editing.clone();
    deleting["discardLaterTurnIds"] = json!(["unsafe-delete"]);
    assert_eq!(submit(&deleting, 400)["code"], "bad_request");
    let review = submit(&editing, 409);
    assert_eq!(review["error"]["kind"], "later_turns_unacknowledged");
    assert_eq!(review["laterTurns"]["turnIds"], json!(["original-later"]));
    assert_eq!(
        review["laterTurns"]["turns"][0]["preview"],
        "Text to keep until reviewed"
    );
    editing["discardLaterTurnIds"] = review["laterTurns"]["turnIds"].clone();
    editing["config"]["discardLaterTurnsReviewRevision"] =
        review["laterTurnsReviewRevision"].clone();
    store(
        "turn.projection.update",
        "same-id-change",
        json!({
            "conversation_id":conversation,"user_id":1,"turn_id":"original-later",
            "expected_projection_revision":tail["turn"]["projectionRevision"],
            "projection":{"content":"The same Turn changed after review"},
        }),
    );
    let renewed = submit(&editing, 409);
    assert_eq!(renewed["error"]["kind"], "later_turns_changed");
    assert_eq!(renewed["laterTurns"]["turnIds"], json!(["original-later"]));
    assert_eq!(
        renewed["laterTurns"]["turns"][0]["preview"],
        "The same Turn changed after review"
    );
    assert_ne!(
        renewed["laterTurnsReviewRevision"],
        review["laterTurnsReviewRevision"]
    );
    editing["config"]["discardLaterTurnsReviewRevision"] =
        renewed["laterTurnsReviewRevision"].clone();
    let result = submit(&editing, 200)["data"].clone();
    assert_eq!(result["conversationId"], conversation);
    assert_eq!(result["turn"]["turnId"], "original-answer");
    assert_eq!(result["turn"]["status"], "pending");
    assert_eq!(result["attempt"]["operation"], "regenerate");
    assert_eq!(result["deletedTurnIds"], json!(["original-later"]));
    assert_eq!(result["submittedTurn"]["turnId"], "original-input");
    assert_eq!(
        result["submittedTurn"]["projection"]["content"],
        "Edited input"
    );
    assert_eq!(
        result["submittedTurn"]["projection"]["segments"][0]["text"],
        "Edited input"
    );
    assert_eq!(result["submittedTurn"]["projection"]["timestamp"], 123);
    let task = result["attempt"]["taskId"].as_str().unwrap();
    assert_eq!(
        task,
        format!(
            "conversation-attempt:{}",
            result["attempt"]["attemptId"].as_str().unwrap()
        )
    );
    assert_eq!(submit(&editing, 200)["data"]["attempt"], result["attempt"]);
    let mut stale = editing;
    stale["commandId"] = json!("stale-browser-retry");
    assert_eq!(submit(&stale, 409)["code"], "turn_projection_stale");
    let query = json!({"user_id":1,"task_id":task});
    let job = client
        .query("worker_job.get", query.as_object(), None, None)
        .unwrap();
    assert_eq!(job["status"], "queued");
    assert_eq!(job["payload"]["principal"]["tenant_id"], "1");
    assert_eq!(job["payload"]["operation"], "regenerate");
}

#[test]
fn motion_creation_publishes_and_serves_an_owned_film() {
    use std::os::unix::fs::PermissionsExt;
    let authority = fake_authority();
    let server = start_server_with("motion-create", authority.port, |root, command| {
        let install = |name: &str, script: &str| {
            let path = root.join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            path
        };
        let render = install(
            "motion-render",
            r#"#!/bin/sh
test -s assets/gsap-3.14.2.min.js || exit 1
for out do :; done
printf '%s' 'verified fixture film' > "$out"
"#,
        );
        let probe = install(
            "motion-probe",
            r#"#!/bin/sh
printf '%s\n' '{"streams":[{"codec_type":"video","codec_name":"h264","r_frame_rate":"30/1","width":1080,"height":1080,"duration":"1.5"}]}'
"#,
        );
        command
            .env("TOFU_HYPERFRAMES_BIN", render)
            .env("TOFU_FFPROBE", probe)
            .env("TOFU_FFMPEG", "/bin/true");
    });
    let response = request_with_body(
        server.address,
        "POST",
        "/api/v4/motion/videos",
        None,
        r#"{"srt":"1\n00:00:00,000 --> 00:00:01,500\nCaption\n","aspect":"1080x1080","narration":false,"creative_mode":"director"}"#,
    );
    let parse = |response: &str| {
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let receipt = parse(&response);
    let id = receipt["data"]["task_id"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let state = parse(&get(
            server.address,
            &format!("/api/v4/motion/videos/poll/{id}?cursor=0"),
        ));
        if state["data"]["done"] == true {
            assert_eq!(state["data"]["status"], "done", "{state}");
            break;
        }
        assert!(Instant::now() < deadline, "{state}");
        thread::sleep(Duration::from_millis(10));
    }
    let published = get(server.address, &format!("/api/v4/motion/videos/{id}/file"));
    assert!(published.starts_with("HTTP/1.1 200 "), "{published}");
    assert!(published.ends_with("verified fixture film"));
    let scenes = parse(&get(
        server.address,
        &format!("/api/v4/motion/videos/{id}/scenes"),
    ));
    assert_eq!(scenes["data"]["scenes"][0]["text"], "Caption");
}

#[test]
fn public_project_consultation_queues_exact_association_and_isolates_batch_failures() {
    use sha2::{Digest, Sha256};
    use tofu_db::generated_storage_operations::STORAGE_SCHEMA_VERSION;
    use tofu_db::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
    use tofu_project::dispatch_repo_core::{repo_batch_assignment_id, repo_batch_requests_derive};

    let directory = scratch("public-project-consultation");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&directory.join("db")).unwrap(),
    ));
    let project = directory.join("project");
    std::fs::create_dir(&project).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let timestamp = now.as_secs_f64();
    let call = |owner, operation: &str, body: Value, command: Option<&str>| {
        let schema = STORAGE_SCHEMA_VERSION;
        let request = Request {
            correlation_id: [9; 16],
            deadline_unix_ms: now.as_millis() as u64 + 300_000,
            owner_id: owner,
            tenant_id: Some(1),
            command_id: command.map(str::to_owned),
            schema_id: schema,
            operation: operation.to_owned(),
            payload: serde_json::to_vec(&body).unwrap(),
        };
        let protocol = NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: schema,
        };
        let scope = AuthenticatedScope {
            owner_id: owner,
            tenant_id: Some(1),
        };
        let admitted = admit_request(&request, protocol, scope, now.as_millis() as u64).unwrap();
        let bytes = execute_admitted_request(
            &mut database.lock().unwrap(),
            admitted,
            now.as_millis() as u64,
        )
        .unwrap_or_else(|error| panic!("{operation}: {error:?}"));
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    for id in [
        "lead",
        "worker",
        "supported",
        "stopped",
        "unsupported",
        "invalid-one",
        "invalid-two",
        "browser-worker",
        "legacy-worker",
        "scope-unqueued",
    ] {
        call(
            1,
            "conversation.create",
            json!({"conv_id":id,"user_id":1,"settings":{"projectPath":project}}),
            Some(id),
        );
    }
    let source = call(
        1,
        "turn.append_settled",
        json!({
            "conversation_id":"lead","user_id":1,"command_id":"human-source",
            "actor":"human","kind":"input","projection":{"content":"human"},"turn_id":"source",
        }),
        Some("human-source"),
    );
    let project_key = format!(
        "1:{:x}",
        Sha256::digest(project.to_str().unwrap().as_bytes())
    );
    let route = |verb: &str| format!("/api/v4/project/coordination/{verb}/dispatch");
    call(
        1,
        "record.put",
        json!({
            "namespace":"project.coordination.binding.v1","key":project_key,"expected_version":0,
            "value":{"projectPath":project,"conversationId":"lead","revision":8,"availability":"available"},
        }),
        Some("binding"),
    );
    let witness = json!({"conversationId":"lead","turnId":"source","projectionRevision":source["turn"]["projectionRevision"]});
    let budget = json!({"deadline":timestamp+180.0,"maxTokens":800,"maxModelRequests":1});
    let request = |recipient| {
        json!({
            "projectPath":project,"coordinatorId":"lead","recipientId":recipient,
            "authorizationSource":witness,"brief":"Compare both choices","model":"frozen-model","budget":budget,
        })
    };
    let grant = json!({
        "owner":1,"tenant":null,"subject":"user:1","createdAt":timestamp-5.0,"revoked":false,
        "revision":2,"bindingRevision":8,"lifecycleVersion":1,
    });
    let assignment = |id: &str, request: Value| {
        json!({
            "collection":"assignments","id":id,"expected_version":0,
            "value":{"id":id,"request":request,"grant":grant,"execution":null},
        })
    };
    let legacy = assignment("legacy", request("legacy-worker"))["value"].clone();
    let scope_id = tofu_project::dispatch_changes_budget::sc_command_identity(
        &project_key,
        &json!("scope-history"),
        256,
    )
    .unwrap();
    let notification_id = "ee7c35cf-31de-4ebc-8657-a52f61195072";
    let mailbox = format!(
        r#"{{"owner": 1, "project": {}, "recipient": "worker"}}"#,
        serde_json::to_string(&project).unwrap()
    );
    call(
        1,
        "record.put",
        json!({
            "namespace":"project.conversation_messages.v1",
            "key":format!("{:x}", Sha256::digest(mailbox.as_bytes())),
            "expected_version":0,
            "value":{"binding":{"owner":1,"project":project,"recipient":"worker"},"messages":[{
                "id":notification_id,"revision":4,"state":"input_confirmed","sender":"lead",
                "kind":"steer","content":"Conclude finished work","decision":"accept",
            }]},
        }),
        Some("scope-notification"),
    );
    let scope_change = json!({
        "changeId":scope_id,"owner":1,"tenant":"","subject":"user:1","createdAt":timestamp-3.0,
        "request":{"projectPath":project,"coordinatorId":"lead","authorizationSource":witness,
            "kind":"shrink","note":"Conclude finished work","targets":[{"assignmentId":"retained-result","grantRevision":2}]},
        "revocations":[{"assignmentId":"retained-result","grantRevision":2,"revokedRevision":3,
            "recipientId":"worker","execution":null,"cancellation":{"state":"unbound","error":"","status":""}}],
        "notifications":[{"recipientId":"worker","state":"submitted","messageId":notification_id,"error":""}],
    });
    let read_legacy = || {
        call(
            1,
            "record.get",
            json!({
                "namespace":"project.dispatch.v1","key":project_key,
            }),
            None,
        )
    };
    call(
        1,
        "record.put",
        json!({
            "namespace":"project.dispatch.v1","key":project_key,"expected_version":0,
            "value":{"binding":{"owner":1,"projectPath":project},"assignments":[legacy],"scopeChanges":[scope_change]},
        }),
        Some("legacy-project-grants"),
    );
    let batch = |id: &str, recipients: &[&str], invalid: bool| {
        let workers: Vec<Value> = recipients.iter().map(|recipient| {
            json!({"recipientId":recipient,"brief":"Compare","model":"frozen-model","budget":budget})
        }).collect();
        let batch_request = json!({
            "projectPath":project,"coordinatorId":"lead","authorizationSource":witness,
            "objective":"Compare choices","workers":workers,
            "budget":{"deadline":timestamp+180.0,"maxTokens":800*workers.len(),"maxModelRequests":workers.len()},
        });
        let children = repo_batch_requests_derive(&batch_request).unwrap();
        let ids: Vec<_> = (0..children.len())
            .map(|index| repo_batch_assignment_id(id, index).unwrap())
            .collect();
        let mut rows: Vec<_> = ids
            .iter()
            .zip(children)
            .map(|(id, request)| assignment(id, request))
            .collect();
        if invalid {
            rows[1]["value"]["grant"]["tenant"] = json!("foreign");
        }
        rows.push(json!({
            "collection":"batches","id":id,"expected_version":0,
            "value":{"id":id,"request":batch_request,"assignmentIds":ids},
        }));
        (ids, rows)
    };
    let batch_id = "64d8102b-0f79-44e5-a911-69af6ad32f12";
    let (ids, children) = batch(batch_id, &["supported", "stopped"], false);
    let invalid_id = "27fc9a43-5d1d-46a0-9f67-e0bb0986e019";
    let (invalid_ids, invalid_children) = batch(invalid_id, &["invalid-one", "invalid-two"], true);
    let mut too_many = request("unsupported");
    too_many["budget"]["maxModelRequests"] = json!(2);
    let mut changes = vec![
        assignment("single", request("worker")),
        assignment("unsupported", too_many),
        assignment("scope-unqueued", request("scope-unqueued")),
    ];
    changes.extend(children);
    changes.extend(invalid_children);
    call(
        1,
        "project.dispatch.commit",
        json!({
            "user_id":1,"project_path":project,"head":{"dagPump":{"owned":true}},"expected_revision":0,"changes":changes,
        }),
        Some("grants"),
    );
    let mut foreign = assignment("foreign", request("worker"));
    foreign["value"]["grant"]["owner"] = json!(2);
    call(
        2,
        "project.dispatch.commit",
        json!({
            "user_id":2,"project_path":project,"head":{},"expected_revision":0,"changes":[foreign],
        }),
        Some("foreign-grant"),
    );
    // A genuine pre-existing worker-backed pending Turn survives boot recovery
    // and blocks its own batch child.
    let busy_principal = json!({
        "kind":"user","subject_id":"1","owner_user_id":1,"tenant_id":"1","scopes":[],
    });
    call(
        1,
        "turn.create_pair",
        json!({
            "user_id":1,"conversation_id":"stopped","command_id":"busy",
            "expected_conversation_revision":0,"input_actor":"human","input_kind":"input",
            "input_projection":{"content":"human lane owner"},
            "config":{
                "_conversationExecutionIdentity":{
                    "version":1,"attended":true,"principal":busy_principal,
                },
            },
            "dispatch_worker":true,
            "dispatch_principal":busy_principal,
        }),
        Some("busy"),
    );
    let authority = authority_with_database(Some(database.clone()));
    let server = start_server("real-project-consultation", authority.port);
    let post = |kind: &str, field: &str, id: &str, status: u16| {
        let response = request_with_body(
            server.address,
            "POST",
            &route(kind),
            None,
            &json!({"projectPath":project,field:id}).to_string(),
        );
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}\n{:?}",
            authority.seen.lock().unwrap()
        );
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let read = |id: &str| {
        call(
            1,
            "project.dispatch.get",
            json!({
                "user_id":1,"project_path":project,"collection":"assignments","id":id,
            }),
            None,
        )["value"]
            .clone()
    };

    let legacy_history = format!(
        "/api/v4/project/coordination/assignments?path={}&assignmentId=legacy",
        project.display(),
    );
    let before = get(server.address, &legacy_history);
    assert!(before.starts_with("HTTP/1.1 200 "), "{before}");
    let scopes = format!(
        "/api/v4/project/coordination/scope-changes?path={}",
        project.display()
    );
    let load_scopes = |url: &str| {
        let response = get(server.address, url);
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        body["data"]["scopeChanges"].clone()
    };
    let scope_before = load_scopes(&scopes);
    assert_eq!(scope_before[0]["changeId"], scope_id);
    assert_eq!(scope_before[0]["stopConfirmed"], true);
    assert_eq!(
        scope_before[0]["notifications"][0]["messageEvidence"],
        json!({
            "id":notification_id,"revision":4,"state":"input_confirmed","decision":"accept",
        })
    );
    assert_eq!(
        scope_before,
        load_scopes(&format!("{scopes}&commandId=scope-history"))
    );
    assert_eq!(load_scopes(&format!("{scopes}&commandId=other")), json!([]));
    assert_eq!(read_legacy()["version"], 1, "GET must not start cutover");
    let frozen = call(
        1,
        "project.dispatch.commit",
        json!({
            "user_id":1,"project_path":project,"legacy_cutover":true,
        }),
        Some("freeze-legacy-authorization"),
    );
    assert_eq!(frozen, json!({"ready":false}));
    let (arrived, reached) = mpsc::channel();
    let (release, released) = mpsc::channel();
    *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
        operation: "project.dispatch.commit",
        kind: None,
        disconnect: true,
        arrived,
        release: released,
    });
    let (first_legacy, second_legacy) = std::thread::scope(|scope| {
        let first = scope.spawn(|| post("assignments", "assignmentId", "legacy", 200));
        let command = reached
            .recv_timeout(HTTP_RESPONSE_TIMEOUT)
            .unwrap()
            .unwrap();
        assert!(
            command.starts_with("project-dispatch-cutover:"),
            "{command}"
        );
        assert_eq!(read_legacy()["version"], 2);
        assert_eq!(read_legacy()["value"]["original"]["assignments"][0], legacy);
        assert!(read(&tofu_project::dispatch_repo_ext::seg_key("legacy")).is_null());
        let during = get(server.address, &legacy_history);
        assert!(during.starts_with("HTTP/1.1 200 "), "{during}");
        release.send(()).unwrap();
        let second = post("assignments", "assignmentId", "legacy", 200);
        (first.join().unwrap(), second)
    });
    assert_eq!(first_legacy["data"], second_legacy["data"]);
    let imported = read(&tofu_project::dispatch_repo_ext::seg_key("legacy"));
    assert_eq!(imported["sequence"], 1);
    assert_eq!(imported["record"]["grant"], legacy["grant"]);
    assert_eq!(imported["record"]["request"], legacy["request"]);
    assert_eq!(
        imported["record"]["execution"],
        first_legacy["data"]["execution"]
            .as_object()
            .map(|execution| json!({
                "attemptId":execution["attemptId"],"turnId":execution["turnId"],
            }))
            .unwrap()
    );
    let source_receipt = read_legacy();
    assert_eq!(source_receipt["version"], 3);
    assert_eq!(source_receipt["value"]["sourceVersion"], 1);
    assert_eq!(source_receipt["value"]["original"], Value::Null);
    assert_eq!(load_scopes(&scopes), scope_before);
    assert_eq!(
        load_scopes(&format!("{scopes}&commandId=scope-history")),
        scope_before
    );
    let after = get(server.address, &legacy_history);
    let after: Value = serde_json::from_str(after.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(after["data"]["assignments"].as_array().unwrap().len(), 1);

    let unsupported = post("assignments", "assignmentId", "unsupported", 501);
    assert_eq!(unsupported["code"], "project_dispatch_scope_unavailable");
    assert!(read("unsupported")["execution"].is_null());
    post("assignments", "assignmentId", "foreign", 404);
    post("batches", "batchId", invalid_id, 403);
    assert!(read(&invalid_ids[0])["execution"].is_null());

    let first = post("assignments", "assignmentId", "single", 200)["data"].clone();
    assert_eq!(first["dispatch"], "accepted");
    let replay = post("assignments", "assignmentId", "single", 200)["data"].clone();
    assert_eq!(first, replay);
    let attempt = first["execution"]["attemptId"].as_str().unwrap();
    let task = format!("conversation-attempt:{attempt}");
    let job = call(
        1,
        "worker_job.get",
        json!({"user_id":1,"task_id":task}),
        None,
    );
    assert_eq!(job["taskId"], task);
    assert_eq!(job["payload"]["attemptId"], attempt);
    assert_eq!(
        read("single")["execution"]["attemptId"],
        first["execution"]["attemptId"]
    );
    assert_eq!(first["execution"]["status"], "pending");
    assert_eq!(first["execution"]["taskId"], task);

    let partial = post("batches", "batchId", batch_id, 200)["data"].clone();
    assert_eq!(partial["dispatches"][0]["status"], "accepted");
    assert_eq!(partial["dispatches"][1]["status"], "deferred");
    assert_eq!(
        partial["assignments"][0]["execution"]["attemptId"],
        read(&ids[0])["execution"]["attemptId"]
    );
    assert!(read(&ids[1])["execution"].is_null());
    let replay = post("batches", "batchId", batch_id, 200)["data"].clone();
    assert_eq!(partial, replay);

    let address = server.address;
    let scope_endpoint = "/api/v4/project/coordination/scope-changes";
    let mutate = |endpoint: &str, command: &str, input: &Value, status| {
        let body = input.to_string();
        let mut stream = TcpStream::connect(address).unwrap();
        // Scope changes wait for durable cancellation and mailbox effects after publication.
        let read_budget = if endpoint == scope_endpoint {
            HTTP_RESPONSE_TIMEOUT.saturating_add(PAUSED_STORAGE_TIMEOUT)
        } else {
            HTTP_RESPONSE_TIMEOUT
        };
        stream.set_read_timeout(Some(read_budget)).unwrap();
        write!(stream,
            "POST {endpoint} HTTP/1.1\r\nHost: test\r\nContent-Type: application/json\r\nIdempotency-Key: {command}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        ).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap_or_else(|error| {
            panic!("{endpoint} ({command}) did not complete within {read_budget:?}: {error}\n{response}")
        });
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let authorize = |input: &Value, status| {
        mutate(
            "/api/v4/project/coordination/assignments",
            "browser-assignment",
            input,
            status,
        )
    };
    let requested = request("browser-worker");
    let (created, retry) = std::thread::scope(|scope| {
        let first = scope.spawn(|| authorize(&requested, 200));
        let second = authorize(&requested, 200);
        (first.join().unwrap(), second)
    });
    let id = created["data"]["assignmentId"].as_str().unwrap();
    assert_eq!(created["data"]["dispatch"], "accepted");
    assert_eq!(retry["data"], created["data"]);
    let mut changed = requested;
    changed["model"] = json!("changed-model");
    authorize(&changed, 409);
    let head = call(
        1,
        "project.dispatch.get",
        json!({
            "user_id":1,"project_path":project,"collection":"head","id":"root",
        }),
        None,
    );
    assert_eq!(head["value"]["state"]["dagPump"]["owned"], true);
    assert_eq!(head["value"]["state"]["phase"], "ready");
    assert_eq!(head["value"]["state"]["counts"]["assignments"], 2);
    let index = call(
        1,
        "project.dispatch.get",
        json!({
            "user_id":1,"project_path":project,"collection":"indexes","id":"assignments:order:00000000000000000003",
        }),
        None,
    );
    assert_eq!(index["value"]["id"], id);
    let stored = read(&tofu_project::dispatch_repo_ext::seg_key(id));
    assert!(read(id).is_null());
    assert_eq!(stored["record"]["grant"]["bindingRevision"], 8);
    assert_eq!(stored["record"]["grant"]["revision"], 1);
    assert_eq!(
        stored["record"]["execution"]["attemptId"],
        created["data"]["execution"]["attemptId"]
    );
    let staged = call(
        1,
        "turn.create_pair",
        json!({
            "user_id":1,"conversation_id":"scope-unqueued","command_id":"project-dispatch:scope-unqueued",
            "expected_conversation_revision":0,"dispatch_mode":"project_dispatch_birth_v1",
            "project_birth":{"assignment_id":"scope-unqueued","project_path":project,"tenant":null,"assignment_version":1},
        }),
        Some("project-dispatch:scope-unqueued"),
    );
    let staged_attempt = staged["projectExecution"]["attemptId"].as_str().unwrap();
    let staged_task = format!("conversation-attempt:{staged_attempt}");
    assert!(call(
        1,
        "worker_job.get",
        json!({"user_id":1,"task_id":staged_task}),
        None
    )
    .is_null());

    let scope_command = "browser-scope-shrink";
    let scope_request = json!({
        "projectPath":project,"coordinatorId":"lead","authorizationSource":witness,
        "kind":"shrink","note":"Withdraw the three pinned grants",
        "targets":[
            {"assignmentId":"unsupported","grantRevision":2},{"assignmentId":id,"grantRevision":1},
            {"assignmentId":"scope-unqueued","grantRevision":2},
        ],
    });
    let mut stale = scope_request.clone();
    stale["targets"][1]["grantRevision"] = json!(99);
    mutate(scope_endpoint, scope_command, &stale, 409);
    assert_eq!(read("unsupported")["grant"]["revoked"], false);
    assert_eq!(
        read(&tofu_project::dispatch_repo_ext::seg_key(id))["record"]["grant"]["revoked"],
        false
    );
    let scoped_history = format!("{scopes}&commandId={scope_command}");
    assert_eq!(load_scopes(&scoped_history), json!([]));

    let set_lead = |version, conversation, command| {
        call(
            1,
            "record.put",
            json!({
                "namespace":"project.coordination.binding.v1","key":project_key,"expected_version":version,
                "value":{"projectPath":project,"conversationId":conversation,"revision":version + 8,"availability":"available"},
            }),
            Some(command),
        )
    };
    let (arrived, reached) = mpsc::channel();
    let (release, released) = mpsc::channel();
    *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
        operation: "project.dispatch.commit",
        kind: None,
        disconnect: false,
        arrived,
        release: released,
    });
    std::thread::scope(|scope| {
        let stale = scope.spawn(|| mutate(scope_endpoint, scope_command, &scope_request, 409));
        let command = reached
            .recv_timeout(HTTP_RESPONSE_TIMEOUT)
            .unwrap()
            .unwrap();
        assert!(command.starts_with("project-scope-change:"), "{command}");
        set_lead(1, "supported", "rotate-before-scope-commit");
        release.send(()).unwrap();
        stale.join().unwrap();
    });
    assert_eq!(read("unsupported")["grant"]["revoked"], false);
    assert_eq!(
        read(&tofu_project::dispatch_repo_ext::seg_key(id))["record"]["grant"]["revoked"],
        false
    );
    assert_eq!(load_scopes(&scoped_history), json!([]));
    set_lead(2, "lead", "restore-coordinator-for-new-scope-command");

    let view = mutate(scope_endpoint, scope_command, &scope_request, 200)["data"].clone();
    assert_eq!(view["authorityRevoked"], true, "{view}");
    assert_eq!(view["stopConfirmed"], false, "{view}");
    assert_eq!(
        view["revocations"][0]["cancellation"]["state"], "unbound",
        "{view}"
    );
    assert_eq!(
        view["revocations"][1]["cancellation"]["state"], "signaled",
        "{view}"
    );
    assert_eq!(
        view["revocations"][2]["cancellation"]["state"], "signaled",
        "{view}"
    );
    let staged_job = call(
        1,
        "worker_job.get",
        json!({"user_id":1,"task_id":staged_task}),
        None,
    );
    assert_eq!(staged_job["payload"]["attemptId"], staged_attempt);
    assert!(
        staged_job["cancelRequestedAtMs"]
            .as_u64()
            .is_some_and(|at| at > 0),
        "{staged_job}"
    );
    let revoked = read(&tofu_project::dispatch_repo_ext::seg_key(id));
    assert_eq!(revoked["record"]["grant"]["revision"], 2);
    assert_eq!(revoked["record"]["grant"]["revoked"], true);
    assert_eq!(revoked["sequence"], stored["sequence"]);
    assert_eq!(read("unsupported")["grant"]["revision"], 3);
    let cancelled = call(
        1,
        "worker_job.get",
        json!({
            "user_id":1,"task_id":created["data"]["execution"]["taskId"],
        }),
        None,
    );
    assert!(
        cancelled["cancelRequestedAtMs"].as_u64().is_some(),
        "{cancelled}"
    );
    let notifications = view["notifications"].as_array().unwrap();
    assert_eq!(notifications.len(), 3);
    for notification in notifications {
        assert_eq!(notification["state"], "submitted", "{notification}");
        assert_eq!(
            notification["messageEvidence"]["id"], notification["messageId"],
            "{notification}"
        );
        assert_eq!(notification["messageEvidence"]["state"], "submitted");
        let recipient = notification["recipientId"].as_str().unwrap();
        let mailbox = format!(
            r#"{{"owner": 1, "project": {}, "recipient": {}}}"#,
            serde_json::to_string(&project).unwrap(),
            serde_json::to_string(recipient).unwrap()
        );
        let ticket = call(
            1,
            "record.get",
            json!({
                "namespace":"project.conversation_messages.v1",
                "key":format!("{:x}:tickets", Sha256::digest(mailbox.as_bytes())),
            }),
            None,
        );
        assert_eq!(ticket["version"], 1, "{ticket}");
    }
    let replay = mutate(scope_endpoint, scope_command, &scope_request, 200);
    assert_eq!(replay["data"], view);
    let retry = mutate(
        &format!("{scope_endpoint}/retry"),
        "browser-scope-retry",
        &json!({
            "projectPath":project,"changeId":view["changeId"],
        }),
        200,
    );
    assert_eq!(retry["data"], view);
    assert_eq!(load_scopes(&scoped_history), json!([view]));

    let stop_command = "browser-stop-project";
    let current = ["single", "legacy", &ids[0], &ids[1], &invalid_ids[0]];
    let targets: Vec<_> = current
        .iter()
        .map(|id| json!({"assignmentId":id,"grantRevision":2}))
        .collect();
    let mut stop = json!({
        "projectPath":project,"coordinatorId":"lead","authorizationSource":witness,
        "kind":"stop_project","note":"Stop every grant for this scope","targets":[],
    });
    mutate(scope_endpoint, stop_command, &stop, 409);
    assert_eq!(read("single")["grant"]["revoked"], false);
    stop["targets"] = json!(targets);
    let stopped = mutate(scope_endpoint, stop_command, &stop, 200)["data"].clone();
    assert_eq!(stopped["authorityRevoked"], true, "{stopped}");
    assert_eq!(
        stopped["revocations"].as_array().unwrap().len(),
        current.len()
    );
    let other_tenant = read(&invalid_ids[1]);
    assert_eq!(other_tenant["grant"]["tenant"], "foreign");
    assert_eq!(other_tenant["grant"]["revoked"], false);
    assert_eq!(stopped["stopConfirmed"], false, "{stopped}");
    assert_eq!(
        load_scopes(&format!("{scopes}&commandId={stop_command}")),
        json!([stopped])
    );
}

#[test]
fn public_project_dispatch_preserves_typed_refusal_on_an_authority_without_consultations() {
    let authority = fake_authority();
    let server = start_server("project-dispatch-unsupported", authority.port);
    let response = request_with_body(
        server.address,
        "POST",
        "/api/v4/project/coordination/assignments/dispatch",
        None,
        r#"{"assignmentId":"one","projectPath":"/project"}"#,
    );
    assert!(response.starts_with("HTTP/1.1 501 "), "{response}");
    assert!(
        response.contains("project_dispatch_scope_unavailable"),
        "{response}"
    );
    assert!(authority
        .seen
        .lock()
        .unwrap()
        .iter()
        .all(|(operation, _)| operation != "turn.create_pair"
            && operation != "turn.attempt.dispatch_worker"));
}

#[cfg(unix)]
#[test]
fn native_initial_motion_admits_once_and_recovers_scoped_playback_after_restart() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use tofu_media_studio::motion::initial_production::is_initial_task_id;

    let authority = fake_authority();
    let root = scratch("motion-initial-http");
    let executable = |name: &str, script| {
        let path = root.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    };
    executable(
        "render-fixture",
        r#"#!/bin/sh
while ! test -f "$0.go"; do kill -0 "$PPID" || exit 1; sleep 0.02; done
for out do :; done
test -f index.html && test -f assets/gsap-3.14.2.min.js || exit 1
printf '%s\n' "$out" >> "$0.calls"
printf '%s' "fixture scene" > "$out"
"#,
    );
    executable(
        "probe-fixture",
        r#"#!/bin/sh
for input do :; done
test -s "$input" || exit 1
case "$input" in
    */final_silent.mp4|*/final.mp4) duration=12 ;;
    *) duration=6 ;;
esac
printf '{"streams":[{"codec_type":"video","codec_name":"h264","width":1080,"height":1440,"r_frame_rate":"30/1","duration":"%s"}]}' "$duration"
"#,
    );
    executable(
        "codec-fixture",
        r#"#!/bin/sh
for out do :; done
case "$out" in
    */subtitle-master.gray) head -c 1555200 /dev/zero > "$out" ;;
    */subtitle-candidate.gray)
        head -c 1555200 /dev/zero > "$out"
        printf '\377' | dd of="$out" bs=1 seek=540 conv=notrunc 2>/dev/null ;;
    */final.mp4) printf '%s' "fixture film with subtitles" > "$out" ;;
    *) printf '%s' "fixture film" > "$out" ;;
esac
"#,
    );
    let configure = |root: &Path, command: &mut Command| {
        command
            .env("TOFU_HYPERFRAMES_BIN", root.join("render-fixture"))
            .env("TOFU_FFMPEG", root.join("codec-fixture"))
            .env("TOFU_FFPROBE", root.join("probe-fixture"));
    };
    let original = start_server_in(root.clone(), authority.port, configure);
    let submit = |address, body: &Value| {
        request_with_body(
            address,
            "POST",
            "/api/v4/motion/videos",
            None,
            &body.to_string(),
        )
    };
    let parsed = |response: &str, status| -> Value {
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let mut body = json!({
        "srt": "1\n00:00:01,000 --> 00:00:07,000\nFirst caption.\n\n2\n00:00:07,000 --> 00:00:13,000\nSecond caption.\n",
        "narration": false, "scene_author": false,
        "quality": "standard", "aspect": "1080x1440",
    });
    // A non-admin cannot distinguish whether caller-supplied paths exist.
    let mut unsupported = body.clone();
    unsupported["scenes_path"] = json!(root.join("caller-specified-path"));
    let deny_path = |body: &Value| {
        request_with_body(
            original.address,
            "POST",
            "/api/v4/motion/videos",
            Some("tofu_live_motion_reader"),
            &body.to_string(),
        )
    };
    let missing = parsed(&deny_path(&unsupported), 403);
    std::fs::write(root.join("caller-specified-path"), "fixture").unwrap();
    let existing = parsed(&deny_path(&unsupported), 403);
    assert_eq!(missing["code"], existing["code"]);
    let receipt = parsed(&submit(original.address, &body), 200);
    let id = receipt["data"]["task_id"].as_str().unwrap();
    assert!(is_initial_task_id(id));
    assert_eq!(receipt["data"]["deduped"], false);
    let repeat = parsed(&submit(original.address, &body), 200);
    assert_eq!(repeat["data"]["task_id"], id);
    assert_eq!(repeat["data"]["deduped"], true);
    let poll = |id| format!("/api/v4/motion/videos/poll/{id}");
    let file = |id| format!("/api/v4/motion/videos/{id}/file");
    assert_eq!(
        parsed(&get(original.address, &poll(id)), 200)["data"]["done"],
        false
    );
    assert!(get(original.address, &file(id)).starts_with("HTTP/1.1 404 "));
    std::fs::write(root.join("render-fixture.go"), "").unwrap();
    let finish = |address, id| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let data = parsed(&get(address, &poll(id)), 200)["data"].clone();
            if data["done"] == true {
                assert_eq!(data["status"], "done", "{data}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "native film did not settle: {data}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    };
    finish(original.address, id);
    assert!(get(original.address, &file(id)).ends_with("fixture film"));
    body["burn_in"] = json!(true);
    let burned = parsed(&submit(original.address, &body), 200);
    let burned_id = burned["data"]["task_id"].as_str().unwrap();
    assert_ne!(id, burned_id);
    finish(original.address, burned_id);
    assert!(get(original.address, &file(burned_id)).ends_with("fixture film with subtitles"));
    let calls = || {
        std::fs::read_to_string(root.join("render-fixture.calls"))
            .unwrap()
            .lines()
            .count()
    };
    assert_eq!(calls(), 4);

    drop(original);
    let restarted = start_server_in(root.clone(), authority.port, configure);
    let recovered = parsed(&get(restarted.address, &poll(burned_id)), 200);
    assert_eq!(recovered["data"]["status"], "done");
    assert_eq!(recovered["data"]["result"]["duration"], 12.0);
    let same = parsed(&submit(restarted.address, &body), 200);
    assert_eq!(same["data"]["task_id"], burned_id);
    assert_eq!(same["data"]["deduped"], true);
    assert_eq!(calls(), 4);

    let mut from_storyboard = body.clone();
    from_storyboard.as_object_mut().unwrap().remove("srt");
    from_storyboard["burn_in"] = json!(false);
    from_storyboard["scenes_path"] = json!(format!("motion_video/jobs/{burned_id}/scenes.json"));
    let saved = parsed(
        &request_with_body(
            restarted.address,
            "POST",
            "/api/v4/motion/videos",
            Some("tofu_live_motion_reader"),
            &from_storyboard.to_string(),
        ),
        200,
    );
    let saved_id = saved["data"]["task_id"].as_str().unwrap();
    assert!(is_initial_task_id(saved_id));
    assert_ne!(saved_id, burned_id);
    finish(restarted.address, saved_id);
    assert!(get(restarted.address, &file(saved_id)).ends_with("fixture film"));

    let path = restarted
        .data_dir
        .join("motion_video/jobs")
        .join(burned_id)
        .join("job.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest["tenant_id"] = json!(99);
    std::fs::write(path, manifest.to_string()).unwrap();
    assert!(get(restarted.address, &poll(burned_id)).starts_with("HTTP/1.1 404 "));
    assert!(get(restarted.address, &file(burned_id)).starts_with("HTTP/1.1 404 "));
}

#[test]
fn retained_bot_accounts_can_be_disabled_or_cancel_setup_via_real_storage() {
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    let directory = scratch("bot-account-stop");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&directory.join("db")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let credential = json!({"name":"channel.u1.qq.secret","managed":true});
    let seeds = [
        (
            "qq",
            json!({
                "enabled":true,"appId":"existing-qq-app","credential":credential,
                "status":{"state":"connected","connectedAtMs":42},
            }),
        ),
        (
            "wechat",
            json!({
                "enabled":true,"login":{"state":"waiting","content":"fixture"},
                "status":{"state":"authorizing"},
            }),
        ),
        (
            "wecom",
            json!({
                "enabled":true,"pairing":{"code":"TEST-PAIR"},
                "status":{"state":"connected","connectedAtMs":43},
            }),
        ),
    ];
    let lookup =
        |channel: &str| json!({"namespace":"channels.v1","key":format!("u1/account/{channel}")});
    for (channel, seed) in seeds {
        let mut payload = lookup(channel);
        payload["value"] = seed;
        payload["expected_version"] = json!(0);
        client
            .command("record.put", payload.as_object(), Some(channel), None)
            .unwrap();
    }
    let server = start_server_in(directory, authority.port, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let put = |channel: &str, payload: &str, status| {
        let response = request_with_body(
            server.address,
            "PUT",
            &format!("/api/v4/channels/{channel}"),
            None,
            payload,
        );
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{channel} {payload}: {response}"
        );
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let qq = put("qq", r#"{"enabled":false}"#, 200);
    assert_eq!(qq["data"]["enabled"], false);
    assert_eq!(qq["data"]["status"]["state"], "disabled");
    assert!(qq["data"]["status"]["connectedAtMs"].is_null());
    let wechat = put("wechat", r#"{"login":false}"#, 200);
    assert_eq!(wechat["data"]["enabled"], false);
    assert!(wechat["data"]["login"].is_null());
    let wecom = put("wecom", r#"{"pair":false}"#, 200);
    assert_eq!(wecom["data"]["enabled"], true);
    assert_eq!(wecom["data"]["status"]["connectedAtMs"], 43);
    assert!(wecom["data"]["pairingCode"].is_null());
    let enable = put("qq", r#"{"enabled":true}"#, 200);
    assert_eq!(enable["data"]["enabled"], true);
    assert_eq!(enable["data"]["status"]["state"], "starting");

    let saved = |channel| {
        client
            .query("record.get", lookup(channel).as_object(), None, None)
            .unwrap()
    };
    let qq = saved("qq");
    assert!(qq["version"].as_i64().unwrap_or(0) >= 3);
    assert_eq!(qq["value"]["enabled"], true);
    assert_eq!(qq["value"]["credential"], credential);
    assert_eq!(qq["value"]["appId"], "existing-qq-app");
    assert_eq!(saved("wechat")["value"]["enabled"], false);
    assert!(saved("wechat")["value"]["login"].is_null());
    assert_eq!(saved("wecom")["value"]["enabled"], true);
    assert!(saved("wecom")["value"]["pairing"].is_null());
}

#[test]
fn text_export_reads_only_the_owned_head_and_tail_from_real_storage() {
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    let directory = scratch("bounded-text-export");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&directory.join("db")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let conversation = "text-export-conversation";
    client
        .command(
            "conversation.create",
            json!({"conv_id":conversation, "title":"Reference fixture"}).as_object(),
            Some("create-text-export"),
            None,
        )
        .unwrap();
    for index in 0..70 {
        let command = format!("export-turn-{index}");
        let result = client
            .command(
                "turn.append_settled",
                json!({
                    "conversation_id":conversation, "user_id":1,
                    "command_id":command, "turn_id":command, "actor":"human",
                    "projection":{"content":[{"type":"text","text":format!("fragment_{index:02}_end")}]}
                })
                .as_object(),
                Some(&command),
                None,
            )
            .unwrap();
        assert_eq!(result["turn"]["turnId"], command);
    }

    let server = start_server_in(directory, authority.port, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let path = format!("/api/v4/conversations/{conversation}/export");
    let response = get(server.address, &path);
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    let text = body["data"]["text"].as_str().unwrap();
    assert!(text.contains("Reference fixture"));
    for index in [0, 1, 2, 10, 69] {
        assert!(text.contains(&format!("fragment_{index:02}_end")), "{text}");
    }
    for index in 3..10 {
        assert!(
            !text.contains(&format!("fragment_{index:02}_end")),
            "{text}"
        );
    }
    assert!(text.contains("7 message(s) omitted"), "{text}");
    {
        let seen = authority.seen.lock().unwrap();
        let reads: Vec<_> = seen
            .iter()
            .filter(|(operation, payload)| {
                operation == "conversation.get" && payload["conv_id"] == conversation
            })
            .map(|(_, payload)| (&payload["message_window"], &payload["before_sequence"]))
            .collect();
        assert_eq!(reads, [(&json!(60), &Value::Null), (&json!(3), &json!(3))]);
    }
    let head = request(server.address, "HEAD", &path);
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");
    let markdown = get(server.address, &format!("{path}?format=markdown"));
    assert!(markdown.starts_with("HTTP/1.1 200 "), "{markdown}");
    assert!(markdown.contains("fragment_05_end"), "{markdown}");
}

#[test]
fn compact_detects_empty_conversation_from_real_storage_metadata() {
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    let directory = scratch("empty-compaction");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&directory.join("db")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let conversation = "empty-compact-conversation";
    let create = json!({"conv_id":conversation, "title":"Empty compaction fixture"});
    client
        .command(
            "conversation.create",
            create.as_object(),
            Some("empty-compaction"),
            None,
        )
        .unwrap();

    let server = start_server_in(directory, authority.port, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let response = request_with_body(
        server.address,
        "POST",
        &format!("/api/v4/conversations/{conversation}/compact"),
        None,
        "{}",
    );
    assert!(response.starts_with("HTTP/1.1 422 "), "{response}");
    let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["code"], "nothing_to_compact");

    let seen = authority.seen.lock().unwrap();
    let (_, lookup) = seen
        .iter()
        .find(|(operation, payload)| {
            operation == "conversation.get" && payload["conv_id"] == conversation
        })
        .expect("compaction must inspect the actual stored conversation");
    assert_eq!(lookup["derive_messages"], false);
    assert!(lookup.get("include_messages").is_none());
    assert!(!seen
        .iter()
        .any(|(operation, _)| operation == "turn.compact"
            || operation == "compaction_archive.create"));
}

#[test]
fn compact_honors_current_and_historical_project_bindings_from_real_storage() {
    use sha2::{Digest, Sha256};
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    let directory = scratch("project-compaction");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&directory.join("db")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let project = "/fixture/compaction/project";
    let invalid_project = "/fixture/compaction/invalid-project";
    for (id, project_path) in [
        ("owned-router", project.to_owned()),
        ("project-member", format!("{project}/")),
        ("historical-member", project.to_owned()),
        ("unverified-member", invalid_project.to_owned()),
    ] {
        let create = json!({"conv_id":id, "settings":{"projectPath":project_path}});
        client
            .command("conversation.create", create.as_object(), Some(id), None)
            .unwrap();
    }
    let write_binding = |command_id, project: &str, conversation_id, owner, expected_version| {
        let key = format!("1:{:x}", Sha256::digest(project.as_bytes()));
        let put = json!({
            "namespace":"project.coordination.binding.v1",
            "key":key,
            "expected_version":expected_version,
            "value":{"user_id":owner,"projectPath":project,"conversationId":conversation_id},
        });
        client
            .command("record.put", put.as_object(), Some(command_id), None)
            .unwrap();
    };
    write_binding("bind-router-for-compaction", project, "owned-router", 1, 0);
    write_binding(
        "mismatched-binding-for-compaction",
        invalid_project,
        "",
        99,
        0,
    );

    let server = start_server_in(directory, authority.port, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let compact = |conversation: &str, status| {
        let response = request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/conversations/{conversation}/compact"),
            None,
            "{}",
        );
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let coordinator = compact("owned-router", 200);
    assert_eq!(coordinator["data"]["scheduled"], true);
    assert_eq!(coordinator["data"]["protection"], "coordinator");
    let member = compact("project-member", 200);
    assert_eq!(member["data"]["scheduled"], true);
    assert_eq!(member["data"]["protection"], "project");
    let duplicate = compact("project-member", 200);
    assert_eq!(duplicate["data"]["alreadyScheduled"], true);
    assert_eq!(duplicate["data"]["requestId"], member["data"]["requestId"]);

    write_binding("unbind-router-for-compaction", project, "", 1, 1);
    let historical = compact("historical-member", 200);
    assert_eq!(historical["data"]["scheduled"], true);
    assert_eq!(historical["data"]["protection"], "project");
    let invalid = compact("unverified-member", 500);
    assert_eq!(invalid["code"], "storage_unavailable");

    let seen = authority.seen.lock().unwrap();
    assert_eq!(
        seen.iter()
            .filter(|(operation, payload)| {
                operation == "record.put"
                    && payload["namespace"] == "conversation.working_view_compaction.v1"
            })
            .count(),
        3
    );
    assert!(!seen.iter().any(|(operation, _)| {
        operation == "turn.compact" || operation == "compaction_archive.create"
    }));
}

#[test]
fn manual_compaction_uses_owned_zero_price_and_commits_archive_and_turn_over_http() {
    manual_compaction_over_http(false, true, None, false);
}

#[test]
fn paid_manual_compaction_reserves_settles_and_commits_over_http() {
    manual_compaction_over_http(true, true, None, false);
}

#[test]
fn paid_manual_compaction_holds_unknown_usage_and_refuses_duplicate_over_http() {
    manual_compaction_over_http(true, false, None, false);
}

#[derive(Clone, Copy)]
enum CompactionCrash {
    BeforeInvoice,
    BeforePublish,
}

#[test]
fn paid_manual_compaction_recovers_a_frozen_response_before_invoice() {
    manual_compaction_over_http(true, true, Some(CompactionCrash::BeforeInvoice), false);
}

#[test]
fn paid_manual_compaction_recovers_an_already_settled_response_before_publish() {
    manual_compaction_over_http(true, true, Some(CompactionCrash::BeforePublish), false);
}

#[test]
fn sqlite_paid_compaction_reserves_settles_and_commits_over_http() {
    manual_compaction_over_http(true, true, None, true);
}

#[test]
fn sqlite_paid_compaction_recovers_settled_response_before_publish_over_http() {
    manual_compaction_over_http(true, true, Some(CompactionCrash::BeforePublish), true);
}

#[test]
fn sqlite_paid_compaction_keeps_unknown_usage_pending_over_http() {
    manual_compaction_over_http(true, false, None, true);
}

fn manual_compaction_over_http(
    paid: bool,
    complete_usage: bool,
    crash: Option<CompactionCrash>,
    sqlite: bool,
) {
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    let directory = scratch(match (paid, complete_usage, crash, sqlite) {
        (_, _, Some(_), true) => "sqlite-manual-compaction-crash",
        (_, false, None, true) => "sqlite-manual-compaction-pending",
        (_, true, None, true) => "sqlite-manual-compaction-paid",
        (_, _, Some(CompactionCrash::BeforeInvoice), false) => "manual-compaction-crash-invoice",
        (_, _, Some(CompactionCrash::BeforePublish), false) => "manual-compaction-crash-publish",
        (false, _, None, false) => "manual-compaction-free-http",
        (true, true, None, false) => "manual-compaction-paid-http",
        (true, false, None, false) => "manual-compaction-pending-http",
    });
    let owner = if paid { 2 } else { 1 };
    let sqlite_sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&directory));
    let tofu_authority = (!sqlite).then(|| {
        let database = Arc::new(Mutex::new(
            AuthorityDatabase::initialize(&directory.join("db")).unwrap(),
        ));
        authority_with_owner(Some(database), owner)
    });
    let authority = sqlite_sidecar
        .as_ref()
        .map(|sidecar| &sidecar.authority)
        .or(tofu_authority.as_ref())
        .unwrap();
    let connection = if sqlite {
        json!({"backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
            "port":authority.port,"token":TOKEN,"ownerId":owner})
    } else {
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"tenantId":1})
    };
    let config = if sqlite {
        let path = directory.join("test-client-connection.json");
        std::fs::write(&path, connection.to_string()).unwrap();
        tofu_storage_client::read_connection_file(&path).unwrap()
    } else {
        ClientConfig::new(
            "127.0.0.1",
            authority.port,
            TOKEN.as_bytes(),
            owner,
            Some(1),
        )
    };
    let client = StorageV2Client::new(config).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let seed = |operation: &str, payload: Value, command: &str| {
        if let Some(sidecar) = &sqlite_sidecar {
            sidecar.seed(operation, payload, command)
        } else {
            client
                .command(operation, payload.as_object(), Some(command), None)
                .unwrap()
        }
    };
    let wallet = "manual-compact-wallet";
    let key = "tofu_live_manual_compact_fixture";
    if paid {
        use sha2::{Digest, Sha256};
        let account = seed(
            "tenant.user.create",
            json!({
                "user_id":wallet, "email":"manual-compact@example.test", "password_hash":"fixture",
                "display_name":"Paid Compaction", "role":"user", "created_at":100,
            }),
            "manual-wallet-owner",
        );
        assert_eq!(account["owner_user_id"], owner);
        seed(
            "credential.create",
            json!({
                "owner_user_id":owner,"tenant_id":"","credential_id":"compact-test-key","account_user_id":wallet,
                "name":"Compaction fixture","prefix":"tofu_live_","secret_hash":format!("{:x}",Sha256::digest(key)),
                "scopes":["conversations"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
            }),
            "manual-wallet-key",
        );
    }
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = provider.local_addr().unwrap();
    let base_url = if paid {
        format!("http://localhost:{}/v1", address.port())
    } else {
        format!("http://{address}/v1")
    };
    let conversation = "manual-compact-http";
    let mut routing = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id":"local","name":"Local"}],
        "models": [{"creator_id":"local","model_id":"fold","display_name":"Fold","capabilities":["text"],"context_window":16384}],
        "providers": [{"provider_id":"ollama","name":"Ollama","scope":"local"}],
        "provider_accesses": [{"provider_access_id":"local","provider_id":"ollama","enabled":true,"quota_policy":{}}],
        "connections": [{"connection_id":"local","provider_access_id":"local","base_url":base_url,"protocol":"local_serve","priority":1,"enabled":true}],
        "credentials": [{"credential_id":"local","provider_access_id":"local","kind":"local_identity","enabled":true,"secret_reference":"","authorization":{"connection_ids":["local"],"models":[{"creator_id":"local","model_id":"fold"}]},"quota_policy":{}}],
        "offerings": [{"offering_id":"local","provider_access_id":"local","identity_state":"confirmed","model":{"creator_id":"local","model_id":"fold"},"capabilities":["text"],"context_window":16384,"enabled":true,"stale":false,"priority":1,
            "actual_pricing":{"currency":"USD","unit":"per_million_tokens","input":1,"output":0,"cache_read":0,"cache_write":0}}],
        "deployments": [{"deployment_id":"local","offering_id":"local","connection_id":"local","wire_model_id":"fold-wire","priority":1,"max_output_tokens":2048,"identity_confidence":"high","probe_status":"passed"}],
        "revocation_history": []
    });
    let put_routing = |document: &Value, expected: u64| {
        let payload = json!({
            "owner_user_id":owner,"tenant_id":"","expected_revision":expected,"document":document,"updated_at":11.0
        });
        seed(
            "model_routing.commit",
            payload,
            &format!("manual-route-{expected}"),
        );
    };
    put_routing(&routing, 0);
    let source = format!(
        "HISTORICAL_FOLD_MARKER {}",
        "historical evidence ".repeat(1_140)
    );
    for (id, actor, text) in [
        ("manual-old-user", "human", "Keep the owner objective."),
        ("manual-old-reply", "assistant", source.as_str()),
        ("manual-latest", "human", "LATEST_MUST_STAY_VERBATIM"),
    ] {
        let payload = json!({
            "conversation_id":conversation,"user_id":owner,"command_id":id,"turn_id":id,"actor":actor,
            "projection":{"content":text},
            "conversation_defaults":{"allowCreate":true,"settings":{"model":"local/fold"}}
        });
        client
            .command("turn.append_settled", payload.as_object(), Some(id), None)
            .unwrap();
    }
    if sqlite {
        let health = client.health(None);
        assert_eq!(health["backend"], "sqlite");
        assert_eq!(health["ownerScopedManualCompaction"], 1);
        let mut foreign = tofu_storage_client::read_connection_file(
            &directory.join("test-client-connection.json"),
        )
        .unwrap();
        foreign.owner_id = owner + 1;
        let other = StorageV2Client::new(foreign).unwrap();
        let refused = other
            .query(
                "billing.wallet.get",
                json!({"user_id":wallet}).as_object(),
                None,
                None,
            )
            .unwrap_err();
        assert_eq!(refused.code, "database_forbidden");
    }
    let before = json!({"conv_id":conversation,"user_id":owner,"derive_messages":true});
    let original = client
        .query("conversation.get", before.as_object(), None, None)
        .unwrap();
    let configure = |root: &Path, command: &mut Command| {
        command.env("TOFU_PROCESS_ROLE", "api");
        let config = root.join("data/config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("server_config.json"), "{}").unwrap();
        if paid {
            command
                .env("TOFU_AUTH_MODE", "multi-user")
                .env("TOFUDB_OWNER_ID", owner.to_string())
                .env("TOFU_RELAY_BILLING", "true");
            std::fs::write(config.join("pricing.json"), r#"{"default_margin":0.2}"#).unwrap();
        }
    };
    let mut server = start_server_at_connection(directory.clone(), connection.clone(), configure);
    let compact = |address| {
        let response = request_with_body(
            address,
            "POST",
            &format!("/api/v4/conversations/{conversation}/compact"),
            paid.then_some(key),
            "{}",
        );
        let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        (response, body)
    };
    provider.set_nonblocking(true).unwrap();
    let (response, rejection) = compact(server.address);
    if paid {
        assert!(response.starts_with("HTTP/1.1 402 "), "{response}");
        assert_eq!(rejection["code"], "insufficient_funds");
    } else {
        assert!(response.starts_with("HTTP/1.1 409 "), "{response}");
        assert_eq!(rejection["code"], "compaction_requires_execution_host");
    }
    assert!(matches!(provider.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    assert!(!authority
        .seen
        .lock()
        .unwrap()
        .iter()
        .any(|(op, _)| op == "compaction_archive.create"));
    assert_eq!(
        client
            .query("conversation.get", before.as_object(), None, None)
            .unwrap(),
        original
    );

    if paid {
        seed(
            "billing.wallet.apply",
            json!({
                "user_id":wallet,"kind":"topup","amount_micro":50000,"ref_type":"deposit",
                "ref_id":"paid-compaction-funds","ledger_id":"paid-compaction-funds"
            }),
            "paid-compaction-funds",
        );
    } else {
        routing["revision"] = json!(2);
        routing["offerings"][0]["actual_pricing"]["input"] = json!(0);
        put_routing(&routing, 1);
    }
    provider.set_nonblocking(false).unwrap();
    let (seen_tx, seen_rx) = mpsc::channel();
    let serving = thread::spawn(move || {
        let mut responses = Vec::new();
        if !paid || !complete_usage {
            responses.push(json!({"prompt_tokens":5700}));
        }
        if complete_usage {
            responses
                .push(json!({"prompt_tokens":5700,"completion_tokens":21,"total_tokens":5721}));
        }
        for usage in responses {
            let (stream, _) = provider.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).unwrap();
            seen_tx
                .send((
                    request_line,
                    serde_json::from_slice::<Value>(&body).unwrap(),
                ))
                .unwrap();
            let chunk = json!({"choices":[{"index":0,"delta":{"content":"Folded historical decisions and evidence."},"finish_reason":"stop"}],"usage":usage});
            let output = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{output}", output.len()).unwrap();
        }
        provider.set_nonblocking(true).unwrap();
        assert!(matches!(provider.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    });

    if !paid {
        let (response, rejection) = compact(server.address);
        assert!(response.starts_with("HTTP/1.1 502 "), "{response}");
        assert_eq!(rejection["code"], "compaction_summary_failed");
        assert_eq!(
            client
                .query("conversation.get", before.as_object(), None, None)
                .unwrap(),
            original
        );
        assert!(!authority
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|(op, _)| op == "turn.compact"));
    }

    if !complete_usage {
        let (response, pending) = compact(server.address);
        assert!(response.starts_with("HTTP/1.1 503 "), "{response}");
        assert_eq!(pending["code"], "billing_pending_usage");
        let (line, _) = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(line.starts_with("POST /v1/chat/completions "));
        serving.join().unwrap();
        // A newly free route cannot replay an admitted paid revision that
        // has no recoverable response.
        routing["revision"] = json!(2);
        routing["offerings"][0]["actual_pricing"]["input"] = json!(0);
        put_routing(&routing, 1);
        let (response, duplicate) = compact(server.address);
        assert!(response.starts_with("HTTP/1.1 409 "), "{response}");
        assert_eq!(duplicate["code"], "compaction_already_admitted");
        assert_eq!(
            client
                .query("conversation.get", before.as_object(), None, None)
                .unwrap(),
            original
        );
        let balance = client
            .query(
                "billing.wallet.get",
                json!({"user_id":wallet}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(balance["balance_micro"], 50000 - 19661);
        let captured = authority.seen.lock().unwrap();
        assert_eq!(
            captured
                .iter()
                .filter(|(op, _)| op == "compaction_archive.create")
                .count(),
            1
        );
        assert!(!captured
            .iter()
            .any(|(op, payload)| op == "billing.wallet.settle"
                || op == "turn.compact"
                || (op == "billing.wallet.apply" && payload["kind"] == "request_invoice")));
        return;
    }

    if let Some(crash) = crash {
        let (operation, kind) = match crash {
            CompactionCrash::BeforeInvoice => ("billing.wallet.apply", Some("request_invoice")),
            CompactionCrash::BeforePublish => ("turn.compact", None),
        };
        let (arrived, reached) = mpsc::channel();
        let (release, released) = mpsc::channel();
        *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
            operation,
            kind,
            disconnect: true,
            arrived,
            release: released,
        });
        let mut interrupted = TcpStream::connect(server.address).unwrap();
        write!(interrupted,
            "POST /api/v4/conversations/{conversation}/compact HTTP/1.1\r\nHost: test\r\nAuthorization: Bearer {key}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ).unwrap();
        let command_id = reached
            .recv_timeout(Duration::from_secs(10))
            .expect("API reached the selected pre-commit window")
            .unwrap();
        assert!(!command_id.is_empty());
        if matches!(crash, CompactionCrash::BeforePublish) {
            use sha2::{Digest, Sha256};
            let key = json!([owner, "", conversation, original["metadata"]["rev"]]);
            let id = format!(
                "manual-compaction:manual-compact-{:x}",
                Sha256::digest(key.to_string())
            );
            let expected = if sqlite {
                format!("native-sql:{owner}:{:x}", Sha256::digest(id.as_bytes()))
            } else {
                id
            };
            assert_eq!(command_id, expected);
        }
        assert_eq!(
            client
                .query("conversation.get", before.as_object(), None, None)
                .unwrap(),
            original
        );

        let balance_query = json!({"user_id":wallet});
        let before_restart = client
            .query("billing.wallet.get", balance_query.as_object(), None, None)
            .unwrap();
        assert_eq!(
            before_restart["balance_micro"],
            match crash {
                CompactionCrash::BeforeInvoice => 50000 - 19661,
                CompactionCrash::BeforePublish => 50000 - 6840,
            }
        );
        drop(server);
        drop(interrupted);
        release.send(()).unwrap();

        // An already frozen attempt stays recoverable after the provider's
        // offering is removed. The retry must never resolve or call it anew.
        routing["revision"] = json!(2);
        routing["offerings"][0]["enabled"] = json!(false);
        put_routing(&routing, 1);
        server = start_server_at_connection(directory, connection, configure);
    }

    let (response, success) = compact(server.address);
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let success = &success["data"];
    assert_eq!(success["ok"], true);
    assert_eq!(
        success["receipt"]["summary"]["providerUsage"]["prompt_tokens"],
        5700
    );
    assert_eq!(
        success["receipt"]["summary"]["providerUsage"]["completion_tokens"],
        21
    );
    assert_eq!(
        success["receipt"]["summary"]["route"]["modelRoutingRevision"],
        if paid { 1 } else { 2 }
    );
    assert_eq!(
        success["receipt"]["summary"]["route"]["providerAttempts"],
        1
    );
    for _ in 0..if paid { 1 } else { 2 } {
        let (line, request) = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(line.starts_with("POST /v1/chat/completions "));
        assert_eq!(request["model"], "fold-wire");
        assert!(request.get("tools").is_none());
        let prompt = request["messages"].to_string();
        assert!(prompt.contains("HISTORICAL_FOLD_MARKER"));
        assert!(!prompt.contains("LATEST_MUST_STAY_VERBATIM"));
    }

    serving.join().unwrap();
    let billable = success["receipt"]["summary"]["route"]["billableMicro"].as_i64();
    assert_eq!(billable, Some(if paid { 6840 } else { 0 }));
    if paid {
        let balance = client
            .query(
                "billing.wallet.get",
                json!({"user_id":wallet}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(balance["balance_micro"], 50000 - 6840);
        let captured = authority.seen.lock().unwrap();
        let steps: Vec<_> = captured
            .iter()
            .filter(|(op, payload)| {
                matches!(
                    op.as_str(),
                    "billing.wallet.apply" | "billing.wallet.settle" | "turn.compact"
                ) && (op != "billing.wallet.apply" || payload["kind"] != "topup")
            })
            .map(|(op, body)| (op.as_str(), body["kind"].as_str()))
            .collect();
        let mut expected = vec![
            ("billing.wallet.apply", Some("reserve")), // Earlier insufficient funds.
            ("billing.wallet.apply", Some("reserve")),
            ("billing.wallet.apply", Some("request_admission")),
            ("billing.wallet.apply", Some("request_invoice")),
            ("billing.wallet.settle", None),
            ("turn.compact", None),
        ];
        match crash {
            Some(CompactionCrash::BeforeInvoice) => {
                expected.insert(4, ("billing.wallet.apply", Some("request_invoice")));
            }
            Some(CompactionCrash::BeforePublish) => {
                expected.extend([("billing.wallet.settle", None), ("turn.compact", None)]);
            }
            None => {}
        }
        assert_eq!(steps, expected);
        if matches!(crash, Some(CompactionCrash::BeforePublish)) {
            let turns: Vec<_> = captured
                .iter()
                .filter(|(operation, _)| operation == "turn.compact")
                .map(|(_, payload)| payload)
                .collect();
            assert_eq!(
                turns[0], turns[1],
                "retried Turn payload must match the original"
            );
        }
    }
    if sqlite {
        use sha2::{Digest, Sha256};
        let key = json!([owner, "", conversation, original["metadata"]["rev"]]);
        let request_id = format!("manual-compact-{:x}", Sha256::digest(key.to_string()));
        let altered = json!({
            "user_id":wallet, "ref_id":request_id, "reserved_micro":19661, "actual_micro":1,
            "release_id":"altered-compaction-release", "debit_id":"altered-compaction-debit",
        });
        let refused = client
            .command(
                "billing.wallet.settle",
                altered.as_object(),
                Some("wrong-compaction-settlement"),
                None,
            )
            .unwrap_err();
        assert_eq!(refused.code, "database_conflict");
        let balance = client
            .query(
                "billing.wallet.get",
                json!({"user_id":wallet}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(balance["balance_micro"], 50000 - 6840);
    }
    let current = client
        .query("conversation.get", before.as_object(), None, None)
        .unwrap();
    assert_ne!(current["metadata"]["rev"], original["metadata"]["rev"]);
    let current_messages = current["messages"].as_array().unwrap();
    assert!(current_messages
        .iter()
        .any(|m| m["_isCompactionSummary"] == true));
    assert!(!current_messages
        .iter()
        .any(|m| m["_turnId"] == "manual-old-reply"));
    assert!(current_messages
        .iter()
        .any(|m| m["_turnId"] == "manual-latest" && m["content"] == "LATEST_MUST_STAY_VERBATIM"));
    let archive_request = json!({
        "archive_id":success["archiveId"],"conversation_id":conversation,"user_id":owner,"include_post_messages":true,
    });
    let archive = client
        .query(
            "compaction_archive.get",
            archive_request.as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(archive["messages"], original["messages"]);
    assert_eq!(
        archive["archive"]["summary"],
        "Folded historical decisions and evidence."
    );
    assert_eq!(archive["archive"]["receipt"], success["receipt"]);
    assert!(archive["postMessages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["_isCompactionSummary"] == true));

    let archive_id = success["archiveId"].as_str().unwrap();
    let path = format!("/api/v4/conversations/{conversation}/compactions/{archive_id}");
    for (query, after) in [
        ("includeMessages=false&download=true", false),
        ("view=post&download=true", true),
    ] {
        let url = format!("{path}?{query}");
        let result = request_with_token(server.address, "GET", &url, paid.then_some(key));
        assert!(result.starts_with("HTTP/1.1 200 "), "{result}");
        let (headers, body) = result.split_once("\r\n\r\n").unwrap();
        let headers = headers.to_ascii_lowercase();
        let safe_id: String = archive_id.chars().take(64).collect();
        let suffix = if after { "-post" } else { "" };
        assert!(headers.contains("content-type: application/json; charset=utf-8"));
        assert!(headers.contains(&format!(
            "content-disposition: attachment; filename=\"compaction-{safe_id}{suffix}.json\""
        )));
        assert!(headers
            .lines()
            .any(|line| line == format!("content-length: {}", body.len())));
        let parsed: Value = serde_json::from_str(body).unwrap();
        let mut selected_view = archive_request.clone();
        selected_view["include_messages"] = json!(!after);
        selected_view["include_post_messages"] = json!(after);
        let stored_view = client
            .query(
                "compaction_archive.get",
                selected_view.as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(parsed["archive"], stored_view["archive"]);
        assert!(parsed.get("data").is_none());
        if after {
            assert!(parsed.get("messages").is_none());
            assert_eq!(parsed["view"], "post");
            assert_eq!(parsed["postMessages"], archive["postMessages"]);
            assert_eq!(parsed["postSnapshot"]["status"], "captured");
        } else {
            assert_eq!(parsed["messages"], original["messages"]);
            assert!(parsed.get("postMessages").is_none());
        }
        let response = request_with_token(server.address, "HEAD", &url, paid.then_some(key));
        let (headers, contents) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{headers}");
        assert!(headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case(&format!("content-length: {}", body.len()))));
        assert!(contents.is_empty());
    }
    let unknown = format!("/api/v4/conversations/{conversation}/compactions/missing?download=true");
    let response = request_with_token(server.address, "GET", &unknown, paid.then_some(key));
    assert!(response.starts_with("HTTP/1.1 404 "), "{response}");
    assert!(!response
        .to_ascii_lowercase()
        .contains("content-disposition:"));
    if paid {
        let response = get(server.address, &format!("{path}?download=true"));
        assert!(response.starts_with("HTTP/1.1 401 "), "{response}");
        assert!(!response
            .to_ascii_lowercase()
            .contains("content-disposition:"));
    }
}

#[path = "support/checkpoint_continue.rs"]
mod checkpoint_continue;
#[path = "support/worker_claim_replay.rs"]
mod worker_claim_replay;

#[test]
fn native_dag_runs_a_dependency_and_opens_one_coordinator_turn() {
    use sha2::{Digest, Sha256};
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};
    let root = scratch("native-project-dag");
    let backend = fake_authority_for_project(Some(root.join("db")));
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        backend.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let project = "/fixture/dag";
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": "dag-project-lead", "user_id": 1,
                "settings": {"projectPath": project, "model": "fixture"},
            })
            .as_object(),
            Some("dag-lead"),
            None,
        )
        .unwrap();
    client.command("record.put", json!({
        "namespace": "project.coordination.binding.v1",
        "key": format!("1:{:x}", Sha256::digest(project.as_bytes())),
        "expected_version": 0, "user_id": 1,
        "value": {"user_id": 1, "projectPath": project, "conversationId": "dag-project-lead"},
    }).as_object(), Some("dag-binding"), None).unwrap();

    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let provider_url = format!("http://{}/v1", provider.local_addr().unwrap());
    provider.set_nonblocking(true).unwrap();
    let server = start_server_in(root, backend.port, |_, process| {
        process.env("TOFU_NATIVE_PROVIDER_BASE_URL", provider_url);
        process.env("TOFU_NATIVE_PROVIDER_PROTOCOL", "openai");
    });
    let (model_call, model_calls) = mpsc::channel();
    let (model_stop, model_stopped) = mpsc::channel::<()>();
    let model = thread::spawn(move || {
        while model_stopped.try_recv() == Err(mpsc::TryRecvError::Empty) {
            let Ok((mut stream, _)) = provider.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut request = vec![0; length];
            reader.read_exact(&mut request).unwrap();
            let event = json!({
                "id":"dag-fixture","object":"chat.completion.chunk","model":"fixture",
                "choices":[{"index":0,"delta":{"content":"Verified local fixture"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":8,"completion_tokens":4,"total_tokens":12}
            });
            let body = format!("data: {event}\n\ndata: [DONE]\n\n");
            stream.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len(),
            ).as_bytes()).unwrap();
            if model_call.send(()).is_err() {
                break;
            }
        }
    });
    let body = json!({"expectedDagRevision":0,"nodes":[
        {"nodeId":"first","title":"Inspect","promptSpec":"Inspect fixture","model":"fixture"},
        {"nodeId":"second","title":"Synthesize","promptSpec":"Synthesize fixture","model":"fixture","dependsOn":["first"]}
    ]}).to_string();
    let mut stream = TcpStream::connect(server.address).unwrap();
    // Admission waits for the worker launch before writing the HTTP response.
    stream
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    stream.write_all(format!(
        "POST /api/v4/projects/dags?project_path=%2Ffixture%2Fdag HTTP/1.1\r\nHost: test\r\nContent-Type: application/json\r\nIdempotency-Key: fixture-dag\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len(),
    ).as_bytes()).unwrap();
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read DAG admission response");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    for call in ["first worker", "dependent worker", "coordinator wake"] {
        model_calls
            .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
            .unwrap_or_else(|error| panic!("missing {call} model call: {error}; HTTP {response}"));
    }
    drop(model_stop);
    model.join().unwrap();
    assert_eq!(
        model_calls.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    );

    for id in ["first", "second"] {
        let node = client
            .query(
                "project.dispatch.get",
                json!({
                    "user_id": 1, "project_path": project, "collection": "task_nodes", "id": id,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(node["value"]["state"]["status"], "succeeded", "{node}");
    }
}

#[test]
fn orphaned_non_worker_turns_recover_on_boot_and_via_attempt_abort() {
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    let root = scratch("orphan-turn-recovery");
    let backend = fake_authority_for_project(Some(root.join("db")));
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        backend.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

    // 1. Seed a conversation with an orphaned legacy non-worker pending attempt
    //    (matching the real `sched-wake:...` failure mode) BEFORE server boot.
    let conv_boot = "conv-orphan-boot";
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": conv_boot,
                "user_id": 1,
                "settings": {"model": "fixture"},
            })
            .as_object(),
            Some("orphan-boot-conv"),
            None,
        )
        .unwrap();
    let pre_boot_pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_boot,
                "user_id": 1,
                "command_id": "orphan-boot-pair",
                "lane_id": "main",
                "input_actor": "human",
                "input_kind": "input",
                "output_actor": "assistant",
                "kind": "reply",
                "dispatch_mode": "conversation_executor",
                "dispatch_worker": false,
                "input_projection": {"role": "user", "content": "pre-boot wake"},
            })
            .as_object(),
            Some("orphan-boot-pair"),
            None,
        )
        .unwrap();
    let pre_boot_attempt_id = pre_boot_pair["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .command(
            "turn.attempt.bind",
            json!({
                "attempt_id": pre_boot_attempt_id,
                "task_id": "sched-wake:system-1-router-watchdog:2026-12-08T16:37:14",
                "user_id": 1,
            })
            .as_object(),
            Some("orphan-boot-bind"),
            None,
        )
        .unwrap();

    // Verify it currently blocks new turns with turn_in_progress.
    let blocked = client.command(
        "turn.create_pair",
        json!({
            "conversation_id": conv_boot,
            "user_id": 1,
            "command_id": "orphan-boot-blocked",
            "lane_id": "main",
            "input_actor": "human",
            "input_kind": "input",
            "output_actor": "assistant",
            "kind": "reply",
            "dispatch_mode": "conversation_executor",
            "dispatch_worker": false,
            "input_projection": {"role": "user", "content": "should fail before recovery"},
        })
        .as_object(),
        Some("orphan-boot-blocked"),
        None,
    );
    assert!(
        blocked.is_err(),
        "pre-boot pending attempt must block new turn"
    );

    // 2. Boot tofu-server: startup recovery must automatically settle the
    //    orphaned non-worker attempt to `interrupted` before serving traffic.
    let server = start_server_in(root, backend.port, |_, _| {});
    let recovery_deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    let after_boot = loop {
        let row = client
            .query(
                "turn.attempt.get",
                json!({"attempt_id": pre_boot_attempt_id, "user_id": 1}).as_object(),
                None,
                None,
            )
            .unwrap();
        if row["status"] == "interrupted" || Instant::now() >= recovery_deadline {
            break row;
        }
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(
        after_boot["status"], "interrupted",
        "startup turn.recover must settle pre-boot orphaned attempt: {after_boot}"
    );

    // 3. Create a post-boot orphaned non-worker attempt (unbound to any live
    //    in-process task) and verify `POST /api/v4/attempts/{id}/abort` recovers
    //    it cleanly instead of returning 409 `attempt_abort_unconfirmed`.
    let post_pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_boot,
                "user_id": 1,
                "command_id": "orphan-post-pair",
                "lane_id": "main",
                "input_actor": "human",
                "input_kind": "input",
                "output_actor": "assistant",
                "kind": "reply",
                "dispatch_mode": "conversation_executor",
                "dispatch_worker": false,
                "input_projection": {"role": "user", "content": "post-boot orphan"},
            })
            .as_object(),
            Some("orphan-post-pair"),
            None,
        )
        .unwrap();
    let post_attempt_id = post_pair["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .command(
            "turn.attempt.bind",
            json!({
                "attempt_id": post_attempt_id,
                "task_id": "sched-wake:post-boot-orphan",
                "user_id": 1,
            })
            .as_object(),
            Some("orphan-post-bind"),
            None,
        )
        .unwrap();

    let abort_path = format!("/api/v4/attempts/{post_attempt_id}/abort");
    let mut stream = TcpStream::connect(server.address).unwrap();
    stream
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    stream
        .write_all(
            format!(
                "POST {abort_path} HTTP/1.1\r\nHost: test\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .as_bytes(),
        )
        .unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    assert!(
        resp.starts_with("HTTP/1.1 200"),
        "abort of orphaned non-worker attempt must succeed with 200, got: {resp}"
    );
    assert!(
        resp.contains("\"status\":\"interrupted\"") || resp.contains("\"status\": \"interrupted\""),
        "expected interrupted status in abort response: {resp}"
    );

    let after_abort = client
        .query(
            "turn.attempt.get",
            json!({"attempt_id": post_attempt_id, "user_id": 1}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(after_abort["status"], "interrupted", "{after_abort}");

    // Conversation is now completely unblocked for subsequent turns!
    let unblocked = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_boot,
                "user_id": 1,
                "command_id": "orphan-unblocked",
                "lane_id": "main",
                "input_actor": "human",
                "input_kind": "input",
                "output_actor": "assistant",
                "kind": "reply",
                "dispatch_mode": "conversation_executor",
                "dispatch_worker": false,
                "input_projection": {"role": "user", "content": "unblocked turn"},
            })
            .as_object(),
            Some("orphan-unblocked"),
            None,
        )
        .expect("conversation must be unblocked after orphan recovery");
    assert!(
        unblocked["attempt"]["attemptId"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "expected new attemptId after orphan recovery: {unblocked}"
    );
}
