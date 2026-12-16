use crate::execution_host::engine::{CommandControlClient, ControlEndpoint};
use http::StatusCode;
use serde_json::{json, Value};
use tofu_front_host::routes::execution::{
    LocalPaperBuildExecutionRequest, PaperBuildControl, PaperBuildExecutionRequest,
    TaskExecutionFailure,
};
use tofu_paper::paper_build::{retain_paper_build, PaperBuildStore};

use super::*;

struct StoragePaperStore<'a> {
    client: &'a tofu_storage_client::StorageV2Client,
    control: &'a PaperBuildControl,
}

impl PaperBuildStore for StoragePaperStore<'_> {
    fn command(&self, operation: &str, payload: &Value) -> Result<Value, String> {
        let command = |payload: &Value| {
            self.client
                .command(operation, payload.as_object(), None, None)
                .map_err(|error| format!("{error:?}"))
        };
        if operation == "paper.document.finish" {
            let mut payload = payload.clone();
            payload[tofu_contracts::paper_build_viewer::TASK_ID_FIELD] =
                json!(self.control.task_id);
            self.control
                .finish(|| -> Result<Option<Value>, String> {
                    let outcome = command(&payload)?;
                    Ok((outcome["viewer_cancelled"] != true).then_some(outcome))
                })?
                .ok_or_else(|| "Paper build cancelled".into())
        } else if self.control.cancelled() {
            Err("Paper build cancelled".into())
        } else {
            command(payload)
        }
    }
}

impl NativeExecution {
    pub(super) fn run_local_paper_build_impl(
        &self,
        request: &LocalPaperBuildExecutionRequest,
        control: &PaperBuildControl,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "paper_runtime_unavailable",
                "Paper build runtime unavailable",
                "The local paper compiler is unavailable.",
            )
        };
        let cancelled = || {
            TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "paper_build_cancelled",
                "Paper build cancelled",
                "The paper build no longer has an active viewer.",
            )
        };
        if control.cancelled() {
            return Err(cancelled());
        }
        let (storage, _) = self.compaction_storage.as_ref().ok_or_else(unavailable)?;
        if request.owner_user_id <= 0 || storage.owner_id() != request.owner_user_id as u64 {
            return Err(TaskExecutionFailure::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Permission denied",
                "The paper build belongs to another owner.",
            ));
        }
        let client = storage.as_ref();
        let source = json!({
            "source": "local",
            "project_root": request.project_root.clone(),
            "path": request.main_file.clone(),
            "main_file": request.main_file.clone(),
            "label": if request.label.is_empty() { "Local paper" } else { &request.label },
        });
        let mut register_payload = serde_json::Map::new();
        register_payload.insert("user_id".to_owned(), Value::from(request.owner_user_id));
        register_payload.insert("source".to_owned(), source);
        let registered = client
            .command(
                "paper.document.register",
                Some(&register_payload),
                None,
                None,
            )
            .map_err(|error| {
                TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "paper_build_unavailable",
                    "Paper build unavailable",
                    format!("register: {error:?}"),
                )
            })?;
        let document_id = registered["document_id"]
            .as_str()
            .ok_or_else(unavailable)?
            .to_owned();
        let request_key = format!(
            "{:x}",
            sha2::Sha256::digest(
                format!(
                    "{}:{}:{}",
                    request.conversation_id, document_id, control.task_id
                )
                .as_bytes()
            )
        );
        let mut request_payload = serde_json::Map::new();
        request_payload.insert("user_id".to_owned(), Value::from(request.owner_user_id));
        request_payload.insert("document_id".to_owned(), Value::String(document_id.clone()));
        request_payload.insert(
            "conversation_id".to_owned(),
            Value::String(request.conversation_id.clone()),
        );
        request_payload.insert("request_key".to_owned(), Value::String(request_key));
        let requested = client
            .command("paper.document.request", Some(&request_payload), None, None)
            .map_err(|error| {
                TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "paper_build_unavailable",
                    "Paper build unavailable",
                    format!("request: {error:?}"),
                )
            })?;
        let generation = requested["generation"].as_u64().ok_or_else(unavailable)?;
        let abandon = || {
            let payload = json!({
                "user_id": request.owner_user_id,
                "document_id": document_id,
                "generation": generation,
            });
            let _ = client.command("paper.document.abandon", payload.as_object(), None, None);
        };
        let build_id = uuid::Uuid::new_v4().simple().to_string();
        let engine = if request.engine.trim().is_empty() {
            "auto"
        } else {
            request.engine.as_str()
        };
        let result = match tofu_paper::build_runner::build_project_explicit(
            std::path::Path::new(&request.project_root),
            &request.main_file,
            request.owner_user_id,
            &document_id,
            &build_id,
            engine,
            &|| control.cancelled(),
        ) {
            Ok(result) => result,
            Err(error) => {
                abandon();
                if error.code() == Some("cancelled") {
                    return Err(cancelled());
                }
                return Err(TaskExecutionFailure::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "paper_build_failed",
                    "Paper build failed",
                    error.python_text(),
                ));
            }
        };
        let mut receipt = result.receipt;
        receipt["target"] = json!("host");
        let store = StoragePaperStore { client, control };
        let retained = match retain_paper_build(
            &store,
            request.owner_user_id as u64,
            &document_id,
            generation,
            &receipt,
            &result.artifacts,
        ) {
            Ok(retained) => retained,
            Err(error) => {
                abandon();
                if control.cancelled() {
                    return Err(cancelled());
                }
                return Err(TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "paper_build_unavailable",
                    "Paper build unavailable",
                    error.message.clone(),
                ));
            }
        };
        Ok(json!({
            "receipt": receipt,
            "document_id": document_id,
            "generation": generation,
            "published": retained["published"].as_bool().unwrap_or(false),
            "artifacts": result.artifacts.into_iter().map(|(name, _)| name).collect::<Vec<_>>(),
        }))
    }

    pub(super) fn run_paper_build_impl(
        &self,
        request: &PaperBuildExecutionRequest,
        control: &PaperBuildControl,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "paper_runtime_unavailable",
                "Paper build runtime unavailable",
                "The resident paper build owner is unavailable.",
            )
        };
        let (storage, _) = self.compaction_storage.as_ref().ok_or_else(unavailable)?;
        if request.owner_user_id <= 0 || storage.owner_id() != request.owner_user_id as u64 {
            return Err(TaskExecutionFailure::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Permission denied",
                "The paper build belongs to another owner.",
            ));
        }
        let path = self.resident_control.as_ref().ok_or_else(unavailable)?;
        let endpoint =
            ControlEndpoint::from_current_service_state(path).map_err(|_| unavailable())?;
        let cancel = tofu_core_rs::engine::cancel::CancelToken::new();
        let result = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    if control.wait_for_cancellation() {
                        cancel.cancel("paper viewer lease ended");
                    }
                })
                .map_err(|_| unavailable())?;
            let response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                CommandControlClient::call_paper_build(
                    &endpoint,
                    storage.owner_id(),
                    json!({
                        "project_id": request.project_id,
                        "viewer_task_id": control.task_id,
                        "mcp_server": request.mcp_server,
                        "main_file": request.main_file,
                        "conversation_id": request.conversation_id,
                    }),
                    &cancel,
                )
            }));
            control.close_wait();
            response.map_err(|_| unavailable())
        })?;
        result.map_err(|error| {
            if error.code == tofu_contracts::paper_build_viewer::CANCELLED_CODE {
                return TaskExecutionFailure::new(
                    StatusCode::CONFLICT,
                    tofu_contracts::paper_build_viewer::CANCELLED_CODE,
                    "Paper build cancelled",
                    "The browser no longer holds an active paper build subscription.",
                );
            }
            TaskExecutionFailure::new(
                StatusCode::BAD_GATEWAY,
                "paper_build_unavailable",
                "Paper build unavailable",
                format!("The resident paper build failed: {error:?}"),
            )
        })
    }
}
