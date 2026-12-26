//! Shared turn/workspace admission primitives consumed by `conversations_ext`
//! (`turn_submit`, `turn_attempt`, `plan_execute`, `turn_references`,
//! `live_guidance`) and `conversations` (`supervision`, `chat_control`).
//!
//! Single authority for:
//! - Tenant admission (`scoped_tenant`, `attended_tenant`, `AdmissionError`)
//! - Protected-conversation and coordinator-workspace fences
//! - Deterministic managed-workspace creation and external-path canonicalization

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_contracts::conversation_dispatch::{meaningful, protected};
use tofu_conversation_sync::workspace::{
    resolve_workspace_config, verify_workspace_binding, workspace_path, WORKSPACE_CONFIG_KEY,
};

use crate::auth::AuthContext;
use crate::routes::{
    resolve_realpath_lexical, sha256_hex, v4_bad_request, v4_forbidden, v4_problem_with_code,
    NativeRoutes,
};
use crate::BoxBody;

const WORKSPACE_CACHE_CAP: usize = crate::routes::project_workspace::GITIGNORE_REGISTRY_MAX_BASES;

#[derive(Debug, PartialEq, Eq)]
pub(in crate::routes) enum AdmissionError {
    BadRequest(&'static str),
    TenantMismatch,
    Unavailable,
}

impl AdmissionError {
    pub(in crate::routes) fn response(
        self,
        method: &Method,
        path: &str,
        request_id: &str,
    ) -> Response<BoxBody> {
        match self {
            Self::BadRequest(message) => v4_bad_request(method, message, path, request_id),
            Self::TenantMismatch => v4_forbidden(
                method,
                "Conversation tenant differs from the storage scope",
                path,
                request_id,
            ),
            Self::Unavailable => v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Conversation execution scope is unavailable",
                path,
                request_id,
            ),
        }
    }
}

pub(in crate::routes) fn scoped_tenant(
    routes: &NativeRoutes,
    principal: &AuthContext,
) -> Result<String, AdmissionError> {
    let authority_tenant = routes.store.bound_tenant_id().map(|id| id.to_string());
    let principal_tenant =
        crate::licensing::crypto::normalize_tenant(principal.tenant_id.as_deref());
    if authority_tenant
        .as_deref()
        .zip(principal_tenant)
        .is_some_and(|(authority, authenticated)| authority != authenticated)
    {
        return Err(AdmissionError::TenantMismatch);
    }
    // TODO(enterprise): personal single-user TofuDB has `principal.tenant_id == None`
    // (or blank) and falls back to the bound storage partition for
    // `_conversationExecutionIdentity` / `_turnPrincipalTenantId`; require explicit
    // principal tenants once multi-tenant deployments share one storage authority.
    principal_tenant
        .map(str::to_owned)
        .or(authority_tenant)
        .ok_or(AdmissionError::Unavailable)
}

/// The SQLite transport binds the owner and cannot assert a tenant.
pub(in crate::routes) fn attended_tenant(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
) -> Result<Option<String>, AdmissionError> {
    if let Some(bound_owner) = routes.store.bound_sqlite_owner() {
        let principal_tenant =
            crate::licensing::crypto::normalize_tenant(principal.tenant_id.as_deref());
        if u64::try_from(owner).ok() != Some(bound_owner) || principal_tenant.is_some() {
            return Err(AdmissionError::TenantMismatch);
        }
        return Ok(None);
    }
    scoped_tenant(routes, principal).map(Some)
}

/// Project Coordinators stay confined to their single bound root. The Global
/// Router's router-home binding is a home/mailbox identity, not a project
/// scope; it may carry extra project/read-only roots without becoming an
/// attended project coordinator.
pub(in crate::routes) fn coordinator_workspace_matches_for_role(
    settings: &Map<String, Value>,
    project: &str,
    stored: bool,
    allow_extra_roots: bool,
) -> bool {
    let mut other = settings.clone();
    let selected = other.remove("projectPath");
    let roots = other.remove("projectPaths");
    let read_only = other.remove("readOnlyPaths");
    if stored {
        other.remove("_coordinatorProvision");
    }
    !protected("", &other)
        && selected
            .as_ref()
            .filter(|value| meaningful(value))
            .is_none_or(|path| path == project)
        && (allow_extra_roots
            || roots
                .as_ref()
                .filter(|value| meaningful(value))
                .is_none_or(|roots| roots == &json!([project])))
        && (allow_extra_roots
            || read_only
                .as_ref()
                .is_none_or(|roots| roots.is_null() || roots.as_array().is_some_and(Vec::is_empty)))
}

pub(in crate::routes) fn protected_except_plan(
    conversation: &str,
    settings: &Map<String, Value>,
) -> bool {
    if !settings.contains_key("planMode") {
        return protected(conversation, settings);
    }
    let mut other = settings.clone();
    other.remove("planMode");
    protected(conversation, &other)
}

pub(in crate::routes) fn without_project_roots(
    settings: &Map<String, Value>,
) -> Map<String, Value> {
    let mut other = settings.clone();
    other.remove("projectPath");
    other.remove("projectPaths");
    other.remove("readOnlyPaths");
    other
}

pub(in crate::routes) fn coordinator_session_role(
    routes: &NativeRoutes,
    owner: i64,
    scope: &Value,
) -> &'static str {
    let project = scope["projectPath"].as_str().unwrap_or("");
    let router_home =
        resolve_realpath_lexical(&routes.data_dir().join("router").join(owner.to_string()))
            .to_string_lossy()
            .into_owned();
    let watchdog_home = resolve_realpath_lexical(
        &routes
            .data_dir()
            .join("router")
            .join(owner.to_string())
            .join(".tofu-watchdog"),
    )
    .to_string_lossy()
    .into_owned();
    if project == router_home {
        "global_router_l0"
    } else if project == watchdog_home {
        "watchdog"
    } else {
        "attended_project_coordinator"
    }
}

pub(in crate::routes) struct CanonicalDataDirEntry {
    canonical: PathBuf,
    last_used_seq: AtomicU64,
}

#[derive(Default)]
pub(in crate::routes) struct CanonicalDataDirCache {
    next_seq: AtomicU64,
    pub(in crate::routes) entries: RwLock<HashMap<PathBuf, CanonicalDataDirEntry>>,
}

impl CanonicalDataDirCache {
    pub(in crate::routes) fn get_or_insert(&self, data_dir: &Path) -> Option<PathBuf> {
        if let Some(hit) = self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(data_dir)
        {
            hit.last_used_seq.store(
                self.next_seq.fetch_add(1, Ordering::Relaxed),
                Ordering::Relaxed,
            );
            return Some(hit.canonical.clone());
        }
        let canonical = data_dir.canonicalize().ok()?;
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(data_dir) {
            while guard.len() >= WORKSPACE_CACHE_CAP {
                let Some(evict_key) = guard
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used_seq.load(Ordering::Relaxed))
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                guard.remove(&evict_key);
            }
        }
        guard.insert(
            data_dir.to_path_buf(),
            CanonicalDataDirEntry {
                canonical: canonical.clone(),
                last_used_seq: AtomicU64::new(seq),
            },
        );
        Some(canonical)
    }
}

pub(in crate::routes) fn canonical_data_dir(data_dir: &Path) -> Option<PathBuf> {
    static CACHE: OnceLock<CanonicalDataDirCache> = OnceLock::new();
    CACHE
        .get_or_init(CanonicalDataDirCache::default)
        .get_or_insert(data_dir)
}

pub(in crate::routes) fn workspace_runtime_root(root: &Path, tenant: Option<&str>) -> PathBuf {
    root.join("conversation-tenants")
        .join(sha256_hex(tenant.unwrap_or_default().as_bytes()))
}

fn ensure_managed_directory(root: &Path, directory: &Path) -> std::io::Result<()> {
    let relative = directory
        .strip_prefix(root)
        .map_err(std::io::Error::other)?;
    let mut current = root.to_path_buf();
    for part in relative.components() {
        let Component::Normal(part) = part else {
            return Err(std::io::Error::other("Invalid workspace path"));
        };
        current.push(part);
        match std::fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if !std::fs::symlink_metadata(&current)?.is_dir() {
                    return Err(std::io::Error::other("Invalid workspace directory"));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Canonicalize an existing owner-selected workspace and its roots, rejecting
/// any path whose canonical target lands inside `data_dir_root` unless it
/// matches this conversation's own deterministic managed workspace or a
/// server-verified bound coordinator home.
fn canonicalize_project_workspace(
    config: &mut Map<String, Value>,
    data_dir_root: &Path,
    expected_managed: &Path,
    allowed_bound_coordinator_root: Option<&Path>,
) -> Result<(), AdmissionError> {
    let canonical_directory = |raw: &str| -> Result<PathBuf, AdmissionError> {
        let path = Path::new(raw);
        if !path.is_absolute() {
            return Err(AdmissionError::BadRequest(
                "Workspace paths must be absolute",
            ));
        }
        let canonical = path
            .canonicalize()
            .map_err(|_| AdmissionError::BadRequest("Workspace path is not available"))?;
        if !canonical.is_dir() {
            return Err(AdmissionError::BadRequest(
                "Workspace path is not a directory",
            ));
        }
        if canonical.starts_with(data_dir_root)
            && canonical != expected_managed
            && allowed_bound_coordinator_root != Some(canonical.as_path())
        {
            return Err(AdmissionError::BadRequest(
                "Workspace path cannot reside inside the server data directory",
            ));
        }
        Ok(canonical)
    };
    let Some(primary) = config.get("projectPath").and_then(Value::as_str) else {
        return Err(AdmissionError::Unavailable);
    };
    let primary = canonical_directory(primary)?;
    config.insert(
        "projectPath".into(),
        Value::String(primary.to_string_lossy().into_owned()),
    );
    for key in ["projectPaths", "readOnlyPaths"] {
        let Some(values) = config.get(key).and_then(Value::as_array).cloned() else {
            continue;
        };
        let mut canonical_roots = Vec::with_capacity(values.len());
        for value in values {
            let Some(raw) = value.as_str() else {
                return Err(AdmissionError::BadRequest(
                    "Workspace roots must be path strings",
                ));
            };
            canonical_roots.push(Value::String(
                canonical_directory(raw)?.to_string_lossy().into_owned(),
            ));
        }
        config.insert(key.into(), Value::Array(canonical_roots));
    }
    Ok(())
}

/// Resolve and validate workspace roots for a conversation turn or autopilot
/// continuation.
///
/// Branches strictly on the server-computed `_conversationWorkspace` marker
/// verified via [`verify_workspace_binding`]. Never creates directories for
/// caller-supplied paths and rejects any caller path whose canonical location
/// escapes into `data_dir` (other than this conversation's own deterministic
/// managed workspace or a server-verified bound coordinator home).
pub(in crate::routes) fn resolve_and_finalize_workspace(
    data_dir: &Path,
    tenant: Option<&str>,
    owner: i64,
    conversation_id: &str,
    base_config: &Map<String, Value>,
    allowed_bound_coordinator_root: Option<&Path>,
) -> Result<Map<String, Value>, AdmissionError> {
    let root = canonical_data_dir(data_dir).ok_or(AdmissionError::Unavailable)?;
    let tenant_root = workspace_runtime_root(&root, tenant);
    let tenant_root_str = tenant_root.to_string_lossy();
    let expected_managed_str = workspace_path(&tenant_root_str, conversation_id, owner)
        .map_err(|_| AdmissionError::Unavailable)?;
    let expected_managed = PathBuf::from(&expected_managed_str);

    // Strip any stray `_conversationWorkspace` before resolving so only
    // `resolve_workspace_config` can author the managed-workspace marker.
    let mut clean_input = base_config.clone();
    clean_input.remove(WORKSPACE_CONFIG_KEY);

    let resolved = resolve_workspace_config(
        &clean_input,
        conversation_id,
        Some(owner),
        &tenant_root_str,
        true,
    )
    .map_err(|(_, msg)| {
        if msg.contains("projectPath") {
            AdmissionError::BadRequest("projectPath must be a string")
        } else if msg.contains("Read-only roots") {
            AdmissionError::BadRequest("Read-only roots require an explicit workspace selection")
        } else {
            AdmissionError::BadRequest("Workspace root lists must contain nonempty paths")
        }
    })?;
    let Some(mut config) = resolved["config"].as_object().cloned() else {
        return Err(AdmissionError::Unavailable);
    };

    if config.contains_key(WORKSPACE_CONFIG_KEY) {
        let verified_path =
            verify_workspace_binding(&config, &tenant_root_str, conversation_id, owner, false)
                .map_err(|_| AdmissionError::BadRequest("Invalid managed workspace binding"))?;
        if ensure_managed_directory(&root, Path::new(&verified_path)).is_err() {
            return Err(AdmissionError::Unavailable);
        }
    } else {
        let bound_canon = allowed_bound_coordinator_root.and_then(|p| p.canonicalize().ok());
        canonicalize_project_workspace(
            &mut config,
            &root,
            &expected_managed,
            bound_canon.as_deref(),
        )?;
        if let Some(workspace) = config.get("projectPath").cloned() {
            config.insert("workspace".into(), workspace);
        }
    }
    Ok(config)
}
