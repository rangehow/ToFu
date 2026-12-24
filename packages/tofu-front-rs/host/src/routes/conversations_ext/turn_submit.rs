//! Admit ordinary human text through atomic Turn birth and worker dispatch.

use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use tofu_contracts::document_attachments::submitted_document_ids;
use tofu_contracts::image_attachments::submitted_image_ids;
use tofu_contracts::video_attachments::submitted_video_ids;
use tofu_conversation_sync::command_policy::{
    plan_create_turn_phase2, validate_create_turn_input,
    ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY,
};
use tofu_conversation_sync::execution_identity::{
    capture_execution_identity, external_runtime_action_for, validate_restore_execution_identity,
    CapabilityIssuance, IdentityContract,
};
use tofu_conversation_sync::workspace::resolve_workspace_config;

use super::turn_references::owned_references;
use super::*;
use crate::routes::{
    read_json_file_bounded, sha256_hex, v4_json_response, v4_problem_with_code, RouteStorageError,
};
use tofu_oauth::antigravity;

/// A validated external-runtime Turn selection admitted by turn submit.
#[derive(Clone, Debug)]
pub(super) struct ExternalTurnSelection {
    pub(super) action: &'static str,
    pub(super) selection: Value,
    pub(super) account: Option<String>,
    pub(super) resolved_wire_model: Option<String>,
}

/// Reuses the existing route-level evict-only retention cap (`128`,
/// matching `PROJECTED_ROUTING_CACHE_CAP` in `model_routing.rs`).
const TURN_SUBMIT_CACHE_CAP: usize = crate::routes::project_workspace::GITIGNORE_REGISTRY_MAX_BASES;

struct CanonicalDataDirEntry {
    canonical: PathBuf,
    last_used_seq: AtomicU64,
}

#[derive(Default)]
struct CanonicalDataDirCache {
    next_seq: AtomicU64,
    entries: RwLock<HashMap<PathBuf, CanonicalDataDirEntry>>,
}

impl CanonicalDataDirCache {
    fn get_or_insert(&self, data_dir: &Path) -> Option<PathBuf> {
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
            while guard.len() >= TURN_SUBMIT_CACHE_CAP {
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

fn canonical_data_dir(data_dir: &Path) -> Option<PathBuf> {
    static CACHE: OnceLock<CanonicalDataDirCache> = OnceLock::new();
    CACHE
        .get_or_init(CanonicalDataDirCache::default)
        .get_or_insert(data_dir)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DefaultsFileStamp {
    path: PathBuf,
    #[cfg(unix)]
    meta: Option<(u64, u64, u64, i64, i64)>,
    #[cfg(not(unix))]
    meta: Option<(u64, Option<std::time::SystemTime>)>,
}

fn defaults_file_stamp(path: &Path) -> DefaultsFileStamp {
    #[cfg(unix)]
    let meta = {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
    };
    #[cfg(not(unix))]
    let meta = std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| (m.len(), m.modified().ok()));
    DefaultsFileStamp {
        path: path.to_path_buf(),
        meta,
    }
}

fn cached_model_defaults(
    stamp: &DefaultsFileStamp,
) -> Arc<tofu_model_routing::model_defaults::ModelDefaultsTable> {
    type DefaultsSlot = Option<(
        DefaultsFileStamp,
        Arc<tofu_model_routing::model_defaults::ModelDefaultsTable>,
    )>;
    static CACHE: OnceLock<Mutex<DefaultsSlot>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_stamp, table)) = guard.as_ref() {
            if cached_stamp == stamp {
                return Arc::clone(table);
            }
        }
    }
    let loaded = Arc::new(
        read_json_file_bounded(&stamp.path)
            .ok()
            .and_then(|text| {
                tofu_model_routing::model_defaults::ModelDefaultsTable::parse(&text).ok()
            })
            .unwrap_or_default(),
    );
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((stamp.clone(), Arc::clone(&loaded)));
    loaded
}

struct CachedCompiledAuthority {
    revision: i64,
    defaults_stamp: DefaultsFileStamp,
    doc: Map<String, Value>,
    authority: Arc<tofu_model_routing::selection::CompiledAuthority>,
    last_used_seq: u64,
}

#[derive(Default)]
struct CompiledAuthorityCache {
    next_seq: u64,
    entries: HashMap<(String, i64), CachedCompiledAuthority>,
}

impl CompiledAuthorityCache {
    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn get_hit(
        &mut self,
        key: &(String, i64),
        revision: i64,
        stamp: &DefaultsFileStamp,
        doc_map: &Map<String, Value>,
    ) -> Option<Arc<tofu_model_routing::selection::CompiledAuthority>> {
        let next_seq = self.next_seq.wrapping_add(1);
        let entry = self.entries.get_mut(key)?;
        if entry.revision == revision && entry.defaults_stamp == *stamp && entry.doc == *doc_map {
            self.next_seq = next_seq;
            entry.last_used_seq = next_seq;
            Some(Arc::clone(&entry.authority))
        } else {
            None
        }
    }

    fn insert(
        &mut self,
        key: (String, i64),
        revision: i64,
        defaults_stamp: DefaultsFileStamp,
        doc: Map<String, Value>,
        authority: Arc<tofu_model_routing::selection::CompiledAuthority>,
    ) {
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= TURN_SUBMIT_CACHE_CAP {
                let Some(evict_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used_seq)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&evict_key);
            }
        }
        let last_used_seq = self.alloc_seq();
        self.entries.insert(
            key,
            CachedCompiledAuthority {
                revision,
                defaults_stamp,
                doc,
                authority,
                last_used_seq,
            },
        );
    }
}

fn compiled_routing_authority(
    routes: &NativeRoutes,
    tenant_id: &str,
    owner: i64,
    revision: i64,
    doc_map: &Map<String, Value>,
) -> Option<Arc<tofu_model_routing::selection::CompiledAuthority>> {
    static CACHE: OnceLock<Mutex<CompiledAuthorityCache>> = OnceLock::new();
    let defaults_path = routes
        .project_root()
        .join("lib/model_info/model_inference_defaults.json");
    let stamp = defaults_file_stamp(&defaults_path);
    let key = (tenant_id.trim().to_owned(), owner);
    let cache = CACHE.get_or_init(|| Mutex::new(CompiledAuthorityCache::default()));
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = guard.get_hit(&key, revision, &stamp, doc_map) {
            return Some(hit);
        }
    }
    let defaults = cached_model_defaults(&stamp);
    let raw_doc = Value::Object(doc_map.clone());
    let authority = Arc::new(
        tofu_model_routing::selection::CompiledAuthority::build(&raw_doc, false, &defaults, &[])
            .ok()?,
    );
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(
        key,
        revision,
        stamp,
        doc_map.clone(),
        Arc::clone(&authority),
    );
    Some(authority)
}

fn identity_contract() -> &'static IdentityContract {
    static CONTRACT: OnceLock<IdentityContract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let source =
            include_str!("../../../../../../contracts/conversation_execution_identity_v1.json");
        IdentityContract::from_value(
            &serde_json::from_str(source).expect("execution identity JSON"),
        )
        .expect("execution identity contract")
    })
}

use crate::routes::projects::{coordinator_turn_scope, project_error_response};
pub(super) use tofu_contracts::conversation_dispatch::{meaningful, protected};
use tofu_contracts::coordinator_report::ATTEMPT_SCOPE as COORDINATOR_REPORT_SCOPE;

/// Project Coordinators stay confined to their single bound root. The Global
/// Router's router-home binding is a home/mailbox identity, not a project
/// scope; it may carry extra project/read-only roots without becoming an
/// attended project coordinator.
pub(super) fn coordinator_workspace_matches_for_role(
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

pub(super) fn protected_except_plan(conversation: &str, settings: &Map<String, Value>) -> bool {
    if !settings.contains_key("planMode") {
        return protected(conversation, settings);
    }
    let mut other = settings.clone();
    other.remove("planMode");
    protected(conversation, &other)
}

pub(super) fn without_project_roots(settings: &Map<String, Value>) -> Map<String, Value> {
    let mut other = settings.clone();
    other.remove("projectPath");
    other.remove("projectPaths");
    other.remove("readOnlyPaths");
    other
}

fn has_project_roots(settings: &Map<String, Value>) -> bool {
    ["projectPath", "projectPaths", "readOnlyPaths"]
        .iter()
        .any(|key| settings.get(*key).is_some_and(meaningful))
}

pub(super) fn coordinator_session_role(
    routes: &NativeRoutes,
    owner: i64,
    scope: &Value,
) -> &'static str {
    let project = scope["projectPath"].as_str().unwrap_or("");
    let router_home = crate::routes::resolve_realpath_lexical(
        &routes.data_dir().join("router").join(owner.to_string()),
    )
    .to_string_lossy()
    .into_owned();
    let watchdog_home = crate::routes::resolve_realpath_lexical(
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

/// An ordinary attended chat may select the owner's project roots (with or
/// without Plan Mode) without becoming that project's Coordinator or Worker.
/// A specialized role, flow, autopilot or managed mode keeps the
/// declared-owner fence: only the bound Coordinator may execute it.
pub(super) fn ordinary_project_chat(
    conversation_id: &str,
    sources: &[Option<&Map<String, Value>>],
) -> bool {
    let mut has_roots = false;
    for settings in sources.iter().flatten() {
        if has_project_roots(settings) {
            has_roots = true;
        }
        if protected_except_plan(conversation_id, &without_project_roots(settings)) {
            return false;
        }
    }
    has_roots
}

/// Canonicalize an existing owner-selected workspace and its roots. Managed
/// conversation workspaces stay under the server data directory and are
/// created separately; a project path is never created by admission.
fn canonicalize_project_workspace(config: &mut Map<String, Value>) -> Result<(), AdmissionError> {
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

struct TextInput<'a> {
    text: &'a str,
    quotes: Option<&'a Value>,
    references: Option<&'a Value>,
    attachments: Option<&'a Value>,
    images: Option<&'a Value>,
    videos: Option<&'a Value>,
    folder_id: Option<&'a Value>,
    origin: Option<&'a Value>,
    context_snapshot: Option<Value>,
    turn_intent: Option<&'a Value>,
    answers_question_id: Option<&'a str>,
}

fn normalize_submitted_context(input: &Map<String, Value>) -> Option<Value> {
    if let Some(current) = input.get("contextSnapshot").and_then(Value::as_object) {
        if let Some(snapshot) = current.get("snapshot").and_then(Value::as_object) {
            if !snapshot.is_empty() {
                let block_id = current
                    .get("blockId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .unwrap_or("turn-context");
                return Some(json!({
                    "blockId": block_id,
                    "snapshot": Value::Object(snapshot.clone()),
                }));
            }
        }
    }
    if let Some(legacy) = input
        .get("ctx")
        .or_else(|| input.get("_ctx"))
        .and_then(Value::as_object)
    {
        if !legacy.is_empty() {
            return Some(json!({
                "blockId": "turn-context",
                "snapshot": Value::Object(legacy.clone()),
            }));
        }
    }
    None
}

fn text_input(parsed: &Map<String, Value>) -> Option<TextInput<'_>> {
    let input = parsed.get("inputTurn").filter(|input| !input.is_null());
    let message = parsed.get("message").filter(|message| !message.is_null());
    let top_intent = parsed.get("turnIntent").filter(|intent| !intent.is_null());
    let top_answers_qid = parsed
        .get("answersQuestionId")
        .or_else(|| parsed.get("guidanceId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (input, content_key) = match (input, message) {
        (Some(input), None) => (input, "content"),
        (None, Some(message)) => (message, "text"),
        (None, None) if top_intent.is_some() => {
            return Some(TextInput {
                text: "",
                quotes: None,
                references: None,
                attachments: None,
                images: None,
                videos: None,
                folder_id: None,
                origin: None,
                context_snapshot: None,
                turn_intent: top_intent,
                answers_question_id: top_answers_qid,
            });
        }
        _ => return None,
    };
    if let Some(text) = input.as_str() {
        Some(TextInput {
            text,
            quotes: None,
            references: None,
            attachments: None,
            images: None,
            videos: None,
            folder_id: None,
            origin: None,
            context_snapshot: None,
            turn_intent: top_intent,
            answers_question_id: top_answers_qid,
        })
    } else {
        let input = input.as_object()?;
        if input.iter().any(|(key, value)| match key.as_str() {
            "content" | "text" | "timestamp" | "createdAt" | "_msgId" | "replyQuotes"
            | "convRefs" | "attachments" | "videos" => false,
            "answersQuestionId" | "guidanceId" => !value.is_null() && !value.is_string(),
            "ctx" | "_ctx" | "contextSnapshot" => !value.is_null() && !value.is_object(),
            "origin" | "turnIntent" => !value.is_null() && !value.is_object(),
            "role" => value != "user",
            "type" => value != "text" && value != "message",
            // The composer stamps the selected sidebar folder on the message;
            // persistence reads the resolved settings, so this is bounded
            // presentation metadata rather than a second workspace authority.
            "folderId" => match value {
                Value::Null => false,
                Value::String(id) => id.is_empty() || id.chars().count() > 256,
                _ => true,
            },
            "images" => {
                meaningful(value)
                    && value.as_array().is_none_or(|entries| {
                        entries
                            .iter()
                            .any(|entry| entry["kind"] != "image" || entry.get("base64").is_some())
                    })
            }
            "pdfTexts" => meaningful(value),
            _ => true,
        }) {
            return None;
        }
        let nested_intent = input.get("turnIntent").filter(|v| !v.is_null());
        let resolved_intent = top_intent.or(nested_intent);
        let nested_answers_qid = input
            .get("answersQuestionId")
            .or_else(|| input.get("guidanceId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let resolved_answers_qid = top_answers_qid.or(nested_answers_qid);
        let text = match input.get(content_key).and_then(Value::as_str) {
            Some(s) => s,
            None if resolved_intent.is_some() => "",
            None => return None,
        };
        Some(TextInput {
            text,
            quotes: input.get("replyQuotes").filter(|quotes| !quotes.is_null()),
            references: input.get("convRefs").filter(|refs| !refs.is_null()),
            attachments: input.get("attachments"),
            images: input.get("images"),
            videos: input.get("videos"),
            folder_id: input.get("folderId").filter(|folder| !folder.is_null()),
            origin: input.get("origin").filter(|origin| origin.is_object()),
            context_snapshot: normalize_submitted_context(input),
            turn_intent: resolved_intent,
            answers_question_id: resolved_answers_qid,
        })
    }
}

fn normalize_turn_origin(
    top_origin: Option<&Value>,
    input_origin: Option<&Value>,
    config_origin: Option<&Value>,
) -> Option<Value> {
    let source = top_origin
        .or(input_origin)
        .or(config_origin)
        .and_then(Value::as_object)?;
    let mut out = Map::new();
    if let Some(initiator) = source
        .get("initiator")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 64)
    {
        out.insert("initiator".into(), Value::String(initiator.to_owned()));
    }
    if let Some(channel) = source.get("channel").and_then(Value::as_object) {
        let mut ch = Map::new();
        for key in ["channel", "thread", "title"] {
            if let Some(val) = channel
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().count() <= 512)
            {
                ch.insert(key.into(), Value::String(val.to_owned()));
            }
        }
        if let Some(event_ids) = channel.get("eventIds").and_then(Value::as_array) {
            let clean_ids: Vec<Value> = event_ids
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().count() <= 256)
                .map(|s| Value::String(s.to_owned()))
                .collect();
            if !clean_ids.is_empty() {
                ch.insert("eventIds".into(), Value::Array(clean_ids));
            }
        }
        if !ch.is_empty() {
            out.entry("initiator".to_owned())
                .or_insert_with(|| Value::String("human".to_owned()));
            out.insert("channel".into(), Value::Object(ch));
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

pub(super) fn valid_reply_quotes(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|quotes| quotes.iter().all(Value::is_string))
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

pub(super) enum AdmissionError {
    BadRequest(&'static str),
    TenantMismatch,
    Unavailable,
}

impl AdmissionError {
    pub(super) fn response(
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

pub(super) fn scoped_tenant(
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
pub(super) fn attended_tenant(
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

fn workspace_runtime_root(root: &Path, tenant: Option<&str>) -> PathBuf {
    root.join("conversation-tenants")
        .join(sha256_hex(tenant.unwrap_or_default().as_bytes()))
}

#[cfg(unix)]
pub(crate) fn verify_managed_owner_workspace(
    routes: &NativeRoutes,
    principal: &AuthContext,
    config: &Map<String, Value>,
    owner: u64,
    conversation: &str,
) -> Option<PathBuf> {
    let owner = i64::try_from(owner).ok()?;
    let tenant = attended_tenant(routes, principal, owner).ok()?;
    verify_managed_owner_workspace_with_tenant(
        routes,
        tenant.as_deref(),
        config,
        owner,
        conversation,
    )
}

#[cfg(unix)]
pub(crate) fn verify_managed_owner_workspace_for_owner(
    routes: &NativeRoutes,
    config: &Map<String, Value>,
    owner: u64,
    conversation: &str,
) -> Option<PathBuf> {
    let owner_i64 = i64::try_from(owner).ok()?;
    let tenant = if let Some(bound_owner) = routes.store.bound_sqlite_owner() {
        if owner != bound_owner {
            return None;
        }
        None
    } else {
        routes.store.bound_tenant_id().map(|id| id.to_string())
    };
    verify_managed_owner_workspace_with_tenant(
        routes,
        tenant.as_deref(),
        config,
        owner_i64,
        conversation,
    )
}

#[cfg(unix)]
fn verify_managed_owner_workspace_with_tenant(
    routes: &NativeRoutes,
    tenant: Option<&str>,
    config: &Map<String, Value>,
    owner: i64,
    conversation: &str,
) -> Option<PathBuf> {
    let identity = validate_restore_execution_identity(identity_contract(), config, owner).ok()?;
    if identity["kind"] != "user" {
        return None;
    }
    let tenant = crate::licensing::crypto::normalize_tenant(tenant);
    let resolved_tenant = match tenant {
        Some(t) => Some(t.to_owned()),
        None if routes.store.bound_sqlite_owner().is_some() => None,
        None => identity["tenant_id"].as_str().map(str::to_owned),
    };
    if identity["tenant_id"] != json!(resolved_tenant) {
        return None;
    }
    let root = canonical_data_dir(&routes.data_dir())?;
    let tenant_root = workspace_runtime_root(&root, resolved_tenant.as_deref());
    tofu_conversation_sync::workspace::verify_workspace_binding(
        config,
        tenant_root.to_str()?,
        conversation,
        owner,
        false,
    )
    .ok()
    .map(PathBuf::from)
}

pub(super) fn is_supported_external_runtime_selection(selection: &Value) -> bool {
    selection == &json!({"runtime":"acp","subscription":"antigravity"})
        || selection == &json!({"runtime":"opencode_acp","subscription":"opencode"})
}

/// Resolve explicit `externalRuntime` without bleeding stale stored
/// `externalRuntime` when the caller explicitly cleared it or switched to a
/// native model, `modelRef`, or non-CLI provider, while still honoring
/// `raw_settings` on brand-new conversations.
pub(super) fn resolve_explicit_external_runtime(
    config: &Map<String, Value>,
    raw_settings: Option<&Map<String, Value>>,
    stored_settings: Option<&Map<String, Value>>,
) -> Option<Value> {
    let caller_explicitly_cleared_or_switched = config.contains_key("externalRuntime")
        || config.get("modelRef").is_some_and(meaningful)
        || config.get("preferredProviderId").is_some_and(meaningful)
        || config.get("model").is_some_and(|m| {
            meaningful(m)
                && stored_settings
                    .and_then(|s| s.get("model"))
                    .is_some_and(|stored_m| stored_m != m)
        });
    if config.contains_key("externalRuntime") {
        config
            .get("externalRuntime")
            .filter(|value| !value.is_null())
            .cloned()
    } else if caller_explicitly_cleared_or_switched {
        None
    } else {
        raw_settings
            .and_then(|settings| settings.get("externalRuntime"))
            .or_else(|| stored_settings.and_then(|settings| settings.get("externalRuntime")))
            .filter(|value| !value.is_null())
            .cloned()
    }
}

/// Context describing whether an opportunistic (non-explicit) `local_cli` route
/// is compatible with the incoming Turn or Attempt.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LocalCliAutoPolicy {
    pub(super) plan_mode: bool,
    pub(super) has_media: bool,
    pub(super) has_images: bool,
    pub(super) has_videos: bool,
    /// True when the Turn carries videos or non-image file attachments that
    /// even image-capable external CLI drivers (e.g. `codex_app_server`) cannot
    /// accept natively.
    pub(super) has_non_image_media: bool,
    /// True when `turn_attempt` is executing a mid-turn checkpoint resume
    /// (`continue` / `checkpoint_resume` on a produced Turn or non-empty anchor)
    /// or `answer_guidance` that external CLI runtimes cannot satisfy.
    pub(super) mid_turn_resume: bool,
}

/// Subscriptions backed by first-class native direct OAuth HTTP in ToFu
/// (`oauth_codex`, `oauth_claude`) must never silently hijack auto-provider
/// chat turns into an external CLI subprocess; only CLI-only subscriptions
/// without direct OAuth (e.g. `antigravity`, `opencode`) participate in
/// auto-routing to `local_cli:*`.
pub(super) fn local_cli_subscription_has_native_oauth(subscription: &str) -> bool {
    matches!(subscription.trim(), "codex" | "claude")
}

/// Whether an external CLI driver natively supports the Turn's media attachments.
/// `codex_app_server` accepts verified local image inputs (`localImage` items in
/// `turn/start`); videos and non-image document attachments still require a
/// native HTTP route.
pub(super) fn local_cli_driver_supports_media(
    driver: &str,
    has_images: bool,
    has_non_image_media: bool,
) -> bool {
    if !has_images && !has_non_image_media {
        return true;
    }
    driver == "codex_app_server" && has_images && !has_non_image_media
}

/// Resolved external CLI runtime pair plus provenance needed by `turn_submit`
/// and `turn_attempt` to avoid letting auto-selected `local_cli` override a
/// configured native model into an unsupported external-runtime refusal.
#[derive(Clone, Debug)]
pub(super) struct ResolvedLocalCliSelection {
    pub(super) selection: Value,
    pub(super) wire_model: Option<String>,
    pub(super) explicit: bool,
    pub(super) has_configured_native_route: bool,
}

fn native_wire_protocols() -> Vec<String> {
    tofu_model_routing::health::SUPPORTED_NATIVE_WIRE_PROTOCOLS
        .iter()
        .copied()
        .map(str::to_owned)
        .collect()
}

fn model_has_configured_native_route(
    authority: &tofu_model_routing::selection::CompiledAuthority,
    sel: &tofu_model_routing::domain::NativeModelSelection,
    now_s: f64,
) -> bool {
    let opts = tofu_model_routing::traversal::CompileOptions {
        required_capabilities: vec!["text".into()],
        required_context: 1,
        required_protocols: native_wire_protocols(),
        now: now_s,
        ..Default::default()
    };
    tofu_model_routing::traversal::compile_candidates(authority, sel, &opts, None)
        .is_ok_and(|native_out| !native_out.candidates.is_empty())
}

fn has_healthy_native_fallback_for_policy(
    authority: &tofu_model_routing::selection::CompiledAuthority,
    sel: &tofu_model_routing::domain::NativeModelSelection,
    health: &mut tofu_model_routing::health::HealthTable,
    now_s: f64,
    policy: LocalCliAutoPolicy,
    aa: Option<&tofu_model_routing::capability_rank::AaCapabilitySnapshot>,
) -> bool {
    let mut required_capabilities = vec!["text".to_owned()];
    if policy.has_images {
        required_capabilities.push("vision".to_owned());
    }
    if policy.has_videos {
        required_capabilities.push("video".to_owned());
    }
    let opts = tofu_model_routing::traversal::CompileOptions {
        required_capabilities,
        required_context: 1,
        required_protocols: native_wire_protocols(),
        now: now_s,
        health_now: Some(now_s),
        max_candidates: Some(1),
        ..Default::default()
    };
    tofu_model_routing::traversal::compile_cost_optimal_fallbacks_with_intelligence(
        authority,
        sel,
        &opts,
        Some(health),
        &[],
        false,
        aa,
    )
    .is_ok_and(|cands| !cands.is_empty())
}

/// Unified model-routing v2 resolution for `local_cli` routes shared by
/// `turn_submit` and `turn_attempt`:
/// - Maps canonical model selections (including `default_model` +
///   `default_provider_id`) whose winning route is `local_cli` into the
///   owning `externalRuntime` + exact wire model ID (including Antigravity
///   `effort_wire_ids` resolved from `thinkingDepth`).
/// - Also resolves effort wire IDs when a caller sends explicit
///   `externalRuntime` with a canonical base model ID.
/// - Never hijacks a mid-turn checkpoint resume (`policy.mid_turn_resume`) or
///   a media/plan Turn with a healthy native fallback into `local_cli` when the
///   model has a configured native route that is merely in quota/cooldown;
///   returning `Ok(None)` lets `tofu-engine` run native circuit-breaker
///   failover (or surface the truthful native quota error).
#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_local_cli_external_pair(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    principal: &AuthContext,
    owner: i64,
    principal_tenant: Option<&str>,
    config: &Map<String, Value>,
    raw_settings: Option<&Map<String, Value>>,
    stored_settings: Option<&Map<String, Value>>,
    explicit_external: Option<Value>,
    policy: LocalCliAutoPolicy,
    coordinator_required: bool,
    prefetched_routing: Option<&Result<Value, crate::routes::RouteStorageError>>,
) -> Result<Option<ResolvedLocalCliSelection>, Response<BoxBody>> {
    let mut resolved_external_pair: Option<ResolvedLocalCliSelection> = explicit_external
        .clone()
        .map(|selection| ResolvedLocalCliSelection {
            selection,
            wire_model: None,
            explicit: true,
            has_configured_native_route: false,
        });
    if principal_tenant.is_some() {
        return Ok(resolved_external_pair);
    }
    let pick_str = |key: &str| -> Option<String> {
        config
            .get(key)
            .or_else(|| raw_settings.and_then(|s| s.get(key)))
            .or_else(|| stored_settings.and_then(|s| s.get(key)))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let mut eff_model = pick_str("model").unwrap_or_default();
    let mut eff_provider = pick_str("preferredProviderId").unwrap_or_default();
    let eff_model_ref = config
        .get("modelRef")
        .or_else(|| raw_settings.and_then(|s| s.get("modelRef")))
        .or_else(|| stored_settings.and_then(|s| s.get("modelRef")))
        .filter(|v| meaningful(v))
        .and_then(|v| super::super::conversations::normalize_model_ref(Some(v)));
    if eff_model.is_empty() && eff_model_ref.is_none() {
        eff_model = crate::routes::server_config::default_conversation_model(routes);
        if eff_provider.is_empty() {
            eff_provider = crate::routes::server_config::default_conversation_provider(routes);
        }
    }
    let eff_depth = pick_str("thinkingDepth");
    if eff_model.is_empty() && eff_model_ref.is_none() {
        return Ok(resolved_external_pair);
    }
    let _ = coordinator_required;
    let explicit_cli_provider =
        tofu_model_routing::subscriptions::is_local_cli_provider(&eff_provider);
    let explicit_cli = explicit_external.is_some() || explicit_cli_provider;
    let allow_cli_auto_for_driver = |driver: &str| {
        !policy.plan_mode
            && !policy.mid_turn_resume
            && local_cli_driver_supports_media(
                driver,
                policy.has_images,
                policy.has_non_image_media || (policy.has_media && !policy.has_images),
            )
    };
    let Some(Ok(routing_row)) = prefetched_routing else {
        return Ok(resolved_external_pair);
    };
    let Some((revision, doc_map)) =
        super::super::model_routing::validate_stored_document(routing_row)
    else {
        return Ok(resolved_external_pair);
    };
    let routing_tenant = crate::routes::tenant_id_str(Some(principal));
    let Some(authority) =
        compiled_routing_authority(routes, &routing_tenant, owner, revision, doc_map)
    else {
        return Ok(resolved_external_pair);
    };
    let effective_pref = if let Some(ref ext) = explicit_external {
        ext.get("subscription")
            .and_then(Value::as_str)
            .map(tofu_model_routing::cli_catalog::local_cli_provider_id)
            .unwrap_or_else(|| eff_provider.clone())
    } else {
        eff_provider.clone()
    };
    let sel_opt = if let Some(ref mref) = eff_model_ref {
        if let (Some(cid), Some(mid)) = (
            mref.get("creator_id").and_then(Value::as_str),
            mref.get("model_id").and_then(Value::as_str),
        ) {
            Some(tofu_model_routing::domain::NativeModelSelection {
                model: Some(tofu_model_routing::domain::ModelRef {
                    creator_id: cid.to_owned(),
                    model_id: mid.to_owned(),
                }),
                provider_offering: None,
                preferred_provider_id: effective_pref.clone(),
            })
        } else if let (Some(pid), Some(oid)) = (
            mref.get("provider_id").and_then(Value::as_str),
            mref.get("offering_id").and_then(Value::as_str),
        ) {
            Some(tofu_model_routing::domain::NativeModelSelection {
                model: None,
                provider_offering: Some(tofu_model_routing::domain::ProviderOfferingRef {
                    provider_id: pid.to_owned(),
                    offering_id: oid.to_owned(),
                }),
                preferred_provider_id: pid.to_owned(),
            })
        } else {
            None
        }
    } else {
        authority
            .resolve_compatible_model(&eff_model, "", &effective_pref)
            .ok()
    };
    let Some(sel) = sel_opt else {
        return Ok(resolved_external_pair);
    };
    let protocols: Vec<String> = tofu_model_routing::health::SUPPORTED_NATIVE_WIRE_PROTOCOLS
        .iter()
        .copied()
        .chain(std::iter::once("local_cli"))
        .map(str::to_owned)
        .collect();
    let tenant = crate::routes::tenant_id_str(Some(principal));
    let mut health = routes.route_health_for_owner(owner, &tenant).await;
    let now_s = crate::routes::now_seconds();
    let compile_opts = tofu_model_routing::traversal::CompileOptions {
        required_capabilities: vec!["text".into()],
        required_context: 1,
        required_protocols: protocols,
        now: now_s,
        health_now: Some(now_s),
        ..Default::default()
    };
    let Ok(out) = tofu_model_routing::traversal::compile_candidates(
        &authority,
        &sel,
        &compile_opts,
        Some(&mut health),
    ) else {
        return Ok(resolved_external_pair);
    };
    let winning_local_cli_driver = out
        .candidates
        .first()
        .filter(|c| c.connection.get("protocol").and_then(Value::as_str) == Some("local_cli"))
        .and_then(|c| c.connection.get("external_runtime"))
        .and_then(|rt| rt.get("runtime"))
        .and_then(Value::as_str);
    let winning_local_cli_subscription = out
        .candidates
        .first()
        .filter(|c| c.connection.get("protocol").and_then(Value::as_str) == Some("local_cli"))
        .and_then(|c| c.connection.get("external_runtime"))
        .and_then(|rt| rt.get("subscription"))
        .and_then(Value::as_str);
    if !explicit_cli
        && winning_local_cli_subscription.is_some_and(local_cli_subscription_has_native_oauth)
    {
        return Ok(None);
    }
    let resolve_cli_route =
        explicit_cli || winning_local_cli_driver.is_some_and(allow_cli_auto_for_driver);
    if resolve_cli_route {
        if let Some(winner) = out.candidates.first() {
            if winner.connection.get("protocol").and_then(Value::as_str) == Some("local_cli") {
                if let Some(ext_rt) = winner.connection.get("external_runtime").cloned() {
                    let wire = tofu_model_routing::cli_catalog::resolve_local_cli_wire_model(
                        &winner.deployment,
                        eff_depth.as_deref(),
                    );
                    let wire_opt = (!wire.trim().is_empty()).then_some(wire);
                    let has_native =
                        !explicit_cli && model_has_configured_native_route(&authority, &sel, now_s);
                    resolved_external_pair = Some(ResolvedLocalCliSelection {
                        selection: ext_rt,
                        wire_model: wire_opt,
                        explicit: explicit_cli,
                        has_configured_native_route: has_native,
                    });
                }
            }
        }
    } else if !out.candidates.is_empty()
        && out
            .candidates
            .iter()
            .all(|c| c.connection.get("protocol").and_then(Value::as_str) == Some("local_cli"))
    {
        let has_native = model_has_configured_native_route(&authority, &sel, now_s);
        if policy.mid_turn_resume {
            if has_native {
                // Keep the attempt on the native execution path so `tofu-engine`
                // runs 0 ms circuit-breaker failover to a healthy native model
                // (or surfaces the truthful native quota error) instead of
                // hijacking a mid-turn checkpoint into an incompatible CLI.
                return Ok(None);
            }
            if let Some(winner) = out.candidates.first() {
                if let Some(ext_rt) = winner.connection.get("external_runtime").cloned() {
                    let wire = tofu_model_routing::cli_catalog::resolve_local_cli_wire_model(
                        &winner.deployment,
                        eff_depth.as_deref(),
                    );
                    let wire_opt = (!wire.trim().is_empty()).then_some(wire);
                    return Ok(Some(ResolvedLocalCliSelection {
                        selection: ext_rt,
                        wire_model: wire_opt,
                        explicit: false,
                        has_configured_native_route: false,
                    }));
                }
            }
            return Ok(None);
        }
        let fallback_disabled = config
            .get("disableModelFallback")
            .or_else(|| config.get("disable_model_fallback"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let aa_snapshot = tofu_model_routing::capability_rank::load_cached_aa_snapshot(
            &routes.config_dir(),
            now_s,
        );
        if has_native
            && !fallback_disabled
            && has_healthy_native_fallback_for_policy(
                &authority,
                &sel,
                &mut health,
                now_s,
                policy,
                aa_snapshot.as_deref(),
            )
        {
            return Ok(None);
        }
        let mut reasons: Vec<&str> = Vec::new();
        if policy.plan_mode {
            reasons.push("plan mode");
        }
        if policy.has_media {
            reasons.push("attachments/media");
        }
        let model_label = if !eff_model.is_empty() {
            eff_model.as_str()
        } else {
            eff_model_ref
                .as_ref()
                .and_then(|r| r.get("model_id").or_else(|| r.get("offering_id")))
                .and_then(Value::as_str)
                .unwrap_or("the requested model")
        };
        let detail = if has_native {
            format!(
                "Model {model_label:?}'s native API route is currently unavailable (quota or cooldown) and only a local CLI runtime remains, but local CLI auto-routing is disabled for {}; switch to an available native model or remove the restriction.",
                reasons.join(", ")
            )
        } else {
            format!(
                "Model {model_label:?} is only available via a local CLI runtime (no native API route configured), and local CLI auto-routing is disabled for {}; switch to a native model or remove the restriction.",
                reasons.join(", ")
            )
        };
        return Err(v4_bad_request(method, &detail, path, request_id));
    }
    Ok(resolved_external_pair)
}

/// Authorize a resolved external CLI runtime selection (`acp:antigravity` or
/// `opencode_acp:opencode`) for personal interactive execution. Shared by
/// `turn_submit` and `turn_attempt` so admission & readiness rules stay single-authority.
#[allow(clippy::too_many_arguments)]
pub(super) async fn authorize_external_runtime_selection(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    principal: &AuthContext,
    owner: i64,
    principal_tenant: Option<&str>,
    selection: &Value,
    resolved_wire_model: Option<String>,
    coordinator_required: bool,
    non_main_lane: bool,
    empty_text: bool,
    has_images: bool,
    has_non_image_media: bool,
    sources: &[&Map<String, Value>],
    prefetched_routing: Option<Result<Value, crate::routes::RouteStorageError>>,
    invalid_as_unsupported: bool,
) -> Result<ExternalTurnSelection, Response<BoxBody>> {
    use crate::auth_mode::AuthMode;
    use tofu_tasks::external_runtime::check_external_runtime_interactive_only;

    let unsupported = |message: &str| {
        v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            message,
            path,
            request_id,
        )
    };
    let unavailable = || {
        v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "execution_host_unavailable",
            "Conversation execution scope is unavailable",
            path,
            request_id,
        )
    };
    let driver = selection
        .get("runtime")
        .and_then(Value::as_str)
        .unwrap_or("");
    let sub_opt = selection.get("subscription").and_then(Value::as_str);
    let Some(spec) = tofu_agent_runtime::registry::resolve_pair(driver, sub_opt) else {
        return Err(if invalid_as_unsupported {
            unsupported("This Turn requires its declared execution owner")
        } else {
            v4_bad_request(
                method,
                "Invalid externalRuntime selection",
                path,
                request_id,
            )
        });
    };
    let Some(action) = external_runtime_action_for(spec.subscription) else {
        return Err(if invalid_as_unsupported {
            unsupported("This Turn requires its declared execution owner")
        } else {
            v4_bad_request(
                method,
                "Invalid externalRuntime selection",
                path,
                request_id,
            )
        });
    };
    let vendor = spec.display_name;
    if !cfg!(unix)
        || owner != crate::auth::PERSONAL_USER_ID
        || principal_tenant.is_some()
        || !matches!(
            routes.auth_mode_state().mode,
            AuthMode::Open | AuthMode::Private
        )
        || !antigravity::personal_host_enabled(&routes.data_dir())
        || !principal.has_scope("admin")
    {
        return Err(v4_forbidden(
            method,
            &format!("{vendor} requires the personal administrator"),
            path,
            request_id,
        ));
    }
    // Mode C admits bound Coordinator / Lead conversations alongside
    // ordinary chats: the engine attaches an ephemeral per-attempt
    // authenticated loopback MCP bridge exposing the Turn's authorized
    // ToFu coordination, supply, and swarm tools.
    let blocker: Option<String> = if non_main_lane {
        Some(format!("{vendor} requires the main lane"))
    } else if empty_text {
        Some(format!("{vendor} requires a text message"))
    } else if !local_cli_driver_supports_media(spec.driver, has_images, has_non_image_media) {
        let what = if spec.driver == "codex_app_server" {
            "non-image attachments"
        } else {
            "attachments"
        };
        Some(format!(
            "{vendor} turns do not support {what} yet; resend without unsupported attachments or switch to a native model"
        ))
    } else if !coordinator_required
        && sources.iter().any(|settings| {
            settings
                .get("chatMode")
                .is_some_and(|mode| meaningful(mode) && mode != "chat")
        })
    {
        Some(format!(
            "{vendor} requires chat mode; switch this conversation's mode to chat first"
        ))
    } else if sources
        .iter()
        .any(|settings| check_external_runtime_interactive_only(settings, false, false))
    {
        Some(format!(
            "{vendor} does not run inside flows, autopilot or scheduled work yet; use a standard chat turn"
        ))
    } else {
        None
    };
    if let Some(reason) = blocker {
        return Err(unsupported(&reason));
    }
    let canonical_selection = json!({
        "runtime": spec.driver,
        "subscription": spec.subscription,
    });
    if !spec.requires_verified_account {
        // Non-Antigravity local CLIs own their own credentials (or free
        // tiers); Tofu only requires the binary and a ready engine.
        let installed = if spec.subscription == "opencode" {
            tofu_oauth::opencode::find_cli().is_some()
        } else {
            tofu_agent_runtime::registry::find_cli_executable(spec).is_some()
        };
        if !installed {
            return Err(v4_forbidden(
                method,
                &format!("An installed {vendor} is required"),
                path,
                request_id,
            ));
        }
        if !super::super::oauth::opencode_turn_ready(routes).await {
            return Err(unavailable());
        }
        Ok(ExternalTurnSelection {
            action,
            selection: canonical_selection,
            account: None,
            resolved_wire_model,
        })
    } else {
        let routing_res = match prefetched_routing {
            Some(res) => res,
            None => {
                routes
                    .query(
                        "model_routing.get",
                        super::super::model_routing::model_routing_boundary(owner, ""),
                    )
                    .await
            }
        };
        let routing = match routing_res {
            Ok(routing) => routing,
            Err(error) => return Err(v4_storage_problem(method, &error, path, request_id, false)),
        };
        let Some(account) = antigravity::verified_account(&routing) else {
            return Err(v4_forbidden(
                method,
                "A verified Antigravity CLI account is required",
                path,
                request_id,
            ));
        };
        if !super::super::oauth::antigravity_turn_ready(routes).await {
            return Err(unavailable());
        }
        Ok(ExternalTurnSelection {
            action,
            selection: canonical_selection,
            account: Some(account.to_owned()),
            resolved_wire_model,
        })
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn ordinary_config(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conversation_id: &str,
    tenant: Option<&str>,
    config: &Map<String, Value>,
    stored_settings: Option<&Map<String, Value>>,
    external: Option<&ExternalTurnSelection>,
) -> Result<Map<String, Value>, AdmissionError> {
    ordinary_config_with_dirs(
        &routes.data_dir(),
        &routes.config_dir(),
        principal,
        owner,
        conversation_id,
        tenant,
        config,
        stored_settings,
        external,
    )
}

#[allow(clippy::too_many_arguments)]
fn ordinary_config_with_dirs(
    data_dir: &Path,
    config_dir: &Path,
    principal: &AuthContext,
    owner: i64,
    conversation_id: &str,
    tenant: Option<&str>,
    config: &Map<String, Value>,
    stored_settings: Option<&Map<String, Value>>,
    external: Option<&ExternalTurnSelection>,
) -> Result<Map<String, Value>, AdmissionError> {
    let subject_id = if principal.account_user_id.is_empty() {
        format!("user:{owner}")
    } else {
        principal.account_user_id.clone()
    };
    let setting = |key: &str| {
        config
            .get(key)
            .or_else(|| stored_settings.and_then(|settings| settings.get(key)))
    };
    let mut ordinary = Map::new();
    for key in [
        "model",
        "fallbackModel",
        "reasoning",
        "reasoningEffort",
        "reasoningEnabled",
        "temperature",
        "maxTokens",
        "systemPrompt",
        "systemPromptBlocks",
        "systemPromptMode",
        "preferredProviderId",
        "thinkingDepth",
        "thinkingEnabled",
        "autoTranslate",
        "searchMode",
        "fetchEnabled",
        "codeExecEnabled",
        "browserEnabled",
        "desktopEnabled",
        "memoryEnabled",
        "disabledTools",
        "autoApply",
        "langCorrectionEnabled",
        "humanGuidanceEnabled",
        "uiLang",
    ] {
        if let Some(value) = setting(key) {
            ordinary.insert(key.into(), value.clone());
        }
    }
    if let Some(profile) = setting("toolProfile").filter(|v| !v.is_null()) {
        ordinary.insert(
            "toolProfile".into(),
            Value::String(
                crate::routes::conversations::normalize_tool_profile(Some(profile)).to_owned(),
            ),
        );
    }
    if principal.has_scope("admin") {
        if let Some(enabled) = setting("schedulerEnabled").and_then(Value::as_bool) {
            ordinary.insert("schedulerEnabled".into(), Value::Bool(enabled));
        }
    }
    // Ordinary attended project chats carry the owner's selected roots into
    // the execution identity. An empty client value never erases a stored
    // root; the same rule the settings resolver applies to model choices.
    for key in ["projectPath", "projectPaths", "readOnlyPaths"] {
        if let Some(value) = config
            .get(key)
            .filter(|value| meaningful(value))
            .or_else(|| {
                stored_settings
                    .and_then(|settings| settings.get(key))
                    .filter(|value| meaningful(value))
            })
        {
            ordinary.insert(key.into(), value.clone());
        }
    }
    if ordinary
        .get("model")
        .and_then(Value::as_str)
        .is_none_or(|model| model.trim().is_empty())
    {
        if external.is_some()
            && external
                .and_then(|e| e.resolved_wire_model.as_deref())
                .is_none_or(|m| m.trim().is_empty())
        {
            return Err(AdmissionError::BadRequest(
                "An external runtime model is required",
            ));
        }
        let (default, default_provider) =
            crate::routes::server_config::default_conversation_model_and_provider_from_dir(
                config_dir,
            );
        if default.trim().is_empty() {
            return Err(AdmissionError::BadRequest(
                "A conversation model is required",
            ));
        }
        ordinary.insert("model".into(), json!(default));
        if external.is_none()
            && ordinary
                .get("preferredProviderId")
                .and_then(Value::as_str)
                .is_none_or(|p| p.trim().is_empty())
            && !default_provider.is_empty()
        {
            ordinary.insert("preferredProviderId".into(), json!(default_provider));
        }
    }
    if let Some(external) = external {
        if let Some(ref wire) = external.resolved_wire_model {
            if !wire.trim().is_empty() {
                ordinary.insert("model".into(), json!(wire));
            }
        }
        ordinary.remove("preferredProviderId");
        ordinary.remove("modelRef");
        ordinary.insert("externalRuntime".into(), external.selection.clone());
    } else {
        // Switching away from an external CLI runtime to a native model must
        // never inherit a stale stored `local_cli:*` preferred provider.
        if !config.contains_key("preferredProviderId")
            && ordinary
                .get("preferredProviderId")
                .and_then(Value::as_str)
                .is_some_and(tofu_model_routing::subscriptions::is_local_cli_provider)
        {
            ordinary.remove("preferredProviderId");
        }
        if let Some(reference) = setting("modelRef").filter(|reference| meaningful(reference)) {
            let Some(reference) = super::super::conversations::normalize_model_ref(Some(reference))
            else {
                return Err(AdmissionError::BadRequest("Invalid modelRef"));
            };
            if let Some(model) = reference.get("model_id") {
                // A routed `{creator_id, model_id}` reference binds the model
                // choice. Split stored/composer choices heal to the reference
                // instead of wedging every ordinary send behind a 400.
                ordinary.insert("model".into(), model.clone());
                ordinary.insert("creatorId".into(), reference["creator_id"].clone());
            } else {
                let provider = &reference["provider_id"];
                ordinary.insert("preferredProviderId".into(), provider.clone());
                ordinary.insert("offeringId".into(), reference["offering_id"].clone());
            }
            ordinary.insert("modelRef".into(), Value::Object(reference));
        }
    }
    ordinary.insert("chatMode".into(), json!("chat"));
    let tenant = crate::licensing::crypto::normalize_tenant(tenant);
    let principal_tenant =
        crate::licensing::crypto::normalize_tenant(principal.tenant_id.as_deref());
    let identity = match capture_execution_identity(
        identity_contract(),
        &ordinary,
        owner,
        "user",
        &subject_id,
        tenant,
        &principal.scopes.iter().cloned().collect::<Vec<_>>(),
        if let Some(external) = external {
            CapabilityIssuance::Only(external.action)
        } else {
            CapabilityIssuance::None
        },
    ) {
        Ok(config) => config,
        Err(_) => return Err(AdmissionError::Unavailable),
    };
    finalize_ordinary_workspace_config(
        data_dir,
        tenant,
        principal_tenant,
        owner,
        conversation_id,
        &identity,
        external.and_then(|e| e.account.as_deref()),
        principal.has_scope("conversations"),
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_ordinary_workspace_config(
    data_dir: &Path,
    tenant: Option<&str>,
    principal_tenant: Option<&str>,
    owner: i64,
    conversation_id: &str,
    identity: &Map<String, Value>,
    external_account: Option<&str>,
    has_conversations_scope: bool,
) -> Result<Map<String, Value>, AdmissionError> {
    let root = match canonical_data_dir(data_dir) {
        Some(path) => path,
        None => return Err(AdmissionError::Unavailable),
    };
    let tenant_root = workspace_runtime_root(&root, tenant);
    let resolved = match resolve_workspace_config(
        identity,
        conversation_id,
        Some(owner),
        &tenant_root.to_string_lossy(),
        true,
    ) {
        Ok(resolved) => resolved,
        Err(_) => return Err(AdmissionError::Unavailable),
    };
    let Some(mut config) = resolved["config"].as_object().cloned() else {
        return Err(AdmissionError::Unavailable);
    };
    // Stamp after `capture_execution_identity`, which strips `reservedConfigFields`.
    // Keep normalized `principal.tenant_id` (not `tenant`): personal TofuDB mode
    // depends on `tenant: null` here while `_turnPrincipalTenantId` carries the
    // storage partition (see `packages/tofu-core-rs/src/engine/serve/execute_job.rs:21-26`),
    // and blank `Some("")` / `Some("   ")` normalize to `None` to match
    // `AuthContext::validate`, `inbound_delivery.rs`, and `execute_job.rs`.
    // TODO(enterprise): stop splitting the storage partition (`tenant`) from
    // `principal_tenant` once every deployment supplies an authenticated API tenant.
    config.insert(
        tofu_contracts::working_facts_records::ATTEMPT_SCOPE.into(),
        tofu_contracts::working_facts_records::capture_attempt_scope(
            owner as u64,
            principal_tenant,
            conversation_id,
        ),
    );
    if let Some(account) = external_account {
        config.insert(antigravity::ATTEMPT_ACCOUNT.into(), json!(account));
    }
    let Some(workspace) = config.get("projectPath").and_then(Value::as_str) else {
        return Err(AdmissionError::Unavailable);
    };
    if Path::new(workspace).starts_with(&root) {
        if ensure_managed_directory(&root, Path::new(workspace)).is_err() {
            return Err(AdmissionError::Unavailable);
        }
    } else {
        // The owner selected an existing project directory. Admission may
        // verify it, but never creates it and never rewrites it as a managed
        // conversation workspace. The resident tool host must run in that
        // directory rather than falling back to the server data root.
        canonicalize_project_workspace(&mut config)?;
        if let Some(workspace) = config.get("projectPath").cloned() {
            config.insert("workspace".into(), workspace);
        }
    }
    if has_conversations_scope {
        config.insert("_loadOwnedConversationReferences".into(), Value::Bool(true));
    }
    Ok(config)
}

/// Async wrapper around [`ordinary_config`] that runs filesystem
/// canonicalization and managed-directory creation on the blocking pool so
/// FUSE I/O never stalls Tokio async worker threads.
#[allow(clippy::too_many_arguments)]
pub(super) async fn ordinary_config_async(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conversation_id: &str,
    tenant: Option<&str>,
    config: &Map<String, Value>,
    stored_settings: Option<&Map<String, Value>>,
    external: Option<&ExternalTurnSelection>,
) -> Result<Map<String, Value>, AdmissionError> {
    let data_dir = routes.data_dir();
    let config_dir = routes.config_dir();
    let principal_clone = principal.clone();
    let conversation_id = conversation_id.to_owned();
    let tenant = tenant.map(str::to_owned);
    let config = config.clone();
    let stored_settings = stored_settings.cloned();
    let external = external.cloned();
    crate::spawn_blocking(move || {
        ordinary_config_with_dirs(
            &data_dir,
            &config_dir,
            &principal_clone,
            owner,
            &conversation_id,
            tenant.as_deref(),
            &config,
            stored_settings.as_ref(),
            external.as_ref(),
        )
    })
    .await
    .map_err(|_| AdmissionError::Unavailable)?
}

pub(super) async fn submit(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    principal: &AuthContext,
    owner: i64,
    conversation_id: &str,
    parsed: Map<String, Value>,
    request_started_at_ms: i64,
) -> Response<BoxBody> {
    let bad_request = |message: &str| v4_bad_request(method, message, path, request_id);
    let unsupported = |message: &str| {
        v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            message,
            path,
            request_id,
        )
    };
    let unavailable = || {
        v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "execution_host_unavailable",
            "Conversation execution scope is unavailable",
            path,
            request_id,
        )
    };
    let command = match validate_create_turn_input(&parsed) {
        Ok(command) if command.trim() == command && command.chars().count() <= 256 => command,
        Ok(_) => return bad_request("Invalid commandId"),
        Err((_, message)) => return bad_request(&message),
    };
    let Some(config) = parsed.get("config").and_then(Value::as_object) else {
        return bad_request("config object required");
    };
    let inject_mode = match parsed.get("injectMode") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match raw.trim().to_ascii_lowercase().as_str() {
            "" | "default" | "normal" => None,
            "steer" => Some("steer"),
            "queue" => Some("queue"),
            _ => return bad_request("Invalid injectMode: expected 'steer' or 'queue'"),
        },
        Some(_) => return bad_request("injectMode must be a string"),
    };
    if parsed.iter().any(|(key, value)| match key.as_str() {
        "commandId" | "config" | "message" | "inputTurn" | "conversation" | "parentTurnId"
        | "laneId" | "injectMode" => false,
        "answersQuestionId" | "guidanceId" => !value.is_null() && !value.is_string(),
        "origin" | "turnIntent" => !value.is_null() && !value.is_object(),
        "actor" => value != "assistant",
        "kind" => value != "reply" && value != "branch_reply",
        "inputActor" => value != "human",
        "inputKind" => value != "input",
        "requireParentIsLaneTail" | "requireParentNotStopped" => !value.is_boolean(),
        "runId" => meaningful(value),
        _ => true,
    }) {
        return unsupported("This Turn requires its declared execution owner");
    }
    if parsed.get("laneId").is_some_and(|lane| {
        !lane
            .as_str()
            .is_some_and(|lane| !lane.is_empty() && lane.chars().count() <= 256)
    }) || parsed.get("parentTurnId").is_some_and(|parent| {
        !parent.is_null()
            && !parent
                .as_str()
                .is_some_and(|parent| !parent.is_empty() && parent.chars().count() <= 128)
    }) {
        return bad_request("Invalid Turn lane or parent");
    }
    let Some(TextInput {
        text,
        quotes,
        references,
        attachments,
        images,
        videos,
        folder_id,
        origin: input_origin,
        context_snapshot,
        turn_intent: raw_turn_intent,
        answers_question_id,
    }) = text_input(&parsed)
    else {
        return unsupported("This Turn input requires its declared execution owner");
    };
    let answers_question_id = match answers_question_id {
        Some(qid) if qid.chars().count() > 256 => {
            return bad_request("answersQuestionId exceeds 256 characters");
        }
        Some(qid) => Some(qid.to_owned()),
        None => None,
    };
    let normalized_turn_intent = match raw_turn_intent {
        Some(raw) => match tofu_core_utils::turn_intent::normalize_turn_intent(raw) {
            Ok(doc) => Some(doc),
            Err(detail) => return bad_request(&detail),
        },
        None => None,
    };
    let effective_text_owned = if text.trim().is_empty() {
        normalized_turn_intent
            .as_ref()
            .map(tofu_core_utils::turn_intent::turn_intent_display_label)
            .unwrap_or_default()
    } else {
        text.to_owned()
    };
    let text = effective_text_owned.as_str();
    let turn_origin = normalize_turn_origin(
        parsed.get("origin").filter(|v| v.is_object()),
        input_origin,
        config.get("origin").filter(|v| v.is_object()),
    );
    if quotes.is_some_and(|quotes| !valid_reply_quotes(quotes)) {
        return bad_request("replyQuotes must be an array of strings");
    }
    let attachments = attachments.unwrap_or(&Value::Null);
    if attachments.as_array().is_some_and(|entries| {
        entries.iter().any(|entry| {
            entry["kind"].is_string() && entry["kind"] != "document" && entry["kind"] != "video"
        })
    }) {
        return unsupported("This attachment requires its declared execution owner");
    }
    let (doc_attachments, mut merged_videos) = match attachments.as_array() {
        Some(entries) => {
            let mut docs = Vec::new();
            let mut vids = Vec::new();
            for entry in entries {
                if entry["kind"] == "video" {
                    vids.push(entry.clone());
                } else {
                    docs.push(entry.clone());
                }
            }
            (Value::Array(docs), vids)
        }
        None => (attachments.clone(), Vec::new()),
    };
    if let Some(top_videos) = videos.and_then(Value::as_array) {
        merged_videos.extend(top_videos.iter().cloned());
    }
    let videos_value = if merged_videos.is_empty() {
        videos.unwrap_or(&Value::Null).clone()
    } else {
        Value::Array(merged_videos)
    };
    let attachment_ids = match submitted_document_ids(&doc_attachments) {
        Ok(ids) => ids,
        Err(message) => return bad_request(message),
    };
    let image_ids = match submitted_image_ids(images.unwrap_or(&Value::Null)) {
        Ok(ids) => ids,
        Err(message) => return bad_request(message),
    };
    let video_ids = match submitted_video_ids(&videos_value) {
        Ok(ids) => ids,
        Err(message) => return bad_request(message),
    };
    let principal_tenant =
        crate::licensing::crypto::normalize_tenant(principal.tenant_id.as_deref());
    let tenant = match attended_tenant(routes, principal, owner) {
        Ok(tenant) => tenant,
        Err(error) => return error.response(method, path, request_id),
    };
    let requested_defaults = parsed.get("conversation").and_then(Value::as_object);
    if parsed
        .get("conversation")
        .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return bad_request("conversation must contain Turn defaults");
    }
    let raw_settings = requested_defaults
        .and_then(|defaults| defaults.get("settings"))
        .and_then(Value::as_object);
    // `autoTranslate` is a presentation preference, not an execution owner:
    // the submitted turn keeps the user's text and the conversation's setting.
    // Browser-supplied tool lists and provider routes are likewise not
    // execution authority: `ordinary_config` rebuilds the turn config from
    // the server-owned whitelist, so a stale local tool preference must not
    // block every ordinary message. Project, worker, flow and plan bindings
    // keep their separate admission checks below.
    let (document_res, prefetched_routing) = if principal_tenant.is_none() {
        let (doc, routing) = tokio::join!(
            load_conversation_meta(routes, owner, conversation_id, false),
            routes.query(
                "model_routing.get",
                super::super::model_routing::model_routing_boundary(owner, ""),
            ),
        );
        (doc, Some(routing))
    } else {
        (
            load_conversation_meta(routes, owner, conversation_id, false).await,
            None,
        )
    };
    let document = match document_res {
        Ok(document) => document,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    if document.is_none()
        && !requested_defaults
            .is_some_and(|defaults| defaults.get("allowCreate") == Some(&Value::Bool(true)))
    {
        return v4_not_found(method, "Conversation not found", path, request_id);
    }
    let metadata = document
        .as_ref()
        .and_then(|doc| doc.get("metadata"))
        .and_then(Value::as_object);
    let stored_settings = document
        .as_ref()
        .and_then(|doc| doc.get("settings"))
        .or_else(|| metadata.and_then(|meta| meta.get("settings")))
        .and_then(Value::as_object);
    let plan_mode = match config
        .get("planMode")
        .or_else(|| raw_settings.and_then(|settings| settings.get("planMode")))
        .or_else(|| stored_settings.and_then(|settings| settings.get("planMode")))
    {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        _ => return bad_request("planMode must be a boolean"),
    };
    let protected_selection = [Some(config), raw_settings, stored_settings, metadata]
        .into_iter()
        .flatten()
        .any(|settings| protected_except_plan(conversation_id, settings));
    let project_ordinary = ordinary_project_chat(
        conversation_id,
        &[Some(config), raw_settings, stored_settings, metadata],
    );
    let coordinator_required = protected_selection && !project_ordinary;
    let explicit_external =
        resolve_explicit_external_runtime(config, raw_settings, stored_settings);
    let has_images = !image_ids.is_empty();
    let has_non_image_media = !attachment_ids.is_empty() || !video_ids.is_empty();
    let has_media = has_images || has_non_image_media;
    let resolved_external_pair = match resolve_local_cli_external_pair(
        routes,
        method,
        path,
        request_id,
        principal,
        owner,
        principal_tenant,
        config,
        raw_settings,
        stored_settings,
        explicit_external,
        LocalCliAutoPolicy {
            plan_mode,
            has_media,
            has_images,
            has_videos: !video_ids.is_empty(),
            has_non_image_media,
            mid_turn_resume: false,
        },
        coordinator_required,
        prefetched_routing.as_ref(),
    )
    .await
    {
        Ok(pair) => pair,
        Err(response) => return response,
    };

    if plan_mode && resolved_external_pair.is_some() {
        return unsupported(
            "External CLI runtimes are not available in Plan Mode yet; switch to standard chat or a native model",
        );
    }
    if plan_mode && (coordinator_required || text.trim().is_empty()) {
        return unsupported("Plan Mode requires a managed text Turn");
    }
    let external_selection: Option<ExternalTurnSelection> =
        if let Some(resolved) = resolved_external_pair {
            let sources: Vec<&Map<String, Value>> =
                [Some(config), raw_settings, stored_settings, metadata]
                    .into_iter()
                    .flatten()
                    .collect();
            match authorize_external_runtime_selection(
                routes,
                method,
                path,
                request_id,
                principal,
                owner,
                principal_tenant,
                &resolved.selection,
                resolved.wire_model.clone(),
                coordinator_required,
                parsed.get("laneId").is_some_and(|lane| lane != "main"),
                text.trim().is_empty(),
                has_images,
                has_non_image_media,
                &sources,
                prefetched_routing,
                false,
            )
            .await
            {
                Ok(selection) => Some(selection),
                Err(_) if !resolved.explicit && resolved.has_configured_native_route => None,
                Err(response) => return response,
            }
        } else {
            None
        };
    // A declared-owner Turn needs its own binding. An ordinary project chat
    // needs one only when this conversation is that project's bound lead:
    // the binding names exactly one conversation, so it stays the Coordinator
    // even when its identity does not use the coordinator prefix. Only other
    // conversations remain ordinary project chats.
    let coordinator_project = if (coordinator_required || project_ordinary)
        && principal.has_scope("conversations")
        && !conversation_id.starts_with("worker-")
        && parsed.get("laneId").is_none_or(|lane| lane == "main")
    {
        let project = stored_settings
            .and_then(|settings| settings.get("projectPath"))
            .and_then(Value::as_str)
            .filter(|project| !project.is_empty())
            .or_else(|| {
                raw_settings
                    .and_then(|settings| settings.get("projectPath"))
                    .and_then(Value::as_str)
                    .filter(|project| !project.is_empty())
            })
            .or_else(|| {
                config
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .filter(|project| !project.is_empty())
            });
        if project.is_none() && coordinator_required {
            return unsupported("This conversation requires its declared execution owner");
        }
        project
    } else if coordinator_required {
        return unsupported("This conversation requires its declared execution owner");
    } else {
        None
    };
    let expected_revision = metadata
        .and_then(|meta| meta.get("rev"))
        .and_then(Value::as_u64);
    let (coordinator_scope_res, references_res) = match coordinator_project {
        Some(project) => {
            let (scope_res, refs_res) = tokio::join!(
                coordinator_turn_scope(routes, owner, project, conversation_id),
                owned_references(routes, principal, owner, conversation_id, references),
            );
            (Some(scope_res), Some(refs_res))
        }
        None => (None, None),
    };
    let coordinator = match coordinator_scope_res {
        None => None,
        Some(Ok(Some(scope))) => {
            if plan_mode {
                return unsupported("Plan Mode requires a managed text Turn");
            }
            let Some(canonical) = scope["projectPath"].as_str() else {
                return unsupported("This conversation requires its declared execution owner");
            };
            let allow_extra_roots =
                coordinator_session_role(routes, owner, &scope) == "global_router_l0";
            if !coordinator_workspace_matches_for_role(config, canonical, false, allow_extra_roots)
                || raw_settings.is_some_and(|settings| {
                    !coordinator_workspace_matches_for_role(
                        settings,
                        canonical,
                        false,
                        allow_extra_roots,
                    )
                })
                || stored_settings.is_some_and(|settings| {
                    !coordinator_workspace_matches_for_role(
                        settings,
                        canonical,
                        true,
                        allow_extra_roots,
                    )
                })
                || metadata.is_some_and(|meta| {
                    !coordinator_workspace_matches_for_role(
                        meta,
                        canonical,
                        true,
                        allow_extra_roots,
                    )
                })
            {
                return v4_forbidden(
                    method,
                    "Coordinator request exceeds its bound project scope",
                    path,
                    request_id,
                );
            }
            Some(scope)
        }
        Some(Ok(None)) if coordinator_required => {
            return unsupported("This conversation requires its declared execution owner")
        }
        Some(Ok(None)) => None,
        Some(Err(error)) => return project_error_response(method, path, request_id, error),
    };
    if document.is_some() && expected_revision.is_none() {
        return unavailable();
    }
    let references = match match references_res {
        Some(res) => res,
        None => owned_references(routes, principal, owner, conversation_id, references).await,
    } {
        Ok(references) => references,
        Err(error) => return error.response(method, path, request_id),
    };
    if text.trim().is_empty()
        && normalized_turn_intent.is_none()
        && references.as_ref().is_none_or(Vec::is_empty)
        && attachment_ids.is_empty()
        && image_ids.is_empty()
        && video_ids.is_empty()
    {
        return bad_request("A message, attachment or conversation reference is required");
    }
    let mut config = match ordinary_config_async(
        routes,
        principal,
        owner,
        conversation_id,
        tenant.as_deref(),
        config,
        stored_settings,
        external_selection.as_ref(),
    )
    .await
    {
        Ok(config) => config,
        Err(error) => return error.response(method, path, request_id),
    };
    let mut defaults = requested_defaults.cloned().unwrap_or_default();
    // Existing owners control saved settings; only public title and creation defaults are caller-owned here.
    // `desktopEnabled` is deliberately absent: it authorizes durable desktop
    // waits for the whole conversation, so only the conversation-settings
    // owner may change it. A Turn's resolved client echo must not rewrite it.
    let mut defaults_settings = [
        "model",
        "externalRuntime",
        "modelRef",
        "preferredProviderId",
        "reasoningEffort",
        "reasoningEnabled",
        "thinkingDepth",
        "thinkingEnabled",
        "maxTokens",
        "temperature",
        "schedulerEnabled",
        "systemPrompt",
        "systemPromptBlocks",
        "systemPromptMode",
        "autoTranslate",
        "searchMode",
        "fetchEnabled",
        "codeExecEnabled",
        "browserEnabled",
        "memoryEnabled",
        "disabledTools",
        "toolProfile",
        "autoApply",
        "langCorrectionEnabled",
        "humanGuidanceEnabled",
        "uiLang",
    ]
    .into_iter()
    .filter_map(|key| config.get(key).map(|value| (key.to_owned(), value.clone())))
    .collect::<Map<_, _>>();
    // Creation defaults persist only the server-validated roots, never caller
    // values that admission did not canonicalize first.
    if project_ordinary {
        for key in ["projectPath", "projectPaths", "readOnlyPaths"] {
            if let Some(value) = config.get(key) {
                defaults_settings.insert(key.to_owned(), value.clone());
            }
        }
    }
    if let Some(folder_id) = folder_id.filter(|folder| !folder.is_null()) {
        defaults_settings.insert("folderId".into(), folder_id.clone());
    }
    defaults.insert("settings".into(), Value::Object(defaults_settings));
    let mut private = tofu_storage_client::contract::contract()
        .private_conversation_setting_keys
        .clone();
    private.insert("_portableImport".to_owned());
    if plan_mode {
        config.insert("planMode".into(), Value::Bool(true));
    }
    let (output_actor, output_kind) =
        tofu_tasks::mode_identity::interaction_mode_generated_turn_identity(Some(
            &json!({"planMode":plan_mode}),
        ));
    let planning = json!({
        "plan_mode":plan_mode,"output_actor_override":output_actor,"output_kind_override":output_kind,
        "data":parsed,"config":{},"command_id":command,"request_started_at":request_started_at_ms as f64 / 1000.0,
        "expected_conversation_revision":expected_revision,"raw_defaults":defaults,"raw_message":{"text":text},
        "private_setting_keys":private.iter().collect::<BTreeSet<_>>(),
    });
    let planning_obj = match planning {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let plan = match plan_create_turn_phase2(&planning_obj) {
        Ok(plan) => plan,
        Err(error) => return bad_request(&error),
    };
    config.extend(
        plan["dispatchPatch"]
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    config.insert(
        ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY.into(),
        json!(request_started_at_ms),
    );
    if has_images {
        config.insert("hasImages".into(), Value::Bool(true));
    }
    if !video_ids.is_empty() {
        config.insert("hasVideos".into(), Value::Bool(true));
    }
    let relay_destination = tofu_contracts::router_report_notice::ATTEMPT_DESTINATION;
    config.remove(relay_destination);
    config.remove(COORDINATOR_REPORT_SCOPE);
    if let Some(scope) = coordinator {
        let role = coordinator_session_role(routes, owner, &scope);
        config.insert("sessionRole".into(), json!(role));
        if let Some(destination) =
            crate::routes::router::coordinator_report_destination(routes, owner, &scope).await
        {
            config.insert(relay_destination.into(), json!(destination));
        }
        config.insert(COORDINATOR_REPORT_SCOPE.into(), scope);
    }
    if let Some(origin) = &turn_origin {
        config.insert("origin".into(), origin.clone());
    }
    let mut input_projection = json!({
        "role":"user","content":text,"timestamp":request_started_at_ms,"_msgId":command,
    });
    if let Some(origin) = &turn_origin {
        input_projection["origin"] = origin.clone();
    }
    if let Some(ref intent_doc) = normalized_turn_intent {
        input_projection["turnIntent"] = intent_doc.clone();
    }
    if let Some(context_snapshot) = context_snapshot {
        input_projection["contextSnapshot"] = context_snapshot;
    }
    if let Some(quotes) = quotes.filter(|quotes| meaningful(quotes)) {
        input_projection["replyQuotes"] = quotes.clone();
    }
    if let Some(references) = references.filter(|references| !references.is_empty()) {
        input_projection["convRefs"] = Value::Array(references);
    }
    if !attachment_ids.is_empty() {
        input_projection["attachments"] = Value::Array(
            attachment_ids
                .into_iter()
                .map(|id| json!({"kind":"document", "attachmentId":id}))
                .collect(),
        );
    }
    if !image_ids.is_empty() {
        input_projection["images"] = Value::Array(
            image_ids
                .into_iter()
                .map(|id| json!({"kind":"image","attachmentId":id}))
                .collect(),
        );
    }
    if !video_ids.is_empty() {
        input_projection["videos"] = Value::Array(
            video_ids
                .into_iter()
                .map(|id| json!({"kind":"video","attachmentId":id}))
                .collect(),
        );
    }

    if inject_mode == Some("queue") {
        let resp = enqueue_turn_input(
            routes,
            method,
            path,
            request_id,
            owner,
            conversation_id,
            &command,
            &input_projection,
            &config,
            request_started_at_ms,
            false,
            expected_revision,
        )
        .await;
        if resp.status().is_success() {
            if let Some(ref qid) = answers_question_id {
                let _ =
                    crate::routes::router::proactive_questions::mark_proactive_question_answered(
                        routes,
                        owner,
                        conversation_id,
                        qid,
                        Some(&command),
                    )
                    .await;
            }
        }
        return resp;
    }

    if inject_mode == Some("steer") {
        if let Some((attempt_id, task_id)) =
            find_active_steerable_attempt(routes, owner, conversation_id).await
        {
            let steer_text_owned = match normalized_turn_intent.as_ref() {
                Some(intent_doc) => {
                    tofu_core_utils::turn_intent::turn_intent_model_prompt(intent_doc, text)
                        .unwrap_or_else(|_| text.to_owned())
                }
                None => text.to_owned(),
            };
            if let Ok(result) = commit_live_steer(
                routes,
                owner,
                conversation_id,
                &attempt_id,
                &task_id,
                &command,
                &steer_text_owned,
                input_projection.get("images"),
                turn_origin.as_ref(),
            )
            .await
            {
                let revision = committed_conversation_revision(
                    routes,
                    owner,
                    conversation_id,
                    Some(&result),
                    expected_revision,
                )
                .await;
                routes.notify_conv_changed(
                    owner,
                    conversation_id,
                    i64::try_from(revision).ok(),
                    false,
                );
                if let Some(ref qid) = answers_question_id {
                    let answered_turn = result
                        .get("turnId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or(Some(command.as_str()));
                    let _ = crate::routes::router::proactive_questions::mark_proactive_question_answered(
                        routes,
                        owner,
                        conversation_id,
                        qid,
                        answered_turn,
                    )
                    .await;
                }
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &steer_submit_ack(
                        conversation_id,
                        revision,
                        &command,
                        &attempt_id,
                        &task_id,
                        &result,
                    ),
                    request_id,
                );
            }
            // Steer window closed: fall through to `turn.create_pair` first so a lane
            // that just settled starts immediately instead of sitting idle in the queue.
            // If the lane is still genuinely busy (`turn_in_progress`), the error arm
            // below falls back cleanly to durable queue admission with `_steerFallback`.
        }
    }

    let mut payload = plan["pairKwargs"].as_object().cloned().unwrap_or_default();
    if plan_mode {
        payload.insert(
            "dispatch_mode".into(),
            json!(tofu_contracts::conversation_dispatch::PLANNER_DISPATCH_MODE),
        );
    }
    payload.extend(Map::from_iter([
        ("conversation_id".into(), json!(conversation_id)),
        ("user_id".into(), json!(owner)),
        ("input_projection".into(), input_projection.clone()),
        ("dispatch_worker".into(), json!(true)),
        ("require_new_conversation".into(), json!(document.is_none())),
        ("require_lane_idle".into(), json!(true)),
        ("reject_if_human_queued".into(), json!(true)),
        (
            "dispatch_principal".into(),
            config["_conversationExecutionIdentity"]["principal"].clone(),
        ),
        (
            "conversation_defaults".into(),
            plan["conversationDefaults"].clone(),
        ),
        ("config".into(), json!(config)),
    ]));
    let receipt_id = format!(
        "conversation-submit:{}",
        sha256_hex(format!("{conversation_id}\n{command}").as_bytes())
    );
    match routes
        .command("turn.create_pair", payload, Some(receipt_id))
        .await
    {
        Ok(Value::Object(mut result)) => {
            let aborted = result.get("aborted") == Some(&Value::Bool(true));
            if !aborted
                && !result.get("attempt").is_some_and(|attempt| {
                    attempt["taskId"].as_str().is_some_and(|id| !id.is_empty())
                })
            {
                return unavailable();
            }
            let rev = result.get("conversationRevision").and_then(Value::as_i64);
            routes.notify_conv_changed(owner, conversation_id, rev, false);
            if !aborted {
                if let Some(ref qid) = answers_question_id {
                    let answered_turn = result
                        .get("inputTurn")
                        .and_then(|t| t.get("turnId"))
                        .or_else(|| result.get("turn").and_then(|t| t.get("turnId")))
                        .or_else(|| result.get("attempt").and_then(|t| t.get("turnId")))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or(Some(command.as_str()));
                    let _ = crate::routes::router::proactive_questions::mark_proactive_question_answered(
                        routes,
                        owner,
                        conversation_id,
                        qid,
                        answered_turn,
                    )
                    .await;
                }
                if let Some(port) = routes.dispatch_effects() {
                    drop(crate::spawn_blocking(move || {
                        let _ = port.wake_resident(owner);
                    }));
                }
            }
            result.remove("_needsStart");
            result.insert("conversationId".into(), json!(conversation_id));
            if aborted && !result.contains_key("conversationRevision") {
                result.insert(
                    "conversationRevision".into(),
                    json!(expected_revision.unwrap_or(0)),
                );
            }
            v4_json_response(method, StatusCode::OK, &Value::Object(result), request_id)
        }
        Ok(_) => unavailable(),
        Err(error) if error.code == "turn_in_progress" && inject_mode == Some("steer") => {
            if let Some((attempt_id, task_id)) =
                find_active_steerable_attempt(routes, owner, conversation_id).await
            {
                if let Ok(result) = commit_live_steer(
                    routes,
                    owner,
                    conversation_id,
                    &attempt_id,
                    &task_id,
                    &command,
                    text,
                    input_projection.get("images"),
                    turn_origin.as_ref(),
                )
                .await
                {
                    let revision = committed_conversation_revision(
                        routes,
                        owner,
                        conversation_id,
                        Some(&result),
                        expected_revision,
                    )
                    .await;
                    routes.notify_conv_changed(
                        owner,
                        conversation_id,
                        i64::try_from(revision).ok(),
                        false,
                    );
                    if let Some(ref qid) = answers_question_id {
                        let answered_turn = result
                            .get("turnId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .or(Some(command.as_str()));
                        let _ = crate::routes::router::proactive_questions::mark_proactive_question_answered(
                            routes,
                            owner,
                            conversation_id,
                            qid,
                            answered_turn,
                        )
                        .await;
                    }
                    return v4_json_response(
                        method,
                        StatusCode::OK,
                        &steer_submit_ack(
                            conversation_id,
                            revision,
                            &command,
                            &attempt_id,
                            &task_id,
                            &result,
                        ),
                        request_id,
                    );
                }
            }
            let resp = enqueue_turn_input(
                routes,
                method,
                path,
                request_id,
                owner,
                conversation_id,
                &command,
                &input_projection,
                &config,
                request_started_at_ms,
                true,
                expected_revision,
            )
            .await;
            if resp.status().is_success() {
                if let Some(ref qid) = answers_question_id {
                    let _ = crate::routes::router::proactive_questions::mark_proactive_question_answered(
                        routes,
                        owner,
                        conversation_id,
                        qid,
                        Some(&command),
                    )
                    .await;
                }
            }
            resp
        }
        Err(error) if error.code == "database_not_found" => {
            v4_not_found(method, "Conversation not found", path, request_id)
        }
        Err(error)
            if matches!(
                error.code.as_str(),
                "turn_in_progress"
                    | "turn_parent_invalid"
                    | "turn_lane_advanced"
                    | "turn_superseded_by_human"
            ) =>
        {
            v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                &error.code,
                "Conversation lane changed before admission",
                path,
                request_id,
            )
        }
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

async fn committed_conversation_revision(
    routes: &NativeRoutes,
    owner: i64,
    conversation_id: &str,
    committed: Option<&Value>,
    expected_revision: Option<u64>,
) -> u64 {
    if let Some(revision) = committed
        .and_then(|value| value.get("conversationRevision"))
        .and_then(Value::as_u64)
    {
        return revision;
    }
    if let Ok(Some(document)) = load_conversation_meta(routes, owner, conversation_id, false).await
    {
        if let Some(revision) = document
            .get("metadata")
            .and_then(|metadata| metadata.get("rev"))
            .and_then(Value::as_u64)
        {
            return revision;
        }
    }
    expected_revision.unwrap_or(0)
}

fn steer_submit_ack(
    conversation_id: &str,
    conversation_revision: u64,
    command_id: &str,
    attempt_id: &str,
    task_id: &str,
    committed: &Value,
) -> Value {
    let mut ack = Map::new();
    ack.insert("ok".to_owned(), Value::Bool(true));
    ack.insert(
        "conversationId".to_owned(),
        Value::String(conversation_id.to_owned()),
    );
    ack.insert(
        "conversationRevision".to_owned(),
        json!(conversation_revision),
    );
    ack.insert("steered".to_owned(), Value::Bool(true));
    ack.insert("injectMode".to_owned(), json!("steer"));
    ack.insert("attemptId".to_owned(), json!(attempt_id));
    ack.insert("taskId".to_owned(), json!(task_id));
    ack.insert("commandId".to_owned(), json!(command_id));
    for key in ["injectionId", "blockId", "turnId"] {
        if let Some(value) = committed.get(key).filter(|value| !value.is_null()) {
            ack.insert(key.to_owned(), value.clone());
        }
    }
    ack.insert("result".to_owned(), committed.clone());
    Value::Object(ack)
}

/// A queue item embedded in `TurnCommandResponse` is the contract's closed
/// `ConversationQueueItem`: strip storage-only identity and document fields
/// before the item crosses the wire.
fn contract_queue_item(item: &Value) -> Option<Value> {
    const FIELDS: [&str; 20] = [
        "queueId",
        "position",
        "kind",
        "priority",
        "timestamp",
        "text",
        "sourceMessageId",
        "hasImages",
        "hasPdfs",
        "hasAttachments",
        "hasRefs",
        "hasQuotes",
        "isPeerMessage",
        "fromConv",
        "isPeerHuman",
        "inputTurnId",
        "outputTurnId",
        "attemptId",
        "steerFallback",
        "backgroundCommand",
    ];
    let source = item.as_object()?;
    let position_valid = source
        .get("position")
        .and_then(Value::as_u64)
        .is_some_and(|position| position >= 1);
    let valid = source.get("queueId").is_some_and(Value::is_string)
        && position_valid
        && source.get("kind").is_some_and(Value::is_string)
        && source.get("priority").and_then(Value::as_u64).is_some()
        && source.get("timestamp").and_then(Value::as_u64).is_some()
        && source.get("text").is_some_and(Value::is_string);
    if !valid {
        return None;
    }
    let mut projected = Map::new();
    for key in FIELDS {
        if let Some(value) = source.get(key).filter(|value| !value.is_null()) {
            projected.insert(key.to_owned(), value.clone());
        }
    }
    Some(Value::Object(projected))
}

async fn find_active_steerable_attempt(
    routes: &NativeRoutes,
    owner: i64,
    conversation_id: &str,
) -> Option<(String, String)> {
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        (
            "task_kinds".into(),
            json!(["conversation-attempt", "conversation-plan"]),
        ),
    ]);
    let Value::Array(rows) = routes.query("worker_job.active.list", payload).await.ok()? else {
        return None;
    };
    for row in rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        if let Some(uid) = obj.get("userId").and_then(Value::as_i64) {
            if uid != owner {
                continue;
            }
        }
        let matches_conv = obj
            .get("conversationId")
            .or_else(|| obj.get("convId"))
            .or_else(|| row.pointer("/payload/conversationId"))
            .and_then(Value::as_str)
            == Some(conversation_id);
        if !matches_conv {
            continue;
        }
        let task_id = obj
            .get("taskId")
            .or_else(|| obj.get("task_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)?;
        let attempt_id = obj
            .get("attemptId")
            .or_else(|| row.pointer("/payload/attemptId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                task_id
                    .strip_prefix("conversation-attempt:")
                    .or_else(|| task_id.strip_prefix("conversation-plan:"))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })?;
        return Some((attempt_id, task_id));
    }
    None
}

async fn commit_live_steer(
    routes: &NativeRoutes,
    owner: i64,
    conversation_id: &str,
    attempt_id: &str,
    task_id: &str,
    command_id: &str,
    text: &str,
    images: Option<&Value>,
    origin: Option<&Value>,
) -> Result<Value, RouteStorageError> {
    let mut author = Map::from_iter([("actor".to_owned(), json!("human"))]);
    if let Some(origin) = origin {
        author.insert("origin".to_owned(), origin.clone());
    }
    let author_val = Value::Object(author);
    let payload = Map::from_iter([
        ("conversation_id".into(), json!(conversation_id)),
        ("user_id".into(), json!(owner)),
        ("attempt_id".into(), json!(attempt_id)),
        ("command_id".into(), json!(command_id)),
        ("text".into(), json!(text)),
        (
            "images".into(),
            images
                .filter(|v| v.is_array())
                .cloned()
                .unwrap_or_else(|| json!([])),
        ),
        ("author".into(), author_val.clone()),
    ]);
    let receipt = format!(
        "conversation-steer:{}",
        sha256_hex(format!("{conversation_id}\n{attempt_id}\n{command_id}").as_bytes())
    );
    let committed = routes
        .command("turn.steer.commit", payload, Some(receipt))
        .await?;
    if let Some(port) = routes.dispatch_effects() {
        let task_id_owned = task_id.to_owned();
        let command_owned = command_id.to_owned();
        let text_owned = text.to_owned();
        let author_owned = author_val;
        let _ = crate::spawn_blocking(move || {
            port.notify_steer(
                owner,
                &task_id_owned,
                &command_owned,
                &text_owned,
                Some(&author_owned),
            )
        })
        .await;
    }
    Ok(committed)
}

async fn enqueue_turn_input(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    conversation_id: &str,
    command_id: &str,
    input_projection: &Value,
    config: &Map<String, Value>,
    created_at_ms: i64,
    fell_back_from_steer: bool,
    expected_revision: Option<u64>,
) -> Response<BoxBody> {
    let digest = sha256_hex(format!("{conversation_id}\n{command_id}").as_bytes());
    let queue_id = format!("q-{}", &digest[..24]);
    let mut message = input_projection.clone();
    if let Some(obj) = message.as_object_mut() {
        if let Some(content) = obj.get("content").cloned() {
            obj.entry("text".to_owned()).or_insert(content);
        }
        if fell_back_from_steer {
            obj.insert("_steerFallback".to_owned(), Value::Bool(true));
        }
    }
    let priority = if fell_back_from_steer {
        tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN_STEER_FALLBACK
    } else {
        tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN
    };
    let payload = Map::from_iter([
        ("conv_id".into(), json!(conversation_id)),
        ("user_id".into(), json!(owner)),
        ("queue_id".into(), json!(queue_id)),
        ("kind".into(), json!("real")),
        ("priority".into(), json!(priority)),
        ("message".into(), message),
        ("config".into(), Value::Object(config.clone())),
        ("created_at_ms".into(), json!(created_at_ms)),
    ]);
    let receipt = format!("conversation-queue:{queue_id}");
    match routes
        .command("queue.enqueue", payload, Some(receipt))
        .await
    {
        Ok(item) => {
            routes.notify_conv_changed(owner, conversation_id, None, false);
            if let Some(port) = routes.dispatch_effects() {
                let _ = crate::spawn_blocking(move || port.wake_resident(owner)).await;
            }
            let revision = committed_conversation_revision(
                routes,
                owner,
                conversation_id,
                None,
                expected_revision,
            )
            .await;
            let queue_item = contract_queue_item(&item);
            let position = queue_item
                .as_ref()
                .and_then(|item| item.get("position"))
                .cloned()
                .or_else(|| item.get("position").filter(|value| value.is_u64()).cloned());
            let mut ack = Map::new();
            ack.insert("ok".to_owned(), Value::Bool(true));
            ack.insert("queued".to_owned(), Value::Bool(true));
            ack.insert("injectMode".to_owned(), json!("queue"));
            ack.insert(
                "conversationId".to_owned(),
                Value::String(conversation_id.to_owned()),
            );
            ack.insert("conversationRevision".to_owned(), json!(revision));
            ack.insert("commandId".to_owned(), json!(command_id));
            ack.insert("queueId".to_owned(), json!(queue_id));
            if let Some(position) = position {
                ack.insert("position".to_owned(), position);
            }
            if fell_back_from_steer {
                ack.insert("steerFallback".to_owned(), Value::Bool(true));
            }
            if let Some(queue_item) = queue_item {
                ack.insert("queueItem".to_owned(), queue_item);
            }
            ack.insert("item".to_owned(), item);
            v4_json_response(method, StatusCode::OK, &Value::Object(ack), request_id)
        }
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};

    struct Store {
        settings: Value,
        tenant: u64,
        writes: Mutex<Vec<(String, Map<String, Value>)>>,
    }

    impl crate::routes::ApiStoragePort for Store {
        fn bound_tenant_id(&self) -> Option<u64> {
            Some(self.tenant)
        }

        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            assert_eq!(operation, "conversation.get");
            assert_eq!(payload["user_id"], 7);
            if payload["conv_id"] == "new-conversation" {
                return Ok(Value::Null);
            }
            Ok(json!({"metadata":{"rev":12,"settings":self.settings}}))
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            assert_eq!(operation, "turn.create_pair");
            self.writes
                .lock()
                .unwrap()
                .push((command_id.unwrap().to_owned(), payload.clone()));
            Ok(
                json!({"ok":true,"_needsStart":false,"conversationRevision":13,
                "attempt":{"attemptId":"att","taskId":"conversation-attempt:att"}}),
            )
        }
    }

    fn browser_body() -> Value {
        json!({
            "commandId":"send-7", "inputTurn":null, "actor":"assistant", "kind":"reply",
            "runId":"", "laneId":"main",
            "message":{"text":"Hello","images":[],"timestamp":123,"_msgId":"send-7",
                "ctx":{"roots":[],"model":"mock-model"}},
            "conversation":{"allowCreate":true,"title":"New conversation","createdAt":123,"settings":{}},
            "config":{
                "model":"mock-model","modelRef":{"creator_id":"mock-creator","model_id":"mock-model"},
                "externalRuntime":null,"projectPath":"","projectPaths":[],"readOnlyPaths":[],
                "autoTranslate":true,"maxTokens":500,"autopilot":false,
                "assistantMsgId":"optimistic-id","_conversationExecutionIdentity":{"principal":{"subject_id":"forged"}}
            }
        })
    }

    async fn request(
        routes: &NativeRoutes,
        id: &str,
        scope: &str,
        tenant: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let principal = AuthContext {
            key_id: "test".into(),
            name: "test".into(),
            scopes: [scope.to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: tenant.is_none(),
            owner_user_id: Some(7),
            account_user_id: "account-seven".into(),
            tenant_id: tenant.map(str::to_owned),
        };
        let headers = [(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        )]
        .into_iter()
        .collect();
        let response = routes
            .handle_with_peer(
                &Method::POST,
                &format!("/api/v4/conversations/{id}/turns"),
                None,
                &headers,
                Bytes::from(body.to_string()),
                None,
                Some(&principal),
                "test",
            )
            .await
            .expect("ordinary send must be claimed");
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn browser_send_births_an_owned_dispatch_with_the_same_replay_identity() {
        let store = Arc::new(Store {
            settings: json!({}),
            tenant: 37,
            writes: Mutex::default(),
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-turn-submit-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let first = request(
            &routes,
            "ordinary-conversation",
            "chat",
            None,
            browser_body(),
        )
        .await;
        let retry = request(
            &routes,
            "ordinary-conversation",
            "chat",
            Some("37"),
            browser_body(),
        )
        .await;
        assert_eq!(first.0, StatusCode::OK, "{}", first.1);
        assert_eq!(retry.0, StatusCode::OK, "{}", retry.1);
        assert_eq!(first.1["data"], retry.1["data"]);
        assert_eq!(first.1["data"]["conversationId"], "ordinary-conversation");
        assert!(first.1["data"].get("_needsStart").is_none());
        let mut body = browser_body();
        body["conversation"]["allowCreate"] = json!(false);
        assert_eq!(
            request(&routes, "new-conversation", "chat", Some("37"), body)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            request(
                &routes,
                "new-conversation",
                "chat",
                Some("37"),
                browser_body()
            )
            .await
            .0,
            StatusCode::OK
        );
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 3);
        assert_eq!(writes[0].0, writes[1].0);
        assert_ne!(writes[1].0, writes[2].0);
        let payload = &writes[0].1;
        assert_eq!(payload["user_id"], 7);
        assert_eq!(payload["expected_conversation_revision"], 12);
        assert_eq!(payload["lane_id"], "main");
        assert_eq!(payload["require_lane_idle"], true);
        assert_eq!(payload["reject_if_human_queued"], true);
        assert_eq!(payload["dispatch_worker"], true);
        assert_eq!(payload["input_projection"]["content"], "Hello");
        assert_eq!(payload["input_projection"]["_msgId"], "send-7");
        assert_eq!(
            payload["input_projection"]["contextSnapshot"],
            json!({"blockId": "turn-context", "snapshot": {"roots": [], "model": "mock-model"}})
        );
        assert_eq!(payload["dispatch_principal"]["subject_id"], "account-seven");
        assert_eq!(payload["dispatch_principal"]["tenant_id"], "37");
        let config = &payload["config"];
        assert_eq!(config["creatorId"], "mock-creator");
        assert_eq!(config["maxTokens"], 500);
        assert_eq!(
            config["_conversationExecutionIdentity"]["principal"],
            payload["dispatch_principal"]
        );
        assert!(config["_dispatchRequestStartedAtMs"].as_i64().unwrap() > 0);
        assert!(Path::new(config["projectPath"].as_str().unwrap()).is_dir());
        assert!(writes[2].1["expected_conversation_revision"].is_null());
        assert_eq!(writes[2].1["require_new_conversation"], true);
        drop(writes);
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[tokio::test]
    async fn split_model_choice_heals_to_stored_model_ref_instead_of_rejecting_the_send() {
        let store = Arc::new(Store {
            settings: json!({
                "model": "deepseek-v4.1-flash-1214",
                "preset": "deepseek-v4.1-flash-1214",
                "modelRef": {
                    "creator_id": "deepseek",
                    "model_id": "deepseek-v4.1-flash-1017"
                }
            }),
            tenant: 37,
            writes: Mutex::default(),
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-turn-submit-split-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let mut body = browser_body();
        body["config"]["model"] = json!("deepseek-v4.1-flash-1214");
        body["config"]["modelRef"] =
            json!({"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1017"});
        let (status, response) =
            request(&routes, "ordinary-conversation", "chat", Some("37"), body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(
            writes[0].1["config"]["model"],
            json!("deepseek-v4.1-flash-1017")
        );
        assert_eq!(writes[0].1["config"]["creatorId"], json!("deepseek"));
        assert_eq!(
            writes[0].1["config"]["modelRef"]["model_id"],
            json!("deepseek-v4.1-flash-1017")
        );
        drop(writes);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn folder_scoped_chinese_message_with_auto_translate_is_an_ordinary_send() {
        let store = Arc::new(Store {
            settings: json!({}),
            tenant: 37,
            writes: Mutex::default(),
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-turn-submit-cjk-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let mut body = browser_body();
        body["message"]["text"] = json!("你好，先检查发送链路");
        body["message"]["folderId"] = json!("f_2104c76c6590cb17b78562f2");
        let (status, response) = request(&routes, "new-conversation", "chat", None, body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(
            writes[0].1["input_projection"]["content"],
            "你好，先检查发送链路"
        );
        let defaults = &writes[0].1["conversation_defaults"]["settings"];
        assert_eq!(defaults["folderId"], "f_2104c76c6590cb17b78562f2");
        assert_eq!(defaults["autoTranslate"], true);
        drop(writes);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn stale_browser_tool_preferences_do_not_block_an_ordinary_send() {
        let store = Arc::new(Store {
            settings: json!({}),
            tenant: 37,
            writes: Mutex::default(),
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-turn-submit-tools-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let mut body = browser_body();
        body["config"]["tools"] = json!({"run_command": true});
        body["config"]["_explicitToolSchemas"] = json!([{"name": "run_command"}]);
        body["config"]["providerRoute"] = json!({"provider_id": "stale"});
        let (status, response) = request(&routes, "new-conversation", "chat", None, body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        let config = &writes[0].1["config"];
        assert!(config.get("tools").is_none());
        assert!(config.get("_explicitToolSchemas").is_none());
        assert!(config.get("providerRoute").is_none());
        drop(writes);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn turn_composer_desktop_echo_never_rewrites_the_conversation_authorization() {
        let store = Arc::new(Store {
            settings: json!({"desktopEnabled":false}),
            tenant: 37,
            writes: Mutex::default(),
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-turn-submit-desktop-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let mut body = browser_body();
        body["config"]["desktopEnabled"] = json!(true);
        let (status, response) = request(&routes, "desktop-scope", "chat", Some("37"), body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        // The Turn runs with the client's resolved toggle...
        assert_eq!(writes[0].1["config"]["desktopEnabled"], true);
        // ...but the durable conversation authorization is owned by settings,
        // so a Turn echo can never re-enable desktop waits the owner disabled.
        assert!(
            writes[0].1["conversation_defaults"]["settings"]
                .get("desktopEnabled")
                .is_none(),
            "{}",
            writes[0].1["conversation_defaults"]
        );
        drop(writes);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn only_full_access_turns_adopt_the_timer_management_setting() {
        let store = Arc::new(Store {
            settings: json!({"schedulerEnabled":true}),
            tenant: 37,
            writes: Mutex::default(),
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-timer-submit-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        for (id, scope, override_value, expected) in [
            ("stored-scheduling", "admin", None, Some(true)),
            ("disabled-scheduling", "admin", Some(false), Some(false)),
            ("scoped-scheduling", "chat", Some(true), None),
            ("new-conversation", "admin", Some(true), Some(true)),
        ] {
            let mut body = browser_body();
            body["commandId"] = json!(id);
            if let Some(enabled) = override_value {
                body["config"]["schedulerEnabled"] = json!(enabled);
            }
            let (status, response) = request(&routes, id, scope, Some("37"), body).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            let writes = store.writes.lock().unwrap();
            let payload = &writes.last().unwrap().1;
            assert_eq!(payload["config"]["schedulerEnabled"].as_bool(), expected);
            assert_eq!(
                payload["conversation_defaults"]["settings"]["schedulerEnabled"].as_bool(),
                expected
            );
        }
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn ordinary_project_chat_is_admitted_with_its_workspace() {
        let project =
            std::env::temp_dir().join(format!("tofu-project-chat-{}", std::process::id()));
        std::fs::create_dir_all(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let project_value = json!(project.to_string_lossy().into_owned());
        let store = Arc::new(Store {
            settings: json!({
                "projectPath": project_value.clone(),
                "projectPaths": [project_value.clone()],
                "readOnlyPaths": []
            }),
            tenant: 37,
            writes: Mutex::default(),
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-project-chat-data-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let mut body = browser_body();
        body["message"]["text"] = json!("Hello");
        body["config"]["projectPath"] = project_value.clone();
        body["config"]["projectPaths"] = json!([project_value.clone()]);
        body["config"]["readOnlyPaths"] = json!([]);
        body["message"]["folderId"] = json!("f_project_folder");
        let (status, response) = request(&routes, "project-chat", "chat", Some("37"), body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        let config = &writes[0].1["config"];
        assert_eq!(config["projectPath"], project_value);
        assert_eq!(config["projectPaths"], json!([project_value]));
        assert_eq!(config["workspace"], project_value);
        assert!(config.get("_conversationWorkspace").is_none());
        let defaults = &writes[0].1["conversation_defaults"]["settings"];
        assert_eq!(defaults["projectPath"], project_value);
        assert_eq!(defaults["projectPaths"], json!([project_value]));
        assert_eq!(defaults["folderId"], "f_project_folder");
        drop(writes);
        let _ = std::fs::remove_dir_all(data_dir);
        let _ = std::fs::remove_dir_all(project);
    }

    #[tokio::test]
    async fn ordinary_project_chat_accepts_plan_mode_with_project_path() {
        let project =
            std::env::temp_dir().join(format!("tofu-project-plan-chat-{}", std::process::id()));
        std::fs::create_dir_all(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let project_str = project.to_string_lossy().into_owned();
        let project_value = json!(project_str);

        let mut plan_settings = Map::new();
        plan_settings.insert("projectPath".into(), project_value.clone());
        plan_settings.insert("planMode".into(), Value::Bool(true));
        assert!(ordinary_project_chat(
            "project-chat",
            &[Some(&plan_settings)]
        ));
        assert!(!ordinary_project_chat(
            "coordinator-1",
            &[Some(&plan_settings)]
        ));

        let store = Arc::new(Store {
            settings: json!({
                "projectPath": project_value.clone(),
                "projectPaths": [project_value.clone()],
                "readOnlyPaths": [],
                "planMode": true,
            }),
            tenant: 37,
            writes: Mutex::default(),
        });
        let data_dir = std::env::temp_dir().join(format!(
            "tofu-project-plan-chat-data-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);

        for conv_id in ["project-chat", "new-conversation"] {
            let mut body = browser_body();
            body["commandId"] = json!(format!("plan-{conv_id}"));
            body["message"]["text"] = json!("Plan the refactor");
            body["config"]["projectPath"] = project_value.clone();
            body["config"]["projectPaths"] = json!([project_value.clone()]);
            body["config"]["readOnlyPaths"] = json!([]);
            body["config"]["planMode"] = json!(true);
            let (status, response) = request(&routes, conv_id, "chat", Some("37"), body).await;
            assert_eq!(status, StatusCode::OK, "{conv_id}: {response}");
        }

        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 2);
        for (_, payload) in writes.iter() {
            assert_eq!(payload["config"]["projectPath"], project_value);
            assert_eq!(payload["config"]["planMode"], true);
            assert_eq!(
                payload["dispatch_mode"],
                tofu_contracts::conversation_dispatch::PLANNER_DISPATCH_MODE
            );
        }
        drop(writes);
        let _ = std::fs::remove_dir_all(data_dir);
        let _ = std::fs::remove_dir_all(project);
    }

    #[tokio::test]
    async fn denies_protected_and_foreign_browser_sends_before_dispatch() {
        let store = Arc::new(Store {
            settings: json!({"workerBinding":{"id":"worker-1"}}),
            tenant: 37,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let denial = request(
            &routes,
            "ordinary-conversation",
            "chat",
            Some("37"),
            browser_body(),
        )
        .await;
        assert_eq!(denial.0, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(denial.1["code"], "execution_operation_unsupported");
        assert_eq!(
            request(&routes, "worker-bound", "chat", Some("37"), browser_body())
                .await
                .0,
            StatusCode::NOT_IMPLEMENTED
        );
        assert_eq!(
            request(
                &routes,
                "new-conversation",
                "agents:run",
                Some("37"),
                browser_body()
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(
                &routes,
                "new-conversation",
                "chat",
                Some("38"),
                browser_body()
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let mut body = browser_body();
        body["inputActor"] = json!("agent");
        assert_eq!(
            request(&routes, "new-conversation", "chat", Some("37"), body)
                .await
                .0,
            StatusCode::NOT_IMPLEMENTED
        );
        assert!(store.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn video_entries_inside_attachments_are_routed_into_videos_not_501() {
        let store = Arc::new(Store {
            settings: json!({}),
            tenant: 37,
            writes: Mutex::default(),
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-turn-submit-vid-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let mut body = browser_body();
        body["message"]["attachments"] = json!([
            {"kind": "video", "attachmentId": "vid_0123456789abcdef"}
        ]);
        let (status, response) =
            request(&routes, "new-conversation", "chat", Some("37"), body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(
            writes[0].1["input_projection"]["videos"][0]["attachmentId"],
            "vid_0123456789abcdef"
        );
        drop(writes);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    struct SteerQueueStore {
        tenant: u64,
        active_jobs: Value,
        reject_steer: bool,
        busy_turn_in_progress: bool,
        writes: Mutex<Vec<(String, Map<String, Value>)>>,
    }

    impl crate::routes::ApiStoragePort for SteerQueueStore {
        fn bound_tenant_id(&self) -> Option<u64> {
            Some(self.tenant)
        }

        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "conversation.get" => Ok(json!({"metadata":{"rev":4,"settings":{}}})),
                "worker_job.active.list" => Ok(self.active_jobs.clone()),
                other => panic!("unexpected query {other}: {payload:?}"),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.writes
                .lock()
                .unwrap()
                .push((operation.to_owned(), payload.clone()));
            match operation {
                "turn.steer.commit" if self.reject_steer => Err(RouteStorageError::new(
                    "database_conflict",
                    "The steer execution window is already closed",
                    false,
                    None,
                    None,
                )),
                "turn.steer.commit" => Ok(json!({
                    "steered": true,
                    "injectionId": payload["command_id"],
                    "blockId": format!(
                        "injection:user-steer:{}",
                        payload["command_id"].as_str().unwrap_or("")
                    ),
                    "conversationId": payload["conversation_id"],
                    "turnId": "turn-live",
                    "conversationRevision": 5
                })),
                "queue.enqueue" => {
                    let mut item = json!({
                        "queueId": payload["queue_id"],
                        "userId": 7,
                        "position": 2,
                        "kind": "real",
                        "priority": 100,
                        "timestamp": 123,
                        "text": "Hello",
                        "hasImages": false,
                        "hasPdfs": false,
                        "hasAttachments": false,
                        "hasRefs": false,
                        "hasQuotes": false,
                        "deduped": false
                    });
                    if payload
                        .get("message")
                        .and_then(|message| message.get("_steerFallback"))
                        == Some(&Value::Bool(true))
                    {
                        item["steerFallback"] = json!(true);
                    }
                    Ok(item)
                }
                "turn.create_pair" if self.busy_turn_in_progress => Err(RouteStorageError::new(
                    "turn_in_progress",
                    "Conversation lane is busy",
                    false,
                    None,
                    None,
                )),
                "turn.create_pair" => Ok(json!({
                    "ok": true,
                    "_needsStart": false,
                    "conversationRevision": 5,
                    "attempt": {"attemptId": "att-new", "taskId": "conversation-attempt:att-new"}
                })),
                other => panic!("unexpected command {other}: {payload:?}"),
            }
        }
    }

    struct RecordingSteerPort {
        steers: Mutex<Vec<(i64, String, String, String, Option<Value>)>>,
        wakes: std::sync::atomic::AtomicUsize,
    }

    impl crate::project_dispatch_service::DispatchEffectPort for RecordingSteerPort {
        fn notify_steer(
            &self,
            owner: i64,
            task_id: &str,
            command_id: &str,
            text: &str,
            author: Option<&Value>,
        ) -> bool {
            self.steers.lock().unwrap().push((
                owner,
                task_id.to_owned(),
                command_id.to_owned(),
                text.to_owned(),
                author.cloned(),
            ));
            true
        }

        fn wake_resident(&self, _owner: i64) -> bool {
            self.wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        }

        fn abort_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &tofu_project::dag_pump::AbortWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }

        fn spawn_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &tofu_project::dag_pump::SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn inject_mode_queue_enqueues_and_preserves_channel_origin() {
        let store = Arc::new(SteerQueueStore {
            tenant: 37,
            active_jobs: json!([]),
            reject_steer: false,
            busy_turn_in_progress: false,
            writes: Mutex::default(),
        });
        let steer_port = Arc::new(RecordingSteerPort {
            steers: Mutex::default(),
            wakes: std::sync::atomic::AtomicUsize::new(0),
        });
        let data_dir = std::env::temp_dir().join(format!("tofu-turn-queue-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_dispatch_effects(steer_port.clone());
        let mut body = browser_body();
        body["injectMode"] = json!("queue");
        body["origin"] = json!({
            "initiator": "human",
            "channel": {
                "channel": "wechat",
                "thread": "wx-thread-1",
                "eventIds": ["ev-1", "ev-2"],
                "title": "Mobile Chat"
            }
        });
        let (status, resp) = request(&routes, "conv-busy", "chat", Some("37"), body).await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["data"]["ok"], true);
        assert_eq!(resp["data"]["queued"], true);
        assert_eq!(resp["data"]["injectMode"], "queue");
        assert_eq!(resp["data"]["conversationId"], "conv-busy");
        assert_eq!(resp["data"]["conversationRevision"], 4);
        assert_eq!(resp["data"]["position"], 2);
        assert!(resp["data"].get("steerFallback").is_none());
        let queue_id = resp["data"]["queueId"]
            .as_str()
            .expect("queueId")
            .to_owned();
        assert_eq!(resp["data"]["queueItem"]["queueId"], queue_id.as_str());
        assert_eq!(resp["data"]["queueItem"]["position"], 2);
        assert!(resp["data"]["queueItem"].get("userId").is_none());
        assert!(resp["data"]["queueItem"].get("deduped").is_none());
        assert!(resp["data"]["queueItem"].get("payload").is_none());
        assert!(resp["data"]["queueItem"].get("config").is_none());
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, "queue.enqueue");
        assert_eq!(writes[0].1["conv_id"], "conv-busy");
        assert_eq!(writes[0].1["kind"], "real");
        assert_eq!(
            writes[0].1["priority"],
            tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN
        );
        assert_eq!(
            writes[0].1["message"]["origin"]["channel"]["thread"],
            "wx-thread-1"
        );
        assert_eq!(
            writes[0].1["config"]["origin"]["channel"]["eventIds"],
            json!(["ev-1", "ev-2"])
        );
        assert_eq!(
            steer_port.wakes.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        drop(writes);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn inject_mode_steer_commits_notifies_and_falls_back_to_queue_when_closed() {
        let active_jobs = json!([{
            "userId": 7,
            "conversationId": "conv-live",
            "taskId": "conversation-attempt:att-live",
            "attemptId": "att-live"
        }]);
        let store = Arc::new(SteerQueueStore {
            tenant: 37,
            active_jobs: active_jobs.clone(),
            reject_steer: false,
            busy_turn_in_progress: false,
            writes: Mutex::default(),
        });
        let steer_port = Arc::new(RecordingSteerPort {
            steers: Mutex::default(),
            wakes: std::sync::atomic::AtomicUsize::new(0),
        });
        let data_dir = std::env::temp_dir().join(format!("tofu-turn-steer-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(&data_dir)
            .with_dispatch_effects(steer_port.clone());

        let mut body = browser_body();
        body["injectMode"] = json!("steer");
        body["origin"] = json!({
            "channel": {"channel": "wechat", "thread": "wx-steer", "eventIds": ["ev-9"], "title": "Phone"}
        });
        let (status, resp) = request(&routes, "conv-live", "chat", Some("37"), body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["data"]["ok"], true);
        assert_eq!(resp["data"]["steered"], true);
        assert_eq!(resp["data"]["injectMode"], "steer");
        assert_eq!(resp["data"]["attemptId"], "att-live");
        assert_eq!(resp["data"]["conversationId"], "conv-live");
        assert_eq!(resp["data"]["conversationRevision"], 5);
        assert_eq!(resp["data"]["injectionId"], "send-7");
        assert_eq!(resp["data"]["blockId"], "injection:user-steer:send-7");
        {
            let writes = store.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].0, "turn.steer.commit");
            assert_eq!(writes[0].1["attempt_id"], "att-live");
            assert_eq!(
                writes[0].1["author"]["origin"]["channel"]["thread"],
                "wx-steer"
            );
            let notified = steer_port.steers.lock().unwrap();
            assert_eq!(notified.len(), 1);
            assert_eq!(notified[0].1, "conversation-attempt:att-live");
        }

        // Case A: Steer window closed because the active attempt ALREADY settled (lane idle):
        // must immediately start a fresh Turn instead of falsely queuing on an idle lane!
        let settled_store = Arc::new(SteerQueueStore {
            tenant: 37,
            active_jobs: active_jobs.clone(),
            reject_steer: true,
            busy_turn_in_progress: false,
            writes: Mutex::default(),
        });
        let settled_routes =
            NativeRoutes::with_store(settled_store.clone()).with_data_dir(&data_dir);
        let (status, resp) = request(
            &settled_routes,
            "conv-live",
            "chat",
            Some("37"),
            body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["data"]["attempt"]["attemptId"], "att-new");
        assert!(resp["data"].get("queued").is_none());
        {
            let writes = settled_store.writes.lock().unwrap();
            assert_eq!(writes[0].0, "turn.steer.commit");
            assert_eq!(writes[1].0, "turn.create_pair");
        }

        // Case B: Steer window closed while lane is STILL busy (`turn_in_progress`):
        // falls back cleanly to queue.enqueue with `_steerFallback: true`, human
        // steer-fallback priority (10), and wakes the resident engine.
        let closed_store = Arc::new(SteerQueueStore {
            tenant: 37,
            active_jobs,
            reject_steer: true,
            busy_turn_in_progress: true,
            writes: Mutex::default(),
        });
        let closed_routes = NativeRoutes::with_store(closed_store.clone())
            .with_data_dir(&data_dir)
            .with_dispatch_effects(steer_port.clone());
        let (status, resp) = request(&closed_routes, "conv-live", "chat", Some("37"), body).await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["data"]["ok"], true);
        assert_eq!(resp["data"]["queued"], true);
        assert_eq!(resp["data"]["steerFallback"], true);
        assert_eq!(resp["data"]["conversationId"], "conv-live");
        assert_eq!(resp["data"]["conversationRevision"], 4);
        assert_eq!(resp["data"]["position"], 2);
        assert_eq!(resp["data"]["queueItem"]["steerFallback"], true);
        assert!(resp["data"]["queueItem"].get("userId").is_none());
        let writes = closed_store.writes.lock().unwrap();
        let enqueue_write = writes
            .iter()
            .find(|(op, _)| op == "queue.enqueue")
            .expect("must enqueue on busy closed steer window");
        assert_eq!(
            enqueue_write.1["priority"],
            tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN_STEER_FALLBACK
        );
        assert_eq!(enqueue_write.1["message"]["_steerFallback"], true);
        assert_eq!(
            enqueue_write.1["message"]["origin"]["channel"]["thread"],
            "wx-steer"
        );
        assert_eq!(
            steer_port.wakes.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        drop(writes);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn turn_create_pair_wakes_resident_engine_without_blocking_http_response() {
        let store = Arc::new(SteerQueueStore {
            tenant: 37,
            active_jobs: json!([]),
            reject_steer: false,
            busy_turn_in_progress: false,
            writes: Mutex::default(),
        });
        let port = Arc::new(RecordingSteerPort {
            steers: Mutex::default(),
            wakes: std::sync::atomic::AtomicUsize::new(0),
        });
        let data_dir = std::env::temp_dir().join(format!("tofu-turn-wake-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store)
            .with_data_dir(&data_dir)
            .with_dispatch_effects(port.clone());

        let (status, resp) =
            request(&routes, "conv-fast", "chat", Some("37"), browser_body()).await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["data"]["attempt"]["attemptId"], "att-new");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while port.wakes.load(std::sync::atomic::Ordering::SeqCst) == 0
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(port.wakes.load(std::sync::atomic::Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn turn_intent_creates_structured_turn_and_rejects_unknown_intent() {
        let store = Arc::new(SteerQueueStore {
            tenant: 37,
            active_jobs: json!([]),
            reject_steer: false,
            busy_turn_in_progress: false,
            writes: Mutex::default(),
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-turn-intent-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);

        // 1. Valid typed turnIntent without raw message text synthesizes display label and stores turnIntent.
        let mut body = browser_body();
        body.as_object_mut().unwrap().remove("message");
        body["turnIntent"] = json!({
            "intent": "cinema.quote.approve",
            "params": { "quoteHash": "qh-123456", "maxUsd": 3.5 },
            "displayLabel": "Approve cinema budget ($3.50)"
        });
        let (status, resp) = request(&routes, "conv-intent", "chat", Some("37"), body).await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        {
            let writes = store.writes.lock().unwrap();
            let create = writes
                .iter()
                .find(|(op, _)| op == "turn.create_pair")
                .expect("turn.create_pair write");
            let proj = &create.1["input_projection"];
            assert_eq!(proj["content"], "Approve cinema budget ($3.50)");
            assert_eq!(proj["turnIntent"]["intent"], "cinema.quote.approve");
            assert_eq!(proj["turnIntent"]["params"]["quoteHash"], "qh-123456");
        }

        // 2. Unknown intent fails closed with HTTP 400.
        let mut bad = browser_body();
        bad.as_object_mut().unwrap().remove("message");
        bad["turnIntent"] = json!({ "intent": "unknown.arbitrary.tool" });
        let (bad_status, bad_resp) = request(&routes, "conv-intent", "chat", Some("37"), bad).await;
        assert_eq!(bad_status, StatusCode::BAD_REQUEST, "{bad_resp}");

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn native_gemini_beats_local_cli_and_local_cli_only_fails_fast_when_auto_disabled() {
        struct PersonalRoutingStore {
            routing_row: Value,
            records: Mutex<std::collections::HashMap<(String, String), Value>>,
            writes: Mutex<Vec<(String, Map<String, Value>)>>,
        }

        impl crate::routes::ApiStoragePort for PersonalRoutingStore {
            fn bound_sqlite_owner(&self) -> Option<u64> {
                Some(7)
            }

            fn bound_tenant_id(&self) -> Option<u64> {
                None
            }

            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "conversation.get" => Ok(json!({"metadata":{"rev":1,"settings":{}}})),
                    "model_routing.get" => Ok(self.routing_row.clone()),
                    "record.get" => {
                        let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                        let key = payload["key"].as_str().unwrap_or("").to_owned();
                        Ok(self
                            .records
                            .lock()
                            .unwrap()
                            .get(&(ns.clone(), key.clone()))
                            .cloned()
                            .map(|value| json!({"namespace": ns, "key": key, "value": value, "version": 1}))
                            .unwrap_or(Value::Null))
                    }
                    other => panic!("unexpected query {other}"),
                }
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                self.writes
                    .lock()
                    .unwrap()
                    .push((operation.to_owned(), payload.clone()));
                Ok(json!({
                    "ok": true,
                    "_needsStart": false,
                    "conversationRevision": 2,
                    "attempt": {"attemptId": "att-gem", "taskId": "conversation-attempt:att-gem"}
                }))
            }
        }

        let revision = 90_101i64;
        let routing_doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": revision,
            "creators": [
                {"creator_id": "google", "name": "Google"},
                {"creator_id": "opencode", "name": "OpenCode"}
            ],
            "models": [
                {
                    "creator_id": "google",
                    "model_id": "gemini-3-flash-preview",
                    "display_name": "Gemini 3 Flash Preview",
                    "capabilities": ["text"],
                    "context_window": 1_000_000,
                    "quality_rank": 90.0
                },
                {
                    "creator_id": "opencode",
                    "model_id": "big-pickle",
                    "display_name": "Big Pickle",
                    "capabilities": ["text"],
                    "context_window": 128_000,
                    "quality_rank": 50.0
                }
            ],
            "providers": [
                {"provider_id": "google_ai", "name": "Google AI", "scope": "public"},
                {"provider_id": "local_cli:opencode", "name": "OpenCode CLI", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_google", "provider_id": "google_ai", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_oc", "provider_id": "local_cli:opencode", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {
                    "connection_id": "conn_gemini",
                    "provider_access_id": "pa_google",
                    "base_url": "https://generativelanguage.googleapis.com/v1beta",
                    "protocol": "gemini",
                    "enabled": true,
                    "priority": 10,
                    "extra_headers": {}
                },
                {
                    "connection_id": "conn_oc",
                    "provider_access_id": "pa_oc",
                    "base_url": "local-cli://opencode",
                    "protocol": "local_cli",
                    "external_runtime": {"runtime": "opencode_acp", "subscription": "opencode"},
                    "enabled": true,
                    "priority": 200,
                    "extra_headers": {}
                }
            ],
            "credentials": [
                {
                    "credential_id": "cred_google",
                    "provider_access_id": "pa_google",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-google",
                    "authorization": {
                        "connection_ids": ["conn_gemini"],
                        "models": [{"creator_id": "google", "model_id": "gemini-3-flash-preview"}]
                    },
                    "quota_policy": {}
                },
                {
                    "credential_id": "cred_oc",
                    "provider_access_id": "pa_oc",
                    "kind": "local_identity",
                    "enabled": true,
                    "secret_reference": "",
                    "authorization": {
                        "connection_ids": ["conn_oc"],
                        "models": [
                            {"creator_id": "google", "model_id": "gemini-3-flash-preview"},
                            {"creator_id": "opencode", "model_id": "big-pickle"}
                        ]
                    },
                    "quota_policy": {}
                }
            ],
            "offerings": [
                {
                    "offering_id": "off_gem_native",
                    "provider_access_id": "pa_google",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "google", "model_id": "gemini-3-flash-preview"},
                    "capabilities": ["text"],
                    "context_window": 1_000_000,
                    "enabled": true,
                    "stale": false,
                    "priority": 10
                },
                {
                    "offering_id": "off_gem_cli",
                    "provider_access_id": "pa_oc",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "google", "model_id": "gemini-3-flash-preview"},
                    "capabilities": ["text"],
                    "context_window": 1_000_000,
                    "enabled": true,
                    "stale": false,
                    "priority": 200
                },
                {
                    "offering_id": "off_pickle_cli",
                    "provider_access_id": "pa_oc",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "opencode", "model_id": "big-pickle"},
                    "capabilities": ["text"],
                    "context_window": 128_000,
                    "enabled": true,
                    "stale": false,
                    "priority": 100
                }
            ],
            "deployments": [
                {
                    "deployment_id": "dep_gem_native",
                    "offering_id": "off_gem_native",
                    "connection_id": "conn_gemini",
                    "wire_model_id": "gemini-3-flash-preview",
                    "priority": 10,
                    "identity_confidence": "high",
                    "probe_status": "passed"
                },
                {
                    "deployment_id": "dep_gem_cli",
                    "offering_id": "off_gem_cli",
                    "connection_id": "conn_oc",
                    "wire_model_id": "google/gemini-3-flash-preview",
                    "priority": 200,
                    "identity_confidence": "high",
                    "probe_status": "passed"
                },
                {
                    "deployment_id": "dep_pickle_cli",
                    "offering_id": "off_pickle_cli",
                    "connection_id": "conn_oc",
                    "wire_model_id": "opencode/big-pickle",
                    "priority": 100,
                    "identity_confidence": "high",
                    "probe_status": "passed"
                }
            ],
            "revocation_history": []
        });
        let store = Arc::new(PersonalRoutingStore {
            routing_row: json!({"revision": revision, "document": routing_doc}),
            records: Mutex::default(),
            writes: Mutex::default(),
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-turn-cli-gemini-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);

        // 1. Native `gemini` protocol beats lower-priority `local_cli` (no externalRuntime selected).
        let mut gem_body = browser_body();
        gem_body["config"]["model"] = json!("gemini-3-flash-preview");
        gem_body["config"]["modelRef"] =
            json!({"creator_id": "google", "model_id": "gemini-3-flash-preview"});
        let (gem_status, gem_resp) =
            request(&routes, "conv-gem", "chat", None, gem_body.clone()).await;
        assert_eq!(gem_status, StatusCode::OK, "{gem_resp}");
        {
            let writes = store.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert!(
                writes[0].1["config"].get("externalRuntime").is_none()
                    || writes[0].1["config"]["externalRuntime"].is_null(),
                "native gemini must win over local_cli: {:?}",
                writes[0].1["config"]
            );
        }

        // 2. `local_cli`-only model with `allow_cli_auto == false` (planMode / media attachment)
        //    and no `preferredProviderId` fails fast with HTTP 400 and an actionable message.
        let mut plan_body = browser_body();
        plan_body["config"]["model"] = json!("opencode/big-pickle");
        plan_body["config"]["modelRef"] =
            json!({"creator_id": "opencode", "model_id": "big-pickle"});
        plan_body["config"]["planMode"] = json!(true);
        let (plan_status, plan_resp) = request(&routes, "conv-plan", "chat", None, plan_body).await;
        assert_eq!(plan_status, StatusCode::BAD_REQUEST, "{plan_resp}");
        let plan_text = plan_resp.to_string().to_ascii_lowercase();
        assert!(plan_text.contains("local cli"), "{plan_resp}");
        assert!(plan_text.contains("plan mode"), "{plan_resp}");
        assert!(!plan_text.contains("unsupported_protocol"), "{plan_resp}");

        let mut media_body = browser_body();
        media_body["config"]["model"] = json!("opencode/big-pickle");
        media_body["config"]["modelRef"] =
            json!({"creator_id": "opencode", "model_id": "big-pickle"});
        media_body["message"]["attachments"] = json!([
            {"kind": "video", "attachmentId": "vid_0123456789abcdef"}
        ]);
        let (media_status, media_resp) =
            request(&routes, "conv-media", "chat", None, media_body).await;
        assert_eq!(media_status, StatusCode::BAD_REQUEST, "{media_resp}");
        let media_text = media_resp.to_string().to_ascii_lowercase();
        assert!(media_text.contains("local cli"), "{media_resp}");
        assert!(media_text.contains("attachments/media"), "{media_resp}");

        // 3. Model with native `gemini` + `local_cli` still succeeds when `allow_cli_auto == false`.
        gem_body["message"]["attachments"] = json!([
            {"kind": "video", "attachmentId": "vid_0123456789abcdef"}
        ]);
        let (gem_media_status, gem_media_resp) =
            request(&routes, "conv-gem-media", "chat", None, gem_body.clone()).await;
        assert_eq!(gem_media_status, StatusCode::OK, "{gem_media_resp}");
        assert_eq!(store.writes.lock().unwrap().len(), 2);

        // 4. Exhausting owner 99's `cred_google` does not affect owner 7;
        //    exhausting owner 7's `cred_google` in `SupplyHealthLedger` removes
        //    the native route so only `local_cli` remains and `allow_cli_auto == false`
        //    fails fast with HTTP 400.
        let now_ms = crate::routes::now_millis();
        let mut ledger = tofu_resource_fabric::supply::SupplyHealthLedger::default();
        ledger.record_quota_exhausted_until(
            tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id(
                "google_ai",
                "cred_google",
                "",
            ),
            "quota exhausted",
            Some(now_ms + 3 * 86_400_000),
            now_ms,
        );
        store.records.lock().unwrap().insert(
            (
                tofu_resource_fabric::supply::SUPPLY_HEALTH_NAMESPACE.to_owned(),
                tofu_resource_fabric::supply::SupplyHealthLedger::storage_key(99),
            ),
            serde_json::to_value(&ledger).unwrap(),
        );
        let (other_status, other_resp) = request(
            &routes,
            "conv-gem-media-other",
            "chat",
            None,
            gem_body.clone(),
        )
        .await;
        assert_eq!(other_status, StatusCode::OK, "{other_resp}");

        store.records.lock().unwrap().insert(
            (
                tofu_resource_fabric::supply::SUPPLY_HEALTH_NAMESPACE.to_owned(),
                tofu_resource_fabric::supply::SupplyHealthLedger::storage_key(7),
            ),
            serde_json::to_value(&ledger).unwrap(),
        );
        let (exh_status, exh_resp) = request(
            &routes,
            "conv-gem-media-exh",
            "chat",
            None,
            gem_body.clone(),
        )
        .await;
        assert_eq!(exh_status, StatusCode::BAD_REQUEST, "{exh_resp}");
        let exh_text = exh_resp.to_string().to_ascii_lowercase();
        assert!(exh_text.contains("local cli"), "{exh_resp}");
        assert!(
            exh_text.contains("quota or cooldown"),
            "must report quota/cooldown truthfully instead of 'no native API route configured': {exh_resp}"
        );
        assert!(
            !exh_text.contains("no native api route configured"),
            "{exh_resp}"
        );

        // 5. Auto-selected `local_cli` on a dual-route model in an unsupported
        //    shape (non-main branch lane) falls back cleanly to the native path
        //    instead of failing with an unrelated external-CLI 501.
        let mut branch_body = browser_body();
        branch_body["laneId"] = json!("branch-alt");
        branch_body["config"]["model"] = json!("gemini-3-flash-preview");
        branch_body["config"]["modelRef"] =
            json!({"creator_id": "google", "model_id": "gemini-3-flash-preview"});
        let (branch_status, branch_resp) =
            request(&routes, "conv-gem-branch", "chat", None, branch_body).await;
        assert_eq!(branch_status, StatusCode::OK, "{branch_resp}");
        {
            let writes = store.writes.lock().unwrap();
            let last = writes.last().expect("branch turn written");
            assert!(
                last.1["config"].get("externalRuntime").is_none()
                    || last.1["config"]["externalRuntime"].is_null(),
                "non-main lane must stay native when local_cli was only auto-selected: {:?}",
                last.1["config"]
            );
        }

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn working_facts_scope_is_stripped_from_public_fields_and_stamped_after_identity_capture() {
        use tofu_contracts::working_facts_records::{capture_attempt_scope, ATTEMPT_SCOPE};
        use tofu_conversation_sync::execution_identity::public_execution_fields;

        let forged = capture_attempt_scope(999, Some("spoofed-tenant"), "forged-conv");
        let mut raw = Map::new();
        raw.insert("model".into(), json!("mock-model"));
        raw.insert(ATTEMPT_SCOPE.into(), forged.clone());

        let contract = identity_contract();
        let public = public_execution_fields(&raw, &contract.reserved_fields);
        assert!(
            !public.contains_key(ATTEMPT_SCOPE),
            "public_execution_fields must strip client-supplied {ATTEMPT_SCOPE}"
        );
        assert!(
            tofu_storage_client::contract::contract()
                .private_conversation_setting_keys
                .contains(ATTEMPT_SCOPE),
            "private_conversation_setting_keys must include {ATTEMPT_SCOPE}"
        );
        let captured = capture_execution_identity(
            contract,
            &raw,
            7,
            "user",
            "user:7",
            Some("1"),
            &["chat".to_owned()],
            CapabilityIssuance::None,
        )
        .expect("capture_execution_identity");
        assert!(
            !captured.contains_key(ATTEMPT_SCOPE),
            "capture_execution_identity must strip client-supplied {ATTEMPT_SCOPE}"
        );

        let data_dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store {
            settings: json!({}),
            tenant: 1,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store).with_data_dir(data_dir.path());

        // Personal TofuDB mode: `principal.tenant_id` is `None` while `tenant` carries the
        // storage partition `"1"`; `_workingFactsScope.tenant` must stay `null`.
        let personal_principal = AuthContext {
            key_id: "test".into(),
            name: "test".into(),
            scopes: ["chat".to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: true,
            owner_user_id: Some(7),
            account_user_id: "account-seven".into(),
            tenant_id: None,
        };
        let personal_cfg = ordinary_config(
            &routes,
            &personal_principal,
            7,
            "conv-personal",
            Some("1"),
            &raw,
            None,
            None,
        )
        .unwrap_or_else(|_| panic!("ordinary_config personal failed"));
        assert_eq!(
            personal_cfg.get("_turnPrincipalTenantId"),
            Some(&json!("1"))
        );
        assert_eq!(
            personal_cfg.get(ATTEMPT_SCOPE),
            Some(&capture_attempt_scope(7, None, "conv-personal")),
            "ordinary_config must stamp authoritative {ATTEMPT_SCOPE} with principal.tenant_id=None after capture_execution_identity"
        );

        // Named tenant principal: `_workingFactsScope.tenant` preserves `principal.tenant_id`.
        let tenanted_principal = AuthContext {
            via_open_mode: false,
            tenant_id: Some("acme".into()),
            ..personal_principal
        };
        let tenanted_cfg = ordinary_config(
            &routes,
            &tenanted_principal,
            7,
            "conv-acme",
            Some("acme"),
            &raw,
            None,
            None,
        )
        .unwrap_or_else(|_| panic!("ordinary_config tenanted failed"));
        assert_eq!(
            tenanted_cfg.get("_turnPrincipalTenantId"),
            Some(&json!("acme"))
        );
        assert_eq!(
            tenanted_cfg.get(ATTEMPT_SCOPE),
            Some(&capture_attempt_scope(7, Some("acme"), "conv-acme")),
            "ordinary_config must stamp authoritative {ATTEMPT_SCOPE} with principal.tenant_id"
        );
    }

    #[tokio::test]
    async fn coordinator_report_scope_is_reserved_and_preserved_for_attended_coordinator() {
        use tofu_conversation_sync::execution_identity::public_execution_fields;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let project_dir = tmp.path().join("project-alpha");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_path = project_dir
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let binding_key = format!("7:{}", sha256_hex(project_path.as_bytes()));
        let forged = json!({
            "owner": 999,
            "projectPath": "/tmp/spoofed",
            "coordinatorId": "coordinator-spoofed",
            "bindingRevision": 99,
        });
        let expected_scope = json!({
            "owner": 7,
            "projectPath": project_path,
            "coordinatorId": "coordinator-alpha",
            "bindingRevision": 4,
        });

        let mut raw = Map::new();
        raw.insert("model".into(), json!("mock-model"));
        raw.insert(COORDINATOR_REPORT_SCOPE.into(), forged.clone());

        let contract = identity_contract();
        let public = public_execution_fields(&raw, &contract.reserved_fields);
        assert!(
            !public.contains_key(COORDINATOR_REPORT_SCOPE),
            "public_execution_fields must strip client-supplied {COORDINATOR_REPORT_SCOPE}"
        );
        assert!(
            tofu_storage_client::contract::contract()
                .private_conversation_setting_keys
                .contains(COORDINATOR_REPORT_SCOPE),
            "private_conversation_setting_keys must include {COORDINATOR_REPORT_SCOPE}"
        );
        let captured = capture_execution_identity(
            contract,
            &raw,
            7,
            "user",
            "user:7",
            Some("1"),
            &["chat".to_owned()],
            CapabilityIssuance::None,
        )
        .expect("capture_execution_identity");
        assert!(
            !captured.contains_key(COORDINATOR_REPORT_SCOPE),
            "capture_execution_identity must strip client-supplied {COORDINATOR_REPORT_SCOPE}"
        );

        struct CoordinatorStore {
            project_path: String,
            binding_key: String,
            writes: Mutex<Vec<Map<String, Value>>>,
        }

        impl crate::routes::ApiStoragePort for CoordinatorStore {
            fn bound_tenant_id(&self) -> Option<u64> {
                Some(1)
            }

            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "conversation.get" => Ok(json!({
                        "metadata": {
                            "rev": 5,
                            "settings": { "projectPath": self.project_path }
                        }
                    })),
                    "record.get"
                        if payload.get("namespace").and_then(Value::as_str)
                            == Some("project.coordination.binding.v1")
                            && payload.get("key").and_then(Value::as_str)
                                == Some(self.binding_key.as_str()) =>
                    {
                        Ok(json!({
                            "version": 4,
                            "value": {
                                "user_id": 7,
                                "projectPath": self.project_path,
                                "conversationId": "coordinator-alpha",
                                "availability": "available",
                            }
                        }))
                    }
                    _ => Ok(Value::Null),
                }
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                assert_eq!(operation, "turn.create_pair");
                self.writes.lock().unwrap().push(payload.clone());
                Ok(json!({
                    "ok": true,
                    "_needsStart": false,
                    "conversationRevision": 6,
                    "attempt": {"attemptId": "att-coord", "taskId": "conversation-attempt:att-coord"}
                }))
            }
        }

        let store = Arc::new(CoordinatorStore {
            project_path: project_path.clone(),
            binding_key,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);

        // Forged client-supplied `_coordinatorReportScope` is rejected on submit.
        let mut forged_body = browser_body();
        forged_body["config"]["projectPath"] = json!(project_path);
        forged_body["config"][COORDINATOR_REPORT_SCOPE] = forged;
        let (status, _) = request(
            &routes,
            "coordinator-alpha",
            "conversations",
            None,
            forged_body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(store.writes.lock().unwrap().is_empty());

        // Authentic attended coordinator turn receives authoritative scope after capture.
        let mut clean_body = browser_body();
        clean_body["config"]["projectPath"] = json!(project_path);
        let (status, body) = request(
            &routes,
            "coordinator-alpha",
            "conversations",
            None,
            clean_body,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(
            writes[0]["config"].get(COORDINATOR_REPORT_SCOPE),
            Some(&expected_scope),
            "attended coordinator submit must preserve authoritative {COORDINATOR_REPORT_SCOPE}"
        );
    }

    #[test]
    fn personal_mode_tenant_normalizes_omitted_and_blank_equivalently() {
        use tofu_contracts::working_facts_records::{capture_attempt_scope, ATTEMPT_SCOPE};

        let tmp = tempfile::tempdir().unwrap();
        let make_principal = |tenant: Option<&str>| AuthContext {
            key_id: "test".into(),
            name: "test".into(),
            scopes: ["chat".to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: tenant.is_none(),
            owner_user_id: Some(7),
            account_user_id: "account-seven".into(),
            tenant_id: tenant.map(str::to_owned),
        };
        let raw = json!({"model": "mock-model"}).as_object().unwrap().clone();

        // Personal TofuDB (`bound_tenant_id = Some(1)`): None, "", and "   " all match.
        let tofudb_store = Arc::new(Store {
            settings: json!({}),
            tenant: 1,
            writes: Mutex::default(),
        });
        let tofudb_routes = NativeRoutes::with_store(tofudb_store).with_data_dir(tmp.path());
        for blank in [None, Some(""), Some("   ")] {
            let principal = make_principal(blank);
            let tenant = attended_tenant(&tofudb_routes, &principal, 7)
                .unwrap_or_else(|_| panic!("attended_tenant failed for {blank:?}"));
            assert_eq!(tenant.as_deref(), Some("1"), "blank={blank:?}");
            let cfg = ordinary_config(
                &tofudb_routes,
                &principal,
                7,
                "conv-personal",
                tenant.as_deref(),
                &raw,
                None,
                None,
            )
            .unwrap_or_else(|_| panic!("ordinary_config failed for {blank:?}"));
            assert_eq!(cfg.get("_turnPrincipalTenantId"), Some(&json!("1")));
            assert_eq!(
                cfg["_conversationExecutionIdentity"]["principal"]["tenant_id"],
                json!("1")
            );
            assert_eq!(
                cfg.get(ATTEMPT_SCOPE),
                Some(&capture_attempt_scope(7, None, "conv-personal"))
            );
            validate_restore_execution_identity(identity_contract(), &cfg, 7)
                .expect("restorable personal TofuDB identity");
        }

        // Explicit tenant with surrounding whitespace trims cleanly and rejects mismatch.
        let trimmed_principal = make_principal(Some(" 1 "));
        let trimmed_tenant = attended_tenant(&tofudb_routes, &trimmed_principal, 7)
            .unwrap_or_else(|_| panic!("trimmed tenant must match partition"));
        assert_eq!(trimmed_tenant.as_deref(), Some("1"));
        let trimmed_cfg = ordinary_config(
            &tofudb_routes,
            &trimmed_principal,
            7,
            "conv-explicit",
            Some(" 1 "),
            &raw,
            None,
            None,
        )
        .unwrap_or_else(|_| panic!("ordinary_config trimmed failed"));
        assert_eq!(trimmed_cfg.get("_turnPrincipalTenantId"), Some(&json!("1")));
        assert_eq!(
            trimmed_cfg.get(ATTEMPT_SCOPE),
            Some(&capture_attempt_scope(7, Some("1"), "conv-explicit"))
        );
        assert!(matches!(
            attended_tenant(&tofudb_routes, &make_principal(Some("other")), 7),
            Err(AdmissionError::TenantMismatch)
        ));

        // Personal SQLite (`bound_sqlite_owner = Some(7)`, `bound_tenant_id = None`).
        struct SqliteStore;
        impl crate::routes::ApiStoragePort for SqliteStore {
            fn bound_sqlite_owner(&self) -> Option<u64> {
                Some(7)
            }
            fn query(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }
        let sqlite_routes =
            NativeRoutes::with_store(Arc::new(SqliteStore)).with_data_dir(tmp.path());
        for blank in [None, Some(""), Some("   ")] {
            let principal = make_principal(blank);
            let tenant = attended_tenant(&sqlite_routes, &principal, 7)
                .unwrap_or_else(|_| panic!("sqlite attended_tenant failed for {blank:?}"));
            assert_eq!(tenant, None, "blank={blank:?}");
            let cfg = ordinary_config(
                &sqlite_routes,
                &principal,
                7,
                "conv-sqlite",
                blank,
                &raw,
                None,
                None,
            )
            .unwrap_or_else(|_| panic!("sqlite ordinary_config failed for {blank:?}"));
            assert_eq!(cfg.get("_turnPrincipalTenantId"), Some(&json!("")));
            assert_eq!(
                cfg["_conversationExecutionIdentity"]["principal"]["tenant_id"],
                Value::Null
            );
            assert_eq!(
                cfg.get(ATTEMPT_SCOPE),
                Some(&capture_attempt_scope(7, None, "conv-sqlite"))
            );
            validate_restore_execution_identity(identity_contract(), &cfg, 7)
                .expect("restorable personal SQLite identity");
        }
        assert!(matches!(
            attended_tenant(&sqlite_routes, &make_principal(Some("acme")), 7),
            Err(AdmissionError::TenantMismatch)
        ));
    }

    fn minimal_routing_doc(creator_id: &str) -> Map<String, Value> {
        json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": creator_id, "name": creator_id}],
            "models": [],
            "providers": [],
            "provider_accesses": [],
            "connections": [],
            "credentials": [],
            "offerings": [],
            "deployments": []
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn compiled_routing_authority_isolates_same_owner_across_tenants() {
        let store = Arc::new(Store {
            settings: json!({}),
            tenant: 1,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store);
        let owner = 99_401;
        let doc_a = minimal_routing_doc("creator-a");
        let doc_b = minimal_routing_doc("creator-b");

        let a1 = compiled_routing_authority(&routes, "tenant-a", owner, 1, &doc_a)
            .expect("compile tenant-a");
        let b_same = compiled_routing_authority(&routes, "tenant-b", owner, 1, &doc_a)
            .expect("compile tenant-b same doc");
        assert!(
            !Arc::ptr_eq(&a1, &b_same),
            "distinct tenants must not share a compiled_routing_authority cache entry"
        );

        let b1 = compiled_routing_authority(&routes, "tenant-b", owner, 1, &doc_b)
            .expect("compile tenant-b");
        let a2 = compiled_routing_authority(&routes, "tenant-a", owner, 1, &doc_a)
            .expect("re-read tenant-a");
        assert!(
            Arc::ptr_eq(&a1, &a2),
            "tenant-b update must not evict tenant-a's compiled_routing_authority cache entry"
        );

        let b2 = compiled_routing_authority(&routes, " tenant-b ", owner, 1, &doc_b)
            .expect("re-read trimmed tenant-b");
        assert!(
            Arc::ptr_eq(&b1, &b2),
            "trimmed tenant_id must normalize to the same cache slot"
        );
    }

    #[test]
    fn turn_submit_caches_evict_oldest_beyond_retention_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_cache = CanonicalDataDirCache::default();
        let mut dirs = Vec::new();
        for i in 0..=TURN_SUBMIT_CACHE_CAP {
            let dir = tmp.path().join(format!("d-{i}"));
            std::fs::create_dir(&dir).unwrap();
            let resolved = dir_cache.get_or_insert(&dir).unwrap();
            assert_eq!(resolved, dir.canonicalize().unwrap());
            dirs.push(dir);
        }
        {
            let guard = dir_cache.entries.read().unwrap();
            assert_eq!(guard.len(), TURN_SUBMIT_CACHE_CAP);
            assert!(!guard.contains_key(&dirs[0]));
            assert!(guard.contains_key(&dirs[TURN_SUBMIT_CACHE_CAP]));
        }
        // Evicted entry still resolves cleanly on re-read.
        assert_eq!(
            dir_cache.get_or_insert(&dirs[0]).unwrap(),
            dirs[0].canonicalize().unwrap()
        );

        let store = Arc::new(Store {
            settings: json!({}),
            tenant: 1,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store);
        let doc = minimal_routing_doc("creator-cap");
        let auth = compiled_routing_authority(&routes, "tenant-cap-seed", 99_402, 1, &doc)
            .expect("compile seed authority");
        let stamp = defaults_file_stamp(
            &routes
                .project_root()
                .join("lib/model_info/model_inference_defaults.json"),
        );
        let mut auth_cache = CompiledAuthorityCache::default();
        for i in 0..=TURN_SUBMIT_CACHE_CAP {
            auth_cache.insert(
                (format!("tenant-{i}"), 1),
                1,
                stamp.clone(),
                doc.clone(),
                Arc::clone(&auth),
            );
        }
        assert_eq!(auth_cache.entries.len(), TURN_SUBMIT_CACHE_CAP);
        assert!(!auth_cache.entries.contains_key(&("tenant-0".into(), 1)));
        assert!(auth_cache
            .entries
            .contains_key(&(format!("tenant-{TURN_SUBMIT_CACHE_CAP}"), 1)));
    }

    #[cfg(unix)]
    #[test]
    fn cached_model_defaults_rejects_symlink_and_oversized_file() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real-defaults.json");
        let valid_json = serde_json::json!({
            "contract_version": "tofu.model-inference-defaults/v1",
            "groups": [{
                "creator_id": "test-creator",
                "model_ids": ["test-model"],
                "inference_profile": {
                    "source": "official",
                    "sampling": {"omit": ["temperature"]}
                }
            }]
        })
        .to_string();
        std::fs::write(&real, &valid_json).unwrap();
        let real_stamp = defaults_file_stamp(&real);
        assert!(real_stamp.meta.is_some());
        assert_eq!(cached_model_defaults(&real_stamp).exact.len(), 1);

        let link = tmp.path().join("link-defaults.json");
        symlink(&real, &link).unwrap();
        let link_stamp = defaults_file_stamp(&link);
        assert!(
            link_stamp.meta.is_none(),
            "defaults_file_stamp must not follow symlinks"
        );
        assert!(
            cached_model_defaults(&link_stamp).exact.is_empty(),
            "cached_model_defaults must reject symlinked defaults file"
        );
        assert!(
            read_json_file_bounded(&link).is_err(),
            "bounded reader must reject symlink"
        );
        // Even with a stale regular-file stamp (TOCTOU swap), open must fail closed via O_NOFOLLOW.
        let toctou_stamp = DefaultsFileStamp {
            path: link,
            meta: real_stamp.meta,
        };
        assert!(
            cached_model_defaults(&toctou_stamp).exact.is_empty(),
            "cached_model_defaults must reject symlink on TOCTOU cache miss"
        );

        let oversized = tmp.path().join("oversized-defaults.json");
        let file = std::fs::File::create(&oversized).unwrap();
        file.set_len(crate::MAX_NATIVE_JSON_BODY_BYTES as u64 + 1)
            .unwrap();
        drop(file);
        assert!(
            read_json_file_bounded(&oversized)
                .is_err_and(|err| err.kind() == std::io::ErrorKind::InvalidData),
            "bounded reader must reject file exceeding MAX_NATIVE_JSON_BODY_BYTES"
        );
        let oversized_stamp = defaults_file_stamp(&oversized);
        assert!(cached_model_defaults(&oversized_stamp).exact.is_empty());
    }
}

#[cfg(test)]
mod coordinator_scope_tests {
    use super::*;
    use serde_json::{json, Map};

    #[test]
    fn extra_roots_are_allowed_only_for_global_router_scope() {
        let mut settings = Map::new();
        settings.insert("projectPath".into(), json!("/owner/router/1"));
        settings.insert("projectPaths".into(), json!(["/owner/router/1", "/repo"]));
        settings.insert("readOnlyPaths".into(), json!(["/repo/readonly"]));
        assert!(!coordinator_workspace_matches_for_role(
            &settings,
            "/owner/router/1",
            true,
            false
        ));
        assert!(coordinator_workspace_matches_for_role(
            &settings,
            "/owner/router/1",
            true,
            true
        ));
        // Even with extra roots allowed, the primary workspace stays router home.
        assert!(!coordinator_workspace_matches_for_role(
            &settings, "/repo", true, true
        ));
        // A project Coordinator keeps the single-root/empty-readonly requirement.
        let mut plain = Map::new();
        plain.insert("projectPath".into(), json!("/proj"));
        plain.insert("projectPaths".into(), json!(["/proj", "/other"]));
        assert!(!coordinator_workspace_matches_for_role(
            &plain, "/proj", true, false
        ));
        assert!(coordinator_workspace_matches_for_role(
            &plain, "/proj", true, true
        ));
    }

    #[tokio::test]
    async fn human_turn_submit_with_answers_question_id_auto_closes_proactive_question() {
        struct QuestionCloseSubmitStore {
            records: Mutex<HashMap<(String, String), (Value, i64)>>,
        }
        impl crate::routes::ApiStoragePort for QuestionCloseSubmitStore {
            fn bound_tenant_id(&self) -> Option<u64> {
                Some(1)
            }
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "conversation.get" => Ok(json!({
                        "metadata": { "rev": 3, "settings": { "model": "mock-model" } }
                    })),
                    "record.get" => {
                        let ns = payload
                            .get("namespace")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                        Ok(self
                            .records
                            .lock()
                            .unwrap()
                            .get(&(ns.to_owned(), key.to_owned()))
                            .map(|(v, ver)| json!({ "key": key, "value": v, "version": ver }))
                            .unwrap_or(Value::Null))
                    }
                    _ => Ok(Value::Null),
                }
            }
            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "turn.create_pair" => Ok(json!({
                        "conversationRevision": 4,
                        "inputTurn": { "turnId": "turn-human-ans-1" },
                        "attempt": { "attemptId": "att-1", "taskId": "conversation-attempt:att-1" }
                    })),
                    "record.put" => {
                        let ns = payload
                            .get("namespace")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                        let val = payload.get("value").cloned().unwrap_or(Value::Null);
                        let mut guard = self.records.lock().unwrap();
                        let next_ver = guard
                            .get(&(ns.to_owned(), key.to_owned()))
                            .map(|(_, v)| v + 1)
                            .unwrap_or(1);
                        guard.insert((ns.to_owned(), key.to_owned()), (val, next_ver));
                        Ok(json!({ "version": next_ver }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            }
        }

        let store = Arc::new(QuestionCloseSubmitStore {
            records: Mutex::new(HashMap::from([(
                (
                    crate::routes::router::QUESTIONS_NAMESPACE.to_owned(),
                    "7:conv-q:hg_ans_1".to_owned(),
                ),
                (
                    json!({
                        "owner": 7,
                        "coordinatorId": "conv-q",
                        "guidanceId": "hg_ans_1",
                        "blocking": true,
                        "status": "open",
                        "question": "Ship now?"
                    }),
                    1i64,
                ),
            )])),
        });
        let data_dir = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir.path());
        let principal = AuthContext {
            key_id: "k7".into(),
            name: "owner".into(),
            scopes: ["chat", "conversations"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "acct-7".into(),
            tenant_id: None,
        };
        let parsed = json!({
            "commandId": "cmd-ans-1",
            "config": { "model": "mock-model" },
            "message": { "text": "Yes, ship it." },
            "answersQuestionId": "hg_ans_1",
        })
        .as_object()
        .unwrap()
        .clone();

        let resp = submit(
            &routes,
            &Method::POST,
            "/api/v4/conversations/conv-q/turns",
            "req-ans-1",
            &principal,
            7,
            "conv-q",
            parsed,
            1_797_800_000_000,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        let stored = store
            .records
            .lock()
            .unwrap()
            .get(&(
                crate::routes::router::QUESTIONS_NAMESPACE.to_owned(),
                "7:conv-q:hg_ans_1".to_owned(),
            ))
            .unwrap()
            .0
            .clone();
        assert_eq!(stored["status"], json!("answered"));
        assert!(stored["answeredAt"].as_i64().unwrap_or(0) > 0);
        assert_eq!(stored["answeredByTurnId"], json!("turn-human-ans-1"));
    }

    #[test]
    fn local_cli_driver_media_policy_allows_codex_images_only() {
        // Text-only turns are supported by every local CLI driver.
        assert!(local_cli_driver_supports_media(
            "codex_app_server",
            false,
            false
        ));
        assert!(local_cli_driver_supports_media("claude_cli", false, false));
        assert!(local_cli_driver_supports_media("acp", false, false));

        // Codex App Server supports image-only turns via `localImage`,
        // while rejecting videos/documents and keeping non-Codex CLIs text-only.
        assert!(local_cli_driver_supports_media(
            "codex_app_server",
            true,
            false
        ));
        assert!(!local_cli_driver_supports_media(
            "codex_app_server",
            true,
            true
        ));
        assert!(!local_cli_driver_supports_media(
            "codex_app_server",
            false,
            true
        ));
        assert!(!local_cli_driver_supports_media("claude_cli", true, false));
        assert!(!local_cli_driver_supports_media("acp", true, false));
    }

    #[test]
    fn native_oauth_subscriptions_never_auto_route_to_external_cli() {
        assert!(local_cli_subscription_has_native_oauth("codex"));
        assert!(local_cli_subscription_has_native_oauth("claude"));
        assert!(!local_cli_subscription_has_native_oauth("antigravity"));
        assert!(!local_cli_subscription_has_native_oauth("opencode"));
    }
}
