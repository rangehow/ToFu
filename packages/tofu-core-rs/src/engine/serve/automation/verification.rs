//! Verify evidence from an exact settled output of the same automation run.
use super::*;
use crate::engine::storage_v2::read_all_task_events;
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
    pub(super) attempt: String,
    pub(super) mcp_servers: Vec<String>,
}

pub(super) fn execute(controller: &Run<'_>, run: &Value, step: &str) -> Result<Value, String> {
    let request: Request = serde_json::from_value(run["steps"][step]["arguments"].clone())
        .map_err(|_| "Invalid result verification arguments")?;
    let scope = result_scope(controller, run, &request.result_ref)?;
    let mcp_events = if !scope.mcp_servers.is_empty()
        && request
            .checks
            .iter()
            .any(|check| matches!(check.kind, CheckKind::McpContract))
    {
        read_all_task_events(&controller.ctx.client, &scope.task).map_err(|error| error.message)?
    } else {
        Vec::new()
    };
    let mut checks = Vec::with_capacity(request.checks.len());
    for check in request.checks {
        let (evidence, observation) = match check.kind {
            CheckKind::Artifact => {
                let row = controller.query(
                    "artifact.get",
                    json!({
                        "user_id":controller.ctx.owner_user_id,
                        "artifact_id":check.id,
                        "include_content":true,
                    }),
                )?;
                (artifact_evidence(&row, &scope, &check.id), "artifact-check")
            }
            CheckKind::McpContract => (mcp_evidence(&mcp_events, &scope, &check.id), "mcp-check"),
            CheckKind::ProjectCheck => {
                return Err("This result check has no native evidence reader".into());
            }
        };
        let passed = evidence.is_some();
        let reference = evidence.unwrap_or_else(|| {
            let identity = json!([controller.key, step, request.result_ref, check.id]);
            format!("{observation}:{:x}", Sha256::digest(identity.to_string()))
        });
        checks.push(json!({"id":check.id,"passed":passed,"evidenceRef":reference}));
    }
    Ok(
        json!({"passed":!checks.is_empty() && checks.iter().all(|check| check["passed"] == true),"checks":checks}),
    )
}

fn mcp_evidence(rows: &[Value], scope: &ResultScope, tool: &str) -> Option<String> {
    let (server, tool_name) = tool.strip_prefix("mcp__")?.split_once("__")?;
    if tool_name.is_empty() || !scope.mcp_servers.iter().any(|selected| selected == server) {
        return None;
    }
    let row = rows.iter().find(|row| {
        let event = &row["event"];
        event["type"] == "tool_complete"
            && event["taskId"] == scope.task
            && event["attemptId"] == scope.attempt
            && event["toolName"] == tool
            && event["isError"] == false
            && event["toolCallId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            && row["sequence"]
                .as_u64()
                .is_some_and(|sequence| sequence > 0)
    })?;
    let mut witness = json!([
        scope.conversation,
        scope.task,
        scope.attempt,
        row["sequence"],
        row["event"]
    ]);
    witness.sort_all_objects();
    Some(format!(
        "mcp-read:{:x}",
        Sha256::digest(witness.to_string())
    ))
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
            attempt: "attempt".into(),
            mcp_servers: vec![],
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

    #[test]
    fn a_verified_read_must_belong_to_the_settled_producer_and_its_selected_server() {
        let scope = ResultScope {
            conversation: "conversation".into(),
            task: "task".into(),
            attempt: "attempt".into(),
            mcp_servers: vec!["owned".into()],
        };
        let mut rows = [json!({"sequence":4,"event":{
            "type":"tool_complete","taskId":"task","attemptId":"attempt","toolName":"mcp__owned__read",
            "toolCallId":"one","toolContent":"read body","isError":false,
        }})];
        assert!(mcp_evidence(&rows, &scope, "mcp__owned__read").is_some());
        rows[0]["event"]["isError"] = json!(true);
        assert!(mcp_evidence(&rows, &scope, "mcp__owned__read").is_none());
        rows[0]["event"]["isError"] = json!(false);
        rows[0]["event"]["attemptId"] = json!("different-attempt");
        assert!(mcp_evidence(&rows, &scope, "mcp__owned__read").is_none());
        rows[0]["event"]["attemptId"] = json!("attempt");
        rows[0]["event"]["toolName"] = json!("mcp__unselected__read");
        assert!(mcp_evidence(&rows, &scope, "mcp__unselected__read").is_none());
    }
}
