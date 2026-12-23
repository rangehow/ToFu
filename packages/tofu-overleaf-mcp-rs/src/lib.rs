//! Native Overleaf MCP lease server.
//!
//! The server forwards every upstream `overleaf-mcp-plus` tool and adds the
//! three bounded paper-build tools the ToFu paper preview consumes:
//!
//! - `paper_build_bundle`: compile once and lease immutable artifacts.
//! - `paper_read_artifact`: read one bounded chunk from a lease.
//! - `paper_release_build`: release the lease and its temporary files.
//!
//! Artifact bytes never leave this process except through `paper_read_artifact`;
//! the manifest, lease identity and chunk envelopes are assembled by the
//! local `overleaf_mcp` operations.

pub mod error;
pub mod overleaf_mcp;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, InitializeResult, JsonObject, ListToolsResult, MetaObject,
    PaginatedRequestParams, ServerCapabilities, Tool, ToolAnnotations, ToolsCapability,
};
use rmcp::service::{RequestContext, RoleServer, RunningService};
use rmcp::{RoleClient, ServerHandler, ServiceExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::process::Command;

const TRANSFER_CHUNK_BYTES: u64 = 65_536;
const BUILD_LEASE_SECONDS: u64 = 120;
const BUILD_TOOL: &str = "paper_build_bundle";
const READ_TOOL: &str = "paper_read_artifact";
const RELEASE_TOOL: &str = "paper_release_build";

/// Upstream MCP transport used by the lease server. Tests inject a mock.
#[async_trait]
pub trait Upstream: Send + Sync {
    async fn list_tools(&self) -> Result<Vec<Tool>, String>;
    async fn call_tool(&self, name: &str, args: JsonObject) -> Result<CallToolResult, String>;
}

/// Live upstream child process (`overleaf-mcp-plus` over stdio).
pub struct RmcpUpstream {
    client: RunningService<RoleClient, ()>,
}

impl RmcpUpstream {
    pub async fn spawn(command: Command) -> Result<Self, String> {
        let transport = rmcp::transport::TokioChildProcess::new(command)
            .map_err(|error| format!("failed spawning overleaf-mcp-plus: {error}"))?;
        let client = ()
            .serve(transport)
            .await
            .map_err(|error| format!("failed connecting overleaf-mcp-plus: {error}"))?;
        Ok(Self { client })
    }
}

#[async_trait]
impl Upstream for RmcpUpstream {
    async fn list_tools(&self) -> Result<Vec<Tool>, String> {
        self.client
            .list_all_tools()
            .await
            .map_err(|error| format!("overleaf-mcp-plus tools/list failed: {error}"))
    }

    async fn call_tool(&self, name: &str, args: JsonObject) -> Result<CallToolResult, String> {
        self.client
            .call_tool(CallToolRequestParams::new(name.to_owned()).with_arguments(args))
            .await
            .map_err(|error| format!("overleaf-mcp-plus {name} failed: {error}"))
    }
}

struct Lease {
    dir: PathBuf,
    manifest: Value,
    expires_at: Instant,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn sweep_expired_leases(leases: &mut HashMap<String, Lease>, now: Instant) {
    leases.retain(|_, lease| lease.expires_at > now);
}

/// One native lease server.
pub struct OverleafServer {
    upstream: Arc<dyn Upstream>,
    leases: Mutex<HashMap<String, Lease>>,
}

impl OverleafServer {
    pub fn new(upstream: Arc<dyn Upstream>) -> Self {
        Self {
            upstream,
            leases: Mutex::new(HashMap::new()),
        }
    }

    async fn upstream_call(&self, name: &str, args: Value) -> Result<CallToolResult, ErrorData> {
        let args = args.as_object().cloned().unwrap_or_default();
        self.upstream
            .call_tool(name, args)
            .await
            .map_err(|error| ErrorData::internal_error(error, None))
    }

    /// Compile one project and lease its immutable artifacts.
    pub async fn build_bundle(&self, args: &JsonObject) -> Result<Value, ErrorData> {
        let owner = args
            .get("owner_user_id")
            .and_then(Value::as_u64)
            .filter(|owner| *owner > 0)
            .ok_or_else(|| invalid("owner_user_id must be a positive integer"))?;
        let project = required_hex(args, "project_id", 24)?;
        let request = required_hex(args, "request_id", 32)?;
        let main_file = args
            .get("main_file")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if main_file.is_empty() || main_file.chars().count() > 512 {
            return Err(ErrorData::invalid_params(
                "main_file is required for an Overleaf build",
                None,
            ));
        }
        let lease = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let dir = create_build_dir().map_err(|error| {
            ErrorData::internal_error(format!("lease directory: {error}"), None)
        })?;
        let cleanup = || {
            let _ = std::fs::remove_dir_all(&dir);
        };

        let compiled = match self
            .upstream_call("compile_project", json!({"project_id": project}))
            .await
        {
            Ok(result) => result,
            Err(error) => {
                cleanup();
                return Err(error);
            }
        };
        let compile = result_json(&compiled);
        let mut status = if compiled.is_error != Some(true)
            && compile.get("status").and_then(Value::as_str) == Some("success")
        {
            "success"
        } else {
            "failed"
        };

        let mut files: Vec<String> = Vec::new();
        let mut artifacts: Vec<Value> = Vec::new();
        if status == "success" {
            let pdf_path = dir.join("document.pdf");
            let downloaded = self
                .upstream_call(
                    "download_pdf",
                    json!({
                        "project_id": project,
                        "output_path": pdf_path.to_string_lossy(),
                    }),
                )
                .await;
            let valid = downloaded
                .as_ref()
                .map(|result| result.is_error != Some(true))
                .unwrap_or(false)
                && valid_pdf(&pdf_path);
            if valid {
                match artifact(&pdf_path, "document.pdf") {
                    Ok(row) => artifacts.push(row),
                    Err(error) => {
                        cleanup();
                        return Err(error);
                    }
                }
                files.push("document.pdf".into());
            } else {
                status = "failed";
            }
        }

        if status != "success" || artifacts.is_empty() {
            status = "failed";
            files.clear();
            artifacts.clear();
            let log_path = dir.join("build.log");
            let log = self
                .upstream_call("download_log", json!({"project_id": project}))
                .await;
            let text = log
                .as_ref()
                .ok()
                .map(result_text)
                .filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| {
                    format!(
                        "Overleaf compilation did not produce a PDF (status={}).",
                        compile
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                    )
                });
            let mut log_opts = std::fs::OpenOptions::new();
            log_opts.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut log_opts, 0o600);
            log_opts
                .open(&log_path)
                .and_then(|mut file| file.write_all(text.as_bytes()))
                .map_err(|error| {
                    cleanup();
                    ErrorData::internal_error(format!("build log: {error}"), None)
                })?;
            match artifact(&log_path, "build.log") {
                Ok(row) => artifacts.push(row),
                Err(error) => {
                    cleanup();
                    return Err(error);
                }
            }
            files.push("build.log".into());
        }

        let identity = json!({
            "schema_version": 1,
            "owner_user_id": owner,
            "project_id": project,
            "request_id": request,
        });
        let manifest = crate::overleaf_mcp::dispatch(
            "export_build_manifest",
            &json!({
                "identity": identity,
                "lease_token": lease,
                "build_id": request,
                "status": status,
                "files": files,
                "main_file": main_file,
                "artifacts": artifacts,
                "lease_seconds": BUILD_LEASE_SECONDS,
            }),
        )
        .map_err(|error| {
            cleanup();
            ErrorData::internal_error(format!("manifest: {error:?}"), None)
        })?;
        let now = Instant::now();
        let mut leases = self
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sweep_expired_leases(&mut leases, now);
        leases.insert(
            lease.clone(),
            Lease {
                dir,
                manifest: manifest.clone(),
                expires_at: now + Duration::from_secs(BUILD_LEASE_SECONDS),
            },
        );
        Ok(manifest)
    }

    /// Read one bounded chunk from a live lease.
    pub fn read_artifact(&self, args: &JsonObject) -> Result<Value, ErrorData> {
        let lease_token = required_hex(args, "lease_token", 64)?;
        let name = args
            .get("artifact")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("offset must be a non-negative integer"))?;
        let mut leases = self
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        sweep_expired_leases(&mut leases, now);
        let lease = leases
            .get(&lease_token)
            .filter(|lease| lease.expires_at > now)
            .ok_or_else(|| invalid("paper build lease is unavailable"))?;
        let manifest = &lease.manifest;
        for key in ["owner_user_id", "project_id", "request_id"] {
            if args.get(key) != manifest.get(key) {
                return Err(invalid("paper build lease identity does not match"));
            }
        }
        let prepared = crate::overleaf_mcp::dispatch(
            "export_prepare_read",
            &json!({
                "request": Value::Object(args.clone()),
                "artifacts": manifest["artifacts"],
            }),
        )
        .map_err(|error| ErrorData::invalid_params(format!("{error:?}"), None))?;
        let size = prepared["size_bytes"].as_u64().unwrap_or_default();
        if offset > size {
            return Err(invalid("read offset is outside the artifact"));
        }
        let length = TRANSFER_CHUNK_BYTES.min(size - offset);
        let path = lease.dir.join(&name);
        let mut file = open_regular_file(&path)
            .map_err(|error| ErrorData::internal_error(format!("artifact open: {error}"), None))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| ErrorData::internal_error(format!("artifact seek: {error}"), None))?;
        let mut data = vec![0_u8; length as usize];
        file.read_exact(&mut data)
            .map_err(|error| ErrorData::internal_error(format!("artifact read: {error}"), None))?;
        let identity = json!({
            "schema_version": 1,
            "owner_user_id": manifest["owner_user_id"],
            "project_id": manifest["project_id"],
            "request_id": manifest["request_id"],
        });
        crate::overleaf_mcp::dispatch(
            "export_build_chunk",
            &json!({
                "identity": identity,
                "artifact": name,
                "offset": offset,
                "data_b64": base64::engine::general_purpose::STANDARD.encode(&data),
                "chunk_len": length,
                "size_bytes": size,
            }),
        )
        .map_err(|error| ErrorData::internal_error(format!("chunk: {error:?}"), None))
    }

    /// Release a lease and delete its temporary artifacts.
    pub fn release_build(&self, args: &JsonObject) -> Result<Value, ErrorData> {
        let lease_token = required_hex(args, "lease_token", 64)?;
        let mut leases = self
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sweep_expired_leases(&mut leases, Instant::now());
        let released = match leases.remove(&lease_token) {
            Some(lease) => {
                for key in ["owner_user_id", "project_id", "request_id"] {
                    if args.get(key) != lease.manifest.get(key) {
                        leases.insert(lease_token.clone(), lease);
                        return Err(invalid("paper build lease identity does not match"));
                    }
                }
                drop(lease);
                true
            }
            None => false,
        };
        let identity = json!({
            "schema_version": 1,
            "owner_user_id": args.get("owner_user_id").cloned().unwrap_or(Value::Null),
            "project_id": args.get("project_id").cloned().unwrap_or(Value::Null),
            "request_id": args.get("request_id").cloned().unwrap_or(Value::Null),
        });
        crate::overleaf_mcp::dispatch(
            "export_build_release",
            &json!({"identity": identity, "released": released}),
        )
        .map_err(|error| ErrorData::internal_error(format!("release: {error:?}"), None))
    }

    fn custom_tools() -> Result<Vec<Tool>, ErrorData> {
        let specs = crate::overleaf_mcp::dispatch("server_export_tool_specs", &json!({}))
            .map_err(|error| ErrorData::internal_error(format!("tool specs: {error:?}"), None))?;
        let mut tools = Vec::new();
        for spec in specs.as_array().cloned().unwrap_or_default() {
            let name = spec["name"].as_str().unwrap_or_default();
            if name.is_empty() {
                return Err(ErrorData::internal_error("empty tool spec name", None));
            }
            let input = spec["inputSchema"].as_object().cloned().unwrap_or_default();
            let description = spec["description"].as_str().unwrap_or_default().to_owned();
            let mut tool = Tool::new_with_raw(name.to_owned(), Some(description.into()), input);
            tool.output_schema = spec["outputSchema"].as_object().cloned().map(Arc::new);
            let annotations = spec["annotations"].as_object();
            if let Some(annotations) = annotations {
                let mut hints = ToolAnnotations::default();
                hints.read_only_hint = annotations.get("readOnlyHint").and_then(Value::as_bool);
                hints.destructive_hint =
                    annotations.get("destructiveHint").and_then(Value::as_bool);
                hints.idempotent_hint = annotations.get("idempotentHint").and_then(Value::as_bool);
                tool.annotations = Some(hints);
            }
            tool.meta = spec["_meta"].as_object().cloned().map(MetaObject);
            tools.push(tool);
        }
        Ok(tools)
    }
}

impl ServerHandler for OverleafServer {
    fn get_info(&self) -> InitializeResult {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(ToolsCapability::default());
        InitializeResult::new(capabilities)
            .with_server_info(Implementation::new(
                "tofu-overleaf-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Overleaf project tools plus bounded paper-build artifact leases for ToFu.",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let upstream = self
            .upstream
            .list_tools()
            .await
            .map_err(|error| ErrorData::internal_error(error, None))?;
        let custom = Self::custom_tools()?;
        let custom_names: std::collections::HashSet<&str> =
            custom.iter().map(|tool| tool.name.as_ref()).collect();
        let mut tools: Vec<Tool> = upstream
            .into_iter()
            .filter(|tool| !custom_names.contains(tool.name.as_ref()))
            .collect();
        tools.extend(custom);
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let value = match request.name.as_ref() {
            BUILD_TOOL => self.build_bundle(&args).await?,
            READ_TOOL => self.read_artifact(&args)?,
            RELEASE_TOOL => self.release_build(&args)?,
            upstream => {
                return self
                    .upstream
                    .call_tool(upstream, args)
                    .await
                    .map(CallToolResponse::from)
                    .map_err(|error| ErrorData::internal_error(error, None));
            }
        };
        let mut result = CallToolResult::success(vec![ContentBlock::text("Paper artifact result")]);
        result.structured_content = Some(value);
        Ok(result.into())
    }
}

fn invalid(message: impl Into<String>) -> ErrorData {
    ErrorData::invalid_params(message.into(), None)
}

fn required_hex(args: &JsonObject, key: &str, length: usize) -> Result<String, ErrorData> {
    let value = args
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if value.len() != length
        || !value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid(format!("invalid {key}")));
    }
    Ok(value)
}

fn result_text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn result_json(result: &CallToolResult) -> Value {
    if let Some(value) = &result.structured_content {
        if !value.is_null() {
            return value.clone();
        }
    }
    serde_json::from_str(&result_text(result)).unwrap_or(Value::Null)
}

fn create_build_dir() -> std::io::Result<PathBuf> {
    let dir_id = uuid::Uuid::new_v4().simple();
    let dir = std::env::temp_dir().join(format!("tofu-overleaf-build-{dir_id}"));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    Ok(dir)
}

pub(crate) fn open_regular_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{open, Mode, OFlags};

        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        let file = std::fs::File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path must be a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path must be a regular file",
            ));
        }
        let file = std::fs::File::open(path)?;
        let opened = file.metadata()?;
        if !opened.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path must be a regular file",
            ));
        }
        Ok(file)
    }
}

pub(crate) fn create_new_private_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{open, Mode, OFlags};

        let fd = open(
            path,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(std::io::Error::from)?;
        Ok(std::fs::File::from(fd))
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

pub(crate) fn write_file_atomic_private(
    path: &std::path::Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    let Some(file_name) = path.file_name() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target path must include a file name",
        ));
    };
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let temp_path = path.with_file_name(tmp_name);
    let mut file = create_new_private_file(&temp_path)?;
    let write_result = file.write_all(bytes);
    drop(file);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

fn valid_pdf(path: &std::path::Path) -> bool {
    let Ok(mut file) = open_regular_file(path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if metadata.len() < 5 {
        return false;
    }
    let mut magic = [0_u8; 5];
    file.read_exact(&mut magic).is_ok() && &magic == b"%PDF-"
}

fn artifact(path: &std::path::Path, name: &str) -> Result<Value, ErrorData> {
    let file = open_regular_file(path)
        .map_err(|error| ErrorData::internal_error(format!("artifact read: {error}"), None))?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut size_bytes: u64 = 0;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(ErrorData::internal_error(
                    format!("artifact read: {error}"),
                    None,
                ));
            }
        };
        if chunk.is_empty() {
            break;
        }
        hasher.update(chunk);
        let len = chunk.len();
        size_bytes = size_bytes
            .checked_add(len as u64)
            .ok_or_else(|| ErrorData::internal_error("artifact size overflow", None))?;
        reader.consume(len);
    }
    Ok(json!({
        "name": name,
        "sha256": hex::encode(hasher.finalize()),
        "size_bytes": size_bytes,
    }))
}

/// Upstream command used by the product binary.
pub fn upstream_command() -> Command {
    let mut command = Command::new("uvx");
    command.args([
        "--exclude-newer-package",
        "overleaf-mcp-plus=false",
        "--from",
        "overleaf-mcp-plus[compile]==0.3.2",
        "overleaf-mcp",
    ]);
    command
}

/// Serve the native lease server on stdio, forwarding to the pinned upstream.
pub async fn run_stdio() -> Result<(), String> {
    let upstream = RmcpUpstream::spawn(upstream_command()).await?;
    let server = OverleafServer::new(Arc::new(upstream));
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|error| format!("failed serving overleaf MCP: {error}"))?;
    service
        .waiting()
        .await
        .map_err(|error| format!("overleaf MCP stopped: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MockUpstream;

    #[async_trait]
    impl Upstream for MockUpstream {
        async fn list_tools(&self) -> Result<Vec<Tool>, String> {
            Ok(vec![Tool::new_with_raw(
                "compile_project",
                Some("compile".into()),
                JsonObject::new(),
            )])
        }

        async fn call_tool(&self, name: &str, args: JsonObject) -> Result<CallToolResult, String> {
            match name {
                "compile_project" => Ok(CallToolResult::success(vec![ContentBlock::text(
                    json!({"status": "success", "output_files": [{"path": "output.pdf"}]})
                        .to_string(),
                )])),
                "download_pdf" => {
                    let path = args.get("output_path").and_then(Value::as_str).unwrap();
                    std::fs::write(path, b"%PDF-1.4\nfixture").map_err(|e| e.to_string())?;
                    Ok(CallToolResult::success(vec![ContentBlock::text(
                        "PDF saved to fixture",
                    )]))
                }
                "download_log" => Ok(CallToolResult::success(vec![ContentBlock::text(
                    "This is pdfTeX\n**main.tex\nDone.",
                )])),
                other => Err(format!("unexpected upstream tool {other}")),
            }
        }
    }

    fn request() -> CallToolRequestParams {
        CallToolRequestParams::new(BUILD_TOOL).with_arguments(
            json!({
                "schema_version": 1,
                "owner_user_id": 7,
                "project_id": "a".repeat(24),
                "request_id": "b".repeat(32),
                "main_file": "main.tex",
            })
            .as_object()
            .cloned()
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn serves_build_read_and_release_end_to_end() {
        let released = Arc::new(AtomicBool::new(false));
        let server = OverleafServer::new(Arc::new(MockUpstream));
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let server_handle = tokio::spawn(async move {
            let service = server.serve(server_transport).await.unwrap();
            service.waiting().await.unwrap();
        });
        let client = ().serve(client_transport).await.unwrap();
        let tools = client.list_all_tools().await.unwrap();
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert!(names.contains(&BUILD_TOOL));
        assert!(names.contains(&READ_TOOL));
        assert!(names.contains(&RELEASE_TOOL));
        assert!(names.contains(&"compile_project"));

        let manifest = client
            .call_tool(request())
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(manifest["compile_status"], "success");
        assert_eq!(manifest["owner_user_id"], 7);
        let lease = manifest["lease_token"].as_str().unwrap();

        let read = client
            .call_tool(
                CallToolRequestParams::new(READ_TOOL).with_arguments(
                    json!({
                        "schema_version": 1,
                        "owner_user_id": 7,
                        "project_id": "a".repeat(24),
                        "request_id": "b".repeat(32),
                        "lease_token": lease,
                        "artifact": "document.pdf",
                        "offset": 0,
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
            )
            .await
            .unwrap()
            .structured_content
            .unwrap();
        let data = base64::engine::general_purpose::STANDARD
            .decode(read["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(data, b"%PDF-1.4\nfixture");
        assert_eq!(read["eof"], true);

        let released_result = client
            .call_tool(
                CallToolRequestParams::new(RELEASE_TOOL).with_arguments(
                    json!({
                        "schema_version": 1,
                        "owner_user_id": 7,
                        "project_id": "a".repeat(24),
                        "request_id": "b".repeat(32),
                        "lease_token": lease,
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
            )
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(released_result["released"], true);
        released.store(true, Ordering::SeqCst);

        let missing_err = client
            .call_tool(
                CallToolRequestParams::new(READ_TOOL).with_arguments(
                    json!({
                        "schema_version": 1,
                        "owner_user_id": 7,
                        "project_id": "a".repeat(24),
                        "request_id": "b".repeat(32),
                        "lease_token": lease,
                        "artifact": "document.pdf",
                        "offset": 0,
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
            )
            .await
            .expect_err("reading a released lease must fail");
        assert!(
            missing_err
                .to_string()
                .contains("paper build lease is unavailable"),
            "unexpected error after release: {missing_err}"
        );

        client.cancel().await.ok();
        server_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn build_dir_is_private_hides_lease_token_and_rejects_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let server = OverleafServer::new(Arc::new(MockUpstream));
        let args = json!({
            "schema_version": 1,
            "owner_user_id": 7,
            "project_id": "a".repeat(24),
            "request_id": "b".repeat(32),
            "main_file": "main.tex",
        })
        .as_object()
        .cloned()
        .unwrap();
        let manifest = server.build_bundle(&args).await.unwrap();
        let lease = manifest["lease_token"].as_str().unwrap().to_owned();
        let dir = server
            .leases
            .lock()
            .unwrap()
            .get(&lease)
            .unwrap()
            .dir
            .clone();

        let dir_name = dir.file_name().unwrap().to_str().unwrap().to_owned();
        let mode = std::fs::symlink_metadata(&dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;

        // Also test symlink rejection and exact SHA-256 + size_bytes on a multi-buffer file.
        let scratch = std::env::temp_dir().join(format!(
            "tofu-overleaf-sec-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir(&scratch).unwrap();
        let payload: Vec<u8> = b"%PDF-1.4\n"
            .iter()
            .copied()
            .chain((0..100_000_usize).map(|i| (i % 251) as u8))
            .collect();
        let real_pdf = scratch.join("real.pdf");
        std::fs::write(&real_pdf, &payload).unwrap();
        let row = artifact(&real_pdf, "document.pdf").unwrap();
        assert_eq!(row["size_bytes"].as_u64().unwrap(), payload.len() as u64);
        assert_eq!(
            row["sha256"].as_str().unwrap(),
            hex::encode(Sha256::digest(&payload))
        );

        let pdf_path = dir.join("document.pdf");
        std::fs::remove_file(&pdf_path).unwrap();
        symlink(&real_pdf, &pdf_path).unwrap();
        let valid_symlink = valid_pdf(&pdf_path);
        let artifact_symlink = artifact(&pdf_path, "document.pdf");
        let read_args = json!({
            "schema_version": 1,
            "owner_user_id": 7,
            "project_id": "a".repeat(24),
            "request_id": "b".repeat(32),
            "lease_token": lease,
            "artifact": "document.pdf",
            "offset": 0,
        })
        .as_object()
        .cloned()
        .unwrap();
        let read_symlink = server.read_artifact(&read_args);

        let release_args = json!({
            "schema_version": 1,
            "owner_user_id": 7,
            "project_id": "a".repeat(24),
            "request_id": "b".repeat(32),
            "lease_token": manifest["lease_token"],
        })
        .as_object()
        .cloned()
        .unwrap();
        let _ = server.release_build(&release_args);
        let _ = std::fs::remove_dir_all(&scratch);

        let token = manifest["lease_token"].as_str().unwrap();
        assert!(
            !dir_name.contains(token)
                && !dir_name.contains(&token[..32])
                && !dir_name.contains(&token[32..]),
            "build dir name {dir_name} must not expose lease_token {token}"
        );
        assert_eq!(mode, 0o700, "build dir must be mode 0o700");
        assert!(!valid_symlink, "valid_pdf must reject symlink");
        assert!(artifact_symlink.is_err(), "artifact() must reject symlink");
        assert!(read_symlink.is_err(), "read_artifact() must reject symlink");
    }

    #[cfg(unix)]
    pub(crate) fn make_fifo(path: &std::path::Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("invoke mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    #[cfg(unix)]
    pub(crate) fn run_nonblocking<T: Send + 'static>(
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .unwrap_or_else(|err| panic!("{label} blocked or panicked: {err}"))
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_file_accepts_regular_and_rejects_symlink_fifo_and_dir() {
        use std::os::unix::fs::symlink;

        struct Guard(PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "tofu-overleaf-open-reg-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir(&dir).unwrap();
        let _guard = Guard(dir.clone());

        let empty = dir.join("empty.txt");
        std::fs::write(&empty, b"").unwrap();
        let mut empty_buf = Vec::new();
        open_regular_file(&empty)
            .unwrap()
            .read_to_end(&mut empty_buf)
            .unwrap();
        assert!(empty_buf.is_empty());

        let regular = dir.join("regular.txt");
        std::fs::write(&regular, b"hello").unwrap();
        let mut reg_buf = Vec::new();
        open_regular_file(&regular)
            .unwrap()
            .read_to_end(&mut reg_buf)
            .unwrap();
        assert_eq!(reg_buf, b"hello");

        let link = dir.join("link.txt");
        symlink(&regular, &link).unwrap();
        assert!(open_regular_file(&link).is_err());

        let dangling = dir.join("dangling.txt");
        symlink(dir.join("missing.txt"), &dangling).unwrap();
        assert!(open_regular_file(&dangling).is_err());

        let subdir = dir.join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        assert!(open_regular_file(&subdir).is_err());

        let fifo = dir.join("pipe");
        make_fifo(&fifo);
        let fifo_result =
            run_nonblocking("open_regular_file(fifo)", move || open_regular_file(&fifo));
        assert!(fifo_result.is_err());
    }

    #[tokio::test]
    async fn expired_lease_is_swept_and_error_compile_flag_is_respected() {
        struct ErrorCompileUpstream;
        #[async_trait]
        impl Upstream for ErrorCompileUpstream {
            async fn list_tools(&self) -> Result<Vec<Tool>, String> {
                Ok(Vec::new())
            }
            async fn call_tool(
                &self,
                name: &str,
                _args: JsonObject,
            ) -> Result<CallToolResult, String> {
                match name {
                    "compile_project" => Ok(CallToolResult::error(vec![ContentBlock::text(
                        json!({"status": "success"}).to_string(),
                    )])),
                    "download_log" => Ok(CallToolResult::success(vec![ContentBlock::text(
                        "upstream tool error",
                    )])),
                    other => Err(format!("unexpected call {other}")),
                }
            }
        }

        let server = OverleafServer::new(Arc::new(ErrorCompileUpstream));
        let manifest = server
            .build_bundle(
                json!({
                    "owner_user_id": 7,
                    "project_id": "a".repeat(24),
                    "request_id": "b".repeat(32),
                    "main_file": "main.tex",
                })
                .as_object()
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(manifest["compile_status"], "failed");
        let token = manifest["lease_token"].as_str().unwrap().to_owned();

        // Force lease expiration and confirm read_artifact rejects and removes dir on sweep.
        let dir_path = {
            let mut leases = server.leases.lock().unwrap();
            let lease = leases.get_mut(&token).unwrap();
            lease.expires_at = Instant::now() - Duration::from_secs(1);
            lease.dir.clone()
        };
        assert!(dir_path.exists());
        let read_err = server.read_artifact(
            json!({
                "owner_user_id": 7,
                "project_id": "a".repeat(24),
                "request_id": "b".repeat(32),
                "lease_token": token,
                "artifact": "build.log",
                "offset": 0,
            })
            .as_object()
            .unwrap(),
        );
        assert!(read_err.is_err());
        assert!(
            !dir_path.exists(),
            "expired lease dir must be removed on sweep/drop"
        );
    }
}
