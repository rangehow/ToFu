//! Native `paper_build` tool: Overleaf compile, verified receipt, retention.
//!
//! The engine resolves the selected Overleaf binding from the tool arguments
//! (the caller supplies the project, MCP server and main file), executes the
//! leased build through the connected MCP server, and retains the receipt
//! through the storage authority. Local host/desktop builds remain on their
//! existing node path.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tofu_contracts::paper_build_viewer;
use tofu_paper::error::PaperError;
use tofu_paper::overleaf_build::OverleafMcp;
use tofu_paper::paper_build::{
    read_paper_build_diagnostics, run_overleaf_paper_build, OverleafPaperBuildRequest,
    PaperBuildStore,
};
use tofu_storage_client::StorageV2Client;

use super::mcp::McpHostClient;
use super::ProductionToolPort;
use crate::engine::cancel::CancelToken;
use crate::engine::types::{ToolCall, ToolRun};

struct HostMcp<'a> {
    client: &'a McpHostClient,
    owner: u64,
    cancel: &'a CancelToken,
}

impl OverleafMcp for HostMcp<'_> {
    fn call(&self, tool: &str, payload: &Value) -> Result<Value, String> {
        self.client
            .call_tool(self.owner, tool, payload.clone(), self.cancel)
            .map_err(|error| format!("{error:?}"))
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn release(&self, tool: &str, payload: &Value) -> Result<Value, String> {
        let cleanup = CancelToken::new();
        self.client
            .call_tool(self.owner, tool, payload.clone(), &cleanup)
            .map_err(|error| format!("{error:?}"))
    }
}

struct StorageStore<'a> {
    client: &'a StorageV2Client,
    viewer_task_id: Option<&'a str>,
}

impl PaperBuildStore for StorageStore<'_> {
    fn command(&self, operation: &str, payload: &Value) -> Result<Value, String> {
        let mut payload = payload.clone();
        if operation == "paper.document.finish" {
            if let Some(task_id) = self.viewer_task_id {
                payload[paper_build_viewer::TASK_ID_FIELD] = Value::from(task_id);
            }
        }
        self.client
            .command(operation, payload.as_object(), None, None)
            .map_err(|error| format!("{error:?}"))
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn hex_digest(seed: &str) -> String {
    Sha256::digest(seed.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn build_id(owner: u64, conversation: &str, task: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{owner}:{conversation}:{task}:{}:{sequence}", now_ms());
    hex_digest(&seed).chars().take(32).collect()
}

fn diagnostics_verdict(view: &Value) -> (String, bool) {
    if view["document_id"].is_null() {
        return (
            "No paper document is selected in this conversation; select a source and call action=compile."
                .into(),
            false,
        );
    }
    let document = view["document_id"]
        .as_str()
        .map(|id| id.chars().take(12).collect::<String>())
        .unwrap_or_default();
    let receipt = &view["receipt"];
    if receipt.is_null() {
        return (
            format!(
                "No retained build for document {document} (status {}). Call action=compile to verify the current sources.",
                view["status"].as_str().unwrap_or("unknown")
            ),
            false,
        );
    }
    let build = receipt["build_id"]
        .as_str()
        .map(|id| id.chars().take(8).collect::<String>())
        .unwrap_or_default();
    if receipt["status"].as_str() == Some("success") {
        return (
            format!(
                "Latest retained build {build} succeeded (document {document}, main {}).",
                receipt["main_file"].as_str().unwrap_or("")
            ),
            false,
        );
    }
    let detail = receipt["diagnostics"]
        .as_array()
        .and_then(|rows| rows.first())
        .and_then(|row| row["message"].as_str())
        .unwrap_or("inspect the retained build log");
    (
        format!("Latest retained build {build} failed: {detail}"),
        false,
    )
}

fn verdict(outcome: &Value) -> (String, bool) {
    let receipt = &outcome["receipt"];
    let status = receipt["status"].as_str().unwrap_or("failed");
    let build = receipt["build_id"].as_str().unwrap_or("");
    let short: String = build.chars().take(8).collect();
    if status == "success" {
        let main = receipt["main_file"].as_str().unwrap_or("");
        return (
            format!(
                "Overleaf build succeeded (build {short}, main {main}). The verified PDF is retained for preview."
            ),
            false,
        );
    }
    let diagnostics = receipt["diagnostics"]
        .as_array()
        .and_then(|rows| rows.first())
        .and_then(|row| row["message"].as_str())
        .unwrap_or("inspect the retained build log");
    (
        format!("Overleaf build failed (build {short}): {diagnostics}"),
        true,
    )
}

/// Execute one owner-scoped Overleaf build through the resident MCP host and
/// storage authority. The tool handler and the resident control method share
/// this exact composition.
pub(crate) fn run_for_owner(
    mcp: &McpHostClient,
    storage: &StorageV2Client,
    owner: u64,
    conversation: &str,
    task: &str,
    project_id: &str,
    mcp_server: &str,
    main_file: &str,
    cancel: &CancelToken,
    viewer_task_id: Option<&str>,
) -> Result<Value, PaperError> {
    if let Some(task_id) = viewer_task_id {
        let selector = serde_json::json!({
            "namespace":paper_build_viewer::TASK_NAMESPACE,
            "key":paper_build_viewer::task_key(owner, task_id),
        });
        let lease = storage
            .query("record.get", selector.as_object(), None, None)
            .map_err(|_| {
                PaperError::build_error(
                    "paper_runtime_unavailable",
                    "The paper viewer store is unavailable",
                )
            })?;
        if lease["value"]["conversation_id"] != conversation
            || !paper_build_viewer::is_attached(&lease["value"], owner, task_id, now_ms() as u64)
        {
            return Err(PaperError::build_error(
                paper_build_viewer::CANCELLED_CODE,
                "The paper viewer subscription ended",
            ));
        }
    }
    let request = OverleafPaperBuildRequest {
        owner_user_id: owner,
        conversation_id: conversation.to_owned(),
        project_id: project_id.to_owned(),
        mcp_server: mcp_server.to_owned(),
        main_file: main_file.to_owned(),
        label: main_file.to_owned(),
        build_id: build_id(owner, conversation, task),
        now_ms: now_ms(),
    };
    let mcp = HostMcp {
        client: mcp,
        owner,
        cancel,
    };
    let store = StorageStore {
        client: storage,
        viewer_task_id,
    };
    run_overleaf_paper_build(&mcp, &store, &request)
}

impl ProductionToolPort {
    pub(super) fn run_paper_build(
        &self,
        _call: &ToolCall,
        args: &Value,
        cancel: &CancelToken,
    ) -> ToolRun {
        let Some(storage) = self.storage_client.as_ref() else {
            return ToolRun::RefusedBeforeEntry {
                reason: "paper_build requires the owner storage authority".into(),
            };
        };
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("compile");
        if action == "diagnostics" {
            let store = StorageStore {
                client: storage,
                viewer_task_id: None,
            };
            return match read_paper_build_diagnostics(
                &store,
                self.owner_user_id,
                &self.conversation_id,
            ) {
                Ok(view) => {
                    let (output, is_error) = diagnostics_verdict(&view);
                    ToolRun::Finished { output, is_error }
                }
                Err(error) => ToolRun::Finished {
                    output: format!("Could not read the retained paper build: {}", error.message),
                    is_error: true,
                },
            };
        }
        if action != "compile" {
            return ToolRun::Finished {
                output: "paper_build action must be compile or diagnostics.".into(),
                is_error: true,
            };
        }
        let Some(mcp) = self.mcp_client.as_ref() else {
            return ToolRun::RefusedBeforeEntry {
                reason: "paper_build requires the owner MCP host".into(),
            };
        };
        let source = args
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("overleaf");
        if source != "overleaf" {
            return ToolRun::RefusedBeforeEntry {
                reason: "Local paper builds use the host/desktop build path; paper_build currently compiles selected Overleaf projects.".into(),
            };
        }
        let requested_main = args
            .get("main_file")
            .and_then(Value::as_str)
            .or_else(|| args.get("path").and_then(Value::as_str))
            .unwrap_or("")
            .trim();
        let project_id = args
            .get("project_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let mcp_server = args
            .get("mcp_server")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if project_id.is_empty() || mcp_server.is_empty() || requested_main.is_empty() {
            return ToolRun::RefusedBeforeEntry {
                reason: "paper_build needs the selected Overleaf project_id, mcp_server and main_file; select the project or pass them explicitly.".into(),
            };
        }
        if cancel.is_cancelled() {
            return ToolRun::Cancelled { entered: false };
        }
        match run_for_owner(
            mcp,
            storage,
            self.owner_user_id,
            &self.conversation_id,
            &self.task_id,
            project_id,
            mcp_server,
            requested_main,
            cancel,
            None,
        ) {
            Ok(outcome) => {
                let (output, is_error) = verdict(&outcome);
                ToolRun::Finished { output, is_error }
            }
            Err(_) if cancel.is_cancelled() => ToolRun::Cancelled { entered: true },
            Err(error) => ToolRun::Finished {
                output: format!("Overleaf build failed: {error}"),
                is_error: true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn build_identity_is_stable_length_and_unique() {
        let first = build_id(7, "conv", "task");
        assert_eq!(first.len(), 32);
        assert!(first
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        let second = build_id(7, "conv", "task");
        assert_ne!(first, second);
    }

    #[test]
    fn diagnostics_report_unselected_empty_and_retained_builds() {
        let (output, error) = diagnostics_verdict(&json!({
            "document_id": null, "status": "unselected", "receipt": null
        }));
        assert!(!error);
        assert!(output.contains("No paper document"), "{output}");

        let (output, error) = diagnostics_verdict(&json!({
            "document_id": "d".repeat(64), "status": "ready", "receipt": null
        }));
        assert!(!error);
        assert!(output.contains("No retained build"), "{output}");

        let (output, error) = diagnostics_verdict(&json!({
            "document_id": "d".repeat(64), "status": "ready",
            "receipt": {"build_id": "b".repeat(32), "status": "failed",
                "diagnostics": [{"message": "Undefined control sequence"}]}
        }));
        assert!(!error);
        assert!(output.contains("Undefined control sequence"), "{output}");

        let (output, error) = diagnostics_verdict(&json!({
            "document_id": "d".repeat(64), "status": "ready",
            "receipt": {"build_id": "b".repeat(32), "status": "success", "main_file": "main.tex"}
        }));
        assert!(!error);
        assert!(output.contains("succeeded"), "{output}");
    }

    #[test]
    fn verdict_marks_failed_receipts() {
        let (output, error) = verdict(&json!({
            "receipt": {"build_id": "b".repeat(32), "status": "failed",
                "diagnostics": [{"message": "Undefined control sequence"}]}
        }));
        assert!(error);
        assert!(output.contains("Undefined control sequence"), "{output}");
        let (output, error) = verdict(&json!({
            "receipt": {"build_id": "b".repeat(32), "status": "success", "main_file": "main.tex"}
        }));
        assert!(!error);
        assert!(output.contains("succeeded"), "{output}");
    }
}
