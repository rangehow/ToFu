//! C ABI (`cdylib`) FFI surface for Node.js, Python, Go, C, and C++ embeddings.
//!
//! ## Responsibility
//! Exposes `HarnessDb` through four minimal, panic-safe C functions:
//! - [`tofu_harness_open`]
//! - [`tofu_harness_close`]
//! - [`tofu_harness_exec_json`]
//! - [`tofu_harness_free_string`]
//!
//! ## Safety Invariants
//! - `#[allow(unsafe_code)]` is isolated strictly to this module; the rest of
//!   `tofu-harness-db` compiles under `#![deny(unsafe_code)]`.
//! - Every `extern "C"` entrypoint wraps its body in `std::panic::catch_unwind`
//!   so a Rust panic can NEVER unwind across the FFI boundary.
//! - Every raw pointer parameter is null-checked before dereferencing.
//! - All returned JSON strings are NUL-terminated heap allocations owned by the
//!   caller and MUST be freed with [`tofu_harness_free_string`].

#![allow(unsafe_code)]

use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use tofu_engine::{ConflictPolicy, Durability, Scope};
use tofu_harness_index::HybridQuery;

use crate::db::{open_object_store_from_spec, CloudStoreTargetSpec, HarnessConfig, HarnessDb};
use crate::error::{HarnessError, Result};
use crate::model::{
    CheckpointInput, ContextCursor, CreateSessionRequest, ExecutionFrame, MemoryUpsert,
};

/// Return code: operation succeeded.
pub const TOFU_HARNESS_OK: i32 = 0;
/// Return code: invalid null pointer supplied by caller.
pub const TOFU_HARNESS_ERR_NULL_PTR: i32 = -1;
/// Return code: invalid argument, UTF-8, or JSON request.
pub const TOFU_HARNESS_ERR_INVALID_ARG: i32 = -2;
/// Return code: database/engine/domain error (see `out_err_json`).
pub const TOFU_HARNESS_ERR_ENGINE: i32 = -3;
/// Return code: unexpected internal panic caught safely at FFI boundary.
pub const TOFU_HARNESS_ERR_PANIC: i32 = -99;

/// Durability constant: `Durability::Strict` (fsync every commit).
pub const TOFU_HARNESS_DURABILITY_STRICT: u32 = 0;
/// Durability constant: `Durability::Normal` (buffered WAL until explicit sync/checkpoint).
pub const TOFU_HARNESS_DURABILITY_NORMAL: u32 = 1;

/// Opaque C handle owning a thread-safe [`HarnessDb`] instance.
pub struct TofuHarnessHandle {
    db: HarnessDb,
}

/// Opens or initializes a `tofu-harness-db` store at `path_utf8`.
///
/// # Safety
/// - `path_utf8` must be a valid NUL-terminated UTF-8 C string.
/// - `out_handle` must be a valid non-null writable pointer.
/// - The returned handle must be closed once via [`tofu_harness_close`].
#[no_mangle]
pub unsafe extern "C" fn tofu_harness_open(
    path_utf8: *const c_char,
    durability: u32,
    out_handle: *mut *mut TofuHarnessHandle,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if path_utf8.is_null() || out_handle.is_null() {
            return TOFU_HARNESS_ERR_NULL_PTR;
        }
        unsafe {
            *out_handle = ptr::null_mut();
        }
        let path_str = match unsafe { CStr::from_ptr(path_utf8) }.to_str() {
            Ok(s) if !s.is_empty() => s,
            _ => return TOFU_HARNESS_ERR_INVALID_ARG,
        };
        let dur = match durability {
            TOFU_HARNESS_DURABILITY_STRICT => Durability::Strict,
            TOFU_HARNESS_DURABILITY_NORMAL => Durability::Normal,
            _ => return TOFU_HARNESS_ERR_INVALID_ARG,
        };
        let cfg = HarnessConfig {
            durability: dur,
            ..HarnessConfig::default()
        };
        match HarnessDb::open(path_str, cfg) {
            Ok(db) => {
                let boxed = Box::new(TofuHarnessHandle { db });
                unsafe {
                    *out_handle = Box::into_raw(boxed);
                }
                TOFU_HARNESS_OK
            }
            Err(_) => TOFU_HARNESS_ERR_ENGINE,
        }
    }));
    res.unwrap_or(TOFU_HARNESS_ERR_PANIC)
}

/// Closes and frees a handle previously opened by [`tofu_harness_open`].
///
/// Passing a null pointer is a safe no-op.
///
/// # Safety
/// - `handle` must be either null or a live pointer returned by [`tofu_harness_open`]
///   that has not been closed yet, with no concurrent callers still using it.
#[no_mangle]
pub unsafe extern "C" fn tofu_harness_close(handle: *mut TofuHarnessHandle) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !handle.is_null() {
            let _ = unsafe { Box::from_raw(handle) };
        }
    }));
}

/// Executes any `HarnessDb` operation via JSON request/response dispatch.
///
/// # Safety
/// - `handle` must be a valid live handle returned by [`tofu_harness_open`].
/// - `op_utf8` and `req_json_utf8` must be valid NUL-terminated UTF-8 C strings.
/// - `out_resp_json` must be non-null; `out_err_json` may be null.
/// - Any non-null string written to `*out_resp_json` or `*out_err_json` MUST be
///   freed via [`tofu_harness_free_string`].
#[no_mangle]
pub unsafe extern "C" fn tofu_harness_exec_json(
    handle: *mut TofuHarnessHandle,
    op_utf8: *const c_char,
    req_json_utf8: *const c_char,
    out_resp_json: *mut *mut c_char,
    out_err_json: *mut *mut c_char,
) -> i32 {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if !out_resp_json.is_null() {
            unsafe {
                *out_resp_json = ptr::null_mut();
            }
        }
        if !out_err_json.is_null() {
            unsafe {
                *out_err_json = ptr::null_mut();
            }
        }
        if handle.is_null()
            || op_utf8.is_null()
            || req_json_utf8.is_null()
            || out_resp_json.is_null()
        {
            write_err_cstring(out_err_json, "null_pointer", "required FFI pointer was null");
            return TOFU_HARNESS_ERR_NULL_PTR;
        }

        let op = match unsafe { CStr::from_ptr(op_utf8) }.to_str() {
            Ok(s) => s,
            Err(e) => {
                write_err_cstring(out_err_json, "invalid_utf8", &format!("op_utf8: {e}"));
                return TOFU_HARNESS_ERR_INVALID_ARG;
            }
        };
        let req_str = match unsafe { CStr::from_ptr(req_json_utf8) }.to_str() {
            Ok(s) => s,
            Err(e) => {
                write_err_cstring(out_err_json, "invalid_utf8", &format!("req_json_utf8: {e}"));
                return TOFU_HARNESS_ERR_INVALID_ARG;
            }
        };

        let db = unsafe { &(*handle).db };
        match dispatch_ffi_op(db, op, req_str) {
            Ok(resp_val) => {
                let encoded = match serde_json::to_string(&resp_val) {
                    Ok(s) => s,
                    Err(e) => {
                        write_err_cstring(
                            out_err_json,
                            "serialize_error",
                            &format!("failed to encode response JSON: {e}"),
                        );
                        return TOFU_HARNESS_ERR_ENGINE;
                    }
                };
                match CString::new(encoded) {
                    Ok(cs) => {
                        unsafe {
                            *out_resp_json = cs.into_raw();
                        }
                        TOFU_HARNESS_OK
                    }
                    Err(e) => {
                        write_err_cstring(
                            out_err_json,
                            "nul_byte",
                            &format!("response contained NUL byte: {e}"),
                        );
                        TOFU_HARNESS_ERR_ENGINE
                    }
                }
            }
            Err(err) => {
                write_err_cstring(out_err_json, err.error_code(), &err.to_string());
                match err {
                    HarnessError::InvalidArgument(_)
                    | HarnessError::Json(_)
                    | HarnessError::SqlError(_)
                    | HarnessError::SqlAuthorizerDenied(_) => TOFU_HARNESS_ERR_INVALID_ARG,
                    _ => TOFU_HARNESS_ERR_ENGINE,
                }
            }
        }
    }));

    match res {
        Ok(code) => code,
        Err(_) => {
            write_err_cstring(out_err_json, "panic", "internal panic caught at FFI boundary");
            TOFU_HARNESS_ERR_PANIC
        }
    }
}

/// Frees a NUL-terminated string allocated by [`tofu_harness_exec_json`].
///
/// Passing a null pointer is a safe no-op.
///
/// # Safety
/// - `ptr` must be either null or a pointer previously returned via `out_resp_json`
///   or `out_err_json` from [`tofu_harness_exec_json`], freed at most once.
#[no_mangle]
pub unsafe extern "C" fn tofu_harness_free_string(ptr: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() {
            let _ = unsafe { CString::from_raw(ptr) };
        }
    }));
}

fn write_err_cstring(out_err_json: *mut *mut c_char, code: &str, message: &str) {
    if out_err_json.is_null() {
        return;
    }
    let payload = json!({
        "error": {
            "code": code,
            "message": message,
        }
    })
    .to_string();
    let sanitized = payload.replace('\0', "");
    if let Ok(cs) = CString::new(sanitized) {
        unsafe {
            *out_err_json = cs.into_raw();
        }
    }
}

// ============================================================================
// JSON Dispatch Table (Covering Every HarnessDb Capability)
// ============================================================================

#[derive(Deserialize)]
struct ScopeOnlyReq {
    scope: Scope,
}

#[derive(Deserialize)]
struct CreateSessionFfiReq {
    scope: Scope,
    #[serde(flatten)]
    request: CreateSessionRequest,
}

#[derive(Deserialize)]
struct SessionIdFfiReq {
    scope: Scope,
    session_id: String,
}

#[derive(Deserialize)]
struct ForkBranchFfiReq {
    scope: Scope,
    session_id: String,
    from_branch: String,
    new_branch: String,
    #[serde(default)]
    metadata: Value,
}

#[derive(Deserialize)]
struct BranchFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
}

#[derive(Deserialize)]
struct DeleteBranchFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    expected_generation: u64,
}

#[derive(Deserialize)]
struct DiffBranchesFfiReq {
    scope: Scope,
    session_id: String,
    base_branch: String,
    target_branch: String,
}

#[derive(Deserialize)]
struct MergeBranchFfiReq {
    scope: Scope,
    session_id: String,
    src_branch: String,
    dst_branch: String,
    #[serde(default)]
    policy: ConflictPolicy,
}

#[derive(Deserialize)]
struct CommitFrameFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    frame: ExecutionFrame,
}

#[derive(Deserialize)]
struct GetStepFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    step_id: String,
}

#[derive(Deserialize)]
struct ListStepsFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    #[serde(default)]
    from_ordinal: u64,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct ReadContextFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    #[serde(default)]
    cursor: Option<ContextCursor>,
}

#[derive(Deserialize)]
struct CompactHistoryFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    up_to_ordinal: u64,
    summary_content: String,
}

#[derive(Deserialize)]
struct UpsertMemoryFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    memory: MemoryUpsert,
}

#[derive(Deserialize)]
struct DeleteMemoryFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    memory_id: String,
}

#[derive(Deserialize)]
struct SearchMemoryFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    query: HybridQuery,
}

#[derive(Deserialize)]
struct PutCheckpointFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    #[serde(default)]
    checkpoint: CheckpointInput,
}

#[derive(Deserialize)]
struct GetCheckpointFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    #[serde(default)]
    checkpoint_id: Option<String>,
}

#[derive(Deserialize)]
struct ListCheckpointsFfiReq {
    scope: Scope,
    session_id: String,
    branch: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct TimeTravelForkFfiReq {
    scope: Scope,
    session_id: String,
    checkpoint_id: String,
    new_branch: String,
}

#[derive(Deserialize)]
struct PutArtifactFfiReq {
    scope: Scope,
    data_base64: String,
    mime_type: String,
    #[serde(default)]
    metadata: Value,
}

#[derive(Deserialize)]
struct GetArtifactFfiReq {
    scope: Scope,
    artifact_id: String,
}

#[derive(Deserialize)]
struct BackupFfiReq {
    backup_dir: String,
}

#[derive(Deserialize)]
struct CloudPullBranchFfiReq {
    scope: Scope,
    session_id: String,
    remote_branch: String,
    local_branch: String,
    #[serde(flatten)]
    store: CloudStoreTargetSpec,
}

#[cfg(feature = "sql")]
#[derive(Deserialize)]
struct SqlQueryFfiReq {
    scope: Scope,
    sql: String,
    #[serde(default)]
    params: Vec<Value>,
}

fn dispatch_ffi_op(db: &HarnessDb, op: &str, req_json: &str) -> Result<Value> {
    match op {
        "create_session" => {
            let r: CreateSessionFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.create_session(&r.scope, r.request)?)?)
        }
        "get_session" => {
            let r: SessionIdFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.get_session(&r.scope, &r.session_id)?)?)
        }
        "list_sessions" => {
            let r: ScopeOnlyReq = serde_json::from_str(req_json)?;
            Ok(json!({ "sessions": db.list_sessions(&r.scope)? }))
        }
        "delete_session" => {
            let r: SessionIdFfiReq = serde_json::from_str(req_json)?;
            db.delete_session(&r.scope, &r.session_id)?;
            Ok(json!({ "deleted": true }))
        }
        "fork_branch" => {
            let r: ForkBranchFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.fork_branch(
                &r.scope,
                &r.session_id,
                &r.from_branch,
                &r.new_branch,
                r.metadata,
            )?)?)
        }
        "get_branch" => {
            let r: BranchFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.get_branch(&r.scope, &r.session_id, &r.branch)?)?)
        }
        "list_branches" => {
            let r: SessionIdFfiReq = serde_json::from_str(req_json)?;
            Ok(json!({ "branches": db.list_branches(&r.scope, &r.session_id)? }))
        }
        "delete_branch" => {
            let r: DeleteBranchFfiReq = serde_json::from_str(req_json)?;
            db.delete_branch(&r.scope, &r.session_id, &r.branch, r.expected_generation)?;
            Ok(json!({ "deleted": true }))
        }
        "diff_branches" => {
            let r: DiffBranchesFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.diff_branches(
                &r.scope,
                &r.session_id,
                &r.base_branch,
                &r.target_branch,
            )?)?)
        }
        "merge_branch" => {
            let r: MergeBranchFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.merge_branch(
                &r.scope,
                &r.session_id,
                &r.src_branch,
                &r.dst_branch,
                r.policy,
            )?)?)
        }
        "commit_frame" => {
            let r: CommitFrameFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.commit_frame(
                &r.scope,
                &r.session_id,
                &r.branch,
                r.frame,
            )?)?)
        }
        "get_step" => {
            let r: GetStepFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.get_step(
                &r.scope,
                &r.session_id,
                &r.branch,
                &r.step_id,
            )?)?)
        }
        "list_steps" => {
            let r: ListStepsFfiReq = serde_json::from_str(req_json)?;
            Ok(json!({
                "steps": db.list_steps(&r.scope, &r.session_id, &r.branch, r.from_ordinal, r.limit)?
            }))
        }
        "read_context_since" => {
            let r: ReadContextFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.read_context_since(
                &r.scope,
                &r.session_id,
                &r.branch,
                r.cursor,
            )?)?)
        }
        "recover_frontier" => {
            let r: BranchFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(
                db.recover_frontier(&r.scope, &r.session_id, &r.branch)?,
            )?)
        }
        "compact_history" => {
            let r: CompactHistoryFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.compact_history(
                &r.scope,
                &r.session_id,
                &r.branch,
                r.up_to_ordinal,
                r.summary_content,
            )?)?)
        }
        "upsert_memory" => {
            let r: UpsertMemoryFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.upsert_memory(
                &r.scope,
                &r.session_id,
                &r.branch,
                r.memory,
            )?)?)
        }
        "delete_memory" => {
            let r: DeleteMemoryFfiReq = serde_json::from_str(req_json)?;
            let deleted = db.delete_memory(&r.scope, &r.session_id, &r.branch, &r.memory_id)?;
            Ok(json!({ "deleted": deleted }))
        }
        "search_memory" => {
            let r: SearchMemoryFfiReq = serde_json::from_str(req_json)?;
            Ok(json!({
                "hits": db.search_memory(&r.scope, &r.session_id, &r.branch, &r.query)?
            }))
        }
        "put_checkpoint" => {
            let r: PutCheckpointFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.put_checkpoint(
                &r.scope,
                &r.session_id,
                &r.branch,
                r.checkpoint,
            )?)?)
        }
        "get_checkpoint" => {
            let r: GetCheckpointFfiReq = serde_json::from_str(req_json)?;
            Ok(json!({
                "checkpoint": db.get_checkpoint(
                    &r.scope,
                    &r.session_id,
                    &r.branch,
                    r.checkpoint_id.as_deref()
                )?
            }))
        }
        "list_checkpoints" => {
            let r: ListCheckpointsFfiReq = serde_json::from_str(req_json)?;
            Ok(json!({
                "checkpoints": db.list_checkpoints(&r.scope, &r.session_id, &r.branch, r.limit)?
            }))
        }
        "time_travel_fork" => {
            let r: TimeTravelForkFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.time_travel_fork(
                &r.scope,
                &r.session_id,
                &r.checkpoint_id,
                &r.new_branch,
            )?)?)
        }
        "put_artifact" => {
            let r: PutArtifactFfiReq = serde_json::from_str(req_json)?;
            let raw = base64::engine::general_purpose::STANDARD
                .decode(&r.data_base64)
                .map_err(|e| HarnessError::InvalidArgument(format!("invalid data_base64: {e}")))?;
            Ok(serde_json::to_value(db.put_artifact(
                &r.scope,
                &raw,
                &r.mime_type,
                r.metadata,
            )?)?)
        }
        "get_artifact" => {
            let r: GetArtifactFfiReq = serde_json::from_str(req_json)?;
            let art = db.get_artifact_ref(&r.scope, &r.artifact_id)?;
            let raw = db.get_artifact(&r.scope, &r.artifact_id)?;
            Ok(json!({
                "artifact": art,
                "data_base64": base64::engine::general_purpose::STANDARD.encode(&raw),
            }))
        }
        "checkpoint_storage" => Ok(serde_json::to_value(db.checkpoint_storage()?)?),
        "collect_garbage" => Ok(serde_json::to_value(db.collect_garbage()?)?),
        "backup_incremental" => {
            let r: BackupFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(db.backup_incremental(&r.backup_dir)?)?)
        }
        "maintenance.stats" => Ok(serde_json::to_value(db.maintenance_stats())?),
        "cloud.push" => {
            let target: CloudStoreTargetSpec = serde_json::from_str(req_json)?;
            let store = open_object_store_from_spec(target)?;
            Ok(serde_json::to_value(db.push_cloud(store.as_ref())?)?)
        }
        "cloud.pull_branch" => {
            let r: CloudPullBranchFfiReq = serde_json::from_str(req_json)?;
            let store = open_object_store_from_spec(r.store)?;
            Ok(serde_json::to_value(db.pull_branch_from_cloud(
                store.as_ref(),
                r.scope,
                &r.session_id,
                &r.remote_branch,
                &r.local_branch,
            )?)?)
        }
        #[cfg(feature = "sql")]
        "sql.query" => {
            let r: SqlQueryFfiReq = serde_json::from_str(req_json)?;
            Ok(serde_json::to_value(
                db.query_sql(r.scope, &r.sql, &r.params)?,
            )?)
        }
        #[cfg(not(feature = "sql"))]
        "sql.query" => Err(HarnessError::InvalidArgument(
            "SQL analytics feature is disabled in this build".into(),
        )),
        unknown => Err(HarnessError::InvalidArgument(format!(
            "unknown FFI operation '{unknown}'"
        ))),
    }
}
