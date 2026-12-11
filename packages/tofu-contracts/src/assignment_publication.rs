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
