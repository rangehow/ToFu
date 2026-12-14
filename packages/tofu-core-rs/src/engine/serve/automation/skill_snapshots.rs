//! The durable handoff from a completed inventory step to an approved activation.
use super::*;
use serde::{Deserialize, Serialize};
use tofu_business_domains::automations::transitions_and_approval::validate_approved_dispatch_op;
use tofu_contracts::automation_agent::{activated_skill_output, AttemptBinding};
use tofu_knowledge_studio::skills::automation_artifacts::{
    FrozenSkillArtifact, SkillArtifactStore,
};
use tofu_knowledge_studio::skills::installer::DEFAULT_MAX_BYTES;

pub(super) const CHECK: &str = "skills.check";
pub(super) const ACTIVATE: &str = "skills.activate";

pub(super) fn pending_activation(run: &Value) -> Option<&str> {
    run["snapshot"]["steps"]
        .as_array()?
        .iter()
        .find_map(|step| {
            let id = step["id"].as_str()?;
            (step["action"] == ACTIVATE
                && matches!(
                    run["steps"][id]["status"].as_str(),
                    Some("dispatching" | "reconciliation_required")
                ))
            .then_some(id)
        })
}

pub(super) fn activate(controller: &Run<'_>, run: &Value, step: &str) -> Result<Value, String> {
    let state = &run["steps"][step];
    let args = &state["arguments"];
    if run["status"] == "cancelling" || worker_cancellation_requested(controller.job) {
        return Err("The skill activation was withdrawn".into());
    }
    if run["snapshot"]["policy"]["permissionMode"] == "manual" {
        validate_approved_dispatch_op(
            &json!({"state":state,"action":run["actions"][ACTIVATE],"arguments":args}),
        )
        .map_err(|error| error.message)?;
    }
    let snapshot = args["snapshotId"]
        .as_str()
        .ok_or("Missing skill snapshot identity")?;
    let owner = controller.ctx.owner_user_id;
    let revisions = find_revisions(owner, controller.tenant, run, snapshot, CHECK)?;
    let store = open_artifacts(&controller.ctx.data_root)?;
    verify_packages(&store, owner, controller.tenant, &revisions)?;
    Ok(json!({"snapshotId":snapshot,"revisions":revisions,"activated":true}))
}

pub(super) fn open_artifacts(data_root: &std::path::Path) -> Result<SkillArtifactStore, String> {
    let root = data_root
        .canonicalize()
        .map_err(|_| "The owned automation data directory is unavailable")?;
    SkillArtifactStore::open(
        root.join("automation-skill-artifacts"),
        DEFAULT_MAX_BYTES,
        0,
    )
    .map_err(|_| "The owned automation skill artifact store is unavailable".into())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Revision {
    pub(super) skill_id: String,
    pub(super) version: String,
    pub(super) digest: String,
    pub(super) source_id: String,
}

pub(super) fn identity(owner: u64, tenant: &str, revisions: &[Revision]) -> String {
    let content = json!([
        "tofu.automation-skill-snapshot/v1",
        owner,
        tenant,
        revisions
    ]);
    format!(
        "skills:{:x}",
        Sha256::digest(content.to_string().as_bytes())
    )
}

fn find_revisions(
    owner: u64,
    tenant: &str,
    run: &Value,
    snapshot: &str,
    producer_action: &str,
) -> Result<Vec<Revision>, String> {
    let steps = run["snapshot"]["steps"]
        .as_array()
        .ok_or("Missing frozen steps")?;
    let output = steps
        .iter()
        .find_map(|step| {
            let id = step["id"].as_str()?;
            let state = &run["steps"][id];
            let output = &state["output"];
            (step["action"] == producer_action
                && state["status"] == "succeeded"
                && output["snapshotId"] == snapshot)
                .then_some(output)
        })
        .ok_or("The requested skill snapshot is unavailable in this run")?;
    revisions_from_output(owner, tenant, snapshot, output)
}

fn revisions_from_output(
    owner: u64,
    tenant: &str,
    snapshot: &str,
    output: &Value,
) -> Result<Vec<Revision>, String> {
    let revisions = serde_json::from_value::<Vec<Revision>>(output["revisions"].clone())
        .map_err(|_| "The stored skill snapshot is malformed")?;
    if revisions.is_empty() || identity(owner, tenant, &revisions) != snapshot {
        return Err("The stored skill snapshot content no longer matches its identity".into());
    }
    Ok(revisions)
}

pub(super) fn agent_material(
    ctx: &ServeContext,
    run: &Value,
    tenant: &str,
    binding: &AttemptBinding,
    snapshot: &str,
    tokens: u64,
) -> Result<String, String> {
    let output = activated_skill_output(run, &binding.step_id, snapshot)
        .ok_or("The Agent requires a completed skill activation in its dependency chain")?;
    let owner = ctx.owner_user_id;
    let revisions = revisions_from_output(owner, tenant, snapshot, output)?;
    let store = open_artifacts(&ctx.data_root)?;
    let mut input = String::from(
        "Use the owner-approved skill material below for the automation objective. +         Each package lists sealed text files and identifies any binary members by digest.\n",
    );
    for (revision, artifact) in revisions
        .iter()
        .zip(verify_packages(&store, owner, tenant, &revisions)?)
    {
        let materials = artifact
            .model_material()
            .map_err(|_| "The frozen skill material no longer matches its seal")?;
        let package =
            json!({"skillId":revision.skill_id,"digest":revision.digest,"files":materials});
        input.push_str(&package.to_string());
        input.push('\n');
        // The resident Agent charges every input byte conservatively before transport.
        if input.len() as u64 >= tokens {
            return Err("The activated skill material exceeds the Agent token allowance".into());
        }
    }
    Ok(input)
}

pub(super) fn verify_packages(
    store: &SkillArtifactStore,
    owner: u64,
    tenant: &str,
    revisions: &[Revision],
) -> Result<Vec<FrozenSkillArtifact>, String> {
    let owner = i64::try_from(owner).map_err(|_| "Invalid skill snapshot owner")?;
    let tenant = (!tenant.is_empty()).then_some(tenant);
    revisions
        .iter()
        .map(|revision| {
            let artifact = store
                .verified(owner, tenant, &revision.digest)
                .map_err(|_| "The complete owned skill package could not be verified")?;
            let metadata = tofu_knowledge_studio::skills::installer::validate_skill_md(
                &artifact.content_root.join("SKILL.md"),
            )
            .map_err(|_| "The frozen skill guide could not be verified")?;
            if metadata.get("name").and_then(Value::as_str) != Some(revision.skill_id.as_str()) {
                return Err(
                    "The frozen package name does not match the accepted skill snapshot".into(),
                );
            }
            Ok(artifact)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_successful_owned_inventory_outputs_can_be_activated() {
        let revisions = vec![Revision {
            skill_id: "guide".into(),
            version: "1".into(),
            digest: "e".repeat(64),
            source_id: "guide-id".into(),
        }];
        let snapshot = identity(7, "writing", &revisions);
        let mut run = json!({
            "snapshot":{"steps":[{"id":"check","action":CHECK}]},
            "steps":{"check":{"status":"succeeded","output":{"snapshotId":snapshot,"revisions":revisions}}},
        });
        let found = find_revisions(7, "writing", &run, &snapshot, CHECK)
            .expect("exact owner, tenant, action, and digest must succeed");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].skill_id, "guide");
        assert_eq!(
            find_revisions(8, "writing", &run, &snapshot, CHECK).unwrap_err(),
            "The stored skill snapshot content no longer matches its identity"
        );
        assert_eq!(
            find_revisions(7, "other", &run, &snapshot, CHECK).unwrap_err(),
            "The stored skill snapshot content no longer matches its identity"
        );
        assert_eq!(
            find_revisions(7, "writing", &run, &snapshot, ACTIVATE).unwrap_err(),
            "The requested skill snapshot is unavailable in this run"
        );
        run["steps"]["check"]["output"]["revisions"][0]["version"] = json!("2");
        assert_eq!(
            find_revisions(7, "writing", &run, &snapshot, CHECK).unwrap_err(),
            "The stored skill snapshot content no longer matches its identity"
        );
    }
}
