//! Coordinator report publication, attention acknowledgement, and task-link contracts.

use crate::coordinator_report_files::{ReportAttachment, RECEIPT_CONFIG};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

pub const PUBLISH_OPERATION: &str = "project.coordinator.report.publish";
pub const ATTEMPT_SCOPE: &str = "_coordinatorReportScope";
pub const PUBLICATION_CAPABILITY: &str = "ownerScopedCoordinatorReportPublication";
pub const FILES_CAPABILITY: &str = "ownerScopedCoordinatorReportFiles";

/// A report cannot replace another binding at the same revision or a newer
/// binding's head. An older binding's unread state does not cross replacement.
pub const INVALID_HEAD: &str = "Coordinator report head has conflicting identity";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ReportScope {
    pub owner: u64,
    pub project_path: String,
    pub coordinator_id: String,
    pub binding_revision: u64,
}

impl ReportScope {
    pub fn matches_binding(&self, binding: &Value, version: u64) -> bool {
        version != 0
            && version == self.binding_revision
            && binding["user_id"] == self.owner
            && binding["projectPath"] == self.project_path
            && binding["conversationId"] == self.coordinator_id
            && binding
                .get("availability")
                .is_none_or(|availability| availability == "available")
    }

    pub fn matches_conversation_settings(&self, settings: &Value) -> bool {
        settings["projectPath"] == self.project_path
            && ["archived", "readOnly"]
                .iter()
                .all(|field| settings.get(*field).is_none_or(|value| value == false))
    }

    /// Whether a running attempt's stored `config` is authorized to act under
    /// this `ReportScope`:
    /// - Attended human attempts carry an explicit `ATTEMPT_SCOPE` that must
    ///   match `self` verbatim.
    /// - Unattended bound-Coordinator wakes (Worker settlement notices,
    ///   project message wakes, DAG wakes, `route_to_project`, Watchdog
    ///   resumes) carry no `ATTEMPT_SCOPE` (preserving `turn.create_pair` /
    ///   `successor_scope` attended-turn guarantees) and must prove
    ///   non-worker Coordinator wake provenance matching `self.project_path`;
    ///   the storage authority still verifies the live fencing-token claim,
    ///   main-lane `conversation_executor` attempt, and current
    ///   `project.coordination.binding.v1` revision atomically.
    pub fn authorizes_attempt_config(&self, config: &Value) -> bool {
        match wake_attribution(config) {
            WakeAttribution::ExplicitScope => config.get(ATTEMPT_SCOPE) == Some(&json!(self)),
            WakeAttribution::CoordinatorWake => self.matches_config_project_path(config),
            WakeAttribution::Worker | WakeAttribution::Unattributed => false,
        }
    }

    /// Whether a Turn whose *live attempt identity* the storage already proved (the
    /// main-lane Turn's `currentAttemptId` is the attempt executing this Turn, plus a
    /// matching `project.coordination.binding.v1` revision) may act under this scope.
    /// The identity comes from the calling conversation/turn, never from a value the
    /// caller invents, so an unattributed config is authorised **only** while that
    /// proof holds; a worker or DAG-node Turn never inherits Coordinator authority.
    pub fn authorizes_live_turn(&self, config: &Value, live_attempt: bool) -> bool {
        match wake_attribution(config) {
            WakeAttribution::ExplicitScope => config.get(ATTEMPT_SCOPE) == Some(&json!(self)),
            WakeAttribution::CoordinatorWake => self.matches_config_project_path(config),
            WakeAttribution::Worker => false,
            WakeAttribution::Unattributed => {
                live_attempt && self.matches_config_project_path(config)
            }
        }
    }

    fn matches_config_project_path(&self, config: &Value) -> bool {
        config
            .get("projectPath")
            .and_then(Value::as_str)
            .map(|p| p.trim().trim_end_matches('/'))
            .filter(|p| !p.is_empty())
            .is_none_or(|cfg_path| cfg_path == self.project_path.trim().trim_end_matches('/'))
    }
}

/// What an attempt's stored `config` says about who is running the Turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeAttribution {
    /// The config names the Turn's Coordinator scope explicitly (`ATTEMPT_SCOPE`).
    ExplicitScope,
    /// The config carries Coordinator wake provenance (`dagCoordinatorWake` or a
    /// Coordinator `sessionRole`).
    CoordinatorWake,
    /// The config attributes the Turn to a delegated worker or a DAG node.
    Worker,
    /// Nothing in the config attributes the Turn at all.
    Unattributed,
}

/// Classify an attempt config's Turn attribution.
///
/// `Unattributed` is the normal shape of a Turn dispatched straight onto the
/// project's bound Coordinator conversation by the `conversation_executor` (it
/// carries no `sessionRole` and no `dagCoordinatorWake`); such a Turn can only be
/// authorised by proving its live attempt identity against storage.
pub fn wake_attribution(config: &Value) -> WakeAttribution {
    if config.get(ATTEMPT_SCOPE).is_some() {
        return WakeAttribution::ExplicitScope;
    }
    if config
        .get("_delegatedWorkerScope")
        .is_some_and(Value::is_object)
        || config
            .get("dagNodeId")
            .or_else(|| config.get("dag_node_id"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    {
        return WakeAttribution::Worker;
    }
    let role = config
        .get("sessionRole")
        .or_else(|| config.get("session_role"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    if matches!(
        role.as_deref(),
        Some("task_worker_l2" | "l2" | "task_worker")
    ) {
        return WakeAttribution::Worker;
    }
    let coordinator_wake = config.get("dagCoordinatorWake") == Some(&Value::Bool(true))
        || matches!(
            role.as_deref(),
            Some(
                "project_coordinator_l1"
                    | "l1"
                    | "project_coordinator"
                    | "attended_project_coordinator"
                    | "attended_coordinator"
                    | "global_router_l0"
                    | "l0"
                    | "global_router"
                    | "watchdog"
                    | "router_watchdog"
            )
        );
    if coordinator_wake {
        WakeAttribution::CoordinatorWake
    } else {
        WakeAttribution::Unattributed
    }
}

/// A successor cannot remove or replace the authority of its current source Attempt.
pub fn successor_scope(
    source_config: Option<&Value>,
    requested_config: &Value,
    owner: u64,
    conversation: &str,
    lane: &str,
    attended: bool,
) -> Result<Option<ReportScope>, &'static str> {
    const CHANGED: &str = "Coordinator Attempt source scope changed";
    let requested = requested_config.get(ATTEMPT_SCOPE);
    let Some(source) = source_config else {
        return if requested.is_none() {
            Ok(None)
        } else {
            Err(CHANGED)
        };
    };
    let Some(stored) = source.get(ATTEMPT_SCOPE) else {
        return if requested.is_none() {
            Ok(None)
        } else {
            Err(CHANGED)
        };
    };
    if !attended || lane != "main" || requested != Some(stored) {
        return Err(CHANGED);
    }
    let scope: ReportScope = serde_json::from_value(stored.clone()).map_err(|_| CHANGED)?;
    let source_identity = &source["_conversationExecutionIdentity"];
    let source_principal = &source_identity["principal"];
    let successor_principal = &requested_config["_conversationExecutionIdentity"]["principal"];
    if scope.owner != owner
        || scope.coordinator_id != conversation
        || source_identity["version"] != 1
        || source_identity["attended"] != true
        || source_principal["kind"] != "user"
        || source_principal["owner_user_id"] != owner
        || source_principal["tenant_id"] != successor_principal["tenant_id"]
    {
        return Err(CHANGED);
    }
    Ok(Some(scope))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReportRequest {
    pub kind: String,
    pub title: String,
    pub message: String,
    pub idempotency_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerClaim {
    pub worker_id: String,
    pub fencing_token: u64,
}

/// The resident supplies its invoker and Worker claim from durable execution context.
/// A tool caller supplies only the fields in `request`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub scope: ReportScope,
    pub request: ReportRequest,
    pub turn_id: String,
    pub attempt_id: String,
    pub task_id: String,
    pub worker_claim: WorkerClaim,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<ReportAttachment>,
}

impl Publication {
    pub fn valid(&self) -> bool {
        self.validation_error().is_none()
    }

    /// Name the exact contract violation when `self` does not satisfy
    /// `project_coordination_v1.schema.json`, so callers and models can fix
    /// invalid arguments immediately without guessing.
    pub fn validation_error(&self) -> Option<String> {
        let definitions = &contract()["$defs"];
        let scope = &definitions["reportScope"]["properties"];
        let report = &definitions["reportRequest"]["properties"];
        if self.scope.owner == 0
            || self.scope.binding_revision == 0
            || !valid_text(&self.scope.project_path, &scope["projectPath"])
            || !valid_text(&self.scope.coordinator_id, &scope["coordinatorId"])
        {
            return Some(
                "The report scope does not satisfy the Coordinator report contract".into(),
            );
        }
        if self.request.title.contains(['\r', '\n']) {
            return Some(
                "Invalid report `title`: must be a single line with no newline characters".into(),
            );
        }
        if !valid_text(&self.request.title, &report["title"]) {
            let max_len = report["title"]["maxLength"].as_u64().unwrap_or(120);
            return Some(format!(
                "Invalid report `title`: must be non-blank and at most {max_len} characters (got {})",
                self.request.title.chars().count()
            ));
        }
        if !valid_text(&self.request.message, &report["message"]) {
            let max_len = report["message"]["maxLength"].as_u64().unwrap_or(4000);
            return Some(format!(
                "Invalid report `message`: must be non-blank and at most {max_len} characters (got {})",
                self.request.message.chars().count()
            ));
        }
        let allowed_kinds: Vec<&str> = report["kind"]["enum"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !allowed_kinds.iter().any(|kind| *kind == self.request.kind) {
            return Some(format!(
                "Invalid report `kind` {:?}: expected one of [{}]",
                self.request.kind,
                allowed_kinds.join(", ")
            ));
        }
        if !valid_text(&self.request.idempotency_key, &report["idempotency_key"]) {
            return Some(
                "Invalid report `idempotency_key`: does not satisfy the Coordinator report contract"
                    .into(),
            );
        }
        if ![
            &self.turn_id,
            &self.attempt_id,
            &self.task_id,
            &self.worker_claim.worker_id,
        ]
        .into_iter()
        .all(|id| !id.trim().is_empty() && id.chars().count() <= 256)
            || !(1..=i64::MAX as u64).contains(&self.worker_claim.fencing_token)
        {
            return Some(
                "The report attempt identity does not satisfy the Coordinator report contract"
                    .into(),
            );
        }
        None
    }

    pub fn authorized_attempt(&self, config: &Value) -> bool {
        // Storage authorities (`tofu-db` and `tofu-sql-authority`) call this
        // only after proving the live main-lane `conversation_executor` attempt
        // and publication claim, matching `UpdateTaskProgress::authorized_attempt`.
        self.scope.authorizes_live_turn(config, true)
    }

    pub fn receipt(&self, report_turn_id: &str) -> Value {
        self.receipt_with_files(report_turn_id, Vec::new())
    }

    pub fn receipt_with_files(&self, report_turn_id: &str, files: Vec<Value>) -> Value {
        let mut receipt = json!({
            "conversationId": self.scope.coordinator_id, "turnId": report_turn_id, "published": true,
        });
        if !files.is_empty() {
            receipt["files"] = json!(files);
        }
        receipt
    }

    pub fn valid_files(
        &self,
        digest: impl Fn(&[u8]) -> String,
        decode: impl Fn(&str) -> Option<Vec<u8>>,
    ) -> bool {
        let mut paths = std::collections::HashSet::new();
        self.files
            .iter()
            .all(|file| paths.insert(&file.path) && file.valid(&digest, &decode))
    }

    pub fn file_config(
        &self,
        files: &[Value],
        digest: impl FnOnce(&str) -> String,
    ) -> Option<Value> {
        (!self.files.is_empty()).then(
            || json!({RECEIPT_CONFIG: {"digest": self.file_fingerprint(digest), "files": files}}),
        )
    }

    pub fn replay_files(
        &self,
        config: &Value,
        digest: impl FnOnce(&str) -> String,
    ) -> Option<Vec<Value>> {
        match config.get(RECEIPT_CONFIG) {
            None if self.files.is_empty() => Some(Vec::new()),
            Some(record)
                if !self.files.is_empty() && record["digest"] == self.file_fingerprint(digest) =>
            {
                record["files"]
                    .as_array()
                    .filter(|files| files.len() == self.files.len())
                    .cloned()
            }
            _ => None,
        }
    }

    fn file_fingerprint(&self, digest: impl FnOnce(&str) -> String) -> String {
        let evidence: Vec<_> = self
            .files
            .iter()
            .map(|file| {
                let canonical_info: std::collections::BTreeMap<_, _> = file.info.iter().collect();
                (&file.path, &file.format, canonical_info)
            })
            .collect();
        digest(&serde_json::to_string(&evidence).expect("serialize Coordinator file evidence"))
    }

    pub fn command_id(&self, digest: impl FnOnce(&str) -> String) -> String {
        let payload = serde_json::to_string(self).expect("serialize report publication");
        format!("coordinator-report-publication:{}", digest(&payload))
    }

    /// The identity survives a Worker or Attempt change and is separate from
    /// the receipt for a particular fenced storage command.
    pub fn report_turn_id(&self, digest: impl FnOnce(&str) -> String) -> String {
        let identity = serde_json::to_string(&(&self.scope, &self.request.idempotency_key))
            .expect("serialize report scope");
        format!("coordinator-report:{}", digest(&identity))
    }

    pub fn report_kind(&self) -> String {
        format!("coordinator_report.{}", self.request.kind)
    }

    pub fn projection(&self) -> Value {
        let content = format!("{}\n\n{}", self.request.title, self.request.message);
        json!({"content":content, "origin":{"initiator":"brain"}})
    }

    /// Consume the authority's actual settled Turn identity, kind, and ordinal.
    pub fn pointer(&self, turn: &Value, report_turn_id: &str) -> Option<Value> {
        if turn["turnId"] != report_turn_id
            || turn["conversationId"] != self.scope.coordinator_id
            || turn["actor"] != "assistant"
            || turn["kind"] != self.report_kind()
            || turn["laneId"] != "main"
            || turn["status"] != "completed"
            || turn["projection"]["content"] != self.projection()["content"]
            || turn["projection"]["origin"]["initiator"] != "brain"
        {
            return None;
        }
        Some(json!({
            "turnId": report_turn_id,
            "ordinal": turn["ordinal"].as_u64()?,
            "title": self.request.title,
            "kind": self.request.kind,
            "createdAt": turn["createdAt"].as_u64()?,
        }))
    }

    pub fn advance_head(
        &self,
        original: &Value,
        pointer: &Value,
    ) -> Result<Option<Value>, &'static str> {
        let scope = json!(self.scope);
        if original.is_null() {
            return Ok(Some(
                json!({"scope":scope, "latest":pointer, "readOrdinal":-1}),
            ));
        }
        let previous = &original["scope"];
        let revision = previous["bindingRevision"]
            .as_u64()
            .filter(|revision| *revision > 0);
        if previous["owner"] != self.scope.owner
            || previous["projectPath"] != self.scope.project_path
            || revision.is_none_or(|revision| revision > self.scope.binding_revision)
        {
            return Err(INVALID_HEAD);
        }
        if revision != Some(self.scope.binding_revision) {
            return Ok(Some(
                json!({"scope":scope, "latest":pointer, "readOrdinal":-1}),
            ));
        }
        if previous != &scope {
            return Err(INVALID_HEAD);
        }
        let latest = &original["latest"];
        let old_ordinal = latest["ordinal"]
            .as_i64()
            .filter(|ordinal| *ordinal >= 0)
            .ok_or(INVALID_HEAD)?;
        let new_ordinal = pointer["ordinal"].as_i64().ok_or(INVALID_HEAD)?;
        let read_ordinal = original["readOrdinal"]
            .as_i64()
            .filter(|ordinal| (-1..=old_ordinal).contains(ordinal))
            .ok_or(INVALID_HEAD)?;
        if new_ordinal == old_ordinal && pointer != latest {
            return Err(INVALID_HEAD);
        }
        Ok((new_ordinal > old_ordinal)
            .then(|| json!({"scope":scope, "latest":pointer, "readOrdinal":read_ordinal})))
    }
}

fn valid_text(value: &str, field: &Value) -> bool {
    !value.trim().is_empty()
        && field["maxLength"]
            .as_u64()
            .is_some_and(|limit| value.chars().count() as u64 <= limit)
}

pub fn head_key(owner: u64, project: &str, digest: impl FnOnce(&str) -> String) -> String {
    let json_path = serde_json::to_string(project).expect("serialize project path");
    format!("{owner}:{}", digest(&json_path))
}

fn contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/project_coordination_v1.schema.json"
        ))
        .expect("project coordination contract")
    })
}

fn reporting() -> &'static Value {
    &contract()["reporting"]
}

pub fn head_namespace() -> &'static str {
    reporting()["headNamespace"]
        .as_str()
        .expect("report head namespace")
}

pub fn mark_read_flag() -> &'static str {
    reporting()["markReadFlag"]
        .as_str()
        .expect("report read flag")
}

pub fn link_namespace() -> &'static str {
    reporting()["linkNamespace"]
        .as_str()
        .expect("report link namespace")
}

pub fn create_link_flag() -> &'static str {
    reporting()["createLinkFlag"]
        .as_str()
        .expect("report link create flag")
}

pub fn is_report_turn(turn: &Value) -> bool {
    let Some(kind) = turn["kind"]
        .as_str()
        .and_then(|kind| kind.strip_prefix("coordinator_report."))
    else {
        return false;
    };
    turn["actor"] == "assistant"
        && contract()["$defs"]["deliverableItem"]["properties"]["reportKind"]["enum"]
            .as_array()
            .expect("report kinds")
            .iter()
            .any(|value| value == kind)
}

pub fn link_prefix(
    owner: u64,
    project: &str,
    coordinator: &str,
    digest: impl FnOnce(&str) -> String,
) -> String {
    let project = serde_json::to_string(project).expect("serialize project path");
    let coordinator = serde_json::to_string(coordinator).expect("serialize coordinator ID");
    format!(
        "{owner}:{}:",
        digest(&format!("[{project}, {coordinator}]"))
    )
}

fn lower_hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn owned_link_key(owner: u64, key: &str) -> bool {
    key.strip_prefix(&format!("{owner}:"))
        .and_then(|tail| tail.split_once(':'))
        .and_then(|(digest, tail)| {
            tail.rsplit_once(':')
                .map(|(report, task)| (digest, report, task))
        })
        .is_some_and(|(digest, report, task)| {
            lower_hex(digest, 64) && !report.is_empty() && lower_hex(task, 32)
        })
}

pub fn owned_link_create(
    owner: u64,
    payload: &Map<String, Value>,
    digest: impl FnOnce(&str) -> String,
) -> bool {
    let Some(value) = payload.get("value").and_then(Value::as_object) else {
        return false;
    };
    let (Some(project), Some(coordinator), Some(report), Some(task), Some(key)) = (
        value.get("projectPath").and_then(Value::as_str),
        value.get("coordinatorId").and_then(Value::as_str),
        value.get("reportTurnId").and_then(Value::as_str),
        value.get("task").and_then(Value::as_object),
        payload.get("key").and_then(Value::as_str),
    ) else {
        return false;
    };
    let Some(task_key) = task.get("key").and_then(Value::as_str) else {
        return false;
    };
    payload.get("namespace").and_then(Value::as_str) == Some(link_namespace())
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && payload.get("tenant_id").is_none_or(|tenant| tenant == "")
        && payload.get("expected_version").and_then(Value::as_u64) == Some(0)
        && value.get("owner").and_then(Value::as_u64) == Some(owner)
        && value.get("linkedAt").and_then(Value::as_u64).is_some()
        && value.len() == 6
        && task.len() == 2
        && task
            .get("title")
            .and_then(Value::as_str)
            .is_some_and(|title| !title.is_empty())
        && !project.is_empty()
        && !coordinator.is_empty()
        && owned_link_key(owner, key)
        && key
            == format!(
                "{}{report}:{task_key}",
                link_prefix(owner, project, coordinator, digest)
            )
}

pub fn owned_read_update(
    owner: u64,
    payload: &Map<String, Value>,
    digest: impl FnOnce(&str) -> String,
) -> bool {
    let Some(head) = payload.get("value").filter(|value| value.is_object()) else {
        return false;
    };
    let scope = &head["scope"];
    let Some(project) = scope["projectPath"]
        .as_str()
        .filter(|path| !path.is_empty())
    else {
        return false;
    };
    let json_path = serde_json::to_string(project).expect("serialize project path");
    let key = format!("{owner}:{}", digest(&json_path));
    let latest = &head["latest"];
    payload.get("namespace").and_then(Value::as_str) == Some(head_namespace())
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && payload.get("tenant_id").is_none_or(|tenant| tenant == "")
        && payload.get("key").and_then(Value::as_str) == Some(key.as_str())
        && payload
            .get("expected_version")
            .and_then(Value::as_u64)
            .is_some_and(|version| version > 0)
        && scope["owner"].as_u64() == Some(owner)
        && scope["bindingRevision"]
            .as_u64()
            .is_some_and(|revision| revision > 0)
        && scope["coordinatorId"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
        && latest["turnId"].as_str().is_some_and(|id| !id.is_empty())
        && latest["ordinal"].as_u64().is_some()
        && head["readOrdinal"] == latest["ordinal"]
}

pub fn advances_read_pointer(current: &Value, proposed: &Value) -> bool {
    let (Some(current), Some(proposed)) = (current.as_object(), proposed.as_object()) else {
        return false;
    };
    let prior = current.get("readOrdinal").and_then(Value::as_i64);
    let next = proposed.get("readOrdinal").and_then(Value::as_i64);
    prior.zip(next).is_some_and(|(prior, next)| prior < next)
        && current.len() == proposed.len()
        && current
            .iter()
            .all(|(field, value)| field == "readOrdinal" || proposed.get(field) == Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorizes_attempt_config_accepts_attended_and_coordinator_wakes_and_rejects_workers() {
        let scope = ReportScope {
            owner: 1,
            project_path: "/work/alpha".into(),
            coordinator_id: "coordinator-alpha".into(),
            binding_revision: 3,
        };
        assert!(scope.authorizes_attempt_config(&json!({
            ATTEMPT_SCOPE: scope,
        })));
        assert!(!scope.authorizes_attempt_config(&json!({
            ATTEMPT_SCOPE: {
                "owner": 1,
                "projectPath": "/work/alpha",
                "coordinatorId": "coordinator-alpha",
                "bindingRevision": 2,
            },
        })));
        assert!(scope.authorizes_attempt_config(&json!({
            "sessionRole": "project_coordinator_l1",
            "projectPath": "/work/alpha/",
        })));
        assert!(scope.authorizes_attempt_config(&json!({
            "dagCoordinatorWake": true,
            "projectPath": "/work/alpha",
        })));
        // Ordinary chat without ATTEMPT_SCOPE or coordinator role fails closed.
        assert!(!scope.authorizes_attempt_config(&json!({
            "model": "deepseek",
            "projectPath": "/work/alpha",
        })));
        // Delegated workers fail closed even if they carry projectPath or role strings.
        assert!(!scope.authorizes_attempt_config(&json!({
            "sessionRole": "project_coordinator_l1",
            "_delegatedWorkerScope": {"assignmentId": "asgn-1"},
            "projectPath": "/work/alpha",
        })));
        assert!(!scope.authorizes_attempt_config(&json!({
            "sessionRole": "project_coordinator_l1",
            "dagNodeId": "node-1",
            "projectPath": "/work/alpha",
        })));
        assert!(!scope.authorizes_attempt_config(&json!({
            "sessionRole": "task_worker_l2",
            "projectPath": "/work/alpha",
        })));
        // Mismatched projectPath fails closed.
        assert!(!scope.authorizes_attempt_config(&json!({
            "sessionRole": "project_coordinator_l1",
            "projectPath": "/work/beta",
        })));
    }

    #[test]
    fn publication_authorized_attempt_accepts_unattributed_live_bound_attempt_and_rejects_workers()
    {
        let scope = ReportScope {
            owner: 1,
            project_path: "/work/alpha".into(),
            coordinator_id: "coordinator-alpha".into(),
            binding_revision: 3,
        };
        let pub_req = Publication {
            scope: scope.clone(),
            request: ReportRequest {
                kind: "progress".into(),
                title: "Status update".into(),
                message: "Verified.".into(),
                idempotency_key: "rep-1".into(),
            },
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
            task_id: "task-1".into(),
            worker_claim: WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 1,
            },
            files: Vec::new(),
        };
        // Live bound main-lane Coordinator attempt woken without explicit sessionRole
        // or ATTEMPT_SCOPE (e.g., Global Router / Watchdog / control_conversation wake)
        // must be authorized consistently with UpdateTaskProgress::authorized_attempt.
        assert!(pub_req.authorized_attempt(&json!({
            "model": "deepseek-v4.1-flash-1017",
            "projectPath": "/work/alpha",
        })));
        // Delegated workers, DAG nodes, and mismatched scopes still fail closed.
        assert!(!pub_req.authorized_attempt(&json!({
            "_delegatedWorkerScope": {"assignmentId": "asgn-1"},
            "projectPath": "/work/alpha",
        })));
        assert!(!pub_req.authorized_attempt(&json!({
            "dagNodeId": "node-1",
            "projectPath": "/work/alpha",
        })));
        assert!(!pub_req.authorized_attempt(&json!({
            "sessionRole": "task_worker_l2",
            "projectPath": "/work/alpha",
        })));
        assert!(!pub_req.authorized_attempt(&json!({
            "projectPath": "/work/beta",
        })));
        assert!(!pub_req.authorized_attempt(&json!({
            ATTEMPT_SCOPE: {
                "owner": 1,
                "projectPath": "/work/alpha",
                "coordinatorId": "coordinator-alpha",
                "bindingRevision": 2,
            },
        })));
    }

    #[test]
    fn publication_validation_error_names_invalid_kind_and_title_constraints() {
        let base = || Publication {
            scope: ReportScope {
                owner: 1,
                project_path: "/work/alpha".into(),
                coordinator_id: "coordinator-alpha".into(),
                binding_revision: 1,
            },
            request: ReportRequest {
                kind: "delivery".into(),
                title: "GPU root cause verified".into(),
                message: "All evidence verified.".into(),
                idempotency_key: "report-1".into(),
            },
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
            task_id: "task-1".into(),
            worker_claim: WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 1,
            },
            files: Vec::new(),
        };
        assert!(base().validation_error().is_none());

        let mut bad_kind = base();
        bad_kind.request.kind = "completed".into();
        let err = bad_kind.validation_error().unwrap();
        assert!(err.contains("completed"), "{err}");
        assert!(
            err.contains("progress") && err.contains("delivery"),
            "{err}"
        );

        let mut multiline = base();
        multiline.request.title = "Line 1\nLine 2".into();
        let err = multiline.validation_error().unwrap();
        assert!(err.contains("single line"), "{err}");

        let mut blank_msg = base();
        blank_msg.request.message = "   ".into();
        let err = blank_msg.validation_error().unwrap();
        assert!(err.contains("message"), "{err}");
    }
}
