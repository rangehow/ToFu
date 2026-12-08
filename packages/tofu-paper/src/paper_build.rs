//! End-to-end Overleaf paper-build composition.
//!
//! This module owns the ordering the product needs: register the owned
//! Overleaf document, request one build generation, execute the leased MCP
//! build, retain successful artifact bytes, and finish the document with the
//! immutable receipt. The MCP and storage transports are traits so the whole
//! sequence is testable without a live Overleaf account or authority.

use base64::Engine as _;

use crate::error::{PaperError, PaperResult};
use crate::overleaf_build::{
    check_active, execute_overleaf_build, OverleafArtifactSink, OverleafBuildRequest, OverleafMcp,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// `contracts/paper_build_v1.schema.json` `x-resource-limits.retained_chunk_bytes`.
const RETAINED_CHUNK_BYTES: usize = 262_144;

/// Owner-scoped storage command boundary (`paper.document.*`, `paper.artifact.*`).
pub trait PaperBuildStore {
    fn command(&self, operation: &str, payload: &Value) -> Result<Value, String>;
}

/// Inputs resolved by the engine before calling the composition.
#[derive(Clone, Debug)]
pub struct OverleafPaperBuildRequest {
    pub owner_user_id: u64,
    pub conversation_id: String,
    pub project_id: String,
    pub mcp_server: String,
    pub main_file: String,
    pub label: String,
    /// Caller-generated 32-hex build identity.
    pub build_id: String,
    pub now_ms: i64,
}

#[derive(Default)]
struct Artifacts {
    files: Vec<(String, Vec<u8>)>,
}

impl OverleafArtifactSink for Artifacts {
    fn put(&mut self, name: &str, bytes: &[u8]) -> Result<(), String> {
        self.files.push((name.to_owned(), bytes.to_vec()));
        Ok(())
    }
}

fn store_error(operation: &str, error: String) -> PaperError {
    PaperError::build_error(
        "overleaf_unavailable",
        format!("{operation} failed: {error}"),
    )
}

fn command(store: &dyn PaperBuildStore, operation: &str, payload: Value) -> PaperResult<Value> {
    store
        .command(operation, &payload)
        .map_err(|error| store_error(operation, error))
}

fn required_text(value: &Value, key: &str) -> PaperResult<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            PaperError::build_error(
                "overleaf_capability",
                format!("storage response is missing {key}"),
            )
        })
}

fn upload_id(build_id: &str) -> String {
    let digest = Sha256::digest(format!("overleaf-upload:{build_id}").as_bytes());
    hex::encode(digest)[..32].to_owned()
}

fn request_key(conversation: &str, build_id: &str) -> String {
    hex::encode(Sha256::digest(
        format!("{conversation}:{build_id}").as_bytes(),
    ))
}

fn artifact_bytes<'a>(files: &'a [(String, Vec<u8>)], name: &str) -> PaperResult<&'a [u8]> {
    files
        .iter()
        .find(|(candidate, _)| candidate == name)
        .map(|(_, bytes)| bytes.as_slice())
        .ok_or_else(|| {
            PaperError::build_error(
                "transfer_data",
                format!("retained artifact {name} has no transferred bytes"),
            )
        })
}

/// Validate the receipt's artifact metadata against transferred bytes before
/// anything is retained.
fn verify_artifacts(receipt: &Value, files: &[(String, Vec<u8>)]) -> PaperResult<()> {
    let artifacts = receipt["artifacts"].as_array().cloned().unwrap_or_default();
    for artifact in &artifacts {
        let name = artifact["name"].as_str().unwrap_or_default();
        let bytes = artifact_bytes(files, name)?;
        let digest = hex::encode(Sha256::digest(bytes));
        if artifact["sha256"].as_str() != Some(digest.as_str())
            || artifact["size_bytes"].as_u64() != Some(bytes.len() as u64)
        {
            return Err(PaperError::build_error(
                "transfer_data",
                "transferred artifact differs from the build receipt",
            ));
        }
    }
    Ok(())
}

fn retain_success(
    store: &dyn PaperBuildStore,
    owner_user_id: u64,
    document_id: &str,
    generation: u64,
    receipt: &Value,
    files: &[(String, Vec<u8>)],
) -> PaperResult<Value> {
    let build_id = receipt["build_id"].as_str().unwrap_or("");
    let proof = json!({
        "user_id": owner_user_id,
        "document_id": document_id,
        "build_id": build_id,
        "upload_id": upload_id(build_id),
    });
    let mut prepare = proof.clone();
    prepare["receipt"] = receipt.clone();
    command(store, "paper.artifact.prepare", prepare)?;
    let mut sequence = 0usize;
    for artifact in receipt["artifacts"].as_array().cloned().unwrap_or_default() {
        let name = artifact["name"].as_str().unwrap_or_default();
        let bytes = artifact_bytes(files, name)?;
        for chunk in bytes.chunks(RETAINED_CHUNK_BYTES) {
            command(
                store,
                "paper.artifact.append",
                json!({
                    "user_id": owner_user_id,
                    "document_id": document_id,
                    "build_id": build_id,
                    "upload_id": upload_id(build_id),
                    "sequence": sequence,
                    "data": base64::engine::general_purpose::STANDARD.encode(chunk),
                }),
            )?;
            sequence += 1;
        }
    }
    command(store, "paper.artifact.seal", proof.clone())?;
    command(
        store,
        "paper.document.finish",
        json!({
            "user_id": owner_user_id,
            "document_id": document_id,
            "generation": generation,
            "receipt": receipt,
            "proof": proof,
        }),
    )
}

fn finish_failure(
    store: &dyn PaperBuildStore,
    owner_user_id: u64,
    document_id: &str,
    generation: u64,
    receipt: &Value,
) -> PaperResult<Value> {
    command(
        store,
        "paper.document.finish",
        json!({
            "user_id": owner_user_id,
            "document_id": document_id,
            "generation": generation,
            "receipt": receipt,
        }),
    )
}

/// Read the conversation's retained paper-document projection for diagnostics.
///
/// `paper.document.current` follows the same source pointer the preview uses,
/// so this reports the latest retained receipt without compiling or mutating
/// the document.
pub fn read_paper_build_diagnostics(
    store: &dyn PaperBuildStore,
    owner_user_id: u64,
    conversation_id: &str,
) -> PaperResult<Value> {
    let projection = command(
        store,
        "paper.document.current",
        json!({"user_id": owner_user_id, "conversation_id": conversation_id}),
    )?;
    if projection.is_null() {
        return Ok(json!({
            "document_id": Value::Null,
            "status": "unselected",
            "receipt": Value::Null,
        }));
    }
    Ok(json!({
        "document_id": projection["document_id"],
        "status": projection["status"],
        "receipt": projection["receipt"],
    }))
}

/// Verify and retain one assembled receipt plus its artifact bytes.
///
/// Successful receipts are uploaded and published through
/// `paper.artifact.prepare/append/seal` + `paper.document.finish`; failed
/// receipts finish the document without artifact retention.
pub fn retain_paper_build(
    store: &dyn PaperBuildStore,
    owner_user_id: u64,
    document_id: &str,
    generation: u64,
    receipt: &Value,
    files: &[(String, Vec<u8>)],
) -> PaperResult<Value> {
    verify_artifacts(receipt, files)?;
    if receipt["status"].as_str() == Some("success") {
        retain_success(
            store,
            owner_user_id,
            document_id,
            generation,
            receipt,
            files,
        )
    } else {
        finish_failure(store, owner_user_id, document_id, generation, receipt)
    }
}

/// Register, execute, retain and finish one Overleaf build.
///
/// Successful builds return `{receipt, document_id, generation, published,
/// artifacts}` after `paper.document.finish` reports publication. Failed
/// compiles still finish the document with their failed receipt, so the
/// preview shows the log instead of a stale success.
pub fn run_overleaf_paper_build(
    mcp: &dyn OverleafMcp,
    store: &dyn PaperBuildStore,
    request: &OverleafPaperBuildRequest,
) -> PaperResult<Value> {
    if request.owner_user_id == 0
        || request.conversation_id.is_empty()
        || request.mcp_server.is_empty()
        || request.main_file.is_empty()
        || request.build_id.len() != 32
        || !request
            .build_id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(PaperError::build_error(
            "overleaf_capability",
            "Invalid Overleaf paper build request",
        ));
    }
    check_active(mcp)?;
    let registered = command(
        store,
        "paper.document.register",
        json!({
            "user_id": request.owner_user_id,
            "source": {
                "source": "overleaf",
                "project_id": request.project_id,
                "mcp_server": request.mcp_server,
                "main_file": request.main_file,
                "label": if request.label.is_empty() { "Overleaf" } else { request.label.as_str() },
            },
        }),
    )?;
    let document_id = required_text(&registered, "document_id")?;
    check_active(mcp)?;
    let requested = command(
        store,
        "paper.document.request",
        json!({
            "user_id": request.owner_user_id,
            "document_id": document_id,
            "conversation_id": request.conversation_id,
            "request_key": request_key(&request.conversation_id, &request.build_id),
        }),
    )?;
    let generation = requested["generation"].as_u64().ok_or_else(|| {
        PaperError::build_error("overleaf_capability", "missing build generation")
    })?;

    let build = OverleafBuildRequest {
        owner_user_id: request.owner_user_id,
        project_id: request.project_id.clone(),
        build_id: request.build_id.clone(),
        document_id: document_id.clone(),
        main_file: request.main_file.clone(),
        build_tool: format!("mcp__{}__paper_build_bundle", request.mcp_server),
        read_tool: format!("mcp__{}__paper_read_artifact", request.mcp_server),
        release_tool: format!("mcp__{}__paper_release_build", request.mcp_server),
        started_at_ms: request.now_ms,
        completed_at_ms: request.now_ms,
    };
    let mut artifacts = Artifacts::default();
    let executed = execute_overleaf_build(&build, mcp, &mut artifacts).and_then(|outcome| {
        check_active(mcp)?;
        Ok(outcome)
    });
    let outcome = match executed {
        Ok(outcome) => outcome,
        Err(error) => {
            let _ = store.command(
                "paper.document.abandon",
                &json!({
                    "user_id": request.owner_user_id,
                    "document_id": document_id,
                    "generation": generation,
                }),
            );
            return Err(error);
        }
    };
    let receipt = outcome["receipt"].clone();
    let finished = retain_paper_build(
        store,
        request.owner_user_id,
        &document_id,
        generation,
        &receipt,
        &artifacts.files,
    )
    .and_then(|result| {
        if result["viewer_cancelled"] == true {
            return Err(PaperError::build_error(
                "paper_build_cancelled",
                "The paper viewer subscription ended",
            ));
        }
        Ok(result)
    });
    let finished = match finished {
        Ok(result) => result,
        Err(error) => {
            let _ = store.command(
                "paper.document.abandon",
                &json!({
                    "user_id": request.owner_user_id,
                    "document_id": document_id,
                    "generation": generation,
                }),
            );
            return Err(error);
        }
    };
    Ok(json!({
        "receipt": receipt,
        "document_id": document_id,
        "generation": generation,
        "published": finished["published"].as_bool().unwrap_or(false),
        "artifacts": artifacts.files.into_iter().map(|(name, _)| name).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overleaf_build::OverleafMcp;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct MockMcp {
        success: bool,
        stop_on_release: bool,
        stopped: Cell<bool>,
    }

    impl OverleafMcp for MockMcp {
        fn call(&self, tool: &str, payload: &Value) -> Result<Value, String> {
            let project = payload["project_id"].as_str().unwrap_or_default();
            let request_id = payload["request_id"].as_str().unwrap_or_default();
            let lease = "e".repeat(64);
            if tool.ends_with("paper_build_bundle") {
                let artifacts = if self.success {
                    json!([{"name":"document.pdf","sha256":hex::encode(Sha256::digest(b"pdf")),"size_bytes":3}])
                } else {
                    json!([{"name":"build.log","sha256":hex::encode(Sha256::digest(b"boom")),"size_bytes":4}])
                };
                return Ok(json!({
                    "schema_version": 1,
                    "owner_user_id": 7,
                    "project_id": project,
                    "request_id": request_id,
                    "lease_token": lease,
                    "remote_build_id": request_id,
                    "compile_status": if self.success { "success" } else { "failed" },
                    "version_verified": false,
                    "source_digest": null,
                    "expires_in_seconds": 120,
                    "main_file": "main.tex",
                    "artifacts": artifacts,
                }));
            }
            if tool.ends_with("paper_read_artifact") {
                let artifact = payload["artifact"].as_str().unwrap_or_default();
                let data = if artifact == "document.pdf" {
                    "pdf"
                } else {
                    "boom"
                };
                return Ok(json!({
                    "schema_version": 1,
                    "owner_user_id": 7,
                    "project_id": project,
                    "request_id": request_id,
                    "artifact": artifact,
                    "offset": 0,
                    "data": base64::engine::general_purpose::STANDARD.encode(data),
                    "eof": true,
                }));
            }
            if tool.ends_with("paper_release_build") {
                if self.stop_on_release {
                    self.stopped.set(true);
                }
                return Ok(json!({"released": true}));
            }
            Err(format!("unexpected tool {tool}"))
        }
        fn cancelled(&self) -> bool {
            self.stopped.get()
        }
    }

    #[derive(Default)]
    struct MockStore {
        calls: RefCell<Vec<(String, Value)>>,
    }

    impl PaperBuildStore for MockStore {
        fn command(&self, operation: &str, payload: &Value) -> Result<Value, String> {
            self.calls
                .borrow_mut()
                .push((operation.to_owned(), payload.clone()));
            match operation {
                "paper.document.register" => Ok(json!({"document_id": "d".repeat(64)})),
                "paper.document.current" => Ok(json!({
                    "document_id": "d".repeat(64),
                    "status": "ready",
                    "receipt": {"build_id": "b".repeat(32), "status": "success"},
                })),
                "paper.document.request" => Ok(json!({"generation": 3})),
                "paper.artifact.prepare" => Ok(json!({"next_sequence": 0})),
                "paper.artifact.append" => Ok(json!({"next_sequence": 1})),
                "paper.artifact.seal" => Ok(json!({"sealed": true})),
                "paper.document.finish" => Ok(json!({
                    "current": true,
                    "published": payload.get("proof").is_some(),
                })),
                "paper.document.abandon" => Ok(json!({"abandoned": true})),
                other => Err(format!("unexpected operation {other}")),
            }
        }
    }

    fn request() -> OverleafPaperBuildRequest {
        OverleafPaperBuildRequest {
            owner_user_id: 7,
            conversation_id: "conv".into(),
            project_id: "a".repeat(24),
            mcp_server: "overleaf".into(),
            main_file: "main.tex".into(),
            label: "Paper".into(),
            build_id: "b".repeat(32),
            now_ms: 1_800_000_000_000,
        }
    }

    #[test]
    fn diagnostics_read_the_current_retained_receipt() {
        let store = MockStore::default();
        let view = read_paper_build_diagnostics(&store, 7, "conv").unwrap();
        assert_eq!(view["document_id"], "d".repeat(64));
        assert_eq!(view["receipt"]["build_id"], "b".repeat(32));
        assert_eq!(view["receipt"]["status"], "success");
    }

    #[test]
    fn composes_build_retention_and_publication_end_to_end() {
        let mcp = MockMcp {
            success: true,
            ..MockMcp::default()
        };
        let store = MockStore::default();
        let outcome = run_overleaf_paper_build(&mcp, &store, &request()).unwrap();
        assert_eq!(outcome["published"], true);
        assert_eq!(outcome["generation"], 3);
        assert_eq!(outcome["receipt"]["target"], "overleaf");
        assert_eq!(outcome["artifacts"], json!(["document.pdf"]));
        let calls = store.calls.borrow();
        let ops: Vec<&str> = calls.iter().map(|(op, _)| op.as_str()).collect();
        assert_eq!(
            ops,
            [
                "paper.document.register",
                "paper.document.request",
                "paper.artifact.prepare",
                "paper.artifact.append",
                "paper.artifact.seal",
                "paper.document.finish",
            ]
        );
        assert_eq!(calls[2].1["user_id"], 7);
        assert!(calls[2].1["receipt"]["status"] == "success");
        assert_eq!(calls[5].1["generation"], 3);
        assert!(calls[5].1.get("proof").is_some());
    }

    #[test]
    fn stop_at_lease_release_abandons_the_exact_generation_before_retention() {
        let mcp = MockMcp {
            success: true,
            stop_on_release: true,
            ..MockMcp::default()
        };
        let store = MockStore::default();
        let error = run_overleaf_paper_build(&mcp, &store, &request()).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("paper_build_cancelled"));
        let calls = store.calls.borrow();
        let ops: Vec<&str> = calls.iter().map(|(op, _)| op.as_str()).collect();
        assert_eq!(
            ops,
            [
                "paper.document.register",
                "paper.document.request",
                "paper.document.abandon"
            ]
        );
        assert_eq!(
            calls[2].1,
            json!({"user_id":7,"document_id":"d".repeat(64),"generation":3})
        );
    }

    #[test]
    fn a_failed_compile_finishes_with_the_log_receipt_and_no_retention() {
        let mcp = MockMcp::default();
        let store = MockStore::default();
        let outcome = run_overleaf_paper_build(&mcp, &store, &request()).unwrap();
        assert_eq!(outcome["receipt"]["status"], "failed");
        assert_eq!(outcome["published"], false);
        let calls = store.calls.borrow();
        let ops: Vec<&str> = calls.iter().map(|(op, _)| op.as_str()).collect();
        assert_eq!(
            ops,
            [
                "paper.document.register",
                "paper.document.request",
                "paper.document.finish",
            ]
        );
        assert!(calls[2].1.get("proof").is_none());
        assert_eq!(calls[2].1["receipt"]["status"], "failed");
    }
}
