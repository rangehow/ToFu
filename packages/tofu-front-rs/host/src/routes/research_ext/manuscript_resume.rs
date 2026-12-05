//! Owner-scoped settlement of final Research manuscript and analysis responses.
//! The storage authority proves the original executor is gone and performs
//! the workspace CAS and terminal insert in a single transaction.

use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_research::json_util::canonical_digest;
use tofu_research::research::analysis_resume::{candidate_runs, prepare_analysis_settlement};
use tofu_research::research::manuscript_resume::{
    prepare_manuscript_settlement, ManuscriptJournal, ManuscriptResumeError, RetainedMaterial,
};
use tofu_research::research::records_action::normalize_workspace;

use crate::routes::{
    now_millis, random_hex, v4_json_response, v4_not_found, v4_problem_with_code,
    v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;

const TERMINAL: &str = "research.action_terminal.v1";
const PARTS: &str = "research.request_context_parts.v1";

#[derive(Debug)]
enum ResumeError {
    NotFound,
    Unsupported,
    Conflict,
    InvalidJournal,
    Storage(RouteStorageError),
}

impl From<RouteStorageError> for ResumeError {
    fn from(error: RouteStorageError) -> Self {
        Self::Storage(error)
    }
}

fn fields(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => unreachable!("Research builds storage requests as objects"),
    }
}

async fn read(routes: &NativeRoutes, namespace: &str, key: &str) -> Result<Value, ResumeError> {
    Ok(routes
        .query(
            "record.get",
            fields(json!({"namespace":namespace,"key":key})),
        )
        .await?)
}

async fn parts(
    routes: &NativeRoutes,
    prefix: &str,
    manifest: &Value,
) -> Result<Vec<Value>, ResumeError> {
    let ids = manifest["value"]["parts"]
        .as_array()
        .ok_or(ResumeError::InvalidJournal)?;
    let mut rows = Vec::with_capacity(ids.len());
    for id in ids {
        let id = id
            .as_str()
            .filter(|id| {
                id.len() == 64
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            })
            .ok_or(ResumeError::InvalidJournal)?;
        rows.push(read(routes, PARTS, &format!("{prefix}{id}")).await?);
    }
    Ok(rows)
}

fn acknowledged(row: &Value, owner: i64, task: &str) -> bool {
    let terminal = &row["value"];
    row["version"] == 1
        && terminal["schema_version"] == 1
        && terminal["user_id"] == owner
        && terminal["task_id"] == task
        && (terminal["action"] == "manuscript"
            || (terminal["action"] == "analyze"
                && terminal["result"]["tool_receipts"]
                    .as_array()
                    .is_some_and(Vec::is_empty)))
        && terminal["result"]["action"] == terminal["action"]
        && terminal["status"] == "done"
        && terminal["replay_allowed"] == false
        && terminal["result_digest"] == canonical_digest(&terminal["result"])
}

async fn settle(routes: &NativeRoutes, owner: i64, task: &str) -> Result<bool, ResumeError> {
    let prefix =
        crate::routes::research::task_prefix(owner, task).map_err(|_| ResumeError::NotFound)?;
    let key = format!("{prefix}1");
    let existing = read(routes, TERMINAL, &prefix).await?;
    if acknowledged(&existing, owner, task) {
        return Ok(true);
    }
    if !existing.is_null() {
        return Err(ResumeError::Conflict);
    }

    let (admission, basis, intent, usage, response) = tokio::try_join!(
        read(routes, "research.action_observation_bindings.v1", &prefix),
        read(routes, "research.action_observation_basis.v1", &prefix),
        read(routes, "research.model_call_intents.v1", &key),
        read(routes, "research.model_call_usage.v1", &key),
        read(routes, "research.model_responses.v1", &key),
    )?;
    if admission.is_null() {
        return Err(ResumeError::NotFound);
    }
    if [&basis, &intent, &usage, &response]
        .into_iter()
        .any(Value::is_null)
    {
        return Err(ResumeError::Unsupported);
    }
    let binding = &admission["value"]["binding"];
    if binding["user_id"] != owner || binding["task_id"] != task {
        return Err(ResumeError::InvalidJournal);
    }
    let digest = intent["value"]["request_digest"]
        .as_str()
        .filter(|hash| {
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        })
        .ok_or(ResumeError::InvalidJournal)?;
    let request = read(
        routes,
        "research.request_contexts.v1",
        &format!("{prefix}{digest}"),
    )
    .await?;
    let definition = &request["value"]["action_definition"];
    let action = definition["action"]
        .as_str()
        .filter(|action| matches!(*action, "manuscript" | "analyze"))
        .ok_or(ResumeError::Unsupported)?;
    let (request_parts, response_parts) = tokio::try_join!(
        parts(routes, &prefix, &request),
        parts(routes, &prefix, &response),
    )?;
    let lang = binding["lang"]
        .as_str()
        .ok_or(ResumeError::InvalidJournal)?;
    let paper_hash = binding["direction_hash"]
        .as_str()
        .ok_or(ResumeError::InvalidJournal)?;
    let direction = definition["direction"]
        .as_str()
        .ok_or(ResumeError::InvalidJournal)?;
    let saved = routes
        .query(
            "research.workspace.get",
            fields(json!({
                "user_id":owner,"paper_hash":paper_hash,"lang":lang,
            })),
        )
        .await?;
    let revision = if saved.is_null() {
        0
    } else {
        saved["revision"]
            .as_i64()
            .ok_or(ResumeError::InvalidJournal)?
    };
    let workspace = normalize_workspace(direction, lang, &saved["workspace"], revision)
        .map_err(|_| ResumeError::InvalidJournal)?;
    let now = now_millis().max(0) / 1000;
    let journal = ManuscriptJournal {
        admission: &admission,
        basis: &basis,
        intent: &intent,
        usage: &usage,
        request: RetainedMaterial {
            manifest: &request,
            parts: &request_parts,
        },
        response: RetainedMaterial {
            manifest: &response,
            parts: &response_parts,
        },
    };
    let map_error = |error| match error {
        ManuscriptResumeError::Unsupported => ResumeError::Unsupported,
        ManuscriptResumeError::WorkspaceChanged => ResumeError::Conflict,
        ManuscriptResumeError::InvalidJournal | ManuscriptResumeError::InvalidManuscript(_) => {
            ResumeError::InvalidJournal
        }
    };
    let (result, analysis_evidence) = if action == "analyze" {
        let mut experiments = Vec::new();
        let mut candidates = std::collections::HashSet::new();
        for run in candidate_runs(&workspace) {
            let Some(experiment) = run["task_id"]
                .as_str()
                .filter(|experiment| *experiment != task)
                .and_then(|experiment| {
                    crate::routes::research::task_prefix(owner, experiment).ok()
                })
            else {
                continue;
            };
            if candidates.insert(experiment.clone()) {
                experiments.push(read(routes, TERMINAL, &experiment).await?);
            }
        }
        let analysis = prepare_analysis_settlement(
            &journal,
            owner as u64,
            task,
            &workspace,
            &experiments,
            now,
        )
        .map_err(map_error)?;
        let evidence = if let [source] = analysis.sources.as_slice() {
            json!({"request_digest":digest,"experiment_task":source["experiment_task"],"run_id":source["run_id"]})
        } else {
            json!({"request_digest":digest,"sources":analysis.sources})
        };
        (analysis.result, Some(evidence))
    } else {
        (
            prepare_manuscript_settlement(&journal, owner as u64, task, &workspace, now)
                .map_err(map_error)?,
            None,
        )
    };
    let terminal = json!({
        "schema_version":1,"user_id":owner,"task_id":task,
        "direction_hash":paper_hash,"lang":lang,"action":action,
        "expected_revision":revision,"status":"done",
        "committed_workspace_revision":result["workspace"]["revision"],
        "result_digest":canonical_digest(&result),"error_kind":"","finished_at":now,
        "replay_allowed":false,"artifact_quality":null,"result":result,"error":null,
        "usage_snapshot":result["usage_snapshot"]
    });
    let mut payload = fields(json!({
        "user_id":owner,"paper_hash":paper_hash,"lang":lang,
        "workspace":result["workspace"],"updated_at":now,
    }));
    let mut settlement = json!({
        "terminal":terminal,"response_digest":usage["value"]["response_digest"]
    });
    let kind = if let Some(evidence) = analysis_evidence {
        settlement["evidence"] = evidence;
        "analysis"
    } else {
        "manuscript"
    };
    payload.insert(
        "expected_revision".into(),
        json!(format!("research-{kind}-resume/v1")),
    );
    payload.insert(format!("{kind}_expected_revision"), json!(revision));
    payload.insert(format!("{kind}_settlement"), settlement);
    let id = random_hex(16).map_err(|_| ResumeError::InvalidJournal)?;
    let receipt = routes
        .command(
            "research.workspace.put",
            payload,
            Some(format!("research-{kind}-resume:{id}")),
        )
        .await;
    match receipt {
        Ok(row) if row["revision"] == result["workspace"]["revision"] => Ok(false),
        error => {
            let retained = read(routes, TERMINAL, &prefix).await?;
            if acknowledged(&retained, owner, task) {
                return Ok(true);
            }
            match error {
                Err(error)
                    if matches!(
                        error.code.as_str(),
                        "operation_not_implemented" | "database_protocol_error"
                    ) =>
                {
                    Err(ResumeError::Unsupported)
                }
                Err(error) if error.code == "database_conflict" => Err(ResumeError::Conflict),
                Err(error) => Err(ResumeError::Storage(error)),
                Ok(_) => Err(ResumeError::InvalidJournal),
            }
        }
    }
}

pub(super) async fn resume(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    task: &str,
) -> Response<BoxBody> {
    match settle(routes, owner, task).await {
        Ok(deduped) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"task_id":task,"resumed":true,"deduped":deduped}),
            request_id,
        ),
        Err(ResumeError::NotFound) => v4_not_found(method, "Action not found", path, request_id),
        Err(ResumeError::Unsupported) => v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "research_action_runtime_required",
            "This Research action requires the native resident continuation owner",
            path,
            request_id,
        ),
        Err(ResumeError::InvalidJournal) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "research_action_resume_evidence",
            "Retained Research action evidence is inconsistent",
            path,
            request_id,
        ),
        Err(ResumeError::Conflict) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "research_action_resume_conflict",
            "Research action ownership or workspace changed before recovery",
            path,
            request_id,
        ),
        Err(ResumeError::Storage(error)) => {
            v4_storage_problem(method, &error, path, request_id, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::routes::ApiStoragePort;
    use http::HeaderMap;
    use http_body_util::BodyExt;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tofu_research::json_util::canonical_json_sorted;
    use tofu_research::research::records_action::research_direction_hash;

    struct Store {
        rows: Mutex<BTreeMap<(String, String), Value>>,
        workspace: Value,
        commands: Mutex<u64>,
    }

    impl ApiStoragePort for Store {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.get" => {
                    let key = (
                        payload["namespace"].as_str().unwrap().to_owned(),
                        payload["key"].as_str().unwrap().to_owned(),
                    );
                    Ok(self
                        .rows
                        .lock()
                        .unwrap()
                        .get(&key)
                        .cloned()
                        .unwrap_or_default())
                }
                "research.workspace.get" => Ok(self.workspace.clone()),
                "task_results.replay_get" => Ok(Value::Null),
                "worker_job.active.list" => Ok(json!([])),
                _ => panic!("unexpected Research operation {operation}"),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(operation, "research.workspace.put");
            let terminal = if let Some(analysis) = payload.get("analysis_settlement") {
                assert!(id.unwrap().starts_with("research-analysis-resume:"));
                assert_eq!(payload["expected_revision"], "research-analysis-resume/v1");
                assert_eq!(payload["analysis_expected_revision"], 7);
                assert_eq!(analysis["evidence"]["experiment_task"], "experiment");
                assert_eq!(analysis["evidence"]["run_id"], "run-owned");
                assert_eq!(
                    analysis["terminal"]["result"]["summary"],
                    "Recovered analysis"
                );
                &analysis["terminal"]
            } else {
                assert!(id.unwrap().starts_with("research-manuscript-resume:"));
                assert_eq!(
                    payload["expected_revision"],
                    "research-manuscript-resume/v1"
                );
                assert_eq!(payload["manuscript_expected_revision"], 7);
                let terminal = &payload["manuscript_settlement"]["terminal"];
                assert_eq!(terminal["result"]["summary"], "Acknowledged draft");
                terminal
            };
            assert_eq!(terminal["usage_snapshot"]["agent_tokens"], 47);
            let key = crate::routes::research::task_prefix(11, "action").unwrap();
            self.rows.lock().unwrap().insert(
                (TERMINAL.into(), key),
                json!({"version":1,"value":terminal}),
            );
            *self.commands.lock().unwrap() += 1;
            Ok(json!({"revision": 8}))
        }
    }

    fn store(action: &str, attest_run: bool) -> Store {
        let prefix = crate::routes::research::task_prefix(11, "action").unwrap();
        let deps = tofu_research::research::program::dependency_digests(&json!({})).unwrap();
        let run = json!({"id":"run-owned","task_id":"experiment","execution_status":"completed",
            "protocol_digest":deps.protocol_digest,"hypothesis_digest":deps.hypothesis_digest,
            "artifact_ref":"owned.csv","artifact_refs":["owned.csv"],
            "tool_receipts":[{"status":"done","artifact_ref":"owned.csv","result_digest":"a".repeat(64)}]});
        let initial = if action == "analyze" {
            json!({"runs":[run]})
        } else {
            json!({})
        };
        let workspace = normalize_workspace("Evidence", "en", &initial, 7).unwrap();
        let basis = json!({"hypothesis":workspace["hypothesis"],"protocol":workspace["protocol"]});
        let binding = json!({
            "user_id":11,"task_id":"action","direction_hash":research_direction_hash(&json!("Evidence")),
            "lang":"en","revision":7,"basis_digest":canonical_digest(&basis),
        });
        let mut rows = BTreeMap::new();
        let mut insert = |namespace: &str, suffix: &str, mut value: Value| {
            value["schema_version"] = json!(1);
            value["binding"] = binding.clone();
            rows.insert(
                (namespace.to_owned(), format!("{prefix}{suffix}")),
                json!({"version":1,"value":value}),
            );
        };
        let definition = json!({
            "action":action,"confirm_external_writes":false,"direction":"Evidence","lang":"en",
            "expected_revision":7,"tool_epoch_hash":"epoch",
            "logical_budget":{"token_budget":1000,"dispatch_budget":2}, "model_override":"test",
        });
        let request = json!({"action_definition":definition,"max_output":100,
            "messages":[{"role":"user","content":"Write"}],"tools":[]});
        let content = if action == "analyze" {
            json!({"summary":"Recovered analysis","claims":[{"id":"claim-1","text":"Observed result","status":"draft",
                "evidence_refs":["owned.csv","made-up.csv"]}]})
        } else {
            json!({"summary":"Acknowledged draft","manuscript":{"title":"Draft"}})
        }.to_string();
        let response = json!({"finish":"stop","message":{"role":"assistant","content":content,
        "_responses_items":[
            {"type":"reasoning","id":"rs_fixture","encrypted_content":"opaque","summary":[]},
            {"type":"message","role":"assistant","phase":"final_answer",
             "content":[{"type":"output_text","text":content}]}
        ]}});
        let request_id = canonical_digest(&request);
        let response_id = canonical_digest(&response);
        let call_id = "0123456789abcdef0123456789abcdef";
        insert("research.action_observation_bindings.v1", "", json!({}));
        insert(
            "research.action_observation_basis.v1",
            "",
            json!({"basis":basis}),
        );
        let prior_usage = json!({"version":"v1","calls":0,"agent_dispatches":1,"agent_tokens":0,"total_tokens":0,
            "agent_token_budget":1000,"agent_dispatch_budget":2,"unmetered_calls":0});
        insert(
            "research.model_call_intents.v1",
            "1",
            json!({
                "ordinal":1,"round_index":0,"admission_id":call_id,"requested_model":"test",
                "request_snapshot_version":1,"response_snapshot_version":1,"max_output":100,
                "request_digest":request_id,"usage_before":prior_usage,
            }),
        );
        let mut usage = prior_usage;
        usage["calls"] = json!(1);
        usage["agent_tokens"] = json!(47);
        usage["total_tokens"] = json!(47);
        insert(
            "research.model_call_usage.v1",
            "1",
            json!({
                "ordinal":1,"admission_id":call_id,"usage_mapping_received":true,
                "response_digest":response_id,"usage_snapshot":usage,
            }),
        );
        let request_body = canonical_json_sorted(&request);
        let response_body = canonical_json_sorted(&response);
        insert(
            "research.request_contexts.v1",
            &request_id,
            json!({
                "request_digest":request_id,"request_chars":request_body.chars().count(),
                "parts":[request_id],"action_definition":definition,
            }),
        );
        insert(
            "research.model_responses.v1",
            "1",
            json!({
                "ordinal":1,"admission_id":call_id,"response_digest":response_id,
                "response_chars":response_body.chars().count(),"parts":[response_id],
            }),
        );
        insert(
            PARTS,
            &request_id,
            json!({"content_digest":request_id,"content":request_body}),
        );
        insert(
            PARTS,
            &response_id,
            json!({"content_digest":response_id,"content":response_body}),
        );
        if attest_run {
            let key = crate::routes::research::task_prefix(11, "experiment").unwrap();
            let result = json!({"action":"experiment","workspace":workspace});
            let terminal = json!({"schema_version":1,"user_id":11,"task_id":"experiment",
                "direction_hash":binding["direction_hash"],"lang":"en","action":"experiment","status":"done",
                "replay_allowed":false,"result":result,"result_digest":canonical_digest(&result)});
            rows.insert(
                (TERMINAL.into(), key),
                json!({"version":1,"value":terminal}),
            );
        }
        Store {
            rows: Mutex::new(rows),
            workspace: json!({"workspace":workspace,"revision":7}),
            commands: Mutex::new(0),
        }
    }

    async fn request(
        routes: &NativeRoutes,
        method: Method,
        path: &str,
        owner: i64,
    ) -> (StatusCode, Value) {
        let principal = AuthContext {
            key_id: "token".into(),
            name: "owner".into(),
            scopes: Default::default(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap();
        let response = routes
            .handle(
                &method,
                path,
                None,
                &HeaderMap::new(),
                Default::default(),
                Some(&principal),
                "manuscript-test",
            )
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn manuscript_resume_commits_once_and_exposes_the_normal_terminal_result() {
        let store = Arc::new(store("manuscript", false));
        let routes = NativeRoutes::with_store(store.clone());
        let endpoint = "/api/v4/research/actions/action/resume";
        assert_eq!(
            request(&routes, Method::POST, endpoint, 12).await.0,
            StatusCode::NOT_FOUND
        );
        for deduped in [false, true] {
            let (status, body) = request(&routes, Method::POST, endpoint, 11).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["data"]["deduped"], deduped);
        }
        let (status, body) = request(
            &routes,
            Method::GET,
            "/api/v4/research/actions/action/terminal",
            11,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["data"]["terminal"]["result"]["workspace"]["manuscript"]["title"],
            "Draft"
        );
        let (status, body) = request(&routes, Method::GET, "/api/v4/tasks/action", 11).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["result"]["summary"], "Acknowledged draft");
        assert_eq!(body["data"]["readSource"], "durable");
        assert_eq!(*store.commands.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn analysis_recovers_only_claims_linked_to_an_owned_experiment_receipt() {
        let endpoint = "/api/v4/research/actions/action/resume";
        for proven in [false, true] {
            let store = Arc::new(store("analyze", proven));
            let routes = NativeRoutes::with_store(store.clone());
            let (status, body) = request(&routes, Method::POST, endpoint, 11).await;
            if !proven {
                assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
                assert_eq!(*store.commands.lock().unwrap(), 0);
                continue;
            }
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["data"]["deduped"], false);
            let (status, body) = request(
                &routes,
                Method::GET,
                "/api/v4/research/actions/action/terminal",
                11,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let terminal = &body["data"]["terminal"];
            assert_eq!(terminal["action"], "analyze");
            assert_eq!(
                terminal["result"]["workspace"]["claims"][0]["evidence_refs"],
                json!(["owned.csv"])
            );
            assert_eq!(terminal["result"]["tool_receipts"], json!([]));
            assert_eq!(terminal["usage_snapshot"]["agent_tokens"], 47);
            let (_, body) = request(&routes, Method::POST, endpoint, 11).await;
            assert_eq!(body["data"]["deduped"], true);
            assert_eq!(*store.commands.lock().unwrap(), 1);
        }
    }
}
