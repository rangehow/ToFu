//! Inputs and ownership witnesses for one atomic desktop pairing redemption.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const RECORDS: &str = "desktop.pairing.v1";
pub const INDEX: &str = "desktop.pairing.index.v1";
pub const NODES: &str = "desktop.node.v1";
pub const DESKTOP_RECORD_LIST_LIMIT: i64 = 1000;
pub const NODE_CREDENTIALS: &str = "desktop.node.credential.v1";
pub const REDEEM: &str = "native_pairing_redemption";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Redemption {
    pub kind: String,
    pub digest: String,
    pub node_id: String,
    pub name: String,
    pub platform: String,
    pub node_kind: String,
    pub previous_node_id: Option<String>,
    pub credential_id: String,
    pub secret_hash: String,
    pub prefix: String,
}

pub fn node_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn pairing_key(owner: u64, key: &str) -> bool {
    key.strip_prefix(&format!("{owner}:pr-"))
        .is_some_and(|suffix| lower_hex(suffix, 32))
}

pub fn digest_key(key: &str) -> bool {
    key.split_once(':')
        .is_some_and(|(kind, digest)| matches!(kind, "code" | "link") && lower_hex(digest, 64))
}

impl Redemption {
    pub fn valid(&self) -> bool {
        matches!(self.kind.as_str(), "code" | "link")
            && lower_hex(&self.digest, 64)
            && node_id(&self.node_id)
            && self
                .previous_node_id
                .as_deref()
                .is_none_or(|previous| node_id(previous) && previous != self.node_id)
            && self.name.chars().count() <= 80
            && self.platform.chars().count() <= 40
            && matches!(self.node_kind.as_str(), "computer" | "server")
            && self
                .credential_id
                .strip_prefix("k_")
                .is_some_and(|id| lower_hex(id, 16))
            && lower_hex(&self.secret_hash, 64)
            && self.prefix.starts_with("tofu_live_")
            && self.prefix.len() <= 32
    }

    pub fn index_key(&self) -> String {
        format!("{}:{}", self.kind, self.digest)
    }

    pub fn indexed_pairing<'a>(&self, owner: u64, index: &'a Value) -> Option<&'a str> {
        let value = &index["value"];
        let key = value["pairingKey"].as_str()?;
        (value["version"] == 1 && pairing_key(owner, key)).then_some(key)
    }

    pub fn consume(&self, row: &Value, owner: u64, key: &str, now: f64) -> Option<Consumed> {
        let value = row["value"].as_object()?;
        let pairing_id = value.get("pairingId")?.as_str()?;
        let digest = value.get(if self.kind == "code" {
            "codeDigest"
        } else {
            "linkDigest"
        })?;
        let tenant = value.get("tenantId")?;
        let tenant = if tenant.is_null() {
            ""
        } else {
            tenant.as_str()?
        };
        let account = value.get("accountUserId")?.as_str()?;
        if value.get("version")?.as_u64() != Some(1)
            || value.get("owner")?.as_u64() != Some(owner)
            || format!("{owner}:{pairing_id}") != key
            || value.get("state")?.as_str() != Some("open")
            || value.get("expiresAt")?.as_f64()? <= now
            || digest.as_str() != Some(&self.digest)
        {
            return None;
        }
        let mut next = value.clone();
        next.insert("state".into(), json!("redeemed"));
        next.insert("redeemedBy".into(), json!(self.node_id));
        Some(Consumed {
            version: row["version"].as_u64()?,
            value: Value::Object(next),
            account: account.to_owned(),
            tenant: tenant.to_owned(),
        })
    }

    pub fn pending_node(
        &self,
        owner: u64,
        current: &Value,
        predecessor: &Value,
        fingerprint: &str,
        now: f64,
    ) -> Option<PendingNode> {
        let mut value = current["value"].clone();
        let current_credential = if current.is_null() {
            None
        } else {
            if value["owner"] != owner || value["nodeId"] != self.node_id {
                return None;
            }
            Some(value["credentialId"].as_str()?.to_owned())
        };
        let version = if current.is_null() {
            0
        } else {
            current["version"].as_u64()?
        };
        let pending = json!({
            "credentialId": self.credential_id, "fingerprint": fingerprint, "pairedAt": now,
            "name": self.name, "platform": self.platform, "kind": self.node_kind,
        });
        let superseded = if value["state"] == "active" {
            let superseded = value["replacement"]["credentialId"]
                .as_str()
                .map(str::to_owned);
            if superseded.is_some() && superseded == current_credential {
                return None;
            }
            value["replacement"] = pending;
            superseded
        } else {
            value = pending;
            value["version"] = json!(1);
            value["owner"] = json!(owner);
            value["nodeId"] = json!(self.node_id);
            value["state"] = json!("pending");
            value["origin"] = json!("pairing");
            value["confirmedAt"] = Value::Null;
            value["replacement"] = Value::Null;
            value["conflict"] = Value::Null;
            value["predecessor"] = Value::Null;
            if let Some(previous) = &self.previous_node_id {
                let predecessor = &predecessor["value"];
                if predecessor["owner"] == owner && predecessor["nodeId"] == *previous {
                    value["predecessor"] = json!(previous);
                    value["predecessorCredentialId"] = json!(predecessor["credentialId"].as_str()?);
                }
            }
            current_credential
        };
        Some(PendingNode {
            version,
            value,
            superseded,
        })
    }

    pub fn credential_name(&self) -> String {
        if self.name.is_empty() {
            "paired-agent".to_owned()
        } else {
            self.name.clone()
        }
    }

    pub fn metadata(&self) -> Value {
        json!({"origin": "desktop_pairing", "node_id": self.node_id})
    }
}

pub struct Consumed {
    pub version: u64,
    pub value: Value,
    pub account: String,
    pub tenant: String,
}

pub struct PendingNode {
    pub version: u64,
    pub value: Value,
    pub superseded: Option<String>,
}

/// Exact record operations exposed through the configured SQLite owner session.
pub fn sqlite_record(
    owner: u64,
    operation: &str,
    payload: &serde_json::Map<String, Value>,
) -> bool {
    let text = |field| payload.get(field).and_then(Value::as_str);
    let prefix = format!("{owner}:");
    let compared = payload.get("expected_version").is_some_and(Value::is_u64);
    if payload.get("tenant_id").is_some_and(|id| id != "")
        || payload
            .get("user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
    {
        return false;
    }
    match (text("namespace"), operation) {
        (Some(RECORDS), "record.put") if payload.contains_key(DETACH) => {
            payload
                .keys()
                .all(|key| matches!(key.as_str(), "namespace" | "user_id" | DETACH))
                && payload
                    .get(DETACH)
                    .is_some_and(|value| value["tenant"] == "")
        }
        (Some(RECORDS), "record.put") if payload.contains_key(REDEEM) => {
            payload
                .keys()
                .all(|key| matches!(key.as_str(), "namespace" | "user_id" | REDEEM))
                && payload.get(REDEEM).is_some_and(Value::is_object)
        }
        (Some(RECORDS), "record.list") => {
            text("prefix") == Some(prefix.as_str())
                && ["after_key", "before_key"].into_iter().all(|cursor| {
                    payload.get(cursor).is_none_or(|key| {
                        key.as_str()
                            .is_some_and(|key| key.is_empty() || pairing_key(owner, key))
                    })
                })
        }
        (Some(RECORDS), "record.get" | "record.put" | "record.delete") => {
            let keyed = text("key").is_some_and(|key| pairing_key(owner, key));
            keyed
                && match operation {
                    "record.put" => {
                        compared
                            && payload.get("value").is_some_and(|value| {
                                value["owner"] == owner
                                    && value["tenantId"].is_null()
                                    && value["pairingId"].as_str().is_some_and(|id| {
                                        text("key") == Some(format!("{owner}:{id}").as_str())
                                    })
                            })
                    }
                    "record.delete" => compared,
                    _ => true,
                }
        }
        (Some(INDEX), "record.get" | "record.put" | "record.delete") => {
            let keyed = text("key").is_some_and(digest_key);
            keyed
                && match operation {
                    "record.put" => {
                        compared
                            && payload.get("value").is_some_and(|value| {
                                value["pairingKey"]
                                    .as_str()
                                    .is_some_and(|key| pairing_key(owner, key))
                            })
                    }
                    "record.delete" => compared,
                    _ => true,
                }
        }
        (Some(NODES), "record.get" | "record.list") => {
            let owned_node = |key: &str| key.strip_prefix(&prefix).is_some_and(node_id);
            if operation == "record.get" {
                text("key").is_some_and(owned_node)
            } else {
                text("prefix") == Some(prefix.as_str())
                    && ["after_key", "before_key"].into_iter().all(|cursor| {
                        payload.get(cursor).is_none_or(|value| {
                            value
                                .as_str()
                                .is_some_and(|key| key.is_empty() || owned_node(key))
                        })
                    })
            }
        }
        _ => false,
    }
}

/// A fresh confirmation changes the existing pending incarnation in place.
pub fn sqlite_confirmation(owner: u64, payload: &serde_json::Map<String, Value>) -> Option<&Value> {
    let nodes = payload.get("nodes")?.as_array()?;
    let [node] = nodes.as_slice() else {
        return None;
    };
    let id = node.get("id")?.as_str()?;
    let credential = node.get("credential")?.as_str()?;
    let next = node.get("next")?;
    if payload.get("owner")?.as_u64() != Some(owner)
        || payload
            .get("user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
        || payload.get("tenant_id").is_some_and(|id| id != "")
        || payload.get("namespace")?.as_str() != Some("desktop.device_policy.v1")
        || payload.get("key")?.as_str() != Some(owner.to_string().as_str())
        || payload.get("value")?["owner"].as_u64() != Some(owner)
        || payload.get("check_only")?.as_bool() != Some(false)
        || payload.get("expected_version")?.as_u64().is_none()
        || !node_id(id)
        || credential.is_empty()
        || node["version"].as_u64().is_none_or(|version| version == 0)
        || node["active"].as_bool() != Some(false)
        || next["state"] != "active"
        || next["owner"] != owner
        || next["nodeId"] != id
        || next["credentialId"] != credential
        || next["origin"] != "pairing"
        || !next["predecessor"].is_null()
        || !next["replacement"].is_null()
        || !next["conflict"].is_null()
        || next["name"]
            .as_str()
            .is_none_or(|name| name.chars().count() > 80)
        || next["confirmedAt"].as_f64().is_none_or(|time| time <= 0.0)
    {
        return None;
    }
    Some(node)
}

/// Rename uses the same witnessed commit while preserving the policy version and node incarnation.
pub fn sqlite_rename(owner: u64, payload: &serde_json::Map<String, Value>) -> Option<&Value> {
    let [node] = payload.get("nodes")?.as_array()?.as_slice() else {
        return None;
    };
    let id = node.get("id")?.as_str()?;
    let credential = node.get("credential")?.as_str()?;
    let state = if node.get("active")?.as_bool()? {
        "active"
    } else {
        "pending"
    };
    let next = node.get("next")?;
    let name = next["name"].as_str()?;
    if payload.get("owner")?.as_u64() != Some(owner)
        || payload
            .get("user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
        || payload.get("tenant_id").is_some_and(|id| id != "")
        || payload.get("namespace")?.as_str() != Some(DEVICE_POLICY)
        || payload.get("key")?.as_str() != Some(owner.to_string().as_str())
        || payload.get("value")?["owner"].as_u64() != Some(owner)
        || payload.get("check_only")?.as_bool() != Some(true)
        || payload.get("expected_version")?.as_u64().is_none()
        || !node_id(id)
        || !valid_bridge_id(credential)
        || node["version"].as_u64().is_none_or(|version| version == 0)
        || next["state"] != state
        || next["owner"] != owner
        || next["nodeId"] != id
        || next["credentialId"] != credential
        || name.is_empty()
        || name.trim() != name
        || name.chars().count() > 80
    {
        return None;
    }
    Some(node)
}

/// Scope a Home ceiling write or replay to one active desktop incarnation.
pub fn sqlite_ceiling(owner: u64, payload: &serde_json::Map<String, Value>) -> Option<&str> {
    let [node] = payload.get("nodes")?.as_array()?.as_slice() else {
        return None;
    };
    let id = node["id"].as_str()?;
    let credential = node["credential"].as_str()?;
    let policy = payload.get("value")?;
    let tiers = policy["ceilings"][id].as_object()?;
    let check_only = payload.get("check_only")?.as_bool()?;
    if payload.get("owner")?.as_u64() != Some(owner)
        || payload
            .get("user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
        || payload.get("tenant_id").is_some_and(|id| id != "")
        || payload.get("namespace")?.as_str() != Some(DEVICE_POLICY)
        || payload.get("key")?.as_str() != Some(owner.to_string().as_str())
        || policy["owner"] != owner
        || policy["version"] != 1
        || payload.get("expected_version")?.as_u64().is_none()
        || !node_id(id)
        || !valid_bridge_id(credential)
        || node["version"].as_u64().is_none_or(|version| version == 0)
        || node["active"] != true
        || node.get("next").is_some()
        || (!check_only && policy["last_ceiling_write"] != id)
        || tiers.len() != CEILING_TIERS.len()
        || !CEILING_TIERS
            .iter()
            .all(|tier| tiers.get(*tier).is_some_and(Value::is_boolean))
    {
        return None;
    }
    Some(id)
}

/// A defaults update may carry active desktop witnesses. Clearing defaults
/// and the browser-only form need only the current policy revision.
pub fn sqlite_defaults(
    owner: u64,
    operation: &str,
    payload: &serde_json::Map<String, Value>,
) -> bool {
    let Some(policy) = payload.get("value") else {
        return false;
    };
    let Some(defaults) = policy["defaults"].as_object() else {
        return false;
    };
    if payload.get("namespace").and_then(Value::as_str) != Some(DEVICE_POLICY)
        || payload.get("key").and_then(Value::as_str) != Some(owner.to_string().as_str())
        || payload
            .get("user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
        || payload.get("tenant_id").is_some_and(|id| id != "")
        || payload
            .get("expected_version")
            .and_then(Value::as_u64)
            .is_none()
        || policy["owner"] != owner
        || policy["version"] != 1
        || defaults.len() != DEVICE_KINDS.len()
        || !DEVICE_KINDS.iter().all(|kind| {
            defaults.get(*kind).is_some_and(|target| {
                target.is_null()
                    || target
                        .as_str()
                        .is_some_and(|id| !id.is_empty() && id.chars().count() <= 256)
            })
        })
    {
        return false;
    }
    match operation {
        "record.put" => payload.keys().all(|key| {
            matches!(
                key.as_str(),
                "namespace" | "key" | "value" | "expected_version" | "user_id" | "tenant_id"
            )
        }),
        "record.device_policy_commit" => {
            payload.get("owner").and_then(Value::as_u64) == Some(owner)
                && payload.get("check_only").is_some_and(Value::is_boolean)
                && payload
                    .get("nodes")
                    .and_then(Value::as_array)
                    .is_some_and(|nodes| {
                        (1..=2).contains(&nodes.len())
                            && nodes.iter().all(|node| {
                                node["active"] == true
                                    && node.get("next").is_none()
                                    && node["id"].as_str().is_some_and(node_id)
                                    && node["credential"].as_str().is_some_and(valid_bridge_id)
                                    && node["version"].as_u64().is_some_and(|version| version > 0)
                            })
                    })
        }
        _ => false,
    }
}

pub fn renames_current_node(row: &Value, witness: &Value) -> bool {
    if row["version"] != witness["version"] {
        return false;
    }
    let Some(mut node) = row["value"].as_object().cloned() else {
        return false;
    };
    node.insert("name".into(), witness["next"]["name"].clone());
    witness["next"].as_object() == Some(&node)
}

pub fn confirms_current_node(row: &Value, witness: &Value) -> bool {
    let mut next = row["value"].clone();
    if next["state"] != "pending"
        || next["credentialId"] != witness["credential"]
        || row["version"] != witness["version"]
        || !next["replacement"].is_null()
    {
        return false;
    }
    if !next["predecessor"].is_null() {
        let Some(predecessor) = next["predecessor"].as_str() else {
            return false;
        };
        if !node_id(predecessor)
            || next["nodeId"] == predecessor
            || next["predecessorCredentialId"]
                .as_str()
                .is_none_or(str::is_empty)
        {
            return false;
        }
        next["predecessor"] = Value::Null;
        next.as_object_mut()
            .expect("checked pending node")
            .remove("predecessorCredentialId");
    }
    let expected = &witness["next"];
    for field in ["state", "name", "confirmedAt", "conflict"] {
        next[field] = expected[field].clone();
    }
    next == *expected
}

pub const REPLACE: &str = "native_desktop_replacement";
pub const DEVICE_POLICY: &str = "desktop.device_policy.v1";
pub const DEVICE_KINDS: [&str; 3] = ["computer", "server", "browser"];
pub const CEILING_TIERS: [&str; 5] = ["write", "exec", "gui", "egress", "codex_login"];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Replacement {
    pub node_id: String,
    pub node_version: u64,
    pub old_credential: String,
    pub pending_credential: String,
    pub tenant: String,
    pub name: Option<String>,
}

impl Replacement {
    pub fn valid(&self) -> bool {
        let credential_id = |id: &str| !id.is_empty() && id.chars().count() <= 128;
        node_id(&self.node_id)
            && self.node_version > 0
            && credential_id(&self.old_credential)
            && credential_id(&self.pending_credential)
            && self.old_credential != self.pending_credential
            && self.tenant.chars().count() <= 256
            && self
                .name
                .as_ref()
                .is_none_or(|name| !name.is_empty() && name.chars().count() <= 80)
    }

    pub fn activate(&self, owner: u64, row: &Value, now: f64) -> Option<Value> {
        let mut node = row["value"].clone();
        let pending = node["replacement"].as_object()?.clone();
        if row["version"] != self.node_version
            || node["owner"] != owner
            || node["nodeId"] != self.node_id
            || node["state"] != "active"
            || node["credentialId"] != self.old_credential
            || !node["predecessor"].is_null()
            || pending.get("credentialId")?.as_str()? != self.pending_credential
        {
            return None;
        }
        for field in [
            "credentialId",
            "fingerprint",
            "platform",
            "kind",
            "pairedAt",
        ] {
            node[field] = pending.get(field)?.clone();
        }
        if let Some(name) = self.name.as_deref().or_else(|| {
            pending
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
        }) {
            node["name"] = json!(name);
        }
        node["confirmedAt"] = json!(now);
        node["origin"] = json!("pairing");
        node["replacement"] = Value::Null;
        node["conflict"] = Value::Null;
        Some(node)
    }

    pub fn bound(&self, owner: u64, id: &str, row: &Value) -> bool {
        let binding = &row["value"];
        binding["version"] == 1
            && binding["owner"] == owner
            && binding["credentialId"] == id
            && binding["nodeId"] == self.node_id
    }

    pub fn usable_pending_credential(&self, value: &Value, now: f64) -> bool {
        value["id"] == self.pending_credential
            && value["scopes"] == json!(["agents:bridge"])
            && value["disabled"] == false
            && value["revoked_at"].is_null()
            && (value["expires_at"].is_null()
                || value["expires_at"]
                    .as_f64()
                    .is_some_and(|until| until > now))
            && value["metadata"]["origin"] == "desktop_pairing"
            && value["metadata"]["node_id"] == self.node_id
    }

    pub fn next_policy(&self, owner: u64, row: &Value) -> Option<(u64, Value)> {
        let (version, mut policy) = if row.is_null() {
            let defaults = DEVICE_KINDS
                .into_iter()
                .map(|kind| (kind.to_owned(), Value::Null))
                .collect();
            (
                0,
                json!({"version":1, "owner":owner, "ceilings":{}, "defaults":Value::Object(defaults)}),
            )
        } else {
            (row["version"].as_u64()?, row["value"].clone())
        };
        if policy["version"] != 1
            || policy["owner"] != owner
            || !policy["ceilings"].is_object()
            || !policy["defaults"].is_object()
        {
            return None;
        }
        reset_node_policy(policy.as_object_mut()?, &self.node_id);
        Some((version, policy))
    }
}

pub fn reset_node_policy(policy: &mut serde_json::Map<String, Value>, node_id: &str) {
    if let Some(ceilings) = policy.get_mut("ceilings").and_then(Value::as_object_mut) {
        ceilings.remove(node_id);
    }
    if let Some(defaults) = policy.get_mut("defaults").and_then(Value::as_object_mut) {
        for target in defaults.values_mut() {
            if target.as_str() == Some(node_id) {
                *target = Value::Null;
            }
        }
    }
    policy.remove("last_ceiling_write");
}

pub fn sqlite_replacement(payload: &serde_json::Map<String, Value>, owner: u64) -> bool {
    payload.get("namespace").and_then(Value::as_str) == Some(RECORDS)
        && payload
            .get("user_id")
            .is_none_or(|id| id.as_u64() == Some(owner))
        && payload
            .keys()
            .all(|key| matches!(key.as_str(), "namespace" | "user_id" | REPLACE))
        && payload
            .get(REPLACE)
            .is_some_and(|value| value["tenant"] == "")
}

pub const DETACH: &str = "native_desktop_token_detach";

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct TokenDetach {
    pub credential_id: String,
    pub tenant: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removal: Option<NodeRemovalWitness>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeRemovalWitness {
    pub node_id: String,
    pub version: u64,
    #[serde(default, skip_serializing_if = "NodeCredentialSlot::is_primary")]
    pub slot: NodeCredentialSlot,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeCredentialSlot {
    #[default]
    Primary,
    Replacement,
}

impl NodeCredentialSlot {
    fn is_primary(&self) -> bool {
        matches!(self, Self::Primary)
    }

    pub fn credential(self, node: &serde_json::Map<String, Value>) -> Option<&str> {
        match self {
            Self::Primary => node.get("credentialId").and_then(Value::as_str),
            Self::Replacement => node
                .get("replacement")
                .and_then(|pending| pending["credentialId"].as_str()),
        }
    }
}

pub enum DetachOperation<'a> {
    Credential(&'a str),
    Revoke(&'a str),
    Record(&'a str, &'a str),
    Put(&'a str, &'a str, &'a Value, u64),
    Delete(&'a str, &'a str, u64),
}

impl TokenDetach {
    pub fn valid(&self) -> bool {
        valid_bridge_id(&self.credential_id)
            && self.tenant.len() <= 256
            && self
                .removal
                .as_ref()
                .is_none_or(|witness| node_id(&witness.node_id) && witness.version > 0)
    }

    /// Runs within one owner-scoped storage transaction.
    pub fn apply<E>(
        &self,
        owner: u64,
        mut run: impl FnMut(DetachOperation<'_>) -> Result<Value, E>,
        conflict: impl Fn() -> E,
    ) -> Result<Value, E> {
        use DetachOperation::*;
        let id = self.credential_id.as_str();
        if !bridge_credential(&run(Credential(id))?) {
            return Ok(json!({"revoked":false, "revoked_credentials":[]}));
        }
        let index_key = format!("{owner}:{id}");
        let binding = run(Record(NODE_CREDENTIALS, &index_key))?;
        let indexed = if binding.is_null() {
            None
        } else {
            let node = binding["value"]["nodeId"]
                .as_str()
                .filter(|id| node_id(id))
                .ok_or_else(&conflict)?;
            let version = binding_version(&binding, owner, id, node).ok_or_else(&conflict)?;
            Some((node, version))
        };
        let mut detached = vec![];
        let node_record = if let Some(witness) = &self.removal {
            if indexed.is_some_and(|(node, _)| node != witness.node_id) {
                return Err(conflict());
            }
            let key = format!("{owner}:{}", witness.node_id);
            let row = run(Record(NODES, &key))?;
            let node = row["value"].as_object().ok_or_else(&conflict)?;
            if row["version"] != witness.version
                || node.get("nodeId").and_then(Value::as_str) != Some(witness.node_id.as_str())
                || node.get("owner").and_then(Value::as_u64) != Some(owner)
                || witness.slot.credential(node) != Some(id)
                || (matches!(witness.slot, NodeCredentialSlot::Replacement)
                    && (node.get("state").and_then(Value::as_str) != Some("active")
                        || NodeCredentialSlot::Primary.credential(node) == Some(id)))
            {
                return Err(conflict());
            }
            Some((witness.node_id.as_str(), key, row))
        } else if let Some((node_id, _)) = indexed {
            let key = format!("{owner}:{node_id}");
            let row = run(Record(NODES, &key))?;
            Some((node_id, key, row))
        } else {
            None
        };
        let credential_revoked = run(Revoke(id))?["revoked"] == true;
        if let Some((node_id, node_key, row)) = node_record {
            if !row.is_null() {
                let mut node = row["value"].clone();
                let version = row["version"].as_u64().ok_or_else(&conflict)?;
                if node["owner"] != owner || node["nodeId"] != node_id {
                    return Err(conflict());
                }
                if node["credentialId"] == id {
                    if !node["replacement"].is_null() {
                        let pending = node["replacement"]["credentialId"]
                            .as_str()
                            .filter(|pending| valid_bridge_id(pending) && *pending != id)
                            .ok_or_else(&conflict)?;
                        let key = format!("{owner}:{pending}");
                        let binding = run(Record(NODE_CREDENTIALS, &key))?;
                        let version = binding_version(&binding, owner, pending, node_id)
                            .ok_or_else(&conflict)?;
                        if !bridge_credential(&run(Credential(pending))?) {
                            return Err(conflict());
                        }
                        run(Revoke(pending))?;
                        if run(Delete(NODE_CREDENTIALS, &key, version))?["deleted"] != true {
                            return Err(conflict());
                        }
                        detached.push(pending.to_owned());
                    }
                    let policy_key = owner.to_string();
                    let row = run(Record(DEVICE_POLICY, &policy_key))?;
                    if !row.is_null() {
                        let policy_version = row["version"].as_u64().ok_or_else(&conflict)?;
                        let mut policy = row["value"].clone();
                        if policy["version"] != 1
                            || policy["owner"] != owner
                            || !policy["ceilings"].is_object()
                            || !policy["defaults"].is_object()
                        {
                            return Err(conflict());
                        }
                        reset_node_policy(policy.as_object_mut().ok_or_else(&conflict)?, node_id);
                        if policy != row["value"] {
                            run(Put(DEVICE_POLICY, &policy_key, &policy, policy_version))?;
                        }
                    }
                    if run(Delete(NODES, &node_key, version))?["deleted"] != true {
                        return Err(conflict());
                    }
                } else if node["replacement"]["credentialId"] == id {
                    node["replacement"] = Value::Null;
                    run(Put(NODES, &node_key, &node, version))?;
                }
            }
        }
        if let Some((_, index_version)) = indexed {
            if run(Delete(NODE_CREDENTIALS, &index_key, index_version))?["deleted"] != true {
                return Err(conflict());
            }
        }
        let revoked = credential_revoked || indexed.is_some() || self.removal.is_some();
        if revoked {
            detached.push(id.to_owned());
        }
        Ok(json!({"revoked":revoked, "revoked_credentials":detached}))
    }
}

fn valid_bridge_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.trim() == id
}

fn bridge_credential(row: &Value) -> bool {
    row["scopes"]
        .as_array()
        .is_some_and(|scopes| scopes.iter().any(|scope| scope == "agents:bridge"))
}

pub fn binding_version(row: &Value, owner: u64, id: &str, node: &str) -> Option<u64> {
    let binding = &row["value"];
    (binding["version"] == 1
        && binding["owner"] == owner
        && binding["credentialId"] == id
        && binding["nodeId"] == node)
        .then(|| row["version"].as_u64())
        .flatten()
}
