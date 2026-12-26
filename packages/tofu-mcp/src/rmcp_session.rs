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
    child_kill: Option<Arc<ChildKillHandle>>,
    active_call_requests: Arc<Mutex<Vec<String>>>,
}

impl Drop for RmcpSession {
    fn drop(&mut self) {
        if let Some(handle) = self.child_kill.as_ref() {
            handle.force_kill();
        }
    }
}

struct ActiveCallRequestGuard {
    active: Arc<Mutex<Vec<String>>>,
    request_id: String,
}

impl Drop for ActiveCallRequestGuard {
    fn drop(&mut self) {
        let mut guard = self.active.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = guard.iter().rposition(|id| id == &self.request_id) {
            guard.remove(pos);
        }
    }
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
    active_call_requests: Arc<Mutex<Vec<String>>>,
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
        let (mut payload, requested_schema) = match &request {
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
        let unique_req_id = {
            let active = self
                .active_call_requests
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut distinct = active.iter();
            match distinct.next() {
                Some(first) if distinct.all(|other| other == first) => Some(first.clone()),
                _ => None,
            }
        };
        if let (Some(req_id), Some(obj)) = (unique_req_id, payload.as_object_mut()) {
            if let Ok(num) = req_id.parse::<u64>() {
                obj.insert("requestId".into(), json!(num));
            } else {
                obj.insert("requestId".into(), json!(req_id));
            }
        }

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
    Arc<Mutex<Vec<String>>>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let roots = Arc::new(RwLock::new(Vec::new()));
    let active_call_requests = Arc::new(Mutex::new(Vec::new()));
    (
        ServerMessages {
            server_name: server_name.to_owned(),
            sender,
            roots: roots.clone(),
            binding,
            active_call_requests: active_call_requests.clone(),
        },
        receiver,
        roots,
        active_call_requests,
    )
}

/// Every `tools/list` page: wire tools and the first page's catalog version,
/// failing closed on repeated pagination cursors (cycle detection).
async fn list_tool_pages(peer: &rmcp::Peer<RoleClient>) -> Result<(Vec<Value>, String), CallError> {
    let mut tools = Vec::new();
    let mut catalog_version = String::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = std::collections::HashSet::new();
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
        match &cursor {
            None => return Ok((tools, catalog_version)),
            Some(next) if !seen_cursors.insert(next.clone()) => {
                return Err(CallError::Error(format!(
                    "MCP server returned repeated pagination cursor {next:?} during tools/list"
                )));
            }
            Some(_) => {}
        }
    }
}

struct ForceKillOnDrop(Option<Arc<ChildKillHandle>>);

impl ForceKillOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ForceKillOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.force_kill();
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
        let mut cancel_guard = ForceKillOnDrop(self.child_kill.clone());
        if let Some(service) = self.service.lock().await.take() {
            let _ = service.cancel().await;
        }
        if let Some(handle) = self.child_kill.as_ref() {
            if !handle.is_reaped() {
                handle.force_kill();
            }
        }
        cancel_guard.disarm();
    }

    fn track_call_request(&self, request_id: &str) -> Option<Box<dyn Send + Sync>> {
        if request_id.is_empty() {
            return None;
        }
        self.active_call_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(request_id.to_owned());
        Some(Box::new(ActiveCallRequestGuard {
            active: Arc::clone(&self.active_call_requests),
            request_id: request_id.to_owned(),
        }))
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
        let mut seen_cursors = std::collections::HashSet::new();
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
            match &cursor {
                None => return Ok(resources),
                Some(next) if !seen_cursors.insert(next.clone()) => {
                    return Err(CallError::Error(format!(
                        "MCP server returned repeated pagination cursor {next:?} during resources/list"
                    )));
                }
                Some(_) => {}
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
        let mut seen_cursors = std::collections::HashSet::new();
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
            match &cursor {
                None => return Ok(templates),
                Some(next) if !seen_cursors.insert(next.clone()) => {
                    return Err(CallError::Error(format!(
                        "MCP server returned repeated pagination cursor {next:?} during resources/templates/list"
                    )));
                }
                Some(_) => {}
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
        let mut seen_cursors = std::collections::HashSet::new();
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
            match &cursor {
                None => return Ok(prompts),
                Some(next) if !seen_cursors.insert(next.clone()) => {
                    return Err(CallError::Error(format!(
                        "MCP server returned repeated pagination cursor {next:?} during prompts/list"
                    )));
                }
                Some(_) => {}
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
    child_kill: Option<Arc<ChildKillHandle>>,
    active_call_requests: Arc<Mutex<Vec<String>>>,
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
        Err(error) => {
            if let Some(handle) = child_kill.as_ref() {
                handle.force_kill();
            }
            drop(service);
            return Err(connect_error_message(name, &error.to_string(), ""));
        }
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
            child_kill,
            active_call_requests,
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

enum ChildKillState {
    /// Child is owned inside `TokioChildProcess` (guaranteed unreaped; PID/PGID pinned).
    Running(u32),
    /// Child was extracted via `into_inner()` and is being closed/reaped under lock.
    Detached(Box<dyn process_wrap::tokio::ChildWrapper>),
    /// Child was reaped; PID must never be signaled again.
    Reaped,
}

struct ChildKillInner {
    state: ChildKillState,
    force_killed: bool,
}

/// Shared, PID-reuse-safe termination handle kept outside `Option<RunningService>`
/// so cancelling `RmcpSession::close()` can never orphan a stdio MCP child process.
struct ChildKillHandle {
    inner: Mutex<ChildKillInner>,
}

impl ChildKillHandle {
    fn new(pid: Option<u32>) -> Self {
        let state = match pid {
            Some(pid) if pid > 0 => ChildKillState::Running(pid),
            _ => ChildKillState::Reaped,
        };
        Self {
            inner: Mutex::new(ChildKillInner {
                state,
                force_killed: false,
            }),
        }
    }

    fn take_ownership(&self, mut child: Box<dyn process_wrap::tokio::ChildWrapper>) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let already_killed = guard.force_killed;
        if already_killed {
            let _ = child.start_kill();
            if child.try_wait().ok().flatten().is_some() {
                guard.state = ChildKillState::Reaped;
                return true;
            }
        }
        guard.state = ChildKillState::Detached(child);
        already_killed
    }

    fn mark_reaped(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.state = ChildKillState::Reaped;
    }

    fn is_reaped(&self) -> bool {
        matches!(
            self.inner.lock().unwrap_or_else(|p| p.into_inner()).state,
            ChildKillState::Reaped
        )
    }

    fn signal_term(&self) {
        #[cfg(unix)]
        {
            let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let ChildKillState::Detached(ref child) = guard.state {
                let _ = child.signal(libc::SIGTERM);
            }
        }
    }

    fn try_reap(&self) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        match &mut guard.state {
            ChildKillState::Detached(child) => match child.try_wait() {
                Ok(Some(_)) => {
                    guard.state = ChildKillState::Reaped;
                    true
                }
                Ok(None) => false,
                Err(_) => {
                    guard.state = ChildKillState::Reaped;
                    true
                }
            },
            ChildKillState::Reaped => true,
            ChildKillState::Running(_) => false,
        }
    }

    fn force_kill(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.force_killed = true;
        match &mut guard.state {
            ChildKillState::Running(pid) => {
                #[cfg(unix)]
                if *pid > 0 && *pid <= libc::pid_t::MAX as u32 {
                    let pgid = *pid as libc::pid_t;
                    // SAFETY: child is still owned by `TokioChildProcess` (unreaped),
                    // so its PID/PGID is pinned in the kernel process table.
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                        libc::kill(pgid, libc::SIGKILL);
                    }
                }
            }
            ChildKillState::Detached(child) => {
                let _ = child.start_kill();
                if child.try_wait().ok().flatten().is_some() {
                    guard.state = ChildKillState::Reaped;
                }
            }
            ChildKillState::Reaped => {}
        }
    }
}

async fn wait_reap_until(handle: &ChildKillHandle, deadline: tokio::time::Instant) -> bool {
    loop {
        if handle.try_reap() {
            return true;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return handle.try_reap();
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(10))).await;
    }
}

/// Wraps [`TokioChildProcess`] so:
/// 1. `close()` runs with a bounded sub-budget strictly less than
///    `MCP_DISCONNECT_TIMEOUT` (closing stdin EOF -> SIGTERM -> SIGKILL + reap),
///    instead of rmcp's 6-second `graceful_shutdown()` that races past the 5s
///    bridge disconnect timeout;
/// 2. Dropping an unfinished or cancelled transport synchronously signals the
///    wrapped session/process group via [`ChildKillHandle`].
struct KillOnDropChildTransport {
    inner: Option<TokioChildProcess>,
    kill_handle: Arc<ChildKillHandle>,
}

impl KillOnDropChildTransport {
    fn new(proc: TokioChildProcess, kill_handle: Arc<ChildKillHandle>) -> Self {
        Self {
            inner: Some(proc),
            kill_handle,
        }
    }
}

impl Transport<RoleClient> for KillOnDropChildTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let fut = self.inner.as_mut().map(|inner| inner.send(item));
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
        match self.inner.as_mut() {
            Some(inner) => inner.receive().await,
            None => None,
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        let Some(proc) = self.inner.take() else {
            return Ok(());
        };
        // Dropping `proc` via `into_inner()` closes the child's stdin (EOF)
        // immediately while transferring ownership of `ChildWrapper` directly.
        let Some(child) = proc.into_inner() else {
            self.kill_handle.mark_reaped();
            return Ok(());
        };
        let already_killed = self.kill_handle.take_ownership(child);
        // Sub-budget strictly less than `MCP_DISCONNECT_TIMEOUT` (5s) so
        // EOF -> SIGTERM -> SIGKILL + reap completes before the bridge timeout.
        let sub_budget =
            crate::bridge::MCP_DISCONNECT_TIMEOUT.saturating_sub(Duration::from_secs(1));
        let phase = sub_budget / 3;
        if !already_killed {
            if wait_reap_until(&self.kill_handle, tokio::time::Instant::now() + phase).await {
                return Ok(());
            }
            self.kill_handle.signal_term();
            if wait_reap_until(&self.kill_handle, tokio::time::Instant::now() + phase).await {
                return Ok(());
            }
        }
        self.kill_handle.force_kill();
        let _ = wait_reap_until(&self.kill_handle, tokio::time::Instant::now() + phase).await;
        Ok(())
    }
}

impl Drop for KillOnDropChildTransport {
    fn drop(&mut self) {
        if let Some(proc) = self.inner.take() {
            if let Some(child) = proc.into_inner() {
                self.kill_handle.take_ownership(child);
            } else {
                self.kill_handle.mark_reaped();
            }
        }
        self.kill_handle.force_kill();
        if !self.kill_handle.is_reaped() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let kill_handle = Arc::clone(&self.kill_handle);
                handle.spawn(async move {
                    let deadline = tokio::time::Instant::now()
                        + crate::bridge::MCP_DISCONNECT_TIMEOUT
                            .saturating_sub(Duration::from_secs(1));
                    let _ = wait_reap_until(&kill_handle, deadline).await;
                });
            }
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
            // NEVER expand `${VAR}` from host `process_env` on HTTP/SSE transports:
            // resolve placeholders solely from explicit server `config.env` + `vault:`.
            let empty_env = Env::new();
            let url = resolve_url(config, name, &empty_env, owned.vault.as_ref())?;
            let headers = resolve_headers(config, name, &empty_env, owned.vault.as_ref())?;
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
            let deadline = tokio::time::Instant::now() + self.connect_timeout;
            let (handler, events, roots, active_call_requests) =
                server_messages(name, self.binding.clone());
            if transport == SSE {
                let sse_transport = match tokio::time::timeout_at(
                    deadline,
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
                let service = match tokio::time::timeout_at(
                    deadline,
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
                return match tokio::time::timeout_at(
                    deadline,
                    finish(name, service, events, roots, None, active_call_requests),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => Err(connect_error_message(
                        name,
                        "Request 'tools/list' timed out",
                        "",
                    )),
                };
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
            let service = match tokio::time::timeout_at(
                deadline,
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
            return match tokio::time::timeout_at(
                deadline,
                finish(name, service, events, roots, None, active_call_requests),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(connect_error_message(
                    name,
                    "Request 'tools/list' timed out",
                    "",
                )),
            };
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
        let child_kill = Arc::new(ChildKillHandle::new(transport.id()));
        let transport = KillOnDropChildTransport::new(transport, Arc::clone(&child_kill));
        let ring = Arc::new(Mutex::new(StderrRing {
            bytes: Vec::new(),
            truncated: false,
        }));
        let drain = stderr.map(|stderr| tokio::spawn(drain_stderr(stderr, ring.clone())));
        let deadline = tokio::time::Instant::now() + handshake_budget;
        let (handler, events, roots, active_call_requests) =
            server_messages(name, self.binding.clone());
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
            Ok(Ok(service)) => {
                match tokio::time::timeout_at(
                    deadline,
                    finish(
                        name,
                        service,
                        events,
                        roots,
                        Some(Arc::clone(&child_kill)),
                        active_call_requests,
                    ),
                )
                .await
                {
                    Ok(Ok(connected)) => Ok(connected),
                    Ok(Err(error)) => {
                        child_kill.force_kill();
                        Err(failure(error).await)
                    }
                    Err(_) => {
                        child_kill.force_kill();
                        Err(failure("Request 'tools/list' timed out".into()).await)
                    }
                }
            }
            Ok(Err(error)) => {
                child_kill.force_kill();
                Err(failure(describe_initialize_error(&error.to_string())).await)
            }
            Err(_) => {
                child_kill.force_kill();
                Err(failure("Request 'initialize' timed out".into()).await)
            }
        }
    }
}

#[cfg(all(test, unix))]
#[path = "rmcp_session_tests.rs"]
mod tests;
