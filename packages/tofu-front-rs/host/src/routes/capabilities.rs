//! Native Rust handlers for API v4 capabilities, tools inventory & system-prompt routes
//! (mirrors `packages/tofu-front-rs/host/src/routes`, `packages/tofu-front-rs/host/src/routes` + `packages/tofu-core-rs/src/tools_catalog`):
//! - `GET` / `HEAD` `/api/v4/capabilities`
//! - `POST` `/api/v4/capabilities/environment/refresh`
//! - `GET` / `HEAD` `/api/v4/tools`
//! - `GET` / `HEAD` `/api/v4/system-prompt/default`
//! - `GET` / `HEAD` `/api/v4/system-prompt/blocks`

use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::{
    now_seconds, query_param, require_owner_id, v4_conditional_read_response, v4_internal_error,
    v4_json_response, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::header::{HeaderValue, CACHE_CONTROL};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const SYSTEM_PROMPT_DEFAULTS_JSON: &str = include_str!("system_prompt_defaults.json");
const CAPABILITIES_STATIC_JSON: &str = include_str!("capabilities_static.json");
const TOOLS_STATIC_JSON: &str = include_str!("tools_static.json");

const ENV_CAPABILITIES: [&str; 8] = [
    "shell",
    "git",
    "python",
    "uv",
    "node",
    "browser",
    "devices",
    "lan_discovery",
];

fn defaults_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| {
        serde_json::from_str(SYSTEM_PROMPT_DEFAULTS_JSON).unwrap_or_else(|_| json!({}))
    })
}

fn capabilities_static_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| serde_json::from_str(CAPABILITIES_STATIC_JSON).unwrap_or_else(|_| json!({})))
}

fn tools_static_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| serde_json::from_str(TOOLS_STATIC_JSON).unwrap_or_else(|_| json!({})))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EnvSnapshot {
    revision: u64,
    local_kernel: bool,
    unavailable: BTreeMap<&'static str, &'static str>,
}

impl EnvSnapshot {
    fn to_json(&self) -> Value {
        let mut caps = Map::new();
        for cap in ENV_CAPABILITIES {
            let reason = self.unavailable.get(cap).copied();
            caps.insert(
                cap.to_owned(),
                json!({
                    "available": reason.is_none(),
                    "reason": reason,
                }),
            );
        }
        json!({
            "revision": self.revision,
            "local_kernel": self.local_kernel,
            "capabilities": caps,
        })
    }
}

fn is_executable_file(path: &Path) -> bool {
    tofu_bytes_util::is_executable_file(path)
}

fn tool_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        dirs.push(h.join(".local").join("bin"));
        dirs.push(h.join(".cargo").join("bin"));
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path_var));
    }
    dirs
}

fn resolve_executable(name: &str, dirs: &[PathBuf]) -> bool {
    let p = Path::new(name);
    if p.is_absolute() {
        return is_executable_file(p);
    }
    dirs.iter().any(|dir| is_executable_file(&dir.join(name)))
}

fn playwright_browser_present(project_root: &Path) -> bool {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(explicit) = std::env::var("PLAYWRIGHT_BROWSERS_PATH") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() && trimmed != "0" {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    let install_cache = project_root
        .join(".tofu-install-cache")
        .join("ms-playwright");
    if install_cache.is_dir() {
        candidates.push(install_cache);
    }
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(home).join(".cache").join("ms-playwright"));
    }
    for root in candidates {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if !(name_s.starts_with("chromium-") || name_s.starts_with("chromium_headless_shell-"))
            {
                continue;
            }
            let base = entry.path();
            for rel in [
                "chrome-linux64/chrome",
                "chrome-linux/chrome",
                "chrome-headless-shell-linux64/chrome-headless-shell",
                "chrome-linux/headless_shell",
                "chrome-linux64/headless_shell",
            ] {
                if is_executable_file(&base.join(rel)) {
                    return true;
                }
            }
        }
    }
    false
}

fn probe_environment(project_root: &Path) -> BTreeMap<&'static str, &'static str> {
    let mut unavailable = BTreeMap::new();
    let dirs = tool_search_dirs();
    if !is_executable_file(Path::new("/bin/sh")) && !resolve_executable("sh", &dirs) {
        unavailable.insert("shell", "not_installed");
    }
    if !resolve_executable("git", &dirs) {
        unavailable.insert("git", "not_installed");
    }
    if !resolve_executable("python3", &dirs) {
        unavailable.insert("python", "not_installed");
    }
    if !resolve_executable("uv", &dirs) || !resolve_executable("uvx", &dirs) {
        unavailable.insert("uv", "not_installed");
    }
    if !resolve_executable("node", &dirs) || !resolve_executable("npx", &dirs) {
        unavailable.insert("node", "not_installed");
    }
    if !playwright_browser_present(project_root) {
        unavailable.insert("browser", "not_installed");
    }
    if std::env::var("TOFU_DESKTOP_LAN_DISCOVERY")
        .ok()
        .is_some_and(|v| v.trim() == "0")
    {
        unavailable.insert("lan_discovery", "disabled");
    }
    unavailable
}

fn env_snapshot_cell() -> &'static Mutex<Option<EnvSnapshot>> {
    static SNAPSHOT: OnceLock<Mutex<Option<EnvSnapshot>>> = OnceLock::new();
    SNAPSHOT.get_or_init(|| Mutex::new(None))
}

fn current_env_snapshot(project_root: &Path, force_refresh: bool) -> EnvSnapshot {
    let lock = env_snapshot_cell();
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !force_refresh {
        if let Some(ref existing) = *guard {
            return existing.clone();
        }
    }
    let unavailable = probe_environment(project_root);
    let next = match guard.as_ref() {
        Some(prev) if prev.unavailable == unavailable && !prev.local_kernel => prev.clone(),
        Some(prev) => EnvSnapshot {
            revision: prev.revision + 1,
            local_kernel: false,
            unavailable,
        },
        None => EnvSnapshot {
            revision: 1,
            local_kernel: false,
            unavailable,
        },
    };
    *guard = Some(next.clone());
    next
}

pub(crate) fn read_features_flags(routes: &NativeRoutes) -> Map<String, Value> {
    read_features_flags_in_dir(&routes.config_dir())
}

pub(crate) async fn read_features_flags_async(config_dir: &Path) -> Map<String, Value> {
    let features_path = config_dir.join("features.json");
    let saved = crate::spawn_blocking(move || read_features_file(&features_path))
        .await
        .ok()
        .flatten();
    resolve_features_flags(saved.as_ref())
}

fn read_features_flags_in_dir(config_dir: &Path) -> Map<String, Value> {
    let features_path = config_dir.join("features.json");
    let saved = read_features_file(&features_path);
    resolve_features_flags(saved.as_ref())
}

fn resolve_features_flags(saved: Option<&Map<String, Value>>) -> Map<String, Value> {
    let env_bool = |name: &str, default: bool| -> bool {
        match std::env::var(name) {
            Ok(v) => {
                let s = v.trim().to_ascii_lowercase();
                if s.is_empty() {
                    default
                } else {
                    matches!(s.as_str(), "1" | "true" | "yes" | "on")
                }
            }
            Err(_) => default,
        }
    };
    let mut pptx = env_bool("PPTX_TRANSLATE_ENABLED", false);
    let mut cache_ext = env_bool("CACHE_EXTENDED_TTL", false);
    let mut debug_mode = env_bool("DEBUG_MODE", false);
    let artifacts = env_bool("ARTIFACTS_ENABLED", true);

    if let Some(saved) = saved {
        if let Some(v) = saved.get("pptx_translate_enabled").and_then(Value::as_bool) {
            pptx = v;
        }
        if let Some(v) = saved.get("cache_extended_ttl").and_then(Value::as_bool) {
            cache_ext = v;
        }
        if let Some(v) = saved.get("debug_mode").and_then(Value::as_bool) {
            debug_mode = v;
        }
    }
    let mut out = Map::new();
    out.insert("pptx_translate_enabled".to_owned(), Value::Bool(pptx));
    out.insert("cache_extended_ttl".to_owned(), Value::Bool(cache_ext));
    out.insert("debug_mode".to_owned(), Value::Bool(debug_mode));
    out.insert("artifacts_enabled".to_owned(), Value::Bool(artifacts));
    out
}

fn read_features_file(path: &Path) -> Option<Map<String, Value>> {
    let text =
        read_regular_nofollow_to_string_bounded(path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()?;
    serde_json::from_str(&text).ok()
}

fn read_relay_summary_in_dir(config_dir: &Path, mode: &str) -> Value {
    let mut signup_enabled = false;
    let mut billing_enabled = true;
    let mut model_relay_enabled = true;
    let relay_path = config_dir.join("relay.json");
    if let Ok(text) =
        read_regular_nofollow_to_string_bounded(&relay_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) {
            if let Some(v) = obj.get("signup_enabled").and_then(Value::as_bool) {
                signup_enabled = v;
            }
            if let Some(v) = obj.get("billing_enabled").and_then(Value::as_bool) {
                billing_enabled = v;
            }
            if let Some(v) = obj.get("model_relay_enabled").and_then(Value::as_bool) {
                model_relay_enabled = v;
            }
        }
    }
    json!({
        "mode": mode,
        "billing_enabled": billing_enabled,
        "model_relay_enabled": model_relay_enabled,
        "signup_enabled": signup_enabled,
    })
}

fn parse_bool_flag(query: Option<&str>, name: &str, default: bool) -> bool {
    let Some(raw) = query_param(query, name) else {
        return default;
    };
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return default;
    }
    matches!(trimmed.as_str(), "1" | "true" | "yes" | "on")
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/capabilities/environment/refresh"
}

#[inline(never)]
pub fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/capabilities") => {
            let root = routes.project_root();
            let config_dir = routes.config_dir();
            let mode = routes.auth_mode_state().mode.as_str().to_owned();
            let (env_snap, all_feats, relay) = crate::spawn_blocking(move || {
                let env_snap = current_env_snapshot(&root, false);
                let all_feats = read_features_flags_in_dir(&config_dir);
                let relay = read_relay_summary_in_dir(&config_dir, &mode);
                (env_snap, all_feats, relay)
            })
            .await
            .unwrap_or_else(|_| {
                (
                    EnvSnapshot {
                        revision: 1,
                        local_kernel: false,
                        unavailable: BTreeMap::new(),
                    },
                    Map::new(),
                    json!({}),
                )
            });
            let mut payload = capabilities_static_doc()
                .as_object()
                .cloned()
                .unwrap_or_default();
            payload.insert(
                "tofu_version".to_owned(),
                Value::String(routes.server_build().to_owned()),
            );
            let mut cap_feats = Map::new();
            for k in ["artifacts_enabled", "pptx_translate_enabled"] {
                if let Some(v) = all_feats.get(k) {
                    cap_feats.insert(k.to_owned(), v.clone());
                }
            }
            payload.insert("features".to_owned(), Value::Object(cap_feats));
            payload.insert("relay".to_owned(), relay);
            payload.insert("environment".to_owned(), env_snap.to_json());
            let sandbox_on = std::env::var("TOFU_CUSTOM_TOOLS_ALLOW_SANDBOX")
                .ok()
                .is_some_and(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                });
            if let Some(ext) = payload
                .get_mut("extensibility")
                .and_then(Value::as_object_mut)
            {
                if let Some(ct) = ext.get_mut("custom_tools").and_then(Value::as_object_mut) {
                    if let Some(modes) = ct.get_mut("modes").and_then(Value::as_object_mut) {
                        if let Some(sb) = modes.get_mut("sandbox").and_then(Value::as_object_mut) {
                            sb.insert("enabled".to_owned(), Value::Bool(sandbox_on));
                        }
                    }
                }
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &Value::Object(payload),
                request_id,
            ))
        }
        (&Method::POST, "/api/v4/capabilities/environment/refresh") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let root = routes.project_root();
            let env_snap = crate::spawn_blocking(move || current_env_snapshot(&root, true))
                .await
                .unwrap_or_else(|_| EnvSnapshot {
                    revision: 1,
                    local_kernel: false,
                    unavailable: BTreeMap::new(),
                });
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"environment": env_snap.to_json()}),
                request_id,
            ))
        }
        (&Method::GET | &Method::HEAD, "/api/v4/tools") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let Some(mut payload) = tools_static_doc().as_object().cloned() else {
                return Some(v4_internal_error(
                    method,
                    "Static tools metadata is unavailable",
                    path,
                    request_id,
                ));
            };
            payload.insert("generated_at".to_owned(), json!(now_seconds()));
            let config_path = routes.config_dir().join("server_config.json");
            let saved_feats = crate::spawn_blocking(move || {
                read_regular_nofollow_to_string_bounded(
                    &config_path,
                    crate::MAX_NATIVE_JSON_BODY_BYTES,
                )
            })
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("features").and_then(Value::as_object).cloned())
            .unwrap_or_default();
            if let Some(ref_obj) = payload.get_mut("reference").and_then(Value::as_object_mut) {
                for (src_k, dst_k) in [
                    ("browserEnabled", "browser_enabled"),
                    ("desktopEnabled", "desktop_enabled"),
                    ("imageGenEnabled", "image_gen_enabled"),
                    ("humanGuidanceEnabled", "human_guidance_enabled"),
                ] {
                    if let Some(b) = saved_feats.get(src_k).and_then(Value::as_bool) {
                        ref_obj.insert(dst_k.to_owned(), Value::Bool(b));
                    }
                }
            }
            let mut resp =
                v4_json_response(method, StatusCode::OK, &Value::Object(payload), request_id);
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
            Some(resp)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/system-prompt/default") => {
            let project = parse_bool_flag(query, "project", false);
            let tools = parse_bool_flag(query, "tools", true);
            let key = format!("{}_{}", i32::from(project), i32::from(tools));
            let Some(prompt) = defaults_doc()
                .get("default")
                .and_then(Value::as_object)
                .and_then(|map| map.get(&key))
                .and_then(Value::as_str)
            else {
                return Some(v4_internal_error(
                    method,
                    "Default system prompt is unavailable",
                    path,
                    request_id,
                ));
            };
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "prompt": prompt,
                    "project": project,
                    "tools": tools,
                }),
                request_id,
            ))
        }
        (&Method::GET | &Method::HEAD, "/api/v4/system-prompt/blocks") => {
            let project = parse_bool_flag(query, "project", false);
            let tools = parse_bool_flag(query, "tools", true);
            let key = format!("{}_{}", i32::from(project), i32::from(tools));
            let Some(blocks) = defaults_doc()
                .get("blocks")
                .and_then(Value::as_object)
                .and_then(|map| map.get(&key))
            else {
                return Some(v4_internal_error(
                    method,
                    "System prompt blocks are unavailable",
                    path,
                    request_id,
                ));
            };
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "blocks": blocks,
                    "project": project,
                    "tools": tools,
                }),
                request_id,
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
        match value {
            Value::String(s) => out.push(s.as_str()),
            Value::Array(items) => {
                for item in items {
                    collect_strings(item, out);
                }
            }
            Value::Object(map) => {
                for val in map.values() {
                    collect_strings(val, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn capabilities_static_advertises_only_live_v4_api_paths() {
        let doc = capabilities_static_doc();
        assert_eq!(doc.get("api_version").and_then(Value::as_str), Some("v4"));

        let mut strings = Vec::new();
        collect_strings(doc, &mut strings);
        for s in strings {
            assert!(
                !s.contains("/api/v1/") && !s.contains("/api/v3/"),
                "capabilities_static.json must not advertise retired API path: {s}"
            );
        }

        let agents = doc
            .get("agents")
            .and_then(Value::as_array)
            .expect("agents array");
        assert_eq!(agents.len(), 13);
        for agent in agents {
            let path = agent
                .get("path")
                .and_then(Value::as_str)
                .expect("agent path");
            assert!(
                path.starts_with("/api/v4/"),
                "agent endpoint must use /api/v4/: {path}"
            );
        }

        assert_eq!(
            doc.pointer("/events/transports/cursor_replay")
                .and_then(Value::as_str),
            Some("/api/v4/tasks/<task_id>/events?cursor=N")
        );
        assert_eq!(
            doc.pointer("/events/transports/sse/0")
                .and_then(Value::as_str),
            Some("/api/v4/tasks/<task_id>/stream")
        );
        assert_eq!(
            doc.pointer("/extensibility/custom_tools/submit_via")
                .and_then(Value::as_str),
            Some("/api/v4/agent/run")
        );
        assert_eq!(
            doc.pointer("/extensibility/custom_tools/result_callback")
                .and_then(Value::as_str),
            Some("/api/v4/tasks/{id}/tool_result")
        );
        assert_eq!(
            doc.pointer("/model_routing/endpoint")
                .and_then(Value::as_str),
            Some("/api/v4/model-routing")
        );
    }

    struct StubStore;
    impl crate::routes::ApiStoragePort for StubStore {
        fn query(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
            _cid: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
    }

    fn padded_json(prefix: &str, suffix: &str, total_len: usize) -> String {
        let pad = "a".repeat(total_len - prefix.len() - suffix.len());
        format!("{prefix}{pad}{suffix}")
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
    }

    #[cfg(unix)]
    fn unblock_fifo_reader(fifo: &Path) {
        let _ = rustix::fs::open(
            fifo,
            rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        );
    }

    #[cfg(unix)]
    fn run_sync_without_blocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                unblock_fifo_reader(fifo);
                let _ = handle.join();
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[cfg(unix)]
    async fn run_async_without_blocking<T, F>(fifo: &Path, label: &str, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        match tokio::time::timeout(std::time::Duration::from_secs(2), fut).await {
            Ok(val) => val,
            Err(_) => {
                unblock_fifo_reader(fifo);
                panic!("{label} blocked on FIFO");
            }
        }
    }

    async fn tools_browser_enabled(data_dir: &Path) -> bool {
        use http_body_util::BodyExt;
        let routes = NativeRoutes::with_store(std::sync::Arc::new(StubStore))
            .with_data_dir(data_dir.to_path_buf());
        let principal = crate::auth::local_admin_context();
        let resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/tools",
            None,
            &HeaderMap::new(),
            Some(&principal),
            "req-tools",
        )
        .await
        .expect("matched /api/v4/tools");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        body.pointer("/data/reference/browser_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn bounded_nofollow_capabilities_reads_reject_oversize_symlink_and_fifo() {
        let tmp = tempfile::tempdir().unwrap();

        // Owner gate on /api/v4/tools remains enforced.
        let unauth_routes = NativeRoutes::with_store(std::sync::Arc::new(StubStore))
            .with_data_dir(tmp.path().join("empty"));
        let unauth = handle(
            &unauth_routes,
            &Method::GET,
            "/api/v4/tools",
            None,
            &HeaderMap::new(),
            None,
            "req-unauth",
        )
        .await
        .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Missing files preserve defaults.
        let empty_data = tmp.path().join("empty");
        let empty_cfg = empty_data.join("config");
        assert_eq!(
            read_features_flags_async(&empty_cfg).await["pptx_translate_enabled"],
            json!(false)
        );
        assert!(read_features_file(&empty_cfg.join("features.json")).is_none());
        assert_eq!(
            read_relay_summary_in_dir(&empty_cfg, "open")["signup_enabled"],
            json!(false)
        );
        assert!(!tools_browser_enabled(&empty_data).await);

        // Normal regular files load cleanly.
        let ok_data = tmp.path().join("ok");
        let ok_cfg = ok_data.join("config");
        std::fs::create_dir_all(&ok_cfg).unwrap();
        let feats_ok = ok_cfg.join("features.json");
        let relay_ok = ok_cfg.join("relay.json");
        let sc_ok = ok_cfg.join("server_config.json");
        std::fs::write(&feats_ok, r#"{"pptx_translate_enabled":true}"#).unwrap();
        std::fs::write(&relay_ok, r#"{"signup_enabled":true}"#).unwrap();
        std::fs::write(&sc_ok, r#"{"features":{"browserEnabled":true}}"#).unwrap();
        assert_eq!(
            read_features_flags_async(&ok_cfg).await["pptx_translate_enabled"],
            json!(true)
        );
        assert!(read_features_file(&feats_ok).is_some());
        assert_eq!(
            read_relay_summary_in_dir(&ok_cfg, "open")["signup_enabled"],
            json!(true)
        );
        assert!(tools_browser_enabled(&ok_data).await);

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) files fall back to defaults.
        let big_len = crate::MAX_NATIVE_JSON_BODY_BYTES + 1;
        let big_data = tmp.path().join("big");
        let big_cfg = big_data.join("config");
        std::fs::create_dir_all(&big_cfg).unwrap();
        std::fs::write(
            big_cfg.join("features.json"),
            padded_json(
                r#"{"pptx_translate_enabled":true,"pad":""#,
                r#""}"#,
                big_len,
            ),
        )
        .unwrap();
        std::fs::write(
            big_cfg.join("relay.json"),
            padded_json(r#"{"signup_enabled":true,"pad":""#, r#""}"#, big_len),
        )
        .unwrap();
        std::fs::write(
            big_cfg.join("server_config.json"),
            padded_json(
                r#"{"features":{"browserEnabled":true},"pad":""#,
                r#""}"#,
                big_len,
            ),
        )
        .unwrap();
        assert_eq!(
            read_features_flags_async(&big_cfg).await["pptx_translate_enabled"],
            json!(false)
        );
        assert!(read_features_file(&big_cfg.join("features.json")).is_none());
        assert_eq!(
            read_relay_summary_in_dir(&big_cfg, "open")["signup_enabled"],
            json!(false)
        );
        assert!(!tools_browser_enabled(&big_data).await);

        #[cfg(unix)]
        {
            let link_data = tmp.path().join("link");
            let link_cfg = link_data.join("config");
            std::fs::create_dir_all(&link_cfg).unwrap();
            std::os::unix::fs::symlink(&feats_ok, link_cfg.join("features.json")).unwrap();
            std::os::unix::fs::symlink(&relay_ok, link_cfg.join("relay.json")).unwrap();
            std::os::unix::fs::symlink(&sc_ok, link_cfg.join("server_config.json")).unwrap();
            assert_eq!(
                read_features_flags_async(&link_cfg).await["pptx_translate_enabled"],
                json!(false)
            );
            assert!(read_features_file(&link_cfg.join("features.json")).is_none());
            assert_eq!(
                read_relay_summary_in_dir(&link_cfg, "open")["signup_enabled"],
                json!(false)
            );
            assert!(!tools_browser_enabled(&link_data).await);

            let fifo_data = tmp.path().join("fifo");
            let fifo_cfg = fifo_data.join("config");
            std::fs::create_dir_all(&fifo_cfg).unwrap();
            let feats_fifo = fifo_cfg.join("features.json");
            let relay_fifo = fifo_cfg.join("relay.json");
            let sc_fifo = fifo_cfg.join("server_config.json");
            make_fifo(&feats_fifo);
            make_fifo(&relay_fifo);
            make_fifo(&sc_fifo);
            assert_eq!(
                run_async_without_blocking(
                    &feats_fifo,
                    "read_features_flags_async",
                    read_features_flags_async(&fifo_cfg),
                )
                .await["pptx_translate_enabled"],
                json!(false)
            );
            let feats_fifo_bg = feats_fifo.clone();
            assert!(
                run_sync_without_blocking(&feats_fifo, "read_features_file", move || {
                    read_features_file(&feats_fifo_bg)
                },)
                .is_none()
            );
            let fifo_cfg_bg = fifo_cfg.clone();
            assert_eq!(
                run_sync_without_blocking(&relay_fifo, "read_relay_summary_in_dir", move || {
                    read_relay_summary_in_dir(&fifo_cfg_bg, "open")
                })["signup_enabled"],
                json!(false)
            );
            assert!(
                !run_async_without_blocking(
                    &sc_fifo,
                    "tools server_config.json",
                    tools_browser_enabled(&fifo_data),
                )
                .await
            );
        }
    }
}
