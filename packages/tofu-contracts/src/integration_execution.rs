//! Scope pinned by integration submission and carried by the resident job.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const JOB_KIND: &str = "project-integration";
pub const JOB_CONTRACT: &str = "tofu.project-integration-job/v1";
pub const EXECUTION_FIELD: &str = "nativeIntegration";
pub const ADVANCE_OPERATION: &str = "integration.workspace.claim_next";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubmissionCheckpoint {
    pub base_sha: String,
    pub checkpoint_sha: String,
}

impl SubmissionCheckpoint {
    pub fn apply(&self, row: &mut Value) -> Result<(), &'static str> {
        if !matches!(
            row["state"].as_str(),
            Some("running" | "checkpointed" | "quarantined" | "failed")
        ) {
            return Err("The workspace cannot capture a new submission");
        }
        if !commit_identity(&self.base_sha)
            || !commit_identity(&self.checkpoint_sha)
            || self.base_sha.len() != self.checkpoint_sha.len()
        {
            return Err("Invalid submission checkpoint identity");
        }
        row["base_sha"] = json!(self.base_sha);
        row["checkpoint_sha"] = json!(self.checkpoint_sha);
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IntegrationLease {
    pub job_id: String,
    pub worker_id: String,
    pub token: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CandidateIntent {
    pub base: String,
    pub target: String,
    pub tree: String,
    pub acceptance: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum IntegrationProgress {
    Begin,
    Prepared { intent: CandidateIntent },
    Merged { target: String },
    Quarantined { reason: String },
}

impl IntegrationProgress {
    pub fn event(&self) -> Option<(&'static str, &'static str, &str)> {
        match self {
            Self::Merged { target } => {
                Some(("merged", "Checkpoint integrated into candidate", target))
            }
            Self::Quarantined { reason } => {
                Some(("quarantined", "Checkpoint needs attention", reason))
            }
            Self::Begin | Self::Prepared { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IntegrationAdvance {
    pub lease: IntegrationLease,
    pub progress: IntegrationProgress,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IntegrationExecution {
    pub contract: String,
    pub job_id: String,
    pub owner: u64,
    pub project_path: String,
    pub work_id: String,
    pub workspace_id: u64,
    pub workspace_path: String,
    pub base_sha: String,
    pub checkpoint_sha: String,
}

impl IntegrationExecution {
    /// The authority assigns the command receipt's stable identity to this
    /// submission. A different explicit retry can queue the same checkpoint.
    pub fn from_workspace(
        row: &Value,
        command: &str,
        digest: impl Fn(&[u8]) -> String,
    ) -> Option<Self> {
        let owner = row["user_id"].as_u64().filter(|owner| *owner > 0)?;
        let workspace_id = row["id"].as_u64().filter(|id| *id > 0)?;
        let project_path = path(&row["project_root"])?;
        let workspace_path = path(&row["workspace_path"])?;
        let work_id = row["task_id"]
            .as_str()
            .filter(|id| !id.trim().is_empty() && id.chars().count() <= 512)?;
        let base_sha = oid(&row["base_sha"])?;
        let checkpoint_sha = oid(&row["checkpoint_sha"])?;
        if command.is_empty()
            || project_path == workspace_path
            || base_sha.len() != checkpoint_sha.len()
        {
            return None;
        }
        let identity = json!([
            owner,
            project_path,
            work_id,
            workspace_id,
            base_sha,
            checkpoint_sha,
            command
        ]);
        Some(Self {
            contract: JOB_CONTRACT.to_owned(),
            job_id: format!("{JOB_KIND}:{}", digest(identity.to_string().as_bytes())),
            owner,
            project_path: project_path.to_owned(),
            work_id: work_id.to_owned(),
            workspace_id,
            workspace_path: workspace_path.to_owned(),
            base_sha: base_sha.to_owned(),
            checkpoint_sha: checkpoint_sha.to_owned(),
        })
    }

    pub fn matches_workspace(&self, row: &Value, owner: u64) -> bool {
        self.contract == JOB_CONTRACT
            && self.owner == owner
            && row["user_id"] == owner
            && row["id"] == self.workspace_id
            && row["project_root"] == self.project_path
            && row["task_id"] == self.work_id
            && row["workspace_path"] == self.workspace_path
            && row["base_sha"] == self.base_sha
            && row["checkpoint_sha"] == self.checkpoint_sha
            && row["origin"][EXECUTION_FIELD]["jobId"] == self.job_id
    }

    /// Prepares only a current-generation transition. Both storage owners
    /// separately verify the worker lease and commit the returned row and event.
    pub fn advance(
        &self,
        current: &Value,
        progress: &IntegrationProgress,
    ) -> Result<Value, &'static str> {
        if !self.matches_workspace(current, self.owner) {
            return Err("Integration workspace differs from its job");
        }
        let status = current["state"]
            .as_str()
            .ok_or("Missing integration workspace state")?;
        let mut next = current.clone();
        let stored = &current["origin"][EXECUTION_FIELD]["intent"];
        match progress {
            IntegrationProgress::Begin if status == "ready" => next["state"] = json!("integrating"),
            IntegrationProgress::Begin
                if matches!(
                    status,
                    "integrating" | "merged" | "quarantined" | "discarded" | "checkpointed"
                ) => {}
            IntegrationProgress::Prepared { intent } if status == "integrating" => {
                for identity in [&intent.base, &intent.target, &intent.tree] {
                    if !commit_identity(identity) || identity.len() != self.checkpoint_sha.len() {
                        return Err("Integration intent has invalid Git identity");
                    }
                }
                let evidence = &intent.acceptance;
                if evidence["baseRevision"] != intent.base
                    || evidence["targetRevision"] != intent.target
                    || evidence["checkpointRevision"] != self.checkpoint_sha
                    || evidence["targetTree"] != intent.tree
                    || evidence["outcome"] != "passed"
                {
                    return Err("Integration intent differs from its verification evidence");
                }
                let intent = json!(intent);
                if !stored.is_null() && *stored != intent {
                    return Err("Integration candidate has already been prepared");
                }
                next["origin"][EXECUTION_FIELD]["intent"] = intent;
            }
            IntegrationProgress::Merged { target }
                if status == "integrating" && stored["target"] == *target =>
            {
                next["state"] = json!("merged");
                next["candidate_sha"] = json!(target);
                next["origin"]["acceptanceRecord"] = stored["acceptance"].clone();
                next["origin"][EXECUTION_FIELD] = json!({"jobId": self.job_id});
            }
            IntegrationProgress::Merged { target }
                if status == "merged" && current["candidate_sha"] == *target => {}
            IntegrationProgress::Quarantined { reason }
                if status == "integrating"
                    && stored.is_null()
                    && !reason.trim().is_empty()
                    && reason.chars().count() <= 4000 =>
            {
                next["state"] = json!("quarantined");
                next["error"] = json!(reason);
            }
            _ => return Err("Integration transition no longer owns the workspace"),
        }
        Ok(next)
    }
}

fn path(value: &Value) -> Option<&str> {
    value.as_str().filter(|path| {
        path.starts_with('/') && !path.contains('\0') && path.chars().count() <= 4096
    })
}

fn oid(value: &Value) -> Option<&str> {
    value.as_str().filter(|oid| commit_identity(oid))
}

fn commit_identity(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}
