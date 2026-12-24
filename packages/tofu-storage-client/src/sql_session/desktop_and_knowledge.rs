use serde_json::{Map, Value};

use crate::session::WireResponse;

use super::connector::SqlSession;
use super::refusal;

pub(super) const MYDAY_GOAL_NAMESPACE: &str = "myday.goal.v1";

pub(super) fn myday_goal_record(owner: u64, operation: &str, payload: &Map<String, Value>) -> bool {
    if payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").is_some_and(|id| id != "")
    {
        return false;
    }
    let prefix = format!("{owner}:");
    let is_goal_key = |key: &str| {
        key.strip_prefix(&prefix)
            .and_then(|value| value.strip_prefix("g-"))
            .is_some_and(|suffix| {
                suffix.len() == 16
                    && suffix
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    };
    if operation == "record.list" {
        return payload.get("prefix").and_then(Value::as_str) == Some(prefix.as_str())
            && ["after_key", "before_key"].into_iter().all(|cursor| {
                payload.get(cursor).is_none_or(|value| {
                    value
                        .as_str()
                        .is_some_and(|key| key.is_empty() || is_goal_key(key))
                })
            });
    }
    let Some(key) = payload
        .get("key")
        .and_then(Value::as_str)
        .filter(|key| is_goal_key(key))
    else {
        return false;
    };
    operation == "record.get"
        || (operation == "record.put"
            && payload
                .get("expected_version")
                .and_then(Value::as_u64)
                .is_some()
            && payload.get("value").is_some_and(|value| {
                value["owner"].as_u64() == Some(owner)
                    && value["id"].as_str() == key.strip_prefix(&prefix)
            }))
}

pub(super) fn desktop_read_scope(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<bool> {
    if !matches!(operation, "record.get" | "record.list") {
        return None;
    }
    let namespace = payload.get("namespace");
    let registry =
        namespace.and_then(Value::as_str) == Some(tofu_contracts::desktop_pairing::NODES);
    let policy = namespace == Some(crate::contract::desktop_device_policy_namespace());
    let in_partition = match operation {
        "record.get" if policy => {
            payload.get("key").and_then(Value::as_str) == Some(owner.to_string().as_str())
        }
        "record.get" | "record.list" if registry => {
            tofu_contracts::desktop_pairing::sqlite_record(owner, operation, payload)
        }
        _ => return None,
    };
    Some(in_partition && payload.get("tenant_id").is_none_or(|tenant| tenant == ""))
}

pub(super) fn router_read_scope(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<bool> {
    if !matches!(operation, "record.get" | "record.list") {
        return None;
    }
    let namespace = payload.get("namespace")?;
    let namespaces = crate::contract::router_namespaces();
    let instructions = namespace == &namespaces["instructions"];
    let applications = namespace == &namespaces["applications"];
    if !instructions && !applications && namespace != &namespaces["portfolio"] {
        return None;
    }
    let text = |field| payload.get(field).and_then(Value::as_str);
    let owner_prefix = format!("{owner}:");
    let in_partition = if operation == "record.get" {
        instructions
            && text("key")
                .and_then(|key| key.strip_prefix(&owner_prefix))
                .is_some_and(|key| !key.trim().is_empty())
    } else {
        text("prefix").is_some_and(|prefix| {
            let valid_prefix = if applications {
                prefix
                    .strip_prefix(&owner_prefix)
                    .and_then(|suffix| suffix.strip_suffix(':'))
                    .is_some_and(|id| !id.trim().is_empty())
            } else {
                prefix == owner_prefix
            };
            valid_prefix
                && payload.get("after_key").is_none_or(|value| {
                    value.as_str().is_some_and(|key| {
                        key.is_empty()
                            || key
                                .strip_prefix(prefix)
                                .is_some_and(|suffix| !suffix.is_empty())
                    })
                })
                && !payload.contains_key("before_key")
        })
    };
    Some(in_partition && payload.get("tenant_id").is_none_or(|tenant| tenant == ""))
}

pub(super) fn resource_record_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    use crate::contract::PUBLIC_PAGES_NAMESPACE;
    use tofu_contracts::desktop_pairing::{lower_hex, node_id};

    if payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
    {
        return None;
    }

    let storage = crate::contract::resource_fabric_records();
    let namespace = payload.get("namespace")?;
    let owner_key = owner.to_string();
    let prefix = format!("{owner_key}:");
    let owned_node = |key: &str| key.strip_prefix(&prefix).is_some_and(node_id);
    let key = payload.get("key").and_then(Value::as_str);
    if namespace.as_str() == Some(PUBLIC_PAGES_NAMESPACE) {
        let owned_public_key = |k: &str| {
            k.strip_prefix(&prefix)
                .is_some_and(|secret| lower_hex(secret, 32))
        };
        return match operation {
            "record.list" => (payload.get("prefix").and_then(Value::as_str)
                == Some(prefix.as_str())
                && ["after_key", "before_key"].iter().all(|field| {
                    payload.get(*field).is_none_or(|value| {
                        value
                            .as_str()
                            .is_some_and(|cursor| cursor.is_empty() || owned_public_key(cursor))
                    })
                }))
            .then_some("query"),
            "record.get" => key.is_some_and(owned_public_key).then_some("query"),
            "record.put" => {
                let value = payload.get("value")?.as_object()?;
                (key.is_some_and(owned_public_key)
                    && value.get("owner_id").and_then(Value::as_u64) == Some(owner)
                    && payload
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .is_some_and(|version| version >= 0))
                .then_some("command")
            }
            "record.delete" => (key.is_some_and(owned_public_key)
                && payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .is_some_and(|version| version > 0))
            .then_some("command"),
            _ => None,
        };
    }
    if namespace == &storage["config"] || namespace == &storage["remote_access_config"] {
        return (operation == "record.get" && key == Some(owner_key.as_str())).then_some("query");
    }
    if namespace == &storage["colab_authorization"] || namespace == &storage["gdrive_authorization"]
    {
        if key != Some(owner_key.as_str()) {
            return None;
        }
        return match operation {
            "record.get" => Some("query"),
            "record.put" => {
                let record = payload.get("value")?.as_object()?;
                // Disconnect is a versioned write of two null slots. A plain
                // delete could race a callback and reset the revision.
                (record.len() == 2
                    && ["pending", "grant"].iter().all(|field| {
                        record
                            .get(*field)
                            .is_some_and(|slot| slot.is_null() || slot.is_object())
                    })
                    && payload.get("expected_version")?.as_u64().is_some())
                .then_some("command")
            }
            _ => None,
        };
    }
    if namespace == &storage["hub_items"] || namespace == &storage["hub_credentials"] {
        fn valid_hub_id(id: &str) -> bool {
            let bytes = id.as_bytes();
            (2..=64).contains(&bytes.len())
                && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
                && bytes.iter().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'-' | b'_' | b'.')
                })
        }
        let owned_hub_id = key
            .and_then(|k| k.strip_prefix(&prefix))
            .filter(|id| valid_hub_id(id));
        return match operation {
            "record.list" => (payload.get("prefix").and_then(Value::as_str)
                == Some(prefix.as_str())
                && ["after_key", "before_key"].iter().all(|field| {
                    payload.get(*field).is_none_or(|value| {
                        value
                            .as_str()
                            .is_some_and(|cursor| cursor.is_empty() || cursor.starts_with(&prefix))
                    })
                }))
            .then_some("query"),
            "record.get" => owned_hub_id.map(|_| "query"),
            "record.put" => {
                let item_id = owned_hub_id?;
                let value = payload.get("value")?.as_object()?;
                (value.get("id").and_then(Value::as_str) == Some(item_id)
                    && payload
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .is_some_and(|version| version >= 0))
                .then_some("command")
            }
            "record.delete" => (owned_hub_id.is_some()
                && payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .is_some_and(|version| version > 0))
            .then_some("command"),
            _ => None,
        };
    }
    if namespace == &storage["charter"] {
        let owned_charter_key = |k: &str| {
            k.strip_prefix(&prefix).is_some_and(|rest| {
                rest == "global"
                    || rest
                        .strip_prefix("project:")
                        .is_some_and(|digest| lower_hex(digest, 24))
            })
        };
        if !key.is_some_and(owned_charter_key) {
            return None;
        }
        return match operation {
            "record.get" => Some("query"),
            "record.put" => {
                let value = payload.get("value")?.as_object()?;
                (value.get("schema").and_then(Value::as_str) == Some("tofu.resource-charter/v1")
                    && payload
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .is_some_and(|version| version >= 0))
                .then_some("command")
            }
            _ => None,
        };
    }
    if namespace == &storage["supply_health"] {
        let expected_key = format!("{owner_key}:ledger");
        if key != Some(expected_key.as_str()) {
            return None;
        }
        return match operation {
            "record.get" => Some("query"),
            "record.put" => {
                let value = payload.get("value")?.as_object()?;
                (!value.is_empty()
                    && payload
                        .get("expected_version")
                        .is_none_or(|v| v.as_i64().is_some_and(|version| version >= 0)))
                .then_some("command")
            }
            _ => None,
        };
    }
    if namespace == &storage["change"] {
        // The Colab inventory reads settled allocations only in its owner's page.
        return (operation == "record.list"
            && payload.get("prefix")?.as_str()? == prefix
            && ["after_key", "before_key"].iter().all(|field| {
                payload.get(*field).is_none_or(|value| {
                    value
                        .as_str()
                        .is_some_and(|cursor| cursor.is_empty() || cursor.starts_with(&prefix))
                })
            }))
        .then_some("query");
    }
    if namespace == &storage["workspace_write"] {
        let (workspace, alias) = key?.strip_prefix(&prefix)?.split_once(':')?;
        if !node_id(workspace) || !node_id(alias) || matches!(alias, "." | "..") {
            return None;
        }
        if operation == "record.get" {
            return Some("query");
        }
        let value = payload.get("value")?.as_object()?;
        let stream = value.get("stream")?.as_str()?;
        return (operation == "record.put"
            && tofu_contracts::desktop_pairing::lower_hex(stream, 32)
            && value
                .get("sequence")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0)
            && value
                .get("pending")
                .is_some_and(|pending| pending.is_null() || pending.is_object())
            && payload
                .get("expected_version")
                .and_then(Value::as_u64)
                .is_some())
        .then_some("command");
    }
    if namespace == &storage["ssh_observation"] {
        return (operation == "record.list"
            && payload.get("prefix").and_then(Value::as_str) == Some(prefix.as_str())
            && ["after_key", "before_key"].iter().all(|field| {
                payload.get(*field).is_none_or(|value| {
                    value
                        .as_str()
                        .is_some_and(|cursor| cursor.is_empty() || owned_node(cursor))
                })
            }))
        .then_some("query");
    }
    if namespace != &storage["native_manifest"] {
        return None;
    }
    let node = key?.strip_prefix(&prefix).filter(|id| node_id(id))?;
    match operation {
        "record.get" => Some("query"),
        "record.put" => {
            let observation = payload.get("value")?.as_object()?;
            let credential = observation.get("credential_id")?.as_str()?;
            (!credential.is_empty()
                && credential.chars().count() <= 128
                && observation
                    .get("received_at_ms")
                    .and_then(Value::as_u64)
                    .is_some()
                && observation.get("manifest")?["node"]["id"] == node
                && payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .is_some_and(|version| version >= 0))
            .then_some("command")
        }
        _ => None,
    }
}

pub(super) struct UiMydayScope {
    pub(super) ui_language_record: bool,
    pub(super) myday_record: bool,
}

pub(super) struct DesktopRouterReadScope {
    pub(super) desktop_read: Option<bool>,
    pub(super) router_read: Option<bool>,
}

pub(super) struct DesktopWriteScope {
    pub(super) desktop_record: bool,
    pub(super) desktop_policy: bool,
    pub(super) desktop_defaults: bool,
    pub(super) desktop_replacement: bool,
    pub(super) desktop_observation: bool,
    pub(super) device_wait_kind: Option<&'static str>,
}

pub(super) fn is_knowledge_command(operation: &str, payload: &Map<String, Value>) -> bool {
    (operation == "knowledge.settings.patch"
        && match payload.get("visual_enrichment") {
            None => payload.get("enabled").is_some_and(Value::is_boolean),
            Some(Value::Bool(_)) => payload.get("enabled").is_none_or(Value::is_boolean),
            _ => false,
        })
        || (operation == "knowledge.asset.claim" && payload.len() == 1)
        || (operation == "knowledge.asset.update"
            && payload
                .get("expected_claim_updated_at")
                .and_then(Value::as_f64)
                .is_some_and(|timestamp| timestamp.is_finite() && timestamp > 0.0))
        || (operation == "knowledge.document.replace"
            && payload
                .get("expected_updated_at")
                .is_some_and(Value::is_number))
        || (operation == "knowledge.document.patch"
            && payload.get("expected_sha256").is_some_and(Value::is_string)
            && matches!(
                (
                    payload.get("expected_scope").and_then(Value::as_str),
                    payload
                        .get("updates")
                        .and_then(|updates| updates.get("scope"))
                        .and_then(Value::as_str),
                ),
                (Some(_), Some("library" | "shared")) | (Some("shared"), Some("attachment"))
            ))
}

impl SqlSession {
    pub(super) fn evaluate_ui_and_myday(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<UiMydayScope, WireResponse> {
        use tofu_contracts::ui_language::{owned_mirror_request, UI_LANGUAGE_NAMESPACE};
        let ui_language_record = matches!(operation, "record.get" | "record.put")
            && payload.get("namespace").and_then(Value::as_str) == Some(UI_LANGUAGE_NAMESPACE);
        if ui_language_record && !owned_mirror_request(self.owner, operation, payload) {
            return Err(refusal(
                "database_forbidden",
                "UI language preference failed owner, language or revision verification",
            ));
        }
        let myday_record = matches!(operation, "record.get" | "record.list" | "record.put")
            && payload.get("namespace").and_then(Value::as_str) == Some(MYDAY_GOAL_NAMESPACE);
        if myday_record && !myday_goal_record(self.owner, operation, payload) {
            return Err(refusal(
                "database_forbidden",
                "My Day goal record escaped the configured owner",
            ));
        }
        Ok(UiMydayScope {
            ui_language_record,
            myday_record,
        })
    }

    pub(super) fn evaluate_desktop_router_reads(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<DesktopRouterReadScope, WireResponse> {
        let desktop_read = desktop_read_scope(self.owner, operation, payload);
        if desktop_read == Some(false) {
            return Err(refusal(
                "database_forbidden",
                "Desktop query escaped the configured owner",
            ));
        }
        let router_read = router_read_scope(self.owner, operation, payload);
        if router_read == Some(false) {
            return Err(refusal(
                "database_forbidden",
                "Router read escaped the configured owner",
            ));
        }
        Ok(DesktopRouterReadScope {
            desktop_read,
            router_read,
        })
    }

    pub(super) fn evaluate_resource_record_kind(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Option<&'static str>, WireResponse> {
        let resource_storage = crate::contract::resource_fabric_records();
        let resource_kind = if matches!(
            operation,
            "record.get" | "record.list" | "record.put" | "record.delete"
        ) && (payload.get("namespace").and_then(Value::as_str)
            == Some(crate::contract::PUBLIC_PAGES_NAMESPACE)
            || [
                "config",
                "remote_access_config",
                "native_manifest",
                "ssh_observation",
                "colab_authorization",
                "gdrive_authorization",
                "hub_items",
                "hub_credentials",
                "charter",
                "supply_health",
                "change",
                "workspace_write",
            ]
            .iter()
            .any(|field| payload.get("namespace") == Some(&resource_storage[*field])))
        {
            let Some(kind) = resource_record_kind(self.owner, operation, payload) else {
                return Err(refusal(
                    "database_forbidden",
                    "Resource record escaped the configured owner or record operation",
                ));
            };
            Some(kind)
        } else {
            None
        };
        Ok(resource_kind)
    }

    pub(super) fn evaluate_desktop_writes(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        desktop_read: Option<bool>,
    ) -> Result<DesktopWriteScope, WireResponse> {
        use tofu_contracts::desktop_pairing as desktop;
        let desktop_record = desktop_read.is_none()
            && self.desktop_pairing
            && desktop::sqlite_record(self.owner, operation, payload);
        let desktop_policy = operation == "record.device_policy_commit"
            && self.desktop_confirmation
            && (desktop::sqlite_confirmation(self.owner, payload).is_some()
                || desktop::sqlite_rename(self.owner, payload).is_some()
                || desktop::sqlite_ceiling(self.owner, payload).is_some()
                || (self.desktop_defaults
                    && desktop::sqlite_defaults(self.owner, operation, payload)));
        let desktop_defaults = operation == "record.put"
            && self.desktop_defaults
            && desktop::sqlite_defaults(self.owner, operation, payload);
        let desktop_replacement = self.desktop_replacement
            && operation == "record.put"
            && desktop::sqlite_replacement(payload, self.owner);
        let desktop_observation = operation == "credential.touch"
            && payload.contains_key(tofu_contracts::desktop_device_waits::OBSERVE);
        if desktop_observation {
            if !self.desktop_connection_observation {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar desktop observation is unavailable",
                ));
            }
            if tofu_contracts::desktop_device_waits::observed_sqlite(self.owner, payload).is_none()
            {
                return Err(refusal(
                    "database_forbidden",
                    "Desktop observation escaped the configured owner",
                ));
            }
        }
        let device_wait_kind = if operation.starts_with("record.")
            && tofu_contracts::desktop_device_waits::namespace(payload).is_some()
        {
            if !self.desktop_device_waits {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar desktop waits are unavailable",
                ));
            }
            if payload.contains_key(tofu_contracts::desktop_device_waits::REGISTER)
                && !self.desktop_device_wait_registration
            {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar desktop wait registration is unavailable",
                ));
            }
            if payload.contains_key(tofu_contracts::desktop_device_waits::DELIVER)
                && !self.desktop_device_wait_delivery
            {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar desktop wait delivery is unavailable",
                ));
            }
            let scope =
                tofu_contracts::desktop_device_waits::sqlite_kind(self.owner, operation, payload);
            if scope.is_none() {
                return Err(refusal(
                    "database_forbidden",
                    "Desktop wait request escaped the configured owner",
                ));
            }
            scope
        } else {
            None
        };
        Ok(DesktopWriteScope {
            desktop_record,
            desktop_policy,
            desktop_defaults,
            desktop_replacement,
            desktop_observation,
            device_wait_kind,
        })
    }
}
