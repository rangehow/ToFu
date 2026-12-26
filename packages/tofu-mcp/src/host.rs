//! JSON-lines host protocol: the Python binding (`packages/tofu-mcp/src`) and
//! the differential tests drive the Rust MCP client through it.
//!
//! One JSON object per line on stdin: `{"id", "method", "params"}`. Each
//! request runs as its own task; the answer is `{"id", "result"}` or
//! `{"id", "error": {"kind", "message"}}` with the relay's failure categories.
//! `audit` and `log` notifications (`{"method", "params"}`) carry the bridge's
//! audit records and log lines. `cancel {"id"}` stops a running call the way
//! an owner's Stop does. EOF on stdin disconnects every server and exits.

use crate::bridge::{Bridge, Hooks, McpRoot};
use crate::callback::CallbackChannel;
use crate::errors::CallError;
use crate::relay::{call_options, RelayServer};
use crate::rmcp_session::{OwnedEnvContext, RmcpConnector, MCP_CONNECT_TIMEOUT};
use crate::stdio_env::{build_stdio_environment, Env, EnvContext};
use crate::transport::VaultResolver;
use crate::{coerce, names, queue_policy, result, transport};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, RwLock};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
#[cfg(feature = "native-network")]
use tofu_core_utils::mcp_settings::{McpSettingsError, McpSettingsFile};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Default, Clone)]
struct Settings {
    runtime_base: String,
    repo_root: String,
    python_minor: String,
    policy_path_template: String,
    vault: BTreeMap<String, String>,
    pool_proxy: Option<String>,
    reviewed_read_only: BTreeMap<String, BTreeSet<String>>,
}

impl Settings {
    fn policy_path(&self, owner: u64) -> String {
        self.policy_path_template
            .replace("{owner}", &owner.to_string())
    }
}

struct MapVault(BTreeMap<String, String>);

impl VaultResolver for MapVault {
    fn resolve(&self, entry: &str) -> Option<String> {
        self.0.get(entry).cloned()
    }
}

struct HostHooks {
    owner: Option<u64>,
    out: mpsc::UnboundedSender<Value>,
    settings: Arc<RwLock<Settings>>,
}

impl Hooks for HostHooks {
    fn audit(&self, event: &str, fields: Map<String, Value>) {
        let _ = self
            .out
            .send(json!({"method": "audit", "params": {"event": event, "fields": fields}}));
    }
    fn log(&self, level: &str, message: &str) {
        let _ = self
            .out
            .send(json!({"method": "log", "params": {"level": level, "message": message}}));
    }
    fn policy_path(&self, owner: u64) -> String {
        self.settings
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .policy_path(owner)
    }
    fn reviewed_read_only(&self, server: &str, _config: &Value) -> BTreeSet<String> {
        let settings = self.settings.read().unwrap_or_else(|p| p.into_inner());
        settings
            .reviewed_read_only
            .get(server)
            .cloned()
            .unwrap_or_default()
    }
    fn has_progress_sink(&self) -> bool {
        true
    }
    fn on_progress(&self, server: &str, progress: Value) {
        let _ = self.out.send(json!({
            "method": "mcp_progress",
            "params": {
                "owner_user_id": self.owner,
                "server": server,
                "progress": progress,
            }
        }));
    }
    fn on_notification(&self, server: &str, method: &str, params: Value) {
        let _ = self.out.send(json!({
            "method": "mcp_notification",
            "params": {
                "owner_user_id": self.owner,
                "server": server,
                "notification": method,
                "data": params,
            }
        }));
    }
    fn on_catalog_changed(&self, server: &str, generation: u64, mut delta: Value) {
        if let Some(obj) = delta.as_object_mut() {
            obj.insert("owner_user_id".into(), json!(self.owner));
            obj.entry("server").or_insert_with(|| json!(server));
            obj.entry("generation").or_insert_with(|| json!(generation));
        }
        let _ = self.out.send(json!({
            "method": "mcp_catalog_changed",
            "params": delta,
        }));
    }
}

struct Host {
    /// Host-to-binding calls (`callback.rs`), shared with every owner that needs them.
    binding: Arc<dyn crate::callback::BindingCalls>,
    bound_owner: Option<u64>,
    #[cfg(feature = "native-network")]
    saved_settings: Option<std::path::PathBuf>,
    #[cfg(feature = "native-network")]
    github: Option<Arc<crate::network::github_outbox::GitHubMount>>,
    #[cfg(feature = "native-network")]
    search: Option<crate::managed_search::ManagedSearch>,
    settings: Arc<RwLock<Settings>>,
    bridges: Mutex<BTreeMap<Option<u64>, Arc<Bridge>>>,
    calls: Mutex<BTreeMap<String, CancellationToken>>,
    relay: tokio::sync::Mutex<Option<Arc<RelayServer>>>,
    out: mpsc::UnboundedSender<Value>,
}

fn process_env() -> Env {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

fn str_param<'a>(params: &'a Value, key: &str) -> Result<&'a str, CallError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| CallError::Invalid(format!("missing string parameter {key}")))
}

fn owner_param(params: &Value) -> Result<Option<u64>, CallError> {
    match params.get("owner_user_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) if n.as_u64().is_some_and(|v| v > 0) => Ok(n.as_u64()),
        Some(_) => Err(CallError::Invalid(
            "MCP owner_user_id must be a positive integer".into(),
        )),
    }
}

#[cfg(feature = "native-network")]
fn settings_connection_error(error: McpSettingsError) -> &'static str {
    match error {
        McpSettingsError::Missing => McpSettingsError::Changed.code(),
        error => error.code(),
    }
}

impl Host {
    #[cfg(feature = "native-network")]
    fn saved_settings_owner(&self, params: &Value) -> Result<(u64, &std::path::Path), CallError> {
        let invalid =
            || CallError::Invalid("Saved MCP Settings require the host's bound owner".into());
        let owner = owner_param(params)?
            .filter(|owner| Some(*owner) == self.bound_owner)
            .ok_or_else(invalid)?;
        let path = self.saved_settings.as_deref().ok_or_else(invalid)?;
        Ok((owner, path))
    }

    fn owner(&self, params: &Value) -> Result<Option<u64>, CallError> {
        let requested = owner_param(params)?;
        if let Some(bound_owner) = self.bound_owner {
            if requested.is_some_and(|owner| owner != bound_owner) {
                return Err(CallError::Invalid(
                    "MCP request belongs to a different owner".into(),
                ));
            }
            return Ok(Some(bound_owner));
        }
        Ok(requested)
    }

    fn bridge(self: &Arc<Self>, owner: Option<u64>) -> Arc<Bridge> {
        let mut bridges = self.bridges.lock().unwrap_or_else(|p| p.into_inner());
        bridges
            .entry(owner)
            .or_insert_with(|| {
                let settings = self.settings.clone();
                let context = Arc::new(move || {
                    let s = settings.read().unwrap_or_else(|p| p.into_inner()).clone();
                    let template = s.clone();
                    OwnedEnvContext {
                        process_env: process_env(),
                        runtime_base: s.runtime_base.clone(),
                        repo_root: s.repo_root.clone(),
                        python_minor: s.python_minor.clone(),
                        policy_path: Arc::new(move |owner| template.policy_path(owner)),
                        vault: Arc::new(MapVault(s.vault.clone())),
                        pool_proxy: s.pool_proxy.clone(),
                    }
                });
                let connector = Arc::new(RmcpConnector {
                    context,
                    connect_timeout: MCP_CONNECT_TIMEOUT,
                    binding: self.binding.clone(),
                });
                let hooks = Arc::new(HostHooks {
                    owner,
                    out: self.out.clone(),
                    settings: self.settings.clone(),
                });
                let bridge = Bridge::new(owner, connector, hooks)
                    .with_binding(self.binding.clone())
                    .shared();
                bridge.start_maintenance();
                bridge
            })
            .clone()
    }

    async fn dispatch(
        self: &Arc<Self>,
        id: &str,
        method: &str,
        params: &Value,
    ) -> Result<Value, CallError> {
        if self.bound_owner.is_some() {
            self.owner(params)?;
        }
        match method {
            #[cfg(feature = "native-network")]
            "native_cloud_drive_op" => {
                if self.bound_owner.is_none() {
                    return Err(CallError::Invalid(
                        "Cloud drive operations require an owner-bound execution host.".into(),
                    ));
                }
                let network = Arc::new(crate::network::NetworkClient::exact(
                    self.binding.clone(),
                    None,
                ));
                let cancel = CancellationToken::new();
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(id.to_owned(), cancel.clone());
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(CallError::Cancelled("Cloud drive operation cancelled.".into())),
                    result = crate::managed_cloud_drive::execute(network, params) => result,
                };
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(id);
                result
            }
            #[cfg(feature = "native-network")]
            "native_gdrive_refresh" | "native_gdrive_op" => {
                if self.bound_owner.is_none() {
                    return Err(CallError::Invalid(
                        "Google Drive requires an owner-bound execution host.".into(),
                    ));
                }
                let network = Arc::new(crate::network::NetworkClient::exact(
                    self.binding.clone(),
                    None,
                ));
                let cancel = CancellationToken::new();
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(id.to_owned(), cancel.clone());
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(CallError::Cancelled("Google Drive operation cancelled.".into())),
                    result = async {
                        match method {
                            "native_gdrive_refresh" => crate::managed_gdrive::refresh(network, str_param(params, "form")?).await,
                            _ => crate::managed_gdrive::execute(network, params).await,
                        }
                    } => result,
                };
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(id);
                result
            }
            #[cfg(feature = "native-network")]
            "native_colab_refresh"
            | "native_colab_cell"
            | "native_colab_download"
            | "native_colab_resolve_runtime" => {
                if self.bound_owner.is_none() {
                    return Err(CallError::Invalid(
                        "Colab requires an owner-bound execution host.".into(),
                    ));
                }
                let network = Arc::new(crate::network::NetworkClient::exact(
                    self.binding.clone(),
                    None,
                ));
                let cancel = CancellationToken::new();
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(id.to_owned(), cancel.clone());
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(CallError::Cancelled("Colab operation cancelled.".into())),
                    result = async {
                        match method {
                            "native_colab_refresh" => crate::managed_colab::refresh(network, str_param(params, "form")?).await,
                            "native_colab_download" => crate::managed_colab::download(network, params).await,
                            "native_colab_resolve_runtime" => crate::managed_colab::resolve_runtime(network, params).await,
                            _ => crate::managed_colab::cell(network, params).await,
                        }
                    } => result,
                };
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(id);
                result
            }
            #[cfg(feature = "native-network")]
            "native_web_search" => {
                let search = self.search.as_ref().ok_or_else(|| {
                    CallError::Invalid("Web search requires an owner-bound host".into())
                })?;
                let cancel = CancellationToken::new();
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(id.to_owned(), cancel.clone());
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(CallError::Cancelled("Web search cancelled".into())),
                    result = search.run(params) => result,
                };
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(id);
                result
            }
            #[cfg(feature = "native-network")]
            "channel_github_account_probe" => {
                if self.bound_owner.is_none() {
                    return Err(CallError::Invalid(
                        "GitHub probe requires an owner-bound child".into(),
                    ));
                }
                let network = crate::network::NetworkClient::exact(
                    self.binding.clone(),
                    Some("global".into()),
                );
                match crate::network::github_account::prepare(&network, params).await {
                    Ok(account) => Ok(account),
                    Err(code) => Ok(json!({"error": code})),
                }
            }
            #[cfg(feature = "native-network")]
            "channel_pending_delivery_plan" | "channel_pending_observations_append" => {
                if params
                    .as_object()
                    .is_none_or(|fields| fields.keys().any(|key| key != "owner_user_id"))
                {
                    return Err(CallError::Invalid(
                        "Unexpected channel delivery plan parameter".into(),
                    ));
                }
                let worker = self.github.as_ref().ok_or_else(|| {
                    CallError::Error("Channel delivery plan requires an owner-bound worker".into())
                })?;
                worker
                    .pending_delivery_plan(method == "channel_pending_observations_append")
                    .await
                    .map_err(|_| CallError::Error("Pending channel delivery unavailable".into()))
            }
            #[cfg(feature = "native-network")]
            "channel_outbox_wake" => {
                let worker = self.github.as_ref().ok_or_else(|| {
                    CallError::Error("GitHub outbox worker is unavailable".into())
                })?;
                worker
                    .wake()
                    .map_err(|_| CallError::Error("GitHub outbox storage is unavailable".into()))?;
                Ok(json!({"woken": true}))
            }
            "configure" => {
                let mut settings = self.settings.write().unwrap_or_else(|p| p.into_inner());
                let text = |key: &str| {
                    params
                        .get(key)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                settings.runtime_base = text("runtime_base");
                settings.repo_root = text("repo_root");
                settings.python_minor = text("python_minor");
                settings.policy_path_template = text("policy_path_template");
                settings.pool_proxy = params
                    .get("pool_proxy")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                settings.vault = params
                    .get("vault")
                    .and_then(Value::as_object)
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
                settings.reviewed_read_only = params
                    .get("reviewed_read_only")
                    .and_then(Value::as_object)
                    .map(|m| {
                        m.iter()
                            .map(|(k, v)| {
                                let names = v
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string);
                                (k.clone(), names.collect())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(Value::Null)
            }
            "connect_server" => {
                let bridge = self.bridge(self.owner(params)?);
                let config = params.get("config").cloned().unwrap_or(json!({}));
                bridge
                    .connect_server(str_param(params, "name")?, config)
                    .await
                    .map(|tools| json!(tools))
                    .map_err(CallError::Error)
            }
            #[cfg(feature = "native-network")]
            "reenable_saved_server" => {
                let (owner, path) = self.saved_settings_owner(params)?;
                let name = str_param(params, "name")?;
                let expected = params
                    .get("config")
                    .filter(|row| row["enabled"].as_bool() == Some(false))
                    .ok_or_else(|| {
                        CallError::Invalid("Missing disabled MCP configuration".into())
                    })?;
                let mut enabled = expected.clone();
                enabled["enabled"] = Value::Bool(true);
                let bridge = self.bridge(Some(owner));
                Ok(bridge
                    .connect_saved_server_before_publish(name, enabled.clone(), || {
                        McpSettingsFile::open(path)
                            .and_then(|file| file.enable(name, expected, &enabled))
                            .map_err(settings_connection_error)
                    })
                    .await)
            }
            #[cfg(feature = "native-network")]
            "connect_saved_server" | "connect_saved_servers" => {
                let (owner, path) = self.saved_settings_owner(params)?;
                let bridge = self.bridge(Some(owner));
                let connect = |name: &str, config: &Value| {
                    let name = name.to_owned();
                    let config = config.clone();
                    let bridge = &bridge;
                    async move {
                        let receipt = bridge
                            .connect_saved_server_before_publish(&name, config.clone(), || {
                                McpSettingsFile::open(path)
                                    .and_then(|file| file.confirm(&name, &config))
                                    .map_err(settings_connection_error)
                            })
                            .await;
                        (name, receipt)
                    }
                };
                if method == "connect_saved_server" {
                    let name = str_param(params, "name")?;
                    let config = params
                        .get("config")
                        .filter(|value| value.is_object())
                        .ok_or_else(|| {
                            CallError::Invalid("Missing saved MCP configuration".into())
                        })?;
                    return Ok(connect(name, config).await.1);
                }
                let configs = params
                    .get("configs")
                    .and_then(Value::as_object)
                    .filter(|map| map.values().all(Value::is_object))
                    .ok_or_else(|| CallError::Invalid("Missing saved MCP configurations".into()))?;
                let settled = futures::future::join_all(
                    configs.iter().map(|(name, config)| connect(name, config)),
                )
                .await;
                let connected: Map<_, _> = settled
                    .into_iter()
                    .filter(|(_, receipt)| receipt["tools"].is_array())
                    .collect();
                Ok(json!({"connections": connected}))
            }
            #[cfg(feature = "native-network")]
            "replace_saved_tool_filter" => {
                let (owner, path) = self.saved_settings_owner(params)?;
                let name = str_param(params, "name")?;
                let mut tools: Vec<_> = params["tools"]
                    .as_array()
                    .and_then(|tools| {
                        tools
                            .iter()
                            .map(|tool| {
                                tool.as_str()
                                    .filter(|name| !name.trim().is_empty())
                                    .map(str::to_owned)
                            })
                            .collect::<Option<Vec<_>>>()
                    })
                    .ok_or_else(|| CallError::Invalid("Missing disabled MCP tool list".into()))?;
                tools.sort();
                tools.dedup();
                let bridge = self
                    .bridges
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&Some(owner))
                    .cloned();
                let result = match bridge {
                    Some(bridge) => bridge.replace_saved_tool_filter(path, name, &tools).await,
                    None => McpSettingsFile::open(path)
                        .and_then(|file| file.replace_disabled_tools(name, &tools))
                        .map(|_| json!({"applied":false,"mcp_tool_summary":{"servers":[],"total":0}})),
                };
                Ok(result.unwrap_or_else(|error| json!({"error":error.code()})))
            }
            #[cfg(feature = "native-network")]
            "remove_saved_server" => {
                let (owner, path) = self.saved_settings_owner(params)?;
                let name = str_param(params, "name")?;
                let bridge = self
                    .bridges
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&Some(owner))
                    .cloned();
                Ok(match bridge {
                    Some(bridge) => bridge.remove_saved_server(path, name).await,
                    None => match McpSettingsFile::remove_offline(path, name) {
                        Ok(()) => json!({"removed":true}),
                        Err(error) => json!({"error":error.code()}),
                    },
                })
            }
            "configure_server" => {
                let bridge = self.bridge(self.owner(params)?);
                bridge.configure(
                    str_param(params, "name")?,
                    params.get("config").cloned().unwrap_or(json!({})),
                );
                Ok(Value::Null)
            }
            "set_disabled_tools" => {
                let tools: Vec<String> = params
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                self.bridge(self.owner(params)?)
                    .set_disabled_tools(str_param(params, "name")?, &tools);
                Ok(Value::Null)
            }
            "call_tool" | "call_tool_document" => {
                let bridge = self.bridge(self.owner(params)?);
                let cancel = CancellationToken::new();
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(id.to_string(), cancel.clone());
                let name = str_param(params, "name")?.to_string();
                let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
                let outcome = if method == "call_tool" {
                    match call_options(params, Some(cancel)) {
                        Ok(mut options) => {
                            options.request_id = Some(id.to_owned());
                            bridge
                                .call_tool(&name, arguments, options)
                                .await
                                .map(|o| o.relay_encode())
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    let timeout = match params.get("timeout") {
                        None | Some(Value::Null) => Ok(None),
                        Some(Value::Number(n)) if n.is_i64() => Ok(n.as_i64()),
                        Some(_) => Err(CallError::Invalid(
                            "MCP document timeout must be a positive integer or None".into(),
                        )),
                    };
                    match timeout {
                        Ok(timeout) => {
                            bridge
                                .call_tool_document(&name, arguments, timeout, Some(cancel))
                                .await
                        }
                        Err(error) => Err(error),
                    }
                };
                self.calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(id);
                outcome
            }
            "cancel" => {
                let target = params
                    .get("id")
                    .map(crate::pyos::py_str)
                    .unwrap_or_default();
                if let Some(token) = self
                    .calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&target)
                {
                    token.cancel();
                }
                Ok(Value::Null)
            }
            "catalog" => Ok(self.bridge(self.owner(params)?).catalog_mirror(
                params
                    .get("known")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )),
            "list_servers" => Ok(Value::Array(
                self.bridge(self.owner(params)?).list_servers(),
            )),
            "tool_index_rows" => Ok(Value::Array(
                self.bridge(self.owner(params)?)
                    .tool_index_rows()
                    .into_iter()
                    .map(|(n, i, d)| json!([n, i, d]))
                    .collect(),
            )),
            "openai_tool_defs" => Ok(Value::Array(
                self.bridge(self.owner(params)?).get_openai_tool_defs(),
            )),
            "park" => {
                self.bridge(self.owner(params)?)
                    .park(str_param(params, "name")?)
                    .await;
                Ok(Value::Null)
            }
            "disconnect_all" => {
                self.bridge(self.owner(params)?).disconnect_all().await;
                Ok(Value::Null)
            }
            "relay_start" => {
                let path =
                    crate::relay::record_path(std::path::Path::new(str_param(params, "project")?));
                let host = self.clone();
                let bridges: crate::relay::Bridges =
                    Arc::new(move |owner| host.bridge(Some(owner)));
                let server = RelayServer::start(path.clone(), bridges)
                    .await
                    .map_err(|e| CallError::Error(e.to_string()))?;
                *self.relay.lock().await = Some(server);
                Ok(json!({"path": path.to_string_lossy()}))
            }
            "relay_stop" => {
                if let Some(server) = self.relay.lock().await.take() {
                    server.close().await;
                }
                Ok(Value::Null)
            }
            "policy_check" => {
                let meta = params.get("meta").and_then(Value::as_object);
                let outcome = queue_policy::submission_refusal(
                    str_param(params, "server")?,
                    params.get("config").filter(|c| !c.is_null()),
                    str_param(params, "tool")?,
                    params.get("arguments").unwrap_or(&Value::Null),
                    params
                        .get("policy_path")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    meta,
                );
                Ok(json!({"refusal": outcome.refusal, "default_note": outcome.default_note}))
            }
            "load_policy" => {
                let policy = queue_policy::load_policy(
                    params
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
                Ok(
                    json!({"path": policy.path, "entries": policy.entries, "default_reason": policy.default_reason,
                          "source": policy.source(), "described": policy.described()}),
                )
            }
            "cli_submission_request" => {
                let argv: Vec<String> = params
                    .get("argv")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(crate::pyos::py_str)
                    .collect();
                Ok(
                    match queue_policy::submission_request(&argv, str_param(params, "cwd")?) {
                        Some((queues, unknown)) => json!([queues, unknown]),
                        None => Value::Null,
                    },
                )
            }
            "stdio_environment" => {
                let process: Env = params
                    .get("process_env")
                    .and_then(Value::as_object)
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
                let text = |key: &str| {
                    params
                        .get(key)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                let template = text("policy_path_template");
                let policy = move |owner: u64| template.replace("{owner}", &owner.to_string());
                let vault = MapVault(
                    params
                        .get("vault")
                        .and_then(Value::as_object)
                        .map(|m| {
                            m.iter()
                                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                                .collect()
                        })
                        .unwrap_or_default(),
                );
                let ctx = EnvContext {
                    process_env: process,
                    runtime_base: text("runtime_base"),
                    repo_root: text("repo_root"),
                    python_minor: text("python_minor"),
                    policy_path: &policy,
                    vault: &vault,
                    pool_proxy: params
                        .get("pool_proxy")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    prepare_directories: params.get("prepare_directories")
                        != Some(&Value::Bool(false)),
                };
                let config = params.get("config").cloned().unwrap_or(Value::Null);
                build_stdio_environment(&config, self.owner(params)?, &ctx)
                    .map(|env| json!(env))
                    .map_err(CallError::Invalid)
            }
            "redact_config" => {
                let (out, unknown) =
                    transport::redact_config(params.get("config").unwrap_or(&Value::Null));
                Ok(json!({"config": out, "withheld": unknown}))
            }
            "scrub_text" => Ok(json!(transport::scrub_text(str_param(params, "text")?))),
            "header_env_keys" => Ok(json!(transport::header_env_keys(
                params.get("config").unwrap_or(&Value::Null)
            ))),
            "coerce" => Ok(coerce::coerce_args_to_schema(
                params.get("arguments").unwrap_or(&Value::Null),
                params.get("schema").unwrap_or(&Value::Null),
            )),
            "project_result" => {
                let projected =
                    result::project_call_result(params.get("result").unwrap_or(&Value::Null));
                Ok(result::CallOutput::Result(projected).relay_encode())
            }
            "namespaced_names" => {
                let tools: Vec<String> = params
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                Ok(json!(names::namespaced_tool_names(
                    str_param(params, "server")?,
                    tools.iter().map(String::as_str)
                )))
            }
            "schema_hash" => Ok(json!(crate::bridge::schema_hash(
                params.get("tool").unwrap_or(&Value::Null)
            ))),
            "tool_safety" => Ok(Value::Object(
                self.bridge(self.owner(params)?).get_tool_safety(),
            )),
            "tool_catalog_generation" => Ok(json!(self
                .bridge(self.owner(params)?)
                .tool_catalog_generation())),
            "server_config" => Ok(self
                .bridge(self.owner(params)?)
                .server_config(str_param(params, "name")?)),
            "relay_active_calls" => Ok(json!(self
                .relay
                .lock()
                .await
                .as_ref()
                .map_or(0, |server| server.active_calls()))),
            "merge_result_parts" => Ok(json!(result::merge_result_parts(
                str_param(params, "text")?,
                params.get("structured").and_then(Value::as_str)
            ))),
            "extract_structured_content" => {
                result::extract_structured_content(params.get("result").unwrap_or(&Value::Null))
                    .map(|text| json!(text))
                    .map_err(CallError::Invalid)
            }
            "index_tool" => Ok(crate::bridge::index_row(
                str_param(params, "server")?,
                params.get("tool").unwrap_or(&Value::Null),
                params
                    .get("catalog_version")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )),
            "tool_result_is_error" => Ok(json!(result::tool_result_is_error(
                params.get("result").unwrap_or(&Value::Null)
            ))),
            launcher if launcher.starts_with("launcher.") => {
                crate::launcher::dispatch(
                    &launcher["launcher.".len()..],
                    params,
                    self.binding.clone(),
                )
                .await
            }
            m if m.starts_with("updates.") => {
                let bridge = self.bridge(self.owner(params)?);
                crate::updates::host_call(
                    &m["updates.".len()..],
                    params,
                    self.binding.clone(),
                    &bridge,
                )
                .await
            }
            "network_get" => crate::network::host_get(self.binding.clone(), params).await,
            #[cfg(feature = "native-network")]
            "native_automation_mcp_catalog" => {
                let (owner, path) = self.saved_settings_owner(params)?;
                let servers: Vec<_> = params["servers"]
                    .as_array()
                    .and_then(|names| names.iter().map(Value::as_str).collect::<Option<_>>())
                    .ok_or_else(|| {
                        CallError::Invalid("The automation MCP selection is invalid".into())
                    })?;
                let rows = {
                    let file = McpSettingsFile::open(path)
                        .map_err(|error| CallError::Invalid(error.code().into()))?;
                    servers
                        .iter()
                        .map(|name| {
                            file.server(name)
                                .filter(|row| {
                                    row.is_object()
                                        && row.get("enabled").is_none_or(|value| value == true)
                                })
                                .map(|row| (*name, row.clone()))
                                .ok_or_else(|| {
                                    CallError::Invalid(
                                        "A selected MCP server is unavailable".into(),
                                    )
                                })
                        })
                        .collect::<Result<Vec<_>, _>>()?
                };
                let bridge = self.bridge(Some(owner));
                let cancel = CancellationToken::new();
                self.calls
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(id.into(), cancel.clone());
                let connects =
                    futures::future::try_join_all(rows.into_iter().map(|(name, config)| {
                        let bridge = &bridge;
                        async move {
                            let result = bridge
                                .connect_saved_server_before_publish(name, config.clone(), || {
                                    McpSettingsFile::open(path)
                                        .and_then(|file| file.confirm(name, &config))
                                        .map_err(settings_connection_error)
                                })
                                .await;
                            if !result["tools"].is_array() {
                                return Err(CallError::Invalid(
                                    "A selected MCP server could not be verified".into(),
                                ));
                            }
                            Ok(())
                        }
                    }));
                let result = tokio::select! {
                    result = connects => result.map(|_| bridge.automation_read_catalog(&servers)),
                    () = cancel.cancelled() => Err(CallError::Cancelled("Automation MCP selection cancelled".into())),
                };
                self.calls
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(id);
                result
            }
            #[cfg(feature = "native-network")]
            "native_automation_mcp_read" => {
                let (owner, path) = self.saved_settings_owner(params)?;
                let name = str_param(params, "name")?;
                let proof = str_param(params, "proof")?;
                let bridge = self.bridge(Some(owner));
                let cancel = CancellationToken::new();
                self.calls
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(id.into(), cancel.clone());
                let result = bridge
                    .automation_read(name, proof, params["arguments"].clone(), path, cancel)
                    .await
                    .map(|output| output.relay_encode());
                self.calls
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(id);
                result
            }
            #[cfg(all(feature = "native-network", target_os = "linux"))]
            "native_skill_metadata_admit" => {
                self.saved_settings_owner(params)?;
                crate::network::skill_archive::admit_metadata(
                    self.binding.as_ref(),
                    str_param(params, "environment")?,
                )
                .await
            }
            #[cfg(all(feature = "native-network", target_os = "linux"))]
            "native_skill_archive" => {
                let (owner, settings) = self.saved_settings_owner(params)?;
                let data_root = settings.ancestors().nth(3).ok_or_else(|| {
                    CallError::Invalid("Missing owned skill archive data directory".into())
                })?;
                let network = crate::network::NetworkClient::exact(
                    self.binding.clone(),
                    Some("global".into()),
                );
                let cancel = CancellationToken::new();
                self.calls
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(id.into(), cancel.clone());
                let result = crate::network::skill_archive::download(
                    &network, data_root, owner, params, &cancel,
                )
                .await;
                self.calls
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(id);
                result
            }
            m if m.starts_with("credentials.") => {
                self.bridge(self.owner(params)?)
                    .credentials_host_call(&m["credentials.".len()..], params)
                    .await
            }
            "sweep_once" => {
                self.bridge(self.owner(params)?).sweep_once().await;
                Ok(Value::Null)
            }
            "breaker_state" => Ok(self
                .bridge(self.owner(params)?)
                .get_breaker_state(str_param(params, "name")?)
                .unwrap_or(Value::Null)),
            "retry_failed_first_connect" => {
                let config = params.get("config").cloned().unwrap_or(Value::Null);
                self.bridge(self.owner(params)?)
                    .retry_failed_first_connect(str_param(params, "name")?, &config);
                Ok(Value::Null)
            }
            "lifecycle_state" => Ok(self
                .bridge(self.owner(params)?)
                .lifecycle_state(str_param(params, "name")?)),
            "advance_clock" => {
                self.bridge(self.owner(params)?).advance_clock(
                    params
                        .get("seconds")
                        .and_then(Value::as_f64)
                        .unwrap_or_default(),
                );
                Ok(Value::Null)
            }
            "park_idle" => Ok(json!(
                self.bridge(self.owner(params)?)
                    .park_idle_stdio_server(str_param(params, "name")?)
                    .await
            )),
            "reconnect_server" => self
                .bridge(self.owner(params)?)
                .reconnect_server(str_param(params, "name")?)
                .await
                .map(|()| Value::Null)
                .map_err(CallError::Error),
            "disconnect_saved_server" | "disconnect_saved_servers" => {
                let owner = owner_param(params)?;
                if owner.is_none() || owner != self.bound_owner {
                    return Err(CallError::Invalid(
                        "Saved MCP disconnection requires the host's bound owner".into(),
                    ));
                }
                let bridge = self
                    .bridges
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&owner)
                    .cloned();
                if method == "disconnect_saved_server" {
                    let name = str_param(params, "name")?;
                    let confirmed = match bridge {
                        Some(bridge) => bridge.disconnect_saved_server(name).await,
                        None => true,
                    };
                    return Ok(json!({"disconnected":confirmed}));
                }
                let names = params["names"]
                    .as_array()
                    .and_then(|names| {
                        names
                            .iter()
                            .map(|name| name.as_str().map(str::to_owned))
                            .collect::<Option<BTreeSet<_>>>()
                    })
                    .ok_or_else(|| CallError::Invalid("Missing saved MCP server names".into()))?;
                let disconnections = match bridge {
                    Some(bridge) => bridge.disconnect_saved_servers(names).await,
                    None => names.into_iter().map(|name| (name, true)).collect(),
                };
                Ok(json!({"disconnections":disconnections}))
            }
            "disconnect_server" => self
                .bridge(self.owner(params)?)
                .disconnect_one(
                    str_param(params, "name")?,
                    params.get("forget") == Some(&Value::Bool(true)),
                    false,
                )
                .await
                .map(|closed| json!(closed))
                .map_err(CallError::Invalid),
            "connect_all" => self
                .bridge(self.owner(params)?)
                .connect_all()
                .await
                .map(Value::Object),
            "classify_error" => Ok(Bridge::classify_error(
                params.get("code").unwrap_or(&Value::Null),
                params
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )),
            m if m.starts_with("tool_search.") => {
                let bridge = match params.get("owner_user_id") {
                    None => None,
                    Some(_) => Some(self.bridge(self.owner(params)?)),
                };
                crate::tool_search::host_call(&*self.binding, bridge, m, params).await
            }
            m if m.starts_with("progressive.") => {
                let bridge = self.bridge(self.owner(params)?);
                crate::progressive::host_call(&bridge, m, params).await
            }
            "resources.list" => {
                let bridge = self.bridge(self.owner(params)?);
                let resources = bridge.list_resources(str_param(params, "server")?).await?;
                Ok(json!({"resources": resources}))
            }
            "resources.read" => {
                let bridge = self.bridge(self.owner(params)?);
                bridge
                    .read_resource(str_param(params, "server")?, str_param(params, "uri")?)
                    .await
            }
            "resources.templates.list" => {
                let bridge = self.bridge(self.owner(params)?);
                let templates = bridge
                    .list_resource_templates(str_param(params, "server")?)
                    .await?;
                Ok(json!({"resourceTemplates": templates}))
            }
            "resources.subscribe" => {
                let bridge = self.bridge(self.owner(params)?);
                bridge
                    .subscribe_resource(str_param(params, "server")?, str_param(params, "uri")?)
                    .await?;
                Ok(json!({"subscribed": true}))
            }
            "resources.unsubscribe" => {
                let bridge = self.bridge(self.owner(params)?);
                bridge
                    .unsubscribe_resource(str_param(params, "server")?, str_param(params, "uri")?)
                    .await?;
                Ok(json!({"unsubscribed": true}))
            }
            "prompts.list" => {
                let bridge = self.bridge(self.owner(params)?);
                let prompts = bridge.list_prompts(str_param(params, "server")?).await?;
                Ok(json!({"prompts": prompts}))
            }
            "prompts.get" => {
                let bridge = self.bridge(self.owner(params)?);
                let arguments = params.get("arguments").and_then(Value::as_object).cloned();
                bridge
                    .get_prompt(
                        str_param(params, "server")?,
                        str_param(params, "name")?,
                        arguments,
                    )
                    .await
            }
            "roots.list" => {
                let bridge = self.bridge(self.owner(params)?);
                Ok(json!({"roots": bridge.roots()}))
            }
            "roots.set" => {
                let bridge = self.bridge(self.owner(params)?);
                let raw_roots = params
                    .get("roots")
                    .and_then(Value::as_array)
                    .ok_or_else(|| CallError::Invalid("missing array parameter roots".into()))?;
                let mut roots = Vec::with_capacity(raw_roots.len());
                for item in raw_roots {
                    if let Some(uri) = item.as_str() {
                        roots.push(McpRoot::new(uri));
                    } else if let Ok(root) = serde_json::from_value::<McpRoot>(item.clone()) {
                        roots.push(root);
                    } else {
                        return Err(CallError::Invalid("invalid MCP root entry".into()));
                    }
                }
                let changed = bridge.set_roots(roots).await;
                Ok(json!({"changed": changed, "roots": bridge.roots()}))
            }
            "catalog.settings_snapshot" => {
                let owner = self.owner(params)?;
                let bridge = self
                    .bridges
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&owner)
                    .cloned();
                Ok(bridge.map_or_else(
                    || json!({"servers":{}}),
                    |bridge| bridge.settings_snapshot(),
                ))
            }
            "catalog.live_snapshot" | "catalog.live_management" => {
                let owner = self.owner(params)?;
                let bridge = self
                    .bridges
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&owner)
                    .cloned();
                let snapshot = bridge.and_then(|bridge| {
                    if method == "catalog.live_management" {
                        bridge.live_tool_inventory()
                    } else {
                        bridge.live_tool_catalog_snapshot().map(Value::Array)
                    }
                });
                Ok(snapshot.unwrap_or(Value::Null))
            }
            m if m.starts_with("catalog.") => {
                let bridge = self.bridge(self.owner(params)?);
                bridge.catalog_host_call(m, params).await
            }
            m if m.starts_with("connector_guidance.") => {
                crate::connector_guidance::host_call(&*self.binding, m, params).await
            }
            m if m.starts_with("registry.") => {
                crate::registry::host_call(&*self.binding, m, params).await
            }
            "ask_binding" => {
                let callback = str_param(params, "method")?;
                if self.bound_owner.is_some() && callback.starts_with("network.") {
                    return Err(CallError::Invalid(
                        "Native network callbacks belong to the transport".into(),
                    ));
                }
                self.binding
                    .ask(callback, params.get("params").cloned().unwrap_or(json!({})))
                    .await
            }
            _ => Err(CallError::Invalid(format!("unknown host method {method}"))),
        }
    }
}

/// Run the host on stdin/stdout until stdin closes.
pub async fn run() -> std::io::Result<()> {
    run_with_io(BufReader::new(tokio::io::stdin()), tokio::io::stdout()).await
}

/// Run the unbound host over caller-supplied async streams until EOF.
pub async fn run_with_io<R, W>(reader: R, writer: W) -> std::io::Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    serve_io(None, reader, writer, |binding| {
        Ok(HostCallbacks {
            binding,
            close: None,
            #[cfg(feature = "native-network")]
            saved_settings: None,
            #[cfg(feature = "native-network")]
            github: None,
            #[cfg(feature = "native-network")]
            search: None,
        })
    })
    .await
}

struct HostCallbacks {
    binding: Arc<dyn crate::callback::BindingCalls>,
    close: Option<Box<dyn FnOnce()>>,
    #[cfg(feature = "native-network")]
    saved_settings: Option<std::path::PathBuf>,
    #[cfg(feature = "native-network")]
    github: Option<Arc<crate::network::github_outbox::GitHubMount>>,
    #[cfg(feature = "native-network")]
    search: Option<crate::managed_search::ManagedSearch>,
}

/// Run the child bound to the resident's authenticated owner and Settings root.
#[cfg(feature = "native-network")]
pub async fn run_native(
    owner_id: u64,
    config_dir: std::path::PathBuf,
    channel_storage_config: Option<std::path::PathBuf>,
) -> std::io::Result<()> {
    run_native_with_io(
        owner_id,
        config_dir,
        channel_storage_config,
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
}

/// Run the owner-bound host over caller-supplied async streams until EOF.
#[cfg(feature = "native-network")]
pub async fn run_native_with_io<R, W>(
    owner_id: u64,
    config_dir: std::path::PathBuf,
    channel_storage_config: Option<std::path::PathBuf>,
    reader: R,
    writer: W,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use crate::network::native::NativeNetworkBinding;

    serve_io(Some(owner_id), reader, writer, |pipe| {
        let native = NativeNetworkBinding::for_process(
            owner_id,
            config_dir.clone(),
            tokio::runtime::Handle::current(),
            Some(pipe),
        )?;
        let github = channel_storage_config.map(|path| {
            Arc::new(crate::network::github_outbox::GitHubMount::new(
                owner_id,
                path,
                config_dir.clone(),
                native.clone(),
            ))
        });
        let saved_settings = config_dir
            .join("mcp_servers")
            .join(format!("{owner_id}.json"));
        let search = crate::managed_search::ManagedSearch::new(
            config_dir,
            native.exact_client(Some("global".into())),
        );
        let close = native.clone();
        Ok(HostCallbacks {
            binding: native,
            close: Some(Box::new(move || close.close())),
            saved_settings: Some(saved_settings),
            github,
            search: Some(search),
        })
    })
    .await
}

async fn read_bounded_line<R>(reader: &mut R, max_bytes: usize) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    let read = reader.take(limit).read_until(b'\n', &mut buf).await?;
    if read == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    }
    if buf.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("host input line exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

async fn serve_io<R, W>(
    owner: Option<u64>,
    mut reader: R,
    mut writer_out: W,
    wrap: impl FnOnce(Arc<CallbackChannel>) -> std::io::Result<HostCallbacks>,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (out, mut receiver) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        while let Some(message) = receiver.recv().await {
            if message.is_null() {
                return;
            }
            let mut line = serde_json::to_vec(&message).unwrap_or_default();
            line.push(b'\n');
            if writer_out.write_all(&line).await.is_err() || writer_out.flush().await.is_err() {
                return;
            }
        }
    });
    let pipe = Arc::new(CallbackChannel::new(out.clone()));
    let callbacks = wrap(pipe.clone())?;
    let host = Arc::new(Host {
        binding: callbacks.binding,
        bound_owner: owner,
        #[cfg(feature = "native-network")]
        saved_settings: callbacks.saved_settings,
        #[cfg(feature = "native-network")]
        github: callbacks.github,
        #[cfg(feature = "native-network")]
        search: callbacks.search,
        settings: Arc::new(RwLock::new(Settings::default())),
        bridges: Mutex::new(BTreeMap::new()),
        calls: Mutex::new(BTreeMap::new()),
        relay: tokio::sync::Mutex::new(None),
        out: out.clone(),
    });
    let mut tasks = Vec::new();
    let mut read_error = None;
    loop {
        let line = match read_bounded_line(&mut reader, MAX_FRAME_BODY_BYTES).await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                read_error = Some(error);
                break;
            }
        };
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(error) => {
                let _ = out.send(json!({"id": null, "error": {"kind": "invalid", "message": format!("not JSON: {error}")}}));
                continue;
            }
        };
        if message.get("reply").is_some() {
            pipe.resolve(&message);
            continue;
        }
        let host = host.clone();
        let out = out.clone();
        tasks.push(tokio::spawn(async move {
            let id = message.get("id").map(crate::pyos::py_str).unwrap_or_default();
            let method = message.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
            let params = message.get("params").cloned().unwrap_or(json!({}));
            let reply = match host.dispatch(&id, &method, &params).await {
                Ok(result) => json!({"id": message.get("id"), "result": result}),
                Err(error) => json!({"id": message.get("id"), "error": {"kind": error.kind(), "message": error.message()}}),
            };
            let _ = out.send(reply);
        }));
        tasks.retain(|task| !task.is_finished());
    }
    #[cfg(feature = "native-network")]
    if let Some(github) = host.github.as_ref() {
        github.close().await;
    }
    if let Some(close) = callbacks.close {
        close();
    }
    pipe.close();
    crate::launcher::shutdown().await;
    if let Some(server) = host.relay.lock().await.take() {
        server.close().await;
    }
    let bridges: Vec<Arc<Bridge>> = host
        .bridges
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .values()
        .cloned()
        .collect();
    for bridge in bridges {
        bridge.stop_maintenance();
        bridge.disconnect_all().await;
    }
    for task in tasks {
        task.abort();
    }
    let _ = out.send(Value::Null);
    let _ = writer.await;
    match read_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callback::BindingCalls;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct StubBinding {
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl StubBinding {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl BindingCalls for StubBinding {
        async fn ask(&self, method: &str, params: Value) -> Result<Value, CallError> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            match method {
                "ping.echo" => Ok(json!({"echoed": params})),
                other => Err(CallError::Unavailable(format!("no handler for {other}"))),
            }
        }
    }

    fn make_host(bound_owner: Option<u64>, binding: Arc<dyn BindingCalls>) -> Arc<Host> {
        let (out, _rx) = mpsc::unbounded_channel();
        Arc::new(Host {
            binding,
            bound_owner,
            #[cfg(feature = "native-network")]
            saved_settings: None,
            #[cfg(feature = "native-network")]
            github: None,
            #[cfg(feature = "native-network")]
            search: None,
            settings: Arc::new(RwLock::new(Settings::default())),
            bridges: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(BTreeMap::new()),
            relay: tokio::sync::Mutex::new(None),
            out,
        })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn owner_isolation_enforces_bound_owner_and_separates_unbound_owner_bridges() {
        let binding = StubBinding::new();

        // 1. Bound host (owner 42) rejects requests claiming a different owner (99).
        let bound = make_host(Some(42), binding.clone());
        let cross_owner = bound
            .dispatch("req-1", "list_servers", &json!({"owner_user_id": 99}))
            .await
            .unwrap_err();
        assert_eq!(cross_owner.kind(), "invalid");
        assert_eq!(
            cross_owner.message(),
            "MCP request belongs to a different owner"
        );

        // Invalid owner_user_id values (0, negative, string) fail closed.
        for bad in [json!(0), json!(-5), json!("42")] {
            let err = bound
                .dispatch("req-bad", "list_servers", &json!({"owner_user_id": bad}))
                .await
                .unwrap_err();
            assert_eq!(err.kind(), "invalid");
            assert_eq!(
                err.message(),
                "MCP owner_user_id must be a positive integer"
            );
        }

        // Omitted or matching owner_user_id resolves to the bound owner.
        assert_eq!(
            bound
                .dispatch("req-2", "list_servers", &json!({}))
                .await
                .unwrap(),
            json!([])
        );
        assert_eq!(
            bound
                .dispatch("req-3", "list_servers", &json!({"owner_user_id": 42}))
                .await
                .unwrap(),
            json!([])
        );

        // Bound host refuses raw network.* callbacks through ask_binding.
        let net_err = bound
            .dispatch(
                "req-net",
                "ask_binding",
                &json!({"method": "network.route_candidates"}),
            )
            .await
            .unwrap_err();
        assert_eq!(net_err.kind(), "invalid");
        assert_eq!(
            net_err.message(),
            "Native network callbacks belong to the transport"
        );

        // 2. Unbound host isolates per-owner bridges completely (owner 1 vs owner 2).
        let unbound = make_host(None, binding);
        unbound
            .dispatch(
                "cfg-1",
                "configure_server",
                &json!({"owner_user_id": 1, "name": "alpha", "config": {"command": "alpha-mcp"}}),
            )
            .await
            .unwrap();
        unbound
            .dispatch(
                "cfg-2",
                "configure_server",
                &json!({"owner_user_id": 2, "name": "beta", "config": {"command": "beta-mcp"}}),
            )
            .await
            .unwrap();

        let owner1_alpha = unbound
            .dispatch(
                "get-1",
                "server_config",
                &json!({"owner_user_id": 1, "name": "alpha"}),
            )
            .await
            .unwrap();
        assert_eq!(owner1_alpha["config"]["command"], "alpha-mcp");
        // Owner 2 cannot see Owner 1's server configuration.
        let owner2_alpha = unbound
            .dispatch(
                "get-2",
                "server_config",
                &json!({"owner_user_id": 2, "name": "alpha"}),
            )
            .await
            .unwrap();
        assert_eq!(owner2_alpha["config"], Value::Null);

        // Owner-bound-only native doors fail closed on an unbound host.
        #[cfg(feature = "native-network")]
        {
            for (method, expected) in [
                (
                    "native_gdrive_op",
                    "Google Drive requires an owner-bound execution host.",
                ),
                (
                    "native_colab_cell",
                    "Colab requires an owner-bound execution host.",
                ),
                (
                    "channel_github_account_probe",
                    "GitHub probe requires an owner-bound child",
                ),
                (
                    "disconnect_saved_server",
                    "Saved MCP disconnection requires the host's bound owner",
                ),
            ] {
                let err = unbound
                    .dispatch("gated", method, &json!({"owner_user_id": 1, "name": "x"}))
                    .await
                    .unwrap_err();
                assert_eq!(err.kind(), "invalid", "{method}");
                assert_eq!(err.message(), expected, "{method}");
            }
        }

        for bridge in bound.bridges.lock().unwrap().values() {
            bridge.stop_maintenance();
        }
        for bridge in unbound.bridges.lock().unwrap().values() {
            bridge.stop_maintenance();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dispatch_handles_core_methods_validation_and_unknown_methods() {
        let binding = StubBinding::new();
        let host = make_host(None, binding.clone());

        // Unknown method fails with exact invalid error.
        let unknown = host
            .dispatch("u1", "no_such_method", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(unknown.kind(), "invalid");
        assert_eq!(unknown.message(), "unknown host method no_such_method");

        // Missing required string param fails with exact invalid error.
        let missing = host
            .dispatch("m1", "scrub_text", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(missing.kind(), "invalid");
        assert_eq!(missing.message(), "missing string parameter text");

        // Configure + utility methods dispatch cleanly and return structured values.
        assert_eq!(
            host.dispatch(
                "c1",
                "configure",
                &json!({
                    "runtime_base": "/tmp/rt",
                    "policy_path_template": "/tmp/u{owner}/policy.json",
                    "vault": {"tok": "secret-val"},
                })
            )
            .await
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            host.settings.read().unwrap().policy_path(7),
            "/tmp/u7/policy.json"
        );

        let namespaced = host
            .dispatch(
                "n1",
                "namespaced_names",
                &json!({"server": "docs", "tools": ["read", "write"]}),
            )
            .await
            .unwrap();
        assert_eq!(
            namespaced,
            json!({"read": "mcp__docs__read", "write": "mcp__docs__write"})
        );

        let coerced = host
            .dispatch(
                "co1",
                "coerce",
                &json!({
                    "arguments": {"count": "42"},
                    "schema": {"type": "object", "properties": {"count": {"type": "integer"}}},
                }),
            )
            .await
            .unwrap();
        assert_eq!(coerced, json!({"count": 42}));

        let classified = host
            .dispatch(
                "cl1",
                "classify_error",
                &json!({"code": -32601, "message": "Method not found"}),
            )
            .await
            .unwrap();
        assert_eq!(classified["method_not_found"], json!(true));
        assert_eq!(classified["peer_answered"], json!(true));

        let echoed = host
            .dispatch(
                "a1",
                "ask_binding",
                &json!({"method": "ping.echo", "params": {"k": "v"}}),
            )
            .await
            .unwrap();
        assert_eq!(echoed, json!({"echoed": {"k": "v"}}));

        // Cancel on an active call token triggers cancellation deterministically.
        let token = CancellationToken::new();
        host.calls
            .lock()
            .unwrap()
            .insert("call-7".into(), token.clone());
        assert_eq!(
            host.dispatch("cx", "cancel", &json!({"id": "call-7"}))
                .await
                .unwrap(),
            Value::Null
        );
        assert!(token.is_cancelled());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn serve_io_rejects_malformed_json_replies_to_valid_lines_and_drains_on_eof() {
        let (mut client_write, server_read) = tokio::io::duplex(16 * 1024);
        let (server_write, client_read) = tokio::io::duplex(16 * 1024);
        let closed = Arc::new(AtomicBool::new(false));
        let closed_bg = closed.clone();
        let binding = StubBinding::new();

        let server_fut = serve_io(
            Some(7),
            BufReader::new(server_read),
            server_write,
            move |_pipe| {
                Ok(HostCallbacks {
                    binding,
                    close: Some(Box::new(move || {
                        closed_bg.store(true, Ordering::SeqCst);
                    })),
                    #[cfg(feature = "native-network")]
                    saved_settings: None,
                    #[cfg(feature = "native-network")]
                    github: None,
                    #[cfg(feature = "native-network")]
                    search: None,
                })
            },
        );

        let client_fut = async move {
            // 1. Send malformed JSON, then a cross-owner rejected request, then a valid request.
            client_write
                .write_all(
                    b"{malformed-json\n\
                      {\"id\":1,\"method\":\"list_servers\",\"params\":{\"owner_user_id\":99}}\n\
                      {\"id\":2,\"method\":\"namespaced_names\",\"params\":{\"server\":\"srv\",\"tools\":[\"ping\"]}}\n",
                )
                .await
                .expect("write wire frames");
            client_write.flush().await.expect("flush wire frames");

            // Read all 3 responses before closing stdin so we verify live wire replies.
            let mut out_lines = BufReader::new(client_read).lines();
            let mut replies = Vec::new();
            for _ in 0..3 {
                let line =
                    tokio::time::timeout(std::time::Duration::from_secs(5), out_lines.next_line())
                        .await
                        .expect("host replied within deadline")
                        .expect("read reply line")
                        .expect("expected reply line before EOF");
                replies.push(serde_json::from_str::<Value>(&line).expect("valid JSON reply"));
            }

            // First line is always the synchronous parse error (id: null).
            assert_eq!(replies[0]["id"], Value::Null);
            assert_eq!(replies[0]["error"]["kind"], "invalid");
            assert!(replies[0]["error"]["message"]
                .as_str()
                .unwrap_or("")
                .starts_with("not JSON:"));

            // Remaining replies may arrive in task order; match by id.
            let by_id = |target: i64| -> &Value {
                replies
                    .iter()
                    .find(|r| r["id"] == json!(target))
                    .expect("reply with id present")
            };
            assert_eq!(by_id(1)["error"]["kind"], "invalid");
            assert_eq!(
                by_id(1)["error"]["message"],
                "MCP request belongs to a different owner"
            );
            assert_eq!(by_id(2)["result"], json!({"ping": "mcp__srv__ping"}));

            // 2. Close stdin (EOF) -> host drains bridges, invokes close hook, and closes stdout.
            drop(client_write);
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(5), out_lines.next_line())
                    .await
                    .expect("stdout EOF within deadline")
                    .expect("eof read"),
                None,
                "stdout closes cleanly after graceful shutdown"
            );
        };

        let (server_outcome, ()) =
            tokio::time::timeout(std::time::Duration::from_secs(10), async move {
                tokio::join!(server_fut, client_fut)
            })
            .await
            .expect("serve_io and client finished within deadline");
        server_outcome.expect("serve_io exits cleanly on EOF");
        assert!(
            closed.load(Ordering::SeqCst),
            "shutdown close callback must run on EOF"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_bounded_line_handles_newlines_eof_exact_limit_and_oversized() {
        let mut cursor = std::io::Cursor::new(b"alpha\nbeta\r\ngamm".as_slice());
        assert_eq!(
            read_bounded_line(&mut cursor, 5).await.unwrap().as_deref(),
            Some("alpha")
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 5).await.unwrap().as_deref(),
            Some("beta")
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 5).await.unwrap().as_deref(),
            Some("gamm")
        );
        assert_eq!(read_bounded_line(&mut cursor, 5).await.unwrap(), None);

        let mut too_long = std::io::Cursor::new(b"abcdef\nok\n".as_slice());
        let err = read_bounded_line(&mut too_long, 5)
            .await
            .expect_err("line over limit must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(too_long.position(), 6);

        let mut invalid_utf8 = std::io::Cursor::new(&b"\xff\xfe\n"[..]);
        let err = read_bounded_line(&mut invalid_utf8, 8)
            .await
            .expect_err("invalid UTF-8 must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let mut endless = BufReader::new(tokio::io::repeat(b'z'));
        let err = read_bounded_line(&mut endless, MAX_FRAME_BODY_BYTES)
            .await
            .expect_err("unbounded stream without newline must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn serve_io_rejects_oversized_line_without_parsing_trailing_request() {
        let limit = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
        let trailing = b"\n{\"id\":99,\"method\":\"namespaced_names\",\"params\":{\"server\":\"srv\",\"tools\":[\"ping\"]}}\n";
        let input = tokio::io::repeat(b'x')
            .take((limit + 1024) as u64)
            .chain(&trailing[..]);
        let (server_write, mut client_read) = tokio::io::duplex(16 * 1024);
        let closed = Arc::new(AtomicBool::new(false));
        let closed_bg = closed.clone();
        let binding = StubBinding::new();

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            serve_io(Some(7), BufReader::new(input), server_write, move |_pipe| {
                Ok(HostCallbacks {
                    binding,
                    close: Some(Box::new(move || {
                        closed_bg.store(true, Ordering::SeqCst);
                    })),
                    #[cfg(feature = "native-network")]
                    saved_settings: None,
                    #[cfg(feature = "native-network")]
                    github: None,
                    #[cfg(feature = "native-network")]
                    search: None,
                })
            }),
        )
        .await
        .expect("serve_io finished within deadline");

        let err = outcome.expect_err("oversized line must fail serve_io");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            closed.load(Ordering::SeqCst),
            "shutdown close callback must run on oversized line"
        );
        let mut stdout = Vec::new();
        client_read.read_to_end(&mut stdout).await.unwrap();
        let stdout_text = String::from_utf8_lossy(&stdout);
        assert!(
            !stdout_text.contains("mcp__srv__ping"),
            "trailing request after oversized line must not be executed: {stdout_text}"
        );
    }
}
