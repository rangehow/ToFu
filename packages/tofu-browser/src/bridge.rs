//! Live Extension Bridge v2. Command IDs are single-use claims scoped to the
//! authenticated owner, device and profile. No command or page data is stored.
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::access::{extract_access_policy, has_write_grant_against, is_read_allowed_against};
use crate::cdp_backend::{HeadlessCdpBackend, ProfileMode};
pub use crate::cdp_backend::{HEADLESS_DEVICE_ID, HEADLESS_PROFILE};
use crate::cdp_pipe::CancelSignal;
use crate::generated_command_timeouts::BRIDGE_POLL_WAIT_MS;
use crate::network_evidence::{redact_json, redact_text};
use crate::protocol::{normalize_capabilities, normalize_protocol_version, PROTOCOL_VERSION};
use crate::stateful_ops::{is_passive_queue_command, OPERATOR_BAN_REFUSAL};

pub const MAX_POLL_BODY_BYTES: usize = 4 * 1024 * 1024;
pub const POLL_WAIT: Duration = Duration::from_millis(BRIDGE_POLL_WAIT_MS);
const CLIENT_LIVENESS: Duration = Duration::from_secs(30);
const MAX_COMMANDS_PER_POLL: usize = 32;
const MAX_RESULTS_PER_POLL: usize = 64;
const MAX_WIRE_ID: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollError {
    Invalid,
    Upgrade,
    Unavailable,
    Oversized,
}

impl PollError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Invalid => "invalid_browser_poll",
            Self::Upgrade => "browser_upgrade_required",
            Self::Unavailable => "browser_bridge_unavailable",
            Self::Oversized => "browser_poll_too_large",
        }
    }
}

/// HTTP may relay to the resident process or talk to the same in-process owner.
pub trait BridgePort: Send + Sync {
    fn poll(&self, owner: u64, body: &Value) -> Result<Value, PollError>;
    fn status(&self, owner: u64) -> Result<Value, PollError>;
    fn cookie_presence(
        self: Arc<Self>,
        _owner: u64,
        _request: CookiePresenceRequest,
    ) -> Result<CookiePresence, PollError> {
        Err(PollError::Unavailable)
    }
}

pub struct CookiePresenceRequest {
    pub domain: String,
    pub names: Vec<String>,
    pub client_id: Option<String>,
}

impl CookiePresenceRequest {
    pub fn from_wire(params: &serde_json::Map<String, Value>) -> Option<Self> {
        if params.len() != 3 {
            return None;
        }
        let domain = params.get("domain")?.as_str()?.to_owned();
        let names = params
            .get("names")?
            .as_array()?
            .iter()
            .map(|name| name.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        let client_id = match params.get("clientId")? {
            Value::Null => None,
            value => Some(wire_text(value, MAX_WIRE_ID)?.to_owned()),
        };
        Some(Self {
            domain,
            names,
            client_id,
        })
    }

    pub fn to_wire(&self) -> Value {
        json!({"domain":self.domain,"names":self.names,"clientId":self.client_id})
    }
}

#[derive(Default)]
pub struct CookiePresence {
    pub extension: bool,
    pub matched: Vec<String>,
    pub has_cookies: bool,
}

impl CookiePresence {
    pub fn from_wire(value: &Value) -> Option<Self> {
        let row = value.as_object()?;
        if row.len() != 3 {
            return None;
        }
        Some(Self {
            extension: row.get("extension")?.as_bool()?,
            matched: row
                .get("matched")?
                .as_array()?
                .iter()
                .map(|name| name.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()?,
            has_cookies: row.get("hasCookies")?.as_bool()?,
        })
    }

    pub fn to_wire(&self) -> Value {
        json!({"extension":self.extension,"matched":self.matched,"hasCookies":self.has_cookies})
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Device {
    owner: u64,
    pub id: String,
    pub profile: String,
}

impl Device {
    pub fn headless(owner: u64) -> Self {
        Self {
            owner,
            id: HEADLESS_DEVICE_ID.to_owned(),
            profile: HEADLESS_PROFILE.to_owned(),
        }
    }

    pub fn is_headless(&self) -> bool {
        self.id == HEADLESS_DEVICE_ID && self.profile == HEADLESS_PROFILE
    }

    pub fn owner(&self) -> u64 {
        self.owner
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionErrorPhase {
    Precheck,
    Compile,
    Runtime,
    Timeout,
    Unknown,
}

impl ExtensionErrorPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Precheck => "precheck",
            Self::Compile => "compile",
            Self::Runtime => "runtime",
            Self::Timeout => "timeout",
            Self::Unknown => "unknown",
        }
    }

    pub fn side_effects_possible(self) -> bool {
        !matches!(self, Self::Precheck | Self::Compile)
    }

    pub fn from_wire(raw: Option<&str>, message: &str) -> Self {
        match raw.map(str::trim).unwrap_or("") {
            "precheck" => Self::Precheck,
            "compile" => Self::Compile,
            "runtime" => Self::Runtime,
            "timeout" => Self::Timeout,
            _ => infer_extension_error_phase(message),
        }
    }
}

fn infer_extension_error_phase(message: &str) -> ExtensionErrorPhase {
    let lower = message.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        return ExtensionErrorPhase::Timeout;
    }
    if lower.contains("syntaxerror")
        || lower.contains("evalerror")
        || lower.contains("content security policy")
        || lower.contains("unsafe-eval")
    {
        return ExtensionErrorPhase::Compile;
    }
    if lower.starts_with("unknown command:")
        || lower.starts_with("no ")
        || lower.contains("not found")
        || lower.contains("protected page")
        || lower.contains("protected url")
        || lower.contains("page origin changed")
        || lower.contains("cannot verify")
        || lower.contains("authorization is required")
        || lower.contains("is required")
        || lower.contains("invalid target")
        || lower.contains("invalid snapshot")
        || lower.contains("invalid url")
        || lower.contains("element not found")
        || lower.contains("target is not")
        || lower.contains("is disabled")
        || lower.contains("is not visible")
        || lower.contains("is obscured")
    {
        return ExtensionErrorPhase::Precheck;
    }
    ExtensionErrorPhase::Runtime
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionCommandError {
    pub message: String,
    pub phase: ExtensionErrorPhase,
    pub code: Option<String>,
    pub stack: Option<String>,
    pub page: Option<Value>,
}

impl ExtensionCommandError {
    pub fn from_receipt(receipt: &Value) -> Self {
        let err_val = &receipt["error"];
        let meta = receipt.get("errorMeta").and_then(Value::as_object);
        let raw_message = if let Some(s) = err_val.as_str() {
            s.trim().to_owned()
        } else if let Some(obj) = err_val.as_object() {
            obj.get("message")
                .or_else(|| obj.get("error"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned())
                .unwrap_or_else(|| err_val.to_string())
        } else {
            err_val.to_string()
        };
        let message = if raw_message.is_empty() {
            "Browser extension reported an unspecified error.".to_owned()
        } else {
            redact_text(&raw_message).chars().take(2_000).collect()
        };
        let raw_phase = meta
            .and_then(|m| m.get("phase"))
            .and_then(Value::as_str)
            .or_else(|| err_val.get("phase").and_then(Value::as_str));
        let phase = ExtensionErrorPhase::from_wire(raw_phase, &message);
        let code = meta
            .and_then(|m| {
                m.get("code")
                    .or_else(|| m.get("targetCode"))
                    .or_else(|| m.get("name"))
            })
            .and_then(Value::as_str)
            .or_else(|| {
                err_val
                    .get("code")
                    .or_else(|| err_val.get("targetCode"))
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(128).collect());
        let stack = meta
            .and_then(|m| m.get("stack"))
            .and_then(Value::as_str)
            .or_else(|| err_val.get("stack").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| redact_text(s).chars().take(2_000).collect());
        let page = meta
            .and_then(|m| m.get("page"))
            .or_else(|| err_val.get("page"))
            .filter(|v| v.is_object())
            .map(|v| redact_json(v, 2_000));
        Self {
            message,
            phase,
            code,
            stack,
            page,
        }
    }
}

#[derive(Debug)]
pub enum CommandError {
    Refused(String),
    Lost(String),
    Cancelled { entered: bool },
    Extension(ExtensionCommandError),
    RejectedResult(String),
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(msg) => f.write_str(msg),
            Self::Lost(msg) => f.write_str(msg),
            Self::Cancelled { entered: true } => {
                f.write_str("Browser command cancelled after execution started")
            }
            Self::Cancelled { entered: false } => f.write_str("Browser command cancelled"),
            Self::Extension(err) => f.write_str(&err.message),
            Self::RejectedResult(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for CommandError {}

#[derive(Default)]
pub struct CommandAccess {
    pub read_urls: Vec<String>,
    pub write_url: Option<String>,
}

struct Client {
    metadata: Value,
    capabilities: Vec<String>,
    last_poll: Instant,
    poll: u64,
    changed: Arc<Condvar>,
}

struct Pending {
    device: Device,
    wire: Option<Value>,
    access: CommandAccess,
    kind: &'static str,
    capability: &'static str,
    deadline: Instant,
    stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    result: mpsc::SyncSender<Result<Value, CommandError>>,
    headless_cancel: Option<Arc<CancelSignal>>,
}

#[derive(Default)]
struct State {
    clients: HashMap<Device, Client>,
    commands: HashMap<String, Pending>,
    ready: HashMap<Device, VecDeque<String>>,
    poll: u64,
    closed: bool,
}

pub struct BrowserBridge {
    config_dir: PathBuf,
    state: Mutex<State>,
    headless: Arc<HeadlessCdpBackend>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn wire_text(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|s| s.len() <= max && !s.chars().any(char::is_control))
}

fn load_object(path: &Path) -> Result<Value, CommandError> {
    let refused = || CommandError::Refused("Browser policy cannot be verified.".into());
    // Atomic `O_NOFOLLOW | O_NONBLOCK` without `unsafe` is deferred until
    // `rustix` is added to `tofu-browser`.
    let sym_meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(json!({})),
        Err(_) => return Err(refused()),
    };
    if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
        return Err(refused());
    }
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(json!({})),
        Err(_) => return Err(refused()),
    };
    let meta = file.metadata().map_err(|_| refused())?;
    let max_bytes = MAX_POLL_BODY_BYTES as u64;
    if !meta.is_file() || meta.len() > max_bytes {
        return Err(refused());
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| refused())?;
    if bytes.len() > MAX_POLL_BODY_BYTES {
        return Err(refused());
    }
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(refused)
}

impl BrowserBridge {
    pub fn new(config_dir: PathBuf) -> Arc<Self> {
        let project_root = PathBuf::from(".");
        Arc::new(Self {
            config_dir,
            state: Mutex::new(State::default()),
            headless: Arc::new(HeadlessCdpBackend::new(project_root)),
        })
    }

    /// Construct a bridge with a custom headless profile persistence mode.
    pub fn with_headless_profile(
        config_dir: PathBuf,
        project_root: PathBuf,
        profile_mode: ProfileMode,
    ) -> Arc<Self> {
        Arc::new(Self {
            config_dir,
            state: Mutex::new(State::default()),
            headless: Arc::new(HeadlessCdpBackend::with_profile_mode(
                project_root,
                profile_mode,
            )),
        })
    }

    /// Construct a bridge with an explicit Headless Chromium binary override
    /// (`None` disables headless fallback cleanly in unit tests).
    pub fn with_headless_executable(config_dir: PathBuf, executable: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            config_dir,
            state: Mutex::new(State::default()),
            headless: Arc::new(HeadlessCdpBackend::with_executable(executable)),
        })
    }

    pub fn headless_available(&self) -> bool {
        self.headless.is_available()
    }

    pub fn headless_active(&self, owner: u64) -> bool {
        self.headless.has_active_session(owner)
    }

    pub fn headless_pid(&self, owner: u64) -> Option<u32> {
        self.headless.active_pid(owner)
    }

    pub fn headless_profile_path(&self, owner: u64) -> Option<PathBuf> {
        self.headless.profile_path(owner)
    }

    pub fn close_headless(&self, owner: u64) {
        self.headless.close_owner(owner);
    }

    pub fn read_allowed(&self, owner: u64, url: &str) -> bool {
        self.policy(owner)
            .is_ok_and(|policy| is_read_allowed_against(&policy, url))
    }

    fn policy(&self, owner: u64) -> Result<Value, CommandError> {
        let document = load_object(&self.config_dir.join("browser_access.json"))?;
        if document
            .get("users")
            .is_some_and(|users| !users.is_object())
            || document["users"].get(owner.to_string()).is_some_and(|row| {
                !row.is_object()
                    || ["read_denied_domains", "write_grants"]
                        .iter()
                        .any(|key| row.get(key).is_some_and(|value| !value.is_array()))
            })
        {
            return Err(CommandError::Refused(
                "Browser policy cannot be verified.".into(),
            ));
        }
        Ok(extract_access_policy(&document, &owner.to_string()))
    }

    fn authorize(
        &self,
        device: &Device,
        kind: &str,
        access: &CommandAccess,
    ) -> Result<(), CommandError> {
        if is_passive_queue_command(Some(kind)) != Some(true) {
            let config = load_object(&self.config_dir.join("server_config.json"))
                .map_err(|_| CommandError::Refused(OPERATOR_BAN_REFUSAL.into()))?;
            if config["search"]
                .get("skip_domains")
                .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
            {
                return Err(CommandError::Refused(OPERATOR_BAN_REFUSAL.into()));
            }
        }
        if access.read_urls.is_empty() && access.write_url.is_none() {
            return Ok(());
        }
        let policy = self.policy(device.owner)?;
        if access
            .read_urls
            .iter()
            .any(|url| !is_read_allowed_against(&policy, url))
        {
            return Err(CommandError::Refused("Browser read access denied.".into()));
        }
        if access
            .write_url
            .as_ref()
            .is_some_and(|url| !has_write_grant_against(&policy, url, &device.id, &device.profile))
        {
            return Err(CommandError::Refused(
                "Browser write access requires a grant for this domain, device and profile.".into(),
            ));
        }
        Ok(())
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn device_ext_version(&self, device: &Device) -> Option<String> {
        if device.is_headless() {
            return Some("headless-cdp".to_owned());
        }
        let state = self.lock_state();
        state
            .clients
            .get(device)
            .and_then(|c| c.metadata["extVersion"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    pub fn device_has_capability(&self, device: &Device, capability: &str) -> bool {
        if device.is_headless() {
            return HeadlessCdpBackend::has_capability(capability);
        }
        let state = self.lock_state();
        state
            .clients
            .get(device)
            .is_some_and(|c| c.capabilities.iter().any(|cap| cap == capability))
    }

    pub fn select_device(
        &self,
        owner: u64,
        requested: Option<&str>,
    ) -> Result<Device, CommandError> {
        let state = self.lock_state();
        if state.closed {
            return Err(CommandError::Refused(
                "The selected browser extension is disconnected.".into(),
            ));
        }
        if requested == Some(HEADLESS_DEVICE_ID) {
            return if self.headless.is_available() {
                Ok(Device::headless(owner))
            } else {
                Err(CommandError::Refused(
                    "Headless Chromium is not available on this host.".into(),
                ))
            };
        }
        let mut candidates = state
            .clients
            .iter()
            .filter(|(device, client)| {
                device.owner == owner
                    && requested.is_none_or(|id| device.id == id)
                    && client.last_poll.elapsed() <= CLIENT_LIVENESS
            })
            .map(|(device, _)| device);
        match (candidates.next(), candidates.next()) {
            // Paired Chrome Extension always retains priority when connected.
            (Some(device), None) => Ok(device.clone()),
            (Some(_), Some(_)) => Err(CommandError::Refused(
                "Multiple browsers are connected. Select a browser device explicitly.".into(),
            )),
            // Extensionless fallback to owner-isolated Headless Chromium CDP when available.
            (None, _) if requested.is_none() && self.headless.is_available() => {
                Ok(Device::headless(owner))
            }
            _ => Err(CommandError::Refused(
                "The selected browser extension is disconnected.".into(),
            )),
        }
    }

    pub fn enqueue(
        self: &Arc<Self>,
        device: &Device,
        kind: &'static str,
        capability: &'static str,
        params: Value,
        access: CommandAccess,
        timeout: Duration,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Ticket, CommandError> {
        let mut state = self.lock_state();
        if stopped() {
            return Err(CommandError::Cancelled { entered: false });
        }
        if state.closed {
            return Err(CommandError::Refused(
                "The selected browser extension is disconnected.".into(),
            ));
        }
        if device.is_headless() {
            if !self.headless.is_available() {
                return Err(CommandError::Refused(
                    "Headless Chromium is not available on this host.".into(),
                ));
            }
            if !HeadlessCdpBackend::has_capability(capability) {
                return Err(CommandError::Refused(
                    "The built-in headless browser backend does not support this operation.".into(),
                ));
            }
            self.authorize(device, kind, &access)?;
            let id = uuid::Uuid::new_v4().to_string();
            let (result_tx, receive) = mpsc::sync_channel(1);
            let deadline = Instant::now() + timeout;
            let cancel_signal = Arc::new(CancelSignal::new());
            state.commands.insert(
                id.clone(),
                Pending {
                    device: device.clone(),
                    wire: None,
                    kind,
                    capability,
                    access,
                    deadline,
                    stopped: Arc::clone(&stopped),
                    result: result_tx,
                    headless_cancel: Some(Arc::clone(&cancel_signal)),
                },
            );
            drop(state);

            let bridge_ref = Arc::clone(self);
            let headless = Arc::clone(&self.headless);
            let owner = device.owner;
            let cmd_id = id.clone();
            let spawn_res = std::thread::Builder::new()
                .name("tofu-cdp-exec".into())
                .spawn(move || {
                    if stopped() {
                        cancel_signal.cancel();
                    }
                    let outcome = if cancel_signal.is_cancelled() {
                        Err(CommandError::Cancelled { entered: false })
                    } else {
                        headless.execute(owner, kind, &params, deadline, &cancel_signal)
                    };
                    let mut st = bridge_ref.lock_state();
                    if let Some(pending) = Self::remove(&mut st, &cmd_id) {
                        let final_outcome = if (pending.stopped)() {
                            Err(CommandError::Cancelled { entered: true })
                        } else {
                            outcome
                        };
                        let _ = pending.result.send(final_outcome);
                    }
                });
            if let Err(err) = spawn_res {
                self.finish(&id, |_| {
                    CommandError::Refused(format!(
                        "Failed to start headless browser command: {err}"
                    ))
                });
            }
            return Ok(Ticket {
                id,
                receive,
                deadline,
                owner: Arc::clone(self),
            });
        }
        let Some(client) = state
            .clients
            .get(device)
            .filter(|client| client.last_poll.elapsed() <= CLIENT_LIVENESS)
        else {
            return Err(CommandError::Refused(
                "The selected browser extension is disconnected.".into(),
            ));
        };
        if !client.capabilities.iter().any(|cap| cap == capability) {
            return Err(CommandError::Refused(
                "The connected extension requires an upgrade for this operation.".into(),
            ));
        }
        self.authorize(device, kind, &access)?;
        let id = uuid::Uuid::new_v4().to_string();
        let (result, receive) = mpsc::sync_channel(1);
        let deadline = Instant::now() + timeout;
        state.commands.insert(
            id.clone(),
            Pending {
                device: device.clone(),
                wire: Some(json!({"id": id, "type": kind, "params": params})),
                kind,
                capability,
                access,
                deadline,
                stopped,
                result,
                headless_cancel: None,
            },
        );
        state
            .ready
            .entry(device.clone())
            .or_default()
            .push_back(id.clone());
        if let Some(client) = state.clients.get(device) {
            client.changed.notify_all();
        }
        Ok(Ticket {
            id,
            receive,
            deadline,
            owner: Arc::clone(self),
        })
    }

    fn remove(state: &mut State, id: &str) -> Option<Pending> {
        let pending = state.commands.remove(id)?;
        if pending.wire.is_some() {
            if let Some(queue) = state.ready.get_mut(&pending.device) {
                queue.retain(|queued| queued != id);
                if queue.is_empty() {
                    state.ready.remove(&pending.device);
                }
            }
        }
        Some(pending)
    }

    fn finish(&self, id: &str, error: impl FnOnce(bool) -> CommandError) {
        let cancel_signal = {
            let mut state = self.lock_state();
            if let Some(pending) = Self::remove(&mut state, id) {
                let sig = pending.headless_cancel;
                let _ = pending.result.send(Err(error(pending.wire.is_none())));
                sig
            } else {
                None
            }
        };
        if let Some(sig) = cancel_signal {
            sig.cancel();
        }
    }

    pub fn close(&self) {
        let cancel_signals: Vec<Arc<CancelSignal>> = {
            let mut state = self.lock_state();
            state.closed = true;
            state.ready.clear();
            let mut signals = Vec::new();
            for (_, command) in state.commands.drain() {
                if let Some(sig) = command.headless_cancel {
                    signals.push(sig);
                }
                let _ = command.result.send(Err(CommandError::Cancelled {
                    entered: command.wire.is_none(),
                }));
            }
            for client in state.clients.values() {
                client.changed.notify_all();
            }
            signals
        };
        for sig in cancel_signals {
            sig.cancel();
        }
        self.headless.close_all();
    }

    fn claim(&self, state: &mut State, device: &Device) -> Vec<Value> {
        let mut wire = Vec::new();
        let Some(mut queue) = state.ready.remove(device) else {
            return wire;
        };
        while wire.len() < MAX_COMMANDS_PER_POLL {
            let Some(id) = queue.pop_front() else { break };
            let Some(pending) = state.commands.get_mut(&id) else {
                continue;
            };
            let refusal = if (pending.stopped)() {
                Some(CommandError::Cancelled { entered: false })
            } else if Instant::now() >= pending.deadline {
                Some(CommandError::Refused(
                    "The browser did not claim the command before its deadline.".into(),
                ))
            } else if state.clients.get(device).is_none_or(|client| {
                !client
                    .capabilities
                    .iter()
                    .any(|cap| cap == pending.capability)
            }) {
                Some(CommandError::Refused(
                    "The browser capability changed before claim.".into(),
                ))
            } else {
                self.authorize(device, pending.kind, &pending.access).err()
            };
            if let Some(error) = refusal {
                let _ = pending.result.send(Err(error));
                state.commands.remove(&id);
            } else if let Some(command) = pending.wire.take() {
                wire.push(command);
            }
        }
        if !queue.is_empty() {
            state.ready.insert(device.clone(), queue);
        }
        wire
    }

    fn settle(state: &mut State, device: &Device, receipts: &[Value]) {
        for receipt in receipts {
            let Some(id) = receipt["id"].as_str() else {
                continue;
            };
            let Some(pending) = state
                .commands
                .get(id)
                .filter(|pending| &pending.device == device && pending.wire.is_none())
            else {
                continue;
            };
            let result = if (pending.stopped)() {
                Err(CommandError::Cancelled { entered: true })
            } else if Instant::now() >= pending.deadline {
                Err(CommandError::Lost(
                    "The browser result arrived after the command deadline.".into(),
                ))
            } else if !receipt["error"].is_null() {
                Err(CommandError::Extension(
                    ExtensionCommandError::from_receipt(receipt),
                ))
            } else {
                Ok(receipt["result"].clone())
            };
            let _ = pending.result.send(result);
            state.commands.remove(id);
        }
    }
}

impl BridgePort for BrowserBridge {
    fn cookie_presence(
        self: Arc<Self>,
        owner: u64,
        request: CookiePresenceRequest,
    ) -> Result<CookiePresence, PollError> {
        let domain = url::Host::parse(&request.domain)
            .ok()
            .filter(|host| host.to_string() == request.domain)
            .ok_or(PollError::Invalid)?
            .to_string();
        let status = self.status(owner)?;
        let extension = status["clients"].as_array().is_some_and(|clients| {
            clients.iter().any(|client| {
                request
                    .client_id
                    .as_deref()
                    .is_none_or(|id| client["client_id"].as_str() == Some(id))
            })
        });
        let mut presence = CookiePresence {
            extension,
            ..CookiePresence::default()
        };
        let Ok(device) = self.select_device(owner, request.client_id.as_deref()) else {
            return Ok(presence);
        };
        // Lazy loading (Principle 3): never cold-spawn Headless Chromium solely
        // to probe cookie presence when no headless session is active for this owner.
        if device.is_headless() && !self.headless.has_active_session(owner) {
            return Ok(presence);
        }
        let access = CommandAccess {
            read_urls: vec![format!("https://{domain}/")],
            ..CommandAccess::default()
        };
        let observed = self
            .enqueue(
                &device,
                "cookie_presence",
                "cookie_presence",
                json!({"domain":domain,"names":request.names}),
                access,
                POLL_WAIT,
                Arc::new(|| false),
            )
            .and_then(Ticket::wait);
        let Ok(observed) = observed else {
            return Ok(presence);
        };
        let Ok(policy) = self.policy(owner) else {
            return Ok(presence);
        };
        let rows = observed.as_array().ok_or(PollError::Invalid)?;
        let mut matched = std::collections::BTreeSet::new();
        for row in rows {
            let row = row
                .as_object()
                .filter(|row| row.len() == 2)
                .ok_or(PollError::Invalid)?;
            let host = row
                .get("domain")
                .and_then(Value::as_str)
                .ok_or(PollError::Invalid)?;
            let name = match row.get("name") {
                Some(Value::Null) => None,
                Some(Value::String(name)) => Some(name),
                _ => return Err(PollError::Invalid),
            };
            if (host == domain
                || host
                    .strip_suffix(&domain)
                    .is_some_and(|prefix| prefix.ends_with('.')))
                && url::Host::parse(host).is_ok_and(|parsed| parsed.to_string() == host)
                && is_read_allowed_against(&policy, &format!("https://{host}/"))
            {
                presence.has_cookies = true;
                if let Some(name) = name.filter(|name| request.names.contains(name)) {
                    matched.insert(name.to_owned());
                }
            }
        }
        presence.matched = matched.into_iter().collect();
        Ok(presence)
    }

    fn poll(&self, owner: u64, body: &Value) -> Result<Value, PollError> {
        let id = wire_text(&body["clientId"], MAX_WIRE_ID)
            .filter(|id| !id.is_empty())
            .ok_or(PollError::Invalid)?;
        let profile = wire_text(&body["profile"], MAX_WIRE_ID).ok_or(PollError::Invalid)?;
        let version = normalize_protocol_version(body.get("protocolVersion"))
            .map_err(|_| PollError::Upgrade)?;
        let capabilities =
            normalize_capabilities(body.get("capabilities"), body.get("protocolVersion"))
                .map_err(|_| PollError::Invalid)?;
        let receipts = body["results"]
            .as_array()
            .filter(|rows| rows.len() <= MAX_RESULTS_PER_POLL)
            .ok_or(PollError::Invalid)?;
        if receipts.iter().any(|row| {
            wire_text(&row["id"], MAX_WIRE_ID).is_none_or(str::is_empty)
                || row.get("result").is_none()
                || row.get("error").is_none()
        }) {
            return Err(PollError::Invalid);
        }
        let device = Device {
            owner,
            id: id.to_owned(),
            profile: profile.to_owned(),
        };
        let metadata = json!({
            "client_id": id, "profile": profile, "connected": true, "lastPoll": now_ms() as f64 / 1000.0,
            "protocolVersion": version, "capabilities": capabilities,
            "chromeMajor": body["chromeMajor"].as_u64().unwrap_or(0),
            "extVersion": wire_text(&body["extVersion"], MAX_WIRE_ID).unwrap_or(""),
            "creditHubQuota": crate::stateful_ops::normalize_credit_hub_quota(body.get("creditHubQuota")).unwrap_or_default(),
        });
        let mut state = self.lock_state();
        if state.closed {
            return Err(PollError::Unavailable);
        }
        state
            .clients
            .retain(|_, client| client.last_poll.elapsed() <= CLIENT_LIVENESS);
        state.poll += 1;
        let poll = state.poll;
        let changed = state
            .clients
            .get(&device)
            .map(|client| Arc::clone(&client.changed))
            .unwrap_or_default();
        state.clients.insert(
            device.clone(),
            Client {
                metadata,
                capabilities,
                last_poll: Instant::now(),
                poll,
                changed: Arc::clone(&changed),
            },
        );
        Self::settle(&mut state, &device, receipts);
        changed.notify_all();
        let deadline = Instant::now() + POLL_WAIT;
        loop {
            if state.closed {
                return Err(PollError::Unavailable);
            }
            if state
                .clients
                .get(&device)
                .is_none_or(|client| client.poll != poll)
            {
                break;
            }
            let commands = self.claim(&mut state, &device);
            if !commands.is_empty() {
                return Ok(
                    json!({"ok": true, "client_id": id, "commands": commands, "server_time_ms": now_ms()}),
                );
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            state = changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        Ok(json!({"ok": true, "client_id": id, "commands": [], "server_time_ms": now_ms()}))
    }

    fn status(&self, owner: u64) -> Result<Value, PollError> {
        let state = self.lock_state();
        if state.closed {
            return Err(PollError::Unavailable);
        }
        let mut clients: Vec<_> = state
            .clients
            .iter()
            .filter(|(device, client)| {
                device.owner == owner && client.last_poll.elapsed() <= CLIENT_LIVENESS
            })
            .map(|(_, client)| &client.metadata)
            .collect();
        clients.sort_by_key(|client| client["client_id"].as_str().unwrap_or_default());
        let headless_device = self.headless.status_device(owner);
        Ok(json!({
            "clients": clients,
            "headlessAvailable": headless_device.is_some(),
            "headlessDevice": headless_device,
            "protocolVersion": PROTOCOL_VERSION,
            "pendingCommands": state.commands.values().filter(|command| command.device.owner == owner).count(),
        }))
    }
}

impl Drop for BrowserBridge {
    fn drop(&mut self) {
        self.close();
    }
}

pub struct Ticket {
    id: String,
    receive: mpsc::Receiver<Result<Value, CommandError>>,
    deadline: Instant,
    owner: Arc<BrowserBridge>,
}

impl Ticket {
    pub fn cancellation(&self) -> impl FnOnce() + Send + 'static {
        let owner = Arc::clone(&self.owner);
        let id = self.id.clone();
        move || owner.finish(&id, |entered| CommandError::Cancelled { entered })
    }

    pub fn wait(self) -> Result<Value, CommandError> {
        if let Ok(result) = self
            .receive
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
        {
            return result;
        }
        self.owner.finish(&self.id, |entered| {
            if entered {
                CommandError::Lost(
                    "The extension claimed the command, but its result is unknown.".into(),
                )
            } else {
                CommandError::Refused(
                    "The browser did not claim the command before its deadline.".into(),
                )
            }
        });
        self.receive.try_recv().unwrap_or_else(|_| {
            Err(CommandError::Lost(
                "Browser command was interrupted.".into(),
            ))
        })
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.owner
            .finish(&self.id, |entered| CommandError::Cancelled { entered });
    }
}

#[cfg(test)]
#[path = "bridge_tests.rs"]
mod tests;
