//! Owner-scoped Coordinator board write envelope and record transition checks.

use crate::coordinator_report::{ReportScope, WorkerClaim};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

pub const WRITE: &str = "coordinator_board_write";
pub const CAPABILITY: &str = "ownerScopedCoordinatorBoardWrites";
pub const CONFLICT: &str =
    "The Coordinator board or binding changed; read the current board before editing";

pub fn contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/project_coordination_v1.schema.json"
        ))
        .expect("project coordination contract")
    })
}

pub fn namespace() -> &'static str {
    contract()["taskProgress"]["namespace"]
        .as_str()
        .expect("board namespace")
}

pub fn history_namespace() -> &'static str {
    contract()["taskProgress"]["historyNamespace"]
        .as_str()
        .expect("board history namespace")
}

pub fn head_key(scope: &ReportScope, digest: impl FnOnce(&str) -> String) -> String {
    crate::coordinator_report::head_key(scope.owner, &scope.project_path, digest)
}

pub fn history_prefix(scope: &ReportScope, digest: impl FnOnce(&str) -> String) -> String {
    let identity = format!(
        "[{}, {}, {}]",
        json!(scope.project_path),
        json!(scope.coordinator_id),
        scope.binding_revision
    );
    format!("{}:{}:", scope.owner, digest(&identity))
}

fn history_key(key: &str) -> bool {
    key.len() == 32
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Write {
    pub scope: ReportScope,
    pub turn_id: String,
    pub attempt_id: String,
    pub task_id: String,
    pub worker_claim: WorkerClaim,
    pub expected_version: u64,
    pub head: Value,
}

pub fn from_payload(
    payload: &Map<String, Value>,
    digest: impl FnOnce(&str) -> String,
) -> Option<Write> {
    let write: Write = serde_json::from_value(payload.get(WRITE)?.clone()).ok()?;
    (write.valid()
        && payload["namespace"] == namespace()
        && payload["key"] == head_key(&write.scope, digest)
        && payload["user_id"] == write.scope.owner
        && payload["expected_version"] == write.expected_version)
        .then_some(write)
}

impl Write {
    pub fn valid(&self) -> bool {
        let board = &self.head["board"];
        self.scope.owner > 0
            && self.scope.binding_revision > 0
            && [
                &self.scope.project_path,
                &self.scope.coordinator_id,
                &self.turn_id,
                &self.attempt_id,
                &self.task_id,
                &self.worker_claim.worker_id,
            ]
            .iter()
            .all(|id| !id.trim().is_empty())
            && (1..=i64::MAX as u64).contains(&self.worker_claim.fencing_token)
            && self.expected_version < i64::MAX as u64
            && self.head["scope"] == json!(self.scope)
            && board["revision"]
                .as_u64()
                .is_some_and(|revision| (1..=i64::MAX as u64).contains(&revision))
            && board["updatedAt"]
                .as_u64()
                .is_some_and(|updated| updated <= i64::MAX as u64)
            && board["summary"].is_string()
            && board["tasks"]
                .as_array()
                .zip(self.head["taskKeys"].as_array())
                .is_some_and(|(tasks, keys)| {
                    let mut seen = HashSet::new();
                    keys.len() == tasks.len()
                        && keys.iter().all(|key| {
                            key.as_str()
                                .is_some_and(|key| history_key(key) && seen.insert(key))
                        })
                })
            && history_delta(&self.head, &self.scope).is_some()
    }

    /// Whether the attempt config may act under this board scope.
    ///
    /// Every authority reaches this only after `current_main_attempt` proved the attempt
    /// *is* the conversation's live main-lane attempt (running, dispatched by the
    /// `conversation_executor` for this Turn), so a config without wake provenance is
    /// authorised by that storage proof — the same identity the engine resolves, which no
    /// caller can invent. A worker or DAG-node config stays refused.
    pub fn authorized_attempt(&self, config: &Value) -> bool {
        self.scope.authorizes_live_turn(config, true)
    }

    pub fn prior_scope(
        &self,
        old: &Value,
        version: u64,
    ) -> Result<Option<ReportScope>, &'static str> {
        if version != self.expected_version {
            return Err(CONFLICT);
        }
        let previous: Option<ReportScope> = if version == 0 {
            None
        } else {
            let scope: ReportScope =
                serde_json::from_value(old["scope"].clone()).map_err(|_| CONFLICT)?;
            if scope.owner != self.scope.owner
                || scope.project_path != self.scope.project_path
                || scope.binding_revision > self.scope.binding_revision
                || (scope.binding_revision == self.scope.binding_revision
                    && scope.coordinator_id != self.scope.coordinator_id)
                || history_delta(old, &scope).is_none()
            {
                return Err(CONFLICT);
            }
            Some(scope)
        };
        let previous_revision = if previous
            .as_ref()
            .is_some_and(|scope| scope.binding_revision == self.scope.binding_revision)
        {
            if self.head["board"]["updatedAt"].as_u64() <= old["board"]["updatedAt"].as_u64() {
                return Err(CONFLICT);
            }
            old["board"]["revision"].as_u64().ok_or(CONFLICT)?
        } else {
            0
        };
        if previous_revision.checked_add(1) != self.head["board"]["revision"].as_u64() {
            return Err(CONFLICT);
        }
        Ok(previous)
    }
}

pub fn history_delta<'a>(head: &'a Value, scope: &ReportScope) -> Option<&'a [Value]> {
    let delta = match head.get("historyDelta") {
        Some(delta) => delta.as_array()?.as_slice(),
        None => &[],
    };
    let revision = head["board"]["revision"].as_u64()?;
    let scope = json!(scope);
    let mut seen = HashSet::new();
    delta
        .iter()
        .all(|row| {
            row["scope"] == scope
                && row["key"]
                    .as_str()
                    .is_some_and(|key| history_key(key) && seen.insert(key))
                && row["changedRevision"]
                    .as_u64()
                    .is_some_and(|changed| (1..=revision).contains(&changed))
        })
        .then_some(delta)
}

/// Older deltas never replace a newer index entry. A same-revision copy may
/// have acquired display translation after its board transaction.
pub fn already_indexed(stored: &Value, delta: &Value) -> Result<bool, &'static str> {
    if stored.is_null() {
        return Ok(false);
    }
    let stored_revision = stored["changedRevision"].as_u64().ok_or(CONFLICT)?;
    let delta_revision = delta["changedRevision"].as_u64().ok_or(CONFLICT)?;
    if stored["scope"] != delta["scope"] || stored["key"] != delta["key"] {
        return Err(CONFLICT);
    }
    if stored_revision == delta_revision {
        let mut document = stored.as_object().ok_or(CONFLICT)?.clone();
        document.remove("translation");
        let mut candidate = delta.as_object().ok_or(CONFLICT)?.clone();
        candidate.remove("translation");
        if document != candidate {
            return Err(CONFLICT);
        }
    }
    Ok(stored_revision >= delta_revision)
}
