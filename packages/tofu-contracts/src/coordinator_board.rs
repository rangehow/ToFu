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

#[cfg(test)]
mod tests {
    use super::*;

    fn hex32(ch: char) -> String {
        std::iter::repeat_n(ch, 32).collect()
    }

    fn sample_scope(binding_revision: u64, coordinator: &str) -> ReportScope {
        ReportScope {
            owner: 7,
            project_path: "/repo".into(),
            coordinator_id: coordinator.into(),
            binding_revision,
        }
    }

    fn sample_head(scope: &ReportScope, revision: u64, updated_at: u64) -> Value {
        json!({
            "scope": scope,
            "board": {
                "revision": revision,
                "updatedAt": updated_at,
                "summary": "In progress",
                "tasks": [{"title": "Task A", "status": "pending"}],
            },
            "taskKeys": [hex32('a')],
            "historyDelta": [{
                "scope": scope,
                "key": hex32('a'),
                "changedRevision": revision,
                "title": "Task A",
            }]
        })
    }

    fn sample_write(
        scope: &ReportScope,
        expected_version: u64,
        revision: u64,
        updated_at: u64,
    ) -> Write {
        Write {
            scope: scope.clone(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
            task_id: "task-1".into(),
            worker_claim: WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 3,
            },
            expected_version,
            head: sample_head(scope, revision, updated_at),
        }
    }

    #[test]
    fn payload_parsing_validation_and_keys_enforce_exact_scope() {
        assert!(!namespace().is_empty());
        assert!(!history_namespace().is_empty());

        let scope = sample_scope(2, "coordinator-1");
        let hkey = head_key(&scope, |s| format!("h{}", s.len()));
        let prefix = history_prefix(&scope, |s| format!("p{}", s.len()));
        assert!(prefix.starts_with("7:p"));

        let write = sample_write(&scope, 0, 1, 1000);
        assert!(write.valid());

        let payload = json!({
            "namespace": namespace(),
            "key": hkey,
            "user_id": 7,
            "expected_version": 0,
            WRITE: write,
        })
        .as_object()
        .unwrap()
        .clone();
        let parsed = from_payload(&payload, |s| format!("h{}", s.len())).expect("valid payload");
        assert_eq!(json!(parsed.scope), json!(scope));

        // Wrong owner rejected.
        let mut wrong_owner = payload;
        wrong_owner.insert("user_id".into(), json!(8));
        assert!(from_payload(&wrong_owner, |s| format!("h{}", s.len())).is_none());

        // Duplicate taskKeys or changedRevision > board.revision invalidates Write.
        let mut dup_keys = sample_write(&scope, 0, 1, 1000);
        dup_keys.head["board"]["tasks"] = json!([{"title": "A"}, {"title": "B"}]);
        dup_keys.head["taskKeys"] = json!([hex32('a'), hex32('a')]);
        assert!(!dup_keys.valid());

        let mut future_delta = sample_write(&scope, 0, 1, 1000);
        future_delta.head["historyDelta"][0]["changedRevision"] = json!(2);
        assert!(!future_delta.valid());
    }

    #[test]
    fn prior_scope_enforces_monotonic_revisions_timestamps_and_binding_generations() {
        let scope1 = sample_scope(2, "coordinator-1");
        let first = sample_write(&scope1, 0, 1, 1000);
        assert!(first.prior_scope(&Value::Null, 0).unwrap().is_none());
        assert_eq!(first.prior_scope(&Value::Null, 1).err(), Some(CONFLICT));

        // Second write under same binding requires revision == prev + 1 and strictly higher updatedAt.
        let second = sample_write(&scope1, 1, 2, 1001);
        assert_eq!(
            json!(second.prior_scope(&first.head, 1).unwrap()),
            json!(Some(scope1.clone()))
        );

        let same_time = sample_write(&scope1, 1, 2, 1000);
        assert_eq!(same_time.prior_scope(&first.head, 1).err(), Some(CONFLICT));

        let skipped_rev = sample_write(&scope1, 1, 3, 1001);
        assert_eq!(
            skipped_rev.prior_scope(&first.head, 1).err(),
            Some(CONFLICT)
        );

        // Newer binding_revision resets board revision to 1 and allows a new coordinator.
        let scope2 = sample_scope(3, "coordinator-2");
        let rebind = sample_write(&scope2, 1, 1, 900);
        assert_eq!(
            json!(rebind.prior_scope(&first.head, 1).unwrap()),
            json!(Some(scope1))
        );

        // Regressing binding_revision is refused.
        let old_binding = sample_write(&sample_scope(1, "coordinator-0"), 1, 1, 2000);
        assert_eq!(
            old_binding.prior_scope(&first.head, 1).err(),
            Some(CONFLICT)
        );
    }

    #[test]
    fn already_indexed_ignores_display_translation_and_rejects_divergent_same_revision() {
        let scope = sample_scope(2, "coordinator-1");
        let delta = json!({
            "scope": scope,
            "key": hex32('a'),
            "changedRevision": 3,
            "title": "Task A",
        });

        assert!(!already_indexed(&Value::Null, &delta).unwrap());

        let mut same_with_translation = delta.clone();
        same_with_translation["translation"] = json!("任务A");
        assert!(already_indexed(&same_with_translation, &delta).unwrap());

        let mut newer = delta.clone();
        newer["changedRevision"] = json!(4);
        assert!(already_indexed(&newer, &delta).unwrap());

        let mut older = delta.clone();
        older["changedRevision"] = json!(2);
        assert!(!already_indexed(&older, &delta).unwrap());

        let mut divergent = delta.clone();
        divergent["title"] = json!("Mutated");
        assert_eq!(already_indexed(&divergent, &delta).unwrap_err(), CONFLICT);
    }
}
