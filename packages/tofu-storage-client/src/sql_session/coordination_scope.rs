use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::{
    coordinator_board, coordinator_deadline, coordinator_report, router_report_notice,
};

use crate::session::WireResponse;

use super::automation;
use super::connector::SqlSession;
use super::refusal;
use super::research_scope::exact_lower_hex;

pub(super) const PROJECT_MAILBOX_NAMESPACE: &str = "project.conversation_messages.v1";

pub(super) fn project_mailbox_transport(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    let raw = payload.get("project_mailbox_binding")?.as_str()?;
    let binding: Value = serde_json::from_str(raw).ok()?;
    if !binding.as_object().is_some_and(|fields| fields.len() == 3)
        || binding["owner"].as_u64() != Some(owner)
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
        || payload.get("namespace").and_then(Value::as_str) != Some(PROJECT_MAILBOX_NAMESPACE)
        || !binding["project"]
            .as_str()
            .is_some_and(|project| !project.is_empty() && project.chars().count() <= 4096)
        || !binding["recipient"]
            .as_str()
            .is_some_and(|recipient| !recipient.is_empty() && recipient.chars().count() <= 256)
    {
        return None;
    }
    let digest = format!("{:x}", Sha256::digest(raw.as_bytes()));
    let key = payload.get("key")?.as_str()?;
    let suffix = key.strip_prefix(&digest)?;
    let message_id = |id: &str| {
        id.len() == 36
            && id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                }
            })
    };
    let number = |raw: &str| {
        raw.parse::<u64>()
            .ok()
            .filter(|number| number.to_string() == raw)
    };
    let message_slot = suffix.strip_prefix(":message:").is_some_and(message_id);
    let arrival_slot = suffix
        .strip_prefix(":arrival:")
        .and_then(number)
        .is_some_and(|ticket| ticket > 0);
    let segment_slot = suffix.strip_prefix(":segment:").and_then(number).is_some();
    let ticket_counter = suffix == ":tickets";
    match operation {
        "record.get"
            if suffix.is_empty()
                || message_slot
                || arrival_slot
                || segment_slot
                || ticket_counter =>
        {
            Some("query")
        }
        "record.put" => {
            let value = payload.get("value")?.as_object()?;
            let expected = payload.get("expected_version").and_then(Value::as_u64);
            let valid = (ticket_counter
                && !payload.contains_key("expected_version")
                && value.len() == 1
                && value
                    .get("messageId")
                    .and_then(Value::as_str)
                    .is_some_and(message_id))
                || (message_slot
                    && expected.is_some()
                    && value.len() == 1
                    && value
                        .get("ticket")
                        .and_then(Value::as_u64)
                        .is_some_and(|ticket| ticket > 0))
                || (arrival_slot
                    && expected == Some(0)
                    && ((value.len() == 1 && value.get("void") == Some(&Value::Bool(true)))
                        || (value
                            .get("id")
                            .and_then(Value::as_str)
                            .is_some_and(message_id)
                            && value.get("state").and_then(Value::as_str) == Some("submitted"))));
            valid.then_some("command")
        }
        _ => None,
    }
}

pub(super) fn owned_swarm_run_result(owner: u64, payload: &Map<String, Value>) -> bool {
    if payload.get("namespace").and_then(Value::as_str) != Some("swarm.run_results.v1") {
        return false;
    }
    let prefix = format!("{owner}:");
    let Some((run, agent)) = payload
        .get("key")
        .and_then(Value::as_str)
        .and_then(|key| key.strip_prefix(&prefix))
        .and_then(|suffix| suffix.split_once(':'))
    else {
        return false;
    };
    [run, agent].into_iter().all(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub(super) const COORDINATION_BINDINGS_NAMESPACE: &str = "project.coordination.binding.v1";

pub(super) fn owner_keyed_record(owner: u64, payload: &Map<String, Value>) -> bool {
    let text = |field| payload.get(field).and_then(Value::as_str);
    let Some(suffix) = text("key").and_then(|key| key.strip_prefix(&format!("{owner}:"))) else {
        return false;
    };
    matches!(
        text("namespace"),
        Some(
            COORDINATION_BINDINGS_NAMESPACE
                | "project.dispatch.v1"
                | "project.dispatch.stop.v1"
                | "conversation.pending_abort.v1"
                | tofu_contracts::project_dispatch::RESPONSIBILITIES_NAMESPACE
        )
    ) && suffix.len() == 64
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn initial_coordination_binding(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
    command_id: Option<&str>,
) -> Option<()> {
    if operation != "record.put"
        || !matches!(payload.len(), 4 | 5)
        || payload
            .get("user_id")
            .is_some_and(|user_id| user_id.as_u64() != Some(owner))
        || payload.get("namespace")?.as_str()? != COORDINATION_BINDINGS_NAMESPACE
        || payload.get("expected_version")?.as_u64()? != 0
    {
        return None;
    }
    let value = payload.get("value")?.as_object()?;
    let path = value.get("projectPath")?.as_str()?;
    if value.len() != 3
        || value.get("user_id")?.as_u64()? != owner
        || path.is_empty()
        || path != path.trim()
        || path.chars().count() > 4096
        || path.contains('\0')
    {
        return None;
    }
    let key = format!("{owner}:{:x}", Sha256::digest(path.as_bytes()));
    // Match the Project Router's initial provision identity and receipt. A
    // replacement or clear uses a different identity and its own authority.
    let digest = format!(
        "{:x}",
        Sha256::digest(format!("{key}\0{}\0route-to-project", 0).as_bytes())
    );
    let identity = &digest[..32];
    let receipt = format!(
        "project-coordination:{:x}",
        Sha256::digest(format!("{key}\0provision:{identity}").as_bytes())
    );
    (payload.get("key")?.as_str()? == key
        && value.get("conversationId")?.as_str()? == format!("coordinator-{identity}")
        && command_id == Some(receipt.as_str()))
    .then_some(())
}

pub(super) fn replacement_coordination_binding(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
    command_id: Option<&str>,
) -> Option<()> {
    if operation != "record.put"
        || !matches!(payload.len(), 4 | 5)
        || payload
            .get("user_id")
            .is_some_and(|user_id| user_id.as_u64() != Some(owner))
        || payload.get("namespace")?.as_str()? != COORDINATION_BINDINGS_NAMESPACE
        || payload.get("expected_version")?.as_u64()? == 0
    {
        return None;
    }
    let value = payload.get("value")?.as_object()?;
    let path = value.get("projectPath")?.as_str()?;
    if value.len() != 3
        || value.get("user_id")?.as_u64()? != owner
        || path.is_empty()
        || path != path.trim()
        || path.chars().count() > 4096
        || path.contains('\0')
    {
        return None;
    }
    let identity = value
        .get("conversationId")?
        .as_str()?
        .strip_prefix("coordinator-")?;
    if identity.len() != 32
        || !identity
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let key = format!("{owner}:{:x}", Sha256::digest(path.as_bytes()));
    // Match the Project Router's replacement identity and receipt; the route
    // pre-validates the observed revision before issuing this command.
    let receipt = format!(
        "project-coordination:{:x}",
        Sha256::digest(format!("{key}\0create:{identity}").as_bytes())
    );
    (payload.get("key")?.as_str()? == key && command_id == Some(receipt.as_str())).then_some(())
}

pub(super) fn channel_outbox_read_scope(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<bool> {
    if !matches!(operation, "record.get" | "record.list")
        || payload.get("namespace").and_then(Value::as_str) != Some("channels.v1")
    {
        return None;
    }
    if payload.get("user_id").and_then(Value::as_u64) != Some(owner) {
        return Some(false);
    }
    let owner_prefix = format!("u{owner}/");
    let text = |field| payload.get(field).and_then(Value::as_str);
    let channel = |name| {
        matches!(
            name,
            "dx" | "github" | "wecom" | "qq" | "wechat" | "feishu" | "telegram" | "webhook"
        )
    };
    if operation == "record.get" {
        let Some(key) = text("key").and_then(|key| key.strip_prefix(&owner_prefix)) else {
            return Some(false);
        };
        let account = key.strip_prefix("account/").is_some_and(channel);
        let thread = key
            .strip_prefix("thread/")
            .and_then(|thread| thread.split_once(':'))
            .is_some_and(|(name, subject)| channel(name) && !subject.is_empty());
        return Some(
            payload.len() == 3
                && (account || thread || exact_lower_hex(key.strip_prefix("outbox/ob"), 32)),
        );
    }
    let Some((prefix, range)) = text("prefix").and_then(|prefix| {
        prefix
            .strip_prefix(&owner_prefix)
            .map(|range| (prefix, range))
    }) else {
        return Some(false);
    };
    let cursor_scope = |allowed: &str, disallowed: &str| {
        !payload.contains_key(disallowed)
            && payload.get(allowed).is_none_or(|cursor| {
                cursor
                    .as_str()
                    .is_some_and(|cursor| cursor.is_empty() || cursor.starts_with(prefix))
            })
    };
    let is_index = range
        .strip_prefix("outbox-active/")
        .is_some_and(|suffix| suffix.is_empty() || suffix.strip_suffix(':').is_some_and(channel))
        && cursor_scope("after_key", "before_key");
    let is_audit = range
        .strip_prefix("audit/")
        .is_some_and(|suffix| suffix.strip_suffix('/').is_some_and(channel))
        && cursor_scope("before_key", "after_key");
    Some(
        (is_index || is_audit)
            && payload.get("include_value").and_then(Value::as_bool) == Some(true)
            && payload
                .get("limit")
                .and_then(Value::as_u64)
                .is_some_and(|limit| (1..=1000).contains(&limit))
            && payload.keys().all(|field| {
                matches!(
                    field.as_str(),
                    "namespace"
                        | "user_id"
                        | "prefix"
                        | "limit"
                        | "include_value"
                        | "after_key"
                        | "before_key"
                )
            }),
    )
}

pub(super) fn coordination_binding_list(owner: u64, payload: &Map<String, Value>) -> bool {
    let prefix = format!("{owner}:");
    payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && payload.get("tenant_id").is_none_or(|tenant| tenant == "")
        && payload.get("prefix").and_then(Value::as_str) == Some(prefix.as_str())
        && ["after_key", "before_key"].into_iter().all(|cursor| {
            payload.get(cursor).is_none_or(|value| {
                value.as_str().is_some_and(|key| {
                    key.is_empty()
                        || key.strip_prefix(&prefix).is_some_and(|suffix| {
                            suffix.len() == 64
                                && suffix.bytes().all(|byte| {
                                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                                })
                        })
                })
            })
        })
}

pub(super) fn project_coordination_read_scope(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<bool> {
    let namespace = payload.get("namespace")?;
    let contract = crate::contract::project_coordination();
    let progress = &contract["taskProgress"];
    let reporting = &contract["reporting"];
    let report_links = tofu_contracts::coordinator_report::link_namespace();
    if namespace == report_links && operation == "record.get" {
        return Some(
            payload
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|key| tofu_contracts::coordinator_report::owned_link_key(owner, key))
                && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
                && payload.get("tenant_id").is_none_or(|tenant| tenant == ""),
        );
    }
    let head = namespace == &progress["namespace"]
        || namespace == &reporting["headNamespace"]
        || namespace == crate::contract::project_shared_files_namespace();
    let history = namespace == &progress["historyNamespace"];
    if !head && !history && namespace != report_links {
        return None;
    }
    if !matches!(
        (head, operation),
        (true, "record.get") | (false, "record.list") | (false, "record.get")
    ) {
        return None;
    }
    let owner_prefix = format!("{owner}:");
    let text = |field| payload.get(field).and_then(Value::as_str);
    let digest = |text: &str| {
        text.len() == 64
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    let scoped = if head {
        text("key")
            .and_then(|key| key.strip_prefix(&owner_prefix))
            .is_some_and(digest)
    } else if history && operation == "record.get" {
        payload.len() == 3
            && text("key")
                .and_then(|key| key.strip_prefix(&owner_prefix))
                .and_then(|suffix| suffix.split_once(':'))
                .is_some_and(|(history, task)| {
                    digest(history)
                        && task.len() == 32
                        && task
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
    } else {
        text("prefix").is_some_and(|prefix| {
            prefix
                .strip_prefix(&owner_prefix)
                .and_then(|suffix| suffix.strip_suffix(':'))
                .is_some_and(digest)
                && ["after_key", "before_key"].into_iter().all(|field| {
                    payload.get(field).is_none_or(|value| {
                        value.as_str().is_some_and(|key| {
                            key.is_empty()
                                || key
                                    .strip_prefix(prefix)
                                    .is_some_and(|tail| !tail.is_empty())
                        })
                    })
                })
        })
    };
    Some(
        scoped
            && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
            && payload.get("tenant_id").is_none_or(|tenant| tenant == ""),
    )
}

pub(super) struct CoordinationLeadScope {
    pub(super) coordination_bindings: bool,
    pub(super) project_coordination_read: Option<bool>,
    pub(super) coordination_provision: bool,
    pub(super) channel_outbox_read: Option<bool>,
    pub(super) board_write: bool,
    pub(super) deadline_delivery: bool,
    pub(super) deadline_recovery: bool,
    pub(super) report_read_update: bool,
    pub(super) report_link_create: bool,
}

pub(super) struct CoordinationTailScope {
    pub(super) mailbox_transport: Option<&'static str>,
    pub(super) tool_archive_kind: Option<&'static str>,
    pub(super) tool_archive: bool,
    pub(super) working_facts_kind: Option<&'static str>,
    pub(super) acceptance_kind: Option<&'static str>,
    pub(super) automation_kind: Option<&'static str>,
    pub(super) integration_command: bool,
    pub(super) assignment_publication: bool,
}

pub(super) struct CoordinatorReportScope {
    pub(super) coordinator_report_publication: bool,
    pub(super) router_report_delivery: bool,
}

pub(super) struct SwarmScope {
    pub(super) swarm_archive_read: bool,
    pub(super) kind: Option<&'static str>,
}

impl SqlSession {
    pub(super) fn evaluate_coordination_lead(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<CoordinationLeadScope, WireResponse> {
        let coordination_bindings = operation == "record.list"
            && payload.get("namespace").and_then(Value::as_str)
                == Some(COORDINATION_BINDINGS_NAMESPACE);
        if coordination_bindings && !coordination_binding_list(self.owner, payload) {
            return Err(refusal(
                "database_forbidden",
                "Coordination binding list escaped the configured owner",
            ));
        }
        let project_coordination_read =
            project_coordination_read_scope(self.owner, operation, payload);
        if project_coordination_read == Some(false) {
            return Err(refusal(
                "database_forbidden",
                "Project coordination read escaped the configured owner",
            ));
        }
        let coordination_provision =
            initial_coordination_binding(self.owner, operation, payload, command_id).is_some()
                || replacement_coordination_binding(self.owner, operation, payload, command_id)
                    .is_some();
        let channel_outbox_read = if self.capabilities.supports_native_execution {
            channel_outbox_read_scope(self.owner, operation, payload)
        } else {
            None
        };
        if channel_outbox_read == Some(false) {
            return Err(refusal(
                "database_forbidden",
                "Channel outbox read escaped the configured owner",
            ));
        }
        let board_write = payload.contains_key(coordinator_board::WRITE);
        let deadline_delivery = payload.contains_key(coordinator_deadline::DELIVERY);
        let deadline_recovery = payload.contains_key(coordinator_deadline::RECOVERY);
        if deadline_recovery
            && (operation != "record.put"
                || !self.coordinator_deadline_recovery
                || !coordinator_deadline::Recovery::from_payload(payload)
                    .is_some_and(|request| request.user_id == self.owner))
        {
            return Err(refusal(
                "database_forbidden",
                "Deadline recovery requires its owner execution scope",
            ));
        }
        if deadline_delivery
            && (operation != "record.put"
                || !self.coordinator_deadline_delivery
                || !coordinator_deadline::Delivery::from_payload(payload)
                    .is_some_and(|delivery| delivery.user_id == self.owner))
        {
            return Err(refusal(
                "database_forbidden",
                "Deadline delivery requires its owner execution scope",
            ));
        }
        if board_write
            && (operation != "record.put"
                || !self.coordinator_board_write
                || !coordinator_board::from_payload(payload, |input| {
                    format!("{:x}", Sha256::digest(input.as_bytes()))
                })
                .is_some_and(|write| write.scope.owner == self.owner))
        {
            return Err(refusal(
                "database_forbidden",
                "Coordinator board write requires the current owner execution scope",
            ));
        }
        let report_read_update = operation == "record.put"
            && payload.get("namespace").and_then(Value::as_str)
                == Some(tofu_contracts::coordinator_report::head_namespace());
        if report_read_update
            && !tofu_contracts::coordinator_report::owned_read_update(self.owner, payload, |path| {
                format!("{:x}", Sha256::digest(path.as_bytes()))
            })
        {
            return Err(refusal(
                "database_forbidden",
                "Coordinator report acknowledgement escaped the configured owner",
            ));
        }
        let report_link_create = operation == "record.put"
            && payload.get("namespace").and_then(Value::as_str)
                == Some(tofu_contracts::coordinator_report::link_namespace());
        if report_link_create
            && !tofu_contracts::coordinator_report::owned_link_create(
                self.owner,
                payload,
                |scope| format!("{:x}", Sha256::digest(scope.as_bytes())),
            )
        {
            return Err(refusal(
                "database_forbidden",
                "Coordinator report link escaped the configured owner",
            ));
        }
        Ok(CoordinationLeadScope {
            coordination_bindings,
            project_coordination_read,
            coordination_provision,
            channel_outbox_read,
            board_write,
            deadline_delivery,
            deadline_recovery,
            report_read_update,
            report_link_create,
        })
    }

    pub(super) fn evaluate_coordination_tail(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<CoordinationTailScope, WireResponse> {
        let mailbox_transport = project_mailbox_transport(self.owner, operation, payload);
        if payload.contains_key("project_mailbox_binding") && mailbox_transport.is_none() {
            return Err(refusal(
                "database_forbidden",
                "Project mailbox request escaped its scoped binding",
            ));
        }
        let tool_archive_kind =
            if payload.contains_key(tofu_contracts::tool_archive_records::CONVERSATION) {
                let Some(scope) = tofu_contracts::tool_archive_records::scope(
                    self.owner,
                    operation,
                    payload,
                    |bytes| format!("{:x}", Sha256::digest(bytes)),
                ) else {
                    return Err(refusal(
                        "database_forbidden",
                        "Tool archive escaped its configured scope",
                    ));
                };
                Some(scope.kind)
            } else {
                None
            };
        let tool_archive = tool_archive_kind.is_some();
        let working_facts_kind = if tofu_contracts::working_facts_records::owns(payload) {
            let Some((kind, _)) = tofu_contracts::working_facts_records::sqlite_scope(
                self.owner,
                operation,
                payload,
                |bytes| format!("{:x}", Sha256::digest(bytes)),
            ) else {
                return Err(refusal(
                    "database_forbidden",
                    "Working facts record escaped its owner or conversation",
                ));
            };
            Some(kind)
        } else {
            None
        };
        let acceptance_kind = if tofu_contracts::acceptance_records::owns(payload) {
            let Some((kind, _)) = tofu_contracts::acceptance_records::sqlite_scope(
                self.owner,
                operation,
                payload,
                |bytes| format!("{:x}", Sha256::digest(bytes)),
            ) else {
                return Err(refusal(
                    "database_forbidden",
                    "Review record escaped its owner or target",
                ));
            };
            Some(kind)
        } else {
            None
        };
        let automation_kind = if automation::owns_operation(operation, payload) {
            if !self.automation_execution {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar automation authority is unavailable",
                ));
            }
            let Some(kind) = automation::operation_kind(self.owner, operation, payload) else {
                return Err(refusal(
                    "database_forbidden",
                    "Automation operation escaped its owner or tenant",
                ));
            };
            Some(kind)
        } else {
            None
        };
        let integration_command = match operation {
            "integration.workspace.submit" | "integration.workspace.retry" => {
                payload
                    .get("workspace_witness")
                    .is_some_and(Value::is_object)
                    && payload
                        .get("queue_request_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| Some(id) == command_id)
            }
            "integration.workspace.claim_next" => {
                payload.get("native_advance").is_some_and(Value::is_object)
            }
            _ => false,
        } && self.project_integration
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner);
        let assignment_publication = self.assignment_publication
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && match operation {
                "integration.workspace.submit" => payload
                    .get("assignment_publication")
                    .is_some_and(Value::is_object),
                "integration.workspace.claim_next" => payload
                    .get("assignment_progress")
                    .is_some_and(Value::is_object),
                _ => false,
            };
        Ok(CoordinationTailScope {
            mailbox_transport,
            tool_archive_kind,
            tool_archive,
            working_facts_kind,
            acceptance_kind,
            automation_kind,
            integration_command,
            assignment_publication,
        })
    }

    pub(super) fn evaluate_coordinator_reports(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<CoordinatorReportScope, WireResponse> {
        let coordinator_report_publication = operation == coordinator_report::PUBLISH_OPERATION;
        if coordinator_report_publication {
            if !self.coordinator_report_publication {
                return Err(refusal(
                    "database_unsupported",
                    "Coordinator report publication requires the scoped Worker authority",
                ));
            }
            let report = serde_json::from_value::<coordinator_report::Publication>(Value::Object(
                payload.clone(),
            ));
            if !report.is_ok_and(|report| report.scope.owner == self.owner && report.valid()) {
                return Err(refusal(
                    "database_forbidden",
                    "Coordinator report request escaped the configured owner",
                ));
            }
        }
        let router_report_delivery = operation == router_report_notice::DELIVER_OPERATION;
        if router_report_delivery {
            if !self.router_report_notice {
                return Err(refusal(
                    "database_unsupported",
                    "Router report delivery requires the scoped Worker authority",
                ));
            }
            let delivery = serde_json::from_value::<router_report_notice::Delivery>(Value::Object(
                payload.clone(),
            ));
            if !delivery.is_ok_and(|delivery| delivery.user_id == self.owner && delivery.valid()) {
                return Err(refusal(
                    "database_forbidden",
                    "Router report delivery escaped the configured owner",
                ));
            }
        }
        Ok(CoordinatorReportScope {
            coordinator_report_publication,
            router_report_delivery,
        })
    }

    pub(super) fn evaluate_swarm_scope(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        kind: Option<&'static str>,
    ) -> Result<SwarmScope, WireResponse> {
        let swarm_session_read = matches!(operation, "swarm.session.get" | "swarm.agents.page");
        let swarm_archive_read =
            operation == "record.get" && owned_swarm_run_result(self.owner, payload);
        if (swarm_session_read || swarm_archive_read)
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Err(refusal(
                "database_forbidden",
                "Swarm read escaped the configured owner",
            ));
        }
        let swarm_archive_read = self.swarm_status_reads && swarm_archive_read;
        let swarm_dispatch = operation == "swarm.session.save"
            && matches!(
                payload.get("save_mode").and_then(Value::as_str),
                Some(
                    tofu_contracts::swarm_native_dispatch::LAUNCH_MODE
                        | "native_worker_start"
                        | "native_worker_complete"
                )
            );
        if swarm_dispatch
            && (payload
                .get("user_id")
                .is_some_and(|owner| owner.as_u64() != Some(self.owner))
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Err(refusal(
                "database_forbidden",
                "Swarm dispatch escaped the configured owner",
            ));
        }
        let kind = if self.native_swarm && swarm_dispatch {
            Some("command")
        } else if self.swarm_status_reads && swarm_session_read {
            Some("query")
        } else {
            kind
        };
        Ok(SwarmScope {
            swarm_archive_read,
            kind,
        })
    }
}
