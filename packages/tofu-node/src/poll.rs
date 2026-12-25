//! One outbound bridge loop ("link") to one Home: poll, execute, report.
//!
//! Port of `packages/tofu-node/src` (bridge v3). Every poll
//! carries the registration frame (`AgentRegistration` in
//! contracts/desktop_bridge_v3.schema.json), the acknowledged-prefix outboxes
//! and receives a validated command batch. A pending node (not yet confirmed
//! by the Home's owner) keeps polling and gets no commands. Tofu's own refusal
//! (401 revoked; 409 identity conflict / unregistered) ends the link; network
//! failures back off with jitter and repair the route over the attachment's
//! own candidates only. A link with a browser relay sends each poll through
//! the signed-in page while one is present (route `browser_relay`), else
//! directly (route `direct`).

use crate::commands;
use crate::commands::paper::PaperBuildWorker;
use crate::contract::{self, protocol_version};
use crate::host_identity;
use crate::http::{self, HttpError};
use crate::journal::CallJournal;
use crate::log;
use crate::permissions::{home_tier_refusal, permission_refusal, Permissions, SharedPermissions};
use crate::relay::BrowserRelay;
use crate::runtime::{PollError, RuntimeState};
use crate::util::{python_platform, retry_delay, Stop};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Poll refusals that retrying cannot fix: the link stops and reports why.
const TERMINAL_REFUSALS: &[&str] = &[
    "desktop_node_identity_conflict",
    "desktop_node_unregistered",
];
/// Results larger than this are replaced by a typed error (the Python node's bound).
pub(crate) const RESULT_TRANSPORT_BYTES: usize =
    tofu_resource_fabric::network::public_page::MAX_REPLY_BYTES;
/// Consecutive dead-route polls before the candidate walk, and its pacing
/// (the Python node's route self-repair constants).
const ROUTE_REPAIR_THRESHOLD: u32 = 6;
const ROUTE_REPAIR_COOLDOWN: Duration = Duration::from_secs(300);
const POLL_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a relayed poll may wait for the page (the Python node's bound).
const RELAY_POLL_TIMEOUT: Duration = Duration::from_secs(20);

/// One per node process (contracts/desktop_node_registry_v1 x-identity.boot).
pub fn boot_id() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
}

pub fn product_version() -> &'static str {
    env!("TOFU_PRODUCT_VERSION")
}

fn which(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let suffixes: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ""]
    } else {
        &[""]
    };
    std::env::split_paths(&path).any(|dir| {
        suffixes
            .iter()
            .any(|s| dir.join(format!("{program}{s}")).is_file())
    })
}

/// OS, architecture and command shells (`SystemFacts`); mirrors what the
/// executor can run.
pub fn system_facts() -> Option<Value> {
    let family = match python_platform() {
        "win32" => "windows",
        "darwin" => "macos",
        "linux" => "linux",
        _ => return None,
    };
    let (available, default): (Vec<&str>, &str) = if family == "windows" {
        let mut shells = vec!["powershell", "cmd"];
        if commands::exec::windows_posix_shell().is_some() {
            shells.insert(0, "sh");
        }
        (shells, "powershell")
    } else {
        let mut shells = vec!["sh"];
        if which("pwsh") {
            shells.push("powershell");
        }
        (shells, "sh")
    };
    let (release, version) = os_release_version();
    Some(json!({
        "os": family,
        "release": crate::util::truncate_chars(&release, 128),
        "version": crate::util::truncate_chars(&version, 256),
        "arch": crate::util::truncate_chars(arch(), 64),
        "shells": {"available": available, "default": default},
    }))
}

fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" if cfg!(windows) => "AMD64",
        "aarch64" if cfg!(target_os = "macos") => "arm64",
        "aarch64" if cfg!(windows) => "ARM64",
        other => other,
    }
}

#[cfg(unix)]
fn os_release_version() -> (String, String) {
    // SAFETY: utsname is plain data; uname fills it and NUL-terminates fields.
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut uts) } != 0 {
        return (String::new(), String::new());
    }
    let field = |raw: &[libc::c_char]| {
        let bytes: Vec<u8> = raw
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let mut release = field(&uts.release);
    if cfg!(target_os = "macos") {
        let mut cmd = std::process::Command::new("sw_vers");
        cmd.arg("-productVersion");
        if let Some(out) = crate::util::run_short_probe(cmd)
            .ok()
            .filter(|o| !o.timed_out)
        {
            let mac = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !mac.is_empty() {
                release = mac;
            }
        }
    }
    (release, field(&uts.version))
}

#[cfg(not(unix))]
fn os_release_version() -> (String, String) {
    let mut cmd = std::process::Command::new("cmd");
    cmd.args(["/d", "/c", "ver"]);
    let text = crate::util::run_short_probe(cmd)
        .ok()
        .filter(|o| !o.timed_out)
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let version = text
        .rsplit(' ')
        .next()
        .unwrap_or("")
        .trim_end_matches(']')
        .to_string();
    let release = version.split('.').next().unwrap_or("").to_string();
    (release, version)
}

/// The registration frame sent with every poll (`AgentRegistration`).
pub fn agent_frame(
    agent_id: &str,
    permissions: &Permissions,
    share_roots: &[Value],
) -> Map<String, Value> {
    let mut frame = Map::new();
    frame.insert("agent_id".into(), agent_id.into());
    frame.insert("boot_id".into(), boot_id().into());
    frame.insert("protocol_version".into(), protocol_version().into());
    frame.insert("name".into(), host_identity::hostname().into());
    frame.insert("platform".into(), python_platform().into());
    frame.insert("version".into(), product_version().into());
    frame.insert("capabilities".into(), permissions.capabilities());
    frame.insert("share_roots".into(), Value::Array(share_roots.to_vec()));
    frame.insert(
        "protocol_features".into(),
        crate::inventory::protocol_features(),
    );
    if let Some(system) = system_facts() {
        frame.insert("system".into(), system);
    }
    frame
}

/// Link transition reported to the owner of the loop (`on_status`).
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// Polled; `via_browser` when the signed-in page carried the poll.
    Ok {
        via_browser: bool,
    },
    Pending(String),
    /// Tofu itself refused the credential: revoked.
    Auth,
    /// A gateway, not Tofu, refused: the address is wrong.
    Proxy,
    Conflict {
        reason: String,
    },
    Http(u16),
    Unreachable,
}

/// Records a repaired route as the attachment's URL.
pub type RoutePersister = Box<dyn Fn(&str) + Send + Sync>;

pub struct LinkOptions {
    pub url: String,
    pub secret: String,
    pub candidates: Vec<String>,
    pub poll_interval: f64,
    pub stop_on_refusal: bool,
    pub on_status: Box<dyn Fn(&Status) + Send + Sync>,
    pub persist_route: Option<RoutePersister>,
    /// The link's browser relay (remote links only).
    pub relay: Option<Arc<BrowserRelay>>,
}

fn is_tofu_error_envelope(body: &Value) -> bool {
    let error_str = body.get("error").and_then(Value::as_str);
    matches!(
        error_str,
        Some("bridge_auth_required" | "Authentication required")
    ) || (body.get("ok") == Some(&Value::Bool(false))
        && body.get("error").is_some_and(Value::is_object))
}

/// Decide whether a received WebSocket poll frame authorizes acknowledging
/// the outbox prefix carried on `expected_seq`.
///
/// - When the server echoes `ack_seq`, only an exact match authorizes ACK;
///   any mismatch signals protocol desync (`Err`) so the caller closes the
///   socket and falls back to HTTP without dropping outbox items.
/// - When a legacy server omits `ack_seq`, an explicit `results_acked` count
///   authorizes ACK, an explicit `push: true` frame never acknowledges the
///   outbox, and while outbox items are pending any frame carrying commands or
///   `manifest_resync_required` is treated as a potentially racing async push
///   (commands are still executed, outbox items are retained for confirmation).
fn ws_should_ack_outbox(
    body: &Value,
    expected_seq: u64,
    has_outbox: bool,
) -> Result<bool, &'static str> {
    if let Some(ack_val) = body.get("ack_seq").filter(|v| !v.is_null()) {
        return match ack_val.as_u64() {
            Some(got) if got == expected_seq => Ok(true),
            _ => Err("ws_ack_seq_mismatch"),
        };
    }
    if body.get("results_acked").and_then(Value::as_u64).is_some() {
        return Ok(true);
    }
    if body.get("push").and_then(Value::as_bool) == Some(true) {
        return Ok(false);
    }
    if !has_outbox {
        return Ok(true);
    }
    let looks_like_async_push = body
        .get("commands")
        .and_then(Value::as_array)
        .is_some_and(|cmds| !cmds.is_empty())
        || body
            .get("manifest_resync_required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    Ok(!looks_like_async_push)
}

fn is_route_url(url: &str) -> bool {
    crate::pairing::http_base(url).is_ok_and(|base| base == url.trim_end_matches('/'))
        && !url.chars().any(|c| c.is_whitespace() || (c as u32) < 32)
        && !url.contains('\\')
}

/// Verify `url` is answered by Tofu (`/api/health` with a `bootId`).
fn probe_server(url: &str, timeout: Duration) -> Result<(), String> {
    let base = url.trim().trim_end_matches('/');
    if base.is_empty() || !is_route_url(base) {
        return Err("unreachable".into());
    }
    match http::get(&format!("{base}/api/health"), timeout) {
        Err(HttpError::Timeout) => Err("timeout".into()),
        Err(HttpError::Unreachable(_)) => Err("unreachable".into()),
        Ok(response) if response.status != 200 => Err(format!("http_{}", response.status)),
        Ok(response) => match response.json() {
            Some(body)
                if body
                    .get("bootId")
                    .is_some_and(|b| !b.is_null() && b != "" && b != &json!(false)) =>
            {
                Ok(())
            }
            _ => Err("not_tofu".into()),
        },
    }
}

/// Probe-first route repair over the attachment's own candidates
/// (`packages/tofu-node/src`): a credential is never
/// carried to a discovered route.
fn repair_route(current: &str, candidates: &[String]) -> Option<String> {
    if probe_server(current, Duration::from_secs(3)).is_ok() {
        return None;
    }
    log::info(&format!(
        "Saved attachment {current} is not answering — checking its routes"
    ));
    let mut seen: Vec<String> = Vec::new();
    for candidate in candidates {
        let candidate = candidate.trim().trim_end_matches('/').to_string();
        if !is_route_url(&candidate) || candidate == current || seen.contains(&candidate) {
            continue;
        }
        seen.push(candidate.clone());
        match probe_server(&candidate, Duration::from_millis(2500)) {
            Ok(()) => {
                log::info(&format!(
                    "Attachment route {candidate} answers — re-pointing (credential kept)"
                ));
                return Some(candidate);
            }
            Err(reason) => log::info(&format!(
                "Attachment route {candidate} not reachable: {reason}"
            )),
        }
    }
    log::info("No route of this attachment answers; retrying the saved one");
    None
}

fn transport_result(cmd_type: &str, result: Value) -> Value {
    let encoded = serde_json::to_string(&result).unwrap_or_default();
    if encoded.len() <= RESULT_TRANSPORT_BYTES {
        return result;
    }
    if cmd_type == "desktop_step" {
        // A truncated frame cannot be observed. Never expose partial pixels
        // or encourage the caller to retry input just to recover a screenshot.
        let status = match result["applied"].as_bool() {
            Some(true) => "input applied",
            Some(false) => "no input",
            None => "input status unknown",
        };
        return json!({"error":format!("Desktop step: {status}. Observation too large for transport. Do not replay. Observe again.")});
    }
    json!({"error": "Result too large for transport", "partial": crate::util::truncate_chars(&encoded, 100_000)})
}

struct Executor {
    runtime: RuntimeState,
    journal: Arc<CallJournal>,
    permissions: SharedPermissions,
    paper: OnceLock<Arc<PaperBuildWorker>>,
    /// When the last 200 poll answered: a paper build stops once the Home is
    /// silent for `desktop_connection_seconds` (paper_build_v1).
    last_contact: Arc<Mutex<Instant>>,
}

impl Executor {
    fn paper_worker(&self) -> &Arc<PaperBuildWorker> {
        self.paper.get_or_init(|| {
            let contact = self.last_contact.clone();
            let window = Duration::from_secs(crate::commands::paper::desktop_connection_seconds());
            Arc::new(PaperBuildWorker::new(
                self.runtime.stop.clone(),
                Arc::new(move || {
                    contact.lock().unwrap_or_else(|e| e.into_inner()).elapsed() <= window
                }),
            ))
        })
    }

    /// Queue a completion: journal it, deliver it unless stopping, release the id.
    fn complete(&self, cmd: Option<(&str, &Value)>, result: Value) {
        if let Some((cmd_type, params)) = cmd {
            self.journal.complete(cmd_type, params, &result);
        }
        let id = result
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !self.runtime.stop.is_set() {
            self.runtime.push_result(result);
        }
        self.runtime.finish(&id);
    }

    fn execute(self: &Arc<Self>, cmd: Value, workspace_link: (&str, &str, &str)) {
        let cmd_id = cmd["id"].as_str().unwrap_or("").to_string();
        let cmd_type = cmd["type"].as_str().unwrap_or("").to_string();
        let params = cmd.get("params").cloned().unwrap_or_else(|| json!({}));
        if let Some(refusal) = home_tier_refusal(&cmd_type, &params, cmd.get("home_tiers")) {
            return self.complete(
                None,
                json!({"id": cmd_id, "result": null, "error": refusal}),
            );
        }
        if let Some(recorded) = self.journal.begin(&cmd_id, &cmd_type, &params) {
            return self.complete(None, recorded);
        }
        // Every linked Home addresses the same physical pointer and keyboard.
        // Hold the display across the frame check, input and follow-up capture.
        // Check the live local switch *after* any wait behind another action.
        static DISPLAY: Mutex<()> = Mutex::new(());
        let display = matches!(cmd_type.as_str(), "desktop_gui_action" | "desktop_step")
            .then(|| DISPLAY.lock().unwrap_or_else(|e| e.into_inner()));
        let refusal = permission_refusal(
            &cmd_type,
            &params,
            &self.permissions.read().unwrap_or_else(|e| e.into_inner()),
        );
        if let Some(refusal) = refusal {
            return self.complete(
                Some((&cmd_type, &params)),
                json!({"id": cmd_id, "result": null, "error": refusal}),
            );
        }
        if cmd_type == "paper_build" {
            return self.run_paper_build(cmd_id, cmd_type, params);
        }
        if commands::is_streamed(&cmd_type) {
            return self.start_streamed(cmd_id, cmd_type, params);
        }
        use tofu_resource_fabric::network::public_page::{PROBE_COMMAND, STREAM_COMMAND};
        let delegated_web = cmd_type == PROBE_COMMAND
            || (matches!(cmd_type.as_str(), "egress_http" | STREAM_COMMAND)
                && params["delegated"] == true);
        let result = if delegated_web
            && !crate::config::delegates_public_web(
                &crate::config::load(),
                workspace_link.0,
                workspace_link.1,
                workspace_link.2,
            ) {
            json!({"error": "This pairing has no public web delegation on the node."})
        } else if cmd_type == PROBE_COMMAND {
            match commands::egress::probe_delegated_web_share(&params) {
                Ok(result) => result,
                Err(error) => json!({"error": error}),
            }
        } else if cmd_type == "egress_http" && delegated_web {
            commands::egress::delegated_web_read(&params)
        } else if cmd_type == tofu_resource_fabric::network::tcp_service::OPEN_COMMAND {
            #[cfg(unix)]
            let result =
                crate::tcp_forward::open_provider(workspace_link.1, workspace_link.2, &params);
            #[cfg(not(unix))]
            let result: Result<(), String> = Err("TCP forwarding requires a POSIX node.".into());
            match result {
                Ok(()) => json!({"connected": true}),
                Err(error) => json!({"error": error}),
            }
        } else if cmd_type == STREAM_COMMAND {
            let (_, base, credential) = workspace_link;
            match commands::egress::stream_public_page(
                &cmd_id,
                base,
                credential,
                &params,
                delegated_web,
            ) {
                Ok(result) => result,
                Err(error) => json!({"error": error}),
            }
        } else if tofu_resource_fabric::native_workspace::is_command(&cmd_type) {
            let (node, base, credential) = workspace_link;
            commands::workspace_transfer::run(
                &cmd_type,
                &cmd_id,
                node,
                base,
                credential,
                params.clone(),
                self.runtime.stop.clone(),
            )
        } else {
            commands::dispatch_with_gui_control(&cmd_type, &params, &|| {
                !self.runtime.stop.is_set()
                    && self
                        .permissions
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .allows("gui")
            })
        };
        drop(display);
        let result = transport_result(&cmd_type, result);
        let error = result.get("error").cloned().unwrap_or(Value::Null);
        self.complete(
            Some((&cmd_type, &params)),
            json!({"id": cmd_id, "result": result, "error": error}),
        );
    }

    fn run_paper_build(&self, cmd_id: String, cmd_type: String, params: Value) {
        let sequence = AtomicU64::new(1);
        let runtime = &self.runtime;
        let emit = |stream: &str, data: String| -> Result<(), String> {
            let seq = sequence.fetch_add(1, Ordering::SeqCst);
            runtime.push_stream(json!({"cmd_id": cmd_id, "seq": seq, "stream": stream, "data": data, "done": stream == "paper-end"}))
        };
        let outcome = self.paper_worker().execute(&cmd_id, &params, &emit);
        let completion = match outcome {
            Ok(result) => json!({"id": cmd_id, "result": result, "error": null}),
            Err(error) => json!({"id": cmd_id, "result": null, "error": error}),
        };
        self.complete(Some((&cmd_type, &params)), completion);
    }

    fn start_streamed(self: &Arc<Self>, cmd_id: String, cmd_type: String, params: Value) {
        let sequence = Arc::new(AtomicU64::new(1));
        let runtime = self.runtime.clone();
        let chunk_id = cmd_id.clone();
        let chunk_sequence = sequence.clone();
        let on_chunk: commands::ChunkSink = Arc::new(move |stream: &str, data: String| {
            let seq = chunk_sequence.fetch_add(1, Ordering::SeqCst);
            let _ = runtime.push_stream(json!({"cmd_id": chunk_id, "seq": seq, "stream": stream, "data": data, "done": false}));
        });
        let owner = self.clone();
        let exit_id = cmd_id.clone();
        let exit_type = cmd_type.clone();
        let exit_params = params.clone();
        let on_exit: commands::ExitSink = Box::new(move |outcome: Value| {
            if !owner.runtime.stop.is_set() {
                let seq = sequence.fetch_add(1, Ordering::SeqCst);
                let _ = owner.runtime.push_stream(json!({"cmd_id": exit_id, "seq": seq, "stream": "meta", "data": "", "done": true}));
            }
            log::info(&format!(
                "     {exit_type} done (exit={}, status={})",
                outcome.get("exit_code").unwrap_or(&Value::Null),
                outcome.get("status").unwrap_or(&Value::Null)
            ));
            // An egress stream reports its failure in the outcome itself.
            let error = if exit_type == "egress_http_stream" {
                outcome.get("error").cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            owner.complete(
                Some((&exit_type, &exit_params)),
                json!({"id": exit_id, "result": outcome, "error": error}),
            );
        });
        if let Err(refusal) = commands::start_run(
            &cmd_type,
            &cmd_id,
            &params,
            on_chunk,
            on_exit,
            self.runtime.stop.clone(),
        ) {
            log::warn(&format!("     {cmd_type} refused: {refusal}"));
            self.complete(
                Some((&cmd_type, &params)),
                json!({"id": cmd_id, "result": null, "error": refusal}),
            );
        }
    }
}

/// Run one link until `stop` is set or Tofu refuses the node for good.
pub fn run_link(agent_id: &str, permissions: SharedPermissions, options: LinkOptions, stop: Stop) {
    let runtime = RuntimeState::new(stop.clone());
    let journal = match CallJournal::open(None) {
        Ok(journal) => Arc::new(journal),
        Err(error) => {
            log::error(&format!(
                "call journal unavailable, link not started: {error}"
            ));
            return;
        }
    };
    let last_contact = Arc::new(Mutex::new(Instant::now()));
    let executor = Arc::new(Executor {
        runtime: runtime.clone(),
        journal,
        permissions: permissions.clone(),
        paper: OnceLock::new(),
        last_contact: last_contact.clone(),
    });
    let current = |permissions: &SharedPermissions| -> Permissions {
        permissions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };
    if current(&permissions).allows("egress") {
        // A previously ensured subscription adapter resumes with the link.
        commands::adapter::maybe_resume();
    }
    let mut url = options.url.trim_end_matches('/').to_string();
    let secret = options.secret.clone();
    let mut frame = agent_frame(
        agent_id,
        &current(&permissions),
        &crate::config::share_roots(),
    );
    let mut inventory_tracker = crate::inventory::InventoryTracker::new();
    let mut last_status: Option<Status> = None;
    let emit = |status: Status, last: &mut Option<Status>| {
        if last.as_ref() != Some(&status) {
            (options.on_status)(&status);
            *last = Some(status);
        }
    };
    let mut route_dead_streak = 0u32;
    let mut last_walk: Option<Instant> = None;
    let mut consecutive_errors = 0u32;
    let mut negotiated = false;
    let mut rtt_ms: Option<u64> = None;
    let mut ws_conn: Option<crate::ws::DesktopWsClient> = None;
    let mut ws_seq: u64 = 0;
    let mut ws_advertised = false;
    let mut ws_disabled_until: Option<Instant> = None;
    log::info(&format!(
        "Node link starting: server {url}, node {} ({}), credential {}",
        agent_id.chars().take(8).collect::<String>(),
        python_platform(),
        if secret.is_empty() {
            "missing"
        } else {
            "configured"
        }
    ));

    let route_dead = |url: &mut String, streak: &mut u32, last_walk: &mut Option<Instant>| {
        *streak += 1;
        if *streak < ROUTE_REPAIR_THRESHOLD
            || last_walk.is_some_and(|w| w.elapsed() < ROUTE_REPAIR_COOLDOWN)
        {
            return;
        }
        *last_walk = Some(Instant::now());
        if let Some(new_url) = repair_route(url, &options.candidates) {
            if let Some(persist) = &options.persist_route {
                persist(&new_url);
            }
            log::info(&format!("route re-pointed by the repair walk: {new_url}"));
            *url = new_url;
            *streak = 0;
        }
    };

    while !stop.is_set() {
        let (out_results, out_streams) = {
            let inner = runtime.lock();
            (inner.results.prefix(), inner.streams.prefix())
        };
        let active_ids = runtime.active_command_ids();
        let cur_perms = current(&permissions);
        let local_config = crate::config::load();
        let cur_roots = crate::config::share_roots_from(&local_config);
        let public_web_delegated = cur_perms.allows("egress")
            && crate::config::delegates_public_web(&local_config, agent_id, &url, &secret);
        frame.insert("execution_slots".into(), runtime.available_slots().into());
        frame.insert("capabilities".into(), cur_perms.capabilities());
        frame.insert("share_roots".into(), Value::Array(cur_roots.clone()));
        frame.insert("active_command_ids".into(), json!(active_ids));
        if let Some(rtt) = rtt_ms {
            frame.insert("rtt_ms".into(), rtt.into());
        }
        let started = Instant::now();
        let endpoint = format!("{url}{}", contract::transport_path("poll_path"));
        let active_count = active_ids.len();
        let mut payload_for = |route: &str| {
            frame.insert("route".into(), route.into());
            inventory_tracker.attach_to_frame(
                &mut frame,
                &crate::inventory::PollFrameInput {
                    agent_id,
                    boot_id: boot_id(),
                    permissions: &cur_perms,
                    share_roots: &cur_roots,
                    route,
                    active_tasks: active_count,
                },
            );
            if public_web_delegated {
                if !matches!(frame.get("protocol_features"), Some(Value::Object(_))) {
                    frame.insert("protocol_features".into(), json!({}));
                }
                if let Some(features) = frame
                    .get_mut("protocol_features")
                    .and_then(Value::as_object_mut)
                {
                    features.insert(
                        tofu_resource_fabric::network::public_page::DELEGATION_FEATURE.into(),
                        json!(1),
                    );
                }
            }
            json!({"results": out_results, "streams": out_streams, "agent": Value::Object(frame.clone())})
        };
        // A present page is preferred over a direct route an SSO edge refuses.
        let relayed = options
            .relay
            .as_ref()
            .filter(|relay| relay.browser_available())
            .and_then(|relay| {
                relay.request(
                    &endpoint,
                    &payload_for("browser_relay"),
                    &secret,
                    RELAY_POLL_TIMEOUT,
                )
            });
        let via_browser = relayed.is_some();
        if via_browser {
            if let Some(mut c) = ws_conn.take() {
                c.close();
            }
        }
        let mut ack_outbox = true;
        let sent = match relayed {
            Some(response) => Ok(response),
            None => {
                let payload = payload_for("direct");
                let has_outbox = !out_results.is_empty() || !out_streams.is_empty();
                let mut ws_response: Option<http::Response> = None;
                let ws_allowed = ws_advertised
                    && !secret.is_empty()
                    && ws_disabled_until.is_none_or(|until| Instant::now() >= until);
                if ws_allowed {
                    if ws_conn.is_none() {
                        match crate::ws::DesktopWsClient::connect(
                            &url,
                            &secret,
                            Duration::from_secs(3),
                        ) {
                            Ok(client) => {
                                client.set_read_timeout(Some(Duration::from_millis(500)));
                                client.set_write_timeout(Some(Duration::from_secs(5)));
                                ws_conn = Some(client);
                                ws_seq = 0;
                            }
                            Err(_) => {
                                // Proxy/server does not support /api/desktop/ws — back off and use HTTP poll.
                                ws_disabled_until = Some(Instant::now() + Duration::from_secs(120));
                            }
                        }
                    }
                    if let Some(client) = ws_conn.as_mut() {
                        ws_seq = ws_seq.wrapping_add(1).max(1);
                        let mut ws_payload = payload.clone();
                        if let Some(obj) = ws_payload.as_object_mut() {
                            obj.insert("seq".into(), json!(ws_seq));
                        }
                        if client.send_json(&ws_payload).is_ok() {
                            match client.recv_json() {
                                Ok(Some(body_val)) => {
                                    let resp = ws_reply_to_http_response(body_val.clone());
                                    if resp.status != 200 {
                                        ack_outbox = false;
                                        if let Some(mut c) = ws_conn.take() {
                                            c.close();
                                        }
                                        ws_response = Some(resp);
                                    } else {
                                        match ws_should_ack_outbox(&body_val, ws_seq, has_outbox) {
                                            Ok(should_ack) => {
                                                ack_outbox = should_ack;
                                                ws_response = Some(resp);
                                            }
                                            Err(_) => {
                                                // Out-of-phase WS frame: close on desync and fall
                                                // back to HTTP POST without acknowledging outbox.
                                                if let Some(mut c) = ws_conn.take() {
                                                    c.close();
                                                }
                                            }
                                        }
                                    }
                                }
                                Ok(None) | Err(_) => {
                                    // Never synthesize a fake 200 after sending a frame on the
                                    // socket: a delayed server reply would stay buffered and
                                    // phase-shift all subsequent WS frames. Close on timeout/error
                                    // and fall back cleanly to HTTP POST.
                                    if let Some(mut c) = ws_conn.take() {
                                        c.close();
                                    }
                                }
                            }
                        } else if let Some(mut c) = ws_conn.take() {
                            c.close();
                        }
                    }
                }
                match ws_response {
                    Some(resp) => Ok(resp),
                    None => {
                        ack_outbox = true;
                        let headers: Vec<(&str, &str)> = if secret.is_empty() {
                            vec![]
                        } else {
                            vec![("X-Bridge-Secret", secret.as_str())]
                        };
                        http::post_json(&endpoint, &payload, &headers, POLL_TIMEOUT)
                    }
                }
            }
        };
        let response = match sent {
            Ok(response) => response,
            Err(error) => {
                consecutive_errors += 1;
                emit(Status::Unreachable, &mut last_status);
                route_dead(&mut url, &mut route_dead_streak, &mut last_walk);
                if consecutive_errors == 1 {
                    log::info(&format!(
                        "Cannot reach server at {url}, retrying... ({error})"
                    ));
                }
                stop.wait(retry_delay(options.poll_interval, consecutive_errors));
                continue;
            }
        };
        let body = response.json();
        if response.status == 401 || response.status == 403 {
            if body.as_ref().is_some_and(is_tofu_error_envelope) {
                emit(Status::Auth, &mut last_status);
                route_dead_streak = 0;
                log::error(&format!("Server returned {} — the device credential is missing, revoked, or belongs to another owner. Pair the device again.", response.status));
                if options.stop_on_refusal {
                    break;
                }
            } else {
                emit(Status::Proxy, &mut last_status);
                route_dead(&mut url, &mut route_dead_streak, &mut last_walk);
                log::error("401 answered by a GATEWAY, not Tofu — the server address is intercepted (SSO proxy?).");
            }
            consecutive_errors += 1;
            stop.wait(retry_delay(options.poll_interval, consecutive_errors));
            continue;
        }
        if response.status == 409 {
            let refusal = body.clone().unwrap_or(Value::Null);
            let error = refusal.get("error").and_then(Value::as_str).unwrap_or("");
            if TERMINAL_REFUSALS.contains(&error) {
                let reason = refusal.get("reason").and_then(Value::as_str).unwrap_or("");
                emit(
                    Status::Conflict {
                        reason: crate::util::truncate_chars(reason, 64),
                    },
                    &mut last_status,
                );
                route_dead_streak = 0;
                log::error(&format!(
                    "The Home refused this node: {error} ({reason}). {}",
                    refusal.get("hint").and_then(Value::as_str).unwrap_or("")
                ));
                if options.stop_on_refusal {
                    break;
                }
                consecutive_errors += 1;
                stop.wait(retry_delay(options.poll_interval, consecutive_errors));
                continue;
            }
        }
        if response.status != 200 {
            emit(Status::Http(response.status), &mut last_status);
            log::info(&format!("Server returned {}", response.status));
            if [301, 302, 303, 307, 308, 408, 502, 503, 504].contains(&response.status) {
                route_dead(&mut url, &mut route_dead_streak, &mut last_walk);
            }
            consecutive_errors += 1;
            stop.wait(retry_delay(options.poll_interval, consecutive_errors));
            continue;
        }
        let Some(data) = body else {
            emit(Status::Proxy, &mut last_status);
            route_dead(&mut url, &mut route_dead_streak, &mut last_walk);
            consecutive_errors += 1;
            stop.wait(retry_delay(options.poll_interval, consecutive_errors));
            continue;
        };
        let commands = match crate::runtime::validate_poll_response(&data, agent_id, negotiated) {
            Ok(commands) => commands,
            Err(PollError::ProtocolMismatch) => {
                emit(Status::Http(426), &mut last_status);
                route_dead_streak = 0;
                consecutive_errors += 1;
                stop.wait(retry_delay(options.poll_interval, consecutive_errors));
                continue;
            }
            Err(PollError::Invalid(why)) => {
                log::warn(&format!("poll response refused: {why}"));
                emit(Status::Proxy, &mut last_status);
                route_dead(&mut url, &mut route_dead_streak, &mut last_walk);
                consecutive_errors += 1;
                stop.wait(retry_delay(options.poll_interval, consecutive_errors));
                continue;
            }
        };
        if data.get("protocol_version").and_then(Value::as_i64) == Some(protocol_version()) {
            negotiated = true;
            runtime.observe_server_time(
                data["server_time"].as_f64().unwrap_or(0.0),
                started.elapsed().as_secs_f64(),
            );
        }
        // Only a confirmed 200 reply acknowledges the exact prefix this poll carried.
        if ack_outbox {
            let mut inner = runtime.lock();
            inner.results.acknowledge(out_results.len());
            inner.streams.acknowledge(out_streams.len());
        }
        consecutive_errors = 0;
        *last_contact.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        if !out_results.is_empty() || !out_streams.is_empty() {
            rtt_ms = Some(started.elapsed().as_millis() as u64);
        }
        if data
            .get("ws_path")
            .and_then(Value::as_str)
            .is_some_and(|p| p == "/api/desktop/ws")
        {
            ws_advertised = true;
        }
        if data
            .get("manifest_resync_required")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            inventory_tracker.request_resync();
        }
        match data.get("node").filter(|n| n.is_object()) {
            Some(pending) => emit(
                Status::Pending(
                    pending
                        .get("fingerprint")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
                &mut last_status,
            ),
            None => emit(Status::Ok { via_browser }, &mut last_status),
        }
        route_dead_streak = 0;
        if !commands.is_empty() {
            log::info(&format!("Received {} command(s)", commands.len()));
        }
        for cmd in commands {
            let cmd_type = cmd["type"].as_str().unwrap_or("");
            let expires_at = cmd.get("expires_at").and_then(Value::as_f64);
            // Workspace stops use the normal acknowledged command delivery.
            if cmd_type != tofu_resource_fabric::native_workspace::CANCEL_EXECUTION
                && contract::required_tier(cmd_type, &json!({})) == Some("control")
            {
                // Cancellation is a nonblocking control-plane signal, not work.
                if runtime.expired(expires_at) {
                    continue;
                }
                let target = cmd
                    .get("params")
                    .and_then(|p| p.get("cmd_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match cmd_type {
                    "egress_cancel" => {
                        commands::egress::cancel_inflight(target);
                    }
                    "paper_build_cancel" => {
                        if let Some(worker) = executor.paper.get() {
                            worker.cancel(target);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            let deadline_enforced = cmd
                .get("deadline_enforced")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let cmd_id = cmd["id"].as_str().unwrap_or("").to_string();
            if stop.is_set() || !runtime.admit(&cmd_id, expires_at, deadline_enforced) {
                continue;
            }
            if cmd_type == "paper_build"
                && current(&permissions).allows("exec")
                && !executor.paper_worker().admit(&cmd_id)
            {
                executor.complete(
                    None,
                    json!({"id": cmd_id, "result": null, "error": "Paper build is stopping or already owned"}),
                );
                continue;
            }
            let worker = executor.clone();
            let workspace_link = (agent_id.to_owned(), url.clone(), secret.clone());
            let spawned = std::thread::Builder::new()
                .name("tofu-node-command".into())
                .spawn(move || {
                    let paper = (cmd["type"] == "paper_build")
                        .then(|| cmd["id"].as_str().unwrap_or("").to_string());
                    worker.execute(
                        cmd,
                        (&workspace_link.0, &workspace_link.1, &workspace_link.2),
                    );
                    // Every exit path (refusal, journal replay, build) frees the admission.
                    if let (Some(id), Some(paper)) = (paper, worker.paper.get()) {
                        paper.release(&id);
                    }
                });
            if let Err(error) = spawned {
                if let Some(paper) = executor.paper.get() {
                    paper.release(&cmd_id);
                }
                executor.complete(
                    None,
                    json!({"id": cmd_id, "result": null, "error": error.to_string()}),
                );
            }
        }
        if !runtime.draining() {
            stop.wait(safe_poll_sleep(options.poll_interval));
        }
    }
    stop.set();
    if let Some(mut c) = ws_conn.take() {
        c.close();
    }
    if let Some(worker) = executor.paper.get() {
        worker.close();
    }
    runtime.close();
}

fn safe_poll_sleep(poll_interval: f64) -> Duration {
    let secs = if poll_interval.is_finite() {
        poll_interval.max(0.01)
    } else {
        0.01
    };
    Duration::try_from_secs_f64(secs).unwrap_or(Duration::from_millis(10))
}

fn ws_reply_to_http_response(body_val: Value) -> http::Response {
    let err_code = body_val
        .get("error")
        .and_then(|e| e.as_str().or_else(|| e.get("code").and_then(Value::as_str)));
    let explicit_false = body_val.get("ok").and_then(Value::as_bool) == Some(false);
    let status = if matches!(
        err_code,
        Some("bridge_auth_required" | "Authentication required")
    ) {
        401
    } else if err_code.is_some_and(|code| TERMINAL_REFUSALS.contains(&code)) {
        409
    } else if explicit_false {
        body_val
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|s| u16::try_from(s).ok())
            .filter(|&s| s != 200)
            .unwrap_or(400)
    } else {
        200
    };
    http::Response {
        status,
        body: body_val.to_string().into_bytes(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_step_omits_partial_pixels_and_reports_if_input_was_applied() {
        for applied in [true, false] {
            let result = transport_result(
                "desktop_step",
                json!({
                    "base64":"a".repeat(RESULT_TRANSPORT_BYTES), "applied":applied,
                }),
            );
            assert_eq!(result.as_object().unwrap().len(), 1);
            let reason = result["error"].as_str().unwrap();
            assert!(
                reason.contains(if applied { "input applied" } else { "no input" }),
                "{reason}"
            );
        }
    }

    #[test]
    fn frame_is_a_valid_agent_registration() {
        let frame = agent_frame(
            "node-1",
            &Permissions::from_tiers(&["write"]),
            &[json!({"name": "r", "path": "/tmp"})],
        );
        let schema: Value = contract::bridge().clone();
        let mut frame = Value::Object(frame);
        frame["execution_slots"] = json!(256);
        frame["active_command_ids"] = json!([]);
        frame["route"] = json!("direct");
        frame["rtt_ms"] = json!(12);
        let errors = contract::validate_definition(&schema, "AgentRegistration", &frame);
        assert!(errors.is_empty(), "{errors:?}");
        if let Some(system) = frame.get("system") {
            let sys_errors = contract::validate_definition(&schema, "SystemFacts", system);
            assert!(sys_errors.is_empty(), "{sys_errors:?}");
        }
        assert_eq!(frame["protocol_features"]["desktop_step"], json!(2));
        assert_eq!(frame["protocol_features"]["desktop_ws"], json!(1));
        assert_eq!(frame["protocol_features"]["desktop_burst"], json!(1));
        assert_eq!(frame["protocol_features"]["desktop_stream"], json!(1));
        assert_eq!(frame["protocol_features"]["desktop_ax_tree"], json!(1));
        assert_eq!(frame["capabilities"]["write"], json!(true));
        assert_eq!(frame["capabilities"]["exec"], json!(false));
        assert_eq!(frame["version"], json!(env!("TOFU_PRODUCT_VERSION")));
        assert!(!env!("TOFU_PRODUCT_VERSION").is_empty());
        assert_eq!(boot_id().len(), 32);
    }

    #[test]
    fn tofu_refusals_are_told_apart_from_gateways() {
        assert!(is_tofu_error_envelope(
            &json!({"error": "bridge_auth_required"})
        ));
        assert!(is_tofu_error_envelope(
            &json!({"error": "Authentication required"})
        ));
        assert!(is_tofu_error_envelope(
            &json!({"ok": false, "error": {"code": "bridge_auth_required"}})
        ));
        assert!(is_tofu_error_envelope(
            &json!({"ok": false, "error": {"code": "x"}})
        ));
        assert!(!is_tofu_error_envelope(&json!({"error": "Unauthorized"})));
        assert!(!is_tofu_error_envelope(
            &json!({"error": "bridge_auth_required_extra"})
        ));
        assert!(!is_tofu_error_envelope(&json!({"ok": true})));
        assert!(!is_tofu_error_envelope(&json!("not a dict")));
        assert!(!is_tofu_error_envelope(&Value::Null));
    }

    #[test]
    fn ws_ack_correlation_handles_seq_match_mismatch_and_legacy_push_races() {
        // Explicit matching ack_seq authorizes outbox ACK.
        assert_eq!(
            ws_should_ack_outbox(&json!({"ack_seq": 7, "commands": [{"id": "c1"}]}), 7, true),
            Ok(true)
        );
        // Mismatched ack_seq signals protocol desync so caller closes WS without ACKing.
        assert!(ws_should_ack_outbox(&json!({"ack_seq": 6, "commands": []}), 7, true).is_err());
        assert!(ws_should_ack_outbox(&json!({"ack_seq": 8, "commands": []}), 7, false).is_err());
        // Legacy server with explicit results_acked authorizes ACK.
        assert_eq!(
            ws_should_ack_outbox(
                &json!({"results_acked": 1, "commands": [{"id": "c1"}]}),
                3,
                true
            ),
            Ok(true)
        );
        // Explicit async push never acknowledges pending outbox items.
        assert_eq!(
            ws_should_ack_outbox(&json!({"push": true, "commands": []}), 3, true),
            Ok(false)
        );
        // Legacy server without ack_seq or results_acked: empty reply acks outbox,
        // while a command-bearing frame that could be an unsolicited 25ms push preserves outbox.
        assert_eq!(
            ws_should_ack_outbox(&json!({"commands": []}), 3, true),
            Ok(true)
        );
        assert_eq!(
            ws_should_ack_outbox(&json!({"commands": [{"id": "c1"}]}), 3, true),
            Ok(false)
        );
        assert_eq!(
            ws_should_ack_outbox(&json!({"commands": [{"id": "c1"}]}), 3, false),
            Ok(true)
        );
    }

    #[test]
    fn gateway_401_preserves_queued_results_and_status_fires_only_on_transitions() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Stop::new();
        let stop_server = stop.clone();
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let recv_server = received.clone();
        let first_results = Arc::new(Mutex::new(None::<Value>));
        let first_res_server = first_results.clone();
        let retried_results = Arc::new(Mutex::new(None::<Value>));
        let retried_res_server = retried_results.clone();

        let server = std::thread::spawn(move || {
            let mut stage = 0u8;
            while stage < 4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line == "\n" || line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut buf = vec![0u8; content_len];
                reader.read_exact(&mut buf).unwrap();
                let payload: Value = serde_json::from_slice(&buf).unwrap();
                recv_server.lock().unwrap().push(payload.clone());
                let results = payload["results"].clone();
                let has_results = results.as_array().is_some_and(|a| !a.is_empty());
                let (status, body) = match stage {
                    0 => {
                        stage = 1;
                        (
                            200,
                            json!({"commands": [{"id": "cmd-1", "type": "definitely_unknown", "params": {}}]})
                                .to_string(),
                        )
                    }
                    1 if has_results => {
                        *first_res_server.lock().unwrap() = Some(results);
                        stage = 2;
                        (401, r#"{"error":"Unauthorized"}"#.to_string())
                    }
                    1 => (200, r#"{"commands":[]}"#.to_string()),
                    2 => {
                        *retried_res_server.lock().unwrap() = Some(results);
                        stage = 3;
                        (200, r#"{"commands":[]}"#.to_string())
                    }
                    _ => {
                        stage = 4;
                        stop_server.set();
                        (200, r#"{"commands":[]}"#.to_string())
                    }
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let transitions = Arc::new(Mutex::new(Vec::<Status>::new()));
        let tr_cb = transitions.clone();
        let options = LinkOptions {
            url: format!("http://127.0.0.1:{}", addr.port()),
            secret: "secret".into(),
            candidates: Vec::new(),
            poll_interval: 0.01,
            stop_on_refusal: false,
            on_status: Box::new(move |status| {
                let mut list = tr_cb.lock().unwrap();
                list.push(status.clone());
            }),
            persist_route: None,
            relay: None,
        };
        run_link(
            "node-gateway-test",
            Arc::new(std::sync::RwLock::new(Permissions::default())),
            options,
            stop,
        );
        server.join().unwrap();

        // The result offered on the gateway-401 poll MUST NOT be dropped before
        // the next 200 poll acknowledges it.
        let first = first_results
            .lock()
            .unwrap()
            .clone()
            .expect("result sent on 401");
        let retried = retried_results
            .lock()
            .unwrap()
            .clone()
            .expect("result retried after 401");
        assert_eq!(first.as_array().unwrap().len(), 1);
        assert_eq!(retried, first);
        assert!(received.lock().unwrap().last().unwrap()["results"]
            .as_array()
            .unwrap()
            .is_empty());
        // Consecutive 200 polls emit Ok only once (transition-only).
        let states = transitions.lock().unwrap().clone();
        assert_eq!(
            states,
            vec![
                Status::Ok { via_browser: false },
                Status::Proxy,
                Status::Ok { via_browser: false },
            ]
        );
    }

    #[test]
    fn ws_reply_status_maps_auth_and_terminal_refusals_and_safe_poll_sleep_handles_non_finite() {
        let auth = ws_reply_to_http_response(json!({
            "ok": false,
            "error": "bridge_auth_required",
        }));
        assert_eq!(auth.status, 401);

        let conflict = ws_reply_to_http_response(json!({
            "ok": false,
            "error": "desktop_node_identity_conflict",
            "reason": "duplicate",
        }));
        assert_eq!(conflict.status, 409);

        let unregistered = ws_reply_to_http_response(json!({
            "ok": false,
            "error": {"code": "desktop_node_unregistered"},
        }));
        assert_eq!(unregistered.status, 409);

        let generic_err = ws_reply_to_http_response(json!({
            "ok": false,
            "error": "transient_failure",
        }));
        assert_ne!(generic_err.status, 200);

        let ok = ws_reply_to_http_response(json!({
            "protocol_version": protocol_version(),
            "commands": [],
        }));
        assert_eq!(ok.status, 200);

        assert_eq!(safe_poll_sleep(f64::NAN), Duration::from_millis(10));
        assert_eq!(safe_poll_sleep(f64::INFINITY), Duration::from_millis(10));
        assert_eq!(
            safe_poll_sleep(f64::NEG_INFINITY),
            Duration::from_millis(10)
        );
        assert_eq!(safe_poll_sleep(1e308), Duration::from_millis(10));
        assert_eq!(safe_poll_sleep(0.25), Duration::from_millis(250));
    }
}
