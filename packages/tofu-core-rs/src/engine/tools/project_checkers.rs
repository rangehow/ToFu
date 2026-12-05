//! Owner-scoped registered checker evidence for immutable Git verification.

use super::command::execute_registered_checker_with_cancel;
use crate::engine::cancel::CancelToken;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_project::error::{ProjectError, ProjectResult};
use tofu_storage_client::{StorageError, StorageV2Client};
use tofu_turn_lifecycle::domain_batch2_ops::build_checker_result;
use tofu_turn_lifecycle::project_domain::{select_enabled_checkers, validate_checker_definition};

pub struct ProjectCheckers<'a> {
    client: &'a StorageV2Client,
    project: &'a str,
    work: &'a str,
    reason: &'a str,
    definitions: Vec<Value>,
}

impl<'a> ProjectCheckers<'a> {
    pub fn load(
        client: &'a StorageV2Client,
        project: &'a str,
        work: &'a str,
        reason: &'a str,
    ) -> ProjectResult<Self> {
        let mut checks = Self {
            client,
            project,
            work,
            reason,
            definitions: Vec::new(),
        };
        checks.definitions = checks.current_definitions()?;
        Ok(checks)
    }

    pub fn is_empty(&self) -> bool {
        self.definitions.is_empty()
    }

    fn current_definitions(&self) -> ProjectResult<Vec<Value>> {
        let payload = json!({"owner_user_id":self.client.owner_id(),"project_key":self.project});
        let projection = self
            .client
            .query("project_brain.get", payload.as_object(), None, None)
            .map_err(storage_failure)?;
        let definitions = projection["checkers"]
            .as_array()
            .ok_or_else(|| ProjectError::value("Project checker catalogue is unreadable"))?;
        select_enabled_checkers(definitions)
            .iter()
            .map(|definition| {
                validate_checker_definition(definition)
                    .map_err(|_| ProjectError::value("A registered project checker is invalid"))
            })
            .collect()
    }

    pub fn check_unchanged(&self) -> ProjectResult<()> {
        if self.current_definitions()? != self.definitions {
            return Err(ProjectError::workspace_busy(
                "Registered project checkers changed during verification",
            ));
        }
        Ok(())
    }

    pub fn run(
        &self,
        checkout: &Path,
        target: &str,
        cancel: &CancelToken,
        unchanged: impl Fn() -> ProjectResult<()>,
    ) -> ProjectResult<()> {
        let mut failed = Vec::new();
        for definition in &self.definitions {
            if cancel.is_cancelled() {
                return Err(ProjectError::aborted("Project verification was cancelled"));
            }
            let mut outcome = execute_registered_checker_with_cancel(checkout, definition, cancel);
            let integrity = unchanged();
            if integrity.is_err() {
                outcome["error"] = json!("checker changed tracked candidate sources");
            }
            if cancel.is_cancelled() {
                return Err(ProjectError::aborted("Project verification was cancelled"));
            }
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(i64::MAX as u128) as u64;
            outcome["checker_id"] = definition["checkerId"].clone();
            outcome["version"] = definition["version"].clone();
            outcome["label"] = definition["label"].clone();
            outcome["work_id"] = json!(self.work);
            outcome["reason"] = json!(self.reason);
            outcome["timestamp"] = json!(timestamp);
            let result = build_checker_result(&outcome);
            let payload = json!({
                "owner_user_id":self.client.owner_id(),"project_key":self.project,"result":result,
            });
            let identity = json!([target, payload]);
            let command = format!(
                "project-integration-checker:{:x}",
                Sha256::digest(identity.to_string().as_bytes())
            );
            self.client
                .command(
                    "project_brain.checker.result",
                    payload.as_object(),
                    Some(&command),
                    None,
                )
                .map_err(storage_failure)?;
            integrity?;
            if result["ok"] != true {
                failed.push(definition["label"].as_str().unwrap_or("checker"));
            }
        }
        if !failed.is_empty() {
            return Err(ProjectError::value(format!(
                "Registered project checkers failed: {}",
                failed.join(", ")
            )));
        }
        Ok(())
    }
}

fn storage_failure(error: StorageError) -> ProjectError {
    if error.retryable {
        ProjectError::workspace_busy("Project checker storage is temporarily unavailable")
    } else {
        ProjectError::value("Project checker evidence could not be acknowledged")
    }
}
