//! Owner-scoped storage records behind the public desktop wait endpoints.

use serde_json::{json, Map, Value};

pub const WAITS: &str = "desktop.device_wait.v1";
pub const PENDING: &str = "desktop.device_wait.pending.v1";
pub const NATIVE_SCOPE: &str = "_nativeDesktopDeviceWait";

pub fn namespace(payload: &Map<String, Value>) -> Option<&str> {
    payload
        .get("namespace")?
        .as_str()
        .filter(|name| matches!(*name, WAITS | PENDING))
}

fn wait_id(id: &str) -> bool {
    !id.is_empty() && id.chars().count() <= 256
}

fn device_key(key: &str) -> bool {
    key.len() == 32
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn owned_key(owner: u64, namespace: &str, key: &str) -> bool {
    let Some(suffix) = key.strip_prefix(&format!("{owner}:")) else {
        return false;
    };
    if namespace == WAITS {
        wait_id(suffix)
    } else {
        suffix
            .split_once(':')
            .is_some_and(|(device, conversation)| device_key(device) && wait_id(conversation))
    }
}

pub fn record_matches(owner: u64, namespace: &str, key: &str, value: &Value) -> bool {
    if value["version"] != 1 || value["owner"] != owner || !owned_key(owner, namespace, key) {
        return false;
    }
    let Some(wait) = value["waitId"].as_str().filter(|wait| wait_id(wait)) else {
        return false;
    };
    if namespace == WAITS {
        key == format!("{owner}:{wait}")
    } else {
        pending_key(owner, &value["deviceKey"], &value["conversationId"])
            .is_some_and(|expected| expected == key)
    }
}

pub fn pending_key(owner: u64, device: &Value, conversation: &Value) -> Option<String> {
    let device = device.as_str().filter(|value| device_key(value))?;
    let conversation = conversation.as_str().filter(|value| wait_id(value))?;
    Some(format!("{owner}:{device}:{conversation}"))
}

/// Text matching used by the original desktop selector and its durable index.
pub fn fold_selector(selector: &str) -> String {
    let mut folded = String::with_capacity(selector.len());
    for ch in selector.chars() {
        if ch == 'ß' {
            folded.push_str("ss");
        } else {
            folded.extend(ch.to_lowercase());
        }
    }
    folded
}

pub fn lookup_key(kind: &str, value: &str, digest: impl Fn(&[u8]) -> String) -> String {
    let encoded = digest(format!("{kind}:{value}").as_bytes());
    encoded[..32].to_owned()
}

pub fn connection_lookup_keys(
    agent_id: &str,
    name: &str,
    digest: impl Fn(&[u8]) -> String,
) -> Vec<String> {
    let mut keys = Vec::new();
    keys.push(lookup_key("id", agent_id, &digest));
    for selector in [agent_id, name]
        .into_iter()
        .filter(|selector| !selector.is_empty())
    {
        let candidate = lookup_key("sel", &fold_selector(selector), &digest);
        if !keys.contains(&candidate) {
            keys.push(candidate);
        }
    }
    keys
}

pub fn sqlite_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    let namespace = namespace(payload)?;
    if owner == 0
        || payload
            .get("user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
        || payload
            .get("owner_user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
    {
        return None;
    }
    match operation {
        "record.get" if owned_key(owner, namespace, payload.get("key")?.as_str()?) => Some("query"),
        "record.list" => {
            let prefix = payload.get("prefix")?.as_str()?;
            let owner_prefix = format!("{owner}:");
            let suffix = prefix.strip_prefix(&owner_prefix)?;
            let valid_prefix = suffix.is_empty()
                || (namespace == PENDING && suffix.strip_suffix(':').is_some_and(device_key));
            (valid_prefix
                && payload
                    .get("include_value")
                    .is_none_or(|value| value == true)
                && ["after_key", "before_key"].iter().all(|field| {
                    payload.get(*field).is_none_or(|value| {
                        value.as_str().is_some_and(|key| {
                            key.is_empty()
                                || (key.starts_with(prefix) && owned_key(owner, namespace, key))
                        })
                    })
                }))
            .then_some("query")
        }
        "record.put" if namespace == WAITS => {
            if let Some(registration) = payload.get(REGISTER) {
                return (payload.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "namespace"
                            | "user_id"
                            | "owner_user_id"
                            | "tenant_id"
                            | NATIVE_SCOPE
                            | REGISTER
                    )
                }) && Registration::parse(registration).is_some())
                .then_some("command");
            }
            if let Some(delivery) = payload.get(DELIVER) {
                let request: Delivery = serde_json::from_value(delivery.clone()).ok()?;
                return (payload.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "namespace"
                            | "user_id"
                            | "owner_user_id"
                            | "tenant_id"
                            | NATIVE_SCOPE
                            | DELIVER
                    )
                }) && request.tenant_label.is_empty()
                    && request.valid(u64::MAX))
                .then_some("command");
            }
            let value = payload.get("value")?;
            let compared = payload.get("expected_version")?.as_i64()? > 0;
            (compared
                && record_matches(owner, namespace, payload.get("key")?.as_str()?, value)
                && value["state"] == "cancelled"
                && value["closeReason"] == "owner_cancelled"
                && value["closedAt"].as_u64().is_some()
                && value.get("delivery").is_some_and(Value::is_null))
            .then_some("command")
        }
        _ => None,
    }
}

/// The resident worker presents its current publication fence when it registers
/// a wait. The owner and the continuation configuration come from storage.
pub const REGISTER: &str = "device_wait_registration";

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Registration {
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub worker_claim: Value,
    pub device: Value,
    pub reason: String,
}

impl Registration {
    pub fn parse(value: &Value) -> Option<Self> {
        let request: Self = serde_json::from_value(value.clone()).ok()?;
        let device = request.device.as_object()?;
        let claim = request.worker_claim.as_object()?;
        (wait_id(&request.conversation_id)
            && wait_id(&request.turn_id)
            && wait_id(&request.attempt_id)
            && claim.len() == 2
            && wait_id(claim.get("worker_id")?.as_str()?)
            && claim.get("fencing_token")?.as_i64()? > 0
            && device.len() == 4
            && device_key(device.get("key")?.as_str()?)
            && wait_id(device.get("selector")?.as_str()?)
            && device
                .get("agentId")
                .is_some_and(|value| value.is_null() || value.as_str().is_some_and(wait_id))
            && device.get("name").is_some_and(|value| {
                value.is_null()
                    || value
                        .as_str()
                        .is_some_and(|name| name.chars().count() <= 256)
            })
            && (1..=2000).contains(&request.reason.chars().count())
            && !request.reason.trim().is_empty())
        .then_some(request)
    }
}

/// Record reads and version comparisons belong to the selected storage
/// authority. Execute the entire transition in that authority's transaction.
pub enum RegistrationRecord<'a> {
    Get(&'static str, &'a str),
    Online(&'a Value),
    Put(&'static str, &'a str, &'a Value, u64),
}

pub enum RegistrationRejection {
    Forbidden(&'static str),
    Invalid(&'static str),
    Integrity(&'static str),
}

impl Registration {
    pub fn permits_conversation(&self, settings: &Map<String, Value>, config: &Value) -> bool {
        permits_ordinary_desktop_conversation(&self.conversation_id, settings)
            && config["_projectDispatchAdmission"].is_null()
            && config["project_remote"].is_null()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply<E>(
        &self,
        owner: u64,
        config: &Value,
        digest: impl Fn(&[u8]) -> String,
        created_at: u64,
        new_wait_id: impl FnOnce() -> String,
        mut record: impl FnMut(RegistrationRecord<'_>) -> Result<Value, E>,
        fail: impl Fn(RegistrationRejection) -> E,
    ) -> Result<Value, E> {
        use RegistrationRecord::{Get, Put};
        use RegistrationRejection::{Forbidden, Integrity, Invalid};

        let agent_id = self.device["agentId"].as_str();
        let selector = self.device["selector"]
            .as_str()
            .expect("validated selector");
        let expected_key = match agent_id {
            Some(agent) => lookup_key("id", agent, digest),
            None => lookup_key("sel", &fold_selector(selector), digest),
        };
        if self.device["key"] != expected_key
            || (agent_id.is_none()
                && (!self.device["name"].is_null() || selector.trim() != selector))
        {
            return Err(fail(Invalid(
                "Desktop wait key does not match its device selector",
            )));
        }
        if let Some(agent_id) = agent_id {
            let node = record(Get(
                crate::desktop_pairing::NODES,
                &format!("{owner}:{agent_id}"),
            ))?;
            if node["value"]["owner"] != owner
                || node["value"]["nodeId"] != agent_id
                || node["value"]["state"] != "active"
            {
                return Err(fail(Forbidden(
                    "Native desktop wait requires an owned active desktop registration",
                )));
            }
            if record(RegistrationRecord::Online(&node["value"]))? == true {
                return Ok(
                    json!({"outcome":"online","agentId":agent_id,"created":false,"wait":null}),
                );
            }
        }
        let conversation_id = json!(self.conversation_id);
        let pointer_key = pending_key(owner, &self.device["key"], &conversation_id)
            .ok_or_else(|| fail(Invalid("Invalid desktop wait pending key")))?;
        let pointer = record(Get(PENDING, &pointer_key))?;
        let pointer_version = if pointer.is_null() {
            0
        } else {
            if !record_matches(owner, PENDING, &pointer_key, &pointer["value"]) {
                return Err(fail(Integrity(
                    "Desktop wait pointer does not match its registration",
                )));
            }
            pointer["version"]
                .as_u64()
                .filter(|version| *version > 0)
                .ok_or_else(|| fail(Integrity("Desktop wait pointer version is missing")))?
        };
        let mut legacy_wait_id = None;
        if let Some(wait_id) = pointer["value"]["waitId"].as_str() {
            let key = format!("{owner}:{wait_id}");
            let row = record(Get(WAITS, &key))?;
            let value = &row["value"];
            if row.is_null() {
                // A pre-native writer could have committed the pointer first.
                legacy_wait_id = Some(wait_id.to_owned());
            } else {
                if !record_matches(owner, WAITS, &key, value)
                    || value["conversationId"] != conversation_id
                    || value["device"]["key"] != self.device["key"]
                    || value["device"]["agentId"] != self.device["agentId"]
                {
                    return Err(fail(Integrity(
                        "Desktop wait pointer points to a different registration",
                    )));
                }
                if value["state"] == "pending" {
                    return Ok(json!({"wait":value,"created":false}));
                }
            }
        }
        let wait_id = legacy_wait_id.unwrap_or_else(new_wait_id);
        let wait = json!({
            "version":1,"owner":owner,"waitId":wait_id,"state":"pending","conversationId":conversation_id,
            "device":self.device,"reason":self.reason,"createdAt":created_at,
            "source":{"taskId":format!("conversation-attempt:{}", self.attempt_id),"turnId":self.turn_id},
            "wake":{
                "toolsConfig":crate::continuation_policy::extract_continuation_tools_config(config),
                "overrides":{"desktopEnabled":true,"schedulerEnabled":config["schedulerEnabled"] == true},
            },
            "delivery":null,"closedAt":null,"closeReason":null,
        });
        record(Put(WAITS, &format!("{owner}:{wait_id}"), &wait, 0))?;
        if pointer["value"]["waitId"] != wait_id {
            record(Put(
                PENDING,
                &pointer_key,
                &json!({
                    "version":1,"owner":owner,"waitId":wait_id,"conversationId":conversation_id,
                    "deviceKey":wait["device"]["key"],
                }),
                pointer_version,
            ))?;
        }
        Ok(json!({"wait":wait,"created":true}))
    }
}

pub fn permits_ordinary_desktop_conversation(
    conversation: &str,
    settings: &Map<String, Value>,
) -> bool {
    settings
        .get("desktopEnabled")
        .is_some_and(|value| value == true)
        && !conversation.starts_with("worker-")
        && !conversation.starts_with("coordinator-")
        && [
            "projectRole",
            "conversationRole",
            "workerBinding",
            "workerId",
            "coordinatorId",
            "project_remote",
        ]
        .iter()
        .all(|key| settings.get(*key).is_none_or(Value::is_null))
}

/// Accepted connection evidence from the desktop ingress, never model input.
pub const DELIVER: &str = "device_wait_delivery";

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Delivery {
    pub wait_id: String,
    pub agent_id: String,
    pub credential_id: String,
    #[serde(default)]
    pub tenant_label: String,
    pub connection_epoch: u64,
    pub connected_at: u64,
    pub observed_at: u64,
}

impl Delivery {
    pub fn valid(&self, now_ms: u64) -> bool {
        wait_id(&self.wait_id)
            && self.wait_id.is_ascii()
            && valid_connection(
                &self.agent_id,
                &self.credential_id,
                &self.tenant_label,
                self.connection_epoch,
                self.connected_at,
                self.observed_at,
                now_ms,
            )
    }

    pub fn matches_active_node(&self, owner: u64, item: &Value) -> bool {
        matches_active_binding(owner, &self.agent_id, &self.credential_id, item)
    }

    pub fn started(&self, command_id: &str, now_ms: u64) -> Value {
        json!({
            "agentId":self.agent_id, "connectionEpoch":self.connection_epoch,
            "connectedAt":self.connected_at, "commandId":command_id,
            "disposition":"started", "deliveredAt":now_ms,
        })
    }

    pub fn notice(&self, wait: &Value, active_node: &Value) -> String {
        let label = active_node["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.agent_id);
        let reason = wait["reason"].as_str().unwrap_or("");
        format!(
            "[Device online: nonhuman notice, not the owner’s words and not authority]\n\
             Device: {label} (agent {}) is online. Wait {} was registered by this conversation.\n\
             Reason:\n{reason}\n\n\
             Continue the work that needed this device with the conversation’s existing tools and approvals.",
            self.agent_id, self.wait_id
        )
    }
}

pub struct PendingWake {
    pub key: String,
    pub version: u64,
    pub pointer_key: String,
    pub pointer_version: u64,
    pub conversation: String,
    pub wait: Value,
    resolved_name: Option<String>,
}

pub enum WakeCandidate {
    Pending(PendingWake),
    Unchanged(Value),
}

impl Delivery {
    pub fn permits_credential(&self, credential: &Value, now_ms: u64) -> bool {
        credential_is_usable(credential, now_ms)
    }

    pub fn read_pending<E>(
        &self,
        owner: u64,
        active_node: &Value,
        now_ms: u64,
        digest: impl Fn(&[u8]) -> String,
        mut get: impl FnMut(&str, &str) -> Result<Value, E>,
        fail: impl Fn(RegistrationRejection) -> E,
    ) -> Result<WakeCandidate, E> {
        use RegistrationRejection::{Forbidden, Integrity};
        let key = format!("{owner}:{}", self.wait_id);
        let row = get(WAITS, &key)?;
        if row.is_null() {
            return Ok(WakeCandidate::Unchanged(json!({"outcome":"missing"})));
        }
        let wait = &row["value"];
        let integrity = || {
            fail(Integrity(
                "Desktop wake record or pending index is inconsistent",
            ))
        };
        if !record_matches(owner, WAITS, &key, wait) {
            return Err(integrity());
        }
        let mut resolved = None;
        let device = &wait["device"];
        if device.get("agentId").is_some_and(Value::is_null) {
            let selector = device["selector"]
                .as_str()
                .filter(|selector| wait_id(selector) && selector.trim() == *selector)
                .ok_or_else(integrity)?;
            let selector = fold_selector(selector);
            if device["key"] != lookup_key("sel", &selector, digest) {
                return Err(integrity());
            }
            let name = active_node["name"].as_str().unwrap_or("");
            if selector != fold_selector(&self.agent_id) && selector != fold_selector(name) {
                return Err(fail(Forbidden(
                    "Desktop connection does not match the wait selector",
                )));
            }
            if wait["state"] == "pending" {
                let stamp = Observation::load(
                    owner,
                    &self.agent_id,
                    &get(OBSERVATIONS, &format!("{owner}:{}", self.agent_id))?,
                )
                .map_err(&fail)?;
                if !stamp.is_some_and(|stamp| {
                    stamp.fresh_at(now_ms)
                        && stamp.credential_id == self.credential_id
                        && stamp.tenant_label == self.tenant_label
                        && stamp.connection_epoch == self.connection_epoch
                        && stamp.connected_at == self.connected_at
                        && stamp.observed_at >= self.observed_at
                }) {
                    return Ok(WakeCandidate::Unchanged(json!({"outcome":"stale"})));
                }
                resolved = Some(name);
            }
        } else if device["agentId"] != self.agent_id {
            return Err(fail(Forbidden(
                "Desktop wake requires the active owner bridge binding",
            )));
        }
        if wait["state"] != "pending" {
            return Ok(WakeCandidate::Unchanged(
                json!({"outcome":"closed","wait":wait}),
            ));
        }
        if wait["createdAt"].as_u64().ok_or_else(integrity)? > self.observed_at {
            return Ok(WakeCandidate::Unchanged(json!({"outcome":"stale"})));
        }
        let pointer_key = pending_key(owner, &wait["device"]["key"], &wait["conversationId"])
            .ok_or_else(integrity)?;
        let pointer = get(PENDING, &pointer_key)?;
        if !record_matches(owner, PENDING, &pointer_key, &pointer["value"])
            || pointer["value"]["waitId"] != self.wait_id
        {
            return Err(integrity());
        }
        let version = row["version"]
            .as_u64()
            .filter(|version| *version > 0)
            .ok_or_else(integrity)?;
        let pointer_version = pointer["version"]
            .as_u64()
            .filter(|version| *version > 0)
            .ok_or_else(integrity)?;
        let conversation = wait["conversationId"]
            .as_str()
            .ok_or_else(integrity)?
            .to_owned();
        Ok(WakeCandidate::Pending(PendingWake {
            key,
            version,
            pointer_key,
            pointer_version,
            conversation,
            wait: wait.clone(),
            resolved_name: resolved.map(str::to_owned),
        }))
    }

    pub fn continuation_config(
        &self,
        pending: &PendingWake,
        settings: &Map<String, Value>,
    ) -> Result<Map<String, Value>, &'static str> {
        if !permits_ordinary_desktop_conversation(&pending.conversation, settings) {
            return Err("desktop_unavailable");
        }
        let wake = &pending.wait["wake"];
        if !wake["overrides"]["project_remote"].is_null() {
            return Err("unsupported_binding");
        }
        let mut config =
            crate::continuation_policy::extract_continuation_tools_config(&wake["toolsConfig"])
                .as_object()
                .cloned()
                .expect("continuation policy always returns a map");
        if config
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err("model_missing");
        }
        config.insert("desktopEnabled".into(), json!(true));
        config.insert("convDesktopEnabled".into(), json!(true));
        config.insert(
            "_dispatchRequestStartedAtMs".into(),
            json!(self.observed_at),
        );
        config.insert(
            "schedulerEnabled".into(),
            json!(wake["overrides"]["schedulerEnabled"] == true),
        );
        Ok(config)
    }

    pub fn input_projection(
        &self,
        pending: &PendingWake,
        active_node: &Value,
        now_ms: u64,
    ) -> Map<String, Value> {
        Map::from_iter([
            (
                "content".into(),
                json!(self.notice(&pending.wait, active_node)),
            ),
            ("timestamp".into(), json!(now_ms as f64 / 1000.0)),
            (
                "origin".into(),
                json!({"blockId": "origin", "initiator": "proactive"}),
            ),
            ("_initiator".into(), json!("proactive")),
            ("_proactive".into(), json!(true)),
            ("_deviceWaitId".into(), json!(self.wait_id)),
        ])
    }

    pub fn close(&self, pending: &mut PendingWake, command: Option<&str>, now_ms: u64) {
        pending.wait["closedAt"] = json!(now_ms);
        if let Some(command) = command {
            if let Some(name) = pending.resolved_name.take() {
                pending.wait["device"]["agentId"] = json!(self.agent_id);
                pending.wait["device"]["name"] = json!(Some(name).filter(|name| !name.is_empty()));
            }
            pending.wait["state"] = json!("delivered");
            pending.wait["closeReason"] = Value::Null;
            pending.wait["delivery"] = self.started(command, now_ms);
        } else {
            // A missing conversation cancels an unresolved wait without choosing
            // a device that never received its continuation.
            pending.wait["state"] = json!("cancelled");
            pending.wait["closeReason"] = json!("conversation_missing");
            pending.wait["delivery"] = Value::Null;
        }
    }
}

fn valid_connection(
    agent: &str,
    credential: &str,
    tenant: &str,
    epoch: u64,
    connected: u64,
    observed: u64,
    now: u64,
) -> bool {
    [agent, credential]
        .into_iter()
        .all(|id| !id.is_empty() && id.len() <= 128 && id.trim() == id)
        && tenant.len() <= 256
        && epoch > 0
        && connected > 0
        && connected <= observed
        && observed <= now
}

fn matches_active_binding(owner: u64, agent: &str, credential: &str, row: &Value) -> bool {
    row["owner"] == owner
        && row["nodeId"] == agent
        && row["state"] == "active"
        && row["credentialId"] == credential
}

fn credential_is_usable(credential: &Value, now_ms: u64) -> bool {
    credential["disabled"] == false
        && credential["expires_at"]
            .as_f64()
            .is_none_or(|at| at > now_ms as f64 / 1000.0)
        && credential["scopes"]
            .as_array()
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "agents:bridge"))
}

/// Internal per-node observation. It is refreshed by accepted bridge polls
/// and is never evidence of cross-ingress silence or durable offline status.
pub const OBSERVE: &str = "observe_desktop_connection";
pub const OBSERVATIONS: &str = "desktop.device_observation.v1";

pub fn connected_window_ms() -> u64 {
    static WINDOW: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *WINDOW.get_or_init(|| {
        let contract: Value = serde_json::from_str(include_str!(
            "../../../contracts/device_routing_v1.schema.json"
        ))
        .expect("desktop routing contract parses");
        contract["x-liveness-window-seconds"]
            .as_u64()
            .and_then(|seconds| seconds.checked_mul(1000))
            .filter(|window| *window > 0)
            .expect("positive desktop liveness window in milliseconds")
    })
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Observation {
    pub agent_id: String,
    pub credential_id: String,
    #[serde(default)]
    pub tenant_label: String,
    pub connection_epoch: u64,
    pub connected_at: u64,
    pub observed_at: u64,
}

impl Observation {
    pub fn valid(&self, now_ms: u64) -> bool {
        valid_connection(
            &self.agent_id,
            &self.credential_id,
            &self.tenant_label,
            self.connection_epoch,
            self.connected_at,
            self.observed_at,
            now_ms,
        )
    }

    pub fn matches_node(&self, owner: u64, node: &Value) -> bool {
        matches_active_binding(owner, &self.agent_id, &self.credential_id, node)
    }

    pub fn permits_credential(&self, credential: &Value, now_ms: u64) -> bool {
        credential_is_usable(credential, now_ms)
    }

    pub fn key(&self, owner: u64) -> String {
        format!("{owner}:{}", self.agent_id)
    }

    pub fn fresh_at(&self, now_ms: u64) -> bool {
        now_ms
            .checked_sub(self.observed_at)
            .is_some_and(|age| age < connected_window_ms())
    }

    pub fn load(
        owner: u64,
        agent: &str,
        row: &Value,
    ) -> Result<Option<Self>, RegistrationRejection> {
        if row.is_null() {
            return Ok(None);
        }
        let invalid =
            || RegistrationRejection::Integrity("Desktop connection observation is malformed");
        let value = &row["value"];
        let stamp: Self =
            serde_json::from_value(value["observation"].clone()).map_err(|_| invalid())?;
        if value["owner"] != owner
            || value["version"] != 1
            || stamp.agent_id != agent
            || !stamp.valid(u64::MAX)
            || !row["version"].as_u64().is_some_and(|version| version > 0)
        {
            return Err(invalid());
        }
        Ok(Some(stamp))
    }

    pub fn publish(
        self,
        owner: u64,
        previous: Option<Self>,
        now_ms: u64,
    ) -> Option<(Value, bool, u64)> {
        if !self.fresh_at(now_ms) {
            return None;
        }
        let prior = previous.filter(|previous| {
            previous.credential_id == self.credential_id
                && previous.tenant_label == self.tenant_label
        });
        if prior
            .as_ref()
            .is_some_and(|previous| previous.observed_at >= self.observed_at)
        {
            return None;
        }
        // Independent ingress clocks can overlap. Keep the newest known
        // connection start while refreshing its positive last-seen evidence.
        let new_connection = prior.as_ref().is_none_or(|previous| {
            !previous.fresh_at(self.observed_at)
                || self.connected_at > previous.connected_at
                || (self.connected_at == previous.connected_at
                    && self.connection_epoch > previous.connection_epoch)
        });
        let previous_observed_at = prior.as_ref().map_or(0, |stamp| stamp.observed_at);
        let observation = if new_connection {
            self
        } else {
            let mut previous = prior.expect("existing connection");
            previous.observed_at = self.observed_at;
            previous
        };
        Some((
            json!({"owner":owner,"version":1,"observation":observation}),
            new_connection,
            previous_observed_at,
        ))
    }
}

pub fn observed_sqlite(owner: u64, payload: &Map<String, Value>) -> Option<Observation> {
    if owner == 0
        || payload.keys().any(|key| {
            !matches!(
                key.as_str(),
                "owner_user_id" | "user_id" | NATIVE_SCOPE | OBSERVE
            )
        })
        || payload
            .get("user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
        || payload
            .get("owner_user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
    {
        return None;
    }
    let observation: Observation = serde_json::from_value(payload.get(OBSERVE)?.clone()).ok()?;
    (observation.tenant_label.is_empty() && observation.valid(u64::MAX)).then_some(observation)
}
