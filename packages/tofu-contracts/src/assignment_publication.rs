//! Exact owner, grant, Turn and Git identities carried by file delivery.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const JOB_KIND: &str = "project-assignment-publication";
pub const JOB_CONTRACT: &str = "tofu.project-assignment-publication/v1";
pub const WORKSPACE_PUBLICATION_FIELD: &str = "nativeAssignmentPublication";
pub const SUBMISSION_FIELD: &str = "assignment_publication";
pub const PROGRESS_FIELD: &str = "assignment_progress";

pub fn workspace_is_pinned(origin: &Value) -> bool {
    matches!(
        origin[WORKSPACE_PUBLICATION_FIELD]["phase"].as_str(),
        Some("queued" | "applying" | "delivered")
    )
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    pub execution: AssignmentPublication,
    pub assignment_version: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    pub lease: crate::integration_execution::IntegrationLease,
    #[serde(default)]
    pub receipt: Option<WorktreeReceipt>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeReceipt {
    pub commit: String,
    pub head: String,
    pub checkpoint: String,
    #[serde(default, skip_serializing_if = "DeliveryMode::is_working_tree")]
    pub mode: DeliveryMode,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    #[default]
    WorkingTree,
    Committed,
    Unchanged,
}

impl DeliveryMode {
    pub fn is_working_tree(&self) -> bool {
        *self == Self::WorkingTree
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssignmentPublication {
    pub contract: String,
    pub job_id: String,
    pub owner: u64,
    pub project_path: String,
    pub assignment_id: String,
    pub grant_revision: u64,
    pub result_revision: u64,
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub executor_task_id: String,
    pub workspace_id: u64,
    pub work_id: String,
    pub base_sha: String,
    pub checkpoint_sha: String,
    pub write_paths: Vec<String>,
}

impl AssignmentPublication {
    /// Fixed admission identity for both authorities and the resident.
    pub fn valid(&self, owner: u64) -> bool {
        self.owner == owner
            && self.owner > 0
            && self.contract == JOB_CONTRACT
            && self
                .job_id
                .strip_prefix(JOB_KIND)
                .and_then(|suffix| suffix.strip_prefix(':'))
                .is_some_and(|digest| hex(digest, 64))
            && self.project_path.starts_with('/')
            && self.project_path.chars().count() <= 4096
            && !self.project_path.contains('\0')
            && [self.grant_revision, self.result_revision, self.workspace_id]
                .into_iter()
                .all(|revision| revision > 0 && revision <= i64::MAX as u64)
            && [
                &self.assignment_id,
                &self.conversation_id,
                &self.turn_id,
                &self.attempt_id,
                &self.executor_task_id,
                &self.work_id,
            ]
            .into_iter()
            .all(|id| !id.trim().is_empty() && id.chars().count() <= 256 && !id.contains('\0'))
            && self.base_sha.len() == self.checkpoint_sha.len()
            && [40, 64]
                .into_iter()
                .any(|size| hex(&self.base_sha, size) && hex(&self.checkpoint_sha, size))
            && self.write_paths.len() <= 32
            && self
                .write_paths
                .iter()
                .all(|path| !path.is_empty() && path.chars().count() <= 1024)
    }

    pub fn matches_reviewed_assignment(&self, assignment: &Value) -> bool {
        assignment["id"] == self.assignment_id
            && assignment["grant"]["owner"] == self.owner
            && assignment["grant"]["revision"] == self.grant_revision
            && assignment["grant"]["revoked"] == false
            && assignment["request"]["projectPath"] == self.project_path
            && assignment["request"]["recipientId"] == self.conversation_id
            && assignment["request"]["profile"]["mode"] == "files"
            && assignment["request"]["profile"]["writePaths"] == json!(self.write_paths)
            && assignment["execution"]["attemptId"] == self.attempt_id
            && assignment["execution"]["turnId"] == self.turn_id
            && (assignment["execution"]["taskId"] == self.work_id
                || (assignment["execution"]["taskId"].is_null()
                    && self.work_id == self.executor_task_id))
            && assignment["review"]["decision"] == "accept"
            && assignment["review"]["resultRevision"] == self.result_revision
    }

    pub fn matches_approval(&self, assignment: &Value) -> bool {
        self.matches_reviewed_assignment(assignment)
            && assignment["publication"]["grantRevision"] == self.grant_revision
            && assignment["publication"]["resultRevision"] == self.result_revision
            && assignment["publication"]["checkpointSha"] == self.checkpoint_sha
            && assignment["publication"]["subject"] == Value::String(self.owner.to_string())
    }

    pub fn matches_workspace(&self, row: &Value) -> bool {
        let origin = &row["origin"];
        let binding = &origin["_projectDispatchAdmission"];
        let delivery = &origin["delivery"];
        row["id"] == self.workspace_id
            && row["user_id"] == self.owner
            && row["project_root"] == self.project_path
            && row["task_id"] == self.work_id
            && row["base_sha"] == self.base_sha
            && row["checkpoint_sha"] == self.checkpoint_sha
            && binding["owner"] == self.owner
            && binding["projectPath"] == self.project_path
            && binding["assignmentId"] == self.assignment_id
            && binding["revision"] == self.grant_revision
            && binding["recipientId"] == self.conversation_id
            && delivery["taskOutcome"] == "completed"
            && (delivery["executorTaskId"] == self.executor_task_id
                || (delivery["executorTaskId"].is_null() && self.work_id == self.executor_task_id))
            && (delivery["checkpointSha"] == self.checkpoint_sha
                || delivery["checkpointSha"].is_null())
    }

    pub fn matches_execution(&self, attempt: &Value, turn: &Value) -> bool {
        let admission = &attempt["config"]["_projectDispatchAdmission"];
        attempt["attemptId"] == self.attempt_id
            && attempt["turnId"] == self.turn_id
            && attempt["conversationId"] == self.conversation_id
            && attempt["taskId"] == self.executor_task_id
            && attempt["status"] == "completed"
            && turn["turnId"] == self.turn_id
            && turn["conversationId"] == self.conversation_id
            && turn["currentAttemptId"] == self.attempt_id
            && turn["actor"] == "assistant"
            && crate::project_dispatch::result_revision(turn) == Some(self.result_revision)
            && admission["owner"] == self.owner
            && admission["tenant"].as_str().unwrap_or_default().is_empty()
            && admission["projectPath"] == self.project_path
            && admission["assignmentId"] == self.assignment_id
            && admission["recipientId"] == self.conversation_id
            && admission["revision"] == self.grant_revision
    }

    pub fn ready_workspace(&self, row: &Value) -> bool {
        let delivery = &row["origin"]["delivery"];
        self.matches_workspace(row)
            && matches!(
                row["state"].as_str(),
                Some("running" | "checkpointed" | "quarantined" | "failed")
            )
            && (matches!(delivery["state"].as_str(), Some("pending" | "blocked"))
                || (delivery["state"] == "failed"
                    && delivery["retry"]["condition"] == "validation_inputs_changed"))
    }

    pub fn no_unsettled_effects(&self, assignment: &Value) -> bool {
        const CONTRACT: &str = include_str!("../../../contracts/project_dispatch_v1.schema.json");
        static TERMINAL: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        let terminal = TERMINAL.get_or_init(|| {
            serde_json::from_str::<Value>(CONTRACT).expect("valid dispatch contract")
                ["terminalToolPhases"]
                .clone()
        });
        assignment["modelAttempts"]
            .as_array()
            .is_none_or(|rows| rows.iter().all(|row| row["phase"] != "dispatch_intent"))
            && assignment["toolAttempts"].as_array().is_none_or(|rows| {
                rows.iter().all(|row| {
                    terminal
                        .as_array()
                        .expect("dispatch terminal phases")
                        .contains(&row["phase"])
                })
            })
    }

    pub fn matches_receipt(&self, receipt: &WorktreeReceipt) -> bool {
        receipt.checkpoint == self.checkpoint_sha
            && hex(&receipt.commit, self.checkpoint_sha.len())
            && hex(&receipt.head, self.checkpoint_sha.len())
    }

    /// Storage supplies a live approval check for a still-queued job. A
    /// prepared filesystem effect remains recoverable through its exact receipt.
    pub fn advance_origin(
        &self,
        workspace: &Value,
        receipt: Option<&WorktreeReceipt>,
        approved: bool,
        now_ms: u64,
    ) -> Result<Option<Value>, &'static str> {
        let marker = &workspace["origin"][WORKSPACE_PUBLICATION_FIELD];
        if !self.matches_workspace(workspace) || marker["jobId"] != self.job_id {
            return Err("File publication workspace generation changed");
        }
        let phase = marker["phase"]
            .as_str()
            .ok_or("File publication phase is missing")?;
        let mut origin = workspace["origin"].clone();
        if let Some(receipt) = receipt {
            if !self.matches_receipt(receipt) {
                return Err("File publication Git receipt escaped its checkpoint");
            }
            if phase == "delivered" && marker["receipt"] == json!(receipt) {
                return Ok(None);
            }
            if phase != "applying" {
                return Err("File publication has no authorized Git effect");
            }
            origin[WORKSPACE_PUBLICATION_FIELD]["phase"] = json!("delivered");
            origin[WORKSPACE_PUBLICATION_FIELD]["receipt"] = json!(receipt);
            origin["delivery"]["state"] = json!("delivered");
            origin["delivery"]["publicationMode"] = if receipt.mode.is_working_tree() {
                json!("working_tree")
            } else {
                json!("committed")
            };
            origin["delivery"]["headSha"] = json!(receipt.head);
            origin["delivery"]["targetSha"] = if receipt.mode == DeliveryMode::Unchanged {
                origin["delivery"]["phase"] = json!("no_changes");
                json!(receipt.head)
            } else {
                json!(receipt.commit)
            };
            origin["delivery"]["updatedAt"] = json!(now_ms as f64 / 1000.0);
        } else if phase == "queued" {
            if approved && self.ready_workspace(workspace) {
                origin[WORKSPACE_PUBLICATION_FIELD]["phase"] = json!("applying");
            } else {
                origin[WORKSPACE_PUBLICATION_FIELD]["phase"] = json!("cancelled");
                origin["delivery"]["state"] = json!("closed");
                origin["delivery"]["reason"] = json!("project_publication_closed");
            }
        } else {
            return Ok(None);
        }
        Ok(Some(origin))
    }

    pub fn durable_key(&self, digest: impl Fn(&[u8]) -> String) -> String {
        let identity = json!([
            self.owner,
            self.project_path,
            self.assignment_id,
            self.grant_revision,
            self.result_revision,
            self.attempt_id,
            self.workspace_id,
            self.base_sha,
            self.checkpoint_sha,
            self.write_paths
        ]);
        format!("{JOB_KIND}:{}", digest(identity.to_string().as_bytes()))
    }
}

/// The existing immutable approval shared by browser and storage.
pub fn authorize_file_publication(
    assignment: &Value,
    grant_revision: i64,
    result_revision: i64,
    checkpoint: &str,
    subject: &str,
    now: f64,
) -> Result<Value, &'static str> {
    let rev_note = assignment["review"]
        .get("note")
        .cloned()
        .unwrap_or_else(|| json!(""));
    let expected_review =
        json!({"decision":"accept","note":rev_note,"resultRevision":result_revision});
    if assignment["request"]["profile"]["mode"] != "files"
        || assignment["grant"]["revoked"] != false
        || assignment["grant"]["revision"] != grant_revision
        || assignment["execution"].is_null()
        || assignment["review"] != expected_review
    {
        return Err("Publication requires an accepted exact completed file-task result");
    }
    let previous = &assignment["publication"];
    if !previous.is_null() {
        if previous["resultRevision"] != result_revision
            || previous["grantRevision"] != grant_revision
            || previous["checkpointSha"] != checkpoint
            || previous["subject"] != subject
        {
            return Err("Publication authorization is immutable");
        }
        return Ok(assignment.clone());
    }
    let mut updated = assignment.clone();
    updated["publication"] = json!({
        "resultRevision":result_revision, "grantRevision":grant_revision,
        "checkpointSha":checkpoint, "subject":subject, "requestedAt":now,
    });
    Ok(updated)
}

fn hex(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_str(ch: char, len: usize) -> String {
        std::iter::repeat_n(ch, len).collect()
    }

    fn sample_pub() -> AssignmentPublication {
        AssignmentPublication {
            contract: JOB_CONTRACT.into(),
            job_id: format!("{JOB_KIND}:{}", hex_str('a', 64)),
            owner: 7,
            project_path: "/repo".into(),
            assignment_id: "asgn-1".into(),
            grant_revision: 2,
            result_revision: 3,
            conversation_id: "worker-1".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
            executor_task_id: "exec-1".into(),
            workspace_id: 9,
            work_id: "work-1".into(),
            base_sha: hex_str('1', 40),
            checkpoint_sha: hex_str('2', 40),
            write_paths: vec!["src/lib.rs".into()],
        }
    }

    fn sample_workspace(pub_req: &AssignmentPublication, phase: &str) -> Value {
        json!({
            "id": pub_req.workspace_id,
            "user_id": pub_req.owner,
            "project_root": pub_req.project_path,
            "task_id": pub_req.work_id,
            "base_sha": pub_req.base_sha,
            "checkpoint_sha": pub_req.checkpoint_sha,
            "state": "checkpointed",
            "origin": {
                "_projectDispatchAdmission": {
                    "owner": pub_req.owner,
                    "projectPath": pub_req.project_path,
                    "assignmentId": pub_req.assignment_id,
                    "revision": pub_req.grant_revision,
                    "recipientId": pub_req.conversation_id,
                },
                "delivery": {
                    "taskOutcome": "completed",
                    "executorTaskId": pub_req.executor_task_id,
                    "checkpointSha": pub_req.checkpoint_sha,
                    "state": "pending",
                },
                WORKSPACE_PUBLICATION_FIELD: {
                    "jobId": pub_req.job_id,
                    "phase": phase,
                }
            }
        })
    }

    #[test]
    fn publication_validation_key_derivation_and_pinning_checks() {
        let mut p = sample_pub();
        assert!(p.valid(7));
        assert!(!p.valid(8));
        assert!(!p.valid(0));

        // Mismatched SHA length (40 vs 64) or bad path rejected.
        p.checkpoint_sha = hex_str('2', 64);
        assert!(!p.valid(7));
        p = sample_pub();
        p.project_path = "relative/path".into();
        assert!(!p.valid(7));
        p = sample_pub();
        p.write_paths = (0..33).map(|i| format!("f{i}")).collect();
        assert!(!p.valid(7));

        let key = sample_pub().durable_key(|_| hex_str('f', 64));
        assert_eq!(key, format!("{JOB_KIND}:{}", hex_str('f', 64)));

        assert!(workspace_is_pinned(
            &json!({WORKSPACE_PUBLICATION_FIELD: {"phase": "queued"}})
        ));
        assert!(workspace_is_pinned(
            &json!({WORKSPACE_PUBLICATION_FIELD: {"phase": "applying"}})
        ));
        assert!(workspace_is_pinned(
            &json!({WORKSPACE_PUBLICATION_FIELD: {"phase": "delivered"}})
        ));
        assert!(!workspace_is_pinned(
            &json!({WORKSPACE_PUBLICATION_FIELD: {"phase": "cancelled"}})
        ));
        assert!(!workspace_is_pinned(&json!({})));
    }

    #[test]
    fn authorization_matching_and_unsettled_effect_guards() {
        let p = sample_pub();
        let assignment = json!({
            "id": p.assignment_id,
            "grant": {"owner": 7, "revision": 2, "revoked": false},
            "request": {
                "projectPath": "/repo",
                "recipientId": "worker-1",
                "profile": {"mode": "files", "writePaths": ["src/lib.rs"]}
            },
            "execution": {"attemptId": "att-1", "turnId": "turn-1", "taskId": "work-1"},
            "review": {"decision": "accept", "note": "LGTM", "resultRevision": 3},
            "publication": null,
            "modelAttempts": [{"phase": "settled"}],
            "toolAttempts": [{"phase": "executor_returned"}],
        });
        assert!(p.matches_reviewed_assignment(&assignment));
        assert!(!p.matches_approval(&assignment));
        assert!(p.no_unsettled_effects(&assignment));

        // Pending dispatch_intent fails no_unsettled_effects.
        let mut unsettled = assignment.clone();
        unsettled["modelAttempts"] = json!([{"phase": "dispatch_intent"}]);
        assert!(!p.no_unsettled_effects(&unsettled));

        // authorize_file_publication attaches immutable approval and allows exact idempotent replay.
        let approved =
            authorize_file_publication(&assignment, 2, 3, &p.checkpoint_sha, "7", 1234.0)
                .expect("authorizes cleanly");
        assert!(p.matches_approval(&approved));
        assert_eq!(
            authorize_file_publication(&approved, 2, 3, &p.checkpoint_sha, "7", 9999.0).unwrap(),
            approved
        );
        assert_eq!(
            authorize_file_publication(&approved, 2, 3, &hex_str('9', 40), "7", 9999.0)
                .unwrap_err(),
            "Publication authorization is immutable"
        );
        assert_eq!(
            authorize_file_publication(&assignment, 99, 3, &p.checkpoint_sha, "7", 1234.0)
                .unwrap_err(),
            "Publication requires an accepted exact completed file-task result"
        );
    }

    #[test]
    fn advance_origin_state_machine_transitions_and_receipt_guards() {
        let p = sample_pub();
        let mut ws = sample_workspace(&p, "queued");
        assert!(p.ready_workspace(&ws));

        // Approved queued -> applying.
        let applying_origin = p
            .advance_origin(&ws, None, true, 1000)
            .expect("queued -> applying ok")
            .expect("origin changed");
        assert_eq!(
            applying_origin[WORKSPACE_PUBLICATION_FIELD]["phase"],
            "applying"
        );

        // Unapproved queued -> cancelled/closed.
        let cancelled_origin = p
            .advance_origin(&ws, None, false, 1000)
            .expect("queued -> cancelled ok")
            .expect("origin changed");
        assert_eq!(
            cancelled_origin[WORKSPACE_PUBLICATION_FIELD]["phase"],
            "cancelled"
        );
        assert_eq!(cancelled_origin["delivery"]["state"], "closed");

        // Receipt while still queued is rejected.
        let receipt = WorktreeReceipt {
            commit: hex_str('3', 40),
            head: hex_str('4', 40),
            checkpoint: p.checkpoint_sha.clone(),
            mode: DeliveryMode::Committed,
        };
        assert_eq!(
            p.advance_origin(&ws, Some(&receipt), true, 2000)
                .unwrap_err(),
            "File publication has no authorized Git effect"
        );

        // Receipt with mismatched checkpoint is rejected.
        ws["origin"] = applying_origin;
        let bad_receipt = WorktreeReceipt {
            commit: receipt.commit.clone(),
            head: receipt.head.clone(),
            checkpoint: hex_str('9', 40),
            mode: DeliveryMode::Committed,
        };
        assert_eq!(
            p.advance_origin(&ws, Some(&bad_receipt), true, 2000)
                .unwrap_err(),
            "File publication Git receipt escaped its checkpoint"
        );

        // Applying + valid receipt -> delivered, and exact replay returns Ok(None).
        let delivered_origin = p
            .advance_origin(&ws, Some(&receipt), true, 2000)
            .expect("applying -> delivered ok")
            .expect("origin updated");
        assert_eq!(
            delivered_origin[WORKSPACE_PUBLICATION_FIELD]["phase"],
            "delivered"
        );
        assert_eq!(delivered_origin["delivery"]["publicationMode"], "committed");
        assert_eq!(delivered_origin["delivery"]["targetSha"], receipt.commit);

        ws["origin"] = delivered_origin;
        assert_eq!(
            p.advance_origin(&ws, Some(&receipt), true, 3000).unwrap(),
            None
        );

        // Unchanged delivery mode sets phase=no_changes and targetSha=head.
        let mut ws_unchanged = sample_workspace(&p, "applying");
        let unchanged_receipt = WorktreeReceipt {
            mode: DeliveryMode::Unchanged,
            ..receipt
        };
        let unchanged_origin = p
            .advance_origin(&ws_unchanged, Some(&unchanged_receipt), true, 4000)
            .unwrap()
            .unwrap();
        assert_eq!(unchanged_origin["delivery"]["phase"], "no_changes");
        assert_eq!(
            unchanged_origin["delivery"]["targetSha"],
            unchanged_receipt.head
        );

        // Mismatched jobId rejected.
        ws_unchanged["origin"][WORKSPACE_PUBLICATION_FIELD]["jobId"] = json!("wrong-job");
        assert_eq!(
            p.advance_origin(&ws_unchanged, None, true, 4000)
                .unwrap_err(),
            "File publication workspace generation changed"
        );
    }
}
