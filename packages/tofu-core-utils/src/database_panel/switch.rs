//! Pure-Rust backend switch validation, planning, migration state transitions, and artifact helpers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::util::{
    format_with_commas, json_as_i64, json_str_or_empty, json_to_py_str, json_truthy, opt_bool,
    opt_f64, opt_str, py_repr_str, resolve_path_like_python, run_command_with_timeout,
    switch_error, tail_chars, truncate_prefix_chars,
};

const CHECKPOINT_NAME: &str = "tofudb-import-checkpoint.json";
const PROGRESS_NAME: &str = "tofudb-import-progress.json";
const SOURCE_COPY_DIR: &str = "migration";
const SOURCE_COPY_NAME: &str = "tofudb-migration-source.sqlite3";
const EMPTY_AUTHORITY_MAX_BYTES: u64 = 256 * 1024;

const JOB_SNAPSHOT_KEYS: &[&str] = &[
    "id",
    "state",
    "phase",
    "startedAt",
    "finishedAt",
    "error",
    "resumeSupported",
    "cancelRequested",
    "writesPaused",
    "restartRequired",
];

fn authority_uuid_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"authority_uuid=([0-9a-fA-F-]{36})").expect("valid authority_uuid regex")
    })
}

fn migration_source_copy_path(data_root: &Path) -> PathBuf {
    data_root.join(SOURCE_COPY_DIR).join(SOURCE_COPY_NAME)
}

fn remove_migration_source_inner(data_root: &Path) {
    let copy = migration_source_copy_path(data_root);
    let base = copy.to_string_lossy();
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{base}{suffix}"));
    }
    if let Some(parent) = copy.parent() {
        let _ = fs::remove_dir(parent);
    }
}

fn is_empty_authority_inner(path: &Path, has_data: bool) -> bool {
    if !path.is_dir() || has_data {
        return false;
    }
    let mut total: u64 = 0;
    for entry_res in WalkDir::new(path) {
        let Ok(entry) = entry_res else {
            return false;
        };
        if entry.file_type().is_dir() {
            continue;
        }
        let Ok(meta) = fs::metadata(entry.path()) else {
            return false;
        };
        total = total.saturating_add(meta.len());
        if total > EMPTY_AUTHORITY_MAX_BYTES {
            return false;
        }
    }
    true
}

/// Resolve an authority-returned path (absolute, or relative to `data_root` / `repo_root`).
pub(crate) fn op_resolve_authority_path(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = opt_str(payload, "raw").unwrap_or("");
    let path = Path::new(raw);
    if path.is_absolute() {
        return Ok(Value::String(raw.to_owned()));
    }
    let data_root = opt_str(payload, "data_root").unwrap_or("");
    let repo_root = opt_str(payload, "repo_root").unwrap_or("");
    for base in [data_root, repo_root] {
        let candidate = Path::new(base).join(path);
        if candidate.exists() {
            return Ok(Value::String(
                resolve_path_like_python(&candidate)
                    .to_string_lossy()
                    .into_owned(),
            ));
        }
    }
    let fallback = Path::new(data_root).join(path);
    Ok(Value::String(
        resolve_path_like_python(&fallback)
            .to_string_lossy()
            .into_owned(),
    ))
}

/// Check whether `path` is an init-only authority safe to re-initialize (<= 256 KiB, no data).
pub(crate) fn op_is_empty_authority(payload: &Value) -> CoreUtilsResult<Value> {
    let path = Path::new(opt_str(payload, "path").unwrap_or(""));
    let has_data = opt_bool(payload, "has_data").unwrap_or(false);
    Ok(Value::Bool(is_empty_authority_inner(path, has_data)))
}

/// Build the `switch.describe` summary payload from an `engine_status` snapshot.
pub(crate) fn op_describe(payload: &Value) -> CoreUtilsResult<Value> {
    let empty = Map::new();
    let engine = payload
        .get("engine")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let full = opt_bool(payload, "full").unwrap_or(false);
    let tofudb_has_data = payload.get("tofudb_has_data").and_then(Value::as_bool);

    let sqlite_db = root.join("tofu.db");
    let authority_dir = root.join("tofudb-authority");
    let sqlite_bytes: u64 = if sqlite_db.is_file() {
        fs::metadata(&sqlite_db).map_or(0, |m| m.len())
    } else {
        0
    };

    let engines = engine
        .get("engines")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut sqlite_obj = engines
        .get("sqlite")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if full {
        sqlite_obj.insert("hasData".into(), json!(sqlite_bytes > 0));
    }
    sqlite_obj.insert("dataBytes".into(), json!(sqlite_bytes));

    let mut tofudb_obj = engines
        .get("tofudb")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(hd) = tofudb_has_data.filter(|_| full) {
        tofudb_obj.insert("hasData".into(), json!(hd));
    }
    tofudb_obj.insert(
        "authorityPath".into(),
        json!(authority_dir.to_string_lossy()),
    );

    let current = engine.get("backend").cloned().unwrap_or(Value::Null);
    Ok(json!({
        "current": current,
        "sqlite": Value::Object(sqlite_obj),
        "tofudb": Value::Object(tofudb_obj),
    }))
}

/// Project public job fields from internal `_migration_job` state (never exposing `process`).
pub(crate) fn op_job_snapshot(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(job) = payload.get("job").and_then(Value::as_object) else {
        return Ok(Value::Null);
    };
    let mut snap = Map::new();
    for &key in JOB_SNAPSHOT_KEYS {
        let val = job.get(key).cloned().unwrap_or(Value::Bool(false));
        snap.insert(key.to_owned(), val);
    }
    let progress = job
        .get("progress")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    snap.insert("progress".into(), Value::Object(progress));
    Ok(Value::Object(snap))
}

/// Plan `cancel_migration` action and response payload, or raise `SwitchError('no_migration', ...)`.
pub(crate) fn op_plan_cancel(payload: &Value) -> CoreUtilsResult<Value> {
    let has_job = opt_bool(payload, "has_job").unwrap_or(false);
    let data_root = Path::new(opt_str(payload, "data_root").unwrap_or(""));

    if !has_job {
        if !data_root.join(CHECKPOINT_NAME).is_file() {
            return Err(switch_error(
                "no_migration",
                "no database migration is available",
            ));
        }
        return Ok(json!({
            "action": "discard",
            "response": {"cancelled": true, "state": "discarded"},
        }));
    }

    let state = opt_str(payload, "job_state").unwrap_or("");
    if matches!(state, "cancelled" | "failed") {
        return Ok(json!({
            "action": "noop",
            "response": {"cancelled": false, "state": state},
        }));
    }
    if state == "done" {
        return Ok(json!({
            "action": "cancel_completed",
            "response": {"cancelled": true, "state": "cancelling"},
        }));
    }
    Ok(json!({
        "action": "cancel_running",
        "response": {"cancelled": true, "state": "cancelling"},
    }))
}

/// Compute normalized progress patch for `_set_progress`.
pub(crate) fn op_apply_progress(payload: &Value) -> CoreUtilsResult<Value> {
    let mut patch = Map::new();
    let job_phase = opt_str(payload, "phase").map(ToOwned::to_owned);
    if let Some(ref p) = job_phase {
        patch.insert("phase".into(), json!(p));
    }
    if let Some(pct) = opt_f64(payload, "percent") {
        let clamped = if pct.is_nan() {
            0.0
        } else {
            pct.clamp(0.0, 100.0)
        };
        patch.insert("percent".into(), json!(clamped));
    }
    if let Some(msg) = opt_str(payload, "message") {
        patch.insert("message".into(), json!(msg));
    }
    if let Some(domain) = opt_str(payload, "domain") {
        patch.insert("domain".into(), json!(domain));
    }
    if let Some(rows) = json_as_i64(payload.get("rows")) {
        patch.insert("rows".into(), json!(rows));
    }
    if let Some(total) = json_as_i64(payload.get("total")) {
        patch.insert("total".into(), json!(total));
    }
    patch.insert(
        "updatedAt".into(),
        json!(opt_f64(payload, "now").unwrap_or(0.0)),
    );

    Ok(json!({
        "job_phase": job_phase,
        "progress_patch": Value::Object(patch),
    }))
}

/// Remove migration-owned artifacts (target authority dir, checkpoint, progress, source copy).
pub(crate) fn op_cleanup_artifacts(payload: &Value) -> CoreUtilsResult<Value> {
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let authority = root.join("tofudb-authority");
    if authority.is_dir() {
        let _ = fs::remove_dir_all(&authority);
    }
    let _ = fs::remove_file(root.join(CHECKPOINT_NAME));
    let _ = fs::remove_file(root.join(PROGRESS_NAME));
    remove_migration_source_inner(root);
    Ok(Value::Null)
}

/// Read the JSON import progress file; returns `null` if missing, unreadable, or non-object.
pub(crate) fn op_read_import_progress(payload: &Value) -> CoreUtilsResult<Value> {
    let path = Path::new(opt_str(payload, "path").unwrap_or(""));
    let Ok(raw) = fs::read_to_string(path) else {
        return Ok(Value::Null);
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(val) if val.is_object() => Ok(val),
        _ => Ok(Value::Null),
    }
}

fn parse_progress_int(val: Option<&Value>) -> Option<i64> {
    if !json_truthy(val) {
        return Some(0);
    }
    json_as_i64(val)
}

/// Compute percent and human-readable message from an import progress JSON object.
pub(crate) fn op_format_import_progress(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(obj) = payload.get("value").and_then(Value::as_object) else {
        return Ok(Value::Null);
    };
    let (Some(raw_idx), Some(raw_dom), Some(raw_rows), Some(raw_total)) = (
        parse_progress_int(obj.get("index")),
        parse_progress_int(obj.get("domains")),
        parse_progress_int(obj.get("rows")),
        parse_progress_int(obj.get("total")),
    ) else {
        return Ok(Value::Null);
    };

    let index = raw_idx.max(0);
    let domains = raw_dom.max(1);
    let rows = raw_rows.max(0);
    let total = raw_total.max(0);

    let mut fraction = if total > 0 {
        (rows as f64 / total as f64).min(1.0)
    } else {
        0.0
    };
    if json_truthy(obj.get("complete")) {
        fraction = 1.0;
    }
    let percent = 15.0 + 75.0 * ((index as f64 + fraction) / domains as f64);
    let domain = json_str_or_empty(obj.get("domain"));
    let mut message = format!("Importing {domain}");
    if total > 0 {
        message.push_str(&format!(
            " ({}/{} rows)",
            format_with_commas(rows as u64),
            format_with_commas(total as u64)
        ));
    } else if rows > 0 {
        message.push_str(&format!(" ({} rows)", format_with_commas(rows as u64)));
    }

    Ok(json!({
        "phase": "import",
        "percent": percent,
        "message": message,
        "domain": domain,
        "rows": rows,
        "total": total,
    }))
}

fn walk_target_authority_uuid(node: &Value) -> Option<String> {
    match node {
        Value::Object(map) => {
            for (k, v) in map {
                if k == "target_authority_uuid" {
                    if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                        return Some(s.to_owned());
                    }
                }
                if let Some(found) = walk_target_authority_uuid(v) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for item in items {
                if let Some(found) = walk_target_authority_uuid(item) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Recover `target_authority_uuid` recursively from a resume checkpoint JSON file.
pub(crate) fn op_uuid_from_checkpoint(payload: &Value) -> CoreUtilsResult<Value> {
    let path = Path::new(opt_str(payload, "checkpoint_path").unwrap_or(""));
    let text = fs::read_to_string(path).map_err(|_| {
        switch_error(
            "resume_unsupported",
            "migration checkpoint is unreadable: OSError",
        )
    })?;
    let parsed: Value = serde_json::from_str(&text).map_err(|_| {
        switch_error(
            "resume_unsupported",
            "migration checkpoint is unreadable: JSONDecodeError",
        )
    })?;
    let Some(uuid) = walk_target_authority_uuid(&parsed) else {
        return Err(switch_error(
            "resume_unsupported",
            "migration checkpoint carries no target authority identity",
        ));
    };
    Ok(Value::String(uuid))
}

/// Remove only the migration-owned SQLite snapshot copy (and `-wal`/`-shm` + empty parent dir).
pub(crate) fn op_remove_migration_source(payload: &Value) -> CoreUtilsResult<Value> {
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    remove_migration_source_inner(root);
    Ok(Value::Null)
}

/// Copy verified backup (and optional `-wal`/`-shm` sidecars) into the migration-owned path.
pub(crate) fn op_copy_snapshot(payload: &Value) -> CoreUtilsResult<Value> {
    let source_str = opt_str(payload, "source").unwrap_or("");
    let dest_str = opt_str(payload, "destination").unwrap_or("");
    let dest_path = Path::new(dest_str);
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    }
    for suffix in ["", "-wal", "-shm"] {
        let part = PathBuf::from(format!("{source_str}{suffix}"));
        if !part.is_file() {
            continue;
        }
        let target = PathBuf::from(format!("{dest_str}{suffix}"));
        let _ = fs::remove_file(&target);
        let reflink_ok = Command::new("cp")
            .args(["--reflink=auto", "--"])
            .arg(&part)
            .arg(&target)
            .output()
            .is_ok_and(|out| out.status.success());
        if !reflink_ok {
            fs::copy(&part, &target).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
        }
    }
    Ok(Value::Null)
}

/// Validate `settle_source` output; clean up copy and raise `SwitchError('settle_failed', ...)` if unsettled.
pub(crate) fn op_validate_settlement(payload: &Value) -> CoreUtilsResult<Value> {
    let empty = Map::new();
    let settlement = payload
        .get("settlement")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let after = settlement
        .get("after")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let remaining: i64 = [
        "runningAttempts",
        "runningConversationAttempts",
        "runningTurns",
        "projectionCheckpoints",
    ]
    .into_iter()
    .map(|name| json_as_i64(after.get(name)).unwrap_or(0))
    .sum();

    if settlement.get("ok") != Some(&Value::Bool(true)) || remaining != 0 {
        let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
        remove_migration_source_inner(root);
        return Err(switch_error(
            "settle_failed",
            "the migration snapshot still holds running turns; retry after they finish",
        ));
    }
    Ok(Value::Bool(true))
}

/// Build the resumable job descriptor if checkpoint, bound snapshot, and authority dir all exist.
pub(crate) fn op_resumable_job(payload: &Value) -> CoreUtilsResult<Value> {
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let checkpoint = root.join(CHECKPOINT_NAME);
    let copy = migration_source_copy_path(root);
    let authority = root.join("tofudb-authority");

    if !(checkpoint.is_file() && copy.is_file() && authority.is_dir()) {
        return Ok(Value::Null);
    }

    Ok(json!({
        "id": "resumable",
        "state": "resumable",
        "phase": "import",
        "startedAt": 0.0,
        "finishedAt": 0.0,
        "error": "",
        "resumeSupported": true,
        "cancelRequested": false,
        "writesPaused": false,
        "restartRequired": false,
        "progress": {
            "phase": "import",
            "percent": 15,
            "message": "Resume the interrupted migration",
            "domain": "",
            "rows": 0,
            "total": 0,
        },
    }))
}

/// Decide whether `_run_migration` resumes a bound checkpoint or discards a stale journal.
pub(crate) fn op_migration_init_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let checkpoint = root.join(CHECKPOINT_NAME);
    let copy = migration_source_copy_path(root);
    let authority = root.join("tofudb-authority");

    if checkpoint.is_file() && copy.is_file() && authority.is_dir() {
        return Ok(json!({
            "resuming": true,
            "source": copy.to_string_lossy(),
            "stale_cleaned": false,
        }));
    }

    let mut stale_cleaned = false;
    if checkpoint.is_file() {
        stale_cleaned = true;
        let _ = fs::remove_file(&checkpoint);
        remove_migration_source_inner(root);
        if authority.is_dir() {
            let _ = fs::remove_dir_all(&authority);
        }
    }

    Ok(json!({
        "resuming": false,
        "source": "",
        "stale_cleaned": stale_cleaned,
    }))
}

/// Validate `system.backup` summary returned during migration snapshot creation.
pub(crate) fn op_validate_backup_summary(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(summary) = payload.get("summary").and_then(Value::as_object) else {
        return Err(switch_error(
            "snapshot_failed",
            "verified backup returned an invalid result",
        ));
    };
    if summary.get("ok") != Some(&Value::Bool(true)) || !json_truthy(summary.get("backup")) {
        return Err(switch_error(
            "snapshot_failed",
            "verified backup returned an invalid result",
        ));
    }
    Ok(json!({
        "backup_raw": json_str_or_empty(summary.get("backup")),
        "bytes": json_as_i64(summary.get("bytes")).unwrap_or(0),
    }))
}

/// Decide whether the TofuDB authority directory is absent, empty-initialized, or holds user data.
pub(crate) fn op_target_init_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let authority = root.join("tofudb-authority");
    let has_data = opt_bool(payload, "has_data").unwrap_or(false);

    let authority_present =
        authority.is_dir() && fs::read_dir(&authority).is_ok_and(|mut it| it.next().is_some());

    if !authority_present {
        return Ok(json!({"action": "init"}));
    }
    if is_empty_authority_inner(&authority, has_data) {
        fs::remove_dir_all(&authority).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
        return Ok(json!({"action": "reinit"}));
    }
    Err(switch_error(
        "authority_not_empty",
        "a TofuDB authority with user content already exists",
    ))
}

fn parse_init_output_inner(rc: i64, stdout: &str, stderr: &str) -> CoreUtilsResult<String> {
    if rc != 0 {
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(switch_error(
            "init_failed",
            format!(
                "tofu-db init failed: {}",
                truncate_prefix_chars(detail, 300)
            ),
        ));
    }
    let Some(caps) = authority_uuid_regex().captures(stdout) else {
        return Err(switch_error(
            "init_failed",
            "tofu-db init reported no authority_uuid",
        ));
    };
    Ok(caps[1].to_owned())
}

/// Validate `tofu-db init` exit status and extract `authority_uuid`.
pub(crate) fn op_parse_init_output(payload: &Value) -> CoreUtilsResult<Value> {
    let rc = json_as_i64(payload.get("returncode")).unwrap_or(1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let stderr = opt_str(payload, "stderr").unwrap_or("");
    Ok(Value::String(parse_init_output_inner(rc, stdout, stderr)?))
}

/// Check target authority directory state, run `tofu-db init`, and return its `authority_uuid`.
pub(crate) fn op_init_authority(payload: &Value) -> CoreUtilsResult<Value> {
    let _ = op_target_init_plan(payload)?;
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let authority = root.join("tofudb-authority");
    let auth_str = authority.to_string_lossy().into_owned();
    let binary = opt_str(payload, "binary").unwrap_or("");
    let timeout_s = opt_f64(payload, "timeout_s").unwrap_or(300.0);
    let out = run_command_with_timeout(binary, &["init", "--data-dir", &auth_str], timeout_s)
        .map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    let uuid = parse_init_output_inner(out.returncode, &out.stdout, &out.stderr)?;
    Ok(Value::String(uuid))
}

/// Build the offline importer argv and bulk-lane environment map, removing any stale progress file.
pub(crate) fn op_build_import_command(payload: &Value) -> CoreUtilsResult<Value> {
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let checkpoint = root.join(CHECKPOINT_NAME);
    let progress = root.join(PROGRESS_NAME);
    let authority = root.join("tofudb-authority");
    let log_path = root.join("tofudb-import.log");

    let _ = fs::remove_file(&progress);

    let python_exe = opt_str(payload, "python_exe").unwrap_or("python3");
    let source = opt_str(payload, "source").unwrap_or("");
    let binary = opt_str(payload, "binary").unwrap_or("");
    let owner_str = payload
        .get("owner_id")
        .map_or_else(|| "1".to_owned(), json_to_py_str);
    let tenant_str = if json_truthy(payload.get("tenant_id")) {
        payload
            .get("tenant_id")
            .map_or_else(|| "1".to_owned(), json_to_py_str)
    } else {
        "1".to_owned()
    };
    let batch_rows = payload
        .get("batch_rows")
        .map_or_else(|| "1000".to_owned(), json_to_py_str);

    let mut command = vec![
        python_exe.to_owned(),
        "-m".to_owned(),
        "lib.storage.tofudb_migration.tofudb_migration_import".to_owned(),
        "--source".to_owned(),
        source.to_owned(),
        "--checkpoint".to_owned(),
        checkpoint.to_string_lossy().into_owned(),
        "--binary".to_owned(),
        binary.to_owned(),
        "--target".to_owned(),
        authority.to_string_lossy().into_owned(),
        "--owner-id".to_owned(),
        owner_str,
        "--tenant-id".to_owned(),
        tenant_str,
        "--batch-rows".to_owned(),
        batch_rows,
    ];
    if let Some(uuid) = opt_str(payload, "authority_uuid").filter(|u| !u.is_empty()) {
        command.push("--authority-uuid".to_owned());
        command.push(uuid.to_owned());
    }
    command.push("--progress-file".to_owned());
    command.push(progress.to_string_lossy().into_owned());

    let mut env_map = payload
        .get("base_env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (k, v) in [
        ("TOFU_MIGRATION_SKIP_ROW_VERIFY", "1"),
        ("TOFU_DB_PAYLOAD_SEGMENT_CACHE_BYTES", "4294967296"),
        ("TOFU_DB_CHECKPOINT_MATERIALIZE_BATCH_BYTES", "67108864"),
    ] {
        env_map
            .entry(k.to_owned())
            .or_insert_with(|| Value::String(v.to_owned()));
    }

    Ok(json!({
        "command": command,
        "env": Value::Object(env_map),
        "log_path": log_path.to_string_lossy(),
    }))
}

/// Evaluate importer subprocess exit code and read bounded log tail on failure.
pub(crate) fn op_eval_import_exit(payload: &Value) -> CoreUtilsResult<Value> {
    let rc = json_as_i64(payload.get("returncode")).unwrap_or(1);
    if rc == 0 {
        return Ok(json!({"ok": true}));
    }
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let resume_supported = root.join(CHECKPOINT_NAME).is_file();
    let tail = fs::read(root.join("tofudb-import.log"))
        .map(|bytes| tail_chars(&String::from_utf8_lossy(&bytes), 600))
        .unwrap_or_default();
    Ok(json!({
        "ok": false,
        "resume_supported": resume_supported,
        "code": "import_failed",
        "message": format!("migration import exited {rc}: {tail}"),
    }))
}

fn eval_verify_output_inner(rc: i64, stdout: &str, stderr: &str) -> CoreUtilsResult<bool> {
    let verdict = format!("{stdout}{stderr}");
    if rc != 0 || !verdict.contains("verdict=ok") || !verdict.contains("missing_blocks=0") {
        return Err(switch_error(
            "verify_failed",
            format!(
                "native verification refused the import: {}",
                tail_chars(&verdict, 400)
            ),
        ));
    }
    Ok(true)
}

/// Evaluate `tofu-db verify` output against `verdict=ok` and `missing_blocks=0`.
pub(crate) fn op_eval_verify_output(payload: &Value) -> CoreUtilsResult<Value> {
    let rc = json_as_i64(payload.get("returncode")).unwrap_or(1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let stderr = opt_str(payload, "stderr").unwrap_or("");
    Ok(Value::Bool(eval_verify_output_inner(rc, stdout, stderr)?))
}

/// Run `tofu-db verify --data-dir <authority>` and validate `verdict=ok` + `missing_blocks=0`.
pub(crate) fn op_verify_authority(payload: &Value) -> CoreUtilsResult<Value> {
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let authority = root.join("tofudb-authority");
    let auth_str = authority.to_string_lossy().into_owned();
    let binary = opt_str(payload, "binary").unwrap_or("");
    let timeout_s = opt_f64(payload, "timeout_s").unwrap_or(14_400.0);
    let out = run_command_with_timeout(binary, &["verify", "--data-dir", &auth_str], timeout_s)
        .map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    Ok(Value::Bool(eval_verify_output_inner(
        out.returncode,
        &out.stdout,
        &out.stderr,
    )?))
}

/// Retire resume journal, progress file, and bound snapshot after verified migration completion.
pub(crate) fn op_retire_migration_artifacts(payload: &Value) -> CoreUtilsResult<Value> {
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let _ = fs::remove_file(root.join(CHECKPOINT_NAME));
    let _ = fs::remove_file(root.join(PROGRESS_NAME));
    remove_migration_source_inner(root);
    Ok(Value::Null)
}

/// Build terminal job & progress state patches (`done` | `cancelled` | `failed`).
pub(crate) fn op_job_transition(payload: &Value) -> CoreUtilsResult<Value> {
    let event = opt_str(payload, "event").unwrap_or("");
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    match event {
        "done" => Ok(json!({
            "job_patch": {
                "switched": true,
                "state": "done",
                "phase": "done",
                "restartRequired": true,
                "finishedAt": now,
            },
            "progress_patch": {
                "phase": "done",
                "percent": 100.0,
                "message": "Migration complete. Restart to activate TofuDB.",
                "updatedAt": now,
            },
        })),
        "cancelled" => {
            let mut job_patch = json!({
                "state": "cancelled",
                "phase": "cancelled",
                "error": "",
                "writesPaused": false,
                "restartRequired": false,
                "finishedAt": now,
            });
            if let Some(obj) = job_patch
                .as_object_mut()
                .filter(|_| opt_bool(payload, "set_cancel_requested").unwrap_or(false))
            {
                obj.insert("cancelRequested".into(), json!(true));
            }
            Ok(json!({
                "job_patch": job_patch,
                "progress_patch": {
                    "phase": "cancelled",
                    "percent": 0.0,
                    "message": "Migration abandoned; SQLite writes resumed.",
                    "updatedAt": now,
                },
            }))
        }
        "failed" => {
            let code = opt_str(payload, "error_code").unwrap_or("Exception");
            let msg = opt_str(payload, "error_message").unwrap_or("");
            let error_text = format!("{code}: {}", truncate_prefix_chars(msg, 400));
            Ok(json!({
                "job_patch": {
                    "state": "failed",
                    "phase": "failed",
                    "error": error_text,
                    "writesPaused": false,
                    "restartRequired": false,
                    "finishedAt": now,
                    "resumeSupported": false,
                },
                "progress_patch": {
                    "phase": "failed",
                    "percent": 0.0,
                    "message": error_text,
                    "updatedAt": now,
                },
            }))
        }
        other => Err(CoreUtilsError::value_error(format!(
            "unknown migration transition event: {other}"
        ))),
    }
}

/// Validate target backend, active backend conflict, and in-flight migration state.
pub(crate) fn op_preflight(payload: &Value) -> CoreUtilsResult<Value> {
    let target = opt_str(payload, "target")
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if !matches!(target.as_str(), "sqlite" | "tofudb") {
        return Err(switch_error(
            "invalid_backend",
            format!("unknown backend: {}", py_repr_str(&target)),
        ));
    }
    let current = opt_str(payload, "current").unwrap_or("");
    if target == current {
        return Err(switch_error(
            "already_active",
            format!("{target} is already active"),
        ));
    }
    if let Some(job) = payload.get("job").and_then(Value::as_object) {
        let state = job.get("state").and_then(Value::as_str).unwrap_or("");
        if matches!(state, "running" | "cancelling") {
            return Err(switch_error(
                "migration_running",
                "a migration is already running",
            ));
        }
        if state == "done" {
            return Err(switch_error(
                "migration_completed",
                "the migration is complete; restart to activate it or abandon it",
            ));
        }
    }
    Ok(Value::String(target))
}

/// Plan the switch action (start migration job vs direct `.env` switch) or raise `SwitchError`.
pub(crate) fn op_plan_action(payload: &Value) -> CoreUtilsResult<Value> {
    let target = opt_str(payload, "target").unwrap_or("");
    let migrate = opt_bool(payload, "migrate").unwrap_or(false);
    let root = Path::new(opt_str(payload, "data_root").unwrap_or(""));
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    let desc = payload.get("description");
    let sqlite_has_data = json_truthy(
        desc.and_then(|d| d.get("sqlite"))
            .and_then(|s| s.get("hasData")),
    );
    let authority_ready = json_truthy(
        desc.and_then(|d| d.get("tofudb"))
            .and_then(|t| t.get("hasData")),
    );

    if target == "tofudb" {
        let checkpoint_exists = root.join(CHECKPOINT_NAME).is_file();
        if migrate && sqlite_has_data && (!authority_ready || checkpoint_exists) {
            let job_id = Uuid::new_v4().simple().to_string()[..12].to_owned();
            let job = json!({
                "id": job_id,
                "state": "running",
                "phase": "prepare",
                "startedAt": now,
                "finishedAt": 0.0,
                "error": "",
                "resumeSupported": false,
                "cancelRequested": false,
                "writesPaused": false,
                "restartRequired": false,
                "ownsTarget": false,
                "switched": false,
                "progress": {
                    "phase": "prepare",
                    "percent": 0,
                    "message": "Preparing the database migration",
                    "domain": "",
                    "rows": 0,
                    "total": 0,
                },
            });
            return Ok(json!({
                "action": "start_migration",
                "job": job,
                "response": {
                    "ok": true,
                    "backend": target,
                    "restartRequired": false,
                    "migration": "running",
                    "migrationId": job_id,
                    "notices": ["migration_then_restart"],
                },
            }));
        }
        if checkpoint_exists {
            return Err(switch_error(
                "migration_required",
                "a migration checkpoint exists; resume the migration before switching",
            ));
        }
        let mut notices: Vec<&str> = Vec::new();
        if authority_ready {
            notices.push("tofudb_authority_reused");
        } else if sqlite_has_data {
            return Err(switch_error(
                "migration_required",
                "existing SQLite data must be migrated before switching to TofuDB",
            ));
        }
        return Ok(json!({
            "action": "write_env",
            "backend": "tofudb",
            "response": {
                "ok": true,
                "backend": target,
                "restartRequired": true,
                "migration": "none",
                "notices": notices,
            },
        }));
    }

    let mut notices: Vec<&str> = Vec::new();
    if authority_ready {
        notices.push("tofudb_data_retained");
    }
    Ok(json!({
        "action": "write_env",
        "backend": "sqlite",
        "response": {
            "ok": true,
            "backend": target,
            "restartRequired": true,
            "migration": "none",
            "notices": notices,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preflight_validation_matrix() {
        let err = op_preflight(&json!({"target": "postgres", "current": "sqlite"})).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("invalid_backend"));
        assert!(err.message.contains("'postgres'"));

        let err = op_preflight(&json!({"target": "sqlite", "current": "sqlite"})).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("already_active"));

        let err = op_preflight(&json!({
            "target": "sqlite",
            "current": "tofudb",
            "job": {"state": "running"}
        }))
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("migration_running"));

        let ok = op_preflight(&json!({"target": "  TofuDB ", "current": "sqlite"})).unwrap();
        assert_eq!(ok, json!("tofudb"));
    }

    #[test]
    fn test_format_import_progress_and_snapshot() {
        let formatted = op_format_import_progress(&json!({
            "value": {
                "domain": "storage_events",
                "index": 2,
                "domains": 10,
                "rows": 4,
                "total": 10,
                "complete": false
            }
        }))
        .unwrap();
        assert_eq!(formatted["domain"], json!("storage_events"));
        assert_eq!(formatted["rows"], json!(4));
        assert_eq!(formatted["total"], json!(10));
        assert!((formatted["percent"].as_f64().unwrap() - 33.0).abs() < 1e-6);
        assert!(formatted["message"].as_str().unwrap().contains("4/10 rows"));

        let snap = op_job_snapshot(&json!({
            "job": {"id": "j1", "state": "running", "process": "ignored"}
        }))
        .unwrap();
        assert_eq!(snap["id"], json!("j1"));
        assert_eq!(snap["writesPaused"], json!(false));
        assert!(snap.get("process").is_none());
    }

    #[test]
    fn test_uuid_from_checkpoint_and_verify_output() {
        let dir = std::env::temp_dir().join(format!("tofu-dbp-sw-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let cp = dir.join("checkpoint.json");
        fs::write(
            &cp,
            r#"{"binding":{"target_authority_uuid":"abc-123","source_sha256":"ff"},"domains":[]}"#,
        )
        .unwrap();
        let recovered = op_uuid_from_checkpoint(&json!({
            "checkpoint_path": cp.to_string_lossy()
        }))
        .unwrap();
        assert_eq!(recovered, json!("abc-123"));

        fs::write(&cp, r#"{"domains":[]}"#).unwrap();
        let err = op_uuid_from_checkpoint(&json!({
            "checkpoint_path": cp.to_string_lossy()
        }))
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("resume_unsupported"));

        assert_eq!(
            op_eval_verify_output(&json!({
                "returncode": 0,
                "stdout": "verdict=ok missing_blocks=0",
                "stderr": ""
            }))
            .unwrap(),
            json!(true)
        );
        let err = op_eval_verify_output(&json!({
            "returncode": 0,
            "stdout": "verdict=ok missing_blocks=1",
            "stderr": ""
        }))
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("verify_failed"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_parse_init_output() {
        let uuid = op_parse_init_output(&json!({
            "returncode": 0,
            "stdout": "ok authority_uuid=12345678-1234-1234-1234-1234567890ab done\n",
            "stderr": ""
        }))
        .unwrap();
        assert_eq!(uuid, json!("12345678-1234-1234-1234-1234567890ab"));

        let err = op_parse_init_output(&json!({
            "returncode": 1,
            "stdout": "",
            "stderr": "permission denied"
        }))
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("init_failed"));
    }
}
