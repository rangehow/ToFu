//! Verify evidence from an exact settled output of the same automation run.
use super::*;
use serde::Deserialize;

pub(super) const ACTION: &str = "result.verify";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    checks: Vec<Check>,
    result_ref: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    kind: CheckKind,
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckKind {
    Artifact,
    ProjectCheck,
    McpContract,
}

pub(super) struct ResultScope {
    pub(super) conversation: String,
    pub(super) task: String,
}

pub(super) fn execute(controller: &Run<'_>, run: &Value, step: &str) -> Result<Value, String> {
    let request: Request = serde_json::from_value(run["steps"][step]["arguments"].clone())
        .map_err(|_| "Invalid result verification arguments")?;
    let scope = result_scope(controller, run, &request.result_ref)?;
    let mut checks = Vec::with_capacity(request.checks.len());
    for check in request.checks {
        let evidence = match check.kind {
            CheckKind::Artifact => {
                let row = controller.query(
                    "artifact.get",
                    json!({
                        "user_id":controller.ctx.owner_user_id,
                        "artifact_id":check.id,
                        "include_content":true,
                    }),
                )?;
                artifact_evidence(&row, &scope, &check.id)
            }
            CheckKind::ProjectCheck | CheckKind::McpContract => {
                return Err("This result check has no native evidence reader".into());
            }
        };
        let passed = evidence.is_some();
        let reference = evidence.unwrap_or_else(|| {
            let identity = json!([controller.key, step, request.result_ref, check.id]);
            format!("artifact-check:{:x}", Sha256::digest(identity.to_string()))
        });
        checks.push(json!({"id":check.id,"passed":passed,"evidenceRef":reference}));
    }
    Ok(
        json!({"passed":!checks.is_empty() && checks.iter().all(|check| check["passed"] == true),"checks":checks}),
    )
}

fn result_scope(controller: &Run<'_>, run: &Value, reference: &str) -> Result<ResultScope, String> {
    let steps = run["snapshot"]["steps"]
        .as_array()
        .ok_or("The frozen automation steps are missing")?;
    let producer = steps.iter().find_map(|step| {
        let id = step["id"].as_str()?;
        let state = &run["steps"][id];
        (state["status"] == "succeeded" && state["output"]["resultRef"] == reference)
            .then_some((id, step))
    });
    let (producer_id, producer_step) =
        producer.ok_or("The result reference is unavailable in this run")?;
    if producer_step["action"] == "agent.run" {
        return agent::verified_result_scope(controller, run, producer_id, reference);
    }
    Err("The producer has no settled task evidence for result verification".into())
}

fn artifact_evidence(row: &Value, scope: &ResultScope, artifact: &str) -> Option<String> {
    if row["id"] != artifact || row["conv_id"] != scope.conversation || row["task_id"] != scope.task
    {
        return None;
    }
    let content = row["content"].as_str()?;
    let digest = format!("{:x}", Sha256::digest(content.as_bytes()));
    if row["content_sha256"] != digest {
        return None;
    }
    let identity = json!([artifact, scope.conversation, scope.task, digest]);
    let id = format!("{:x}", Sha256::digest(serde_json::to_vec(&identity).ok()?));
    Some(format!("artifact:{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_producers_exact_artifact_content_can_verify() {
        let scope = ResultScope {
            conversation: "conversation".into(),
            task: "task".into(),
        };
        let mut artifact = json!({
            "id":"report","conv_id":"conversation","task_id":"task","content":"Exact artifact",
            "content_sha256":format!("{:x}",Sha256::digest(b"Exact artifact")),
        });
        assert!(artifact_evidence(&artifact, &scope, "report").is_some());
        artifact["task_id"] = "different-task".into();
        assert!(artifact_evidence(&artifact, &scope, "report").is_none());
        artifact["task_id"] = "task".into();
        artifact["content"] = "Changed bytes".into();
        assert!(artifact_evidence(&artifact, &scope, "report").is_none());
    }
}
