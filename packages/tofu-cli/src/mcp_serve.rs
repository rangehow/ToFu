//! Unified `tofu mcp-serve` stdio MCP server powered by `rmcp`.
//!
//! Usage:
//!   tofu mcp-serve [--profile <all|memory|knowledge|research|office|search|conv>]
//!                  [--project <path>] [--api-url <url>] [--api-token-env <VAR>]
//!
//! Unifies:
//! - Pure-Rust `tofu-search-native` MCP tools & `health://status` resource (in-process)
//! - Repo-native `tofu-memory` Project Memory tools & `memory://*` resources (in-process)
//! - Owner Memory, Knowledge Studio, Paper/Research Pipeline, Conv-Supervision 5
//!   primitives, and Office Board via the running ToFu server's `/mcp` endpoint.

use crate::http_client;
use crate::login_url;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode, ErrorData,
    Implementation, InitializeResult, JsonObject, ListResourceTemplatesResult, ListResourcesResult,
    ListToolsResult, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate, ResourcesCapability,
    ServerCapabilities, Tool, ToolAnnotations, ToolsCapability,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, ServiceExt};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tofu_browser::cdp_backend::{HeadlessCdpBackend, ProfileMode};
use tofu_browser::cdp_pipe::CancelSignal;
use tofu_browser::generated_command_timeouts::extension_command_timeout;
use tofu_manager::{datapaths, envpolicy, resource_policy};
use tofu_memory::project_memory::{
    render_memory_card_markdown, render_rules_markdown, render_state_markdown, ActorClass,
    CreateMemoryRequest, MemoryKind, ProjectMemoryItem, ProjectMemoryStore, ReviewState,
    TrustClass, Visibility,
};
use tofu_search_native::http_fetch::{RuntimeConfig, SearchRuntime};

const DEFAULT_API_PORT: u16 = 15000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProfileDomain {
    Memory,
    Knowledge,
    Research,
    Office,
    Search,
    Conv,
    Browser,
}

impl ProfileDomain {
    pub fn all() -> BTreeSet<Self> {
        BTreeSet::from([
            Self::Memory,
            Self::Knowledge,
            Self::Research,
            Self::Office,
            Self::Search,
            Self::Conv,
            Self::Browser,
        ])
    }

    pub fn parse_list(raw: &str) -> Result<BTreeSet<Self>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") || trimmed == "*" {
            return Ok(Self::all());
        }
        let mut out = BTreeSet::new();
        for part in trimmed.split(',') {
            match part.trim().to_ascii_lowercase().as_str() {
                "" => {}
                "all" | "*" => return Ok(Self::all()),
                "memory" => {
                    out.insert(Self::Memory);
                }
                "knowledge" => {
                    out.insert(Self::Knowledge);
                }
                "research" | "paper" => {
                    out.insert(Self::Research);
                }
                "office" => {
                    out.insert(Self::Office);
                }
                "search" => {
                    out.insert(Self::Search);
                }
                "conv" | "conversations" => {
                    out.insert(Self::Conv);
                }
                "browser" => {
                    out.insert(Self::Browser);
                }
                other => {
                    return Err(format!(
                        "Unknown MCP profile '{other}'. Expected one of: all, memory, knowledge, research, office, search, conv, browser"
                    ));
                }
            }
        }
        if out.is_empty() {
            Ok(Self::all())
        } else {
            Ok(out)
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Knowledge => "knowledge",
            Self::Research => "research",
            Self::Office => "office",
            Self::Search => "search",
            Self::Conv => "conv",
            Self::Browser => "browser",
        }
    }
}

#[derive(Clone, Debug)]
pub struct McpServeConfig {
    pub domains: BTreeSet<ProfileDomain>,
    pub project: PathBuf,
    pub api_url: Option<String>,
    pub api_token_env: Option<String>,
}

impl McpServeConfig {
    fn resolve_http_origin(&self) -> Result<(String, u16, PathBuf), String> {
        let project = tofu_manager::win32::canonical_path(&self.project);
        let mut env = resource_policy::read_project_dotenv(&project);
        for (k, v) in envpolicy::process_environment() {
            env.insert(k, v);
        }
        let data_dir = datapaths::runtime_base(&project, &env).join("data");
        let raw_origin = if let Some(ref url) = self.api_url {
            url.clone()
        } else if let Ok(url) = std::env::var("TOFU_API_URL") {
            if !url.trim().is_empty() {
                url.trim().to_owned()
            } else {
                let port = env
                    .get("PORT")
                    .and_then(|p| envpolicy::valid_port(p))
                    .unwrap_or(DEFAULT_API_PORT);
                format!("http://127.0.0.1:{port}")
            }
        } else {
            let port = env
                .get("PORT")
                .and_then(|p| envpolicy::valid_port(p))
                .unwrap_or(DEFAULT_API_PORT);
            format!("http://127.0.0.1:{port}")
        };
        let trimmed = raw_origin.trim().trim_end_matches('/');
        let rest = trimmed
            .strip_prefix("http://")
            .ok_or_else(|| "--api-url must use http:// origin".to_owned())?;
        let authority = rest.split('/').next().unwrap_or(rest);
        let (host, port) = if let Some(h) = authority.strip_prefix('[') {
            let (addr, tail) = h
                .split_once(']')
                .ok_or_else(|| "Invalid IPv6 host".to_owned())?;
            let port = tail
                .strip_prefix(':')
                .map(|p| p.parse::<u16>().map_err(|_| "Invalid port".to_owned()))
                .transpose()?
                .unwrap_or(80);
            (format!("[{addr}]"), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            let port = p.parse::<u16>().map_err(|_| "Invalid port".to_owned())?;
            (h.to_owned(), port)
        } else {
            (authority.to_owned(), 80)
        };
        Ok((host, port, data_dir))
    }

    fn auth_header(&self, host: &str, data_dir: &std::path::Path) -> Option<String> {
        let tok = self
            .api_token_env
            .as_deref()
            .and_then(|name| std::env::var(name).ok())
            .or_else(|| std::env::var("TOFU_API_TOKEN").ok())
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .or_else(|| {
                if login_url::is_loopback_host(host) {
                    login_url::read_first_run_token(data_dir)
                        .ok()
                        .map(|(tok, _)| tok)
                } else {
                    None
                }
            })?;
        Some(format!("Bearer {tok}"))
    }

    fn remote_mcp_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let (host, port, data_dir) = self.resolve_http_origin()?;
        let mut headers = Vec::new();
        if let Some(auth) = self.auth_header(&host, &data_dir) {
            headers.push(("Authorization", auth));
        }
        let profile_csv: Vec<&str> = self.domains.iter().map(|d| d.as_str()).collect();
        let path = format!("/mcp?profile={}", profile_csv.join(","));
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let http_resp = http_client::request_json_with_headers_unbounded(
            &host,
            port,
            "POST",
            &path,
            Some(&body),
            &headers,
            60.0,
        )
        .map_err(|e| e.to_string())?;
        let status = http_resp.status;
        let resp = http_resp.json;
        if !(200..300).contains(&status) {
            let msg = resp
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .and_then(Value::as_str)
                .or_else(|| resp.get("detail").and_then(Value::as_str))
                .unwrap_or("Remote /mcp call failed");
            return Err(format!("HTTP {status}: {msg}"));
        }
        if let Some(err) = resp.get("error").filter(|v| !v.is_null()) {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Remote MCP JSON-RPC error");
            return Err(msg.to_owned());
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }
}

pub struct ToFuStdioMcpServer {
    config: McpServeConfig,
    search_runtime: OnceLock<Result<Arc<SearchRuntime>, String>>,
    browser_backend: OnceLock<Arc<HeadlessCdpBackend>>,
}

impl ToFuStdioMcpServer {
    pub fn new(config: McpServeConfig) -> Self {
        Self {
            config,
            search_runtime: OnceLock::new(),
            browser_backend: OnceLock::new(),
        }
    }

    fn browser_backend(&self) -> Arc<HeadlessCdpBackend> {
        Arc::clone(self.browser_backend.get_or_init(|| {
            let ephemeral = std::env::var("TOFU_BROWSER_EPHEMERAL")
                .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
            let mode = if ephemeral {
                ProfileMode::Ephemeral
            } else {
                let profile = std::env::var("TOFU_BROWSER_PROFILE")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "default".to_owned());
                ProfileMode::Persistent(crate::browser_cmd::resolve_profile_dir(&profile))
            };
            Arc::new(HeadlessCdpBackend::with_profile_mode(
                self.config.project.clone(),
                mode,
            ))
        }))
    }

    fn search_runtime(&self) -> Result<Arc<SearchRuntime>, String> {
        self.search_runtime
            .get_or_init(|| {
                let _ = rustls::crypto::ring::default_provider().install_default();
                SearchRuntime::new(RuntimeConfig::from_env()).map(Arc::new)
            })
            .clone()
    }

    fn project_store(&self, explicit_path: Option<&str>) -> ProjectMemoryStore {
        let root = explicit_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.config.project.clone());
        ProjectMemoryStore::new(&root)
    }

    pub fn tools(&self) -> Vec<Tool> {
        let mut tools = Vec::new();
        let d = &self.config.domains;
        if d.contains(&ProfileDomain::Memory) {
            tools.push(make_tool(
                "memory_search",
                "Search Project Memory (.tofu/memory) and Owner Memory (when server is online).",
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "scope": { "type": "string", "enum": ["all", "owner", "project"], "default": "all" },
                        "kind": { "type": "string", "enum": ["decision", "lesson", "context", "digest"] },
                        "project_path": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 10 }
                    },
                    "required": ["query"]
                }),
                true,
                false,
            ));
            tools.push(make_tool(
                "memory_get",
                "Retrieve a Project Memory or Owner Memory item by ID.",
                json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "scope": { "type": "string", "enum": ["auto", "owner", "project"], "default": "auto" },
                        "project_path": { "type": "string" }
                    },
                    "required": ["id"]
                }),
                true,
                false,
            ));
            tools.push(make_tool(
                "memory_state",
                "Read Project Memory STATE.md/RULES.md and Owner Context summary.",
                json!({
                    "type": "object",
                    "properties": { "project_path": { "type": "string" } }
                }),
                true,
                false,
            ));
            tools.push(make_tool(
                "memory_propose",
                "Propose a new pending Project Memory item or Owner Memory entry.",
                json!({
                    "type": "object",
                    "properties": {
                        "scope": { "type": "string", "enum": ["project", "owner"], "default": "project" },
                        "kind": { "type": "string", "enum": ["decision", "lesson", "context", "digest"] },
                        "title": { "type": "string" },
                        "body": { "type": "string" },
                        "tags": { "type": "array", "items": { "type": "string" } },
                        "related_paths": { "type": "array", "items": { "type": "string" } },
                        "project_path": { "type": "string" }
                    },
                    "required": ["body"]
                }),
                false,
                false,
            ));
        }
        if d.contains(&ProfileDomain::Knowledge) {
            tools.push(make_tool(
                "knowledge_search",
                "Search Knowledge Studio indexed documents.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 8 }
                    },
                    "required": ["query"]
                }),
                true,
                false,
            ));
            tools.push(make_tool(
                "knowledge_list",
                "List Knowledge Studio documents and index status.",
                json!({ "type": "object", "properties": {} }),
                true,
                false,
            ));
            tools.push(make_tool(
                "knowledge_get_document",
                "Read extracted content of a Knowledge Studio document.",
                json!({
                    "type": "object",
                    "properties": { "document_id": { "type": "string" } },
                    "required": ["document_id"]
                }),
                true,
                false,
            ));
        }
        if d.contains(&ProfileDomain::Research) {
            tools.push(make_tool(
                "paper_library_list",
                "List papers in the user's Paper Library.",
                json!({ "type": "object", "properties": { "folder_id": { "type": "string" } } }),
                true,
                false,
            ));
            tools.push(make_tool(
                "paper_search_arxiv",
                "Search arXiv papers through ToFu's paper pipeline.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "max_results": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 }
                    },
                    "required": ["query"]
                }),
                true,
                true,
            ));
            tools.push(make_tool(
                "research_list",
                "List Research Foundry projects and records.",
                json!({ "type": "object", "properties": {} }),
                true,
                false,
            ));
            tools.push(make_tool(
                "research_get_record",
                "Fetch detailed state of a Research Foundry record by task_id.",
                json!({
                    "type": "object",
                    "properties": { "task_id": { "type": "string" } },
                    "required": ["task_id"]
                }),
                true,
                false,
            ));
        }
        if d.contains(&ProfileDomain::Conv) {
            tools.push(make_tool(
                "conv_snapshot",
                "Conv-Supervision Primitive 1: batch live conversation status snapshot.",
                json!({
                    "type": "object",
                    "properties": {
                        "status": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    }
                }),
                true,
                false,
            ));
            tools.push(make_tool(
                "conv_tail",
                "Conv-Supervision Primitive 2: inspect recent messages and tool rounds.",
                json!({
                    "type": "object",
                    "properties": {
                        "conv_id": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    },
                    "required": ["conv_id"]
                }),
                true,
                false,
            ));
            tools.push(make_tool(
                "conv_create",
                "Conv-Supervision Primitive 3: create and launch a new conversation.",
                json!({
                    "type": "object",
                    "properties": {
                        "title": { "type": "string" },
                        "message": { "type": "string" },
                        "model": { "type": "string" },
                        "workspace_path": { "type": "string" }
                    }
                }),
                false,
                false,
            ));
            tools.push(make_tool(
                "conv_intervene",
                "Conv-Supervision Primitive 4: follow_up, steer, answer, resume, or stop a conversation.",
                json!({
                    "type": "object",
                    "properties": {
                        "conv_id": { "type": "string" },
                        "action": { "type": "string", "enum": ["follow_up", "steer", "answer", "resume", "stop"] },
                        "message": { "type": "string" },
                        "guidance_id": { "type": "string" },
                        "reason": { "type": "string" },
                        "model": { "type": "string" },
                        "idempotency_key": { "type": "string" }
                    },
                    "required": ["conv_id", "action"]
                }),
                false,
                false,
            ));
            tools.push(make_tool(
                "conv_watches",
                "Conv-Supervision Primitive 5: list, create, or delete conversation watches.",
                json!({
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["list", "create", "delete"], "default": "list" },
                        "watch_id": { "type": "string" },
                        "conv_ids": { "type": "array", "items": { "type": "string" } },
                        "events": { "type": "array", "items": { "type": "string" } }
                    }
                }),
                false,
                false,
            ));
        }
        if d.contains(&ProfileDomain::Office) {
            tools.push(make_tool(
                "office_board",
                "Read live ToFu Office board projection.",
                json!({ "type": "object", "properties": {} }),
                true,
                false,
            ));
            tools.push(make_tool(
                "office_payroll",
                "Read Office payroll ledger.",
                json!({ "type": "object", "properties": {} }),
                true,
                false,
            ));
            tools.push(make_tool(
                "office_goals",
                "List MyDay goals and active owner requests.",
                json!({ "type": "object", "properties": {} }),
                true,
                false,
            ));
        }
        if d.contains(&ProfileDomain::Search) {
            tools.push(make_tool(
                "web_search",
                "Pure-Rust multi-engine web search with optional page fetching.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "max_results": { "type": "integer", "minimum": 1, "maximum": 12, "default": 6 },
                        "user_question": { "type": "string" },
                        "freshness": { "type": "string", "enum": ["", "day", "week", "month", "year"], "default": "" },
                        "fetch_pages": { "type": "boolean", "default": true },
                        "content_budget_chars": { "type": "integer", "minimum": 4000, "maximum": 60000, "default": 18000 }
                    },
                    "required": ["query"]
                }),
                true,
                true,
            ));
            let fetch_schema = json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "max_chars": { "type": "integer", "minimum": 1000, "maximum": 500000, "default": 200000 },
                    "reason": { "type": "string" },
                    "query": { "type": "string" }
                },
                "required": ["url"]
            });
            tools.push(make_tool(
                "fetch_page",
                "Fetch a web page via pure-Rust HTTP client and extract readable Markdown.",
                fetch_schema.clone(),
                true,
                true,
            ));
            tools.push(make_tool(
                "web_fetch",
                "Alias for fetch_page.",
                fetch_schema,
                true,
                true,
            ));
            tools.push(make_tool(
                "search_vertical",
                "Search a specialized vertical domain (academic, code, news, reference, finance, security, network, travel, auto).",
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "domain": { "type": "string", "default": "auto" }
                    },
                    "required": ["query"]
                }),
                true,
                true,
            ));
            tools.push(make_tool(
                "verify_citations",
                "Verify academic citations or BibTeX entries.",
                json!({
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "format": { "type": "string", "enum": ["auto", "bibtex", "references"], "default": "auto" }
                    },
                    "required": ["text"]
                }),
                true,
                true,
            ));
        }
        if d.contains(&ProfileDomain::Browser) {
            let browser_tools_specs: &[(&str, &str, Value, bool)] = &[
                (
                    "browser_navigate",
                    "Open or navigate a headless Chromium tab to an HTTP(S) URL.",
                    json!({"type":"object","properties":{"url":{"type":"string"},"tab_id":{"type":"integer"}},"required":["url"]}),
                    false,
                ),
                (
                    "browser_list_tabs",
                    "List open headless Chromium tabs.",
                    json!({"type":"object","properties":{}}),
                    true,
                ),
                (
                    "browser_close_tab",
                    "Close a headless Chromium tab by tab_id.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"}}}),
                    false,
                ),
                (
                    "browser_snapshot",
                    "Take a compact or detailed interactive DOM + Shadow DOM snapshot with refs and iframe list.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"frame_id":{"type":"integer"},"format":{"type":"string","enum":["compact","detailed"]},"scope":{"type":"string","enum":["viewport","document"]},"include_values":{"type":"boolean"}}}),
                    true,
                ),
                (
                    "browser_inspect_form",
                    "Inspect all form fields (inputs, selects, comboboxes, checkboxes, file inputs, rich-text editors, submit buttons, iframes) across the page and open Shadow DOM.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"frame_id":{"type":"integer"},"selector":{"type":"string"}}}),
                    true,
                ),
                (
                    "browser_get_text",
                    "Extract visible page text and link records from the current headless tab.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"selector":{"type":"string"},"max_chars":{"type":"integer"}}}),
                    true,
                ),
                (
                    "browser_click",
                    "Trusted CDP click on a snapshot ref, CSS selector, or (x, y) viewport coordinate.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"ref":{"type":"string"},"selector":{"type":"string"},"x":{"type":"number"},"y":{"type":"number"},"button":{"type":"string","enum":["left","right","middle"]},"click_count":{"type":"integer"}}}),
                    false,
                ),
                (
                    "browser_type",
                    "Trusted CDP text input into input, textarea, or contenteditable/rich-text editor.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"ref":{"type":"string"},"selector":{"type":"string"},"text":{"type":"string"},"append":{"type":"boolean"},"press_enter":{"type":"boolean"}},"required":["text"]}),
                    false,
                ),
                (
                    "browser_select_option",
                    "Select an option on native <select> or custom combobox (React-Select, AntD, Workday, OpenReview).",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"ref":{"type":"string"},"selector":{"type":"string"},"value":{"type":"string"},"search_text":{"type":"string"},"exact":{"type":"boolean"}},"required":["value"]}),
                    false,
                ),
                (
                    "browser_check",
                    "Set checkbox/radio/switch to an exact checked state by ref, selector, or visible label text.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"ref":{"type":"string"},"selector":{"type":"string"},"text":{"type":"string"},"checked":{"type":"boolean"}}}),
                    false,
                ),
                (
                    "browser_upload",
                    "Upload local file(s) via CDP DOM.setFileInputFiles into a file input or dropzone.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"ref":{"type":"string"},"selector":{"type":"string"},"path":{"type":"string"},"paths":{"type":"array","items":{"type":"string"}}}}),
                    false,
                ),
                (
                    "browser_batch",
                    "Execute 1..40 ordered page actions atomically in one call (ideal for multi-field job forms & OpenReview forms).",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"steps":{"type":"array","items":{"type":"object"}},"stop_on_error":{"type":"boolean"},"snapshot_after":{"type":"boolean"},"inspect_form_after":{"type":"boolean"}},"required":["steps"]}),
                    false,
                ),
                (
                    "browser_hover",
                    "Trusted CDP pointer hover over a ref, selector, or (x, y).",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"ref":{"type":"string"},"selector":{"type":"string"},"x":{"type":"number"},"y":{"type":"number"}}}),
                    false,
                ),
                (
                    "browser_press_key",
                    "Send a keyboard key or shortcut chord (e.g. Enter, Tab, Control+a).",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"keys":{"type":"string"},"ref":{"type":"string"},"selector":{"type":"string"}},"required":["keys"]}),
                    false,
                ),
                (
                    "browser_scroll",
                    "Scroll the page or bring a selector into view.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"direction":{"type":"string"},"amount":{"type":"integer"},"selector":{"type":"string"}}}),
                    false,
                ),
                (
                    "browser_wait",
                    "Event-driven MutationObserver wait for selector/ref/text/url/network_idle.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"selector":{"type":"string"},"ref":{"type":"string"},"text":{"type":"string"},"url_contains":{"type":"string"},"condition":{"type":"string"},"timeout":{"type":"number"}}}),
                    true,
                ),
                (
                    "browser_execute_js",
                    "Evaluate JS expression or async body in the page via CDP (bypasses page CSP).",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"code":{"type":"string"},"args":{"type":"object"}},"required":["code"]}),
                    false,
                ),
                (
                    "browser_screenshot",
                    "Capture viewport or full-page screenshot from headless Chromium.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"full_page":{"type":"boolean"},"format":{"type":"string","enum":["png","jpeg","webp"]}}}),
                    true,
                ),
                (
                    "browser_dialog",
                    "Inspect or accept/dismiss an active JS alert/confirm/prompt dialog.",
                    json!({"type":"object","properties":{"tab_id":{"type":"integer"},"action":{"type":"string","enum":["handle","status"]},"accept":{"type":"boolean"},"prompt_text":{"type":"string"}}}),
                    false,
                ),
                (
                    "browser_site",
                    "Run native site capability (e.g. openreview read_forum/list_reviews/search_notes/list_venue_submissions/my_tasks, github, arxiv).",
                    json!({"type":"object","properties":{"site":{"type":"string"},"operation":{"type":"string"},"params":{"type":"object"}},"required":["site","operation"]}),
                    true,
                ),
            ];
            for (name, desc, schema, ro) in browser_tools_specs {
                tools.push(make_tool(name, desc, schema.clone(), *ro, true));
            }
        }
        tools
    }

    pub fn resources(&self) -> Vec<Resource> {
        let mut resources = Vec::new();
        let d = &self.config.domains;
        if d.contains(&ProfileDomain::Memory) {
            resources.push(
                Resource::new("memory://state", "project-memory-state")
                    .with_description("Project State & Handoff (STATE.md)")
                    .with_mime_type("text/markdown"),
            );
            resources.push(
                Resource::new("memory://rules", "project-memory-rules")
                    .with_description("Standing Project Rules (RULES.md)")
                    .with_mime_type("text/markdown"),
            );
            resources.push(
                Resource::new("memory://index", "project-memory-index")
                    .with_description("Project Memory 1-Hop Index (INDEX.md)")
                    .with_mime_type("text/markdown"),
            );
            resources.push(
                Resource::new("tofu://memory/owner", "owner-memory")
                    .with_description("Owner Memory & Context (via live ToFu server)")
                    .with_mime_type("application/json"),
            );
        }
        if d.contains(&ProfileDomain::Knowledge) {
            resources.push(
                Resource::new("tofu://knowledge/documents", "knowledge-documents")
                    .with_description("Knowledge Studio document catalog")
                    .with_mime_type("application/json"),
            );
        }
        if d.contains(&ProfileDomain::Research) {
            resources.push(
                Resource::new("tofu://research/records", "research-records")
                    .with_description("Research Foundry records")
                    .with_mime_type("application/json"),
            );
            resources.push(
                Resource::new("tofu://paper/library", "paper-library")
                    .with_description("Paper Library inventory")
                    .with_mime_type("application/json"),
            );
        }
        if d.contains(&ProfileDomain::Conv) {
            resources.push(
                Resource::new("tofu://conv/snapshot", "conv-snapshot")
                    .with_description("Live Conv-Supervision snapshot")
                    .with_mime_type("application/json"),
            );
        }
        if d.contains(&ProfileDomain::Office) {
            resources.push(
                Resource::new("tofu://office/board", "office-board")
                    .with_description("Live Office board facts")
                    .with_mime_type("application/json"),
            );
        }
        if d.contains(&ProfileDomain::Search) {
            resources.push(
                Resource::new("health://status", "search-health")
                    .with_description("Pure-Rust search runtime health & vertical domains")
                    .with_mime_type("application/json"),
            );
        }
        resources
    }

    pub async fn execute_tool(
        &self,
        name: &str,
        args: &JsonObject,
    ) -> Result<CallToolResult, ErrorData> {
        let domain =
            match name {
                "memory_search" | "memory_get" | "memory_state" | "memory_propose" => {
                    ProfileDomain::Memory
                }
                "knowledge_search" | "knowledge_list" | "knowledge_get_document" => {
                    ProfileDomain::Knowledge
                }
                "paper_library_list"
                | "paper_search_arxiv"
                | "research_list"
                | "research_get_record" => ProfileDomain::Research,
                "conv_snapshot" | "conv_tail" | "conv_create" | "conv_intervene"
                | "conv_watches" => ProfileDomain::Conv,
                "office_board" | "office_payroll" | "office_goals" => ProfileDomain::Office,
                "web_search" | "fetch_page" | "web_fetch" | "search_vertical"
                | "verify_citations" => ProfileDomain::Search,
                n if n.starts_with("browser_") => ProfileDomain::Browser,
                _ => {
                    return Err(ErrorData::invalid_params(
                        format!("Unknown tool: {name}"),
                        None,
                    ))
                }
            };
        if !self.config.domains.contains(&domain) {
            return Err(ErrorData::invalid_params(
                format!(
                    "Tool '{name}' is not enabled in the active profile (requires --profile {})",
                    domain.as_str()
                ),
                None,
            ));
        }

        // 1. Search tools run natively in-process via `tofu-search-native::mcp_server`.
        if domain == ProfileDomain::Search {
            let runtime = self
                .search_runtime()
                .map_err(|e| ErrorData::internal_error(e, None))?;
            let reply = tofu_search_native::mcp_server::handle_rpc_request(
                &runtime,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": name, "arguments": Value::Object(args.clone()) }
                }),
            )
            .await
            .ok_or_else(|| ErrorData::internal_error("Search MCP returned no reply", None))?;
            if let Some(err) = reply.get("error").filter(|v| !v.is_null()) {
                return Err(ErrorData::internal_error(
                    err["message"].as_str().unwrap_or("Search error").to_owned(),
                    None,
                ));
            }
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let is_err = reply["result"]["isError"].as_bool().unwrap_or(false);
            return Ok(if is_err {
                CallToolResult::error(vec![ContentBlock::text(text)])
            } else {
                CallToolResult::success(vec![ContentBlock::text(text)])
            });
        }

        // 1b. Browser tools run natively in-process via HeadlessCdpBackend (lazy Chromium).
        if domain == ProfileDomain::Browser {
            return self.call_local_browser_tool(name, args).await;
        }

        // 2. Project Memory tools run locally in-process (and enrich with Owner Memory if server reachable).
        if domain == ProfileDomain::Memory {
            let scope = args.get("scope").and_then(Value::as_str).unwrap_or("all");
            if scope != "owner" {
                return self.call_local_memory_tool(name, args).await;
            }
        }

        // 3. Server-hosted tools bridge to the live ToFu server's `/mcp` endpoint.
        let cfg = self.config.clone();
        let tool_name = name.to_owned();
        let args_val = Value::Object(args.clone());
        let remote = tokio::task::spawn_blocking(move || {
            cfg.remote_mcp_rpc(
                "tools/call",
                json!({ "name": tool_name, "arguments": args_val }),
            )
        })
        .await
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
        .map_err(|e| ErrorData::internal_error(e, None))?;

        let text = remote["content"][0]["text"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| serde_json::to_string_pretty(&remote).unwrap_or_default());
        let is_err = remote["isError"].as_bool().unwrap_or(false);
        let mut res = if is_err {
            CallToolResult::error(vec![ContentBlock::text(text)])
        } else {
            CallToolResult::success(vec![ContentBlock::text(text)])
        };
        if let Some(sc) = remote.get("structuredContent").filter(|v| !v.is_null()) {
            res.structured_content = Some(sc.clone());
        }
        Ok(res)
    }

    async fn call_local_browser_tool(
        &self,
        name: &str,
        args: &JsonObject,
    ) -> Result<CallToolResult, ErrorData> {
        let backend = self.browser_backend();
        let tool = name.to_owned();
        let mut p = args.clone();
        // Normalize snake_case MCP args into CDP wire camelCase.
        if let Some(v) = p.remove("tab_id") {
            p.insert("tabId".into(), v);
        }
        if let Some(v) = p.remove("frame_id") {
            p.insert("frameId".into(), v);
        }
        if let Some(v) = p.remove("include_values") {
            p.insert("includeValues".into(), v);
        }
        if let Some(v) = p.remove("click_count") {
            p.insert("clickCount".into(), v);
        }
        if let Some(v) = p.remove("press_enter") {
            p.insert("pressEnter".into(), v);
        }
        if let Some(v) = p.remove("search_text") {
            p.insert("searchText".into(), v);
        }
        if let Some(v) = p.remove("max_chars") {
            p.insert("maxChars".into(), v);
        }
        if let Some(v) = p.remove("full_page") {
            p.insert("fullPage".into(), v);
        }
        if let Some(v) = p.remove("url_contains") {
            p.insert("urlContains".into(), v);
        }
        if let Some(v) = p.remove("stop_on_error") {
            p.insert("stopOnError".into(), v);
        }
        if let Some(v) = p.remove("snapshot_after") {
            p.insert("snapshotAfter".into(), v);
        }
        if let Some(v) = p.remove("inspect_form_after") {
            p.insert("inspectFormAfter".into(), v);
        }
        if let Some(v) = p.remove("prompt_text") {
            p.insert("promptText".into(), v);
        }
        if let Some(path) = p.remove("path") {
            p.insert("filePath".into(), path);
        }
        if let Some(paths) = p.remove("paths") {
            p.insert("filePaths".into(), paths);
        }
        if tool == "browser_type" {
            if let Some(t) = p.get("text").cloned() {
                p.insert("value".into(), t);
            }
        }
        if tool == "browser_wait" {
            if let Some(t) = p.get("timeout").and_then(Value::as_f64) {
                let Some(ms) = normalize_browser_wait_timeout_ms(t) else {
                    return Err(ErrorData::invalid_params(
                        "browser_wait timeout must be a finite number",
                        None,
                    ));
                };
                p.insert("timeout".into(), json!(ms));
            }
        }
        let cmd: &'static str = match tool.as_str() {
            "browser_navigate" => {
                p.insert("waitForLoad".into(), json!(true));
                if p.contains_key("tabId") {
                    "navigate"
                } else {
                    "create_tab"
                }
            }
            "browser_list_tabs" => "list_tabs",
            "browser_close_tab" => "close_tab",
            "browser_snapshot" => {
                p.entry("format".to_owned())
                    .or_insert_with(|| json!("compact"));
                "page_snapshot"
            }
            "browser_inspect_form" => "form_inspect",
            "browser_get_text" => "read_tab",
            "browser_click" => "page_click",
            "browser_type" => "page_fill",
            "browser_select_option" => "page_select",
            "browser_check" => "page_check",
            "browser_upload" => {
                apply_local_browser_workspace_root(&mut p, &self.config.project);
                "page_upload"
            }
            "browser_batch" => {
                apply_local_browser_workspace_root(&mut p, &self.config.project);
                "page_batch"
            }
            "browser_hover" => "hover_element",
            "browser_press_key" => "page_press",
            "browser_scroll" => "scroll_page",
            "browser_wait" => "wait_for_element",
            "browser_execute_js" => "page_execute",
            "browser_screenshot" => "screenshot_tab",
            "browser_dialog" => "page_dialog",
            "browser_site" => "site_capability",
            _ => {
                return Err(ErrorData::invalid_params(
                    format!("Unknown browser tool: {tool}"),
                    None,
                ))
            }
        };
        let params_val = Value::Object(p);
        let res = tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + extension_command_timeout(cmd);
            backend.execute(0, cmd, &params_val, deadline, &CancelSignal::new())
        })
        .await
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        match res {
            Ok(value) => {
                let text =
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
                let mut out = CallToolResult::success(vec![ContentBlock::text(text)]);
                out.structured_content = Some(value);
                Ok(out)
            }
            Err(err) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "{err:?}"
            ))])),
        }
    }

    async fn call_local_memory_tool(
        &self,
        name: &str,
        args: &JsonObject,
    ) -> Result<CallToolResult, ErrorData> {
        let store = self.project_store(args.get("project_path").and_then(Value::as_str));
        let value = match name {
            "memory_search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let kind_filter = args
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(MemoryKind::parse);
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(10)
                    .clamp(1, 100) as usize;
                let items = store
                    .list_items(false)
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
                let q_lower = query.trim().to_ascii_lowercase();
                let terms: Vec<&str> = q_lower.split_whitespace().collect();
                let mut scored: Vec<(usize, ProjectMemoryItem)> = items
                    .into_iter()
                    .filter(|item| kind_filter.is_none_or(|k| item.kind == k))
                    .filter_map(|item| {
                        if terms.is_empty() {
                            return Some((1, item));
                        }
                        let hay = format!(
                            "{} {} {} {}",
                            item.title.to_ascii_lowercase(),
                            item.summary.to_ascii_lowercase(),
                            item.tags.join(" ").to_ascii_lowercase(),
                            item.body.to_ascii_lowercase()
                        );
                        let score: usize = terms
                            .iter()
                            .map(|t| if hay.contains(t) { 1 } else { 0 })
                            .sum();
                        (score > 0).then_some((score, item))
                    })
                    .collect();
                scored.sort_by(|a, b| {
                    b.0.cmp(&a.0)
                        .then_with(|| b.1.updated_at.cmp(&a.1.updated_at))
                });
                let project_hits: Vec<Value> = scored
                    .into_iter()
                    .take(limit)
                    .map(|(score, item)| {
                        json!({
                            "id": item.id,
                            "kind": item.kind,
                            "title": item.title,
                            "summary": item.summary,
                            "trust": item.trust,
                            "review_state": item.review_state,
                            "tags": item.tags,
                            "related_paths": item.related_paths,
                            "score": score,
                            "path": format!(".tofu/memory/{}", item.relative_file_path()),
                        })
                    })
                    .collect();
                let mut out = Map::new();
                out.insert("project".into(), Value::Array(project_hits));
                if args.get("scope").and_then(Value::as_str).unwrap_or("all") == "all" {
                    let cfg = self.config.clone();
                    let q_str = query.to_owned();
                    if let Ok(Ok(remote)) = tokio::task::spawn_blocking(move || {
                        cfg.remote_mcp_rpc(
                            "tools/call",
                            json!({
                                "name": "memory_search",
                                "arguments": { "query": q_str, "scope": "owner", "limit": limit }
                            }),
                        )
                    })
                    .await
                    {
                        if let Some(owner) =
                            remote.get("structuredContent").and_then(|s| s.get("owner"))
                        {
                            out.insert("owner".into(), owner.clone());
                        }
                    }
                }
                Value::Object(out)
            }
            "memory_get" => {
                let id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ErrorData::invalid_params("id is required", None))?;
                match store
                    .get_item(id)
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
                {
                    Some(item) => {
                        let stale = store.check_item_staleness(&item);
                        json!({ "scope": "project", "item": item, "stale_anchors": stale })
                    }
                    None => {
                        return Err(ErrorData::invalid_params(
                            format!("Project memory item '{id}' not found"),
                            None,
                        ))
                    }
                }
            }
            "memory_state" => {
                let state = store
                    .read_state()
                    .map(|s| render_state_markdown(&s))
                    .unwrap_or_default();
                let rules = store
                    .read_rules()
                    .map(|r| render_rules_markdown(&r))
                    .unwrap_or_default();
                json!({ "state_md": state, "rules_md": rules })
            }
            "memory_propose" => {
                let kind = args
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(MemoryKind::parse)
                    .unwrap_or(MemoryKind::Lesson);
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Proposed memory")
                    .to_owned();
                let body = args
                    .get("body")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ErrorData::invalid_params("body is required", None))?
                    .to_owned();
                let tags = args
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let related_paths = args
                    .get("related_paths")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let item = store
                    .create_item(CreateMemoryRequest {
                        id: None,
                        kind,
                        title,
                        summary: None,
                        body,
                        tags,
                        related_paths,
                        evidence: Vec::new(),
                        trust: Some(TrustClass::Inferred),
                        review_state: Some(ReviewState::Pending),
                        visibility: Some(Visibility::RepoShared),
                        supersedes_id: None,
                        source_fingerprint: None,
                        author_agent: Some("external-mcp-agent".to_owned()),
                        actor: ActorClass::ExternalAgent,
                    })
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
                json!({
                    "ok": true,
                    "id": item.id,
                    "review_state": item.review_state,
                    "path": format!(".tofu/memory/{}", item.relative_file_path()),
                })
            }
            _ => {
                return Err(ErrorData::invalid_params(
                    format!("Unknown memory tool: {name}"),
                    None,
                ))
            }
        };
        let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        let mut res = CallToolResult::success(vec![ContentBlock::text(text)]);
        res.structured_content = Some(value);
        Ok(res)
    }

    pub async fn execute_read_resource(&self, uri: &str) -> Result<ReadResourceResult, ErrorData> {
        let store = self.project_store(None);
        match uri {
            "memory://state" | "tofu://memory/project/state" => {
                if !self.config.domains.contains(&ProfileDomain::Memory) {
                    return Err(ErrorData::resource_not_found(
                        "memory profile disabled",
                        None,
                    ));
                }
                let state = store
                    .read_state()
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
                Ok(ReadResourceResult::new(vec![ResourceContents::text(
                    render_state_markdown(&state),
                    uri,
                )
                .with_mime_type("text/markdown")]))
            }
            "memory://rules" | "tofu://memory/project/rules" => {
                if !self.config.domains.contains(&ProfileDomain::Memory) {
                    return Err(ErrorData::resource_not_found(
                        "memory profile disabled",
                        None,
                    ));
                }
                let rules = store
                    .read_rules()
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
                Ok(ReadResourceResult::new(vec![ResourceContents::text(
                    render_rules_markdown(&rules),
                    uri,
                )
                .with_mime_type("text/markdown")]))
            }
            "memory://index" | "tofu://memory/project/index" => {
                if !self.config.domains.contains(&ProfileDomain::Memory) {
                    return Err(ErrorData::resource_not_found(
                        "memory profile disabled",
                        None,
                    ));
                }
                Ok(ReadResourceResult::new(vec![ResourceContents::text(
                    store.read_index_markdown().unwrap_or_default(),
                    uri,
                )
                .with_mime_type("text/markdown")]))
            }
            other if other.starts_with("memory://item/") => {
                if !self.config.domains.contains(&ProfileDomain::Memory) {
                    return Err(ErrorData::resource_not_found(
                        "memory profile disabled",
                        None,
                    ));
                }
                let id = other.strip_prefix("memory://item/").unwrap_or("");
                let item = store
                    .get_item(id)
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
                    .ok_or_else(|| {
                        ErrorData::resource_not_found(format!("Memory item '{id}' not found"), None)
                    })?;
                Ok(ReadResourceResult::new(vec![ResourceContents::text(
                    render_memory_card_markdown(&item),
                    uri,
                )
                .with_mime_type("text/markdown")]))
            }
            "health://status" | "tofu://search/health" => {
                if !self.config.domains.contains(&ProfileDomain::Search) {
                    return Err(ErrorData::resource_not_found(
                        "search profile disabled",
                        None,
                    ));
                }
                let runtime = self
                    .search_runtime()
                    .map_err(|e| ErrorData::internal_error(e, None))?;
                let rpc = tofu_search_native::mcp_server::handle_rpc_request(
                    &runtime,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "resources/read",
                        "params": { "uri": "health://status" }
                    }),
                )
                .await
                .unwrap_or_else(|| json!({}));
                let text = rpc["result"]["contents"][0]["text"]
                    .as_str()
                    .unwrap_or("{}")
                    .to_owned();
                Ok(ReadResourceResult::new(vec![ResourceContents::text(
                    text, uri,
                )
                .with_mime_type("application/json")]))
            }
            remote_uri if remote_uri.starts_with("tofu://") => {
                let cfg = self.config.clone();
                let uri_owned = remote_uri.to_owned();
                let res = tokio::task::spawn_blocking(move || {
                    cfg.remote_mcp_rpc("resources/read", json!({ "uri": uri_owned }))
                })
                .await
                .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
                .map_err(|e| ErrorData::new(ErrorCode(-32000), e, None))?;
                let text = res["contents"][0]["text"]
                    .as_str()
                    .unwrap_or("{}")
                    .to_owned();
                let mime = res["contents"][0]["mimeType"]
                    .as_str()
                    .unwrap_or("application/json");
                Ok(ReadResourceResult::new(vec![ResourceContents::text(
                    text, uri,
                )
                .with_mime_type(mime)]))
            }
            _ => Err(ErrorData::resource_not_found(
                format!("Unknown resource URI: {uri}"),
                None,
            )),
        }
    }
}

fn make_tool(
    name: &str,
    description: &str,
    schema: Value,
    read_only: bool,
    open_world: bool,
) -> Tool {
    let input = schema.as_object().cloned().unwrap_or_default();
    let mut tool = Tool::new_with_raw(name.to_owned(), Some(description.to_owned().into()), input);
    let mut hints = ToolAnnotations::default();
    hints.read_only_hint = Some(read_only);
    hints.destructive_hint = Some(!read_only);
    hints.idempotent_hint = Some(read_only);
    hints.open_world_hint = Some(open_world);
    tool.annotations = Some(hints);
    tool
}

impl ServerHandler for ToFuStdioMcpServer {
    fn get_info(&self) -> InitializeResult {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(ToolsCapability::default());
        capabilities.resources = Some(ResourcesCapability::default());
        InitializeResult::new(capabilities)
            .with_server_info(Implementation::new(
                "tofu-mcp",
                crate::BUILTIN_APP_VERSION,
            ))
            .with_instructions(
                "Unified ToFu stdio MCP server (rmcp). Supports profiles: all, memory, knowledge, research, office, search, conv.",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        self.execute_tool(request.name.as_ref(), &args)
            .await
            .map(CallToolResponse::from)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(self.resources()))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let mut templates = Vec::new();
        if self.config.domains.contains(&ProfileDomain::Memory) {
            templates.push(
                ResourceTemplate::new("memory://item/{id}", "project-memory-item")
                    .with_description("Read a Project Memory item card by ID")
                    .with_mime_type("text/markdown"),
            );
        }
        Ok(ListResourceTemplatesResult::with_all_items(templates))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        self.execute_read_resource(&request.uri)
            .await
            .map(ReadResourceResponse::from)
    }
}

pub fn serve_stdio_blocking(config: McpServeConfig) -> i32 {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: failed starting async runtime: {e}");
            return 1;
        }
    };
    let res = rt.block_on(async move {
        let server = ToFuStdioMcpServer::new(config);
        let service = server
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|e| format!("failed starting rmcp stdio server: {e}"))?;
        service
            .waiting()
            .await
            .map_err(|e| format!("rmcp stdio server exited with error: {e}"))?;
        Ok::<(), String>(())
    });
    match res {
        Ok(()) => 0,
        Err(msg) => {
            eprintln!("error: {msg}");
            1
        }
    }
}

fn print_usage() {
    println!(
        "Usage: tofu mcp-serve [OPTIONS]\n\n\
         Options:\n\
           --profile <LIST>        Comma-separated profiles: all (default), memory, knowledge, research, office, search, conv\n\
           --project <DIR>         Project root for repo-native Project Memory\n\
           --api-url <URL>         ToFu server HTTP origin (default: http://127.0.0.1:$PORT)\n\
           --api-token-env <VAR>   Env var holding Bearer PAT (default: TOFU_API_TOKEN or local first-run token)\n\
           -h, --help              Show this help\n"
    );
}

pub fn run(args: &[String]) -> i32 {
    let mut profile_raw = "all".to_owned();
    let mut project_override: Option<PathBuf> = None;
    let mut api_url: Option<String> = None;
    let mut api_token_env: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            "--profile" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --profile requires a value");
                    return 2;
                }
                profile_raw = args[i].clone();
            }
            other if other.starts_with("--profile=") => {
                profile_raw = other["--profile=".len()..].to_owned();
            }
            "--project" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --project requires a path");
                    return 2;
                }
                project_override = Some(PathBuf::from(&args[i]));
            }
            other if other.starts_with("--project=") => {
                project_override = Some(PathBuf::from(&other["--project=".len()..]));
            }
            "--api-url" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --api-url requires a URL");
                    return 2;
                }
                api_url = Some(args[i].clone());
            }
            other if other.starts_with("--api-url=") => {
                api_url = Some(other["--api-url=".len()..].to_owned());
            }
            "--api-token-env" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --api-token-env requires an env var name");
                    return 2;
                }
                api_token_env = Some(args[i].clone());
            }
            other if other.starts_with("--api-token-env=") => {
                api_token_env = Some(other["--api-token-env=".len()..].to_owned());
            }
            other => {
                eprintln!("error: unknown option `{other}`");
                print_usage();
                return 2;
            }
        }
        i += 1;
    }

    let domains = match ProfileDomain::parse_list(&profile_raw) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let project = project_override.unwrap_or_else(|| crate::resolve_project_root(None));
    serve_stdio_blocking(McpServeConfig {
        domains,
        project,
        api_url,
        api_token_env,
    })
}

fn normalize_browser_wait_timeout_ms(t: f64) -> Option<u64> {
    if !t.is_finite() {
        return None;
    }
    let clamped = t.max(0.0);
    let ms = if clamped <= 60.0 {
        clamped * 1000.0
    } else {
        clamped
    };
    Some(ms.round().clamp(0.0, 60_000.0) as u64)
}

fn apply_local_browser_workspace_root(params: &mut JsonObject, project_root: &std::path::Path) {
    params.remove("workspace_root");
    let canonical =
        std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    params.insert("workspaceRoot".into(), json!(canonical.to_string_lossy()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_profiles_and_builds_domain_filtered_tools() {
        let search_only = ProfileDomain::parse_list("search").unwrap();
        assert_eq!(search_only.len(), 1);
        let tmp = tempfile::tempdir().unwrap();
        let srv = ToFuStdioMcpServer::new(McpServeConfig {
            domains: search_only,
            project: tmp.path().to_path_buf(),
            api_url: None,
            api_token_env: None,
        });
        let names: Vec<String> = srv
            .tools()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(names.contains(&"web_search".to_owned()));
        assert!(names.contains(&"verify_citations".to_owned()));
        assert!(!names.contains(&"conv_snapshot".to_owned()));

        let all = ProfileDomain::parse_list("all").unwrap();
        let all_srv = ToFuStdioMcpServer::new(McpServeConfig {
            domains: all,
            project: tmp.path().to_path_buf(),
            api_url: None,
            api_token_env: None,
        });
        let all_names: Vec<String> = all_srv
            .tools()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        for expected in [
            "memory_search",
            "knowledge_search",
            "paper_library_list",
            "conv_snapshot",
            "conv_intervene",
            "office_board",
            "web_search",
        ] {
            assert!(
                all_names.contains(&expected.to_owned()),
                "missing {expected}"
            );
        }
    }

    #[tokio::test]
    async fn stdio_server_reads_search_health_and_project_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let srv = ToFuStdioMcpServer::new(McpServeConfig {
            domains: ProfileDomain::parse_list("memory,search").unwrap(),
            project: tmp.path().to_path_buf(),
            api_url: None,
            api_token_env: None,
        });
        let health = srv.execute_read_resource("health://status").await.unwrap();
        assert_eq!(health.contents.len(), 1);
        let proposed = srv
            .execute_tool(
                "memory_propose",
                serde_json::json!({
                    "scope": "project",
                    "kind": "decision",
                    "title": "Use rmcp",
                    "body": "Unify stdio and HTTP MCP surfaces on rmcp."
                })
                .as_object()
                .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(proposed.is_error, Some(true));
        let found = srv
            .execute_tool(
                "memory_search",
                serde_json::json!({ "query": "rmcp", "scope": "project" })
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        let sc = found.structured_content.unwrap();
        assert_eq!(sc["project"].as_array().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn auth_header_attaches_first_run_token_for_ipv4_mapped_loopback_only() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-mcp-lb-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cfg_dir = dir.join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let tok_path = cfg_dir.join(".first_run_token");
        std::fs::write(&tok_path, "tok_mcp_123\n").unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let cfg = McpServeConfig {
            domains: BTreeSet::new(),
            project: dir.clone(),
            api_url: None,
            api_token_env: Some("__TOFU_TEST_UNSET_MCP_TOKEN__".to_owned()),
        };
        assert_eq!(
            cfg.auth_header("[::ffff:127.0.0.1]", &dir).as_deref(),
            Some("Bearer tok_mcp_123")
        );
        assert_eq!(cfg.auth_header("[::ffff:1.1.1.1]", &dir), None);
        assert_eq!(cfg.auth_header("[::ffff:10.0.0.1]", &dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_browser_wait_timeout_ms_handles_seconds_ms_negative_and_non_finite() {
        assert_eq!(normalize_browser_wait_timeout_ms(2.5), Some(2500));
        assert_eq!(normalize_browser_wait_timeout_ms(60.0), Some(60_000));
        assert_eq!(normalize_browser_wait_timeout_ms(5000.0), Some(5000));
        assert_eq!(normalize_browser_wait_timeout_ms(120_000.0), Some(60_000));
        assert_eq!(normalize_browser_wait_timeout_ms(-5.0), Some(0));
        assert_eq!(normalize_browser_wait_timeout_ms(f64::NAN), None);
        assert_eq!(normalize_browser_wait_timeout_ms(f64::INFINITY), None);
    }

    #[test]
    fn apply_local_browser_workspace_root_pins_project_and_strips_caller_override() {
        let dir = std::env::temp_dir().join(format!("tofu-mcp-ws-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut params = JsonObject::new();
        params.insert("workspace_root".into(), json!("/"));
        params.insert("workspaceRoot".into(), json!("/etc"));
        apply_local_browser_workspace_root(&mut params, &dir);
        let canonical = std::fs::canonicalize(&dir).unwrap();
        assert!(!params.contains_key("workspace_root"));
        assert_eq!(
            params.get("workspaceRoot").and_then(Value::as_str),
            Some(canonical.to_string_lossy().as_ref())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
