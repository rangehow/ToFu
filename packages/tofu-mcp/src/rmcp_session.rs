//! The rmcp transport behind [`crate::bridge::Connector`]: stdio children in
//! their own session (process group) with the exact stdio environment, the
//! oracle's OOM priority and a bounded stderr tail; Streamable HTTP with the
//! templated credentials. Handshake budget: `MCP_CONNECT_TIMEOUT`, or
//! `MCP_COLD_INSTALL_TIMEOUT` when the stdio pre-flight (`vendor.rs`) finds an
//! outstanding npx rebuild or a vendored launch with no warm record; a vendored
//! bare command launches isolated through `vendor::vendored_launch_argv`.

use crate::bridge::{Connected, Connector, McpRoot, ServerEvent, Session};
use crate::callback::BindingCalls;
use crate::errors::{connect_error_message, stderr_tail_text, CallError, STDERR_TAIL_BYTES};
use crate::stdio_env::{build_stdio_environment, Env, EnvContext};
use crate::transport::{
    is_stdio, normalize_transport, resolve_headers, resolve_url, VaultResolver, SSE,
};
use async_trait::async_trait;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ElicitRequestParams, ElicitResult,
    ElicitationAction, ElicitationCapability, FormElicitationCapability, GetPromptRequestParams,
    PaginatedRequestParams, ProgressNotificationParam, ReadResourceRequestParams,
    ResourceUpdatedNotificationParam, SubscribeRequestParams, UnsubscribeRequestParams,
    UrlElicitationCapability,
};
use rmcp::service::{
    ClientLifecycleMode, ClientServiceExt, NotificationContext, RequestContext, RunningService,
    RxJsonRpcMessage, TxJsonRpcMessage,
};
use rmcp::transport::{TokioChildProcess, Transport};
use rmcp::{ErrorData as McpError, RoleClient};
use serde_json::{json, Map, Value};
use std::future::Future;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// `MCP_CONNECT_TIMEOUT`: a handshake that never completes is a crash, not a wait.
pub const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// `OOM_SCORE_ADJ_MAX`: Tofu-started work is the kernel's first OOM victim.
#[cfg(unix)]
const OOM_SCORE_ADJ_MAX: &[u8] = b"1000";

pub struct RmcpSession {
    service: tokio::sync::Mutex<Option<RunningService<RoleClient, ServerMessages>>>,
    peer: rmcp::Peer<RoleClient>,
    events: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<ServerEvent>>>,
    roots: Arc<RwLock<Vec<McpRoot>>>,
    tools_list_changed: bool,
}

/// The client handler: advertises 2025/2026 client capabilities (`roots` with
/// `listChanged: true`, and `elicitation` when a host callback is bound), serves
/// `roots/list` and `elicitation/create`, and forwards server notifications
/// (`tools/list_changed`, `resources/list_changed`, `resources/updated`,
/// `prompts/list_changed`, `notifications/progress`) to the bridge.
pub struct ServerMessages {
    server_name: String,
    sender: tokio::sync::mpsc::UnboundedSender<ServerEvent>,
    roots: Arc<RwLock<Vec<McpRoot>>>,
    binding: Arc<dyn BindingCalls>,
}

/// Validate a form-mode MCP elicitation JSON response against the requested
/// primitive-property JSON Schema (`requestedSchema`).
pub fn validate_elicitation_form_content(schema: &Value, content: &Value) -> Result<(), String> {
    let Some(obj) = content.as_object() else {
        return Err("elicitation accept content must be a JSON object".into());
    };
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
        for req in required.iter().filter_map(Value::as_str) {
            if !obj.get(req).is_some_and(|v| !v.is_null()) {
                return Err(format!("missing required elicitation field {req:?}"));
            }
        }
    }
    let properties = schema_obj.get("properties").and_then(Value::as_object);
    let forbid_additional = schema_obj.get("additionalProperties") == Some(&Value::Bool(false));
    for (key, val) in obj {
        let Some(prop) = properties.and_then(|props| props.get(key)) else {
            if forbid_additional {
                return Err(format!("unexpected elicitation field {key:?}"));
            }
            continue;
        };
        validate_elicitation_property(key, prop, val)?;
    }
    Ok(())
}

fn validate_elicitation_property(key: &str, prop: &Value, val: &Value) -> Result<(), String> {
    let prop_type = prop.get("type").and_then(Value::as_str);
    match prop_type {
        Some("string") => {
            let Some(s) = val.as_str() else {
                return Err(format!("field {key:?} must be a string"));
            };
            let len = s.chars().count() as u64;
            if let Some(min) = prop.get("minLength").and_then(Value::as_u64) {
                if len < min {
                    return Err(format!("field {key:?} must be at least {min} characters"));
                }
            }
            if let Some(max) = prop.get("maxLength").and_then(Value::as_u64) {
                if len > max {
                    return Err(format!("field {key:?} must be at most {max} characters"));
                }
            }
            if let Some(allowed) = prop.get("enum").and_then(Value::as_array) {
                if !allowed.iter().any(|entry| entry.as_str() == Some(s)) {
                    return Err(format!("field {key:?} value {s:?} is not in allowed enum"));
                }
            }
            if let Some(one_of) = prop.get("oneOf").and_then(Value::as_array) {
                if !one_of
                    .iter()
                    .any(|entry| entry.get("const").and_then(Value::as_str) == Some(s))
                {
                    return Err(format!(
                        "field {key:?} value {s:?} is not in allowed options"
                    ));
                }
            }
            if let Some(format) = prop.get("format").and_then(Value::as_str) {
                match format {
                    "email" if !s.contains('@') || s.starts_with('@') || s.ends_with('@') => {
                        return Err(format!("field {key:?} must be a valid email address"));
                    }
                    "uri" if reqwest::Url::parse(s).is_err() => {
                        return Err(format!("field {key:?} must be a valid URI"));
                    }
                    _ => {}
                }
            }
        }
        Some("integer") => {
            let Some(n) = val.as_i64() else {
                return Err(format!("field {key:?} must be an integer"));
            };
            if let Some(min) = prop.get("minimum").and_then(Value::as_f64) {
                if (n as f64) < min {
                    return Err(format!("field {key:?} must be >= {min}"));
                }
            }
            if let Some(max) = prop.get("maximum").and_then(Value::as_f64) {
                if (n as f64) > max {
                    return Err(format!("field {key:?} must be <= {max}"));
                }
            }
        }
        Some("number") => {
            let Some(n) = val.as_f64() else {
                return Err(format!("field {key:?} must be a number"));
            };
            if let Some(min) = prop.get("minimum").and_then(Value::as_f64) {
                if n < min {
                    return Err(format!("field {key:?} must be >= {min}"));
                }
            }
            if let Some(max) = prop.get("maximum").and_then(Value::as_f64) {
                if n > max {
                    return Err(format!("field {key:?} must be <= {max}"));
                }
            }
        }
        Some("boolean") if !val.is_boolean() => {
            return Err(format!("field {key:?} must be a boolean"));
        }
        Some("array") => {
            let Some(items) = val.as_array() else {
                return Err(format!("field {key:?} must be an array"));
            };
            if let Some(min) = prop.get("minItems").and_then(Value::as_u64) {
                if (items.len() as u64) < min {
                    return Err(format!("field {key:?} requires at least {min} items"));
                }
            }
            if let Some(max) = prop.get("maxItems").and_then(Value::as_u64) {
                if (items.len() as u64) > max {
                    return Err(format!("field {key:?} allows at most {max} items"));
                }
            }
            if let Some(item_schema) = prop.get("items") {
                if let Some(allowed) = item_schema.get("enum").and_then(Value::as_array) {
                    for item in items {
                        if !allowed.contains(item) {
                            return Err(format!(
                                "field {key:?} item {item} is not in allowed enum"
                            ));
                        }
                    }
                }
                if let Some(any_of) = item_schema.get("anyOf").and_then(Value::as_array) {
                    for item in items {
                        if !any_of.iter().any(|entry| entry.get("const") == Some(item)) {
                            return Err(format!(
                                "field {key:?} item {item} is not in allowed options"
                            ));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

impl rmcp::ClientHandler for ServerMessages {
    #[allow(deprecated)]
    fn get_info(&self) -> ClientConfig {
        let mut capabilities = ClientCapabilities::default();
        let mut roots = rmcp::model::RootsCapabilities::default();
        roots.list_changed = Some(true);
        capabilities.roots = Some(roots);
        if self.binding.supports_elicitation() {
            capabilities.elicitation = Some(
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::new().with_schema_validation(true))
                    .with_url(UrlElicitationCapability::new()),
            );
        }
        let mut config = ClientConfig::default();
        config.capabilities = capabilities;
        config
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        let _ = self.sender.send(ServerEvent {
            method: "notifications/tools/list_changed".into(),
            params: json!({}),
        });
    }

    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        let _ = self.sender.send(ServerEvent {
            method: "notifications/resources/list_changed".into(),
            params: json!({}),
        });
    }

    async fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let payload = serde_json::to_value(params).unwrap_or_else(|_| json!({}));
        let _ = self.sender.send(ServerEvent {
            method: "notifications/resources/updated".into(),
            params: payload,
        });
    }

    async fn on_prompt_list_changed(&self, _context: NotificationContext<RoleClient>) {
        let _ = self.sender.send(ServerEvent {
            method: "notifications/prompts/list_changed".into(),
            params: json!({}),
        });
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let payload = serde_json::to_value(params).unwrap_or_else(|_| json!({}));
        let _ = self.sender.send(ServerEvent {
            method: "notifications/progress".into(),
            params: payload,
        });
    }

    #[allow(deprecated)]
    async fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> Result<rmcp::model::ListRootsResult, McpError> {
        let mut current = self.roots.read().unwrap_or_else(|p| p.into_inner()).clone();
        if current.is_empty() {
            if let Ok(Value::Array(items)) = self
                .binding
                .ask("mcp.roots", json!({"server": self.server_name}))
                .await
            {
                current = items
                    .into_iter()
                    .filter_map(|item| serde_json::from_value::<McpRoot>(item).ok())
                    .collect();
            }
        }
        let wire_roots: Vec<rmcp::model::Root> = current
            .into_iter()
            .map(|r| {
                let mut root = rmcp::model::Root::new(r.uri);
                if let Some(name) = r.name {
                    root = root.with_name(name);
                }
                root
            })
            .collect();
        Ok(rmcp::model::ListRootsResult::new(wire_roots))
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, McpError> {
        if !self.binding.supports_elicitation() {
            return Ok(ElicitResult::new(ElicitationAction::Decline));
        }
        let (payload, requested_schema) = match &request {
            ElicitRequestParams::FormElicitationParams {
                message,
                requested_schema,
                ..
            } => {
                let schema_value =
                    serde_json::to_value(requested_schema).unwrap_or_else(|_| json!({}));
                (
                    json!({
                        "server": self.server_name,
                        "mode": "form",
                        "message": message,
                        "requestedSchema": schema_value,
                    }),
                    Some(schema_value),
                )
            }
            ElicitRequestParams::UrlElicitationParams {
                message,
                url,
                elicitation_id,
                ..
            } => (
                json!({
                    "server": self.server_name,
                    "mode": "url",
                    "message": message,
                    "url": url,
                    "elicitationId": elicitation_id,
                }),
                None,
            ),
            _ => return Ok(ElicitResult::new(ElicitationAction::Decline)),
        };

        let reply = match self.binding.ask("elicitation.create", payload).await {
            Ok(reply) => reply,
            Err(_) => return Ok(ElicitResult::new(ElicitationAction::Decline)),
        };
        let action = reply
            .get("action")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "decline".into());
        match action.as_str() {
            "accept" => {
                if let Some(schema) = requested_schema {
                    let content = reply.get("content").cloned().unwrap_or(Value::Null);
                    if let Err(err) = validate_elicitation_form_content(&schema, &content) {
                        return Err(McpError::invalid_params(err, None));
                    }
                    Ok(ElicitResult::new(ElicitationAction::Accept).with_content(content))
                } else {
                    Ok(ElicitResult::new(ElicitationAction::Accept))
                }
            }
            "cancel" => Ok(ElicitResult::new(ElicitationAction::Cancel)),
            _ => Ok(ElicitResult::new(ElicitationAction::Decline)),
        }
    }
}

/// The oracle's `Client(mode='auto')`: `server/discover` for 2026-07-28, else
/// the legacy `initialize` (a compatibility notice, never a refusal).
pub(crate) fn auto_lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
        legacy_version: None,
    }
}

fn server_messages(
    server_name: &str,
    binding: Arc<dyn BindingCalls>,
) -> (
    ServerMessages,
    tokio::sync::mpsc::UnboundedReceiver<ServerEvent>,
    Arc<RwLock<Vec<McpRoot>>>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let roots = Arc::new(RwLock::new(Vec::new()));
    (
        ServerMessages {
            server_name: server_name.to_owned(),
            sender,
            roots: roots.clone(),
            binding,
        },
        receiver,
        roots,
    )
}

/// Every `tools/list` page: wire tools and the first page's catalog version.
async fn list_tool_pages(peer: &rmcp::Peer<RoleClient>) -> Result<(Vec<Value>, String), CallError> {
    let mut tools = Vec::new();
    let mut catalog_version = String::new();
    let mut cursor: Option<String> = None;
    loop {
        let params = PaginatedRequestParams::default().with_cursor(cursor.clone());
        let page = peer
            .list_tools(Some(params))
            .await
            .map_err(CallError::from)?;
        let page = serde_json::to_value(page).map_err(|e| CallError::Error(e.to_string()))?;
        if catalog_version.is_empty() {
            if let Some(meta) = page.get("_meta") {
                catalog_version = meta
                    .get("catalogVersion")
                    .or_else(|| meta.get("catalog_version"))
                    .filter(|v| crate::pyos::truthy(Some(v)))
                    .map(crate::pyos::py_str)
                    .unwrap_or_default();
            }
        }
        tools.extend(
            page.get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        );
        cursor = page
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        if cursor.is_none() {
            return Ok((tools, catalog_version));
        }
    }
}

#[async_trait]
impl Session for RmcpSession {
    async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        meta: Option<Map<String, Value>>,
        timeout: Option<Duration>,
    ) -> Result<Value, CallError> {
        let mut params = CallToolRequestParams::new(name.to_string());
        params.arguments = Some(arguments);
        if let Some(meta) = meta {
            params.meta = Some(serde_json::from_value(Value::Object(meta)).map_err(|e| {
                CallError::Invalid(format!("MCP request meta must be an object or None: {e}"))
            })?);
        }
        let call = self.peer.call_tool(params);
        let result = match timeout {
            Some(limit) => match tokio::time::timeout(limit, call).await {
                Ok(result) => result,
                Err(_) => {
                    return Err(CallError::Timeout(format!(
                        "Timed out while waiting for response to ClientRequest. Waited {} seconds.",
                        crate::pyjson::float_repr(limit.as_secs_f64())
                    )))
                }
            },
            None => call.await,
        };
        let result = result.map_err(CallError::from)?;
        let value = serde_json::to_value(result).map_err(|e| CallError::Error(e.to_string()))?;
        // The oracle's SDK model (`CallToolResult.structuredContent: dict | None`) refuses
        // any other JSON value as a validation error (a ValueError); rmcp keeps it.
        if value
            .get("structuredContent")
            .is_some_and(|s| !s.is_null() && !s.is_object())
        {
            return Err(CallError::Invalid(
                "1 validation error for CallToolResult\nstructuredContent\n  Input should be a valid dictionary [type=dict_type]".into(),
            ));
        }
        Ok(value)
    }

    async fn close(&self) {
        if let Some(service) = self.service.lock().await.take() {
            let _ = service.cancel().await;
        }
    }

    fn is_transport_closed(&self) -> bool {
        self.peer.is_transport_closed()
    }

    /// rmcp's client is the oracle's SDK-v2 `Client` analogue: its zero-argument
    /// probe is an uncached `tools/list` (`cache_mode='reload'`).
    fn probe_methods(&self) -> Vec<&'static str> {
        vec!["list_tools"]
    }

    async fn probe(&self, method: &str) -> Result<(), CallError> {
        if method != "list_tools" {
            return Err(CallError::Invalid(format!(
                "unsupported liveness probe {method}"
            )));
        }
        let request = rmcp::model::ClientRequest::ListToolsRequest(rmcp::model::ListToolsRequest {
            method: Default::default(),
            params: None,
            extensions: Default::default(),
        });
        self.peer
            .send_request(request)
            .await
            .map(|_| ())
            .map_err(CallError::from)
    }

    async fn list_tools(&self) -> Result<(Vec<Value>, String), CallError> {
        list_tool_pages(&self.peer).await
    }

    fn tools_list_changed(&self) -> bool {
        self.tools_list_changed
    }

    fn take_server_events(&self) -> Option<tokio::sync::mpsc::UnboundedReceiver<ServerEvent>> {
        self.events.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    async fn list_resources(&self) -> Result<Vec<Value>, CallError> {
        let mut resources = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = PaginatedRequestParams::default().with_cursor(cursor.clone());
            let page = self
                .peer
                .list_resources(Some(params))
                .await
                .map_err(CallError::from)?;
            let page = serde_json::to_value(page).map_err(|e| CallError::Error(e.to_string()))?;
            resources.extend(
                page.get("resources")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                return Ok(resources);
            }
        }
    }

    async fn read_resource(&self, uri: &str) -> Result<Value, CallError> {
        let result = self
            .peer
            .read_resource(ReadResourceRequestParams::new(uri.to_string()))
            .await
            .map_err(CallError::from)?;
        serde_json::to_value(result).map_err(|e| CallError::Error(e.to_string()))
    }

    async fn list_resource_templates(&self) -> Result<Vec<Value>, CallError> {
        let mut templates = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = PaginatedRequestParams::default().with_cursor(cursor.clone());
            let page = self
                .peer
                .list_resource_templates(Some(params))
                .await
                .map_err(CallError::from)?;
            let page = serde_json::to_value(page).map_err(|e| CallError::Error(e.to_string()))?;
            templates.extend(
                page.get("resourceTemplates")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                return Ok(templates);
            }
        }
    }

    #[allow(deprecated)]
    async fn subscribe_resource(&self, uri: &str) -> Result<(), CallError> {
        self.peer
            .subscribe(SubscribeRequestParams::new(uri.to_string()))
            .await
            .map_err(CallError::from)
    }

    #[allow(deprecated)]
    async fn unsubscribe_resource(&self, uri: &str) -> Result<(), CallError> {
        self.peer
            .unsubscribe(UnsubscribeRequestParams::new(uri.to_string()))
            .await
            .map_err(CallError::from)
    }

    async fn list_prompts(&self) -> Result<Vec<Value>, CallError> {
        let mut prompts = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = PaginatedRequestParams::default().with_cursor(cursor.clone());
            let page = self
                .peer
                .list_prompts(Some(params))
                .await
                .map_err(CallError::from)?;
            let page = serde_json::to_value(page).map_err(|e| CallError::Error(e.to_string()))?;
            prompts.extend(
                page.get("prompts")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                return Ok(prompts);
            }
        }
    }

    async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<Map<String, Value>>,
    ) -> Result<Value, CallError> {
        let mut params = GetPromptRequestParams::new(name.to_string());
        params.arguments = arguments;
        let result = self
            .peer
            .get_prompt(params)
            .await
            .map_err(CallError::from)?;
        serde_json::to_value(result).map_err(|e| CallError::Error(e.to_string()))
    }

    async fn set_roots(&self, roots: Vec<McpRoot>, notify: bool) -> Result<(), CallError> {
        let changed = {
            let mut slot = self.roots.write().unwrap_or_else(|p| p.into_inner());
            if *slot == roots {
                false
            } else {
                *slot = roots;
                true
            }
        };
        if notify && changed {
            self.peer
                .notify_roots_list_changed()
                .await
                .map_err(CallError::from)?;
        }
        Ok(())
    }
}

/// Connects with rmcp; every launch fact comes from the host's [`EnvContext`] factory.
pub struct RmcpConnector {
    pub context: Arc<dyn Fn() -> OwnedEnvContext + Send + Sync>,
    pub connect_timeout: Duration,
    /// Host-to-binding calls (`callback.rs`): the shared network authority's route plan.
    pub binding: Arc<dyn crate::callback::BindingCalls>,
}

/// An [`EnvContext`] with owned seams, built per launch (the oracle reads globals per spawn).
pub struct OwnedEnvContext {
    pub process_env: Env,
    pub runtime_base: String,
    pub repo_root: String,
    pub python_minor: String,
    pub policy_path: Arc<dyn Fn(u64) -> String + Send + Sync>,
    pub vault: Arc<dyn VaultResolver + Send + Sync>,
    pub pool_proxy: Option<String>,
}

/// `packages/tofu-core-rs/src/tools_catalog/process_environment.resolve_executable`: `shutil.which` against the
/// mapping the child receives, made absolute.
#[cfg(unix)]
pub fn resolve_executable(command: &str, env: &Env) -> Option<String> {
    let runnable = |path: &str| {
        let p = std::path::Path::new(path);
        p.exists() && crate::vendor::access_x(path) && !p.is_dir()
    };
    if command.contains('/') {
        return runnable(command).then(|| crate::vendor::abspath(command));
    }
    // `os.defpath`; an empty PATH resolves nothing (`shutil.which`).
    let path = env
        .get("PATH")
        .cloned()
        .unwrap_or_else(|| "/bin:/usr/bin".into());
    if path.is_empty() {
        return None;
    }
    let mut seen = std::collections::BTreeSet::new();
    path.split(':')
        .filter(|dir| seen.insert(dir.to_string()))
        .map(|dir| crate::pyos::join(dir, command))
        .find(|candidate| runnable(candidate))
        .map(|candidate| crate::vendor::abspath(&candidate))
}

/// Windows executable discovery against the child's `PATH` and `PATHEXT` (`.exe`/`.cmd`/`.bat`/`.com`).
#[cfg(not(unix))]
pub fn resolve_executable(command: &str, env: &Env) -> Option<String> {
    if command.is_empty() {
        return None;
    }
    let runnable = |path: &std::path::Path| {
        let text = path.to_string_lossy();
        path.exists() && crate::vendor::access_x(&text) && !path.is_dir()
    };
    let pathext = windows_pathext(env);
    let lower = command.to_ascii_lowercase();
    let has_pathext = pathext
        .iter()
        .any(|ext| lower.ends_with(&ext.to_ascii_lowercase()));

    if command.contains('/') || command.contains('\\') {
        let mut candidates = Vec::with_capacity(pathext.len() + 1);
        if has_pathext {
            candidates.push(std::path::PathBuf::from(command));
        }
        for ext in &pathext {
            candidates.push(std::path::PathBuf::from(format!("{command}{ext}")));
        }
        if !has_pathext {
            candidates.push(std::path::PathBuf::from(command));
        }
        return candidates
            .into_iter()
            .find(|candidate| runnable(candidate))
            .map(|candidate| crate::vendor::abspath(&candidate.to_string_lossy()));
    }

    let path = env
        .get("PATH")
        .or_else(|| {
            env.iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
                .map(|(_, value)| value)
        })
        .cloned()
        .unwrap_or_default();
    if path.is_empty() {
        return None;
    }
    let mut names = Vec::with_capacity(pathext.len() + 1);
    if has_pathext {
        names.push(command.to_string());
    }
    for ext in &pathext {
        names.push(format!("{command}{ext}"));
    }
    let mut seen = std::collections::BTreeSet::new();
    for raw_dir in path.split(';') {
        let dir = raw_dir.trim().trim_matches('"');
        if dir.is_empty() || !seen.insert(dir.to_ascii_lowercase()) {
            continue;
        }
        let base = std::path::Path::new(dir);
        for name in &names {
            let candidate = base.join(name);
            if runnable(&candidate) {
                return Some(crate::vendor::abspath(&candidate.to_string_lossy()));
            }
        }
    }
    None
}

#[cfg(not(unix))]
fn windows_pathext(env: &Env) -> Vec<String> {
    let raw = env
        .get("PATHEXT")
        .or_else(|| {
            env.iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("PATHEXT"))
                .map(|(_, value)| value)
        })
        .map(String::as_str)
        .unwrap_or("");
    let mut exts: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
        .map(|ext| {
            if ext.starts_with('.') {
                ext.to_string()
            } else {
                format!(".{ext}")
            }
        })
        .collect();
    if exts.is_empty() {
        exts = [".exe", ".cmd", ".bat", ".com"]
            .into_iter()
            .map(str::to_string)
            .collect();
    }
    exts
}

struct StderrRing {
    bytes: Vec<u8>,
    truncated: bool,
}

async fn drain_stderr(mut stderr: tokio::process::ChildStderr, ring: Arc<Mutex<StderrRing>>) {
    let mut buffer = [0u8; 4096];
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let mut ring = ring.lock().unwrap_or_else(|p| p.into_inner());
                ring.bytes.extend_from_slice(&buffer[..n]);
                if ring.bytes.len() > STDERR_TAIL_BYTES {
                    let excess = ring.bytes.len() - STDERR_TAIL_BYTES;
                    ring.bytes.drain(..excess);
                    ring.truncated = true;
                }
            }
        }
    }
}

fn describe_initialize_error(error: &str) -> String {
    let lower = error.to_lowercase();
    if lower.contains("closed") || lower.contains("eof") {
        "Connection closed".into()
    } else {
        error.to_string()
    }
}

/// The handshake is over once the catalog is listed: no session-level read
/// deadline survives it (`_release_handshake_read_deadline`): the connect
/// budget wraps only `serve` and `tools/list`, and a call without its own
/// budget waits.
async fn finish(
    name: &str,
    service: RunningService<RoleClient, ServerMessages>,
    events: tokio::sync::mpsc::UnboundedReceiver<ServerEvent>,
    roots: Arc<RwLock<Vec<McpRoot>>>,
) -> Result<Connected, String> {
    let peer = service.peer().clone();
    let info = peer.peer_info();
    let info_value = info
        .as_ref()
        .and_then(|i| serde_json::to_value(i.as_ref()).ok())
        .unwrap_or(Value::Null);
    let (tools, catalog_version) = match list_tool_pages(&peer).await {
        Ok(result) => result,
        Err(error)
            if error.is_method_not_found()
                && !info_value
                    .pointer("/capabilities/tools")
                    .is_some_and(Value::is_object) =>
        {
            (Vec::new(), String::new())
        }
        Err(error) => return Err(connect_error_message(name, &error.to_string(), "")),
    };
    let tools_list_changed = info_value
        .pointer("/capabilities/tools/listChanged")
        .is_some_and(|v| crate::pyos::truthy(Some(v)));
    let server_info = info_value.get("serverInfo").cloned().unwrap_or(Value::Null);
    Ok(Connected {
        session: Arc::new(RmcpSession {
            service: tokio::sync::Mutex::new(Some(service)),
            peer,
            events: Mutex::new(Some(events)),
            roots,
            tools_list_changed,
        }),
        tools,
        catalog_version,
        server_name: server_info
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        server_version: server_info
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        protocol_version: info_value
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
    })
}

fn launch_environment(
    owned: &OwnedEnvContext,
    config: &Value,
    owner_user_id: Option<u64>,
) -> Result<Env, String> {
    let policy = owned.policy_path.clone();
    let policy_fn = move |owner: u64| policy(owner);
    let vault: &(dyn VaultResolver + Send + Sync) = owned.vault.as_ref();
    let ctx = EnvContext {
        process_env: owned.process_env.clone(),
        runtime_base: owned.runtime_base.clone(),
        repo_root: owned.repo_root.clone(),
        python_minor: owned.python_minor.clone(),
        policy_path: &policy_fn,
        vault,
        pool_proxy: owned.pool_proxy.clone(),
        prepare_directories: true,
    };
    build_stdio_environment(config, owner_user_id, &ctx)
}

/// Wraps [`TokioChildProcess`] so dropping an unfinished or cancelled transport
/// synchronously signals its wrapped session/process group (Unix `ProcessSession`
/// issues `killpg(SIGKILL)`) or Windows `JobObject` instead of relying solely on
/// an unpolled `tokio::spawn` cleanup task, then reaps the leader asynchronously.
struct KillOnDropChildTransport(Option<TokioChildProcess>);

impl Transport<RoleClient> for KillOnDropChildTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let fut = self.0.as_mut().map(|inner| inner.send(item));
        async move {
            match fut {
                Some(fut) => fut.await,
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "MCP child transport already closed",
                )),
            }
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        match self.0.as_mut() {
            Some(inner) => inner.receive().await,
            None => None,
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        match self.0.as_mut() {
            Some(inner) => inner.close().await,
            None => Ok(()),
        }
    }
}

impl Drop for KillOnDropChildTransport {
    fn drop(&mut self) {
        let Some(proc) = self.0.take() else {
            return;
        };
        let Some(mut child) = proc.into_inner() else {
            return;
        };
        let _ = child.start_kill();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = child.wait().await;
            });
        }
    }
}

#[async_trait]
impl Connector for RmcpConnector {
    async fn connect(
        &self,
        name: &str,
        config: &Value,
        owner_user_id: Option<u64>,
    ) -> Result<Connected, String> {
        let owned = (self.context)();
        let transport = normalize_transport(config);
        if !is_stdio(config) {
            if config
                .get("url")
                .is_none_or(|u| !crate::pyos::truthy(Some(u)))
            {
                return Err(format!(
                    "MCP server {name}: {transport} transport requires \"url\""
                ));
            }
            let url = resolve_url(config, name, &owned.process_env, owned.vault.as_ref())?;
            let headers = resolve_headers(config, name, &owned.process_env, owned.vault.as_ref())?;
            let mut custom = std::collections::HashMap::new();
            for (key, value) in headers {
                let key = http::HeaderName::try_from(key.as_str())
                    .map_err(|e| connect_error_message(name, &e.to_string(), ""))?;
                let value = http::HeaderValue::try_from(value.as_str())
                    .map_err(|_| connect_error_message(name, "invalid header value", ""))?;
                custom.insert(key, value);
            }
            // Every request routes through the shared network authority (`network.rs`).
            let network = Arc::new(crate::network::NetworkClient::new(
                self.binding.clone(),
                None,
            ));
            let (handler, events, roots) = server_messages(name, self.binding.clone());
            if transport == SSE {
                let sse_transport = match tokio::time::timeout(
                    self.connect_timeout,
                    crate::legacy_sse::LegacySseTransport::connect(network, url, custom),
                )
                .await
                {
                    Ok(Ok(transport)) => transport,
                    Ok(Err(error)) => {
                        return Err(connect_error_message(name, &error.to_string(), ""));
                    }
                    Err(_) => {
                        return Err(connect_error_message(
                            name,
                            "Timed out waiting for legacy SSE endpoint",
                            "",
                        ));
                    }
                };
                let service = match tokio::time::timeout(
                    self.connect_timeout,
                    handler.serve_with_lifecycle(sse_transport, ClientLifecycleMode::Initialize),
                )
                .await
                {
                    Ok(Ok(service)) => service,
                    Ok(Err(error)) => {
                        return Err(connect_error_message(
                            name,
                            &describe_initialize_error(&error.to_string()),
                            "",
                        ));
                    }
                    Err(_) => {
                        return Err(connect_error_message(
                            name,
                            "Request 'initialize' timed out",
                            "",
                        ));
                    }
                };
                return finish(name, service, events, roots).await;
            }
            // No admission cap: requests are never queued behind a fixed concurrency limit.
            let transport_config = rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url)
                .custom_headers(custom)
                .max_concurrent_requests(usize::MAX);
            let client = crate::network::RoutedHttpClient { network };
            let transport = rmcp::transport::StreamableHttpClientTransport::with_client(
                client,
                transport_config,
            );
            let service = match tokio::time::timeout(
                self.connect_timeout,
                handler.serve_with_lifecycle(transport, auto_lifecycle()),
            )
            .await
            {
                Ok(Ok(service)) => service,
                Ok(Err(error)) => {
                    return Err(connect_error_message(
                        name,
                        &describe_initialize_error(&error.to_string()),
                        "",
                    ))
                }
                Err(_) => {
                    return Err(connect_error_message(
                        name,
                        "Request 'initialize' timed out",
                        "",
                    ))
                }
            };
            return finish(name, service, events, roots).await;
        }

        let command = config
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if command.is_empty() {
            return Err(format!(
                "MCP server {name}: stdio transport requires \"command\""
            ));
        }
        let args: Vec<String> = config
            .get("args")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(crate::pyos::py_str).collect())
            .unwrap_or_default();
        // `connect_server`'s pre-flight and `_server_owner`'s vendored translation:
        // a vendored bare name launches isolated (`uv run --no-project --with-editable`).
        let launcher = crate::vendor::LauncherContext::fetch(
            self.binding.clone(),
            crate::vendor::Fallback {
                process_env: owned.process_env.clone(),
                runtime_base: owned.runtime_base.clone(),
                repo_root: owned.repo_root.clone(),
                python_minor: owned.python_minor.clone(),
            },
        )
        .await;
        let launch = crate::vendor::plan_stdio_launch(&launcher, config, command, &args).await?;
        let handshake_budget = if launch.cold_install {
            crate::vendor::cold_install_timeout(&owned.process_env)
        } else {
            self.connect_timeout
        };
        let (command, args, _npm_lock) = (launch.command, launch.args, launch.npm_lock);
        let env = launch_environment(&owned, config, owner_user_id)?;
        let resolved = resolve_executable(&command, &env).ok_or_else(|| {
            format!(
                "MCP server {}: launcher {} is not on the child PATH. {}",
                crate::pyjson::py_repr(name),
                crate::pyjson::py_repr(&command),
                crate::launcher::launcher_install_hint(&launcher, &command)
            )
        })?;
        let mut cmd = tokio::process::Command::new(&resolved);
        cmd.args(&args).env_clear().envs(&env);
        #[cfg(unix)]
        // SAFETY: the pre-exec hook only performs async-signal-safe open/write/close.
        unsafe {
            cmd.pre_exec(|| {
                let path = b"/proc/self/oom_score_adj\0";
                let fd = libc::open(path.as_ptr().cast(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd >= 0 {
                    libc::write(
                        fd,
                        OOM_SCORE_ADJ_MAX.as_ptr().cast(),
                        OOM_SCORE_ADJ_MAX.len(),
                    );
                    libc::close(fd);
                }
                Ok(())
            });
        }
        let mut wrapped = process_wrap::tokio::CommandWrap::from(cmd);
        #[cfg(unix)]
        {
            wrapped.wrap(process_wrap::tokio::ProcessSession);
            wrapped.wrap(process_wrap::tokio::KillOnDrop);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut flags = process_wrap::tokio::CreationFlags(Default::default());
            flags.0 .0 = CREATE_NO_WINDOW;
            wrapped.wrap(flags);
            wrapped.wrap(process_wrap::tokio::JobObject);
            wrapped.wrap(process_wrap::tokio::KillOnDrop);
        }
        let (transport, stderr) = TokioChildProcess::builder(wrapped)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| connect_error_message(name, &e.to_string(), ""))?;
        let transport = KillOnDropChildTransport(Some(transport));
        let ring = Arc::new(Mutex::new(StderrRing {
            bytes: Vec::new(),
            truncated: false,
        }));
        let drain = stderr.map(|stderr| tokio::spawn(drain_stderr(stderr, ring.clone())));
        let deadline = tokio::time::Instant::now() + handshake_budget;
        let (handler, events, roots) = server_messages(name, self.binding.clone());
        // Bind `outcome` so the handshake future and `transport` are dropped
        // (synchronously signaling the child's session/process group) before
        // draining stderr on any failure path.
        let outcome = tokio::time::timeout_at(
            deadline,
            handler.serve_with_lifecycle(transport, auto_lifecycle()),
        )
        .await;
        let failure = |cause: String| async move {
            if let Some(mut drain) = drain {
                tokio::task::yield_now().await;
                let remaining = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .min(MCP_CONNECT_TIMEOUT);
                if tokio::time::timeout(remaining, &mut drain).await.is_err() {
                    drain.abort();
                }
            }
            let ring = ring.lock().unwrap_or_else(|p| p.into_inner());
            connect_error_message(name, &cause, &stderr_tail_text(&ring.bytes, ring.truncated))
        };
        match outcome {
            Ok(Ok(service)) => finish(name, service, events, roots).await,
            Ok(Err(error)) => Err(failure(describe_initialize_error(&error.to_string())).await),
            Err(_) => Err(failure("Request 'initialize' timed out".into()).await),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::time::Instant;

    struct NoVault;
    impl VaultResolver for NoVault {
        fn resolve(&self, _entry: &str) -> Option<String> {
            None
        }
    }

    struct PidCleanupGuard {
        pid_file: std::path::PathBuf,
    }

    impl Drop for PidCleanupGuard {
        fn drop(&mut self) {
            if let Ok(raw) = std::fs::read_to_string(&self.pid_file) {
                if let Ok(pid) = raw.trim().parse::<i32>() {
                    if pid > 1 {
                        // SAFETY: test cleanup kills only the helper `sleep` PID/group it spawned.
                        unsafe {
                            libc::killpg(pid, libc::SIGKILL);
                            libc::kill(pid, libc::SIGKILL);
                        }
                    }
                }
            }
        }
    }

    fn test_connector(dir: &Path, timeout: Duration) -> RmcpConnector {
        let base = dir.join("runtime");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        RmcpConnector {
            context: Arc::new(move || OwnedEnvContext {
                process_env: BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                runtime_base: base.to_string_lossy().into_owned(),
                repo_root: repo.to_string_lossy().into_owned(),
                python_minor: "3.12".into(),
                policy_path: Arc::new(|_| String::new()),
                vault: Arc::new(NoVault),
                pool_proxy: None,
            }),
            connect_timeout: timeout,
            binding: Arc::new(crate::callback::NoBinding),
        }
    }

    fn process_is_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only probes existence without delivering a signal.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[tokio::test]
    async fn stdio_connect_timeout_kills_grandchild_and_does_not_wait_extra_connect_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let _cleanup = PidCleanupGuard {
            pid_file: pid_file.clone(),
        };
        let budget = Duration::from_millis(300);
        let connector = test_connector(dir.path(), budget);
        let script = format!(
            "sleep 60 </dev/null >/dev/null & echo $! > '{}' && echo 'stalled-stderr' >&2 && exec sleep 60",
            pid_file.display()
        );
        let config = json!({
            "command": "/bin/sh",
            "args": ["-c", script],
        });

        let started = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            connector.connect("slow-group", &config, None),
        )
        .await
        .expect("connect must return near handshake_budget instead of waiting another 30s")
        .err()
        .expect("stalled stdio server must fail connect");
        let elapsed = started.elapsed();

        assert!(
            err.contains("timed out"),
            "expected timeout error, got: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "connect took {elapsed:?}, expected near {budget:?}"
        );

        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid recorded")
            .trim()
            .parse()
            .expect("numeric grandchild pid");
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while process_is_alive(pid) && Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !process_is_alive(pid),
            "grandchild pid {pid} holding stderr open survived connect timeout"
        );
    }

    #[tokio::test]
    async fn stdio_connect_timeout_aborts_stderr_drain_when_detached_holder_keeps_pipe_open() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("detached.pid");
        let _cleanup = PidCleanupGuard {
            pid_file: pid_file.clone(),
        };
        let budget = Duration::from_millis(300);
        let connector = test_connector(dir.path(), budget);
        // `setsid` puts the sleeper in a new session so stderr stays open even after
        // the MCP child's session receives SIGKILL; connect must still abort `drain`
        // at `handshake_budget` instead of stalling for another `MCP_CONNECT_TIMEOUT`.
        let script = format!(
            "setsid sleep 60 </dev/null >/dev/null & echo $! > '{}' && echo 'detached-stderr' >&2 && exec sleep 60",
            pid_file.display()
        );
        let config = json!({
            "command": "/bin/sh",
            "args": ["-c", script],
        });

        let started = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            connector.connect("slow-detached", &config, None),
        )
        .await
        .expect("connect must not wait another MCP_CONNECT_TIMEOUT when stderr stays open")
        .err()
        .expect("stalled stdio server must fail connect");
        let elapsed = started.elapsed();

        assert!(
            err.contains("timed out"),
            "expected timeout error, got: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "connect took {elapsed:?}, expected near {budget:?}"
        );
    }

    #[tokio::test]
    async fn stdio_connect_early_error_kills_grandchild_and_preserves_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("early-gc.pid");
        let _cleanup = PidCleanupGuard {
            pid_file: pid_file.clone(),
        };
        let connector = test_connector(dir.path(), MCP_CONNECT_TIMEOUT);
        let script = format!(
            "sleep 60 </dev/null >/dev/null & echo $! > '{}' && echo 'boom-from-server' >&2 && exit 1",
            pid_file.display()
        );
        let config = json!({
            "command": "/bin/sh",
            "args": ["-c", script],
        });

        let started = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            connector.connect("early-exit", &config, None),
        )
        .await
        .expect("early-exit connect must not stall waiting on grandchild stderr")
        .err()
        .expect("exiting stdio server must fail connect");
        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(
            err.contains("boom-from-server"),
            "expected stderr tail in error, got: {err}"
        );

        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid recorded")
            .trim()
            .parse()
            .expect("numeric grandchild pid");
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while process_is_alive(pid) && Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !process_is_alive(pid),
            "grandchild pid {pid} survived early connect error"
        );
    }

    #[tokio::test]
    async fn kill_on_drop_child_transport_signals_session_synchronously_without_polling() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("sync-gc.pid");
        let _cleanup = PidCleanupGuard {
            pid_file: pid_file.clone(),
        };
        let script = format!(
            "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}' && exec sleep 60",
            pid_file.display()
        );
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-c", &script]);
        let mut wrapped = process_wrap::tokio::CommandWrap::from(cmd);
        wrapped.wrap(process_wrap::tokio::ProcessSession);
        wrapped.wrap(process_wrap::tokio::KillOnDrop);
        let (raw, _stderr) = TokioChildProcess::builder(wrapped)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn child");
        let transport = KillOnDropChildTransport(Some(raw));

        let wait_file = Instant::now() + Duration::from_secs(2);
        let pid: i32 = loop {
            if let Ok(raw_pid) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = raw_pid.trim().parse::<i32>() {
                    break pid;
                }
            }
            assert!(Instant::now() < wait_file);
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        drop(transport);

        // Block with `std::thread::sleep` on the single-threaded runtime so no
        // spawned tokio task can run; the grandchild must die from the
        // synchronous `start_kill()` issued in `Drop`.
        let wait_dead = Instant::now() + Duration::from_secs(2);
        while process_is_alive(pid) && Instant::now() < wait_dead {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !process_is_alive(pid),
            "grandchild pid {pid} was not signaled synchronously on drop"
        );
    }
}
