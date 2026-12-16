//! Native cloud-drive protocol execution, authenticated health/quota probing,
//! unified cloud + mounted-directory file browsing/read/write handlers, and
//! read-only local resource auto-discovery for the Resource Hub.

use crate::auth::AuthContext;
use crate::routes::fernet::open_bound_secret_async;
use crate::routes::{
    now_millis, parse_json_body, parse_query_pairs, v4_bad_request, v4_conditional_read_response,
    v4_forbidden, v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tofu_resource_fabric::cloud_drive::{
    self, CloudDriveConfig, CloudDriveDriver, CloudDriveEntry, CloudDriveError, CloudHttpTransport,
    HttpReply, HttpRequest,
};
use tofu_resource_fabric::hub::{
    is_http_probeable, CustomResourceRecord, HubAccessMode, HubActionHint, HubCategory,
    HubDiscoveryCandidate, HubHealthStatus, HubMetric, HubProbeSnapshot, HubResourceItem,
    HubSourceKind, HUB_SECRET_PURPOSE,
};

const DEFAULT_PREVIEW_BYTES: usize = 65_536;
const MAX_PREVIEW_BYTES: usize = 262_144;
const MAX_WRITE_BYTES: usize = 2 * 1024 * 1024;
const LOCAL_PROBE_TIMEOUT_MS: u64 = 250;

fn now_secs_i64() -> i64 {
    now_millis().div_euclid(1000)
}

/// Owner-bound outbound HTTP transport used by native cloud-drive drivers
/// (Baidu Netdisk, Quark Drive, Aliyun Drive, 123Pan, AList, WebDAV, S3/OSS,
/// OneDrive, Dropbox) and authenticated custom endpoint probes.
pub trait CloudDriveTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        owner: u64,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpReply, String>> + Send + 'a>>;
}

struct OwnerBoundTransport {
    owner: u64,
    inner: Arc<dyn CloudDriveTransport>,
}

impl CloudHttpTransport for OwnerBoundTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpReply, String>> + Send + 'a>> {
        self.inner.send(self.owner, request)
    }
}

async fn unseal_item_secret(
    routes: &NativeRoutes,
    owner: i64,
    record: &CustomResourceRecord,
) -> Option<String> {
    let sealed = record.sealed_secret.as_deref().filter(|s| !s.is_empty())?;
    open_bound_secret_async(
        &routes.config_dir(),
        sealed,
        HUB_SECRET_PURPOSE,
        owner,
        &record.id,
    )
    .await
    .ok()
    .filter(|s| !s.is_empty())
}

async fn build_drive_config(
    routes: &NativeRoutes,
    owner: i64,
    record: &CustomResourceRecord,
    driver: CloudDriveDriver,
) -> CloudDriveConfig {
    CloudDriveConfig {
        driver,
        endpoint: record.endpoint.clone(),
        region: record.region.clone(),
        secret: unseal_item_secret(routes, owner, record).await,
        cached_drive_id: record
            .last_probe
            .as_ref()
            .and_then(|p| p.remote_drive_id.clone()),
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if trimmed == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(trimmed)
}

fn stat_disk_bytes(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        rustix::fs::statvfs(path).ok().map(|st| {
            let total = (st.f_blocks).saturating_mul(st.f_frsize);
            let free = (st.f_bavail).saturating_mul(st.f_frsize);
            let used = total.saturating_sub(free);
            (used, total)
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

async fn resolve_confined_local_path(
    canonical_root: &Path,
    raw_rel: &str,
) -> Result<PathBuf, &'static str> {
    let trimmed = raw_rel.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
        return Ok(canonical_root.to_path_buf());
    }
    let rel_str = trimmed.trim_start_matches(['/', '\\']);
    let mut joined = canonical_root.to_path_buf();
    for comp in Path::new(rel_str).components() {
        match comp {
            Component::Normal(part) => joined.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("Path escapes mounted directory root.");
            }
        }
    }
    if let Ok(canon) = tokio::fs::canonicalize(&joined).await {
        if !canon.starts_with(canonical_root) {
            return Err("Symlink target escapes mounted directory root.");
        }
    }
    Ok(joined)
}

async fn open_local_mount_root(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
    record: &CustomResourceRecord,
) -> Result<PathBuf, (StatusCode, &'static str, String)> {
    let Some(raw_mount) = record
        .mount_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err((
            StatusCode::BAD_REQUEST,
            "mount_path_missing",
            "This resource has no local mount_path or native cloud driver configured.".into(),
        ));
    };
    let expanded = expand_tilde(raw_mount);
    let canonical_root = tokio::fs::canonicalize(&expanded).await.map_err(|err| {
        (
            StatusCode::BAD_GATEWAY,
            "mount_unavailable",
            format!("Mounted directory '{raw_mount}' is unreachable: {err}"),
        )
    })?;
    if !tokio::fs::metadata(&canonical_root)
        .await
        .is_ok_and(|m| m.is_dir())
    {
        return Err((
            StatusCode::BAD_GATEWAY,
            "mount_not_dir",
            format!("Mount path '{raw_mount}' is not a directory."),
        ));
    }
    if let Ok(cfg) = tokio::fs::canonicalize(routes.config_dir()).await {
        if canonical_root.starts_with(&cfg) || cfg.starts_with(&canonical_root) {
            return Err((
                StatusCode::FORBIDDEN,
                "mount_forbidden",
                "Mounted storage resources cannot access Tofu server configuration directories."
                    .into(),
            ));
        }
    }
    // Enterprise multi-tenant isolation (default-deny): host-local workstation
    // paths are permitted only for single-tenant personal requests unless the
    // deployment explicitly configures `TOFU_TENANT_MOUNTS_ROOT` and confines
    // the mount within `<TOFU_TENANT_MOUNTS_ROOT>/<tenant_id>/u<owner>`.
    if let Some(tenant_id) = principal
        .and_then(|ctx| ctx.tenant_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let valid_tenant = !tenant_id.contains('/')
            && !tenant_id.contains('\\')
            && tenant_id != "."
            && tenant_id != ".."
            && tenant_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !valid_tenant {
            return Err((
                StatusCode::FORBIDDEN,
                "mount_forbidden",
                "Invalid tenant scope for local filesystem mount.".into(),
            ));
        }
        let Some(base_root) = std::env::var("TOFU_TENANT_MOUNTS_ROOT")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
        else {
            return Err((
                StatusCode::FORBIDDEN,
                "mount_forbidden_multitenant",
                "Host-local filesystem mounts are disabled in multi-tenant deployments unless confined under TOFU_TENANT_MOUNTS_ROOT."
                    .into(),
            ));
        };
        let scoped_root = PathBuf::from(base_root)
            .join(tenant_id)
            .join(format!("u{owner}"));
        let canonical_tenant_root = tokio::fs::canonicalize(&scoped_root).await.map_err(|_| {
            (
                StatusCode::FORBIDDEN,
                "mount_forbidden_multitenant",
                "Mounted directory is outside the caller's tenant storage root.".into(),
            )
        })?;
        if !canonical_root.starts_with(&canonical_tenant_root) {
            return Err((
                StatusCode::FORBIDDEN,
                "mount_forbidden_multitenant",
                "Mounted directory escapes the caller's tenant storage root.".into(),
            ));
        }
    }
    Ok(canonical_root)
}

/// Protocol-aware live health + account + storage quota probe for any custom resource item.
pub(super) async fn probe_custom_record(
    routes: &NativeRoutes,
    owner: i64,
    record: &CustomResourceRecord,
) -> HubProbeSnapshot {
    let started = Instant::now();
    let now_ms = now_millis();

    // 1. Native cloud drive driver probe (Baidu, Quark, Aliyun, 123Pan, AList, WebDAV, S3/OSS, OneDrive, Dropbox)
    if let Some(driver) = record.cloud_driver() {
        let needs_secret = matches!(
            driver,
            CloudDriveDriver::BaiduPan
                | CloudDriveDriver::QuarkPan
                | CloudDriveDriver::AliyunDrive
                | CloudDriveDriver::Pan123
                | CloudDriveDriver::S3Compat
                | CloudDriveDriver::OneDrive
                | CloudDriveDriver::Dropbox
        );
        if (!needs_secret || record.has_secret())
            && (driver != CloudDriveDriver::WebDav || record.endpoint.is_some())
            && (driver != CloudDriveDriver::Alist || record.endpoint.is_some())
        {
            if let Some(transport_arc) = routes.cloud_drive_transport() {
                let bound = OwnerBoundTransport {
                    owner: owner as u64,
                    inner: transport_arc,
                };
                let cfg = build_drive_config(routes, owner, record, driver).await;
                let elapsed = || Some(started.elapsed().as_millis() as u64);
                return match cloud_drive::probe(&cfg, &bound, now_secs_i64()).await {
                    Ok(quota) => HubProbeSnapshot {
                        status: HubHealthStatus::Online,
                        probed_at_ms: now_ms,
                        latency_ms: elapsed(),
                        http_status: quota.http_status.or(Some(200)),
                        detail: quota
                            .detail
                            .or_else(|| Some(format!("{} connected", driver.display_name()))),
                        account_label: quota.account_label,
                        storage_used_bytes: quota.used_bytes,
                        storage_total_bytes: quota.total_bytes,
                        remote_drive_id: quota.drive_id,
                    },
                    Err(CloudDriveError::Auth(msg)) => HubProbeSnapshot {
                        status: HubHealthStatus::Attention,
                        probed_at_ms: now_ms,
                        latency_ms: elapsed(),
                        http_status: Some(401),
                        detail: Some(msg),
                        account_label: None,
                        storage_used_bytes: None,
                        storage_total_bytes: None,
                        remote_drive_id: None,
                    },
                    Err(CloudDriveError::Upstream { status, message }) => HubProbeSnapshot {
                        status: if status.is_some() {
                            HubHealthStatus::Degraded
                        } else {
                            HubHealthStatus::Offline
                        },
                        probed_at_ms: now_ms,
                        latency_ms: elapsed(),
                        http_status: status,
                        detail: Some(message),
                        account_label: None,
                        storage_used_bytes: None,
                        storage_total_bytes: None,
                        remote_drive_id: None,
                    },
                    Err(other) => HubProbeSnapshot {
                        status: HubHealthStatus::Degraded,
                        probed_at_ms: now_ms,
                        latency_ms: elapsed(),
                        http_status: None,
                        detail: Some(other.to_string()),
                        account_label: None,
                        storage_used_bytes: None,
                        storage_total_bytes: None,
                        remote_drive_id: None,
                    },
                };
            }
        }
    }

    // 2. Local / LAN OpenAI-compatible inference server probe (discovers live model count!)
    if record.subtype == "local_llm_serve" {
        if let Some(ep) = record.endpoint.as_deref().filter(|e| is_http_probeable(e)) {
            if let Some(transport_arc) = routes.cloud_drive_transport() {
                let models_url = if ep.ends_with("/models") {
                    ep.to_owned()
                } else {
                    format!("{}/models", ep.trim_end_matches('/'))
                };
                let mut req = HttpRequest::get(models_url);
                if let Some(secret) = unseal_item_secret(routes, owner, record).await {
                    req = req.with_header("authorization", format!("Bearer {}", secret.trim()));
                }
                if let Ok(rep) = transport_arc.send(owner as u64, req).await {
                    let ms = started.elapsed().as_millis() as u64;
                    if rep.is_success() {
                        let count = rep
                            .json()
                            .get("data")
                            .and_then(Value::as_array)
                            .map(Vec::len)
                            .unwrap_or(0);
                        return HubProbeSnapshot {
                            status: HubHealthStatus::Online,
                            probed_at_ms: now_ms,
                            latency_ms: Some(ms),
                            http_status: Some(rep.status),
                            detail: Some(if count > 0 {
                                format!("OpenAI API online · {count} model(s) loaded")
                            } else {
                                format!("HTTP {}", rep.status)
                            }),
                            account_label: (count > 0).then(|| format!("{count} models")),
                            storage_used_bytes: None,
                            storage_total_bytes: None,
                            remote_drive_id: None,
                        };
                    }
                }
            }
        }
    }

    // 3. Generic HTTP(S) endpoint probe (authenticated via sealed Bearer secret when present)
    if let Some(endpoint) = record.endpoint.as_deref().filter(|e| is_http_probeable(e)) {
        if let Some(transport_arc) = routes.cloud_drive_transport() {
            let mut req = HttpRequest::get(endpoint);
            if let Some(secret) = unseal_item_secret(routes, owner, record).await {
                let trimmed = secret.trim();
                let auth_val = if trimmed.starts_with("Bearer ") || trimmed.starts_with("Basic ") {
                    trimmed.to_owned()
                } else if record.subtype == "notion" {
                    req = req.with_header("notion-version", "2022-06-28");
                    format!("Bearer {trimmed}")
                } else if record.subtype == "zotero_library" {
                    req = req.with_header("zotero-api-key", trimmed);
                    String::new()
                } else {
                    format!("Bearer {trimmed}")
                };
                if !auth_val.is_empty() {
                    req = req.with_header("authorization", auth_val);
                }
            }
            match transport_arc.send(owner as u64, req).await {
                Ok(rep) => {
                    let status = if (200..400).contains(&rep.status) {
                        HubHealthStatus::Online
                    } else if rep.status == 401 || rep.status == 403 {
                        HubHealthStatus::Attention
                    } else {
                        HubHealthStatus::Degraded
                    };
                    return HubProbeSnapshot {
                        status,
                        probed_at_ms: now_ms,
                        latency_ms: Some(started.elapsed().as_millis() as u64),
                        http_status: Some(rep.status),
                        detail: Some(format!("HTTP {}", rep.status)),
                        account_label: None,
                        storage_used_bytes: None,
                        storage_total_bytes: None,
                        remote_drive_id: None,
                    };
                }
                Err(_) => {
                    // Fall through to resource_endpoint_probe if attached (e.g. test fixtures).
                }
            }
        }
        if let Some(probe_port) = &routes.resource_endpoint_probe {
            return match probe_port.status(owner as u64, endpoint).await {
                Ok(code) => {
                    let status = if code.is_success() || code.is_redirection() {
                        HubHealthStatus::Online
                    } else if code == StatusCode::UNAUTHORIZED || code == StatusCode::FORBIDDEN {
                        HubHealthStatus::Attention
                    } else {
                        HubHealthStatus::Degraded
                    };
                    HubProbeSnapshot {
                        status,
                        probed_at_ms: now_ms,
                        latency_ms: Some(started.elapsed().as_millis() as u64),
                        http_status: Some(code.as_u16()),
                        detail: Some(format!("HTTP {}", code.as_u16())),
                        account_label: None,
                        storage_used_bytes: None,
                        storage_total_bytes: None,
                        remote_drive_id: None,
                    }
                }
                Err(_) => HubProbeSnapshot {
                    status: HubHealthStatus::Offline,
                    probed_at_ms: now_ms,
                    latency_ms: Some(started.elapsed().as_millis() as u64),
                    http_status: None,
                    detail: Some("Endpoint unreachable via Home network".into()),
                    account_label: None,
                    storage_used_bytes: None,
                    storage_total_bytes: None,
                    remote_drive_id: None,
                },
            };
        }
        return HubProbeSnapshot {
            status: HubHealthStatus::Ready,
            probed_at_ms: now_ms,
            latency_ms: None,
            http_status: None,
            detail: Some("HTTP endpoint probe port unavailable on this host".into()),
            account_label: None,
            storage_used_bytes: None,
            storage_total_bytes: None,
            remote_drive_id: None,
        };
    }

    // 4. Local mounted directory reachability + disk capacity stats
    if let Some(mount) = record.mount_path.as_deref() {
        let expanded = expand_tilde(mount);
        return match tokio::fs::metadata(&expanded).await {
            Ok(meta) if meta.is_dir() => {
                let expanded_for_stat = expanded.clone();
                let (used, total) =
                    crate::spawn_blocking(move || stat_disk_bytes(&expanded_for_stat))
                        .await
                        .ok()
                        .flatten()
                        .map(|(u, t)| (Some(u), Some(t)))
                        .unwrap_or((None, None));
                HubProbeSnapshot {
                    status: HubHealthStatus::Online,
                    probed_at_ms: now_ms,
                    latency_ms: Some(started.elapsed().as_millis() as u64),
                    http_status: None,
                    detail: Some("Mounted directory reachable".into()),
                    account_label: None,
                    storage_used_bytes: used,
                    storage_total_bytes: total,
                    remote_drive_id: None,
                }
            }
            Ok(_) => HubProbeSnapshot {
                status: HubHealthStatus::Degraded,
                probed_at_ms: now_ms,
                latency_ms: Some(started.elapsed().as_millis() as u64),
                http_status: None,
                detail: Some("Mount path exists but is not a directory".into()),
                account_label: None,
                storage_used_bytes: None,
                storage_total_bytes: None,
                remote_drive_id: None,
            },
            Err(_) => HubProbeSnapshot {
                status: HubHealthStatus::Offline,
                probed_at_ms: now_ms,
                latency_ms: Some(started.elapsed().as_millis() as u64),
                http_status: None,
                detail: Some("Mount path not currently mounted or accessible".into()),
                account_label: None,
                storage_used_bytes: None,
                storage_total_bytes: None,
                remote_drive_id: None,
            },
        };
    }

    HubProbeSnapshot {
        status: HubHealthStatus::Ready,
        probed_at_ms: now_ms,
        latency_ms: None,
        http_status: None,
        detail: Some(
            "Registered logical resource (no HTTP endpoint or local mount to probe)".into(),
        ),
        account_label: None,
        storage_used_bytes: None,
        storage_total_bytes: None,
        remote_drive_id: None,
    }
}

fn cloud_err_response(
    method: &Method,
    path: &str,
    request_id: &str,
    err: CloudDriveError,
) -> Response<BoxBody> {
    match err {
        CloudDriveError::Auth(msg) => v4_problem_with_code(
            method,
            StatusCode::PRECONDITION_FAILED,
            "cloud_drive_auth_failed",
            &msg,
            path,
            request_id,
        ),
        CloudDriveError::InvalidInput(msg) | CloudDriveError::Unsupported(msg) => {
            v4_bad_request(method, &msg, path, request_id)
        }
        CloudDriveError::NotFound(msg) => v4_not_found(method, &msg, path, request_id),
        CloudDriveError::Upstream { message, .. } => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "cloud_drive_upstream_error",
            &message,
            path,
            request_id,
        ),
    }
}

/// `GET` / `HEAD` `/api/v4/resources/hub/items/{item_id}/files?path=&q=&limit=`
pub(super) async fn handle_files_list(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    item_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match super::require_admin_owner_pub(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let found = match super::get_custom_record_pub(routes, owner, item_id).await {
        Ok(f) => f,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, _)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    if !record.enabled {
        return v4_problem_with_code(
            method,
            StatusCode::PRECONDITION_FAILED,
            "resource_disabled",
            "Enable this resource before browsing files.",
            path,
            request_id,
        );
    }
    if *method == Method::HEAD {
        return v4_conditional_read_response(method, headers, &json!({}), request_id);
    }

    let params: std::collections::BTreeMap<String, String> =
        parse_query_pairs(query).into_iter().collect();
    let req_path = params
        .get("path")
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("/");
    let search_q = params
        .get("q")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 200);

    // Prefer native remote protocol when configured with driver & transport; fall back to local mount_path.
    if let Some(driver) = record.cloud_driver() {
        let can_use_native = match driver {
            CloudDriveDriver::BaiduPan
            | CloudDriveDriver::QuarkPan
            | CloudDriveDriver::AliyunDrive
            | CloudDriveDriver::Pan123
            | CloudDriveDriver::OneDrive
            | CloudDriveDriver::Dropbox => record.has_secret(),
            CloudDriveDriver::Alist | CloudDriveDriver::WebDav => record.endpoint.is_some(),
            CloudDriveDriver::S3Compat => {
                record.has_secret() && record.endpoint.as_deref().is_some_and(is_http_probeable)
            }
        };
        if can_use_native {
            let Some(transport_arc) = routes.cloud_drive_transport() else {
                return v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "cloud_drive_transport_unavailable",
                    "Cloud drive network transport is unavailable on this host.",
                    path,
                    request_id,
                );
            };
            let bound = OwnerBoundTransport {
                owner: owner as u64,
                inner: transport_arc,
            };
            let cfg = build_drive_config(routes, owner, &record, driver).await;
            let res = if let Some(q) = search_q {
                cloud_drive::search(&cfg, &bound, q, limit, now_secs_i64()).await
            } else {
                cloud_drive::list(&cfg, &bound, req_path, limit, now_secs_i64()).await
            };
            return match res {
                Ok(files) => v4_conditional_read_response(
                    method,
                    headers,
                    &json!({
                        "item_id": record.id,
                        "name": record.name,
                        "driver": driver.as_str(),
                        "path": req_path,
                        "query": search_q.unwrap_or(""),
                        "writable": record.access_mode != Some(HubAccessMode::ReadOnly),
                        "files": files,
                    }),
                    request_id,
                ),
                Err(err) => cloud_err_response(method, path, request_id, err),
            };
        }
    }

    // Local mounted directory fallback (tenant-confined when multi-tenant).
    let root = match open_local_mount_root(routes, principal, owner, &record).await {
        Ok(r) => r,
        Err((status, code, msg)) => {
            return v4_problem_with_code(method, status, code, &msg, path, request_id);
        }
    };
    let target = match resolve_confined_local_path(&root, req_path).await {
        Ok(p) => p,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    if !tokio::fs::metadata(&target).await.is_ok_and(|m| m.is_dir()) {
        return v4_bad_request(method, "Target path is not a directory.", path, request_id);
    }

    let mut files: Vec<CloudDriveEntry> = Vec::new();
    let needle = search_q.map(str::to_lowercase);
    if let Ok(mut rd) = tokio::fs::read_dir(&target).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let fname = entry.file_name().to_string_lossy().into_owned();
            if let Some(q) = needle.as_deref() {
                if !fname.to_lowercase().contains(q) {
                    continue;
                }
            }
            let meta = entry.metadata().await.ok();
            let is_folder = meta.as_ref().is_some_and(|m| m.is_dir());
            let size_bytes = if is_folder {
                None
            } else {
                meta.as_ref().map(|m| m.len())
            };
            let rel_path = if req_path == "/" || req_path == "." {
                format!("/{fname}")
            } else {
                format!("{}/{fname}", req_path.trim_end_matches('/'))
            };
            files.push(CloudDriveEntry {
                id: rel_path.clone(),
                name: fname,
                path: rel_path,
                is_folder,
                size_bytes,
                mime_type: None,
                modified_time: None,
                web_view_link: None,
            });
            if files.len() >= limit {
                break;
            }
        }
    }
    files.sort_by(|a, b| {
        b.is_folder
            .cmp(&a.is_folder)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "item_id": record.id,
            "name": record.name,
            "driver": "local_mount",
            "path": req_path,
            "query": search_q.unwrap_or(""),
            "writable": record.access_mode != Some(HubAccessMode::ReadOnly),
            "files": files,
        }),
        request_id,
    )
}

/// `POST /api/v4/resources/hub/items/{item_id}/files/read`
pub(super) async fn handle_files_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match super::require_admin_owner_pub(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["path", "file_id", "max_bytes"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let found = match super::get_custom_record_pub(routes, owner, item_id).await {
        Ok(f) => f,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, _)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    let req_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let file_id = parsed
        .get("file_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if req_path.is_empty() && file_id.is_none() {
        return v4_bad_request(method, "path or file_id is required.", path, request_id);
    }
    let max_bytes = parsed
        .get("max_bytes")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_PREVIEW_BYTES)
        .clamp(1, MAX_PREVIEW_BYTES);

    if let Some(driver) = record.cloud_driver() {
        let can_use_native = match driver {
            CloudDriveDriver::BaiduPan
            | CloudDriveDriver::QuarkPan
            | CloudDriveDriver::AliyunDrive
            | CloudDriveDriver::Pan123
            | CloudDriveDriver::OneDrive
            | CloudDriveDriver::Dropbox => record.has_secret(),
            CloudDriveDriver::Alist | CloudDriveDriver::WebDav => record.endpoint.is_some(),
            CloudDriveDriver::S3Compat => {
                record.has_secret() && record.endpoint.as_deref().is_some_and(is_http_probeable)
            }
        };
        if can_use_native {
            let Some(transport_arc) = routes.cloud_drive_transport() else {
                return v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "cloud_drive_transport_unavailable",
                    "Cloud drive network transport is unavailable on this host.",
                    path,
                    request_id,
                );
            };
            let bound = OwnerBoundTransport {
                owner: owner as u64,
                inner: transport_arc,
            };
            let cfg = build_drive_config(routes, owner, &record, driver).await;
            return match cloud_drive::read(
                &cfg,
                &bound,
                if req_path.is_empty() { "/" } else { req_path },
                file_id,
                max_bytes,
                now_secs_i64(),
            )
            .await
            {
                Ok(res) => v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "file": res.entry,
                        "binary": res.binary,
                        "size_bytes": res.size_bytes,
                        "truncated": res.truncated,
                        "content": res.content,
                    }),
                    request_id,
                ),
                Err(err) => cloud_err_response(method, path, request_id, err),
            };
        }
    }

    let root = match open_local_mount_root(routes, principal, owner, &record).await {
        Ok(r) => r,
        Err((status, code, msg)) => {
            return v4_problem_with_code(method, status, code, &msg, path, request_id);
        }
    };
    let target = match resolve_confined_local_path(&root, req_path).await {
        Ok(p) => p,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    if !tokio::fs::metadata(&target)
        .await
        .is_ok_and(|m| m.is_file())
    {
        return v4_not_found(
            method,
            "File not found in mounted directory.",
            path,
            request_id,
        );
    }
    let bytes = match tokio::fs::read(&target).await {
        Ok(b) => b,
        Err(err) => {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "mount_read_failed",
                &format!("Failed to read mounted file: {err}"),
                path,
                request_id,
            )
        }
    };
    let total = bytes.len();
    let truncated = total > max_bytes;
    let slice = &bytes[..total.min(max_bytes)];
    let binary = slice.iter().take(8192).any(|&b| b == 0);
    let entry = CloudDriveEntry {
        id: req_path.to_owned(),
        name: req_path.rsplit('/').next().unwrap_or(req_path).to_owned(),
        path: req_path.to_owned(),
        is_folder: false,
        size_bytes: Some(total as u64),
        mime_type: None,
        modified_time: None,
        web_view_link: None,
    };
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "file": entry,
            "binary": binary,
            "size_bytes": total,
            "truncated": truncated,
            "content": (!binary).then(|| String::from_utf8_lossy(slice).into_owned()),
        }),
        request_id,
    )
}

/// `POST /api/v4/resources/hub/items/{item_id}/files/write`
pub(super) async fn handle_files_write(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match super::require_admin_owner_pub(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["action", "path", "content"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let found = match super::get_custom_record_pub(routes, owner, item_id).await {
        Ok(f) => f,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, _)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    if record.access_mode == Some(HubAccessMode::ReadOnly) {
        return v4_forbidden(
            method,
            "This storage resource is configured as read_only.",
            path,
            request_id,
        );
    }
    let action = parsed
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("write")
        .trim()
        .to_ascii_lowercase();
    let req_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(req_path) = req_path else {
        return v4_bad_request(method, "path is required.", path, request_id);
    };
    let content = parsed.get("content").and_then(Value::as_str).unwrap_or("");
    if action == "write" && content.len() > MAX_WRITE_BYTES {
        return v4_bad_request(
            method,
            "File content exceeds 2 MiB write limit.",
            path,
            request_id,
        );
    }
    if action != "write" && action != "mkdir" {
        return v4_bad_request(
            method,
            "action must be 'write' or 'mkdir'.",
            path,
            request_id,
        );
    }

    if let Some(driver) = record.cloud_driver() {
        let can_use_native = match driver {
            CloudDriveDriver::BaiduPan
            | CloudDriveDriver::QuarkPan
            | CloudDriveDriver::AliyunDrive
            | CloudDriveDriver::Pan123
            | CloudDriveDriver::OneDrive
            | CloudDriveDriver::Dropbox => record.has_secret(),
            CloudDriveDriver::Alist | CloudDriveDriver::WebDav => record.endpoint.is_some(),
            CloudDriveDriver::S3Compat => {
                record.has_secret() && record.endpoint.as_deref().is_some_and(is_http_probeable)
            }
        };
        if can_use_native {
            let Some(transport_arc) = routes.cloud_drive_transport() else {
                return v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "cloud_drive_transport_unavailable",
                    "Cloud drive network transport is unavailable on this host.",
                    path,
                    request_id,
                );
            };
            let bound = OwnerBoundTransport {
                owner: owner as u64,
                inner: transport_arc,
            };
            let cfg = build_drive_config(routes, owner, &record, driver).await;
            let res = if action == "mkdir" {
                cloud_drive::mkdir(&cfg, &bound, req_path, now_secs_i64()).await
            } else {
                cloud_drive::write(&cfg, &bound, req_path, content.as_bytes(), now_secs_i64()).await
            };
            return match res {
                Ok(receipt) => v4_json_response(
                    method,
                    StatusCode::OK,
                    &serde_json::to_value(receipt).unwrap_or_else(|_| json!({ "ok": true })),
                    request_id,
                ),
                Err(err) => cloud_err_response(method, path, request_id, err),
            };
        }
    }

    // Local mount path write / mkdir
    let root = match open_local_mount_root(routes, principal, owner, &record).await {
        Ok(r) => r,
        Err((status, code, msg)) => {
            return v4_problem_with_code(method, status, code, &msg, path, request_id);
        }
    };
    let target = match resolve_confined_local_path(&root, req_path).await {
        Ok(p) => p,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    if action == "mkdir" {
        if let Err(err) = tokio::fs::create_dir_all(&target).await {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "mount_mkdir_failed",
                &format!("Failed to create directory: {err}"),
                path,
                request_id,
            );
        }
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "path": req_path, "bytes_written": 0, "is_folder": true, "ok": true }),
            request_id,
        );
    }
    if let Some(parent) = target.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Err(err) = tokio::fs::write(&target, content.as_bytes()).await {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "mount_write_failed",
            &format!("Failed to write file: {err}"),
            path,
            request_id,
        );
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "path": req_path,
            "bytes_written": content.len(),
            "is_folder": false,
            "ok": true,
        }),
        request_id,
    )
}

async fn ingest_drive_bytes_to_knowledge(
    routes: &NativeRoutes,
    owner: i64,
    raw_name: &str,
    bytes: Vec<u8>,
    indexed: &mut Vec<Value>,
    errors: &mut Vec<Value>,
    duplicate_count: &mut usize,
) {
    use crate::routes::knowledge::row_to_document;
    use crate::routes::media::attachment_ref;
    use crate::routes::media_document_upload::{store_document, UploadError, UploadTarget};
    use tofu_knowledge_studio::knowledge::store_domain::op_sanitize_display_name;

    let display_name = op_sanitize_display_name(&json!({ "filename": raw_name }))
        .ok()
        .and_then(|value| value["display_name"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "document".into());
    match store_document(
        routes,
        owner,
        display_name.clone(),
        bytes,
        UploadTarget::Library,
    )
    .await
    {
        Ok((document, duplicate)) => {
            if duplicate {
                *duplicate_count += 1;
            }
            let mut projected = row_to_document(&document);
            projected["duplicate"] = Value::Bool(duplicate);
            projected["sourceUrl"] = attachment_ref(&document)["sourceUrl"].clone();
            indexed.push(projected);
        }
        Err(error) => {
            let detail = match error {
                UploadError::Unsupported => "This document format has no native parser",
                UploadError::Invalid => "No searchable text could be extracted",
                UploadError::Storage(err) if err.code == "database_conflict" => {
                    "The document changed during import"
                }
                _ => "Unexpected indexing failure",
            };
            errors.push(json!({ "name": display_name, "error": detail }));
        }
    }
}

/// `POST /api/v4/resources/hub/items/{item_id}/files/import-knowledge`
///
/// Downloads a single file or syncs all files in a folder from a connected cloud
/// drive or local mount and indexes them directly into the owner's Knowledge Base
/// via the shared `store_document(..., UploadTarget::Library)` authority.
pub(super) async fn handle_files_import_knowledge(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match super::require_admin_owner_pub(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["path", "file_id", "mode", "name"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let found = match super::get_custom_record_pub(routes, owner, item_id).await {
        Ok(f) => f,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, _)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    let req_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("/");
    let file_id = parsed
        .get("file_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_name = parsed
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mode = parsed
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or(if file_id.is_some() { "file" } else { "auto" });
    if !matches!(mode, "auto" | "file" | "folder") {
        return v4_bad_request(
            method,
            "mode must be 'auto', 'file', or 'folder'.",
            path,
            request_id,
        );
    }

    let mut indexed = Vec::new();
    let mut errors = Vec::new();
    let mut duplicate_count: usize = 0;

    if let Some(driver) = record.cloud_driver() {
        let can_use_native = match driver {
            CloudDriveDriver::BaiduPan
            | CloudDriveDriver::QuarkPan
            | CloudDriveDriver::AliyunDrive
            | CloudDriveDriver::Pan123
            | CloudDriveDriver::OneDrive
            | CloudDriveDriver::Dropbox => record.has_secret(),
            CloudDriveDriver::Alist | CloudDriveDriver::WebDav => record.endpoint.is_some(),
            CloudDriveDriver::S3Compat => {
                record.has_secret() && record.endpoint.as_deref().is_some_and(is_http_probeable)
            }
        };
        if can_use_native {
            let Some(transport_arc) = routes.cloud_drive_transport() else {
                return v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "cloud_drive_transport_unavailable",
                    "Cloud drive network transport is unavailable on this host.",
                    path,
                    request_id,
                );
            };
            let bound = OwnerBoundTransport {
                owner: owner as u64,
                inner: transport_arc,
            };
            let cfg = build_drive_config(routes, owner, &record, driver).await;
            let now = now_secs_i64();
            let folder_sync = mode == "folder"
                || (mode == "auto"
                    && file_id.is_none()
                    && (req_path.is_empty() || req_path == "/" || req_path.ends_with('/')));
            if folder_sync {
                let list_path = if req_path.is_empty() { "/" } else { req_path };
                let entries = match cloud_drive::list(&cfg, &bound, list_path, 200, now).await {
                    Ok(entries) => entries,
                    Err(err) => return cloud_err_response(method, path, request_id, err),
                };
                for entry in entries.into_iter().filter(|e| !e.is_folder) {
                    let target_path = if entry.path.is_empty() {
                        format!("{}/{}", list_path.trim_end_matches('/'), entry.name)
                    } else {
                        entry.path.clone()
                    };
                    let entry_id = (!entry.id.is_empty()).then_some(entry.id.as_str());
                    match cloud_drive::read_raw(&cfg, &bound, &target_path, entry_id, now).await {
                        Ok(res) => {
                            let bytes = res
                                .raw_bytes
                                .or_else(|| res.content.map(String::into_bytes))
                                .unwrap_or_default();
                            ingest_drive_bytes_to_knowledge(
                                routes,
                                owner,
                                &entry.name,
                                bytes,
                                &mut indexed,
                                &mut errors,
                                &mut duplicate_count,
                            )
                            .await;
                        }
                        Err(err) => {
                            errors.push(json!({ "name": entry.name, "error": err.to_string() }));
                        }
                    }
                }
            } else {
                let target_path = if req_path.is_empty() { "/" } else { req_path };
                match cloud_drive::read_raw(&cfg, &bound, target_path, file_id, now).await {
                    Ok(res) => {
                        let raw_name = explicit_name
                            .or_else(|| {
                                (!res.entry.name.is_empty()).then_some(res.entry.name.as_str())
                            })
                            .or_else(|| target_path.rsplit('/').next().filter(|s| !s.is_empty()))
                            .unwrap_or("document");
                        let bytes = res
                            .raw_bytes
                            .or_else(|| res.content.map(String::into_bytes))
                            .unwrap_or_default();
                        ingest_drive_bytes_to_knowledge(
                            routes,
                            owner,
                            raw_name,
                            bytes,
                            &mut indexed,
                            &mut errors,
                            &mut duplicate_count,
                        )
                        .await;
                    }
                    Err(err) => return cloud_err_response(method, path, request_id, err),
                }
            }
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "item_id": record.id,
                    "name": record.name,
                    "path": req_path,
                    "imported_count": indexed.len().saturating_sub(duplicate_count),
                    "duplicate_count": duplicate_count,
                    "error_count": errors.len(),
                    "indexed": indexed,
                    "errors": errors,
                }),
                request_id,
            );
        }
    }

    // Local mounted directory import (single file or directory sync)
    let root = match open_local_mount_root(routes, principal, owner, &record).await {
        Ok(r) => r,
        Err((status, code, msg)) => {
            return v4_problem_with_code(method, status, code, &msg, path, request_id);
        }
    };
    let target = match resolve_confined_local_path(&root, req_path).await {
        Ok(p) => p,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    let meta = match tokio::fs::metadata(&target).await {
        Ok(m) => m,
        Err(_) => {
            return v4_not_found(
                method,
                "Target file or folder not found in mounted directory.",
                path,
                request_id,
            );
        }
    };
    if meta.is_file() {
        let raw_name = explicit_name
            .or_else(|| target.file_name().and_then(|n| n.to_str()))
            .unwrap_or("document");
        match tokio::fs::read(&target).await {
            Ok(bytes) => {
                ingest_drive_bytes_to_knowledge(
                    routes,
                    owner,
                    raw_name,
                    bytes,
                    &mut indexed,
                    &mut errors,
                    &mut duplicate_count,
                )
                .await;
            }
            Err(err) => {
                return v4_problem_with_code(
                    method,
                    StatusCode::BAD_GATEWAY,
                    "mount_read_failed",
                    &format!("Failed to read mounted file: {err}"),
                    path,
                    request_id,
                );
            }
        }
    } else if meta.is_dir() {
        let mut rd = match tokio::fs::read_dir(&target).await {
            Ok(rd) => rd,
            Err(err) => {
                return v4_problem_with_code(
                    method,
                    StatusCode::BAD_GATEWAY,
                    "mount_read_failed",
                    &format!("Failed to list mounted directory: {err}"),
                    path,
                    request_id,
                );
            }
        };
        let mut child_files: Vec<(String, std::path::PathBuf)> = Vec::new();
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if entry.file_type().await.is_ok_and(|ft| ft.is_file()) {
                child_files.push((name, entry.path()));
            }
        }
        child_files.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, file_path) in child_files {
            match tokio::fs::read(&file_path).await {
                Ok(bytes) => {
                    ingest_drive_bytes_to_knowledge(
                        routes,
                        owner,
                        &name,
                        bytes,
                        &mut indexed,
                        &mut errors,
                        &mut duplicate_count,
                    )
                    .await;
                }
                Err(err) => {
                    errors.push(json!({ "name": name, "error": err.to_string() }));
                }
            }
        }
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "item_id": record.id,
            "name": record.name,
            "path": req_path,
            "imported_count": indexed.len().saturating_sub(duplicate_count),
            "duplicate_count": duplicate_count,
            "error_count": errors.len(),
            "indexed": indexed,
            "errors": errors,
        }),
        request_id,
    )
}

/// Read-only local environment discovery (loopback ports, rclone remote names,
/// local cloud-drive / knowledge sync folders, Docker socket). Never reads
/// secrets or auto-grants access.
pub(super) async fn discover_local_candidates(
    existing: &[(CustomResourceRecord, i64)],
) -> Vec<HubDiscoveryCandidate> {
    let mut existing_endpoints = BTreeSet::new();
    let mut existing_mounts = BTreeSet::new();
    for (rec, _) in existing {
        if let Some(ep) = rec.endpoint.as_deref() {
            existing_endpoints.insert(ep.trim().trim_end_matches('/').to_ascii_lowercase());
        }
        if let Some(mp) = rec.mount_path.as_deref() {
            existing_mounts.insert(mp.trim().trim_end_matches('/').to_owned());
        }
    }

    let mut out: Vec<HubDiscoveryCandidate> = Vec::new();

    // 1. Loopback local service port probes (fast concurrent 250ms TCP connect on 127.0.0.1)
    let port_specs: &[(&str, u16, HubCategory, &str, &str, &str, &str, &str)] = &[
        (
            "discover-ollama",
            11434,
            HubCategory::Compute,
            "local_llm_serve",
            "Ollama Local GPU LLM",
            "Ollama (127.0.0.1:11434)",
            "http://127.0.0.1:11434/v1",
            "Detected running Ollama inference daemon on localhost:11434",
        ),
        (
            "discover-lmstudio",
            1234,
            HubCategory::Compute,
            "local_llm_serve",
            "LM Studio Local LLM",
            "LM Studio (127.0.0.1:1234)",
            "http://127.0.0.1:1234/v1",
            "Detected running LM Studio server on localhost:1234",
        ),
        (
            "discover-vllm",
            8000,
            HubCategory::Compute,
            "local_llm_serve",
            "vLLM / SGLang Inference",
            "Local GPU Server (:8000)",
            "http://127.0.0.1:8000/v1",
            "Detected local OpenAI-compatible HTTP server on localhost:8000",
        ),
        (
            "discover-alist",
            5244,
            HubCategory::Storage,
            "alist",
            "AList / OpenList 本地聚合网盘",
            "AList / OpenList (127.0.0.1:5244)",
            "http://127.0.0.1:5244",
            "Detected running AList/OpenList gateway on localhost:5244 (aggregates Baidu/Quark/Aliyun/115/etc.)",
        ),
        (
            "discover-minio",
            9000,
            HubCategory::Storage,
            "s3_oss",
            "MinIO Local Object Storage",
            "MinIO S3 (127.0.0.1:9000)",
            "http://127.0.0.1:9000/default",
            "Detected local MinIO S3-compatible service on localhost:9000",
        ),
        (
            "discover-postgres",
            5432,
            HubCategory::Knowledge,
            "database_conn",
            "Local PostgreSQL",
            "PostgreSQL (127.0.0.1:5432)",
            "postgres://127.0.0.1:5432/postgres",
            "Detected local PostgreSQL database listening on localhost:5432",
        ),
        (
            "discover-redis",
            6379,
            HubCategory::Knowledge,
            "database_conn",
            "Local Redis",
            "Redis (127.0.0.1:6379)",
            "redis://127.0.0.1:6379/0",
            "Detected local Redis cache/store listening on localhost:6379",
        ),
    ];

    let mut handles = Vec::with_capacity(port_specs.len());
    for &(id, port, cat, subtype, name, provider, ep, detail) in port_specs {
        handles.push(async move {
            let addr = format!("127.0.0.1:{port}");
            let reachable = tokio::time::timeout(
                Duration::from_millis(LOCAL_PROBE_TIMEOUT_MS),
                tokio::net::TcpStream::connect(&addr),
            )
            .await
            .is_ok_and(|res| res.is_ok());
            (reachable, id, cat, subtype, name, provider, ep, detail)
        });
    }
    for (reachable, id, cat, subtype, name, provider, ep, detail) in
        futures_util::future::join_all(handles).await
    {
        if !reachable {
            continue;
        }
        let ep_norm = ep.trim_end_matches('/').to_ascii_lowercase();
        out.push(HubDiscoveryCandidate {
            id: id.into(),
            category: cat,
            subtype: subtype.into(),
            name: name.into(),
            provider: provider.into(),
            detail: detail.into(),
            endpoint: Some(ep.into()),
            mount_path: None,
            access_mode: (cat == HubCategory::Storage).then_some(HubAccessMode::ReadWrite),
            already_registered: existing_endpoints.contains(&ep_norm),
            tags: vec!["discovered".into(), "local".into()],
        });
    }

    // 2. Local Docker socket
    if tokio::fs::metadata("/var/run/docker.sock").await.is_ok() {
        let ep = "unix:///var/run/docker.sock";
        out.push(HubDiscoveryCandidate {
            id: "discover-docker".into(),
            category: HubCategory::Compute,
            subtype: "container_runtime".into(),
            name: "Local Docker Engine".into(),
            provider: "Docker".into(),
            detail: "Detected local Docker daemon socket (/var/run/docker.sock)".into(),
            endpoint: Some(ep.into()),
            mount_path: None,
            access_mode: None,
            already_registered: existing_endpoints.contains(ep),
            tags: vec!["discovered".into(), "docker".into()],
        });
    }

    // 3. Home directory cloud-sync & knowledge folders (existence only; never lists contents)
    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(&home);
        let folder_specs: &[(&str, &str, HubCategory, &str, &str, &str)] = &[
            (
                "Nutstore Files",
                "nutstore-local",
                HubCategory::Storage,
                "nutstore",
                "坚果云本地同步目录",
                "Nutstore",
            ),
            (
                "坚果云",
                "nutstore-cn",
                HubCategory::Storage,
                "nutstore",
                "坚果云本地同步目录",
                "Nutstore",
            ),
            (
                "BaiduNetdisk",
                "baidu-local",
                HubCategory::Storage,
                "baidu_pan",
                "百度网盘本地同步目录",
                "百度网盘",
            ),
            (
                "百度网盘",
                "baidu-cn",
                HubCategory::Storage,
                "baidu_pan",
                "百度网盘本地同步目录",
                "百度网盘",
            ),
            (
                "OneDrive",
                "onedrive-local",
                HubCategory::Storage,
                "onedrive",
                "OneDrive 本地目录",
                "Microsoft OneDrive",
            ),
            (
                "Dropbox",
                "dropbox-local",
                HubCategory::Storage,
                "dropbox",
                "Dropbox 本地目录",
                "Dropbox",
            ),
            (
                "Obsidian",
                "obsidian-home",
                HubCategory::Knowledge,
                "obsidian_vault",
                "Obsidian 笔记库",
                "Obsidian",
            ),
            (
                "Documents/Obsidian",
                "obsidian-docs",
                HubCategory::Knowledge,
                "obsidian_vault",
                "Obsidian 笔记库",
                "Obsidian",
            ),
            (
                "Zotero",
                "zotero-home",
                HubCategory::Knowledge,
                "zotero_library",
                "Zotero 科研文献库",
                "Zotero",
            ),
        ];
        for &(rel, slug, cat, subtype, name, provider) in folder_specs {
            let full = home_path.join(rel);
            if tokio::fs::metadata(&full).await.is_ok_and(|m| m.is_dir()) {
                let full_str = full.to_string_lossy().into_owned();
                let tilde_str = format!("~/{rel}");
                let already = existing_mounts.contains(full_str.trim_end_matches('/'))
                    || existing_mounts.contains(tilde_str.trim_end_matches('/'));
                out.push(HubDiscoveryCandidate {
                    id: format!("discover-{slug}"),
                    category: cat,
                    subtype: subtype.into(),
                    name: name.into(),
                    provider: provider.into(),
                    detail: format!("Detected local folder {tilde_str}"),
                    endpoint: None,
                    mount_path: Some(full_str),
                    access_mode: Some(HubAccessMode::ReadWrite),
                    already_registered: already,
                    tags: vec!["discovered".into(), "local".into()],
                });
            }
        }

        // 4. Rclone remotes (reads ONLY [section] names and `type = ...`, NEVER reads tokens!)
        let rclone_cfg = home_path.join(".config/rclone/rclone.conf");
        if let Ok(text) = tokio::fs::read_to_string(&rclone_cfg).await {
            let mut cur_name: Option<String> = None;
            let mut cur_type: Option<String> = None;
            let flush = |name: Option<String>,
                         rtype: Option<String>,
                         out: &mut Vec<HubDiscoveryCandidate>,
                         existing_eps: &BTreeSet<String>| {
                let Some(remote) = name else { return };
                if remote.is_empty() {
                    return;
                }
                let ep = format!("rclone://{remote}");
                let rtype_s = rtype.unwrap_or_else(|| "rclone".into());
                out.push(HubDiscoveryCandidate {
                    id: format!("discover-rclone-{}", remote.to_ascii_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), "-")),
                    category: HubCategory::Storage,
                    subtype: "rclone".into(),
                    name: format!("Rclone · {remote}"),
                    provider: format!("Rclone ({rtype_s})"),
                    detail: format!("Found rclone remote [{remote}] (type={rtype_s}) in ~/.config/rclone/rclone.conf"),
                    endpoint: Some(ep.clone()),
                    mount_path: None,
                    access_mode: Some(HubAccessMode::ReadWrite),
                    already_registered: existing_eps.contains(&ep.to_ascii_lowercase()),
                    tags: vec!["discovered".into(), "rclone".into()],
                });
            };
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
                    flush(
                        cur_name.take(),
                        cur_type.take(),
                        &mut out,
                        &existing_endpoints,
                    );
                    cur_name = Some(trimmed[1..trimmed.len() - 1].trim().to_owned());
                } else if let Some((k, v)) = trimmed.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("type") {
                        cur_type = Some(v.trim().to_owned());
                    }
                }
            }
            flush(
                cur_name.take(),
                cur_type.take(),
                &mut out,
                &existing_endpoints,
            );
        }
    }

    out
}

/// Project owner's Knowledge Base into the Resource Hub `knowledge` pillar.
pub(super) async fn collect_knowledge_item(
    routes: &NativeRoutes,
    owner: i64,
) -> Option<HubResourceItem> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("page".to_owned(), Value::from(1));
    payload.insert("page_size".to_owned(), Value::from(1));
    payload.insert("query".to_owned(), Value::String(String::new()));
    payload.insert("category".to_owned(), Value::String("all".into()));
    payload.insert("sort".to_owned(), Value::String("updated_desc".into()));
    let raw = routes.query("knowledge.catalog", payload).await.ok()?;
    let obj = raw.as_object()?;
    let total_docs = raw
        .pointer("/totals/documents")
        .and_then(Value::as_u64)
        .or_else(|| {
            raw.pointer("/pagination/total_items")
                .and_then(Value::as_u64)
        })
        .or_else(|| obj.get("total").and_then(Value::as_u64))
        .or_else(|| {
            obj.get("documents")
                .and_then(Value::as_array)
                .map(|a| a.len() as u64)
        })
        .unwrap_or(0);
    Some(HubResourceItem {
        id: "knowledge:tofu-library".into(),
        category: HubCategory::Knowledge,
        subtype: "knowledge_base".into(),
        name: "Tofu Knowledge Base".into(),
        provider: Some("Tofu Knowledge Studio".into()),
        status: if total_docs > 0 {
            HubHealthStatus::Online
        } else {
            HubHealthStatus::Ready
        },
        summary: if total_docs > 0 {
            format!("{total_docs} indexed document(s) · Full-text & semantic retrieval ready")
        } else {
            "Local document & paper knowledge library · Upload PDF/Markdown/Office docs for RAG"
                .into()
        },
        location: Some("Tofu Home".into()),
        endpoint: None,
        mount_path: None,
        access_mode: Some(HubAccessMode::ReadWrite),
        linked_subscription: None,
        metrics: vec![HubMetric::text("Documents", total_docs.to_string())
            .with_tone(if total_docs > 0 { "success" } else { "muted" })],
        tags: vec!["knowledge".into(), "rag".into(), "papers".into()],
        notes: None,
        source: HubSourceKind::Knowledge,
        managed: false,
        enabled: true,
        has_secret: false,
        version: None,
        last_probe: None,
        action: Some(HubActionHint {
            kind: "ask_chat".into(),
            target: Some("Knowledge Base".into()),
        }),
        supply_tier: None,
        free_quota: Some(true),
        meta: Some(json!({ "document_count": total_docs })),
    })
}

/// Project configured messaging & collaboration channels (`channels.v1`) into `network`.
pub(super) async fn collect_channel_items(
    routes: &NativeRoutes,
    owner: i64,
) -> Vec<HubResourceItem> {
    const CHANNELS: &[(&str, &str, &str)] = &[
        ("wechat", "WeChat (微信)", "WeChat Bridge"),
        ("wecom", "WeCom (企业微信)", "WeCom Bot"),
        ("qq", "QQ Bot (QQ 机器人)", "QQ Bridge"),
        ("github", "GitHub Channel", "GitHub Webhook / Issues"),
    ];
    let mut items = Vec::new();
    for &(ch, label, provider) in CHANNELS {
        let key = format!("u{owner}/account/{ch}");
        let Ok(row) = routes
            .query(
                "record.get",
                serde_json::from_value::<Map<String, Value>>(json!({
                    "namespace": "channels.v1",
                    "key": key,
                    "user_id": owner,
                }))
                .unwrap_or_default(),
            )
            .await
        else {
            continue;
        };
        if row.is_null() {
            continue;
        }
        let val = &row["value"];
        let enabled = val.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let state = val
            .get("state")
            .or_else(|| val.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("configured");
        let status = if !enabled {
            HubHealthStatus::Offline
        } else if matches!(
            state,
            "connected" | "running" | "online" | "active" | "ready"
        ) {
            HubHealthStatus::Online
        } else if matches!(state, "error" | "expired" | "login_required") {
            HubHealthStatus::Attention
        } else {
            HubHealthStatus::Ready
        };
        let acct = val
            .get("accountName")
            .or_else(|| val.get("nickname"))
            .or_else(|| val.get("botName"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        items.push(HubResourceItem {
            id: format!("channel:{ch}"),
            category: HubCategory::Network,
            subtype: format!("channel_{ch}"),
            name: label.into(),
            provider: Some(acct.unwrap_or(provider).to_owned()),
            status,
            summary: format!("Messaging channel · {state}"),
            location: Some("Channels Router".into()),
            endpoint: None,
            mount_path: None,
            access_mode: None,
            linked_subscription: None,
            metrics: vec![HubMetric::text("State", state)],
            tags: vec!["channel".into(), ch.into()],
            notes: None,
            source: HubSourceKind::Channels,
            managed: false,
            enabled,
            has_secret: true,
            version: None,
            last_probe: None,
            action: Some(HubActionHint {
                kind: "open_settings_tab".into(),
                target: Some("channels".into()),
            }),
            supply_tier: None,
            free_quota: None,
            meta: Some(json!({ "channel": ch, "state": state })),
        });
    }
    items
}
