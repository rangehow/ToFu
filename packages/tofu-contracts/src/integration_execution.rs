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

#[cfg(test)]
mod tests {
    use super::*;

    fn oid40(ch: char) -> String {
        std::iter::repeat_n(ch, 40).collect()
    }

    fn sample_workspace(job_id: &str, state: &str) -> Value {
        json!({
            "id": 11,
            "user_id": 7,
            "project_root": "/repo",
            "workspace_path": "/worktrees/w1",
            "task_id": "work-1",
            "base_sha": oid40('a'),
            "checkpoint_sha": oid40('b'),
            "state": state,
            "origin": {
                EXECUTION_FIELD: {"jobId": job_id}
            }
        })
    }

    #[test]
    fn submission_checkpoint_applies_only_to_mutable_states_and_matching_oids() {
        let cp = SubmissionCheckpoint {
            base_sha: oid40('a'),
            checkpoint_sha: oid40('b'),
        };
        let mut row = json!({"state": "running"});
        cp.apply(&mut row).expect("running accepts checkpoint");
        assert_eq!(row["base_sha"], oid40('a'));
        assert_eq!(row["checkpoint_sha"], oid40('b'));

        let mut merged = json!({"state": "merged"});
        assert_eq!(
            cp.apply(&mut merged).unwrap_err(),
            "The workspace cannot capture a new submission"
        );

        let mismatched = SubmissionCheckpoint {
            base_sha: oid40('a'),
            checkpoint_sha: "c".repeat(64),
        };
        assert_eq!(
            mismatched.apply(&mut row).unwrap_err(),
            "Invalid submission checkpoint identity"
        );
    }

    #[test]
    fn integration_execution_from_workspace_and_full_advance_state_machine() {
        let seed = sample_workspace("unused", "ready");
        let exec = IntegrationExecution::from_workspace(&seed, "cmd-1", |bytes| {
            format!("d{:x}", bytes.len())
        })
        .expect("builds execution from valid workspace");
        assert_eq!(exec.contract, JOB_CONTRACT);
        assert!(exec.job_id.starts_with("project-integration:"));

        // Rejects project_root == workspace_path or empty command.
        assert!(IntegrationExecution::from_workspace(&seed, "", |_| "x".into()).is_none());
        let mut same_path = seed.clone();
        same_path["workspace_path"] = json!("/repo");
        assert!(
            IntegrationExecution::from_workspace(&same_path, "cmd-1", |_| "x".into()).is_none()
        );

        // Advance: ready -> integrating (Begin), idempotent Begin, Prepared -> Merged, idempotent Merged.
        let ready = sample_workspace(&exec.job_id, "ready");
        assert!(exec.matches_workspace(&ready, 7));
        assert!(!exec.matches_workspace(&ready, 8));

        let integrating = exec
            .advance(&ready, &IntegrationProgress::Begin)
            .expect("ready -> integrating");
        assert_eq!(integrating["state"], "integrating");
        assert_eq!(
            exec.advance(&integrating, &IntegrationProgress::Begin)
                .unwrap()["state"],
            "integrating"
        );

        let target = oid40('c');
        let tree = oid40('d');
        let acceptance = json!({
            "baseRevision": oid40('a'),
            "targetRevision": target,
            "checkpointRevision": oid40('b'),
            "targetTree": tree,
            "outcome": "passed",
        });
        let intent = CandidateIntent {
            base: oid40('a'),
            target: target.clone(),
            tree: tree.clone(),
            acceptance: acceptance.clone(),
        };

        // Bad acceptance outcome rejected.
        let mut bad_intent = intent.clone();
        bad_intent.acceptance["outcome"] = json!("failed");
        assert_eq!(
            exec.advance(
                &integrating,
                &IntegrationProgress::Prepared { intent: bad_intent }
            )
            .unwrap_err(),
            "Integration intent differs from its verification evidence"
        );

        let prepared = exec
            .advance(
                &integrating,
                &IntegrationProgress::Prepared {
                    intent: intent.clone(),
                },
            )
            .expect("prepared intent stored");
        // Idempotent repeat of identical intent succeeds; conflicting intent errors.
        assert_eq!(
            exec.advance(
                &prepared,
                &IntegrationProgress::Prepared {
                    intent: intent.clone()
                }
            )
            .expect("idempotent prepared repeat succeeds"),
            prepared
        );
        let mut different = intent;
        different.target = oid40('e');
        different.acceptance["targetRevision"] = json!(oid40('e'));
        assert_eq!(
            exec.advance(
                &prepared,
                &IntegrationProgress::Prepared { intent: different }
            )
            .unwrap_err(),
            "Integration candidate has already been prepared"
        );

        // Quarantining after intent is prepared is refused.
        assert_eq!(
            exec.advance(
                &prepared,
                &IntegrationProgress::Quarantined {
                    reason: "conflict".into()
                }
            )
            .unwrap_err(),
            "Integration transition no longer owns the workspace"
        );

        // Merged commits candidate_sha, copies acceptanceRecord, and clears intent.
        let merged_progress = IntegrationProgress::Merged {
            target: target.clone(),
        };
        assert_eq!(
            merged_progress.event(),
            Some((
                "merged",
                "Checkpoint integrated into candidate",
                target.as_str()
            ))
        );
        let merged = exec.advance(&prepared, &merged_progress).expect("merged");
        assert_eq!(merged["state"], "merged");
        assert_eq!(merged["candidate_sha"], target);
        assert_eq!(merged["origin"]["acceptanceRecord"], acceptance);
        assert!(merged["origin"][EXECUTION_FIELD].get("intent").is_none());
        // Idempotent Merged replay succeeds.
        assert_eq!(
            exec.advance(&merged, &merged_progress).unwrap()["state"],
            "merged"
        );

        // Quarantining from clean integrating state succeeds and emits quarantined event.
        let q_prog = IntegrationProgress::Quarantined {
            reason: "merge conflict in src/lib.rs".into(),
        };
        assert_eq!(
            q_prog.event(),
            Some((
                "quarantined",
                "Checkpoint needs attention",
                "merge conflict in src/lib.rs"
            ))
        );
        let quarantined = exec.advance(&integrating, &q_prog).expect("quarantined");
        assert_eq!(quarantined["state"], "quarantined");
        assert_eq!(quarantined["error"], "merge conflict in src/lib.rs");
        assert_eq!(IntegrationProgress::Begin.event(), None);
    }
}
