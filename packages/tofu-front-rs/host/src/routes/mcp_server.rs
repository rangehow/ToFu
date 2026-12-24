//! Unified ToFu MCP Server over Streamable HTTP (`/mcp`), built on `rmcp`.
//!
//! Exposes six domain profiles (`memory`, `knowledge`, `research`, `office`,
//! `search`, `conv`, or `all`) behind `AuthGate` (`mcp:serve` entry scope plus
//! optional fine-grained `mcp:<domain>` scopes) with full owner/tenant
//! isolation. Unifies `tofu_search_native::mcp_server` and
//! `tofu_memory::project_memory` into one standard MCP protocol surface.

use crate::auth::AuthContext;
use crate::routes::http_client::sse_channel_response;
use crate::routes::{
    now_seconds, percent_encode_component, query_param, random_hex, require_owner_id, NativeRoutes,
};
use crate::BoxBody;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode, ErrorData,
    Implementation, InitializeResult, JsonObject, ListResourceTemplatesResult, ListResourcesResult,
    ListToolsResult, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate, ResourcesCapability,
    ServerCapabilities, Tool, ToolAnnotations, ToolsCapability,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::ServerHandler;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tofu_memory::project_memory::{
    render_memory_card_markdown, render_rules_markdown, render_state_markdown, ActorClass,
    CreateMemoryRequest, MemoryKind, ProjectMemoryItem, ProjectMemoryStore, ReviewState,
    TrustClass, Visibility,
};
use tofu_search_native::http_fetch::{RuntimeConfig, SearchRuntime};
use tokio::sync::mpsc;

const MCP_SERVER_NAME: &str = "tofu-mcp";
const MCP_SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_HEADER: &str = "mcp-protocol-version";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum McpDomain {
    Memory,
    Knowledge,
    Research,
    Office,
    Search,
    Conv,
}

impl McpDomain {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Knowledge => "knowledge",
            Self::Research => "research",
            Self::Office => "office",
            Self::Search => "search",
            Self::Conv => "conv",
        }
    }

    pub fn required_mcp_scope(self) -> &'static str {
        match self {
            Self::Memory => "mcp:memory",
            Self::Knowledge => "mcp:knowledge",
            Self::Research => "mcp:research",
            Self::Office => "mcp:office",
            Self::Search => "mcp:search",
            Self::Conv => "mcp:conv",
        }
    }

    pub fn alias_scopes(self) -> &'static [&'static str] {
        match self {
            Self::Memory => &["agents:memory"],
            Self::Knowledge => &[],
            Self::Research => &["agents:paper"],
            Self::Office => &["conversations"],
            Self::Search => &["agents:search"],
            Self::Conv => &["conversations"],
        }
    }

    pub fn parse_profile_list(raw: Option<&str>) -> BTreeSet<Self> {
        let mut set = BTreeSet::new();
        let text = raw.unwrap_or("all").trim();
        if text.is_empty() {
            return Self::all();
        }
        for part in text.split(',') {
            match part.trim().to_ascii_lowercase().as_str() {
                "all" | "*" => return Self::all(),
                "memory" => {
                    set.insert(Self::Memory);
                }
                "knowledge" => {
                    set.insert(Self::Knowledge);
                }
                "research" | "paper" => {
                    set.insert(Self::Research);
                }
                "office" => {
                    set.insert(Self::Office);
                }
                "search" => {
                    set.insert(Self::Search);
                }
                "conv" | "conversations" => {
                    set.insert(Self::Conv);
                }
                _ => {}
            }
        }
        if set.is_empty() {
            Self::all()
        } else {
            set
        }
    }

    pub fn all() -> BTreeSet<Self> {
        BTreeSet::from([
            Self::Memory,
            Self::Knowledge,
            Self::Research,
            Self::Office,
            Self::Search,
            Self::Conv,
        ])
    }
}

#[derive(Clone, Debug)]
struct SessionRecord {
    owner_user_id: i64,
    domains: BTreeSet<McpDomain>,
    _created_at: f64,
}

#[derive(Default)]
pub(crate) struct McpServerState {
    sessions: Mutex<HashMap<String, SessionRecord>>,
    search_runtime: OnceLock<Result<Arc<SearchRuntime>, String>>,
}

impl McpServerState {
    fn create_session(&self, owner_user_id: i64, domains: BTreeSet<McpDomain>) -> String {
        let id = format!(
            "mcp_{}",
            random_hex(16).unwrap_or_else(|_| format!("{}", now_seconds() as u64))
        );
        let mut map = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.insert(
            id.clone(),
            SessionRecord {
                owner_user_id,
                domains,
                _created_at: now_seconds(),
            },
        );
        id
    }

    fn get_session(&self, id: &str, owner_user_id: i64) -> Option<SessionRecord> {
        let map = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.get(id)
            .filter(|rec| rec.owner_user_id == owner_user_id)
            .cloned()
    }

    fn delete_session(&self, id: &str, owner_user_id: i64) -> bool {
        let mut map = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = map
            .get(id)
            .is_some_and(|rec| rec.owner_user_id == owner_user_id);
        if matches {
            map.remove(id);
            true
        } else {
            false
        }
    }

    fn search_runtime(&self) -> Result<Arc<SearchRuntime>, String> {
        self.search_runtime
            .get_or_init(|| {
                crate::ensure_tls_crypto_provider();
                SearchRuntime::new(RuntimeConfig::from_env()).map(Arc::new)
            })
            .clone()
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    path == "/mcp" && matches!(method, &Method::POST | &Method::DELETE)
}

fn principal_has_domain_restriction(ctx: &AuthContext) -> bool {
    if ctx.via_open_mode || ctx.has_scope(crate::auth::ADMIN_SCOPE) {
        return false;
    }
    ctx.scopes.iter().any(|s| {
        matches!(
            s.as_str(),
            "mcp:memory"
                | "mcp:knowledge"
                | "mcp:research"
                | "mcp:office"
                | "mcp:search"
                | "mcp:conv"
        )
    })
}

pub fn principal_allows_domain(ctx: &AuthContext, domain: McpDomain) -> bool {
    if ctx.via_open_mode || ctx.has_scope(crate::auth::ADMIN_SCOPE) {
        return true;
    }
    if ctx.has_scope(domain.required_mcp_scope()) {
        return true;
    }
    if domain
        .alias_scopes()
        .iter()
        .any(|scope| ctx.has_scope(scope))
    {
        return true;
    }
    !principal_has_domain_restriction(ctx) && ctx.has_scope("mcp:serve")
}

fn tool_domain(name: &str) -> Option<McpDomain> {
    match name {
        "memory_search" | "memory_get" | "memory_state" | "memory_propose" => {
            Some(McpDomain::Memory)
        }
        "knowledge_search" | "knowledge_list" | "knowledge_get_document" => {
            Some(McpDomain::Knowledge)
        }
        "paper_library_list" | "paper_search_arxiv" | "research_list" | "research_get_record" => {
            Some(McpDomain::Research)
        }
        "conv_snapshot" | "conv_tail" | "conv_create" | "conv_intervene" | "conv_watches" => {
            Some(McpDomain::Conv)
        }
        "office_board" | "office_payroll" | "office_goals" => Some(McpDomain::Office),
        "web_search" | "fetch_page" | "web_fetch" | "search_vertical" | "verify_citations" => {
            Some(McpDomain::Search)
        }
        _ => None,
    }
}

fn resource_domain(uri: &str) -> Option<McpDomain> {
    if uri.starts_with("tofu://memory/") || uri.starts_with("memory://") {
        Some(McpDomain::Memory)
    } else if uri.starts_with("tofu://knowledge/") {
        Some(McpDomain::Knowledge)
    } else if uri.starts_with("tofu://research/") || uri.starts_with("tofu://paper/") {
        Some(McpDomain::Research)
    } else if uri.starts_with("tofu://conv/") {
        Some(McpDomain::Conv)
    } else if uri.starts_with("tofu://office/") {
        Some(McpDomain::Office)
    } else if uri == "health://status" || uri.starts_with("tofu://search/") {
        Some(McpDomain::Search)
    } else {
        None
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

pub fn server_initialize_result() -> InitializeResult {
    let mut capabilities = ServerCapabilities::default();
    capabilities.tools = Some(ToolsCapability::default());
    capabilities.resources = Some(ResourcesCapability::default());
    InitializeResult::new(capabilities)
        .with_server_info(Implementation::new(MCP_SERVER_NAME, MCP_SERVER_VERSION))
        .with_instructions(
            "Unified ToFu MCP server exposing Memory, Knowledge Studio, Paper/Research Pipeline, Conv-Supervision 5 primitives, Office Board, and Pure-Rust Search.",
        )
}

pub fn catalog_tools_for(
    domains: &BTreeSet<McpDomain>,
    principal: Option<&AuthContext>,
) -> Vec<Tool> {
    let allowed = |domain: McpDomain| -> bool {
        domains.contains(&domain)
            && principal.is_none_or(|ctx| principal_allows_domain(ctx, domain))
    };
    let mut tools = Vec::new();
    if allowed(McpDomain::Memory) {
        tools.push(make_tool(
            "memory_search",
            "Search ToFu Owner Memory and Project Memory (.tofu/memory) by query.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "scope": { "type": "string", "enum": ["all", "owner", "project"], "default": "all" },
                    "kind": { "type": "string", "enum": ["decision", "lesson", "context", "digest"] },
                    "project_path": { "type": "string", "description": "Optional repository root for project memory" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 10 }
                },
                "required": ["query"]
            }),
            true,
            false,
        ));
        tools.push(make_tool(
            "memory_get",
            "Retrieve a specific Owner Memory or Project Memory item by ID.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Memory item identifier" },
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
            "Read current Owner Context profile and Project Memory state/rules.",
            json!({
                "type": "object",
                "properties": {
                    "project_path": { "type": "string" }
                }
            }),
            true,
            false,
        ));
        tools.push(make_tool(
            "memory_propose",
            "Propose a new Project Memory item (pending owner review) or save an Owner Memory note.",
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
    if allowed(McpDomain::Knowledge) {
        tools.push(make_tool(
            "knowledge_search",
            "Search Knowledge Studio indexed documents with hybrid/BM25 ranking.",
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
            "Read the extracted content of a Knowledge Studio document by document_id.",
            json!({
                "type": "object",
                "properties": {
                    "document_id": { "type": "string" }
                },
                "required": ["document_id"]
            }),
            true,
            false,
        ));
    }
    if allowed(McpDomain::Research) {
        tools.push(make_tool(
            "paper_library_list",
            "List papers stored in the user's Paper Library.",
            json!({
                "type": "object",
                "properties": {
                    "folder_id": { "type": "string" }
                }
            }),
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
            "Fetch detailed state of a Research Foundry record/task by task_id.",
            json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" }
                },
                "required": ["task_id"]
            }),
            true,
            false,
        ));
    }
    if allowed(McpDomain::Conv) {
        tools.push(make_tool(
            "conv_snapshot",
            "Conv-Supervision Primitive 1: inspect live status, attention queue, and metadata across conversations.",
            json!({
                "type": "object",
                "properties": {
                    "status": { "type": "string", "description": "Optional status filter (running, waiting_human, idle, failed)" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                }
            }),
            true,
            false,
        ));
        tools.push(make_tool(
            "conv_tail",
            "Conv-Supervision Primitive 2: read bounded recent messages, tool rounds, and pending guidance of a conversation.",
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
            "Conv-Supervision Primitive 3: create and optionally launch a new ToFu conversation.",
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
            "Conv-Supervision Primitive 4: intervene in a conversation (follow_up, steer, answer, resume, stop).",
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
    if allowed(McpDomain::Office) {
        tools.push(make_tool(
            "office_board",
            "Read the live ToFu Office board projection (active work, reports, decisions, boards, alarms).",
            json!({ "type": "object", "properties": {} }),
            true,
            false,
        ));
        tools.push(make_tool(
            "office_payroll",
            "Read Office payroll and resource usage ledger.",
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
    if allowed(McpDomain::Search) {
        tools.push(make_tool(
            "web_search",
            "Pure-Rust multi-engine web search with optional page fetching and content extraction.",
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
            "Fetch a web page via pure-Rust HTTP client and extract readable Markdown content.",
            fetch_schema.clone(),
            true,
            true,
        ));
        tools.push(make_tool(
            "web_fetch",
            "Alias for fetch_page: fetch a URL and extract readable content.",
            fetch_schema,
            true,
            true,
        ));
        tools.push(make_tool(
            "search_vertical",
            "Search a specialized vertical domain (academic, code, news, reference, finance, security, network, travel, or auto).",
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
            "Verify academic citations or BibTeX entries against scholarly registries.",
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
    tools
}

pub fn catalog_resources_for(
    domains: &BTreeSet<McpDomain>,
    principal: Option<&AuthContext>,
) -> Vec<Resource> {
    let allowed = |domain: McpDomain| -> bool {
        domains.contains(&domain)
            && principal.is_none_or(|ctx| principal_allows_domain(ctx, domain))
    };
    let mut resources = Vec::new();
    if allowed(McpDomain::Memory) {
        resources.push(
            Resource::new("tofu://memory/owner", "owner-memory")
                .with_description("Owner profile, preferences, and active owner memory summary")
                .with_mime_type("application/json"),
        );
        resources.push(
            Resource::new("memory://state", "project-memory-state")
                .with_description("Project Memory living state (STATE.md)")
                .with_mime_type("text/markdown"),
        );
        resources.push(
            Resource::new("memory://rules", "project-memory-rules")
                .with_description("Project Memory invariant rules (RULES.md)")
                .with_mime_type("text/markdown"),
        );
        resources.push(
            Resource::new("memory://index", "project-memory-index")
                .with_description("Project Memory searchable index (INDEX.md)")
                .with_mime_type("text/markdown"),
        );
    }
    if allowed(McpDomain::Knowledge) {
        resources.push(
            Resource::new("tofu://knowledge/documents", "knowledge-documents")
                .with_description("Knowledge Studio document catalog and index status")
                .with_mime_type("application/json"),
        );
    }
    if allowed(McpDomain::Research) {
        resources.push(
            Resource::new("tofu://research/records", "research-records")
                .with_description("Research Foundry active and historical records")
                .with_mime_type("application/json"),
        );
        resources.push(
            Resource::new("tofu://paper/library", "paper-library")
                .with_description("Paper Library inventory")
                .with_mime_type("application/json"),
        );
    }
    if allowed(McpDomain::Conv) {
        resources.push(
            Resource::new("tofu://conv/snapshot", "conv-snapshot")
                .with_description("Live Conv-Supervision snapshot across conversations")
                .with_mime_type("application/json"),
        );
    }
    if allowed(McpDomain::Office) {
        resources.push(
            Resource::new("tofu://office/board", "office-board")
                .with_description("Live Office board facts and reports")
                .with_mime_type("application/json"),
        );
    }
    if allowed(McpDomain::Search) {
        resources.push(
            Resource::new("health://status", "search-health")
                .with_description("Pure-Rust search runtime health, cache, and vertical domains")
                .with_mime_type("application/json"),
        );
    }
    resources
}

pub fn catalog_resource_templates_for(
    domains: &BTreeSet<McpDomain>,
    principal: Option<&AuthContext>,
) -> Vec<ResourceTemplate> {
    let mut templates = Vec::new();
    if domains.contains(&McpDomain::Memory)
        && principal.is_none_or(|ctx| principal_allows_domain(ctx, McpDomain::Memory))
    {
        templates.push(
            ResourceTemplate::new("memory://item/{id}", "project-memory-item")
                .with_description("Read a specific Project Memory item by ID")
                .with_mime_type("text/markdown"),
        );
    }
    templates
}

struct McpExecCtx<'a> {
    routes: &'a NativeRoutes,
    principal: &'a AuthContext,
    domains: &'a BTreeSet<McpDomain>,
    request_id: &'a str,
}

impl<'a> McpExecCtx<'a> {
    async fn execute_tool(
        &self,
        name: &str,
        args: &JsonObject,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(domain) = tool_domain(name) else {
            return Err(ErrorData::invalid_params(
                format!("Unknown tool: {name}"),
                None,
            ));
        };
        if !self.domains.contains(&domain) {
            return Err(ErrorData::invalid_params(
                format!(
                    "Tool '{name}' is not enabled in the active MCP profile (requires profile '{}')",
                    domain.as_str()
                ),
                None,
            ));
        }
        if !principal_allows_domain(self.principal, domain) {
            return Err(ErrorData::new(
                ErrorCode(-32003),
                format!(
                    "Forbidden: missing required scope '{}' for tool '{name}'",
                    domain.required_mcp_scope()
                ),
                Some(json!({ "missing_scope": domain.required_mcp_scope() })),
            ));
        }

        let value = match domain {
            McpDomain::Search => return self.call_search_tool(name, args).await,
            McpDomain::Memory => self.call_memory_tool(name, args).await?,
            McpDomain::Knowledge => self.call_knowledge_tool(name, args).await?,
            McpDomain::Research => self.call_research_tool(name, args).await?,
            McpDomain::Conv => self.call_conv_tool(name, args).await?,
            McpDomain::Office => self.call_office_tool(name, args).await?,
        };
        let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
        result.structured_content = Some(value);
        Ok(result)
    }

    async fn execute_read_resource(&self, uri: &str) -> Result<ReadResourceResult, ErrorData> {
        let Some(domain) = resource_domain(uri) else {
            return Err(ErrorData::resource_not_found(
                format!("Unknown resource URI: {uri}"),
                None,
            ));
        };
        if !self.domains.contains(&domain) {
            return Err(ErrorData::resource_not_found(
                format!("Resource '{uri}' is outside the active MCP profile"),
                None,
            ));
        }
        if !principal_allows_domain(self.principal, domain) {
            return Err(ErrorData::new(
                ErrorCode(-32003),
                format!(
                    "Forbidden: missing required scope '{}' for resource '{uri}'",
                    domain.required_mcp_scope()
                ),
                Some(json!({ "missing_scope": domain.required_mcp_scope() })),
            ));
        }

        let (mime, text) = match uri {
            "tofu://memory/owner" => {
                let owner = self
                    .internal_json(Method::GET, "/api/v4/owner-memory", None, None)
                    .await?;
                let ctx = self
                    .internal_json(Method::GET, "/api/v4/context", None, None)
                    .await
                    .unwrap_or(Value::Null);
                (
                    "application/json",
                    serde_json::to_string_pretty(&json!({
                        "owner_memory": owner,
                        "context": ctx,
                    }))
                    .unwrap_or_default(),
                )
            }
            "memory://state" | "tofu://memory/project/state" => {
                let store = self.project_store(None);
                let state = store
                    .read_state()
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
                ("text/markdown", render_state_markdown(&state))
            }
            "memory://rules" | "tofu://memory/project/rules" => {
                let store = self.project_store(None);
                let rules = store
                    .read_rules()
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
                ("text/markdown", render_rules_markdown(&rules))
            }
            "memory://index" | "tofu://memory/project/index" => {
                let store = self.project_store(None);
                (
                    "text/markdown",
                    store.read_index_markdown().unwrap_or_default(),
                )
            }
            other if other.starts_with("memory://item/") => {
                let id = other.trim_start_matches("memory://item/");
                let store = self.project_store(None);
                let item = store
                    .get_item(id)
                    .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
                    .ok_or_else(|| {
                        ErrorData::resource_not_found(
                            format!("Project memory item not found: {id}"),
                            None,
                        )
                    })?;
                ("text/markdown", render_memory_card_markdown(&item))
            }
            "tofu://knowledge/documents" => {
                let val = self
                    .internal_json(Method::GET, "/api/v4/knowledge", None, None)
                    .await?;
                (
                    "application/json",
                    serde_json::to_string_pretty(&val).unwrap_or_default(),
                )
            }
            "tofu://research/records" => {
                let val = self
                    .internal_json(Method::GET, "/api/v4/research/records", None, None)
                    .await?;
                (
                    "application/json",
                    serde_json::to_string_pretty(&val).unwrap_or_default(),
                )
            }
            "tofu://paper/library" => {
                let val = self
                    .internal_json(Method::GET, "/api/v4/paper/library", None, None)
                    .await?;
                (
                    "application/json",
                    serde_json::to_string_pretty(&val).unwrap_or_default(),
                )
            }
            "tofu://conv/snapshot" => {
                let val = self
                    .internal_json(Method::GET, "/api/v4/conversations/snapshot", None, None)
                    .await?;
                (
                    "application/json",
                    serde_json::to_string_pretty(&val).unwrap_or_default(),
                )
            }
            "tofu://office/board" => {
                let val = self
                    .internal_json(Method::GET, "/api/v4/router/office", None, None)
                    .await?;
                (
                    "application/json",
                    serde_json::to_string_pretty(&val).unwrap_or_default(),
                )
            }
            "health://status" | "tofu://search/health" => {
                let runtime = self
                    .routes
                    .mcp_server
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
                    .map(str::to_owned)
                    .unwrap_or_else(|| "{}".to_owned());
                ("application/json", text)
            }
            _ => {
                return Err(ErrorData::resource_not_found(
                    format!("Unknown resource URI: {uri}"),
                    None,
                ));
            }
        };

        Ok(ReadResourceResult::new(vec![ResourceContents::text(
            text, uri,
        )
        .with_mime_type(mime)]))
    }

    fn project_store(&self, explicit_path: Option<&str>) -> ProjectMemoryStore {
        let root = explicit_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.routes.project_root());
        ProjectMemoryStore::new(&root)
    }

    async fn internal_json(
        &self,
        method: Method,
        path: &str,
        query: Option<&str>,
        body: Option<Value>,
    ) -> Result<Value, ErrorData> {
        let mut headers = HeaderMap::new();
        let bytes = if let Some(val) = body {
            headers.insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            Bytes::from(serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec()))
        } else {
            Bytes::new()
        };
        let Some(resp) = Box::pin(self.routes.handle_with_peer(
            &method,
            path,
            query,
            &headers,
            bytes,
            None,
            Some(self.principal),
            self.request_id,
        ))
        .await
        else {
            return Err(ErrorData::internal_error(
                format!("Internal route unavailable: {method} {path}"),
                None,
            ));
        };
        let status = resp.status();
        let collected = resp
            .into_body()
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        let parsed: Value = serde_json::from_slice(&collected)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&collected) }));
        if !status.is_success() {
            let detail = parsed
                .get("detail")
                .or_else(|| parsed.get("error").and_then(|e| e.get("message")))
                .and_then(Value::as_str)
                .unwrap_or("Backend route returned an error");
            return Err(ErrorData::internal_error(
                format!("HTTP {}: {detail}", status.as_u16()),
                Some(parsed),
            ));
        }
        Ok(parsed.get("data").cloned().unwrap_or(parsed))
    }

    async fn call_memory_tool(&self, name: &str, args: &JsonObject) -> Result<Value, ErrorData> {
        let project_path = args.get("project_path").and_then(Value::as_str);
        match name {
            "memory_search" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorData::invalid_params("query is required", None))?;
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("all");
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(10)
                    .clamp(1, 100) as usize;
                let mut out = Map::new();
                if matches!(scope, "all" | "owner") {
                    let q = format!("q={}&limit={limit}", percent_encode_component(query));
                    let owner = self
                        .internal_json(Method::GET, "/api/v4/owner-memory", Some(&q), None)
                        .await
                        .unwrap_or_else(|_| json!({ "items": [] }));
                    out.insert("owner".into(), owner);
                }
                if matches!(scope, "all" | "project") {
                    let store = self.project_store(project_path);
                    let kind_filter = args
                        .get("kind")
                        .and_then(Value::as_str)
                        .and_then(MemoryKind::parse);
                    let hits = search_project_memory(&store, query, kind_filter, limit)
                        .map_err(|e| ErrorData::internal_error(e, None))?;
                    out.insert("project".into(), Value::Array(hits));
                }
                Ok(Value::Object(out))
            }
            "memory_get" => {
                let id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorData::invalid_params("id is required", None))?;
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("auto");
                if matches!(scope, "auto" | "project") {
                    let store = self.project_store(project_path);
                    if let Ok(Some(item)) = store.get_item(id) {
                        let stale = store.check_item_staleness(&item);
                        return Ok(json!({
                            "scope": "project",
                            "item": item,
                            "stale_anchors": stale,
                        }));
                    }
                    if scope == "project" {
                        return Err(ErrorData::invalid_params(
                            format!("Project memory item not found: {id}"),
                            None,
                        ));
                    }
                }
                let encoded = percent_encode_component(id);
                let path = ["/api/v4/owner-memory/", encoded.as_str()].concat();
                let item = self.internal_json(Method::GET, &path, None, None).await?;
                Ok(json!({ "scope": "owner", "item": item }))
            }
            "memory_state" => {
                let owner = self
                    .internal_json(Method::GET, "/api/v4/context", None, None)
                    .await
                    .unwrap_or(Value::Null);
                let store = self.project_store(project_path);
                let state_md = store
                    .read_state()
                    .map(|s| render_state_markdown(&s))
                    .unwrap_or_default();
                let rules_md = store
                    .read_rules()
                    .map(|r| render_rules_markdown(&r))
                    .unwrap_or_default();
                Ok(json!({
                    "owner_context": owner,
                    "project_memory": {
                        "state_md": state_md,
                        "rules_md": rules_md,
                    }
                }))
            }
            "memory_propose" => {
                let body = args
                    .get("body")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorData::invalid_params("body is required", None))?;
                let scope = args
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("project");
                if scope == "owner" {
                    let title = args
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("MCP Memory");
                    let created = self
                        .internal_json(
                            Method::POST,
                            "/api/v4/memory",
                            None,
                            Some(json!({
                                "title": title,
                                "content": body,
                            })),
                        )
                        .await?;
                    return Ok(json!({ "scope": "owner", "result": created }));
                }
                let store = self.project_store(project_path);
                let kind = args
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(MemoryKind::parse)
                    .unwrap_or(MemoryKind::Lesson);
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Proposed memory")
                    .to_owned();
                let tags = args
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let related_paths = args
                    .get("related_paths")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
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
                        body: body.to_owned(),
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
                Ok(json!({
                    "scope": "project",
                    "id": item.id,
                    "review_state": item.review_state,
                    "path": format!(".tofu/memory/{}", item.relative_file_path()),
                }))
            }
            _ => Err(ErrorData::invalid_params(
                format!("Unknown memory tool: {name}"),
                None,
            )),
        }
    }

    async fn call_knowledge_tool(&self, name: &str, args: &JsonObject) -> Result<Value, ErrorData> {
        match name {
            "knowledge_search" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorData::invalid_params("query is required", None))?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8);
                self.internal_json(
                    Method::POST,
                    "/api/v4/knowledge/search",
                    None,
                    Some(json!({ "query": query, "limit": limit })),
                )
                .await
            }
            "knowledge_list" => {
                self.internal_json(Method::GET, "/api/v4/knowledge", None, None)
                    .await
            }
            "knowledge_get_document" => {
                let doc_id = args
                    .get("document_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorData::invalid_params("document_id is required", None))?;
                let encoded = percent_encode_component(doc_id);
                let path = ["/api/v4/knowledge/documents/", encoded.as_str(), "/content"].concat();
                self.internal_json(Method::GET, &path, None, None).await
            }
            _ => Err(ErrorData::invalid_params(
                format!("Unknown knowledge tool: {name}"),
                None,
            )),
        }
    }

    async fn call_research_tool(&self, name: &str, args: &JsonObject) -> Result<Value, ErrorData> {
        match name {
            "paper_library_list" => {
                let q = args
                    .get("folder_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|f| format!("folder_id={}", percent_encode_component(f)));
                self.internal_json(Method::GET, "/api/v4/paper/library", q.as_deref(), None)
                    .await
            }
            "paper_search_arxiv" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorData::invalid_params("query is required", None))?;
                let max_results = args
                    .get("max_results")
                    .and_then(Value::as_u64)
                    .unwrap_or(10);
                self.internal_json(
                    Method::POST,
                    "/api/v4/paper/search-arxiv",
                    None,
                    Some(json!({ "query": query, "max_results": max_results })),
                )
                .await
            }
            "research_list" => {
                self.internal_json(Method::GET, "/api/v4/research/list", None, None)
                    .await
            }
            "research_get_record" => {
                let task_id = args
                    .get("task_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorData::invalid_params("task_id is required", None))?;
                let encoded = percent_encode_component(task_id);
                let path = ["/api/v4/research/records/", encoded.as_str()].concat();
                self.internal_json(Method::GET, &path, None, None).await
            }
            _ => Err(ErrorData::invalid_params(
                format!("Unknown research tool: {name}"),
                None,
            )),
        }
    }

    async fn call_conv_tool(&self, name: &str, args: &JsonObject) -> Result<Value, ErrorData> {
        match name {
            "conv_snapshot" => {
                let mut params = Vec::new();
                if let Some(status) = args.get("status").and_then(Value::as_str) {
                    if !status.trim().is_empty() {
                        params.push(format!(
                            "status={}",
                            percent_encode_component(status.trim())
                        ));
                    }
                }
                if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
                    params.push(format!("limit={limit}"));
                }
                let q = (!params.is_empty()).then(|| params.join("&"));
                self.internal_json(
                    Method::GET,
                    "/api/v4/conversations/snapshot",
                    q.as_deref(),
                    None,
                )
                .await
            }
            "conv_tail" => {
                let conv_id = args
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorData::invalid_params("conv_id is required", None))?;
                let q = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|l| format!("limit={l}"));
                let encoded = percent_encode_component(conv_id);
                let path = ["/api/v4/conversations/", encoded.as_str(), "/tail"].concat();
                self.internal_json(Method::GET, &path, q.as_deref(), None)
                    .await
            }
            "conv_create" => {
                self.internal_json(
                    Method::POST,
                    "/api/v4/conversations",
                    None,
                    Some(Value::Object(args.clone())),
                )
                .await
            }
            "conv_intervene" => {
                let conv_id = args
                    .get("conv_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorData::invalid_params("conv_id is required", None))?;
                let mut body = args.clone();
                body.remove("conv_id");
                let encoded = percent_encode_component(conv_id);
                let path = ["/api/v4/conversations/", encoded.as_str(), "/intervene"].concat();
                self.internal_json(Method::POST, &path, None, Some(Value::Object(body)))
                    .await
            }
            "conv_watches" => {
                let op = args.get("op").and_then(Value::as_str).unwrap_or("list");
                match op {
                    "list" => {
                        self.internal_json(Method::GET, "/api/v4/conversations/watches", None, None)
                            .await
                    }
                    "create" => {
                        let mut body = args.clone();
                        body.remove("op");
                        self.internal_json(
                            Method::POST,
                            "/api/v4/conversations/watches",
                            None,
                            Some(Value::Object(body)),
                        )
                        .await
                    }
                    "delete" => {
                        let watch_id = args
                            .get("watch_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                ErrorData::invalid_params("watch_id is required for delete", None)
                            })?;
                        let encoded = percent_encode_component(watch_id);
                        let path = ["/api/v4/conversations/watches/", encoded.as_str()].concat();
                        self.internal_json(Method::DELETE, &path, None, None).await
                    }
                    other => Err(ErrorData::invalid_params(
                        format!("Invalid conv_watches op: {other}"),
                        None,
                    )),
                }
            }
            _ => Err(ErrorData::invalid_params(
                format!("Unknown conv tool: {name}"),
                None,
            )),
        }
    }

    async fn call_office_tool(&self, name: &str, _args: &JsonObject) -> Result<Value, ErrorData> {
        match name {
            "office_board" => {
                self.internal_json(Method::GET, "/api/v4/router/office", None, None)
                    .await
            }
            "office_payroll" => {
                self.internal_json(Method::GET, "/api/v4/router/office/payroll", None, None)
                    .await
            }
            "office_goals" => {
                self.internal_json(Method::GET, "/api/v4/myday/goals", None, None)
                    .await
            }
            _ => Err(ErrorData::invalid_params(
                format!("Unknown office tool: {name}"),
                None,
            )),
        }
    }

    async fn call_search_tool(
        &self,
        name: &str,
        args: &JsonObject,
    ) -> Result<CallToolResult, ErrorData> {
        let runtime = self
            .routes
            .mcp_server
            .search_runtime()
            .map_err(|e| ErrorData::internal_error(e, None))?;
        let reply = tofu_search_native::mcp_server::handle_rpc_request(
            &runtime,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": name,
                    "arguments": Value::Object(args.clone()),
                }
            }),
        )
        .await
        .ok_or_else(|| ErrorData::internal_error("Search MCP returned no reply", None))?;
        if let Some(err) = reply.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Search MCP tool error");
            return Err(ErrorData::internal_error(msg.to_owned(), Some(err.clone())));
        }
        let result = &reply["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let is_err = result["isError"].as_bool().unwrap_or(false);
        if is_err {
            Ok(CallToolResult::error(vec![ContentBlock::text(text)]))
        } else {
            Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
        }
    }
}

fn search_project_memory(
    store: &ProjectMemoryStore,
    query: &str,
    kind_filter: Option<MemoryKind>,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let items = store.list_items(false).map_err(|e| e.to_string())?;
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
    Ok(scored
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
        .collect())
}

/// `rmcp::ServerHandler` implementation backed by `Arc<NativeRoutes>` and one
/// authenticated `AuthContext`.
pub struct ToFuHttpMcpHandler {
    routes: Arc<NativeRoutes>,
    principal: AuthContext,
    domains: BTreeSet<McpDomain>,
    request_id: String,
}

impl ToFuHttpMcpHandler {
    pub fn new(
        routes: Arc<NativeRoutes>,
        principal: AuthContext,
        domains: BTreeSet<McpDomain>,
        request_id: String,
    ) -> Self {
        Self {
            routes,
            principal,
            domains,
            request_id,
        }
    }

    fn exec_ctx(&self) -> McpExecCtx<'_> {
        McpExecCtx {
            routes: &self.routes,
            principal: &self.principal,
            domains: &self.domains,
            request_id: &self.request_id,
        }
    }
}

impl ServerHandler for ToFuHttpMcpHandler {
    fn get_info(&self) -> InitializeResult {
        server_initialize_result()
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(catalog_tools_for(
            &self.domains,
            Some(&self.principal),
        )))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        self.exec_ctx()
            .execute_tool(request.name.as_ref(), &args)
            .await
            .map(CallToolResponse::from)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(catalog_resources_for(
            &self.domains,
            Some(&self.principal),
        )))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        Ok(ListResourceTemplatesResult::with_all_items(
            catalog_resource_templates_for(&self.domains, Some(&self.principal)),
        ))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        self.exec_ctx()
            .execute_read_resource(&request.uri)
            .await
            .map(ReadResourceResponse::from)
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_err(id: Value, err: &ErrorData) -> Value {
    let mut e = Map::new();
    e.insert("code".into(), json!(err.code.0));
    e.insert("message".into(), Value::String(err.message.to_string()));
    if let Some(data) = &err.data {
        e.insert("data".into(), data.clone());
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": Value::Object(e),
    })
}

fn mcp_http_response(
    status: StatusCode,
    content_type: &str,
    body: Vec<u8>,
    session_id: Option<&str>,
) -> Response<BoxBody> {
    let mut builder = Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, content_type)
        .header(http::header::CACHE_CONTROL, "no-store")
        .header(PROTOCOL_HEADER, MCP_PROTOCOL_VERSION);
    if let Some(sid) = session_id {
        if let Ok(val) = HeaderValue::from_str(sid) {
            builder = builder.header(SESSION_HEADER, val);
        }
    }
    builder
        .body(BoxBody::new(
            Full::new(Bytes::from(body)).map_err(|never| match never {}),
        ))
        .expect("valid MCP HTTP response")
}

async fn handle_one_rpc(
    ctx: &McpExecCtx<'_>,
    owner_user_id: i64,
    req: &Value,
    issued_session: &mut Option<String>,
) -> Option<Value> {
    let Some(obj) = req.as_object() else {
        return Some(jsonrpc_err(
            Value::Null,
            &ErrorData::invalid_request("JSON-RPC message must be an object", None),
        ));
    };
    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return id.map(|id| {
            jsonrpc_err(
                id,
                &ErrorData::invalid_request("Missing JSON-RPC method", None),
            )
        });
    };
    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let sid = ctx
                .routes
                .mcp_server
                .create_session(owner_user_id, ctx.domains.clone());
            *issued_session = Some(sid);
            let mut init_val =
                serde_json::to_value(server_initialize_result()).unwrap_or_else(|_| json!({}));
            if let Some(m) = init_val.as_object_mut() {
                m.insert(
                    "protocolVersion".into(),
                    Value::String(MCP_PROTOCOL_VERSION.to_owned()),
                );
            }
            Some(jsonrpc_ok(id, init_val))
        }
        "ping" => Some(jsonrpc_ok(id, json!({}))),
        "tools/list" => {
            let result = ListToolsResult::with_all_items(catalog_tools_for(
                ctx.domains,
                Some(ctx.principal),
            ));
            let val = serde_json::to_value(result).unwrap_or_else(|_| json!({ "tools": [] }));
            Some(jsonrpc_ok(id, val))
        }
        "tools/call" => {
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return Some(jsonrpc_err(
                    id,
                    &ErrorData::invalid_params("tools/call requires params.name", None),
                ));
            };
            let args = params
                .get("arguments")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            match ctx.execute_tool(tool_name, &args).await {
                Ok(res) => {
                    let val = serde_json::to_value(res).unwrap_or_else(|_| json!({}));
                    Some(jsonrpc_ok(id, val))
                }
                Err(err) => Some(jsonrpc_err(id, &err)),
            }
        }
        "resources/list" => {
            let result = ListResourcesResult::with_all_items(catalog_resources_for(
                ctx.domains,
                Some(ctx.principal),
            ));
            let val = serde_json::to_value(result).unwrap_or_else(|_| json!({ "resources": [] }));
            Some(jsonrpc_ok(id, val))
        }
        "resources/templates/list" => {
            let result = ListResourceTemplatesResult::with_all_items(
                catalog_resource_templates_for(ctx.domains, Some(ctx.principal)),
            );
            let val =
                serde_json::to_value(result).unwrap_or_else(|_| json!({ "resourceTemplates": [] }));
            Some(jsonrpc_ok(id, val))
        }
        "resources/read" => {
            let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                return Some(jsonrpc_err(
                    id,
                    &ErrorData::invalid_params("resources/read requires params.uri", None),
                ));
            };
            match ctx.execute_read_resource(uri).await {
                Ok(res) => {
                    let val =
                        serde_json::to_value(res).unwrap_or_else(|_| json!({ "contents": [] }));
                    Some(jsonrpc_ok(id, val))
                }
                Err(err) => Some(jsonrpc_err(id, &err)),
            }
        }
        other => Some(jsonrpc_err(
            id,
            &ErrorData::new(
                ErrorCode(-32601),
                format!("Method not found: {other}"),
                None,
            ),
        )),
    }
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path != "/mcp" {
        return None;
    }
    let Some(ctx) = principal else {
        return Some(mcp_http_response(
            StatusCode::UNAUTHORIZED,
            "application/json",
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32001, "message": "Authentication required" }
            }))
            .unwrap_or_default(),
            None,
        ));
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return Some(mcp_http_response(
            StatusCode::UNAUTHORIZED,
            "application/json",
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32001, "message": "Authentication required" }
            }))
            .unwrap_or_default(),
            None,
        ));
    };
    if !ctx.has_scope("mcp:serve") {
        return Some(mcp_http_response(
            StatusCode::FORBIDDEN,
            "application/json",
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32003, "message": "Missing required scope: mcp:serve" }
            }))
            .unwrap_or_default(),
            None,
        ));
    }

    let req_session = headers
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match *method {
        Method::DELETE => {
            let Some(sid) = req_session else {
                return Some(mcp_http_response(
                    StatusCode::NOT_FOUND,
                    "application/json",
                    serde_json::to_vec(&json!({ "error": "Missing Mcp-Session-Id" }))
                        .unwrap_or_default(),
                    None,
                ));
            };
            if routes.mcp_server.delete_session(sid, owner_id) {
                Some(mcp_http_response(
                    StatusCode::NO_CONTENT,
                    "application/json",
                    Vec::new(),
                    None,
                ))
            } else {
                Some(mcp_http_response(
                    StatusCode::NOT_FOUND,
                    "application/json",
                    serde_json::to_vec(&json!({ "error": "Unknown MCP session" }))
                        .unwrap_or_default(),
                    None,
                ))
            }
        }
        Method::GET | Method::HEAD => {
            let accept = headers
                .get(http::header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !accept.to_ascii_lowercase().contains("text/event-stream") {
                return Some(mcp_http_response(
                    StatusCode::NOT_ACCEPTABLE,
                    "application/json",
                    serde_json::to_vec(&json!({
                        "error": "GET /mcp requires Accept: text/event-stream"
                    }))
                    .unwrap_or_default(),
                    req_session,
                ));
            }
            if let Some(sid) = req_session {
                if routes.mcp_server.get_session(sid, owner_id).is_none() {
                    return Some(mcp_http_response(
                        StatusCode::NOT_FOUND,
                        "application/json",
                        serde_json::to_vec(&json!({ "error": "Unknown MCP session" }))
                            .unwrap_or_default(),
                        None,
                    ));
                }
            }
            if *method == Method::HEAD {
                return Some(mcp_http_response(
                    StatusCode::OK,
                    "text/event-stream",
                    Vec::new(),
                    req_session,
                ));
            }
            let (tx, rx) = mpsc::channel::<Bytes>(16);
            let session_header_copy = req_session.map(str::to_owned);
            crate::spawn_task(async move {
                let _ = tx
                    .send(Bytes::from_static(b": tofu-mcp-stream-ready\n\n"))
                    .await;
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(15));
                ticker.tick().await;
                loop {
                    tokio::select! {
                        _ = tx.closed() => break,
                        _ = ticker.tick() => {
                            if tx.send(Bytes::from_static(b": keepalive\n\n")).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            let mut extra = vec![(
                http::header::HeaderName::from_static(PROTOCOL_HEADER),
                HeaderValue::from_static(MCP_PROTOCOL_VERSION),
            )];
            if let Some(ref sid) = session_header_copy {
                if let Ok(hv) = HeaderValue::from_str(sid) {
                    extra.push((http::header::HeaderName::from_static(SESSION_HEADER), hv));
                }
            }
            Some(sse_channel_response(rx, request_id, &extra))
        }
        Method::POST => {
            let parsed: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => {
                    return Some(mcp_http_response(
                        StatusCode::BAD_REQUEST,
                        "application/json",
                        serde_json::to_vec(&jsonrpc_err(
                            Value::Null,
                            &ErrorData::parse_error("Invalid JSON body", None),
                        ))
                        .unwrap_or_default(),
                        req_session,
                    ));
                }
            };
            let is_initialize = parsed
                .get("method")
                .and_then(Value::as_str)
                .is_some_and(|m| m == "initialize");
            let domains = if let Some(sid) = req_session {
                if is_initialize {
                    McpDomain::parse_profile_list(query_param(query, "profile").as_deref())
                } else if let Some(rec) = routes.mcp_server.get_session(sid, owner_id) {
                    rec.domains
                } else {
                    return Some(mcp_http_response(
                        StatusCode::NOT_FOUND,
                        "application/json",
                        serde_json::to_vec(&jsonrpc_err(
                            parsed.get("id").cloned().unwrap_or(Value::Null),
                            &ErrorData::invalid_request("Unknown or expired MCP session", None),
                        ))
                        .unwrap_or_default(),
                        None,
                    ));
                }
            } else {
                McpDomain::parse_profile_list(query_param(query, "profile").as_deref())
            };

            let exec = McpExecCtx {
                routes,
                principal: ctx,
                domains: &domains,
                request_id,
            };
            let mut issued_session = req_session.map(str::to_owned);
            let response_payload = match &parsed {
                Value::Array(batch) => {
                    if batch.is_empty() {
                        return Some(mcp_http_response(
                            StatusCode::BAD_REQUEST,
                            "application/json",
                            serde_json::to_vec(&jsonrpc_err(
                                Value::Null,
                                &ErrorData::invalid_request("Empty JSON-RPC batch", None),
                            ))
                            .unwrap_or_default(),
                            issued_session.as_deref(),
                        ));
                    }
                    let mut out = Vec::new();
                    for item in batch {
                        if let Some(reply) =
                            handle_one_rpc(&exec, owner_id, item, &mut issued_session).await
                        {
                            out.push(reply);
                        }
                    }
                    if out.is_empty() {
                        return Some(mcp_http_response(
                            StatusCode::ACCEPTED,
                            "application/json",
                            Vec::new(),
                            issued_session.as_deref(),
                        ));
                    }
                    Value::Array(out)
                }
                Value::Object(_) => {
                    let Some(reply) =
                        handle_one_rpc(&exec, owner_id, &parsed, &mut issued_session).await
                    else {
                        return Some(mcp_http_response(
                            StatusCode::ACCEPTED,
                            "application/json",
                            Vec::new(),
                            issued_session.as_deref(),
                        ));
                    };
                    reply
                }
                _ => {
                    return Some(mcp_http_response(
                        StatusCode::BAD_REQUEST,
                        "application/json",
                        serde_json::to_vec(&jsonrpc_err(
                            Value::Null,
                            &ErrorData::invalid_request(
                                "JSON-RPC payload must be object or array",
                                None,
                            ),
                        ))
                        .unwrap_or_default(),
                        issued_session.as_deref(),
                    ));
                }
            };

            let accept = headers
                .get(http::header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            let wants_sse_only =
                accept.contains("text/event-stream") && !accept.contains("application/json");
            if wants_sse_only {
                let wire = format!("event: message\ndata: {response_payload}\n\n");
                return Some(mcp_http_response(
                    StatusCode::OK,
                    "text/event-stream",
                    wire.into_bytes(),
                    issued_session.as_deref(),
                ));
            }
            Some(mcp_http_response(
                StatusCode::OK,
                "application/json",
                serde_json::to_vec(&response_payload).unwrap_or_default(),
                issued_session.as_deref(),
            ))
        }
        _ => Some(mcp_http_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "application/json",
            serde_json::to_vec(&json!({ "error": "Method not allowed" })).unwrap_or_default(),
            None,
        )),
    }
}
