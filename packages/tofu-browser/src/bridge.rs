//! Live Extension Bridge v2. Command IDs are single-use claims scoped to the
//! authenticated owner, device and profile. No command or page data is stored.
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::access::{extract_access_policy, has_write_grant_against, is_read_allowed_against};
use crate::protocol::{normalize_capabilities, normalize_protocol_version, PROTOCOL_VERSION};
use crate::stateful_ops::{is_passive_queue_command, OPERATOR_BAN_REFUSAL};

pub const MAX_POLL_BODY_BYTES: usize = 4 * 1024 * 1024;
pub const POLL_WAIT: Duration = Duration::from_secs(8);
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

#[derive(Debug)]
pub enum CommandError {
    Refused(String),
    Lost(String),
    Cancelled { entered: bool },
    Extension,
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
        Arc::new(Self {
            config_dir,
            state: Mutex::new(State::default()),
        })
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

    pub fn select_device(
        &self,
        owner: u64,
        requested: Option<&str>,
    ) -> Result<Device, CommandError> {
        let state = self.state.lock().expect("browser bridge state");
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
            (Some(device), None) if !state.closed => Ok(device.clone()),
            (Some(_), Some(_)) => Err(CommandError::Refused(
                "Multiple browsers are connected. Select a browser device explicitly.".into(),
            )),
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
        let Some(client) = state
            .clients
            .get(device)
            .filter(|client| !state.closed && client.last_poll.elapsed() <= CLIENT_LIVENESS)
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
        let mut state = self.state.lock().expect("browser bridge state");
        if let Some(pending) = Self::remove(&mut state, id) {
            let _ = pending.result.send(Err(error(pending.wire.is_none())));
        }
    }

    pub fn close(&self) {
        let mut state = self.state.lock().expect("browser bridge state");
        state.closed = true;
        state.ready.clear();
        for (_, command) in state.commands.drain() {
            let _ = command.result.send(Err(CommandError::Cancelled {
                entered: command.wire.is_none(),
            }));
        }
        for client in state.clients.values() {
            client.changed.notify_all();
        }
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
                Err(CommandError::Extension)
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
        Ok(json!({
            "clients": clients, "protocolVersion": PROTOCOL_VERSION,
            "pendingCommands": state.commands.values().filter(|command| command.device.owner == owner).count(),
        }))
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
            assert!(wait.join().unwrap().is_err());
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
    }
}
