//! Verified updates to stable and canonical-history integration refs.

use super::{
    checked_oid, direct_revision, git, integration_gates, lane_err, lanes_git, revision,
    CandidateTransaction, CANDIDATE, STABLE,
};
use crate::error::{ProjectError, ProjectResult};
use crate::git_lanes_engine::integration_porcelain;
use crate::workspace_meta::da_gate_record;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

const STABLE_EVIDENCE: &str = "refs/tofu/integration-evidence/stable";
const RECONCILE_EVIDENCE: &str = "refs/tofu/integration-evidence/reconciled-head";

#[derive(Clone, Copy, Debug)]
pub enum IntegrationRefAction {
    Promote { acknowledge_head_divergence: bool },
    ReconcileHead,
}

pub fn update_integration_refs(
    project: &Path,
    action: IntegrationRefAction,
    observed_at: impl FnOnce() -> u64,
    verify: impl FnOnce(&CandidateTransaction, &str, &str, Option<&str>) -> ProjectResult<()>,
) -> ProjectResult<Value> {
    // Prepare and run slow verification without holding the shared repository
    // lease; reacquire the exclusive lease strictly for the final CAS checks
    // and ref updates.
    let transaction = CandidateTransaction::open_read(project)?;
    let root = &transaction.root;
    let head = revision(root, "HEAD")?.ok_or_else(|| lane_err("Canonical checkout has no HEAD"))?;
    let candidate = &transaction.base;
    let stable_ref = direct_revision(root, STABLE)?;
    let stable = stable_ref.as_ref().unwrap_or(&head);
    let reconcile = matches!(action, IntegrationRefAction::ReconcileHead);
    let head_diverged = !transaction.is_ancestor(&head, candidate)?
        && !transaction.is_ancestor(candidate, &head)?;
    let default_reply = json!({
        "ok":true,"changed":false,"headSha":head,"candidateSha":candidate,
        "stableSha":stable,"headDiverged":head_diverged,
    });
    let (base, target, evidence_ref) = match action {
        IntegrationRefAction::Promote {
            acknowledge_head_divergence,
        } => {
            if candidate == stable {
                return Ok(default_reply);
            }
            if transaction.before.is_none() || !transaction.is_ancestor(stable, candidate)? {
                return Err(ProjectError::workspace_busy(
                    "Stable promotion requires a fast-forward",
                ));
            }
            if head_diverged && !acknowledge_head_divergence {
                return Err(ProjectError::workspace_busy(
                    "Canonical HEAD divergence requires acknowledgment",
                ));
            }
            (stable.as_str(), candidate.clone(), STABLE_EVIDENCE)
        }
        IntegrationRefAction::ReconcileHead => {
            transaction.require_clean_checkout()?;
            if stable_ref.is_some() && !transaction.is_ancestor(stable, candidate)? {
                return Err(ProjectError::workspace_busy(
                    "Stable is outside the candidate history",
                ));
            }
            if transaction.is_ancestor(&head, candidate)? {
                let mut reply = default_reply;
                reply["headAlreadyContained"] = json!(true);
                return Ok(reply);
            }
            (
                candidate.as_str(),
                transaction.merge_canonical_head(&head)?,
                RECONCILE_EVIDENCE,
            )
        }
    };
    let gates = integration_gates(root, &transaction.common)?;
    let integration = gates.get("tofu.integrationtestcommand");
    let command = if reconcile {
        integration
    } else {
        gates
            .get("tofu.integrationstabletestcommand")
            .or(integration)
    };
    verify(&transaction, base, &target, command.map(String::as_str))?;
    let tree = revision(root, &format!("{target}^{{tree}}"))?
        .ok_or_else(|| lane_err("Verified target tree is missing"))?;
    let evidence = da_gate_record(
        base,
        &target,
        &tree,
        command.map(String::as_str).unwrap_or_default(),
        true,
        &json!(observed_at()),
        "passed",
        if command.is_some() {
            "passed"
        } else {
            "not_run"
        },
    )?;
    let encoded = evidence.to_string();
    let object = lanes_git(
        root,
        &["hash-object", "-w", "--stdin"],
        &HashMap::new(),
        &[],
        "",
        Some(encoded.as_bytes()),
        true,
    )?
    .stdout_str();
    let object = checked_oid(object.trim())?;
    let absent = "0".repeat(object.len());
    let expected_stable = stable_ref.as_deref().unwrap_or(&absent);

    // Short critical section: linearize shared ref CAS against concurrent
    // candidate/stable publishers.
    let publish_tx = CandidateTransaction::open_blocking(project)?;
    if integration_gates(&publish_tx.root, &publish_tx.common)? != gates {
        return Err(ProjectError::workspace_busy(
            "Git gate policy changed during verification",
        ));
    }
    if reconcile {
        publish_tx.require_clean_checkout()?;
    }
    if publish_tx.base != *candidate || publish_tx.before != transaction.before {
        return Err(ProjectError::workspace_busy(
            "Integration refs changed during verification",
        ));
    }
    let old_evidence =
        direct_revision(&publish_tx.root, evidence_ref)?.unwrap_or_else(|| absent.clone());
    let mut updates = format!(
        "verify HEAD {head}\noption no-deref\nupdate {evidence_ref} {object} {old_evidence}\n"
    );
    if reconcile {
        updates.push_str(&format!(
            "option no-deref\nverify {STABLE} {expected_stable}\noption no-deref\nupdate {CANDIDATE} {target} {candidate}\n"
        ));
    } else {
        updates.push_str(&format!(
            "option no-deref\nverify {CANDIDATE} {candidate}\noption no-deref\nupdate {STABLE} {target} {expected_stable}\n"
        ));
    }
    lanes_git(
        &publish_tx.root,
        &["update-ref", "--create-reflog", "--stdin"],
        &HashMap::new(),
        &[],
        "",
        Some(updates.as_bytes()),
        true,
    )
    .map_err(|_| ProjectError::workspace_busy("Integration refs changed during verification"))?;
    drop(publish_tx);
    Ok(json!({
        "ok":true,"changed":true,"headSha":head,"previousCandidateSha":candidate,
        "candidateSha":target,"stableSha":if reconcile {stable.as_str()} else {target.as_str()},
        "headDiverged":!reconcile && head_diverged,
        "mergeCommit":reconcile && target != head,"acceptanceRecord":evidence,
    }))
}

impl CandidateTransaction {
    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> ProjectResult<bool> {
        checked_oid(ancestor)?;
        checked_oid(descendant)?;
        match git(
            &self.root,
            &["merge-base", "--is-ancestor", ancestor, descendant],
            false,
        )?
        .code
        {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(lane_err("Git could not verify integration ancestry")),
        }
    }

    fn require_clean_checkout(&self) -> ProjectResult<()> {
        if !integration_porcelain(&self.root)?.is_empty() {
            return Err(ProjectError::workspace_busy(
                "Reconciliation requires a clean canonical checkout",
            ));
        }
        Ok(())
    }

    fn merge_canonical_head(&self, head: &str) -> ProjectResult<String> {
        checked_oid(head)?;
        if self.is_ancestor(&self.base, head)? {
            return Ok(head.to_owned());
        }
        let merged = git(
            &self.root,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "-z",
                &self.base,
                head,
            ],
            false,
        )?;
        if merged.code == 1 {
            return Err(ProjectError::workspace_busy(
                "Canonical HEAD has conflicts with the candidate",
            ));
        }
        let tree = std::str::from_utf8(&merged.stdout)
            .ok()
            .and_then(|output| output.split('\0').next())
            .map(str::trim_end)
            .filter(|_| merged.code == 0)
            .ok_or_else(|| lane_err("Git could not prepare canonical HEAD reconciliation"))?;
        self.write_candidate_commit(
            tree,
            &[&self.base, head],
            "Reconcile canonical HEAD history",
        )
    }
}
