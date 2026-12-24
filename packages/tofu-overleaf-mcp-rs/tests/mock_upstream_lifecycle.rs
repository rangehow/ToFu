#![forbid(unsafe_code)]
//! Hermetic mock-upstream MCP integration test for `tofu-overleaf-mcp`.
//!
//! Exercises the real MCP stdio/duplex lifecycle — `RmcpUpstream` spawning a real
//! local mock upstream MCP server child over OS stdio pipes, wrapped in `OverleafServer` —
//! verifying tool discovery, custom-tool deduplication, upstream tool forwarding,
//! multi-chunk lease build/read/release, identity mismatch refusal, compile-failure log
//! fallback, and upstream error propagation without any network or `uvx`.

use std::sync::Arc;

use base64::Engine as _;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, InitializeResult, JsonObject, ListToolsResult, PaginatedRequestParams,
    ServerCapabilities, Tool, ToolsCapability,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, ServiceExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use tofu_overleaf_mcp::{OverleafServer, RmcpUpstream};

const CHILD_ENV: &str = "TOFU_OVERLEAF_MOCK_UPSTREAM_CHILD";
const MULTICHUNK_PDF_LEN: usize = 70_000;

fn deterministic_pdf_payload() -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    while out.len() < MULTICHUNK_PDF_LEN {
        out.extend_from_slice(b"0123456789abcdef");
    }
    out.truncate(MULTICHUNK_PDF_LEN);
    out
}

struct MockUpstreamServer;

impl ServerHandler for MockUpstreamServer {
    fn get_info(&self) -> InitializeResult {
        let mut caps = ServerCapabilities::default();
        caps.tools = Some(ToolsCapability::default());
        InitializeResult::new(caps)
            .with_server_info(Implementation::new("mock-overleaf-upstream", "0.1.0"))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(vec![
            Tool::new_with_raw("compile_project", Some("compile".into()), JsonObject::new()),
            Tool::new_with_raw("download_pdf", Some("pdf".into()), JsonObject::new()),
            Tool::new_with_raw("download_log", Some("log".into()), JsonObject::new()),
            Tool::new_with_raw(
                "list_projects",
                Some("list remote projects".into()),
                JsonObject::new(),
            ),
            // Colliding name must be overridden by OverleafServer's local lease tool.
            Tool::new_with_raw(
                "paper_build_bundle",
                Some("shadowed upstream tool".into()),
                JsonObject::new(),
            ),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let proj = args
            .get("project_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match request.name.as_ref() {
            "list_projects" => {
                let tag = args.get("filter").and_then(Value::as_str).unwrap_or("all");
                let mut res = CallToolResult::success(vec![ContentBlock::text(
                    json!({"forwarded_filter": tag, "projects": ["p1", "p2"]}).to_string(),
                )]);
                res.structured_content =
                    Some(json!({"forwarded_filter": tag, "projects": ["p1", "p2"]}));
                Ok(res.into())
            }
            "compile_project" => {
                if proj == "1".repeat(24) {
                    return Err(ErrorData::internal_error("upstream compiler crashed", None));
                }
                let status = if proj == "2".repeat(24) {
                    "failure"
                } else {
                    "success"
                };
                Ok(CallToolResult::success(vec![ContentBlock::text(
                    json!({"status": status}).to_string(),
                )])
                .into())
            }
            "download_pdf" => {
                let out_path = args
                    .get("output_path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ErrorData::invalid_params("missing output_path", None))?;
                std::fs::write(out_path, deterministic_pdf_payload())
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
                Ok(CallToolResult::success(vec![ContentBlock::text("saved")]).into())
            }
            "download_log" => Ok(CallToolResult::success(vec![ContentBlock::text(
                "! Undefined control sequence \\badmacro.\nl.12 \\badmacro\n",
            )])
            .into()),
            other => Err(ErrorData::invalid_params(
                format!("unknown upstream tool: {other}"),
                None,
            )),
        }
    }
}

/// Self-reexec entrypoint for the real child-process mock upstream over stdio.
/// Returns immediately during normal test runs when `CHILD_ENV` is unset.
#[tokio::test]
async fn mock_upstream_child_entrypoint() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let service = MockUpstreamServer
        .serve(rmcp::transport::stdio())
        .await
        .expect("serve mock upstream on stdio");
    service
        .waiting()
        .await
        .expect("mock upstream stdio service exits cleanly");
}

async fn spawn_overleaf_with_child_upstream() -> (
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
) {
    let exe = std::env::current_exe().expect("current test exe");
    let mut cmd = Command::new(exe);
    // In serial mode libtest's pretty formatter leaves "test <name> ... "
    // on the same line as the first JSON-RPC reply. Terse mode waits until
    // the child test exits before printing its result marker.
    cmd.args([
        "--exact",
        "mock_upstream_child_entrypoint",
        "--nocapture",
        "--format=terse",
    ])
    .env(CHILD_ENV, "1");
    let upstream = RmcpUpstream::spawn(cmd)
        .await
        .expect("spawn local mock upstream child over stdio");
    let server = OverleafServer::new(Arc::new(upstream));
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let server_handle = tokio::spawn(async move {
        let service = server.serve(server_io).await.expect("serve OverleafServer");
        service
            .waiting()
            .await
            .expect("OverleafServer exits cleanly");
    });
    let client = ().serve(client_io).await.expect("connect rmcp client");
    (client, server_handle)
}

fn json_obj(val: Value) -> JsonObject {
    val.as_object().cloned().expect("json object")
}

#[tokio::test]
async fn stdio_lifecycle_covers_discovery_forwarding_multichunk_lease_and_errors() {
    let (client, server_handle) = spawn_overleaf_with_child_upstream().await;

    // 1. Tool discovery: advertises upstream tools + 3 lease tools without duplicating shadowed name.
    let tools = client.list_all_tools().await.expect("list_all_tools");
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "compile_project",
        "download_pdf",
        "download_log",
        "list_projects",
        "paper_build_bundle",
        "paper_read_artifact",
        "paper_release_build",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    assert_eq!(
        names.iter().filter(|&&n| n == "paper_build_bundle").count(),
        1,
        "local lease tool must shadow colliding upstream tool cleanly"
    );

    // 2. Upstream tool forwarding preserves arguments and structured response.
    let forwarded = client
        .call_tool(
            CallToolRequestParams::new("list_projects")
                .with_arguments(json_obj(json!({"filter": "active"}))),
        )
        .await
        .expect("forward list_projects");
    assert_eq!(
        forwarded.structured_content,
        Some(json!({"forwarded_filter": "active", "projects": ["p1", "p2"]}))
    );

    // 3. Lease build + multi-chunk read across 65_536-byte boundary + SHA-256 verification.
    let project_id = "a".repeat(24);
    let request_id = "b".repeat(32);
    let manifest = client
        .call_tool(
            CallToolRequestParams::new("paper_build_bundle").with_arguments(json_obj(json!({
                "schema_version": 1,
                "owner_user_id": 42,
                "project_id": project_id,
                "request_id": request_id,
                "main_file": "paper.tex",
            }))),
        )
        .await
        .expect("paper_build_bundle")
        .structured_content
        .expect("structured manifest");
    assert_eq!(manifest["compile_status"], json!("success"));
    assert_eq!(manifest["artifacts"][0]["name"], json!("document.pdf"));
    assert_eq!(
        manifest["artifacts"][0]["size_bytes"],
        json!(MULTICHUNK_PDF_LEN as u64)
    );
    let lease_token = manifest["lease_token"].as_str().expect("lease token");

    let mut assembled = Vec::new();
    let mut offset = 0_u64;
    let mut chunks = 0_usize;
    loop {
        let chunk = client
            .call_tool(
                CallToolRequestParams::new("paper_read_artifact").with_arguments(json_obj(json!({
                    "schema_version": 1,
                    "owner_user_id": 42,
                    "project_id": project_id,
                    "request_id": request_id,
                    "lease_token": lease_token,
                    "artifact": "document.pdf",
                    "offset": offset,
                }))),
            )
            .await
            .expect("paper_read_artifact")
            .structured_content
            .expect("structured chunk");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(chunk["data"].as_str().expect("base64 chunk"))
            .expect("valid base64");
        assembled.extend_from_slice(&bytes);
        offset += bytes.len() as u64;
        chunks += 1;
        if chunk["eof"] == json!(true) {
            break;
        }
    }
    assert_eq!(
        chunks, 2,
        "70KB PDF must stream in exactly 2 bounded chunks"
    );
    assert_eq!(assembled, deterministic_pdf_payload());
    assert_eq!(
        hex::encode(Sha256::digest(&assembled)),
        manifest["artifacts"][0]["sha256"].as_str().unwrap()
    );

    // 4. Identity mismatch on read & release is refused without dropping the lease.
    let wrong_owner_read = client
        .call_tool(
            CallToolRequestParams::new("paper_read_artifact").with_arguments(json_obj(json!({
                "schema_version": 1,
                "owner_user_id": 999,
                "project_id": project_id,
                "request_id": request_id,
                "lease_token": lease_token,
                "artifact": "document.pdf",
                "offset": 0,
            }))),
        )
        .await
        .expect_err("wrong owner must be denied read");
    assert!(
        wrong_owner_read
            .to_string()
            .contains("paper build lease identity does not match"),
        "unexpected error: {wrong_owner_read}"
    );

    let wrong_owner_release = client
        .call_tool(
            CallToolRequestParams::new("paper_release_build").with_arguments(json_obj(json!({
                "schema_version": 1,
                "owner_user_id": 999,
                "project_id": project_id,
                "request_id": request_id,
                "lease_token": lease_token,
            }))),
        )
        .await
        .expect_err("wrong owner must be denied release");
    assert!(wrong_owner_release
        .to_string()
        .contains("paper build lease identity does not match"));

    // 5. Release succeeds once, second release is idempotent (released=false), and read afterwards fails.
    let release1 = client
        .call_tool(
            CallToolRequestParams::new("paper_release_build").with_arguments(json_obj(json!({
                "schema_version": 1,
                "owner_user_id": 42,
                "project_id": project_id,
                "request_id": request_id,
                "lease_token": lease_token,
            }))),
        )
        .await
        .expect("release lease")
        .structured_content
        .unwrap();
    assert_eq!(release1["released"], json!(true));

    let release2 = client
        .call_tool(
            CallToolRequestParams::new("paper_release_build").with_arguments(json_obj(json!({
                "schema_version": 1,
                "owner_user_id": 42,
                "project_id": project_id,
                "request_id": request_id,
                "lease_token": lease_token,
            }))),
        )
        .await
        .expect("idempotent second release")
        .structured_content
        .unwrap();
    assert_eq!(release2["released"], json!(false));

    let post_release_read = client
        .call_tool(
            CallToolRequestParams::new("paper_read_artifact").with_arguments(json_obj(json!({
                "schema_version": 1,
                "owner_user_id": 42,
                "project_id": project_id,
                "request_id": request_id,
                "lease_token": lease_token,
                "artifact": "document.pdf",
                "offset": 0,
            }))),
        )
        .await
        .expect_err("released lease cannot be read");
    assert!(post_release_read
        .to_string()
        .contains("paper build lease is unavailable"));

    // 6. Compile failure falls back to leasing build.log from upstream download_log.
    let fail_proj = "2".repeat(24);
    let fail_req = "c".repeat(32);
    let fail_manifest = client
        .call_tool(
            CallToolRequestParams::new("paper_build_bundle").with_arguments(json_obj(json!({
                "schema_version": 1,
                "owner_user_id": 42,
                "project_id": fail_proj,
                "request_id": fail_req,
                "main_file": "paper.tex",
            }))),
        )
        .await
        .expect("failed build still returns log manifest")
        .structured_content
        .unwrap();
    assert_eq!(fail_manifest["compile_status"], json!("failed"));
    assert_eq!(fail_manifest["artifacts"][0]["name"], json!("build.log"));
    let fail_lease = fail_manifest["lease_token"].as_str().unwrap();
    let log_chunk = client
        .call_tool(
            CallToolRequestParams::new("paper_read_artifact").with_arguments(json_obj(json!({
                "schema_version": 1,
                "owner_user_id": 42,
                "project_id": fail_proj,
                "request_id": fail_req,
                "lease_token": fail_lease,
                "artifact": "build.log",
                "offset": 0,
            }))),
        )
        .await
        .expect("read build.log")
        .structured_content
        .unwrap();
    let log_text = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(log_chunk["data"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(log_text.contains("Undefined control sequence"));
    let fail_release = client
        .call_tool(
            CallToolRequestParams::new("paper_release_build").with_arguments(json_obj(json!({
                "schema_version": 1,
                "owner_user_id": 42,
                "project_id": fail_proj,
                "request_id": fail_req,
                "lease_token": fail_lease,
            }))),
        )
        .await
        .expect("cleanup failed build lease")
        .structured_content
        .unwrap();
    assert_eq!(fail_release["released"], json!(true));

    // 7. Upstream RPC error propagation surfaces clearly to the client.
    let upstream_err = client
        .call_tool(
            CallToolRequestParams::new("paper_build_bundle").with_arguments(json_obj(json!({
                "schema_version": 1,
                "owner_user_id": 42,
                "project_id": "1".repeat(24),
                "request_id": "d".repeat(32),
                "main_file": "paper.tex",
            }))),
        )
        .await
        .expect_err("upstream compile error must propagate");
    assert!(
        upstream_err
            .to_string()
            .contains("upstream compiler crashed"),
        "unexpected propagated error: {upstream_err}"
    );

    client.cancel().await.expect("cancel rmcp client cleanly");
    server_handle.await.expect("join OverleafServer task");
}
