//! Publish a Coordinator report from the live, bound conversation Attempt.

use std::{collections::HashSet, sync::OnceLock};

use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_report::{
    Publication, ReportRequest, ReportScope, WorkerClaim, PUBLISH_OPERATION,
};

use super::super::cancel::CancelToken;
use super::super::types::ToolRun;
use super::coordinator_report_tasks;
use super::response_documents::{prepare_report_file, PublicationRoot};
use super::storage_tools::{storage_err_run, StorageToolContext};

pub(in crate::engine) const NAME: &str = "report_to_user";

pub(in crate::engine) fn specification(accepts_files: bool) -> &'static Value {
    static TEXT: OnceLock<Value> = OnceLock::new();
    static WITH_FILES: OnceLock<Value> = OnceLock::new();
    let specification = if accepts_files { &WITH_FILES } else { &TEXT };
    specification.get_or_init(|| {
        let contract = coordinator_report_tasks::project_contract();
        let report = &contract["$defs"]["reportRequest"]["properties"];
        let mut parameters = json!({
            "type": "object",
            "properties": {
                "kind": report["kind"],
                "title": report["title"],
                "message": report["message"],
                "tasks": contract["$defs"]["reportTaskTitles"],
            },
            "required": ["title", "message"],
            "additionalProperties": false,
        });
        if accepts_files {
            if let Some(props) = parameters
                .get_mut("properties")
                .and_then(Value::as_object_mut)
            {
                props.insert(
                    "files".to_owned(),
                    contract["$defs"]["reportFilePaths"].clone(),
                );
            }
        }
        let parameters = crate::schema::inline_schema_defs_with_root(&parameters, contract);
        json!({
            "type": "function",
            "function": {
                "name": NAME,
                "description": "Publish a concise project report to the owner in this Coordinator conversation.",
                "parameters": parameters,
            },
        })
    })
}

pub(in crate::engine) struct Binding {
    pub accepts_files: bool,
    pub accepts_board_updates: bool,
    pub accepts_board_deadlines: bool,
    pub scope: ReportScope,
    pub turn_id: String,
    pub attempt_id: String,
    pub worker_claim: WorkerClaim,
}

fn de_null_vec_string<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct Arguments {
    kind: Option<String>,
    title: String,
    message: String,
    tasks: Option<Value>,
    #[serde(default, deserialize_with = "de_null_vec_string")]
    files: Vec<String>,
}

pub(super) fn execute(
    ctx: &StorageToolContext<'_>,
    binding: &Binding,
    publication_root: Option<&PublicationRoot>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    if binding.scope.owner != ctx.owner_user_id
        || binding.scope.coordinator_id != ctx.conversation_id
    {
        return ToolRun::RefusedBeforeEntry {
            reason: "The current Turn has no Coordinator report authority".into(),
        };
    }
    let args = match serde_json::from_value::<Arguments>(args.clone()) {
        Ok(parsed) => parsed,
        Err(err) => {
            return ToolRun::RefusedBeforeEntry {
                reason: format!(
                    "Invalid report_to_user arguments ({err}). Required: non-empty single-line `title` (<=120 chars) and `message` (<=4000 chars); optional `kind` (progress|decision|blocked|delivery, default progress), `tasks`, `files`."
                ),
            };
        }
    };
    let mut effective_scope = binding.scope.clone();
    let mut publication = Publication {
        scope: effective_scope.clone(),
        request: ReportRequest {
            kind: args.kind.unwrap_or_else(|| "progress".into()),
            title: args.title,
            message: args.message,
            idempotency_key: ctx.cmd_id("report-to-user"),
        },
        turn_id: binding.turn_id.clone(),
        attempt_id: binding.attempt_id.clone(),
        task_id: ctx.task_id.to_owned(),
        worker_claim: binding.worker_claim.clone(),
        files: Vec::new(),
    };
    if let Some(reason) = publication.validation_error() {
        return ToolRun::RefusedBeforeEntry { reason };
    }
    if !args.files.is_empty() {
        if !binding.accepts_files {
            return ToolRun::RefusedBeforeEntry {
                reason: "Report files require a verified workspace and a storage authority that supports them".into(),
            };
        }
        let Some(root) = publication_root else {
            return ToolRun::RefusedBeforeEntry {
                reason: "No verified conversation workspace for report files".into(),
            };
        };
        let mut seen = HashSet::new();
        for path in args.files.iter().map(|path| path.trim()) {
            if path.is_empty() || path.chars().count() > 4096 || path.contains('\0') {
                return ToolRun::RefusedBeforeEntry {
                    reason: "Invalid report file path".into(),
                };
            }
            if seen.insert(path) {
                match prepare_report_file(root, path, cancel) {
                    Ok(file) => publication.files.push(file),
                    Err(error) => return error,
                }
            }
        }
    }
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let command_id =
        publication.command_id(|text| format!("{:x}", Sha256::digest(text.as_bytes())));
    let payload = serde_json::to_value(&publication).expect("serialize Coordinator report");
    let first_attempt = ctx.client.command(
        PUBLISH_OPERATION,
        payload.as_object(),
        Some(&command_id),
        None,
    );
    let mut receipt = match first_attempt {
        Ok(receipt) => receipt,
        Err(error) if error.code == "database_conflict" => {
            // Reconcile a mid-turn binding revision bump (e.g. reaffirmation or
            // lifecycle metadata update while the exact same Coordinator remains
            // bound) before failing. An explicit attended `_coordinatorReportScope`
            // pinned to the prior revision or a superseded/rebound attempt still
            // fails closed inside the storage authority.
            match crate::engine::serve::coordinator_binding::refresh_live_binding_scope(
                ctx.client,
                &effective_scope,
            ) {
                Ok(Some(refreshed)) => {
                    effective_scope = refreshed.clone();
                    publication.scope = refreshed;
                    let retry_cmd = publication
                        .command_id(|text| format!("{:x}", Sha256::digest(text.as_bytes())));
                    let retry_payload =
                        serde_json::to_value(&publication).expect("serialize Coordinator report");
                    match ctx.client.command(
                        PUBLISH_OPERATION,
                        retry_payload.as_object(),
                        Some(&retry_cmd),
                        None,
                    ) {
                        Ok(receipt) => receipt,
                        Err(retry_err)
                            if retry_err.is_transient() && !retry_err.request_not_dispatched =>
                        {
                            return ToolRun::LostAfterEntry {
                                detail: format!(
                                    "Coordinator report receipt unavailable: {}",
                                    retry_err.diagnostic()
                                ),
                            };
                        }
                        Err(retry_err) => {
                            return ToolRun::Finished {
                                output: format!(
                                    "Error ({NAME}): {} (re-checked live binding revision {}; verify this attempt is still the live main-lane turn and conversation settings.projectPath matches {:?})",
                                    retry_err.diagnostic(),
                                    effective_scope.binding_revision,
                                    effective_scope.project_path
                                ),
                                is_error: true,
                            };
                        }
                    }
                }
                Ok(None) => return storage_err_run(NAME, error),
                Err(binding_detail) => {
                    return ToolRun::Finished {
                        output: format!(
                            "Error ({NAME}): {} ({binding_detail})",
                            error.diagnostic()
                        ),
                        is_error: true,
                    };
                }
            }
        }
        Err(error) if error.is_transient() && !error.request_not_dispatched => {
            return ToolRun::LostAfterEntry {
                detail: format!(
                    "Coordinator report receipt unavailable: {}",
                    error.diagnostic()
                ),
            };
        }
        Err(error) => return storage_err_run(NAME, error),
    };
    if receipt["published"] != true
        || receipt["conversationId"] != effective_scope.coordinator_id
        || receipt["turnId"].as_str().is_none_or(str::is_empty)
        || receipt["files"].as_array().map_or(0, Vec::len) != publication.files.len()
    {
        return ToolRun::LostAfterEntry {
            detail: "Coordinator report returned an invalid publication receipt".into(),
        };
    }
    coordinator_report_tasks::enrich_receipt(
        ctx,
        &effective_scope,
        args.tasks.as_ref(),
        cancel,
        &mut receipt,
    );
    ToolRun::Finished {
        output: receipt.to_string(),
        is_error: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, PipeWriter};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    use super::super::coordination_runtime::{
        binding_key, enqueue_live_turn, normalize_project_path, record_put,
        COORDINATION_BINDING_NAMESPACE,
    };
    use super::super::tool_role_policy::SessionRole;
    use super::super::ProductionToolPort;
    use crate::engine::ports::ToolPort;
    use crate::engine::serve::coordinator_binding;
    use crate::engine::types::ToolCall;

    const TENANT_ID: u64 = 1;
    const AUTH_SECRET: &[u8] = b"coordinator-report-binding-test-secret-0123";
    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TestDb {
        _root: PathBuf,
        lease: Option<PipeWriter>,
        worker: Option<JoinHandle<()>>,
        port: u16,
        owner: u64,
    }

    impl TestDb {
        fn start(label: &str, owner: u64) -> Self {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "tofu-coord-report-{label}-{}-{id}",
                std::process::id()
            ));
            let db_dir = root.join("db");
            std::fs::create_dir_all(&db_dir).unwrap();
            drop(Engine::initialize(&db_dir).unwrap());
            let config =
                DaemonConfig::new(&db_dir, owner, Some(TENANT_ID), &mut AUTH_SECRET.to_vec())
                    .unwrap();
            let (reader, lease) = std::io::pipe().unwrap();
            let (ready, mut writer) = std::io::pipe().unwrap();
            let worker = thread::spawn(move || {
                serve_supervised(config, reader, &mut writer).unwrap();
            });
            let mut line = String::new();
            BufReader::new(ready).read_line(&mut line).unwrap();
            let readiness: Value = serde_json::from_str(&line).unwrap();
            Self {
                _root: root,
                lease: Some(lease),
                worker: Some(worker),
                port: readiness["port"].as_u64().unwrap() as u16,
                owner,
            }
        }

        fn client(&self) -> Arc<StorageV2Client> {
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new(
                    "127.0.0.1",
                    self.port,
                    AUTH_SECRET,
                    self.owner,
                    Some(TENANT_ID),
                ))
                .unwrap(),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    #[test]
    fn coordinator_report_reconciles_mid_turn_binding_revision_and_missing_project_path_fallback() {
        let owner = 601u64;
        let db = TestDb::start("report-binding", owner);
        let client = db.client();
        let proj_dir = db._root.join("repo-resume");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let proj_str = normalize_project_path(&proj_dir.to_string_lossy());

        let now_ms = 1_750_000_000_000u64;
        for (conv_id, archived) in [
            ("coord-resume", false),
            ("coord-other", false),
            ("coord-archived", true),
        ] {
            client
                .command(
                    "conversation.create",
                    json!({
                        "conv_id": conv_id,
                        "user_id": owner,
                        "title": conv_id,
                        "created_at": now_ms,
                        "updated_at": now_ms,
                        "settings": {
                            "model": "test-model",
                            "projectPath": proj_str,
                            "archived": archived,
                        },
                    })
                    .as_object(),
                    Some(&format!("create:{conv_id}")),
                    None,
                )
                .unwrap();
        }
        let bkey = binding_key(owner, &proj_str);
        let rec1 = record_put(
            &client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &bkey,
            json!({
                "owner": owner,
                "user_id": owner,
                "projectPath": proj_str,
                "conversationId": "coord-resume",
                "availability": "available",
                "lifecycleState": "active",
            }),
            None,
            "bind-rev-1",
        )
        .unwrap();
        let rev1 = rec1["version"].as_u64().unwrap();
        assert_eq!(rev1, 1);

        // Enqueue an unattributed wake whose attempt config OMITS `projectPath` and `sessionRole`
        // (exact shape observed on live `resume` conversation).
        let mut minimal_cfg = serde_json::Map::new();
        minimal_cfg.insert("model".into(), json!("test-model"));
        enqueue_live_turn(
            &client,
            owner,
            "coord-resume",
            "Check progress and report",
            "virtual_user",
            minimal_cfg.clone(),
            None,
            None,
            false,
            false,
            "enqueue-minimal",
        )
        .unwrap();
        let turns = client
            .query(
                "turn.list",
                json!({"conversation_id": "coord-resume", "user_id": owner, "include_projection": false})
                    .as_object(),
                None,
                None,
            )
            .unwrap();
        let reply = turns
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["kind"] == json!("reply"))
            .unwrap();
        let turn_id = reply["turnId"].as_str().unwrap().to_owned();
        let attempt_id = reply["currentAttemptId"].as_str().unwrap().to_owned();

        let claim_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let claim = client
            .command(
                "worker_job.claim_next",
                json!({
                    "user_id": owner,
                    "task_kinds": ["conversation-attempt"],
                    "worker_id": "report-worker",
                    "lease_ms": 300_000,
                    "now_ms": claim_ms,
                })
                .as_object(),
                Some("claim-report-turn"),
                None,
            )
            .unwrap();
        let task_id = claim["taskId"].as_str().unwrap().to_owned();
        let fence = claim["fencingToken"].as_u64().unwrap();
        client
            .command(
                "turn.attempt.start",
                json!({
                    "user_id": owner,
                    "attempt_id": attempt_id,
                    "task_id": task_id,
                    "worker_claim": {"worker_id": "report-worker", "fencing_token": fence},
                })
                .as_object(),
                Some("start-report-turn"),
                None,
            )
            .unwrap();

        // 1. `resolve_scope` MUST succeed via `conversation.settings.projectPath` fallback even
        //    when `attempt_config` omitted `projectPath`.
        let scope_v1 = coordinator_binding::resolve_scope(
            &client,
            owner,
            "coord-resume",
            &turn_id,
            &attempt_id,
            &minimal_cfg,
        )
        .expect("resolve_scope must fall back to conversation settings.projectPath");
        assert_eq!(scope_v1.binding_revision, 1);
        assert_eq!(scope_v1.project_path, proj_str);

        // Archived conversation MUST still fail closed even when settings.projectPath matches.
        let archived_err = coordinator_binding::resolve_scope(
            &client,
            owner,
            "coord-archived",
            "t-arch",
            "a-arch",
            &minimal_cfg,
        )
        .expect_err("archived conversation must never resolve Coordinator authority");
        assert!(archived_err.contains("archived"), "{archived_err}");

        // 2. Bump the binding revision mid-turn (1 -> 2) for the EXACT SAME Coordinator.
        let rec2 = record_put(
            &client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &bkey,
            json!({
                "owner": owner,
                "user_id": owner,
                "projectPath": proj_str,
                "conversationId": "coord-resume",
                "availability": "available",
                "lifecycleState": "active",
                "reaffirmed": true,
            }),
            Some(rev1),
            "bind-rev-2",
        )
        .unwrap();
        assert_eq!(rec2["version"].as_u64(), Some(2));

        // 3. Call `report_to_user` using the turn-start `scope_v1` (stale revision 1).
        //    It MUST reconcile to live revision 2 and publish cleanly!
        let port = ProductionToolPort::new(proj_dir.clone(), owner, task_id, None, None)
            .with_storage(Arc::clone(&client), "coord-resume".to_owned())
            .with_data_root(db._root.clone())
            .with_session_role(SessionRole::ProjectCoordinatorL1)
            .with_coordinator_report(Binding {
                accepts_files: false,
                accepts_board_updates: true,
                accepts_board_deadlines: false,
                scope: scope_v1.clone(),
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                worker_claim: WorkerClaim {
                    worker_id: "report-worker".to_owned(),
                    fencing_token: fence,
                },
            });
        let cancel = CancelToken::new();
        let call = ToolCall {
            id: "call-report-reconcile".to_owned(),
            name: NAME.to_owned(),
            arguments: json!({
                "kind": "progress",
                "title": "Reconciled mid-turn binding revision",
                "message": "Board cleaned and status verified.",
            })
            .to_string(),
        };
        match port.run(&call, &cancel) {
            ToolRun::Finished { output, is_error } => {
                assert!(
                    !is_error,
                    "report_to_user must reconcile mid-turn binding revision bump: {output}"
                );
                let parsed: Value = serde_json::from_str(&output).unwrap();
                assert_eq!(parsed["published"], json!(true));
                assert_eq!(parsed["conversationId"], json!("coord-resume"));
            }
            other => panic!("unexpected ToolRun: {other:?}"),
        }

        // 4. Rebind the project to a DIFFERENT Coordinator (`coord-other`, rev 3).
        //    `report_to_user` MUST fail closed and name the rebound conversation!
        record_put(
            &client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &bkey,
            json!({
                "owner": owner,
                "user_id": owner,
                "projectPath": proj_str,
                "conversationId": "coord-other",
                "availability": "available",
                "lifecycleState": "active",
            }),
            Some(2),
            "bind-rev-3-rebound",
        )
        .unwrap();
        let call2 = ToolCall {
            id: "call-report-rebound".to_owned(),
            name: NAME.to_owned(),
            arguments: json!({
                "kind": "progress",
                "title": "Should fail after rebind",
                "message": "Must fail closed when project is bound to another conversation.",
            })
            .to_string(),
        };
        match port.run(&call2, &cancel) {
            ToolRun::Finished { output, is_error } => {
                assert!(is_error, "rebound project must fail closed: {output}");
                assert!(
                    output.contains("coord-other"),
                    "failure must name the rebound conversation: {output}"
                );
            }
            other => panic!("unexpected ToolRun: {other:?}"),
        }
    }
}
