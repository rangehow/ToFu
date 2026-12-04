//! Owner-scoped storage records behind the public desktop wait endpoints.

use serde_json::{Map, Value};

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
        "record.list"
            if payload.get("prefix")?.as_str() == Some(format!("{owner}:").as_str())
                && payload
                    .get("include_value")
                    .is_none_or(|value| value == true)
                && ["after_key", "before_key"].iter().all(|field| {
                    payload.get(*field).is_none_or(|value| {
                        value
                            .as_str()
                            .is_some_and(|key| key.is_empty() || owned_key(owner, namespace, key))
                    })
                }) =>
        {
            Some("query")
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

#[derive(Debug, serde::Deserialize)]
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
