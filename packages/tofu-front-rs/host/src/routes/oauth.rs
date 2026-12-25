//! Native Rust handlers for OAuth egress-agent selection & local Antigravity CLI probe
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-front-rs/host/src/desktop_domain` +
//! `packages/tofu-front-rs/host/src/desktop_domain` + `packages/tofu-oauth/src`):
//! - `GET` / `HEAD` `/api/v4/oauth/egress-agent`
//! - `POST` `/api/v4/oauth/egress-agent`
//! - `GET` / `HEAD` `/api/v4/oauth/antigravity` probes the local ACP session.

use crate::auth::{AuthContext, PERSONAL_USER_ID};
use crate::auth_mode::AuthMode;
use crate::routes::database_panel::read_regular_nofollow_bounded;
use crate::routes::{
    now_seconds, optional_str, parse_json_body, random_hex, require_owner_id, tenant_id_str,
    v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_json_response,
    v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tofu_agent_runtime::{
    acp::{AcpRuntime, ACP_CONNECT_LIVENESS_DEADLINE},
    claude::ClaudeRuntime,
    codex::CodexRuntime,
    process::CancelHandle,
    registry::{self, ExternalProtocol, ExternalRuntimeSpec},
    RuntimeBinding, RuntimeError, TurnStatus,
};
use tofu_oauth::antigravity::find_cli;

const EGRESS_AGENT_PATH: &str = "/api/v4/oauth/egress-agent";
const ANTIGRAVITY_PATH: &str = "/api/v4/oauth/antigravity";
const OPENCODE_PATH: &str = "/api/v4/oauth/opencode";
const EXTERNAL_CLIS_PATH: &str = "/api/v4/oauth/external-clis";
const EXTERNAL_CLIS_PROBE_PATH: &str = "/api/v4/oauth/external-clis/probe";
// Settings handshake and logout request deadlines in docs/modules/auth_providers_billing.md.
const ANTIGRAVITY_ACP_CONNECT_TIMEOUT: Duration = ACP_CONNECT_LIVENESS_DEADLINE;
const ANTIGRAVITY_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const ANTIGRAVITY_PROMPT_TIMEOUT: Duration = Duration::from_secs(300);
const ANTIGRAVITY_PERSONAL_LOGIN: &str = "oauth-personal";
const MAX_AGENT_ID_CHARS: usize = 128;
const MAX_LEGACY_STORE_BYTES: usize = 1024 * 1024;

pub type AntigravityInstaller =
    dyn Fn(u64) -> Pin<Box<dyn Future<Output = Value> + Send>> + Send + Sync;

pub type OpencodeInstaller =
    dyn Fn(u64) -> Pin<Box<dyn Future<Output = Value> + Send>> + Send + Sync;

pub(super) fn antigravity_cache_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join("runtime-catalog-cache")
        .join(format!("antigravity_u{PERSONAL_USER_ID}.json"))
}

pub(super) fn can_use_host_oauth_files(routes: &NativeRoutes, ctx: &AuthContext) -> bool {
    ctx.owner_user_id == Some(PERSONAL_USER_ID)
        && ctx.tenant_id.is_none()
        && matches!(
            routes.auth_mode_state().mode,
            AuthMode::Open | AuthMode::Private
        )
}

pub(super) fn supports_antigravity(routes: &NativeRoutes, ctx: &AuthContext) -> bool {
    cfg!(unix) && can_use_host_oauth_files(routes, ctx)
}

pub(super) async fn read_cached_antigravity_models(data_dir: &Path) -> Vec<Value> {
    let path = antigravity_cache_path(data_dir);
    let cached = crate::spawn_blocking(move || {
        read_regular_nofollow_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()
    })
    .await
    .ok()
    .flatten()
    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    .filter(|value| value.get("subscription").and_then(Value::as_str) == Some("antigravity"));
    cached
        .as_ref()
        .and_then(|entry| entry.get("models"))
        .map(tofu_oauth::flow_manager::antigravity_normalize_models)
        .unwrap_or_default()
}

/// Probe the resident capability off the HTTP event loop for catalog reads and Turn admission.
pub(super) async fn antigravity_turn_ready(routes: &NativeRoutes) -> bool {
    let Some(execution) = routes.task_execution().cloned() else {
        return false;
    };
    crate::spawn_blocking(move || execution.antigravity_turn_ready())
        .await
        .unwrap_or(false)
}

pub(super) async fn opencode_turn_ready(routes: &NativeRoutes) -> bool {
    let Some(execution) = routes.task_execution().cloned() else {
        return false;
    };
    crate::spawn_blocking(move || execution.opencode_turn_ready())
        .await
        .unwrap_or(false)
}

pub(super) fn external_cli_cache_path(data_dir: &Path, subscription: &str) -> PathBuf {
    data_dir
        .join("runtime-catalog-cache")
        .join(format!("{subscription}_u{PERSONAL_USER_ID}.json"))
}

pub(super) async fn read_cached_external_cli_models(
    data_dir: &Path,
    subscription: &str,
) -> (Vec<Value>, Option<u64>) {
    if subscription == "antigravity" {
        let models = read_cached_antigravity_models(data_dir).await;
        let path = antigravity_cache_path(data_dir);
        let updated_at = crate::spawn_blocking(move || {
            read_regular_nofollow_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()
        })
        .await
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|v| v.get("updated_at").and_then(Value::as_u64));
        return (models, updated_at);
    }
    let path = external_cli_cache_path(data_dir, subscription);
    let sub_owned = subscription.to_owned();
    let cached = crate::spawn_blocking(move || {
        read_regular_nofollow_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()
    })
    .await
    .ok()
    .flatten()
    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    .filter(|value| value.get("subscription").and_then(Value::as_str) == Some(sub_owned.as_str()));
    let updated_at = cached
        .as_ref()
        .and_then(|entry| entry.get("updated_at").and_then(Value::as_u64));
    let models = cached
        .as_ref()
        .and_then(|entry| entry.get("models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    (models, updated_at)
}

/// Project all additional installed & cached external coding CLIs (`command_code`,
/// `codex`, `claude`, `qwen`, `kiro`, `copilot`, `gemini`) into
/// `GET /api/v4/server-config` without ever spawning a CLI subprocess on the
/// read path.
/// Subscriptions that ToFu already serves directly via native OAuth HTTP
/// (`oauth_codex`, `oauth_claude`) stay on native OAuth for chat turns instead
/// of advertising duplicate external-CLI chat routes (Antigravity and OpenCode
/// have no native subscription HTTP API, so their CLI bridges remain active).
fn local_cli_subscription_uses_native_oauth(subscription: &str) -> bool {
    matches!(subscription.trim(), "codex" | "claude")
}

pub(super) async fn extra_external_cli_runtime_catalogs(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
) -> Vec<Value> {
    if principal
        .filter(|ctx| ctx.has_scope("admin") && supports_antigravity(routes, ctx))
        .is_none()
    {
        return Vec::new();
    }
    let available = opencode_turn_ready(routes).await;
    let data_dir = routes.data_dir().to_path_buf();
    let installed_specs: Vec<&'static ExternalRuntimeSpec> = crate::spawn_blocking(|| {
        registry::all_specs()
            .iter()
            .filter(|spec| {
                !spec.executable.is_empty()
                    && spec.subscription != "antigravity"
                    && spec.subscription != "opencode"
                    && !local_cli_subscription_uses_native_oauth(spec.subscription)
                    && registry::find_cli_executable(spec).is_some()
            })
            .collect()
    })
    .await
    .unwrap_or_default();
    let mut out = Vec::new();
    for spec in installed_specs {
        let (models, _) = read_cached_external_cli_models(&data_dir, spec.subscription).await;
        if models.is_empty() {
            continue;
        }
        out.push(json!({
            "runtime": spec.driver,
            "subscription": spec.subscription,
            "label": spec.display_name,
            "brand": spec.brand,
            "connected": true,
            "availability": if available { "available" } else { "no_route" },
            "refreshing": false,
            "models": models,
        }));
    }
    out
}

pub(super) fn opencode_cache_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join("runtime-catalog-cache")
        .join(format!("opencode_u{PERSONAL_USER_ID}.json"))
}

pub(super) async fn read_cached_opencode_models(data_dir: &Path) -> Vec<Value> {
    let path = opencode_cache_path(data_dir);
    let cached = crate::spawn_blocking(move || {
        read_regular_nofollow_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()
    })
    .await
    .ok()
    .flatten()
    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    cached
        .as_ref()
        .filter(|value| value.get("subscription").and_then(Value::as_str) == Some("opencode"))
        .and_then(|entry| entry.get("models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Project the installed OpenCode CLI and its cached catalog for the composer.
/// Free labels come from the probe-time vendor cost join, never from id shape.
pub(super) async fn opencode_runtime_catalog(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
) -> Option<Value> {
    principal.filter(|ctx| ctx.has_scope("admin") && supports_antigravity(routes, ctx))?;
    tofu_oauth::opencode::find_cli()?;
    let available = opencode_turn_ready(routes).await;
    let models = read_cached_opencode_models(&routes.data_dir()).await;
    // Empty cache projects as `refreshing`, mirroring Antigravity: the
    // browser warms it once via GET /api/v4/oauth/opencode, never here
    // (server-config must not spawn the CLI).
    Some(json!({
        "runtime": "opencode_acp",
        "subscription": "opencode",
        "label": "OpenCode (CLI)",
        "brand": "opencode",
        "connected": true,
        "availability": if available { "available" } else { "no_route" },
        "refreshing": models.is_empty(),
        "models": models,
    }))
}

fn antigravity_routing_boundary(
    owner_user_id: i64,
    principal: Option<&AuthContext>,
) -> Map<String, Value> {
    let tenant_id = tenant_id_str(principal);
    super::model_routing::model_routing_boundary(owner_user_id, &tenant_id)
}

/// Project the existing personal CLI binding and its reconstructible catalog for the composer.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) async fn antigravity_runtime_catalog(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
) -> Option<Value> {
    antigravity_runtime_catalog_with_doc(routes, principal, None).await
}

/// Like [`antigravity_runtime_catalog`], reusing a caller-loaded `model_routing.get`
/// row when provided so composite reads avoid a duplicate storage query.
pub(super) async fn antigravity_runtime_catalog_with_doc(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    preloaded_routing: Option<&Value>,
) -> Option<Value> {
    let ctx =
        principal.filter(|ctx| ctx.has_scope("admin") && supports_antigravity(routes, ctx))?;
    let loaded: Value;
    let routing = match preloaded_routing {
        Some(row) => row,
        None => {
            let boundary = antigravity_routing_boundary(ctx.owner_user_id?, Some(ctx));
            loaded = routes.query("model_routing.get", boundary).await.ok()?;
            &loaded
        }
    };
    tofu_oauth::antigravity::verified_account(routing)?;
    let available = antigravity_turn_ready(routes).await;

    let models = read_cached_antigravity_models(&routes.data_dir()).await;
    Some(json!({
        "runtime": "acp",
        "subscription": "antigravity",
        "label": "Antigravity (CLI)",
        "brand": "antigravity",
        "connected": true,
        "availability": if available { "available" } else { "no_route" },
        "refreshing": models.is_empty(),
        "models": models,
    }))
}

pub(super) enum AntigravityCliOperation {
    Probe,
    Logout,
    Login,
    Prompt(String),
}

#[derive(Default)]
enum CliRequest {
    #[default]
    Waiting,
    Running(CancelHandle),
    Cancelled,
}

#[derive(Default)]
struct CancelCliOnDrop(Arc<Mutex<CliRequest>>);

impl Drop for CancelCliOnDrop {
    fn drop(&mut self) {
        let mut pending = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if let CliRequest::Running(handle) = std::mem::replace(&mut *pending, CliRequest::Cancelled)
        {
            handle.request_cancel();
        }
    }
}

fn create_cli_probe_workspace(prefix: &str) -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

fn run_antigravity_cli_at(
    executable: &Path,
    data_dir: &Path,
    operation: AntigravityCliOperation,
    cancellable_request: Option<Arc<Mutex<CliRequest>>>,
) -> Value {
    let Some(executable) = executable.to_str() else {
        return json!({"state":"unavailable"});
    };
    let Ok(workspace) = create_cli_probe_workspace("tofu-antigravity-probe-") else {
        return json!({"state":"unavailable"});
    };
    let Some(cwd) = workspace.path().to_str() else {
        return json!({"state":"unavailable"});
    };
    let login = matches!(operation, AntigravityCliOperation::Login);
    let mut options = std::collections::BTreeMap::new();
    if login {
        let desktop = ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"]
            .into_iter()
            .filter_map(|name| {
                std::env::var(name)
                    .ok()
                    .map(|value| (name.into(), json!(value)))
            })
            .collect::<Map<_, _>>();
        options.insert("env".into(), Value::Object(desktop));
    }
    let Ok(runtime) = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "antigravity-settings-status".into(),
        driver: "acp".into(),
        environment_id: "local".into(),
        executable: executable.into(),
        cwd: cwd.into(),
        model_provider: String::new(),
        options,
    }) else {
        return json!({"state":"unavailable"});
    };
    let mut runtime = if let Some(request) = cancellable_request {
        runtime.observe_cancellation(move |handle| {
            let mut pending = request.lock().unwrap_or_else(|error| error.into_inner());
            match *pending {
                CliRequest::Cancelled => handle.request_cancel(),
                _ => *pending = CliRequest::Running(handle),
            }
            Box::new(())
        })
    } else {
        runtime
    };
    if matches!(operation, AntigravityCliOperation::Logout) {
        return match runtime.logout(ANTIGRAVITY_ACP_CONNECT_TIMEOUT) {
            Ok(()) => json!({"state":"login_required"}),
            Err(_) => json!({"state":"unavailable"}),
        };
    }
    if let AntigravityCliOperation::Prompt(text) = operation {
        let now = Instant::now();
        return match runtime.prompt_once(
            text,
            now + ANTIGRAVITY_ACP_CONNECT_TIMEOUT,
            now + ANTIGRAVITY_PROMPT_TIMEOUT,
        ) {
            Ok((result, models))
                if result.status == TurnStatus::Completed && !result.text.is_empty() =>
            {
                let models = tofu_oauth::flow_manager::antigravity_normalize_models(&json!(models));
                let mut status = json!({"state":"ready","text":result.text});
                if !models.is_empty() {
                    status["models"] = json!(models);
                }
                status
            }
            Err(RuntimeError::AuthRequired { .. }) => antigravity_sign_in_state(&runtime),
            _ => json!({"state":"unavailable"}),
        };
    }
    let probe = if login {
        runtime.authenticate_and_probe(
            ANTIGRAVITY_PERSONAL_LOGIN,
            ANTIGRAVITY_ACP_CONNECT_TIMEOUT,
            Instant::now() + ANTIGRAVITY_LOGIN_TIMEOUT,
        )
    } else {
        runtime.probe_until(Instant::now() + ANTIGRAVITY_ACP_CONNECT_TIMEOUT)
    };
    if probe.state == "login_required" {
        return antigravity_sign_in_state(&runtime);
    }
    let mut status = json!({"state":probe.state});
    if status["state"] == "ready" {
        let models = tofu_oauth::flow_manager::antigravity_normalize_models(&json!(probe.models));
        if !models.is_empty() {
            if !login {
                let path = antigravity_cache_path(data_dir);
                let cache = json!({
                    "runtime":"acp","subscription":"antigravity","updated_at":now_seconds() as u64,
                    "models":models,
                });
                let _ = tofu_core_utils::json_store::replace_json_atomically(&path, &cache);
            }
            status["models"] = json!(models);
        }
    }
    status
}

fn antigravity_sign_in_state(runtime: &AcpRuntime) -> Value {
    let mut status = json!({"state":"login_required"});
    if runtime.offers_agent_authentication(ANTIGRAVITY_PERSONAL_LOGIN) {
        status["browser_login_available"] = json!(true);
    }
    status
}

/// Single-flight cache for the settings-status CLI probes.
///
/// A probe spawns a real ACP session and waits on the vendor CLI's own
/// connect/setup work, so an uncached status read costs seconds and a
/// stalled CLI costs the full connect deadline — per caller. The toolbar
/// warm-up and every settings surface used to pay that independently.
/// The lock is held across the probe, so concurrent readers share one
/// session; later readers reuse the settled status. Mutations that can
/// change the answer (login, logout, verify, install) store their fresh
/// result or invalidate the entry in `oauth_ext`.
#[derive(Default)]
pub(super) struct ExtCliProbeCache {
    antigravity: tokio::sync::Mutex<Option<Value>>,
    opencode: tokio::sync::Mutex<Option<Value>>,
    generic: tokio::sync::Mutex<std::collections::HashMap<String, Value>>,
}

impl ExtCliProbeCache {
    pub(super) async fn antigravity_status(&self, routes: &NativeRoutes) -> Value {
        let mut cached = self.antigravity.lock().await;
        if let Some(status) = cached.as_ref() {
            return status.clone();
        }
        let status = run_antigravity_cli(routes, AntigravityCliOperation::Probe).await;
        *cached = Some(status.clone());
        status
    }

    pub(super) async fn opencode_status(&self, routes: &NativeRoutes) -> Value {
        let mut cached = self.opencode.lock().await;
        if let Some(status) = cached.as_ref() {
            return status.clone();
        }
        let status = run_opencode_cli(routes).await;
        *cached = Some(status.clone());
        status
    }

    pub(super) async fn peek_external_cli(&self, subscription: &str) -> Option<Value> {
        match subscription {
            "antigravity" => self.antigravity.lock().await.clone(),
            "opencode" => self.opencode.lock().await.clone(),
            other => self.generic.lock().await.get(other).cloned(),
        }
    }

    pub(super) async fn external_cli_status(
        &self,
        routes: &NativeRoutes,
        spec: &'static ExternalRuntimeSpec,
        force_refresh: bool,
    ) -> Value {
        match spec.subscription {
            "antigravity" => {
                if force_refresh {
                    self.invalidate_antigravity().await;
                }
                self.antigravity_status(routes).await
            }
            "opencode" => {
                if force_refresh {
                    self.invalidate_opencode().await;
                }
                self.opencode_status(routes).await
            }
            sub => {
                let mut guard = self.generic.lock().await;
                if !force_refresh {
                    if let Some(existing) = guard.get(sub) {
                        return existing.clone();
                    }
                }
                let status = run_external_cli_probe(routes, spec).await;
                guard.insert(sub.to_owned(), status.clone());
                status
            }
        }
    }

    pub(super) async fn store_antigravity(&self, status: Value) {
        *self.antigravity.lock().await = Some(status);
    }

    pub(super) async fn invalidate_antigravity(&self) {
        *self.antigravity.lock().await = None;
    }

    pub(super) async fn invalidate_opencode(&self) {
        *self.opencode.lock().await = None;
    }
}

fn run_generic_cli_probe_at(
    spec: &'static ExternalRuntimeSpec,
    executable: &Path,
    data_dir: &Path,
) -> Value {
    let Some(exe_str) = executable.to_str() else {
        return json!({"state": "unavailable", "issue": "invalid_executable_path"});
    };
    let Ok(workspace) = create_cli_probe_workspace(&format!("tofu-{}-probe-", spec.subscription))
    else {
        return json!({"state": "unavailable", "issue": "probe_workspace_failed"});
    };
    let Some(cwd) = workspace.path().to_str() else {
        return json!({"state": "unavailable", "issue": "invalid_probe_workspace"});
    };
    let binding = RuntimeBinding {
        runtime_instance_id: format!("{}-settings-status", spec.subscription),
        driver: spec.driver.to_owned(),
        environment_id: "local".into(),
        executable: exe_str.to_owned(),
        cwd: cwd.to_owned(),
        model_provider: spec.subscription.to_owned(),
        options: std::collections::BTreeMap::new(),
    };
    let probe = match spec.protocol {
        ExternalProtocol::Acp => match AcpRuntime::new(binding) {
            Ok(mut runtime) => runtime.probe_until(Instant::now() + ACP_CONNECT_LIVENESS_DEADLINE),
            Err(err) => {
                return json!({
                    "state": "unavailable",
                    "issue": err.kind(),
                });
            }
        },
        ExternalProtocol::CodexAppServer => match CodexRuntime::new(binding) {
            Ok(runtime) => runtime.probe(),
            Err(err) => {
                return json!({
                    "state": "unavailable",
                    "issue": err.kind(),
                });
            }
        },
        ExternalProtocol::ClaudeStreamJson => match ClaudeRuntime::new(binding) {
            Ok(runtime) => runtime.probe(),
            Err(err) => {
                return json!({
                    "state": "unavailable",
                    "issue": err.kind(),
                });
            }
        },
    };

    let mut models = generic_cli_model_rows(&probe.models);
    // CLIs without a live RPC model-list endpoint (e.g. Claude Code `--version`
    // probe) still expose their verified default model when ready so the model
    // picker and routing authority can select the CLI immediately.
    if probe.state == "ready" && models.is_empty() && !spec.default_worker_model.is_empty() {
        models.push(json!({
            "id": spec.default_worker_model,
            "name": spec.default_worker_model,
            "free": false,
        }));
    }

    let updated_at = now_seconds() as u64;
    if probe.state == "ready" && !models.is_empty() {
        let path = external_cli_cache_path(data_dir, spec.subscription);
        let cache = json!({
            "runtime": spec.driver,
            "subscription": spec.subscription,
            "updated_at": updated_at,
            "models": models,
        });
        let _ = tofu_core_utils::json_store::replace_json_atomically(&path, &cache);
    }

    let mut out = json!({
        "state": probe.state,
        "driver": spec.driver,
        "subscription": spec.subscription,
        "provider_id": tofu_model_routing::cli_catalog::local_cli_provider_id(spec.subscription),
        "label": spec.display_name,
        "brand": spec.brand,
        "protocol": spec.protocol.as_str(),
        "executable": spec.executable,
        "executable_path": exe_str,
        "installed": true,
        "has_free_or_cli_quota": spec.has_free_or_cli_quota,
        "authoritative_free_models": spec.has_authoritative_free_models(),
        "supports_mode_c": true,
        "install_command": spec.install_command,
        "docs_url": spec.docs_url,
        "models": models,
        "model_count": models.len(),
        "cached_at": updated_at,
    });
    if !probe.issue.is_empty() {
        out["issue"] = json!(probe.issue);
    }
    out
}

/// Project a generic external CLI probe's ACP model list. Generic CLI
/// catalogs expose no authoritative per-model free marker: installation,
/// health, model-name suffixes, or an existing vendor CLI quota never make a
/// model free. Only OpenCode's vendor cost-evidence join in
/// [`run_opencode_cli_at`] can label models `free: true`.
fn generic_cli_model_rows(
    probe_models: &[tofu_agent_runtime::contracts::RuntimeModel],
) -> Vec<Value> {
    probe_models
        .iter()
        .filter(|m| !m.id.trim().is_empty())
        .map(|m| {
            json!({
                "id": m.id,
                "name": if m.name.trim().is_empty() { m.id.clone() } else { m.name.clone() },
                "free": false,
            })
        })
        .collect()
}

pub(super) async fn run_external_cli_probe(
    routes: &NativeRoutes,
    spec: &'static ExternalRuntimeSpec,
) -> Value {
    let engine_ready = opencode_turn_ready(routes).await;
    let exe_opt = crate::spawn_blocking(move || registry::find_cli_executable(spec))
        .await
        .ok()
        .flatten();
    let Some(executable) = exe_opt else {
        return json!({
            "state": "missing_cli",
            "driver": spec.driver,
            "subscription": spec.subscription,
            "provider_id": tofu_model_routing::cli_catalog::local_cli_provider_id(spec.subscription),
            "label": spec.display_name,
            "brand": spec.brand,
            "protocol": spec.protocol.as_str(),
            "executable": spec.executable,
            "installed": false,
            "has_free_or_cli_quota": spec.has_free_or_cli_quota,
            "authoritative_free_models": spec.has_authoritative_free_models(),
            "supports_mode_c": true,
            "install_command": spec.install_command,
            "docs_url": spec.docs_url,
            "models": [],
            "model_count": 0,
            "engineReady": engine_ready,
        });
    };
    let data_dir = routes.data_dir().to_path_buf();
    let mut status =
        crate::spawn_blocking(move || run_generic_cli_probe_at(spec, &executable, &data_dir))
            .await
            .unwrap_or_else(|_| json!({"state": "unavailable"}));
    status["engineReady"] = json!(engine_ready);
    status
}

async fn build_external_clis_inventory(
    routes: &NativeRoutes,
    owner: i64,
    probe_target: Option<&'static ExternalRuntimeSpec>,
    force_refresh: bool,
) -> Value {
    let data_dir = routes.data_dir().to_path_buf();
    let engine_ready = opencode_turn_ready(routes).await;
    let antigravity_ready = antigravity_turn_ready(routes).await;

    let mut probed_override: Option<(String, Value)> = None;
    if let Some(spec) = probe_target {
        let result = routes
            .ext_cli_probes
            .external_cli_status(routes, spec, force_refresh)
            .await;
        if result.get("state").and_then(Value::as_str) == Some("ready")
            && !local_cli_subscription_uses_native_oauth(spec.subscription)
        {
            if let Some(models) = result.get("models").and_then(Value::as_array) {
                if !models.is_empty() {
                    sync_local_cli_catalog_into_authority(
                        routes,
                        owner,
                        spec.driver,
                        spec.subscription,
                        spec.display_name,
                        spec.brand,
                        models,
                    )
                    .await;
                }
            }
        }
        probed_override = Some((spec.subscription.to_owned(), result));
    }

    // Fast `stat`-only discovery across all built-in external CLIs (zero spawns).
    let found_paths: std::collections::HashMap<&'static str, PathBuf> =
        crate::spawn_blocking(|| {
            let mut map = std::collections::HashMap::new();
            for spec in registry::all_specs() {
                if spec.executable.is_empty() {
                    continue;
                }
                if let Some(path) = registry::find_cli_executable(spec) {
                    map.insert(spec.subscription, path);
                }
            }
            map
        })
        .await
        .unwrap_or_default();

    let mut clis = Vec::new();
    for spec in registry::all_specs() {
        if spec.executable.is_empty() {
            continue;
        }
        let exe_path = found_paths.get(spec.subscription);
        let installed = exe_path.is_some();
        let (cached_models, cached_at) =
            read_cached_external_cli_models(&data_dir, spec.subscription).await;
        let in_mem = if let Some((ref target_sub, ref val)) = probed_override {
            if target_sub == spec.subscription {
                Some(val.clone())
            } else {
                routes
                    .ext_cli_probes
                    .peek_external_cli(spec.subscription)
                    .await
            }
        } else {
            routes
                .ext_cli_probes
                .peek_external_cli(spec.subscription)
                .await
        };

        let models = in_mem
            .as_ref()
            .and_then(|v| v.get("models"))
            .and_then(Value::as_array)
            .filter(|m| !m.is_empty())
            .cloned()
            .unwrap_or(cached_models);
        let state = if !installed {
            "missing_cli".to_owned()
        } else if let Some(mem_state) = in_mem
            .as_ref()
            .and_then(|v| v.get("state"))
            .and_then(Value::as_str)
        {
            mem_state.to_owned()
        } else if !models.is_empty() {
            "ready".to_owned()
        } else {
            "installed_unprobed".to_owned()
        };
        let issue = in_mem
            .as_ref()
            .and_then(|v| v.get("issue"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let cli_engine_ready = if spec.subscription == "antigravity" {
            antigravity_ready
        } else {
            engine_ready
        };
        let mut entry = json!({
            "driver": spec.driver,
            "subscription": spec.subscription,
            "provider_id": tofu_model_routing::cli_catalog::local_cli_provider_id(spec.subscription),
            "label": spec.display_name,
            "brand": spec.brand,
            "protocol": spec.protocol.as_str(),
            "executable": spec.executable,
            "executable_path": exe_path.and_then(|p| p.to_str()).unwrap_or(""),
            "installed": installed,
            "state": state,
            "has_free_or_cli_quota": spec.has_free_or_cli_quota,
            "authoritative_free_models": spec.has_authoritative_free_models(),
            "requires_verified_account": spec.requires_verified_account,
            "supports_mode_c": true,
            "install_command": spec.install_command,
            "docs_url": spec.docs_url,
            "models": models,
            "model_count": models.len(),
            "cached_at": cached_at,
            "engineReady": cli_engine_ready,
        });
        if !issue.is_empty() {
            entry["issue"] = json!(issue);
        }
        clis.push(entry);
    }

    json!({
        "supported": true,
        "mode_c_ready": engine_ready,
        "engine_ready": engine_ready,
        "clis": clis,
    })
}

fn resolve_external_cli_target(raw: &str) -> Option<&'static ExternalRuntimeSpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed.strip_prefix("local_cli:").unwrap_or(trimmed);
    registry::find_spec_by_driver(stripped)
        .or_else(|| registry::find_spec_by_subscription(stripped))
        .filter(|spec| !spec.executable.is_empty())
}

pub(super) async fn run_antigravity_cli(
    routes: &NativeRoutes,
    operation: AntigravityCliOperation,
) -> Value {
    let data_dir = routes.data_dir().to_path_buf();
    let cancel = matches!(
        operation,
        AntigravityCliOperation::Login | AntigravityCliOperation::Prompt(_)
    )
    .then(CancelCliOnDrop::default);
    let cancellable_request = cancel.as_ref().map(|cancel| Arc::clone(&cancel.0));
    crate::spawn_blocking(move || match find_cli() {
        Some(executable) => {
            run_antigravity_cli_at(&executable, &data_dir, operation, cancellable_request)
        }
        None => json!({"state": "missing_cli"}),
    })
    .await
    .unwrap_or_else(|_| json!({"state": "unsupported", "detail": "native Antigravity ACP handshake not composed"}))
}

fn run_opencode_cli_at(
    executable: &Path,
    data_dir: &Path,
    free_ids: &std::collections::BTreeSet<String>,
) -> Value {
    let Some(executable) = executable.to_str() else {
        return json!({"state":"unavailable"});
    };
    let Ok(workspace) = create_cli_probe_workspace("tofu-opencode-probe-") else {
        return json!({"state":"unavailable"});
    };
    let Some(cwd) = workspace.path().to_str() else {
        return json!({"state":"unavailable"});
    };
    let Ok(mut runtime) = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "opencode-settings-status".into(),
        driver: "opencode_acp".into(),
        environment_id: "local".into(),
        executable: executable.into(),
        cwd: cwd.into(),
        model_provider: "opencode".into(),
        options: std::collections::BTreeMap::new(),
    }) else {
        return json!({"state":"unavailable"});
    };
    let probe = runtime.probe_until(Instant::now() + ANTIGRAVITY_ACP_CONNECT_TIMEOUT);
    let mut status = json!({"state": probe.state});
    if status["state"] == "ready" && !probe.models.is_empty() {
        let models: Vec<Value> = probe
            .models
            .iter()
            .map(|model| {
                // Only `opencode/<slug>` models belong to OpenCode's public
                // free inference endpoint; do not strip `opencode-go/` prefixes
                // and mislabel paid Go plan routes as free.
                let is_free = model
                    .id
                    .strip_prefix("opencode/")
                    .is_some_and(|slug| free_ids.contains(slug))
                    || free_ids.contains(&model.id);
                json!({
                    "id": model.id,
                    "name": if model.name.is_empty() { model.id.clone() } else { model.name.clone() },
                    "free": is_free,
                })
            })
            .collect();
        let path = opencode_cache_path(data_dir);
        let cache = json!({
            "runtime":"opencode_acp","subscription":"opencode","updated_at":now_seconds() as u64,
            "models":models,
        });
        let _ = tofu_core_utils::json_store::replace_json_atomically(&path, &cache);
        status["models"] = json!(models);
    }
    status
}

const OPENCODE_MODELS_URL: &str = "https://opencode.ai/inference/v1/models";
const OPENCODE_MODELS_TIMEOUT_SECS: u64 = 10;

/// Vendor cost evidence for free labeling: models whose input price is 0.
/// Any failure yields an empty set (nothing is labeled free).
async fn fetch_opencode_free_ids() -> std::collections::BTreeSet<String> {
    fetch_opencode_free_ids_from(
        OPENCODE_MODELS_URL,
        OPENCODE_MODELS_TIMEOUT_SECS,
        crate::MAX_NATIVE_JSON_BODY_BYTES,
    )
    .await
}

async fn fetch_opencode_free_ids_from(
    url: &str,
    timeout_secs: u64,
    max_response_bytes: usize,
) -> std::collections::BTreeSet<String> {
    let Ok(response) = super::http_client::request_bytes(
        "GET",
        url,
        &[],
        None,
        timeout_secs,
        false,
        max_response_bytes,
    )
    .await
    else {
        return std::collections::BTreeSet::new();
    };
    if !(200..300).contains(&response.status) {
        return std::collections::BTreeSet::new();
    }
    let Ok(doc) = serde_json::from_slice::<Value>(&response.body) else {
        return std::collections::BTreeSet::new();
    };
    let zero = |value: &Value| value.as_f64().is_some_and(|price| price == 0.0);
    doc.get("data")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|row| {
                    zero(&row["cost"]["text"]["input"]["price"])
                        || zero(&row["cost"]["input"]["price"])
                        || zero(&row["cost"]["input"])
                })
                .filter_map(|row| row["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub(super) async fn run_opencode_cli(routes: &NativeRoutes) -> Value {
    let Some(executable) = tofu_oauth::opencode::find_cli() else {
        return json!({"state": "missing_cli"});
    };
    let data_dir = routes.data_dir().to_path_buf();
    let free_ids = fetch_opencode_free_ids().await;
    let mut status =
        crate::spawn_blocking(move || run_opencode_cli_at(&executable, &data_dir, &free_ids))
            .await
            .unwrap_or_else(|_| json!({"state": "unavailable"}));
    // The CLI can be healthy while the resident engine predates this build;
    // surface that so the UI can offer a runtime update instead of failing
    // silently at send time.
    status["engineReady"] = json!(opencode_turn_ready(routes).await);
    status
}

fn cli_models_from_values(rows: &[Value]) -> Vec<tofu_model_routing::cli_catalog::CliCatalogModel> {
    rows.iter()
        .filter_map(|row| {
            let obj = row.as_object()?;
            let wire_model_id = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?
                .to_owned();
            let display_name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&wire_model_id)
                .to_owned();
            let free = obj.get("free").and_then(Value::as_bool).unwrap_or(false);
            Some(tofu_model_routing::cli_catalog::CliCatalogModel {
                wire_model_id,
                display_name,
                free,
            })
        })
        .collect()
}

/// Idempotently reconcile one local CLI catalog into the owner's persisted
/// `tofu.model-routing/v2` authority. Preserves all owner enablement toggles,
/// revocations, and official Model rows.
pub(super) async fn sync_local_cli_catalog_into_authority(
    routes: &NativeRoutes,
    owner: i64,
    runtime: &str,
    subscription: &str,
    label: &str,
    brand: &str,
    models: &[Value],
) {
    let parsed_models = cli_models_from_values(models);
    let input = tofu_model_routing::cli_catalog::CliCatalogInput {
        runtime: runtime.to_owned(),
        subscription: subscription.to_owned(),
        label: label.to_owned(),
        brand: brand.to_owned(),
        models: parsed_models,
    };
    let mut boundary = super::model_routing::model_routing_boundary(owner, "");
    let Ok(stored) = routes.query("model_routing.get", boundary.clone()).await else {
        return;
    };
    let Some((revision, current_doc)) = super::model_routing::stored_or_empty_document(&stored)
    else {
        return;
    };

    let inputs = super::model_routing::projection_inputs(routes);
    let Ok(current_norm) = tofu_model_routing::domain::normalize_document(
        &current_doc,
        Some(revision),
        &inputs.defaults,
        &[],
    ) else {
        return;
    };
    let reconciled =
        tofu_model_routing::cli_catalog::reconcile_local_cli_catalog(&current_norm, &input);
    let Ok(candidate_norm) = tofu_model_routing::domain::normalize_document(
        &reconciled,
        Some(revision),
        &inputs.defaults,
        &[],
    ) else {
        return;
    };
    if candidate_norm == current_norm {
        return;
    }
    let Some(next_revision) = revision.checked_add(1) else {
        return;
    };
    let mut to_commit = candidate_norm;
    if let Some(obj) = to_commit.as_object_mut() {
        obj.insert("revision".into(), json!(next_revision));
    }
    boundary.insert("expected_revision".into(), json!(revision));
    boundary.insert("updated_at".into(), json!(now_seconds() as u64));
    boundary.insert("document".into(), to_commit);
    let suffix = random_hex(16).unwrap_or_else(|_| subscription.to_owned());
    if routes
        .command(
            "model_routing.commit",
            boundary,
            Some(format!("local_cli.sync.{subscription}:{suffix}")),
        )
        .await
        .is_ok()
    {
        routes.notify_model_routing_changed(owner);
    }
}

// Evict-only retention bound for local CLI catalog sync skip-cache (AGENTS.md Principle 3).
const CLI_CATALOG_SYNC_CACHE_CAP: usize = 128;

type CliCatalogSyncSlotKey = (usize, PathBuf, i64, String);

#[derive(Clone, Debug, PartialEq, Eq)]
struct CliCatalogSyncStamp {
    owner_id: i64,
    tenant_id: String,
    opencode_cache_stamp: Option<super::model_routing::FileStamp>,
    antigravity_cache_stamp: Option<super::model_routing::FileStamp>,
    opencode_cli_present: bool,
    antigravity_verified: bool,
    last_seen_revision: Option<i64>,
    inputs_key: super::model_routing::ProjectionInputsKey,
    routing_epoch: u64,
}

struct CachedCliCatalogSyncEntry {
    store: std::sync::Weak<dyn crate::routes::ApiStoragePort>,
    store_ptr: usize,
    stamp: CliCatalogSyncStamp,
    access_seq: u64,
}

fn cli_catalog_sync_cache(
) -> &'static Mutex<std::collections::HashMap<CliCatalogSyncSlotKey, CachedCliCatalogSyncEntry>> {
    static CACHE: std::sync::OnceLock<
        Mutex<std::collections::HashMap<CliCatalogSyncSlotKey, CachedCliCatalogSyncEntry>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn next_cli_sync_access_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
fn test_cli_sync_runs() -> &'static Mutex<std::collections::HashMap<CliCatalogSyncSlotKey, u64>> {
    static RUNS: std::sync::OnceLock<Mutex<std::collections::HashMap<CliCatalogSyncSlotKey, u64>>> =
        std::sync::OnceLock::new();
    RUNS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
pub(super) fn cli_catalog_sync_run_count(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant_id: &str,
) -> u64 {
    let (store_ptr, _) = super::model_routing::store_identity(routes);
    test_cli_sync_runs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(store_ptr, routes.data_dir(), owner_id, tenant_id.to_owned()))
        .copied()
        .unwrap_or(0)
}

enum CliCatalogSyncStep {
    Unchanged,
    Committed,
    NormalizeFailed,
    CommitFailed,
}

#[allow(clippy::too_many_arguments)]
async fn sync_one_cached_local_cli_catalog(
    routes: &NativeRoutes,
    owner: i64,
    stored_row: &mut Value,
    cached_norm: &mut Option<(i64, Value)>,
    inputs: &Arc<super::model_routing::ProjectionInputs>,
    runtime: &str,
    subscription: &str,
    label: &str,
    brand: &str,
    models: &[Value],
) -> CliCatalogSyncStep {
    let Some((revision, current_doc)) = super::model_routing::stored_or_empty_document(stored_row)
    else {
        return CliCatalogSyncStep::NormalizeFailed;
    };
    let input = tofu_model_routing::cli_catalog::CliCatalogInput {
        runtime: runtime.to_owned(),
        subscription: subscription.to_owned(),
        label: label.to_owned(),
        brand: brand.to_owned(),
        models: cli_models_from_values(models),
    };
    let reused_norm = cached_norm
        .as_ref()
        .filter(|(rev, _)| *rev == revision)
        .map(|(_, doc)| doc.clone());
    let inputs_ref = Arc::clone(inputs);
    let Ok(reconcile_outcome) = crate::spawn_blocking(move || {
        let current_norm = match reused_norm {
            Some(norm) => norm,
            None => tofu_model_routing::domain::normalize_document(
                &current_doc,
                Some(revision),
                &inputs_ref.defaults,
                &[],
            )
            .ok()?,
        };
        let reconciled =
            tofu_model_routing::cli_catalog::reconcile_local_cli_catalog(&current_norm, &input);
        let candidate_norm = tofu_model_routing::domain::normalize_document(
            &reconciled,
            Some(revision),
            &inputs_ref.defaults,
            &[],
        )
        .ok()?;
        if candidate_norm == current_norm {
            Some((false, current_norm))
        } else {
            Some((true, candidate_norm))
        }
    })
    .await
    else {
        return CliCatalogSyncStep::NormalizeFailed;
    };
    let Some((changed, normalized)) = reconcile_outcome else {
        return CliCatalogSyncStep::NormalizeFailed;
    };
    if !changed {
        *cached_norm = Some((revision, normalized));
        return CliCatalogSyncStep::Unchanged;
    }
    let Some(next_revision) = revision.checked_add(1) else {
        return CliCatalogSyncStep::NormalizeFailed;
    };
    let mut to_commit = normalized;
    if let Some(obj) = to_commit.as_object_mut() {
        obj.insert("revision".into(), json!(next_revision));
    }
    let committed_doc = to_commit.clone();
    let mut boundary = super::model_routing::model_routing_boundary(owner, "");
    boundary.insert("expected_revision".into(), json!(revision));
    boundary.insert("updated_at".into(), json!(now_seconds() as u64));
    boundary.insert("document".into(), to_commit);
    let suffix = random_hex(16).unwrap_or_else(|_| subscription.to_owned());
    if routes
        .command(
            "model_routing.commit",
            boundary,
            Some(format!("local_cli.sync.{subscription}:{suffix}")),
        )
        .await
        .is_ok()
    {
        routes.notify_model_routing_changed(owner);
        *cached_norm = Some((next_revision, committed_doc.clone()));
        *stored_row = json!({
            "revision": next_revision,
            "document": committed_doc,
        });
        CliCatalogSyncStep::Committed
    } else {
        CliCatalogSyncStep::CommitFailed
    }
}

/// Extract the minimal `offerings` / `subscription_accounts` snapshot needed by
/// `server_config` without retaining unrelated collections such as credentials.
pub(super) fn minimal_routing_snapshot(row: &Value) -> Value {
    if row.is_null() {
        return Value::Null;
    }
    let mut doc = Map::new();
    if let Some(offerings) = row.pointer("/document/offerings") {
        doc.insert("offerings".to_owned(), offerings.clone());
    }
    if let Some(accounts) = row.pointer("/document/subscription_accounts") {
        doc.insert("subscription_accounts".to_owned(), accounts.clone());
    }
    json!({ "document": Value::Object(doc) })
}

/// Lazily reconcile already-cached disk CLI catalogs (`opencode_u1.json` and
/// `antigravity_u1.json`) into the owner's `model-routing/v2` authority without
/// ever spawning a CLI subprocess on read endpoints.
///
/// Reuses the caller's fetched `stored_row` (avoiding extra `model_routing.get`
/// queries) and caches completion strictly by `(owner_id, tenant_id,
/// opencode_cache_stamp, antigravity_cache_stamp, last_seen_revision, ...)`
/// so unchanged reads skip disk reads, JSON parsing, and normalization.
pub(super) async fn sync_cached_local_cli_catalogs(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    mut stored_row: Value,
) -> Value {
    let Some(ctx) =
        principal.filter(|ctx| ctx.has_scope("admin") && supports_antigravity(routes, ctx))
    else {
        return stored_row;
    };
    let Some(owner) = ctx.owner_user_id else {
        return stored_row;
    };
    let data_dir = routes.data_dir();
    let opencode_cache_stamp = super::model_routing::file_stamp(&opencode_cache_path(&data_dir));
    let antigravity_cache_stamp =
        super::model_routing::file_stamp(&antigravity_cache_path(&data_dir));
    if opencode_cache_stamp.is_none() && antigravity_cache_stamp.is_none() {
        return stored_row;
    }
    let last_seen_revision = if stored_row.is_null() {
        None
    } else {
        let Some((rev, _)) = super::model_routing::validate_stored_document(&stored_row) else {
            return stored_row;
        };
        Some(rev)
    };
    let opencode_cli_present =
        opencode_cache_stamp.is_some() && tofu_oauth::opencode::find_cli().is_some();
    let antigravity_verified = antigravity_cache_stamp.is_some()
        && tofu_oauth::antigravity::verified_account(&stored_row).is_some();
    if !opencode_cli_present && !antigravity_verified {
        return stored_row;
    }

    let tenant_id = tenant_id_str(principal);
    let project_root = routes.project_root();
    let inputs_key = super::model_routing::projection_inputs_key(&project_root);
    let routing_epoch = super::model_routing::model_routing_epoch(owner);
    let (store_ptr, store_weak) = super::model_routing::store_identity(routes);
    let slot_key = (store_ptr, data_dir.clone(), owner, tenant_id.clone());
    let probe_stamp = CliCatalogSyncStamp {
        owner_id: owner,
        tenant_id: tenant_id.clone(),
        opencode_cache_stamp,
        antigravity_cache_stamp,
        opencode_cli_present,
        antigravity_verified,
        last_seen_revision,
        inputs_key: inputs_key.clone(),
        routing_epoch,
    };
    {
        let mut guard = cli_catalog_sync_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&slot_key) {
            if super::model_routing::same_store(routes, &entry.store, entry.store_ptr)
                && entry.stamp == probe_stamp
            {
                entry.access_seq = next_cli_sync_access_seq();
                return stored_row;
            }
        }
    }

    #[cfg(test)]
    {
        let mut runs = test_cli_sync_runs()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *runs.entry(slot_key.clone()).or_insert(0) += 1;
    }

    let mut cached_norm: Option<(i64, Value)> = None;
    let mut cached_inputs: Option<Arc<super::model_routing::ProjectionInputs>> = None;
    let mut actual_inputs_key = inputs_key;
    let mut effective_epoch = routing_epoch;
    let mut sync_ok = true;

    if opencode_cli_present {
        let models = read_cached_opencode_models(&data_dir).await;
        if !models.is_empty() {
            let root_clone = project_root.clone();
            match crate::spawn_blocking(move || {
                super::model_routing::projection_inputs_cached_at(&root_clone)
            })
            .await
            {
                Ok((loaded_key, loaded_inputs)) => {
                    actual_inputs_key = loaded_key;
                    let step = sync_one_cached_local_cli_catalog(
                        routes,
                        owner,
                        &mut stored_row,
                        &mut cached_norm,
                        &loaded_inputs,
                        "opencode_acp",
                        "opencode",
                        "OpenCode (CLI)",
                        "opencode",
                        &models,
                    )
                    .await;
                    cached_inputs = Some(loaded_inputs);
                    match step {
                        CliCatalogSyncStep::Unchanged => {}
                        CliCatalogSyncStep::Committed => {
                            effective_epoch = super::model_routing::model_routing_epoch(owner);
                        }
                        CliCatalogSyncStep::NormalizeFailed => {
                            sync_ok = false;
                        }
                        CliCatalogSyncStep::CommitFailed => {
                            sync_ok = false;
                            let boundary = super::model_routing::model_routing_boundary(owner, "");
                            if let Ok(fresh) = routes.query("model_routing.get", boundary).await {
                                stored_row = fresh;
                            }
                        }
                    }
                }
                Err(_) => sync_ok = false,
            }
        }
    }

    let mut final_antigravity_verified = antigravity_verified;
    if sync_ok && antigravity_cache_stamp.is_some() {
        final_antigravity_verified =
            tofu_oauth::antigravity::verified_account(&stored_row).is_some();
        if final_antigravity_verified {
            let models = read_cached_antigravity_models(&data_dir).await;
            if !models.is_empty() {
                let inputs_res = match cached_inputs {
                    Some(existing) => Ok(existing),
                    None => {
                        let root_clone = project_root.clone();
                        crate::spawn_blocking(move || {
                            super::model_routing::projection_inputs_cached_at(&root_clone)
                        })
                        .await
                        .map(|(loaded_key, loaded_inputs)| {
                            actual_inputs_key = loaded_key;
                            loaded_inputs
                        })
                    }
                };
                match inputs_res {
                    Ok(loaded_inputs) => {
                        let step = sync_one_cached_local_cli_catalog(
                            routes,
                            owner,
                            &mut stored_row,
                            &mut cached_norm,
                            &loaded_inputs,
                            "acp",
                            "antigravity",
                            "Antigravity (CLI)",
                            "antigravity",
                            &models,
                        )
                        .await;
                        match step {
                            CliCatalogSyncStep::Unchanged => {}
                            CliCatalogSyncStep::Committed => {
                                effective_epoch = super::model_routing::model_routing_epoch(owner);
                            }
                            CliCatalogSyncStep::NormalizeFailed => {
                                sync_ok = false;
                            }
                            CliCatalogSyncStep::CommitFailed => {
                                sync_ok = false;
                                let boundary =
                                    super::model_routing::model_routing_boundary(owner, "");
                                if let Ok(fresh) = routes.query("model_routing.get", boundary).await
                                {
                                    stored_row = fresh;
                                }
                            }
                        }
                    }
                    Err(_) => sync_ok = false,
                }
            }
        }
    }

    if sync_ok {
        let final_revision = if stored_row.is_null() {
            Some(None)
        } else {
            super::model_routing::validate_stored_document(&stored_row).map(|(rev, _)| Some(rev))
        };
        if let Some(final_rev) = final_revision {
            let mut guard = cli_catalog_sync_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !guard.contains_key(&slot_key) && guard.len() >= CLI_CATALOG_SYNC_CACHE_CAP {
                guard.retain(|_, entry| entry.store.strong_count() > 0);
                if guard.len() >= CLI_CATALOG_SYNC_CACHE_CAP {
                    if let Some(evict_key) = guard
                        .iter()
                        .min_by_key(|(_, entry)| entry.access_seq)
                        .map(|(k, _)| k.clone())
                    {
                        guard.remove(&evict_key);
                    }
                }
            }
            guard.insert(
                slot_key,
                CachedCliCatalogSyncEntry {
                    store: store_weak,
                    store_ptr,
                    stamp: CliCatalogSyncStamp {
                        owner_id: owner,
                        tenant_id,
                        opencode_cache_stamp,
                        antigravity_cache_stamp,
                        opencode_cli_present,
                        antigravity_verified: final_antigravity_verified,
                        last_seen_revision: final_rev,
                        inputs_key: actual_inputs_key,
                        routing_epoch: effective_epoch,
                    },
                    access_seq: next_cli_sync_access_seq(),
                },
            );
        }
    }
    stored_row
}

fn query_wants_refresh(query: Option<&str>) -> bool {
    let Some(q) = query else {
        return false;
    };
    q.split('&').any(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        k == "refresh" && matches!(v, "1" | "true" | "yes")
    })
}

fn query_value<'a>(query: Option<&'a str>, key: &str) -> Option<&'a str> {
    let q = query?;
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key && !v.is_empty() {
            return Some(v);
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && matches!(path, EGRESS_AGENT_PATH | EXTERNAL_CLIS_PROBE_PATH)
}

fn read_legacy_agent_id(routes: &NativeRoutes, owner_user_id: i64) -> String {
    let path = routes.config_dir().join("oauth_egress_agents.json");
    let Ok(text) = crate::routes::database_panel::read_regular_nofollow_to_string_bounded(
        &path,
        MAX_LEGACY_STORE_BYTES,
    ) else {
        return String::new();
    };
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(&text) else {
        return String::new();
    };
    let Some(Value::String(candidate)) = doc.get(&owner_user_id.to_string()) else {
        return String::new();
    };
    if candidate.chars().count() > MAX_AGENT_ID_CHARS {
        return String::new();
    }
    candidate.clone()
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
    if path == ANTIGRAVITY_PATH && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(ctx) = principal else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        if !ctx.has_scope("admin") {
            return Some(v4_forbidden(
                method,
                "Missing required scope: admin",
                path,
                request_id,
            ));
        }
        if !supports_antigravity(routes, ctx) {
            return Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"state": "unsupported"}),
                request_id,
            ));
        }
        if query_wants_refresh(query) {
            routes.ext_cli_probes.invalidate_antigravity().await;
        }
        let status = routes.ext_cli_probes.antigravity_status(routes).await;
        if status.get("state").and_then(Value::as_str) == Some("ready") {
            if let (Some(owner), Some(models)) = (
                ctx.owner_user_id,
                status.get("models").and_then(Value::as_array),
            ) {
                sync_local_cli_catalog_into_authority(
                    routes,
                    owner,
                    "acp",
                    "antigravity",
                    "Antigravity (CLI)",
                    "antigravity",
                    models,
                )
                .await;
            }
        }
        return Some(v4_conditional_read_response(
            method, headers, &status, request_id,
        ));
    }

    if path == OPENCODE_PATH && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(ctx) = principal else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        if !ctx.has_scope("admin") {
            return Some(v4_forbidden(
                method,
                "Missing required scope: admin",
                path,
                request_id,
            ));
        }
        if !supports_antigravity(routes, ctx) {
            return Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"state": "unsupported"}),
                request_id,
            ));
        }
        if query_wants_refresh(query) {
            routes.ext_cli_probes.invalidate_opencode().await;
        }
        let status = routes.ext_cli_probes.opencode_status(routes).await;
        if status.get("state").and_then(Value::as_str) == Some("ready") {
            if let (Some(owner), Some(models)) = (
                ctx.owner_user_id,
                status.get("models").and_then(Value::as_array),
            ) {
                sync_local_cli_catalog_into_authority(
                    routes,
                    owner,
                    "opencode_acp",
                    "opencode",
                    "OpenCode (CLI)",
                    "opencode",
                    models,
                )
                .await;
            }
        }
        return Some(v4_conditional_read_response(
            method, headers, &status, request_id,
        ));
    }

    if path == EXTERNAL_CLIS_PATH && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(ctx) = principal else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        if !ctx.has_scope("admin") {
            return Some(v4_forbidden(
                method,
                "Missing required scope: admin",
                path,
                request_id,
            ));
        }
        if !supports_antigravity(routes, ctx) {
            return Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "supported": false,
                    "mode_c_ready": false,
                    "engine_ready": false,
                    "clis": [],
                }),
                request_id,
            ));
        }
        let probe_spec = match query_value(query, "probe") {
            Some(raw) => match resolve_external_cli_target(raw) {
                Some(spec) => Some(spec),
                None => {
                    return Some(v4_bad_request(
                        method,
                        &format!("Unknown external CLI target: {raw}"),
                        path,
                        request_id,
                    ));
                }
            },
            None => None,
        };
        let owner = ctx.owner_user_id.unwrap_or(PERSONAL_USER_ID);
        let doc =
            build_external_clis_inventory(routes, owner, probe_spec, query_wants_refresh(query))
                .await;
        return Some(v4_conditional_read_response(
            method, headers, &doc, request_id,
        ));
    }

    if path == EXTERNAL_CLIS_PROBE_PATH && *method == Method::POST {
        let Some(ctx) = principal else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        if !ctx.has_scope("admin") {
            return Some(v4_forbidden(
                method,
                "Missing required scope: admin",
                path,
                request_id,
            ));
        }
        if !supports_antigravity(routes, ctx) {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"state": "unsupported", "synced": false}),
                request_id,
            ));
        }
        let parsed = match parse_json_body(body, headers, false, true, None) {
            Ok(map) => map,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };
        let raw_target = parsed
            .get("target")
            .or_else(|| parsed.get("driver"))
            .or_else(|| parsed.get("subscription"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(spec) = resolve_external_cli_target(raw_target) else {
            return Some(v4_bad_request(
                method,
                "target (or driver/subscription) must name a registered local coding CLI",
                path,
                request_id,
            ));
        };
        let refresh = parsed
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let owner = ctx.owner_user_id.unwrap_or(PERSONAL_USER_ID);
        let mut status = routes
            .ext_cli_probes
            .external_cli_status(routes, spec, refresh)
            .await;
        let mut synced = false;
        if status.get("state").and_then(Value::as_str) == Some("ready")
            && !local_cli_subscription_uses_native_oauth(spec.subscription)
        {
            if let Some(models) = status.get("models").and_then(Value::as_array) {
                if !models.is_empty() {
                    sync_local_cli_catalog_into_authority(
                        routes,
                        owner,
                        spec.driver,
                        spec.subscription,
                        spec.display_name,
                        spec.brand,
                        models,
                    )
                    .await;
                    synced = true;
                }
            }
        }
        status["driver"] = json!(spec.driver);
        status["subscription"] = json!(spec.subscription);
        status["provider_id"] = json!(tofu_model_routing::cli_catalog::local_cli_provider_id(
            spec.subscription
        ));
        status["label"] = json!(spec.display_name);
        status["brand"] = json!(spec.brand);
        status["protocol"] = json!(spec.protocol.as_str());
        status["install_command"] = json!(spec.install_command);
        status["docs_url"] = json!(spec.docs_url);
        status["supports_mode_c"] = json!(true);
        status["synced"] = json!(synced);
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &status,
            request_id,
        ));
    }

    if path != EGRESS_AGENT_PATH {
        return None;
    }

    if matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner_id) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let mut payload = Map::new();
        payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
        let raw = match routes
            .query("desktop.egress_agent.get", payload.clone())
            .await
        {
            Ok(v) => v,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let pinned = if raw.get("present").and_then(Value::as_bool) == Some(true) {
            raw.get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        } else {
            let legacy = read_legacy_agent_id(routes, owner_id);
            let mut init_payload = payload;
            init_payload.insert("agent_id".to_owned(), Value::String(legacy));
            let suffix = random_hex(16).unwrap_or_else(|_| request_id.to_owned());
            let cmd_id = format!("desktop.egress_agent.initialize:{owner_id}:{suffix}");
            match routes
                .command(
                    "desktop.egress_agent.initialize",
                    init_payload,
                    Some(cmd_id),
                )
                .await
            {
                Ok(init_res) => init_res
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        };

        let tenant_id = tenant_id_str(principal);
        let agents = super::devices::online_adapter_agents(routes, owner_id, &tenant_id)
            .await
            .unwrap_or_default();

        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "pinned": pinned,
                "agents": agents,
            }),
            request_id,
        ));
    }

    if *method != Method::POST {
        return None;
    }

    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let agent_id = match optional_str(&parsed, "agent_id", "", Some(MAX_AGENT_ID_CHARS)) {
        Ok(s) => s,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };

    if !agent_id.is_empty() {
        let tenant_id = tenant_id_str(principal);
        let is_live_egress =
            match super::devices::online_adapter_agents(routes, owner_id, &tenant_id).await {
                Ok(agents) => agents
                    .iter()
                    .any(|a| a.get("agent_id").and_then(Value::as_str) == Some(agent_id.as_str())),
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            };
        let is_registered_egress = if is_live_egress {
            true
        } else {
            let mut query = Map::new();
            query.insert(
                "namespace".to_owned(),
                Value::String("desktop.node.v1".to_owned()),
            );
            query.insert(
                "key".to_owned(),
                Value::String(format!("{owner_id}:{agent_id}")),
            );
            query.insert("user_id".to_owned(), Value::from(owner_id));
            match routes.query("record.get", query).await {
                Ok(row) => row
                    .get("value")
                    .and_then(Value::as_object)
                    .is_some_and(|val| {
                        val.get("owner").and_then(Value::as_i64) == Some(owner_id)
                            && val.get("nodeId").and_then(Value::as_str) == Some(agent_id.as_str())
                            && val.get("status").and_then(Value::as_str) != Some("revoked")
                            && val.get("revoked").and_then(Value::as_bool) != Some(true)
                            && val.get("online").and_then(Value::as_bool) == Some(true)
                            && val
                                .get("capabilities")
                                .and_then(|c| c.get("egress"))
                                .is_some_and(|e| {
                                    e == &Value::Bool(true) || e.as_u64().is_some_and(|n| n > 0)
                                })
                    }),
                Err(_) => false,
            }
        };
        if !is_registered_egress {
            return Some(v4_bad_request(
                method,
                "agent_id is not an online egress-capable device for this owner",
                path,
                request_id,
            ));
        }
    }

    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert("agent_id".to_owned(), Value::String(agent_id));
    let suffix = random_hex(16).unwrap_or_else(|_| request_id.to_owned());
    let cmd_id = format!("desktop.egress_agent.set:{owner_id}:{suffix}");
    let res = match routes
        .command("desktop.egress_agent.set", payload, Some(cmd_id))
        .await
    {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let pinned = res
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"pinned": pinned}),
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_mode::AuthModeState;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::collections::BTreeSet;

    struct RecordingRoutingStore {
        calls: Mutex<Vec<(i64, String)>>,
        row: Value,
    }

    impl ApiStoragePort for RecordingRoutingStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "model_routing.get" {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.calls.lock().unwrap().push((owner, tenant));
                return Ok(self.row.clone());
            }
            Ok(Value::Null)
        }

        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    fn admin_principal(owner_user_id: i64, tenant_id: Option<&str>) -> AuthContext {
        AuthContext {
            key_id: "k".into(),
            name: "admin".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_user_id),
            account_user_id: String::new(),
            tenant_id: tenant_id.map(str::to_owned),
        }
    }

    fn verified_antigravity_row() -> Value {
        let bound = tofu_oauth::accounts::accounts_bind_local_cli(
            &[],
            "antigravity",
            "test-oauth-ag-subject",
            4_102_444_800.0,
        )
        .unwrap();
        json!({
            "revision": 1,
            "document": {
                "subscription_accounts": bound["rows"],
            }
        })
    }

    #[tokio::test]
    async fn antigravity_runtime_catalog_rejects_tenant_and_reads_personal_once() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(RecordingRoutingStore {
            calls: Mutex::new(Vec::new()),
            row: verified_antigravity_row(),
        });
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(tmp.path())
            .with_auth_mode_provider(Arc::new(|| AuthModeState {
                mode: AuthMode::Private,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            }));

        // Tenant-scoped admin must never query host-personal model_routing (tenant_id "").
        let tenant_admin = admin_principal(PERSONAL_USER_ID, Some("tenant-x"));
        assert!(antigravity_runtime_catalog(&routes, Some(&tenant_admin))
            .await
            .is_none());
        assert!(store.calls.lock().unwrap().is_empty());

        // Personal admin reads once with tenant_id "".
        let personal_admin = admin_principal(PERSONAL_USER_ID, None);
        let catalog = antigravity_runtime_catalog(&routes, Some(&personal_admin)).await;
        #[cfg(unix)]
        {
            assert_eq!(
                *store.calls.lock().unwrap(),
                vec![(PERSONAL_USER_ID, String::new())]
            );
            assert_eq!(catalog.unwrap()["subscription"], "antigravity");
        }
        #[cfg(not(unix))]
        let _ = catalog;

        // Preloaded routing row avoids a second model_routing.get and preserves gating.
        store.calls.lock().unwrap().clear();
        let row = verified_antigravity_row();
        let preloaded =
            antigravity_runtime_catalog_with_doc(&routes, Some(&personal_admin), Some(&row)).await;
        assert!(store.calls.lock().unwrap().is_empty());
        #[cfg(unix)]
        assert_eq!(preloaded.unwrap()["subscription"], "antigravity");
        #[cfg(not(unix))]
        let _ = preloaded;

        assert!(antigravity_runtime_catalog_with_doc(
            &routes,
            Some(&personal_admin),
            Some(&Value::Null),
        )
        .await
        .is_none());
        assert!(
            antigravity_runtime_catalog_with_doc(&routes, Some(&tenant_admin), Some(&row))
                .await
                .is_none()
        );
        assert!(store.calls.lock().unwrap().is_empty());

        let multi_routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(tmp.path())
            .with_auth_mode_provider(Arc::new(|| AuthModeState {
                mode: AuthMode::MultiUser,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            }));
        assert!(antigravity_runtime_catalog_with_doc(
            &multi_routes,
            Some(&personal_admin),
            Some(&row),
        )
        .await
        .is_none());

        // Boundary builder propagates trimmed tenant_id rather than hardcoding "".
        let trimmed_tenant = admin_principal(7, Some("  tenant-x  "));
        let boundary = antigravity_routing_boundary(7, Some(&trimmed_tenant));
        assert_eq!(boundary.get("owner_user_id"), Some(&json!(7)));
        assert_eq!(boundary.get("tenant_id"), Some(&json!("tenant-x")));
        let personal_boundary = antigravity_routing_boundary(7, Some(&personal_admin));
        assert_eq!(personal_boundary.get("tenant_id"), Some(&json!("")));

        // Minimal routing snapshot retains only offerings/accounts and passes null through.
        assert_eq!(minimal_routing_snapshot(&Value::Null), Value::Null);
        let full_row = json!({
            "revision": 3,
            "document": {
                "offerings": [{"wire_model_id": "m1", "context_window": 4096}],
                "subscription_accounts": row["document"]["subscription_accounts"],
                "credentials": [{"secret_reference": "vault:secret"}],
            }
        });
        let synced =
            sync_cached_local_cli_catalogs(&routes, Some(&personal_admin), full_row.clone()).await;
        assert_eq!(synced, full_row);
        let snapshot = minimal_routing_snapshot(&full_row);
        assert_eq!(snapshot["document"]["offerings"][0]["wire_model_id"], "m1");
        assert!(snapshot["document"]["subscription_accounts"].is_array());
        assert!(snapshot["document"].get("credentials").is_none());
    }

    #[tokio::test]
    async fn fetch_opencode_free_ids_rejects_oversized_and_redirect_responses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ok_body =
            r#"{"data":[{"id":"free-m","cost":{"input":0}},{"id":"paid-m","cost":{"input":1.5}}]}"#
                .to_owned();
        let oversized_body = format!(
            r#"{{"data":[{{"id":"free-big","cost":{{"input":0}}}}]}}{}"#,
            " ".repeat(4096)
        );
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let ok_body = ok_body.clone();
                let oversized_body = oversized_body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    let reply = match path {
                        "/ok" => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            ok_body.len(),
                            ok_body
                        ),
                        "/oversized" => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            oversized_body.len(),
                            oversized_body
                        ),
                        "/redirect" => format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                    };
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let base = format!("http://{addr}");
        let valid = fetch_opencode_free_ids_from(&format!("{base}/ok"), 5, 256).await;
        assert_eq!(valid, ["free-m".to_owned()].into_iter().collect());

        let oversized = fetch_opencode_free_ids_from(&format!("{base}/oversized"), 5, 256).await;
        assert!(
            oversized.is_empty(),
            "oversized JSON body must be rejected, got {oversized:?}"
        );

        let redirected = fetch_opencode_free_ids_from(&format!("{base}/redirect"), 5, 256).await;
        assert!(
            redirected.is_empty(),
            "redirects must not be followed, got {redirected:?}"
        );

        server.abort();
    }

    #[test]
    fn oauth_cli_probe_workspace_is_private_0700() {
        for prefix in ["tofu-antigravity-probe-", "tofu-opencode-probe-"] {
            let dir = create_cli_probe_workspace(prefix).expect("create probe workspace");
            let path = dir.path().to_path_buf();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .expect("utf-8 workspace name");
            assert!(
                name.starts_with(prefix),
                "expected prefix {prefix}, got {name}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::symlink_metadata(&path)
                    .expect("stat probe workspace")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o700, "probe workspace {prefix} must be 0o700");
            }
            drop(dir);
            assert!(!path.exists(), "probe workspace must be removed on drop");
        }
    }

    #[test]
    fn generic_cli_probe_models_are_never_labeled_free_by_name_suffix() {
        let rows = generic_cli_model_rows(&[
            tofu_agent_runtime::contracts::RuntimeModel {
                id: "gemini-4-neon-high-free".into(),
                name: "Gemini 4 Neon High".into(),
                is_default: false,
                hidden: false,
            },
            tofu_agent_runtime::contracts::RuntimeModel {
                id: "opencode/paid:free".into(),
                name: String::new(),
                is_default: false,
                hidden: false,
            },
        ]);
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter().all(|row| row["free"] == json!(false)),
            "generic CLI probes must never infer free from model names: {rows:?}"
        );
        assert_eq!(rows[1]["name"], json!("opencode/paid:free"));
    }

    #[test]
    fn read_legacy_agent_id_rejects_symlink_fifo_and_oversized_and_reads_valid() {
        let make_routes = |data_dir: &Path| {
            let store = Arc::new(RecordingRoutingStore {
                calls: Mutex::new(Vec::new()),
                row: Value::Null,
            });
            NativeRoutes::with_store(store).with_data_dir(data_dir)
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let routes = make_routes(tmp.path());
        assert_eq!(read_legacy_agent_id(&routes, 42), "");

        let cfg = routes.config_dir();
        std::fs::create_dir_all(&cfg).expect("mkdir config");
        let legacy_path = cfg.join("oauth_egress_agents.json");

        std::fs::write(&legacy_path, r#"{"42":"agent-alpha"}"#).expect("write valid legacy");
        assert_eq!(read_legacy_agent_id(&routes, 42), "agent-alpha");
        assert_eq!(read_legacy_agent_id(&routes, 99), "");

        // Exact MAX_LEGACY_STORE_BYTES succeeds; +1 byte is rejected.
        let prefix = r#"{"42":"agent-exact"}"#;
        let mut exact = prefix.as_bytes().to_vec();
        exact.resize(MAX_LEGACY_STORE_BYTES, b' ');
        std::fs::write(&legacy_path, &exact).expect("write exact");
        assert_eq!(read_legacy_agent_id(&routes, 42), "agent-exact");

        exact.push(b' ');
        std::fs::write(&legacy_path, &exact).expect("write oversized");
        assert_eq!(read_legacy_agent_id(&routes, 42), "");

        std::fs::remove_file(&legacy_path).expect("remove oversized");
        std::fs::create_dir(&legacy_path).expect("mkdir legacy");
        assert_eq!(read_legacy_agent_id(&routes, 42), "");
        std::fs::remove_dir(&legacy_path).expect("rmdir legacy");

        #[cfg(unix)]
        {
            use std::sync::mpsc;
            use std::time::Duration;

            let outside = tmp.path().join("outside.json");
            std::fs::write(&outside, r#"{"42":"agent-secret"}"#).expect("write outside");
            std::os::unix::fs::symlink(&outside, &legacy_path).expect("symlink legacy");
            assert_eq!(
                read_legacy_agent_id(&routes, 42),
                "",
                "symlink legacy store must be rejected"
            );
            std::fs::remove_file(&legacy_path).expect("remove symlink");

            std::os::unix::fs::symlink(tmp.path().join("missing.json"), &legacy_path)
                .expect("dangling symlink");
            assert_eq!(read_legacy_agent_id(&routes, 42), "");
            std::fs::remove_file(&legacy_path).expect("remove dangling symlink");

            let status = std::process::Command::new("mkfifo")
                .arg(&legacy_path)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed");
            let data_dir = tmp.path().to_path_buf();
            let (tx, rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let store = Arc::new(RecordingRoutingStore {
                    calls: Mutex::new(Vec::new()),
                    row: Value::Null,
                });
                let routes = NativeRoutes::with_store(store).with_data_dir(&data_dir);
                let _ = tx.send(read_legacy_agent_id(&routes, 42));
            });
            let result = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("read_legacy_agent_id must not block on FIFO");
            let _ = handle.join();
            assert_eq!(result, "");
        }
    }

    #[tokio::test]
    async fn bounded_nofollow_cached_cli_models_reject_symlink_fifo_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path();
        let ag_path = antigravity_cache_path(data_dir);
        let oc_path = opencode_cache_path(data_dir);
        std::fs::create_dir_all(ag_path.parent().unwrap()).unwrap();

        assert!(read_cached_antigravity_models(data_dir).await.is_empty());
        assert!(read_cached_opencode_models(data_dir).await.is_empty());

        let valid_ag =
            r#"{"subscription":"antigravity","models":[{"id":"gemini-x","name":"Gemini X"}]}"#;
        let valid_oc = r#"{"subscription":"opencode","models":[{"id":"oc-1","name":"OC 1"}]}"#;
        std::fs::write(&ag_path, valid_ag).unwrap();
        std::fs::write(&oc_path, valid_oc).unwrap();
        assert_eq!(read_cached_antigravity_models(data_dir).await.len(), 1);
        assert_eq!(read_cached_opencode_models(data_dir).await.len(), 1);

        let mut over_ag = valid_ag.as_bytes().to_vec();
        over_ag.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&ag_path, &over_ag).unwrap();
        assert!(
            read_cached_antigravity_models(data_dir).await.is_empty(),
            "oversized antigravity cache must be rejected"
        );
        std::fs::remove_file(&ag_path).unwrap();

        let mut over_oc = valid_oc.as_bytes().to_vec();
        over_oc.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&oc_path, &over_oc).unwrap();
        assert!(
            read_cached_opencode_models(data_dir).await.is_empty(),
            "oversized opencode cache must be rejected"
        );
        std::fs::remove_file(&oc_path).unwrap();

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};

            let outside_ag = tmp.path().join("outside-ag.json");
            let outside_oc = tmp.path().join("outside-oc.json");
            std::fs::write(&outside_ag, valid_ag).unwrap();
            std::fs::write(&outside_oc, valid_oc).unwrap();
            std::os::unix::fs::symlink(&outside_ag, &ag_path).unwrap();
            std::os::unix::fs::symlink(&outside_oc, &oc_path).unwrap();
            assert!(
                read_cached_antigravity_models(data_dir).await.is_empty(),
                "symlink antigravity cache must be rejected"
            );
            assert!(
                read_cached_opencode_models(data_dir).await.is_empty(),
                "symlink opencode cache must be rejected"
            );
            std::fs::remove_file(&ag_path).unwrap();
            std::fs::remove_file(&oc_path).unwrap();

            for (label, fifo_path, is_ag) in
                [("antigravity", ag_path, true), ("opencode", oc_path, false)]
            {
                let status = std::process::Command::new("mkfifo")
                    .arg(&fifo_path)
                    .status()
                    .unwrap();
                assert!(status.success());
                let dir_bg = data_dir.to_path_buf();
                let task = tokio::spawn(async move {
                    if is_ag {
                        read_cached_antigravity_models(&dir_bg).await.is_empty()
                    } else {
                        read_cached_opencode_models(&dir_bg).await.is_empty()
                    }
                });
                match tokio::time::timeout(Duration::from_secs(1), task).await {
                    Ok(Ok(empty)) => assert!(empty, "FIFO {label} cache must be rejected"),
                    Ok(Err(e)) => panic!("{label} FIFO task panicked: {e}"),
                    Err(_) => {
                        let _ = open(
                            &fifo_path,
                            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                            Mode::empty(),
                        );
                        panic!("{label} cache reader blocked on FIFO");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn external_clis_endpoint_enforces_admin_lists_all_specs_and_reads_disk_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path();
        let cache_dir = data_dir.join("runtime-catalog-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(
            external_cli_cache_path(data_dir, "command_code"),
            serde_json::to_vec(&json!({
                "runtime": "command_code_acp",
                "subscription": "command_code",
                "updated_at": 1_766_280_000u64,
                "models": [
                    {"id": "glm-5", "name": "GLM-5", "free": false}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let store = Arc::new(RecordingRoutingStore {
            calls: Mutex::new(Vec::new()),
            row: Value::Null,
        });
        let routes = NativeRoutes::with_store(store)
            .with_data_dir(data_dir)
            .with_auth_mode_provider(Arc::new(|| AuthModeState {
                mode: AuthMode::Private,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            }));

        // Unauthenticated -> 401
        let unauth = handle(
            &routes,
            &Method::GET,
            EXTERNAL_CLIS_PATH,
            None,
            &HeaderMap::new(),
            &[],
            None,
            "r1",
        )
        .await
        .expect("route matched");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Non-admin -> 403
        let non_admin = AuthContext {
            key_id: "k".into(),
            name: "user".into(),
            scopes: BTreeSet::from(["conversations".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let forbidden = handle(
            &routes,
            &Method::GET,
            EXTERNAL_CLIS_PATH,
            None,
            &HeaderMap::new(),
            &[],
            Some(&non_admin),
            "r2",
        )
        .await
        .expect("route matched");
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        // Personal admin -> 200 with full declarative CLI catalog & cached models (zero spawns)
        let admin = admin_principal(1, None);
        let ok = handle(
            &routes,
            &Method::GET,
            EXTERNAL_CLIS_PATH,
            None,
            &HeaderMap::new(),
            &[],
            Some(&admin),
            "r3",
        )
        .await
        .expect("route matched");
        assert_eq!(ok.status(), StatusCode::OK);
        use http_body_util::BodyExt;
        let bytes = ok.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let data = &body["data"];
        assert_eq!(data["supported"], true);
        let clis = data["clis"].as_array().expect("clis array");
        assert!(
            clis.len() >= 9,
            "expected all 9 built-in CLIs, got {}",
            clis.len()
        );
        let cmd_entry = clis
            .iter()
            .find(|c| c["subscription"] == "command_code")
            .expect("command_code present");
        assert_eq!(cmd_entry["driver"], "command_code_acp");
        assert_eq!(cmd_entry["models"][0]["id"], "glm-5");
        assert_eq!(cmd_entry["supports_mode_c"], true);
        assert_eq!(cmd_entry["has_free_or_cli_quota"], true);
        assert_eq!(cmd_entry["authoritative_free_models"], false);

        // POST probe rejects unknown target with 400
        assert!(claims_mutation(&Method::POST, EXTERNAL_CLIS_PROBE_PATH));
        let bad_probe = handle(
            &routes,
            &Method::POST,
            EXTERNAL_CLIS_PROBE_PATH,
            None,
            &HeaderMap::new(),
            br#"{"target":"nonexistent_cli"}"#,
            Some(&admin),
            "r4",
        )
        .await
        .expect("route matched");
        assert_eq!(bad_probe.status(), StatusCode::BAD_REQUEST);
    }
}
