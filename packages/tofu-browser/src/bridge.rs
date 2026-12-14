//! Live Extension Bridge v2. Command IDs are single-use claims scoped to the
//! authenticated owner, device and profile. No command or page data is stored.
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::access::{extract_access_policy, has_write_grant_against, is_read_allowed_against};
use crate::cdp_backend::HeadlessCdpBackend;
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
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| CommandError::Refused("Browser policy cannot be verified.".into())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(_) => Err(CommandError::Refused(
            "Browser policy cannot be verified.".into(),
        )),
    }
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

    pub fn device_ext_version(&self, device: &Device) -> Option<String> {
        if device.is_headless() {
            return Some("headless-cdp".to_owned());
        }
        let state = self.state.lock().expect("browser bridge state");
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
        let state = self.state.lock().expect("browser bridge state");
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
        let state = self.state.lock().expect("browser bridge state");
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

    #[allow(clippy::too_many_arguments)]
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
        let mut state = self.state.lock().expect("browser bridge state");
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
                    let mut st = bridge_ref.state.lock().expect("browser bridge state");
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
        state.clients[device].changed.notify_all();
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
            let mut state = self.state.lock().expect("browser bridge state");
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
            let mut state = self.state.lock().expect("browser bridge state");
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
            } else if !state.clients[device]
                .capabilities
                .iter()
                .any(|cap| cap == pending.capability)
            {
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
            let id = receipt["id"].as_str().expect("validated receipt");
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
        let mut state = self.state.lock().expect("browser bridge state");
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
                .expect("browser poll wait")
                .0;
        }
        Ok(json!({"ok": true, "client_id": id, "commands": [], "server_time_ms": now_ms()}))
    }

    fn status(&self, owner: u64) -> Result<Value, PollError> {
        let state = self.state.lock().expect("browser bridge state");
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
mod tests {
    use super::*;
    use std::thread;

    fn body(device: &str, profile: &str, results: Value) -> Value {
        json!({"clientId":device,"profile":profile,"protocolVersion":2,
            "capabilities":["tabs","click"],"results":results})
    }

    fn poll(
        bridge: &Arc<BrowserBridge>,
        owner: u64,
        frame: Value,
    ) -> thread::JoinHandle<Result<Value, PollError>> {
        let bridge = Arc::clone(bridge);
        thread::spawn(move || bridge.poll(owner, &frame))
    }

    fn device(bridge: &Arc<BrowserBridge>) -> Device {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(device) = bridge.select_device(7, Some("device-a")) {
                return device;
            }
            assert!(Instant::now() < deadline, "fixture client did not register");
            thread::yield_now();
        }
    }

    #[test]
    fn settles_only_an_exact_claim_and_withdraws_stopped_work() {
        let bridge =
            BrowserBridge::new(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
        let first = poll(&bridge, 7, body("device-a", "work", json!([])));
        let target = device(&bridge);
        let ticket = bridge
            .enqueue(
                &target,
                "list_tabs",
                "tabs",
                json!({}),
                CommandAccess::default(),
                Duration::from_secs(5),
                Arc::new(|| false),
            )
            .unwrap();
        let wire = first.join().unwrap().unwrap();
        let id = wire["commands"][0]["id"].as_str().unwrap();

        let foreign = poll(
            &bridge,
            8,
            body(
                "device-a",
                "work",
                json!([{"id":id,"result":"foreign","error":null}]),
            ),
        );
        let other_profile = poll(
            &bridge,
            7,
            body(
                "device-a",
                "personal",
                json!([{"id":id,"result":"wrong profile","error":null}]),
            ),
        );
        let receipt = poll(
            &bridge,
            7,
            body(
                "device-a",
                "work",
                json!([{"id":id,"result":"authorized","error":null},{"id":id,"result":"duplicate","error":null}]),
            ),
        );
        assert_eq!(ticket.wait().unwrap(), json!("authorized"));

        let next = bridge.enqueue(
            &target,
            "list_tabs",
            "tabs",
            json!({}),
            CommandAccess::default(),
            Duration::from_secs(5),
            Arc::new(|| true),
        );
        assert!(matches!(
            next,
            Err(CommandError::Cancelled { entered: false })
        ));
        assert_eq!(bridge.status(7).unwrap()["pendingCommands"], 0);
        bridge.close();
        for wait in [foreign, other_profile, receipt] {
            assert_eq!(wait.join().unwrap(), Err(PollError::Unavailable));
        }
    }

    #[test]
    fn rejects_invalid_frames_before_registering_a_device() {
        let bridge =
            BrowserBridge::new(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
        assert_eq!(
            bridge.poll(7, &body("", "p", json!([]))),
            Err(PollError::Invalid)
        );
        let mut upgrade = body("device-a", "p", json!([]));
        upgrade["protocolVersion"] = json!(1);
        assert_eq!(bridge.poll(7, &upgrade), Err(PollError::Upgrade));
        assert!(bridge.status(7).unwrap()["clients"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(PollError::Invalid.code(), "invalid_browser_poll");
        assert_eq!(PollError::Upgrade.code(), "browser_upgrade_required");
        assert_eq!(PollError::Unavailable.code(), "browser_bridge_unavailable");
        assert_eq!(PollError::Oversized.code(), "browser_poll_too_large");
    }

    struct TempConfigDir(PathBuf);

    impl TempConfigDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("tofu-bridge-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempConfigDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn cancellation_timeout_disconnect_and_extension_error_report_exact_entered_state() {
        let dir = TempConfigDir::new();
        let bridge = BrowserBridge::new(dir.0.clone());
        let first_poll = poll(&bridge, 7, body("device-a", "work", json!([])));
        let target = device(&bridge);

        // Claimed ticket cancelled explicitly reports `entered: true`.
        let claimed_ticket = bridge
            .enqueue(
                &target,
                "list_tabs",
                "tabs",
                json!({}),
                CommandAccess::default(),
                Duration::from_secs(5),
                Arc::new(|| false),
            )
            .unwrap();
        let wire = first_poll.join().unwrap().unwrap();
        assert_eq!(wire["commands"].as_array().unwrap().len(), 1);
        let cancel_claimed = claimed_ticket.cancellation();
        cancel_claimed();
        assert!(matches!(
            claimed_ticket.wait(),
            Err(CommandError::Cancelled { entered: true })
        ));

        // Unclaimed ticket cancelled explicitly reports `entered: false`.
        let unclaimed_ticket = bridge
            .enqueue(
                &target,
                "list_tabs",
                "tabs",
                json!({}),
                CommandAccess::default(),
                Duration::from_secs(5),
                Arc::new(|| false),
            )
            .unwrap();
        let cancel_unclaimed = unclaimed_ticket.cancellation();
        cancel_unclaimed();
        assert!(matches!(
            unclaimed_ticket.wait(),
            Err(CommandError::Cancelled { entered: false })
        ));

        // Zero-duration deadline on unclaimed ticket fails deterministically with Refused.
        let expired_unclaimed = bridge
            .enqueue(
                &target,
                "list_tabs",
                "tabs",
                json!({}),
                CommandAccess::default(),
                Duration::ZERO,
                Arc::new(|| false),
            )
            .unwrap();
        match expired_unclaimed.wait() {
            Err(CommandError::Refused(msg)) => {
                assert!(msg.contains("did not claim"), "{msg}");
            }
            other => panic!("expected Refused timeout, got {other:?}"),
        }

        // Extension error receipt resolves to CommandError::Extension with preserved details.
        let err_poll = poll(&bridge, 7, body("device-a", "work", json!([])));
        let err_ticket = bridge
            .enqueue(
                &target,
                "list_tabs",
                "tabs",
                json!({}),
                CommandAccess::default(),
                Duration::from_secs(5),
                Arc::new(|| false),
            )
            .unwrap();
        let err_wire = err_poll.join().unwrap().unwrap();
        let err_id = err_wire["commands"][0]["id"].as_str().unwrap();
        let settle_poll = poll(
            &bridge,
            7,
            body(
                "device-a",
                "work",
                json!([{
                    "id": err_id,
                    "result": null,
                    "error": "EvalError: Refused to evaluate a string as JavaScript because 'unsafe-eval'",
                    "errorMeta": {"phase": "compile", "code": "EvalError"}
                }]),
            ),
        );
        match err_ticket.wait() {
            Err(CommandError::Extension(ext_err)) => {
                assert_eq!(ext_err.phase, ExtensionErrorPhase::Compile);
                assert!(!ext_err.phase.side_effects_possible());
                assert_eq!(ext_err.code.as_deref(), Some("EvalError"));
                assert!(
                    ext_err.message.contains("unsafe-eval"),
                    "{}",
                    ext_err.message
                );
            }
            other => panic!("expected CommandError::Extension, got {other:?}"),
        }

        // Closing the bridge withdraws pending claimed and unclaimed tickets with exact `entered` flags.
        // `settle_poll` is already waiting on `device-a`, so it deterministically claims `entered_ticket`.
        let entered_ticket = bridge
            .enqueue(
                &target,
                "list_tabs",
                "tabs",
                json!({}),
                CommandAccess::default(),
                Duration::from_secs(5),
                Arc::new(|| false),
            )
            .unwrap();
        assert_eq!(
            settle_poll.join().unwrap().unwrap()["commands"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let queued_ticket = bridge
            .enqueue(
                &target,
                "list_tabs",
                "tabs",
                json!({}),
                CommandAccess::default(),
                Duration::from_secs(5),
                Arc::new(|| false),
            )
            .unwrap();

        bridge.close();
        assert!(matches!(
            entered_ticket.wait(),
            Err(CommandError::Cancelled { entered: true })
        ));
        assert!(matches!(
            queued_ticket.wait(),
            Err(CommandError::Cancelled { entered: false })
        ));
        assert_eq!(bridge.status(7), Err(PollError::Unavailable));
    }

    #[test]
    fn concurrent_claims_and_policy_authorization_enforce_single_claim_and_grants() {
        let dir = TempConfigDir::new();
        fs::write(
            dir.0.join("browser_access.json"),
            serde_json::to_vec(&json!({
                "users": {
                    "7": {
                        "read_denied_domains": ["denied.test"],
                        "write_grants": [{
                            "domain": "allowed.test",
                            "client_id": "device-a",
                            "profile": "work",
                            "granted_by": "7",
                            "granted_at": 1.0,
                            "last_used_at": 1.0,
                        }]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let bridge = BrowserBridge::new(dir.0.clone());
        let p1 = poll(&bridge, 7, body("device-a", "work", json!([])));
        let p2 = poll(&bridge, 7, body("device-b", "work", json!([])));
        let target = device(&bridge);

        // Wait until second device is also registered so ambiguity can be checked.
        let deadline = Instant::now() + Duration::from_secs(5);
        while bridge.select_device(7, Some("device-b")).is_err() {
            assert!(Instant::now() < deadline, "device-b did not register");
            thread::yield_now();
        }
        match bridge.select_device(7, None) {
            Err(CommandError::Refused(msg)) => assert!(msg.contains("Multiple browsers"), "{msg}"),
            other => panic!("expected ambiguity refusal, got {other:?}"),
        }
        // Foreign owner cannot see owner 7's devices.
        match bridge.select_device(8, Some("device-a")) {
            Err(CommandError::Refused(msg)) => assert!(msg.contains("disconnected"), "{msg}"),
            other => panic!("expected foreign owner refusal, got {other:?}"),
        }

        // Read denial and missing write grant are refused before enqueue.
        assert!(!bridge.read_allowed(7, "https://sub.denied.test/x"));
        assert!(bridge.read_allowed(7, "https://allowed.test/x"));
        match bridge.enqueue(
            &target,
            "read_tab",
            "tabs",
            json!({}),
            CommandAccess {
                read_urls: vec!["https://sub.denied.test/x".into()],
                write_url: None,
            },
            Duration::from_secs(5),
            Arc::new(|| false),
        ) {
            Err(CommandError::Refused(msg)) => assert_eq!(msg, "Browser read access denied."),
            Err(other) => panic!("expected read refusal, got {other:?}"),
            Ok(_) => panic!("expected read refusal, got Ok(Ticket)"),
        }
        match bridge.enqueue(
            &target,
            "page_click",
            "click",
            json!({}),
            CommandAccess {
                read_urls: vec![],
                write_url: Some("https://other.test/submit".into()),
            },
            Duration::from_secs(5),
            Arc::new(|| false),
        ) {
            Err(CommandError::Refused(msg)) => {
                assert!(msg.contains("write access requires a grant"), "{msg}");
            }
            Err(other) => panic!("expected write refusal, got {other:?}"),
            Ok(_) => panic!("expected write refusal, got Ok(Ticket)"),
        }
        // Missing capability refuses with upgrade message.
        match bridge.enqueue(
            &target,
            "screenshot_tab",
            "screenshot",
            json!({}),
            CommandAccess::default(),
            Duration::from_secs(5),
            Arc::new(|| false),
        ) {
            Err(CommandError::Refused(msg)) => {
                assert!(msg.contains("requires an upgrade"), "{msg}")
            }
            Err(other) => panic!("expected capability refusal, got {other:?}"),
            Ok(_) => panic!("expected capability refusal, got Ok(Ticket)"),
        }

        // Valid write grant succeeds and is claimed exactly once.
        let write_ticket = bridge
            .enqueue(
                &target,
                "page_click",
                "click",
                json!({"ref": "btn-1"}),
                CommandAccess {
                    read_urls: vec!["https://allowed.test/form".into()],
                    write_url: Some("https://allowed.test/form".into()),
                },
                Duration::from_secs(5),
                Arc::new(|| false),
            )
            .unwrap();
        let claimed = p1.join().unwrap().unwrap();
        assert_eq!(claimed["commands"].as_array().unwrap().len(), 1);
        let cmd_id = claimed["commands"][0]["id"].as_str().unwrap();

        // Operator ban (`search.skip_domains`) blocks active commands but still permits passive commands.
        fs::write(
            dir.0.join("server_config.json"),
            serde_json::to_vec(&json!({"search": {"skip_domains": ["blocked.example"]}})).unwrap(),
        )
        .unwrap();
        match bridge.enqueue(
            &target,
            "page_click",
            "click",
            json!({}),
            CommandAccess::default(),
            Duration::from_secs(5),
            Arc::new(|| false),
        ) {
            Err(CommandError::Refused(msg)) => assert_eq!(msg, OPERATOR_BAN_REFUSAL),
            Err(other) => panic!("expected operator ban refusal, got {other:?}"),
            Ok(_) => panic!("expected operator ban refusal, got Ok(Ticket)"),
        }
        let passive_ticket = bridge
            .enqueue(
                &target,
                "list_tabs",
                "tabs",
                json!({}),
                CommandAccess::default(),
                Duration::from_secs(5),
                Arc::new(|| false),
            )
            .unwrap();

        // Settle write_ticket and claim passive_ticket in one poll.
        let p3 = poll(
            &bridge,
            7,
            body(
                "device-a",
                "work",
                json!([{"id": cmd_id, "result": {"clicked": true}, "error": null}]),
            ),
        );
        assert_eq!(write_ticket.wait().unwrap(), json!({"clicked": true}));
        let p3_wire = p3.join().unwrap().unwrap();
        assert_eq!(p3_wire["commands"].as_array().unwrap().len(), 1);

        bridge.close();
        drop(passive_ticket);
        assert_eq!(p2.join().unwrap(), Err(PollError::Unavailable));
    }

    #[test]
    fn cookie_presence_filters_by_domain_and_policy_and_roundtrips_wire_frames() {
        let req = CookiePresenceRequest {
            domain: "example.test".into(),
            names: vec!["sid".into(), "csrf".into()],
            client_id: Some("device-a".into()),
        };
        let wire_req = req.to_wire();
        let parsed_req = CookiePresenceRequest::from_wire(wire_req.as_object().unwrap()).unwrap();
        assert_eq!(parsed_req.domain, "example.test");
        assert_eq!(parsed_req.names, vec!["sid", "csrf"]);
        assert_eq!(parsed_req.client_id.as_deref(), Some("device-a"));
        assert!(
            CookiePresenceRequest::from_wire(json!({"domain": "a.test"}).as_object().unwrap())
                .is_none()
        );

        let resp = CookiePresence {
            extension: true,
            matched: vec!["sid".into()],
            has_cookies: true,
        };
        let parsed_resp = CookiePresence::from_wire(&resp.to_wire()).unwrap();
        assert!(parsed_resp.extension);
        assert_eq!(parsed_resp.matched, vec!["sid"]);
        assert!(parsed_resp.has_cookies);

        let dir = TempConfigDir::new();
        fs::write(
            dir.0.join("browser_access.json"),
            serde_json::to_vec(&json!({
                "users": {"7": {"read_denied_domains": ["secret.example.test"], "write_grants": []}}
            }))
            .unwrap(),
        )
        .unwrap();
        let bridge = BrowserBridge::new(dir.0.clone());

        // Invalid domain rejected before talking to any extension.
        assert_eq!(
            Arc::clone(&bridge)
                .cookie_presence(
                    7,
                    CookiePresenceRequest {
                        domain: "not a host/path".into(),
                        names: vec!["sid".into()],
                        client_id: None,
                    }
                )
                .err(),
            Some(PollError::Invalid)
        );

        let ext_body = |results: Value| {
            json!({
                "clientId": "device-a",
                "profile": "work",
                "protocolVersion": 2,
                "capabilities": ["cookie_presence"],
                "results": results,
            })
        };
        let first = poll(&bridge, 7, ext_body(json!([])));
        let _dev = device(&bridge);

        let bg = Arc::clone(&bridge);
        let check = thread::spawn(move || {
            bg.cookie_presence(
                7,
                CookiePresenceRequest {
                    domain: "example.test".into(),
                    names: vec!["sid".into(), "other".into()],
                    client_id: Some("device-a".into()),
                },
            )
        });
        let wire = first.join().unwrap().unwrap();
        let cmd_id = wire["commands"][0]["id"].as_str().unwrap();
        let reply = poll(
            &bridge,
            7,
            ext_body(json!([{
                "id": cmd_id,
                "error": null,
                "result": [
                    {"domain": "app.example.test", "name": "sid"},
                    {"domain": "secret.example.test", "name": "other"},
                    {"domain": "unrelated.test", "name": "other"},
                    {"domain": "example.test", "name": null},
                ]
            }])),
        );
        let presence = check.join().unwrap().unwrap();
        assert!(presence.extension);
        assert!(presence.has_cookies);
        // Denied subdomain `secret.example.test` and `unrelated.test` are filtered out.
        assert_eq!(presence.matched, vec!["sid"]);

        bridge.close();
        assert_eq!(reply.join().unwrap(), Err(PollError::Unavailable));
    }
}
