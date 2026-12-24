//! Embedded channel contracts (`channels_v1` and `channel_protocol_v1`) and protocol helpers.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::error::RpcError;

#[derive(Debug, Default, Clone)]
pub struct DynamicOverrides {
    pub channels: Vec<String>,
    pub bot_channels: Vec<String>,
    pub kinds: HashMap<String, Vec<String>>,
    pub traits: Map<String, Value>,
}

thread_local! {
    static OVERRIDES: RefCell<Option<DynamicOverrides>> = const { RefCell::new(None) };
}

pub fn with_overrides<T>(raw: Option<&Value>, f: impl FnOnce() -> T) -> T {
    let parsed = raw.and_then(Value::as_object).map(|obj| {
        let str_list = |k: &str| -> Vec<String> {
            obj.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut kinds = HashMap::new();
        if let Some(kobj) = obj.get("kinds").and_then(Value::as_object) {
            for (ch, vals) in kobj {
                if let Some(arr) = vals.as_array() {
                    kinds.insert(
                        ch.clone(),
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect(),
                    );
                }
            }
        }
        let traits = obj
            .get("traits")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        DynamicOverrides {
            channels: str_list("channels"),
            bot_channels: str_list("bot_channels"),
            kinds,
            traits,
        }
    });

    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            OVERRIDES.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
    OVERRIDES.with(|cell| {
        *cell.borrow_mut() = parsed;
    });
    let _guard = Reset;
    f()
}

pub fn with_current_overrides<T>(f: impl FnOnce(Option<&DynamicOverrides>) -> T) -> T {
    OVERRIDES.with(|cell| f(cell.borrow().as_ref()))
}

const CHANNELS_CONTRACT_RAW: &str = include_str!("../../../../contracts/channels_v1.schema.json");
const PROTOCOL_CONTRACT_RAW: &str =
    include_str!("../../../../contracts/channel_protocol_v1.schema.json");

static CHANNELS_CONTRACT: OnceLock<Value> = OnceLock::new();
static PROTOCOL_CONTRACT: OnceLock<Value> = OnceLock::new();

pub fn channels_contract() -> &'static Value {
    CHANNELS_CONTRACT
        .get_or_init(|| serde_json::from_str(CHANNELS_CONTRACT_RAW).expect("valid channels_v1"))
}

pub fn protocol_contract() -> &'static Value {
    PROTOCOL_CONTRACT.get_or_init(|| {
        serde_json::from_str(PROTOCOL_CONTRACT_RAW).expect("valid channel_protocol_v1")
    })
}

pub fn protocol_table(name: &str) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(obj) = protocol_contract().get(name).and_then(Value::as_object) {
        for (k, v) in obj {
            if k != "description" {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

pub fn protocol_error_code(name: &str) -> i64 {
    protocol_contract()
        .get("x-errors")
        .and_then(|v| v.get(name))
        .and_then(Value::as_i64)
        .unwrap_or(-32602)
}

pub fn supported_versions() -> Vec<i64> {
    let mut versions: Vec<i64> = protocol_contract()
        .get("x-protocol")
        .and_then(|v| v.get("supportedVersions"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    versions.sort_unstable_by(|a, b| b.cmp(a));
    versions
}

pub fn negotiate_version(spoken: &[i64], offered: &[i64]) -> Result<i64, RpcError> {
    let spoken_set: BTreeSet<i64> = spoken.iter().copied().collect();
    let offered_set: BTreeSet<i64> = offered.iter().copied().collect();
    let common: Vec<i64> = spoken_set.intersection(&offered_set).copied().collect();
    if let Some(&max_v) = common.iter().max() {
        return Ok(max_v);
    }
    let mut supported: Vec<i64> = offered_set.into_iter().collect();
    supported.sort_unstable_by(|a, b| b.cmp(a));
    Err(RpcError::protocol(
        protocol_error_code("unsupportedProtocolVersion"),
        "No common channel protocol version",
        Some(json!({ "supported": supported })),
    ))
}

pub fn health_entry(code: &str) -> Result<Value, RpcError> {
    let codes = protocol_table("x-healthCodes");
    codes
        .get(code)
        .cloned()
        .ok_or_else(|| RpcError::key(format!("'{code}'")))
}

fn json_pointer<'a>(doc: &'a Value, pointer: &str) -> Result<&'a Value, RpcError> {
    let mut cur = doc;
    let trimmed = pointer.trim_start_matches('/');
    if trimmed.is_empty() {
        return Ok(cur);
    }
    for part in trimmed.split('/') {
        let decoded = part.replace("~1", "/").replace("~0", "~");
        cur = cur
            .get(&decoded)
            .ok_or_else(|| RpcError::key(format!("'{decoded}'")))?;
    }
    Ok(cur)
}

fn attachment_facts(name: &str) -> Result<Value, RpcError> {
    let facts = channels_contract()
        .get(name)
        .ok_or_else(|| RpcError::key(format!("'{name}'")))?;
    let size_below = facts
        .get("sizeBelowBytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let types = facts
        .get("types")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::key("'types'"))?;

    // Sort suffixes lexicographically to match Python `sorted(facts['types'].items())`.
    let mut entries: Vec<(&String, &Value)> = types.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    let mut by_kind: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut kind_order: Vec<String> = Vec::new();
    for (suffix, spec) in entries {
        if let Some(arr) = spec.as_array() {
            if let Some(kind) = arr.first().and_then(Value::as_str) {
                if !by_kind.contains_key(kind) {
                    kind_order.push(kind.to_string());
                }
                by_kind
                    .entry(kind.to_string())
                    .or_default()
                    .push(suffix.clone());
            }
        }
    }

    let mut out = Map::new();
    for kind in kind_order {
        let suffixes = by_kind.remove(&kind).unwrap_or_default();
        out.insert(
            kind,
            json!({
                "suffixes": suffixes,
                "sizeBelowBytes": size_below,
            }),
        );
    }
    Ok(Value::Object(out))
}

fn resolve_value(val: &Value) -> Result<Value, RpcError> {
    match val {
        Value::Object(map) => {
            if map.len() == 1 {
                if let Some(ptr) = map.get("$fact").and_then(Value::as_str) {
                    return Ok(json_pointer(channels_contract(), ptr)?.clone());
                }
                if let Some(name) = map.get("$attachmentFacts").and_then(Value::as_str) {
                    return attachment_facts(name);
                }
            }
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k.clone(), resolve_value(v)?);
            }
            Ok(Value::Object(out))
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(resolve_value(item)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

pub fn adapter_descriptor_raw(channel: &str) -> Result<Value, RpcError> {
    let adapters = protocol_table("x-adapters");
    let raw = adapters.get(channel).ok_or_else(|| {
        RpcError::key(format!(
            "no in-repository adapter descriptor for '{channel}'"
        ))
    })?;
    resolve_value(raw)
}

pub fn adapter_channels() -> Vec<String> {
    protocol_table("x-adapters").keys().cloned().collect()
}

pub fn adapter_attachment_ack(channel: &str, part_kind: &str) -> bool {
    let Ok(desc) = adapter_descriptor_raw(channel) else {
        return false;
    };
    let Some(identities) = desc.get("identities").and_then(Value::as_object) else {
        return false;
    };
    identities.values().any(|identity| {
        identity
            .get("attachments")
            .and_then(|a| a.get(part_kind))
            .and_then(|p| p.get("confirmation"))
            .and_then(Value::as_str)
            == Some("ack")
    })
}

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.contract.negotiate_version" => {
            let spoken: Vec<i64> = payload
                .get("spoken")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value("spoken must be an array"))?
                .iter()
                .filter_map(Value::as_i64)
                .collect();
            let offered: Vec<i64> = match payload.get("offered") {
                Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_i64).collect(),
                _ => supported_versions(),
            };
            Ok(json!({ "version": negotiate_version(&spoken, &offered)? }))
        }
        "channels.contract.health_entry" => {
            let code = payload
                .get("code")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value("code must be a string"))?;
            Ok(json!({ "entry": health_entry(code)? }))
        }
        "channels.contract.adapter_descriptor" => {
            let channel = payload
                .get("channel")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value("channel must be a string"))?;
            Ok(json!({ "descriptor": adapter_descriptor_raw(channel)? }))
        }
        "channels.contract.adapter_channels" => Ok(json!({ "channels": adapter_channels() })),
        _ => Err(RpcError::unknown_op(op)),
    }
}
