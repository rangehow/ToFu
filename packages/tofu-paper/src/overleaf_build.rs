//! Overleaf paper-build execution over the MCP artifact lease protocol.
//!
//! The scheduler/storage layers are transport-neutral here: a caller supplies
//! the bound MCP tool names and a [`OverleafMcp`] transport, and receives a
//! validated `PaperBuildReceiptV1` plus verified artifact bytes through an
//! [`OverleafArtifactSink`]. The protocol is the one the retired preview path
//! used: `paper_build_bundle` -> leased manifest -> bounded
//! `paper_read_artifact` chunks -> `paper_release_build`.
//!
//! This module performs no filesystem or process I/O. The product host adapts
//! `McpHostClient` to [`OverleafMcp`] and its artifact cache to the sink, so the
//! same orchestration stays testable with a mock MCP server.

use crate::build_ops::base64_decode_strict;
use crate::error::{PaperError, PaperResult};
use crate::overleaf_ops::{
    build_overleaf_receipt, max_overleaf_artifact_bytes, plan_overleaf_chunk_reads,
    verify_overleaf_chunk,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

/// `contracts/paper_build_v1.schema.json` `x-resource-limits.transfer_chunk_bytes`.
const TRANSFER_CHUNK_BYTES: usize = 65_536;
/// The MCP manifest carries at most these three artifact names.
const ARTIFACT_NAMES: [&str; 3] = ["document.pdf", "document.synctex.gz", "build.log"];

/// A bound owner-scoped Overleaf build request.
#[derive(Clone, Debug)]
pub struct OverleafBuildRequest {
    pub owner_user_id: u64,
    pub project_id: String,
    pub build_id: String,
    pub document_id: String,
    pub main_file: String,
    /// Namespaced MCP tool names from the selected server (`mcp__overleaf__...`).
    pub build_tool: String,
    pub read_tool: String,
    pub release_tool: String,
    pub started_at_ms: i64,
    pub completed_at_ms: i64,
}

/// Bound MCP tool transport. `tool` is the namespaced name the host resolved
/// from the selected server's advertised capabilities.
pub trait OverleafMcp {
    fn call(&self, tool: &str, payload: &Value) -> Result<Value, String>;

    fn cancelled(&self) -> bool {
        false
    }

    /// Release the verified lease even when cancellation ended build work.
    fn release(&self, tool: &str, payload: &Value) -> Result<Value, String> {
        self.call(tool, payload)
    }
}

pub(crate) fn check_active(mcp: &dyn OverleafMcp) -> PaperResult<()> {
    if mcp.cancelled() {
        return Err(PaperError::build_error(
            "paper_build_cancelled",
            "Paper build cancelled",
        ));
    }
    Ok(())
}

/// Verified artifact destination. Bytes are handed over only after the leased
/// chunk plan and the manifest SHA-256 both verify.
pub trait OverleafArtifactSink {
    fn put(&mut self, name: &str, bytes: &[u8]) -> Result<(), String>;
}

fn invalid(message: impl Into<String>) -> PaperError {
    PaperError::build_error("overleaf_capability", message)
}

fn identity_error(message: impl Into<String>) -> PaperError {
    PaperError::build_error("build_identity", message)
}

fn unavailable(message: impl Into<String>) -> PaperError {
    PaperError::build_error("overleaf_unavailable", message)
}

fn hex_len(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn char_len(value: &str) -> usize {
    value.chars().count()
}

fn validate_request(request: &OverleafBuildRequest) -> PaperResult<()> {
    if request.owner_user_id == 0 {
        return Err(invalid("Overleaf paper build requires an owner"));
    }
    if !hex_len(&request.project_id, 24) {
        return Err(invalid("Invalid Overleaf project identity"));
    }
    if !hex_len(&request.build_id, 32) {
        return Err(invalid("Invalid Overleaf build identity"));
    }
    if !hex_len(&request.document_id, 64) {
        return Err(invalid("Invalid Overleaf document identity"));
    }
    if char_len(&request.main_file) > 512 {
        return Err(invalid("Overleaf main file is too long"));
    }
    if request.build_tool.is_empty()
        || request.read_tool.is_empty()
        || request.release_tool.is_empty()
    {
        return Err(invalid("Overleaf paper export capabilities are incomplete"));
    }
    if request.build_tool == request.read_tool
        || request.build_tool == request.release_tool
        || request.read_tool == request.release_tool
    {
        return Err(invalid("Overleaf paper export capabilities are ambiguous"));
    }
    if request.completed_at_ms < request.started_at_ms {
        return Err(invalid("Overleaf build completion precedes its start"));
    }
    Ok(())
}

fn validate_lease<'a>(
    request: &OverleafBuildRequest,
    manifest: &'a Value,
) -> PaperResult<(&'a Map<String, Value>, &'a str)> {
    let object = manifest
        .as_object()
        .ok_or_else(|| identity_error("Overleaf build manifest is not an object"))?;
    if object.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err(identity_error(
            "Overleaf build manifest version is unsupported",
        ));
    }
    if object.get("owner_user_id").and_then(Value::as_u64) != Some(request.owner_user_id) {
        return Err(identity_error(
            "MCP paper build identity does not match the request",
        ));
    }
    if object.get("project_id").and_then(Value::as_str) != Some(request.project_id.as_str()) {
        return Err(identity_error(
            "MCP paper build identity does not match the request",
        ));
    }
    if object.get("request_id").and_then(Value::as_str) != Some(request.build_id.as_str()) {
        return Err(identity_error(
            "MCP paper build identity does not match the request",
        ));
    }
    let lease = object
        .get("lease_token")
        .and_then(Value::as_str)
        .filter(|token| hex_len(token, 64))
        .ok_or_else(|| identity_error("Overleaf build lease token is invalid"))?;
    Ok((object, lease))
}

fn validate_manifest(
    request: &OverleafBuildRequest,
    object: &Map<String, Value>,
) -> PaperResult<Vec<Value>> {
    let allowed = [
        "schema_version",
        "owner_user_id",
        "project_id",
        "request_id",
        "lease_token",
        "remote_build_id",
        "compile_status",
        "version_verified",
        "source_digest",
        "expires_in_seconds",
        "artifacts",
        "main_file",
    ];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(identity_error("Overleaf build manifest has unknown fields"));
    }
    let remote_build = object
        .get("remote_build_id")
        .and_then(Value::as_str)
        .filter(|id| {
            !id.is_empty()
                && char_len(id) <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .ok_or_else(|| identity_error("Overleaf remote build identity is invalid"))?;
    let _ = remote_build;
    if !matches!(
        object.get("compile_status").and_then(Value::as_str),
        Some("success" | "failed")
    ) {
        return Err(identity_error("Overleaf build status is invalid"));
    }
    if object.get("version_verified").and_then(Value::as_bool) != Some(false)
        || !object.get("source_digest").is_some_and(Value::is_null)
    {
        return Err(identity_error(
            "Overleaf build must stay unverified until source revision is confirmed",
        ));
    }
    if !object
        .get("expires_in_seconds")
        .and_then(Value::as_u64)
        .is_some_and(|seconds| (1..=120).contains(&seconds))
    {
        return Err(identity_error("Overleaf build lease duration is invalid"));
    }
    let manifest_main = object.get("main_file").and_then(Value::as_str);
    if object
        .get("main_file")
        .is_some_and(|value| !value.is_null())
        && manifest_main.is_none()
    {
        return Err(identity_error("Overleaf build main file is invalid"));
    }
    if manifest_main.is_some_and(|main| char_len(main) > 512) {
        return Err(identity_error("Overleaf build main file is invalid"));
    }
    if !request.main_file.is_empty() && manifest_main.is_some_and(|main| main != request.main_file)
    {
        return Err(PaperError::build_error(
            "overleaf_main_file",
            "Overleaf compiled a different main document",
        ));
    }
    let Some(artifacts) = object.get("artifacts").and_then(Value::as_array) else {
        return Err(identity_error("Overleaf build artifacts are invalid"));
    };
    if artifacts.is_empty() || artifacts.len() > ARTIFACT_NAMES.len() {
        return Err(identity_error("Overleaf build artifacts are invalid"));
    }
    let max_artifact_bytes = max_overleaf_artifact_bytes();
    let mut seen = [false; ARTIFACT_NAMES.len()];
    let mut total_size: u64 = 0;
    for artifact in artifacts {
        let Some(artifact) = artifact.as_object() else {
            return Err(identity_error("Overleaf build artifact is invalid"));
        };
        if artifact.len() != 3
            || !artifact.contains_key("name")
            || !artifact.contains_key("sha256")
            || !artifact.contains_key("size_bytes")
        {
            return Err(identity_error("Overleaf build artifact is invalid"));
        }
        let name = artifact
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(index) = ARTIFACT_NAMES
            .iter()
            .position(|candidate| *candidate == name)
        else {
            return Err(identity_error("Overleaf build artifact name is invalid"));
        };
        if seen[index] {
            return Err(identity_error("Overleaf build artifact is duplicated"));
        }
        seen[index] = true;
        if !artifact
            .get("sha256")
            .and_then(Value::as_str)
            .is_some_and(|sha| hex_len(sha, 64))
        {
            return Err(identity_error("Overleaf build artifact is invalid"));
        }
        let Some(size) = artifact
            .get("size_bytes")
            .and_then(Value::as_u64)
            .filter(|size| *size > 0)
        else {
            return Err(identity_error("Overleaf build artifact is invalid"));
        };
        if size > max_artifact_bytes {
            return Err(PaperError::build_error(
                "transfer_data",
                "Overleaf artifact exceeds the contract size limit",
            ));
        }
        total_size = total_size
            .checked_add(size)
            .filter(|sum| *sum <= max_artifact_bytes.saturating_mul(ARTIFACT_NAMES.len() as u64))
            .ok_or_else(|| {
                PaperError::build_error(
                    "transfer_data",
                    "Overleaf artifacts exceed the contract size limit",
                )
            })?;
    }
    Ok(artifacts.clone())
}

fn artifact_bytes(
    request: &OverleafBuildRequest,
    lease: &str,
    artifact: &Value,
    mcp: &dyn OverleafMcp,
) -> PaperResult<Vec<u8>> {
    check_active(mcp)?;
    let name = artifact["name"].as_str().unwrap_or_default();
    let size = artifact["size_bytes"].as_u64().unwrap_or_default();
    let sha = artifact["sha256"].as_str().unwrap_or_default();
    let max_artifact_bytes = max_overleaf_artifact_bytes();
    if size == 0 || size > max_artifact_bytes {
        return Err(PaperError::build_error(
            "transfer_data",
            "Overleaf artifact exceeds the contract size limit",
        ));
    }
    let size_usize = usize::try_from(size)
        .map_err(|_| PaperError::build_error("transfer_data", "Overleaf artifact is too large"))?;
    let plan = plan_overleaf_chunk_reads(&json!({
        "artifacts": [artifact],
        "transfer_chunk_bytes": TRANSFER_CHUNK_BYTES,
    }))?;
    let chunks = plan["chunks"].as_array().cloned().unwrap_or_default();
    // Append verified chunks incrementally rather than preallocating from untrusted remote metadata.
    let mut bytes = Vec::new();
    let identity = json!({
        "schema_version": 1,
        "owner_user_id": request.owner_user_id,
        "project_id": request.project_id,
        "request_id": request.build_id,
    });
    for chunk in chunks {
        check_active(mcp)?;
        let offset = chunk["offset"].as_u64().unwrap_or_default();
        let request_payload = json!({
            "schema_version": 1,
            "owner_user_id": request.owner_user_id,
            "project_id": request.project_id,
            "request_id": request.build_id,
            "lease_token": lease,
            "artifact": name,
            "offset": offset,
        });
        let received = mcp.call(&request.read_tool, &request_payload);
        check_active(mcp)?;
        let received = received
            .map_err(|error| unavailable(format!("Overleaf artifact read failed: {error}")))?;
        verify_overleaf_chunk(&json!({
            "chunk": received,
            "identity": identity,
            "artifact_name": name,
            "artifact_size": size,
            "offset": offset,
            "transfer_chunk_bytes": TRANSFER_CHUNK_BYTES,
        }))?;
        let data = received["data"].as_str().unwrap_or_default();
        let decoded = base64_decode_strict(data).map_err(|_| {
            PaperError::build_error(
                "transfer_data",
                "MCP artifact chunk is incomplete or corrupt",
            )
        })?;
        if bytes
            .len()
            .checked_add(decoded.len())
            .is_none_or(|next| next > size_usize)
        {
            return Err(PaperError::build_error(
                "transfer_data",
                "Overleaf artifact chunk exceeds declared size",
            ));
        }
        bytes.extend_from_slice(&decoded);
    }
    if bytes.len() != size_usize {
        return Err(PaperError::build_error(
            "transfer_data",
            "Overleaf artifact spool is incomplete",
        ));
    }
    if hex::encode(Sha256::digest(&bytes)) != sha {
        return Err(PaperError::build_error(
            "transfer_data",
            "Overleaf artifact does not match its leased digest",
        ));
    }
    Ok(bytes)
}

fn download_artifacts(
    request: &OverleafBuildRequest,
    lease: &str,
    artifacts: &[Value],
    mcp: &dyn OverleafMcp,
    sink: &mut dyn OverleafArtifactSink,
) -> PaperResult<Vec<String>> {
    let mut names = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        let name = artifact["name"].as_str().unwrap_or_default().to_owned();
        let bytes = artifact_bytes(request, lease, artifact, mcp)?;
        sink.put(&name, &bytes)
            .map_err(|error| PaperError::build_error("transfer_data", error))?;
        names.push(name);
    }
    Ok(names)
}

/// Compile one bound Overleaf project, transfer its leased artifacts, release
/// the lease, and return `{receipt, artifacts}` for the caller to persist.
pub fn execute_overleaf_build(
    request: &OverleafBuildRequest,
    mcp: &dyn OverleafMcp,
    sink: &mut dyn OverleafArtifactSink,
) -> PaperResult<Value> {
    validate_request(request)?;
    check_active(mcp)?;
    let identity = json!({
        "schema_version": 1,
        "owner_user_id": request.owner_user_id,
        "project_id": request.project_id,
        "request_id": request.build_id,
    });
    let mut build_payload = Map::new();
    if let Some(identity) = identity.as_object() {
        build_payload.extend(identity.clone());
    }
    if !request.main_file.is_empty() {
        build_payload.insert("main_file".into(), Value::String(request.main_file.clone()));
    }
    let manifest = match mcp.call(&request.build_tool, &Value::Object(build_payload)) {
        Ok(manifest) => manifest,
        Err(error) => {
            check_active(mcp)?;
            return Err(unavailable(format!(
                "Overleaf export is unavailable: {error}"
            )));
        }
    };
    let (object, lease) = validate_lease(request, &manifest)?;
    let transfer = (|| {
        check_active(mcp)?;
        let artifacts = validate_manifest(request, object)?;
        let receipt = build_overleaf_receipt(&json!({
            "manifest": manifest,
            "identity": identity,
            "document_main_file": request.main_file,
            "owner_user_id": request.owner_user_id,
            "document_id": request.document_id,
            "build_id": request.build_id,
            "started_at": request.started_at_ms,
            "completed_at": request.completed_at_ms,
        }))?;
        let names = download_artifacts(request, lease, &artifacts, mcp, sink)?;
        Ok::<_, PaperError>((receipt, names))
    })();
    let released = mcp
        .release(
            &request.release_tool,
            &json!({
                "schema_version": 1,
                "owner_user_id": request.owner_user_id,
                "project_id": request.project_id,
                "request_id": request.build_id,
                "lease_token": lease,
            }),
        )
        .ok()
        .and_then(|value| value.get("released").and_then(Value::as_bool))
        .unwrap_or(false);
    let (receipt, names) = transfer?;
    check_active(mcp)?;
    Ok(json!({
        "receipt": receipt,
        "artifacts": names,
        "released": released,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn sha(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn manifest(project: &str) -> Value {
        json!({
            "schema_version": 1,
            "owner_user_id": 7,
            "project_id": project,
            "request_id": "b".repeat(32),
            "lease_token": "e".repeat(64),
            "remote_build_id": "compile-123",
            "compile_status": "success",
            "version_verified": false,
            "source_digest": null,
            "expires_in_seconds": 120,
            "main_file": "main.tex",
            "artifacts": [
                {"name": "document.pdf", "sha256": sha(b"hello"), "size_bytes": 5},
                {"name": "build.log", "sha256": sha(b"log"), "size_bytes": 3},
            ],
        })
    }

    #[derive(Default)]
    struct Mock {
        calls: RefCell<Vec<(String, Value)>>,
        corrupt: bool,
        wrong_project: bool,
        wrong_main: bool,
        cancel_after_bundle: bool,
        cancelled: Cell<bool>,
    }

    impl OverleafMcp for Mock {
        fn call(&self, tool: &str, payload: &Value) -> Result<Value, String> {
            self.calls
                .borrow_mut()
                .push((tool.to_owned(), payload.clone()));
            if tool.ends_with("paper_build_bundle") {
                let project = if self.wrong_project {
                    "f".repeat(24)
                } else {
                    payload["project_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                };
                let mut response = manifest(&project);
                if self.wrong_main {
                    response["main_file"] = json!("other.tex");
                }
                if self.cancel_after_bundle {
                    self.cancelled.set(true);
                }
                Ok(response)
            } else if tool.ends_with("paper_read_artifact") {
                let artifact = payload["artifact"].as_str().unwrap_or_default();
                let offset = payload["offset"].as_u64().unwrap_or_default();
                let mut data = if artifact == "document.pdf" {
                    b"hello".to_vec()
                } else {
                    b"log".to_vec()
                };
                if self.corrupt {
                    data = b"bad".to_vec();
                }
                let encoded = match data.as_slice() {
                    b"hello" => "aGVsbG8=",
                    b"log" => "bG9n",
                    b"bad" => "YmFk",
                    _ => return Err("unexpected chunk".into()),
                };
                Ok(json!({
                    "schema_version": 1,
                    "owner_user_id": 7,
                    "project_id": payload["project_id"],
                    "request_id": payload["request_id"],
                    "artifact": artifact,
                    "offset": offset,
                    "data": encoded,
                    "eof": true,
                }))
            } else if tool.ends_with("paper_release_build") {
                Ok(json!({"released": true}))
            } else {
                Err(format!("unexpected tool {tool}"))
            }
        }

        fn cancelled(&self) -> bool {
            self.cancelled.get()
        }

        fn release(&self, tool: &str, payload: &Value) -> Result<Value, String> {
            assert!(tool.ends_with("paper_release_build"));
            self.call(tool, payload)
        }
    }

    #[derive(Default)]
    struct Sink {
        files: Vec<(String, Vec<u8>)>,
    }

    impl OverleafArtifactSink for Sink {
        fn put(&mut self, name: &str, bytes: &[u8]) -> Result<(), String> {
            self.files.push((name.to_owned(), bytes.to_vec()));
            Ok(())
        }
    }

    fn request() -> OverleafBuildRequest {
        OverleafBuildRequest {
            owner_user_id: 7,
            project_id: "a".repeat(24),
            build_id: "b".repeat(32),
            document_id: "c".repeat(64),
            main_file: "main.tex".into(),
            build_tool: "mcp__overleaf__paper_build_bundle".into(),
            read_tool: "mcp__overleaf__paper_read_artifact".into(),
            release_tool: "mcp__overleaf__paper_release_build".into(),
            started_at_ms: 1_800_000_000_000,
            completed_at_ms: 1_800_000_010_000,
        }
    }

    #[test]
    fn executes_the_leased_mcp_build_and_assembles_a_receipt() {
        let mock = Mock::default();
        let mut sink = Sink::default();
        let outcome = execute_overleaf_build(&request(), &mock, &mut sink).unwrap();
        let receipt = &outcome["receipt"];
        assert_eq!(receipt["target"], "overleaf");
        assert_eq!(receipt["status"], "success");
        assert_eq!(receipt["build_id"], "b".repeat(32));
        assert_eq!(receipt["remote_build_id"], "compile-123");
        assert_eq!(receipt["engine"], "remote");
        assert_eq!(outcome["released"], true);
        assert_eq!(
            sink.files,
            vec![
                ("document.pdf".to_owned(), b"hello".to_vec()),
                ("build.log".to_owned(), b"log".to_vec()),
            ]
        );
        let calls = mock.calls.borrow();
        assert_eq!(calls[0].0, "mcp__overleaf__paper_build_bundle");
        assert_eq!(
            calls.last().unwrap().0,
            "mcp__overleaf__paper_release_build"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(tool, _)| tool == "mcp__overleaf__paper_read_artifact")
                .count(),
            2
        );
    }

    #[test]
    fn releases_the_owned_lease_when_the_manifest_names_the_wrong_main() {
        let mock = Mock {
            wrong_main: true,
            ..Mock::default()
        };
        let mut sink = Sink::default();
        let error = execute_overleaf_build(&request(), &mock, &mut sink).unwrap_err();
        assert_eq!(error.code(), Some("overleaf_main_file"));
        assert!(sink.files.is_empty());
        let calls = mock.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].0, "mcp__overleaf__paper_release_build");
        assert_eq!(calls[1].1["lease_token"], "e".repeat(64));
    }

    #[test]
    fn stop_after_the_bundle_releases_the_exact_lease_without_downloading() {
        let mock = Mock {
            cancel_after_bundle: true,
            ..Mock::default()
        };
        let mut sink = Sink::default();
        let req = request();
        let error = execute_overleaf_build(&req, &mock, &mut sink).unwrap_err();
        assert_eq!(error.code(), Some("paper_build_cancelled"));
        assert!(sink.files.is_empty());
        let calls = mock.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1],
            (
                req.release_tool,
                json!({
                    "schema_version": 1, "owner_user_id": req.owner_user_id,
                    "project_id": req.project_id, "request_id": req.build_id, "lease_token":"e".repeat(64),
                })
            )
        );
    }

    #[test]
    fn rejects_a_manifest_for_another_project_without_reading_artifacts() {
        let mock = Mock {
            wrong_project: true,
            ..Mock::default()
        };
        let mut sink = Sink::default();
        let error = execute_overleaf_build(&request(), &mock, &mut sink).unwrap_err();
        assert_eq!(error.code(), Some("build_identity"));
        assert!(sink.files.is_empty());
        let calls = mock.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "mcp__overleaf__paper_build_bundle");
    }

    #[test]
    fn rejects_corrupt_artifact_bytes_but_releases_the_lease() {
        let mock = Mock {
            corrupt: true,
            ..Mock::default()
        };
        let mut sink = Sink::default();
        let error = execute_overleaf_build(&request(), &mock, &mut sink).unwrap_err();
        assert_eq!(error.code(), Some("transfer_data"));
        assert!(sink.files.is_empty());
        assert_eq!(
            mock.calls.borrow().last().unwrap().0,
            "mcp__overleaf__paper_release_build"
        );
    }

    #[test]
    fn rejects_unbounded_remote_artifact_size_without_preallocation_or_reading() {
        struct HugeManifestMock {
            calls: RefCell<Vec<String>>,
        }
        impl OverleafMcp for HugeManifestMock {
            fn call(&self, tool: &str, payload: &Value) -> Result<Value, String> {
                self.calls.borrow_mut().push(tool.to_owned());
                if tool.ends_with("paper_build_bundle") {
                    let mut m = manifest(payload["project_id"].as_str().unwrap_or_default());
                    m["artifacts"] = json!([
                        {"name": "document.pdf", "sha256": sha(b"hello"), "size_bytes": i64::MAX}
                    ]);
                    Ok(m)
                } else if tool.ends_with("paper_release_build") {
                    Ok(json!({"released": true}))
                } else {
                    Err(format!("unexpected tool {tool}"))
                }
            }
        }
        let mock = HugeManifestMock {
            calls: RefCell::new(Vec::new()),
        };
        let mut sink = Sink::default();
        let err = execute_overleaf_build(&request(), &mock, &mut sink).unwrap_err();
        assert_eq!(err.code(), Some("transfer_data"));
        assert!(sink.files.is_empty());
        let calls = mock.calls.borrow();
        assert_eq!(
            calls.as_slice(),
            &[
                "mcp__overleaf__paper_build_bundle".to_owned(),
                "mcp__overleaf__paper_release_build".to_owned()
            ]
        );
    }
}
