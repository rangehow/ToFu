//! Unified outbound LLM dispatch audit log (`logs/llm-audit/llm-audit-YYYY-MM-DD.jsonl`).
//!
//! Responsibility: record one compact, secret-free UTF-8 JSONL entry for every
//! physical outbound LLM request attempted by Tofu (main turns, fallbacks,
//! compaction, paper_panel_review / paper_novelty_audit, swarm subagents,
//! headless text / translation, and `/v1/*` compat routes), so any unexpected
//! provider or model usage can be attributed in one command (`tofu inspect-llm`)
//! without scraping conversations or guessing callers.
//!
//! Safety invariants:
//! - Best-effort telemetry: never panics, never blocks user work, never refuses
//!   an LLM call if logging fails (Design Principle 3).
//! - Zero secrets and zero prompt/response content: records carry only routing
//!   identities (`provider_id`, `credential_id`, `account_id`, `logical_model`,
//!   `wire_model`, `endpoint_host`), caller provenance (`caller`,
//!   `selection_reason`, `conversation_id`, `turn_id`, `trace_id`, `lineage`),
//!   status/classifier, token counts, estimated cost, and timing.
//! - Private files: `0700` directory, `0600` files, `O_NOFOLLOW | O_CLOEXEC`,
//!   exclusive `fs2` file lock on append, symlink/FIFO refusal on read/write.
//! - Hermetic in tests: [`record`] only writes when a logs directory has been
//!   explicitly initialized via [`init_logs_dir`] or `TOFU_LOGS_DIR`; tests
//!   without either never touch the checkout's `logs/` directory.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cost_engine::{normalize_usage, split_input_tokens};
use crate::json_store::open_regular_nofollow;
use crate::pricing::{compute_model_cost, default_pricing_data};

/// Subdirectory under `<logs_dir>` holding daily outbound LLM audit JSONL files.
pub const LLM_AUDIT_DIRNAME: &str = "llm-audit";

/// Daily retention window covering a full monthly provider billing cycle.
pub const LLM_AUDIT_RETENTION_DAYS: i64 = 30;

const LOG_FILE_MODE: u32 = 0o600;
#[cfg(unix)]
const LOG_DIR_MODE: u32 = 0o700;

static CONFIGURED_LOGS_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static CONFIGURED_PROCESS_NAME: OnceLock<Mutex<String>> = OnceLock::new();
static PRUNED_DAYS: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();

thread_local! {
    static ACTIVE_AUDIT_CONTEXT: RefCell<Option<AuditContext>> = const { RefCell::new(None) };
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Scoped caller provenance attached by high-level callers (such as
/// `paper_panel_review`, `paper_novelty_audit`, or background workers) so
/// lower-level transport choke points record exact caller & selection reasons.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditContext {
    pub process: String,
    pub caller: String,
    pub selection_reason: String,
    pub conversation_id: String,
    pub turn_id: String,
}

/// RAII guard restoring the previous thread-local [`AuditContext`] on drop.
pub struct AuditScopeGuard {
    prev: Option<AuditContext>,
}

impl AuditScopeGuard {
    pub fn enter(ctx: AuditContext) -> Self {
        let prev = ACTIVE_AUDIT_CONTEXT.with(|slot| slot.borrow_mut().replace(ctx));
        Self { prev }
    }
}

impl Drop for AuditScopeGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        ACTIVE_AUDIT_CONTEXT.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

/// Read the active thread-local [`AuditContext`], if any.
pub fn current_audit_context() -> Option<AuditContext> {
    ACTIVE_AUDIT_CONTEXT.with(|slot| slot.borrow().clone())
}

/// Configure the process-wide `<logs_dir>` used by [`record`].
pub fn init_logs_dir(logs_dir: PathBuf) {
    let lock = CONFIGURED_LOGS_DIR.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    *guard = Some(logs_dir);
}

/// Configure the default process name stamped on audit records when unspecified.
pub fn init_process_name(name: impl Into<String>) {
    let lock = CONFIGURED_PROCESS_NAME.get_or_init(|| Mutex::new(String::new()));
    let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    *guard = name.into();
}

/// Read the configured default process name, if initialized.
pub fn configured_process_name() -> String {
    CONFIGURED_PROCESS_NAME
        .get()
        .map(|lock| lock.lock().unwrap_or_else(|p| p.into_inner()).clone())
        .unwrap_or_default()
}

/// Derive `<logs_dir>` from a runtime `<data_dir>` (honoring `TOFU_LOGS_DIR` first).
pub fn resolve_logs_dir_from_data_dir(data_dir: &Path) -> PathBuf {
    if let Ok(raw) = std::env::var("TOFU_LOGS_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if data_dir.file_name().and_then(|n| n.to_str()) == Some("data") {
        if let Some(parent) = data_dir.parent() {
            return parent.join("logs");
        }
    }
    data_dir.join("logs")
}

/// Resolve the currently active `<logs_dir>` for [`record`], or `None` when
/// neither [`init_logs_dir`] nor `TOFU_LOGS_DIR` is configured.
pub fn configured_logs_dir() -> Option<PathBuf> {
    if let Some(lock) = CONFIGURED_LOGS_DIR.get() {
        let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(dir) = guard.as_ref() {
            return Some(dir.clone());
        }
    }
    std::env::var("TOFU_LOGS_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Return `<logs_dir>/llm-audit`.
pub fn stream_directory(logs_dir: &Path) -> PathBuf {
    logs_dir.join(LLM_AUDIT_DIRNAME)
}

/// One secret-free outbound LLM attempt audit entry.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LlmAuditRecord {
    pub ts: i64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub owner_user_id: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub process: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub caller: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub selection_reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub trace_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lineage: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subscription_provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub credential_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logical_model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wire_model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub protocol: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub endpoint_host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_kind: String,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub round: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub input_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cache_read_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
}

/// Extract only the `host[:port]` authority from a base URL (never query params
/// or userinfo/credentials).
pub fn extract_endpoint_host(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        if let Some(host) = parsed.host_str() {
            return match parsed.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            };
        }
    }
    String::new()
}

/// Classify a raw HTTP status + short provider error detail into a closed,
/// secret-free identifier token.
pub fn classify_http_error_kind(status: u16, detail: &str) -> &'static str {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("insufficient_quota")
        || lower.contains("quota")
        || lower.contains("credit_balance")
        || lower.contains("usage limit")
        || lower.contains("allowance")
    {
        return "quota";
    }
    if status == 429 {
        return "ratelimit";
    }
    if status == 401 {
        return "unauthorized";
    }
    if matches!(status, 400 | 403 | 451)
        && (lower.contains("location is not supported")
            || lower.contains("region")
            || lower.contains("country")
            || lower.contains("geo"))
    {
        return "geo_blocked";
    }
    if status == 403 {
        return "permission";
    }
    if status == 404 {
        return "not_found";
    }
    if matches!(status, 400 | 422) {
        if lower.contains("model_not_found")
            || lower.contains("deployment_not_found")
            || (lower.contains("model")
                && (lower.contains("not found")
                    || lower.contains("not included")
                    || lower.contains("not supported")))
        {
            return "model_unavailable";
        }
        return "bad_request";
    }
    if status == 529 || status == 503 {
        return "overloaded";
    }
    if status >= 500 {
        return "server_error";
    }
    "http_error"
}

/// Infer `(caller, conversation_id, selection_reason)` from `lineage` and
/// `trace_id` when no explicit [`AuditContext`] scope is active.
pub fn infer_caller_from_lineage(lineage: &str, trace_id: &str) -> (String, String, String) {
    let lin = lineage.trim();
    let tr = trace_id.trim();

    if let Some(conv) = lin.strip_suffix(":compaction") {
        return (
            "compaction".to_owned(),
            conv.to_owned(),
            "cheap_compaction".to_owned(),
        );
    }
    if let Some(conv) = lin.strip_suffix(":scheduled_compaction") {
        return (
            "compaction_scheduled".to_owned(),
            conv.to_owned(),
            "cheap_compaction".to_owned(),
        );
    }
    if tr.contains("ledger-compaction") {
        let conv = lin.split(':').next().unwrap_or("").to_owned();
        return ("compaction".to_owned(), conv, "cheap_compaction".to_owned());
    }
    if tr.contains("manual-compaction") {
        let conv = lin.split(':').next().unwrap_or("").to_owned();
        return (
            "manual_compaction".to_owned(),
            conv,
            "manual_compaction".to_owned(),
        );
    }
    if lin.starts_with("paper-panel:") || tr.starts_with("paper-panel") {
        return (
            "paper_panel_review".to_owned(),
            String::new(),
            "panel_tool".to_owned(),
        );
    }
    if let Some(rest) = lin.strip_prefix("swarm:") {
        let conv = rest.split(':').next().unwrap_or("").to_owned();
        return ("swarm_subagent".to_owned(), conv, "swarm".to_owned());
    }
    if tr.starts_with("swarm-") {
        return (
            "swarm_subagent".to_owned(),
            lin.to_owned(),
            "swarm".to_owned(),
        );
    }
    if let Some(rest) = lin.strip_prefix("translate:") {
        return (
            "translation".to_owned(),
            rest.split(':').next().unwrap_or("").to_owned(),
            "translation".to_owned(),
        );
    }
    if lin.starts_with("paper:") || lin.starts_with("paper_") || tr.starts_with("paper-") {
        return (
            "paper_pipeline".to_owned(),
            String::new(),
            "paper_pipeline".to_owned(),
        );
    }
    if lin.starts_with("myday:") || tr.starts_with("myday-") {
        return ("myday".to_owned(), String::new(), "myday".to_owned());
    }
    if tr.starts_with("resident-") && !lin.is_empty() {
        return (
            "chat_turn".to_owned(),
            lin.to_owned(),
            "main_turn".to_owned(),
        );
    }
    if tr.starts_with("metered-") {
        return (
            "metered_text".to_owned(),
            String::new(),
            "metered_api".to_owned(),
        );
    }
    if !lin.is_empty() && !lin.contains(':') {
        return ("chat_turn".to_owned(), lin.to_owned(), String::new());
    }
    ("llm_call".to_owned(), String::new(), String::new())
}

/// Populate token counts and estimated USD cost on `record` from a raw
/// provider usage JSON object using the shared `cost_engine` and `pricing`
/// authorities.
pub fn populate_usage_from_json(record: &mut LlmAuditRecord, model: &str, usage: &Value) {
    let Some(map) = usage.as_object() else {
        return;
    };
    if map.is_empty() {
        return;
    }
    let norm = normalize_usage(usage);
    let get_u64 = |k: &str| -> u64 {
        norm.get(k)
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_i64().filter(|&n| n >= 0).map(|n| n as u64))
                    .or_else(|| {
                        v.as_f64()
                            .filter(|f| f.is_finite() && *f >= 0.0)
                            .map(|f| f as u64)
                    })
            })
            .unwrap_or(0)
    };
    let (_, total_input) = split_input_tokens(usage);
    let input = total_input.max(0) as u64;
    let output = get_u64("output");
    let cache_read = get_u64("cache_read");
    let cache_write = get_u64("cache_write");
    let explicit_total = usage
        .get("total_tokens")
        .or_else(|| usage.get("totalTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = if explicit_total > 0 {
        explicit_total
    } else {
        input.saturating_add(output)
    };
    record.input_tokens = input;
    record.output_tokens = output;
    record.cache_read_tokens = cache_read;
    record.cache_write_tokens = cache_write;
    record.total_tokens = total;
    if total > 0 && !model.trim().is_empty() {
        let now_secs = (record.ts.max(0) as f64) / 1000.0;
        let pricing_data = default_pricing_data();
        if let Some(quote) = compute_model_cost(map, model, None, &pricing_data, now_secs, false) {
            if let Some(usd) = quote
                .get("cost_usd")
                .or_else(|| quote.get("costUsd"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
            {
                record.estimated_cost_usd = Some(usd);
            }
        }
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Convert a UTC unix timestamp in milliseconds to `YYYY-MM-DD` (Howard Hinnant's
/// civil-from-days algorithm, zero external dependencies and zero `unsafe`).
pub fn utc_date_from_ms(ts_ms: i64) -> String {
    let days = ts_ms.div_euclid(86_400_000);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

fn parse_audit_filename(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("llm-audit-")?;
    let date = rest.strip_suffix(".jsonl")?;
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    Some(date)
}

fn ensure_private_directory(dir: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing symlink at llm-audit directory",
            ));
        }
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "llm-audit path is not a directory",
            ));
        }
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(LOG_DIR_MODE)
            .create(dir)?;
    }
    #[cfg(not(unix))]
    fs::create_dir_all(dir)?;
    Ok(())
}

fn append_bytes_locked(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing non-regular target for llm-audit",
            ));
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(LOG_FILE_MODE)
            .custom_flags((OFlags::NOFOLLOW | OFlags::CLOEXEC).bits() as i32);
    }
    let mut file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "opened llm-audit target is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            let _ = file.set_permissions(fs::Permissions::from_mode(LOG_FILE_MODE));
        }
    }
    FileExt::lock_exclusive(&file)?;
    let write_res = file.write_all(bytes).and_then(|()| file.flush());
    let _ = FileExt::unlock(&file);
    write_res
}

fn prune_old_files(directory: &Path, today: &str, now_ms: i64) -> io::Result<()> {
    let oldest = utc_date_from_ms(now_ms.saturating_sub(LLM_AUDIT_RETENTION_DAYS * 86_400_000));
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some(day) = parse_audit_filename(name_str) {
            if day < oldest.as_str() && day != today {
                let path = entry.path();
                if fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    Ok(())
}

/// Append one [`LlmAuditRecord`] to `<logs_dir>/llm-audit/llm-audit-YYYY-MM-DD.jsonl`.
/// Best-effort: returns `false` on I/O failure and never panics.
pub fn record_to_dir(mut rec: LlmAuditRecord, logs_dir: &Path) -> bool {
    if rec.ts <= 0 {
        rec.ts = now_unix_ms();
    }
    if let Some(scope) = current_audit_context() {
        if rec.process.is_empty() && !scope.process.is_empty() {
            rec.process = scope.process;
        }
        if rec.caller.is_empty() && !scope.caller.is_empty() {
            rec.caller = scope.caller;
        }
        if rec.selection_reason.is_empty() && !scope.selection_reason.is_empty() {
            rec.selection_reason = scope.selection_reason;
        }
        if rec.conversation_id.is_empty() && !scope.conversation_id.is_empty() {
            rec.conversation_id = scope.conversation_id;
        }
        if rec.turn_id.is_empty() && !scope.turn_id.is_empty() {
            rec.turn_id = scope.turn_id;
        }
    }
    if rec.process.is_empty() {
        rec.process = configured_process_name();
    }
    if rec.caller.is_empty() || (rec.conversation_id.is_empty() && !rec.lineage.is_empty()) {
        let (inferred_caller, inferred_conv, inferred_reason) =
            infer_caller_from_lineage(&rec.lineage, &rec.trace_id);
        if rec.caller.is_empty() {
            rec.caller = inferred_caller;
        }
        if rec.conversation_id.is_empty() {
            rec.conversation_id = inferred_conv;
        }
        if rec.selection_reason.is_empty() {
            rec.selection_reason = inferred_reason;
        }
    }

    let directory = stream_directory(logs_dir);
    if ensure_private_directory(&directory).is_err() {
        return false;
    }
    let day = utc_date_from_ms(rec.ts);
    let Ok(mut line) = serde_json::to_string(&rec) else {
        return false;
    };
    line.push('\n');
    let target = directory.join(format!("llm-audit-{day}.jsonl"));
    if append_bytes_locked(&target, line.as_bytes()).is_err() {
        return false;
    }

    let cache = PRUNED_DAYS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if guard.get(&directory).map(String::as_str) != Some(day.as_str()) {
        guard.insert(directory.clone(), day.clone());
        let _ = prune_old_files(&directory, &day, rec.ts);
    }
    true
}

/// Append one [`LlmAuditRecord`] using the process-configured `<logs_dir>`.
/// Returns `false` (no-op) when no logs directory is configured.
pub fn record(rec: LlmAuditRecord) -> bool {
    let Some(logs_dir) = configured_logs_dir() else {
        return false;
    };
    record_to_dir(rec, &logs_dir)
}

/// Filter parameters for [`query_dir`].
#[derive(Clone, Debug)]
pub struct AuditQuery {
    /// Number of recent UTC days to scan (`0` scans all present daily files).
    pub days: u32,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub caller: Option<String>,
    pub conversation_id: Option<String>,
    pub status: Option<String>,
    pub owner_user_id: Option<u64>,
    /// Maximum number of individual recent records to include in `recent`.
    /// Aggregate totals and groups always cover every matching record.
    pub limit: usize,
}

impl Default for AuditQuery {
    fn default() -> Self {
        Self {
            days: 7,
            model: None,
            provider: None,
            caller: None,
            conversation_id: None,
            status: None,
            owner_user_id: None,
            limit: 30,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LlmAuditTotals {
    pub requests: u64,
    pub ok: u64,
    pub http_429: u64,
    pub errors: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost_usd: f64,
    pub first_ts: Option<i64>,
    pub last_ts: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LlmAuditGroup {
    pub provider_id: String,
    pub logical_model: String,
    pub wire_model: String,
    pub caller: String,
    pub selection_reason: String,
    pub requests: u64,
    pub ok: u64,
    pub http_429: u64,
    pub errors: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost_usd: f64,
    pub first_ts: Option<i64>,
    pub last_ts: Option<i64>,
    pub conversation_count: usize,
    pub sample_conversations: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LlmAuditReport {
    pub audit_dir: String,
    pub files_scanned: usize,
    pub records_scanned: u64,
    pub matched_records: u64,
    pub totals: LlmAuditTotals,
    pub groups: Vec<LlmAuditGroup>,
    pub recent: Vec<LlmAuditRecord>,
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

fn matches_query(rec: &LlmAuditRecord, q: &AuditQuery) -> bool {
    if let Some(owner) = q.owner_user_id {
        if rec.owner_user_id != owner {
            return false;
        }
    }
    if let Some(ref model) = q.model {
        let needle = model.trim();
        if !needle.is_empty()
            && !contains_ci(&rec.logical_model, needle)
            && !contains_ci(&rec.wire_model, needle)
        {
            return false;
        }
    }
    if let Some(ref provider) = q.provider {
        let needle = provider.trim();
        if !needle.is_empty()
            && !contains_ci(&rec.provider_id, needle)
            && !contains_ci(&rec.subscription_provider, needle)
            && !contains_ci(&rec.endpoint_host, needle)
        {
            return false;
        }
    }
    if let Some(ref caller) = q.caller {
        let needle = caller.trim();
        if !needle.is_empty()
            && !contains_ci(&rec.caller, needle)
            && !contains_ci(&rec.selection_reason, needle)
            && !contains_ci(&rec.lineage, needle)
        {
            return false;
        }
    }
    if let Some(ref conv) = q.conversation_id {
        let needle = conv.trim();
        if !needle.is_empty()
            && !contains_ci(&rec.conversation_id, needle)
            && !contains_ci(&rec.lineage, needle)
        {
            return false;
        }
    }
    if let Some(ref status) = q.status {
        let needle = status.trim().to_ascii_lowercase();
        if !needle.is_empty() {
            let ok = match needle.as_str() {
                "ok" => rec.status == "ok",
                "error" | "err" | "failed" => rec.status != "ok",
                "429" | "quota" | "ratelimit" => {
                    rec.http_status == Some(429)
                        || rec.error_kind == "quota"
                        || rec.error_kind == "ratelimit"
                }
                other => {
                    rec.status.eq_ignore_ascii_case(other)
                        || rec.error_kind.eq_ignore_ascii_case(other)
                        || rec.http_status.is_some_and(|c| c.to_string() == other)
                }
            };
            if !ok {
                return false;
            }
        }
    }
    true
}

fn accumulate_totals(t: &mut LlmAuditTotals, rec: &LlmAuditRecord) {
    t.requests = t.requests.saturating_add(1);
    if rec.status == "ok" {
        t.ok = t.ok.saturating_add(1);
    } else {
        t.errors = t.errors.saturating_add(1);
        if rec.http_status == Some(429)
            || rec.error_kind == "quota"
            || rec.error_kind == "ratelimit"
        {
            t.http_429 = t.http_429.saturating_add(1);
        }
    }
    t.input_tokens = t.input_tokens.saturating_add(rec.input_tokens);
    t.output_tokens = t.output_tokens.saturating_add(rec.output_tokens);
    t.cache_read_tokens = t.cache_read_tokens.saturating_add(rec.cache_read_tokens);
    t.cache_write_tokens = t.cache_write_tokens.saturating_add(rec.cache_write_tokens);
    t.total_tokens = t.total_tokens.saturating_add(rec.total_tokens);
    if let Some(usd) = rec
        .estimated_cost_usd
        .filter(|v| v.is_finite() && *v >= 0.0)
    {
        t.estimated_cost_usd += usd;
    }
    t.first_ts = Some(t.first_ts.map_or(rec.ts, |prev| prev.min(rec.ts)));
    t.last_ts = Some(t.last_ts.map_or(rec.ts, |prev| prev.max(rec.ts)));
}

/// Read and aggregate `<logs_dir>/llm-audit/llm-audit-*.jsonl` against `query`.
/// Storage-independent: works even while Tofu server/storage is stopped.
pub fn query_dir(logs_dir: &Path, query: &AuditQuery) -> LlmAuditReport {
    query_dir_at(logs_dir, query, now_unix_ms())
}

/// Testable variant of [`query_dir`] with an explicit reference timestamp `now_ms`.
pub fn query_dir_at(logs_dir: &Path, query: &AuditQuery, now_ms: i64) -> LlmAuditReport {
    let dir = stream_directory(logs_dir);
    let mut report = LlmAuditReport {
        audit_dir: dir.to_string_lossy().into_owned(),
        ..LlmAuditReport::default()
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return report;
    };
    let cutoff_day = if query.days > 0 {
        let span = i64::from(query.days.saturating_sub(1));
        Some(utc_date_from_ms(now_ms.saturating_sub(span * 86_400_000)))
    } else {
        None
    };

    let mut files: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name_str = name.to_str()?;
            let day = parse_audit_filename(name_str)?;
            if let Some(ref cutoff) = cutoff_day {
                if day < cutoff.as_str() {
                    return None;
                }
            }
            Some((day.to_owned(), entry.path()))
        })
        .collect();
    // Chronological order for deterministic aggregation; `recent` is reversed at the end.
    files.sort_by(|a, b| a.0.cmp(&b.0));

    type GroupKey = (String, String, String, String, String);
    let mut group_map: BTreeMap<GroupKey, (LlmAuditGroup, BTreeSet<String>)> = BTreeMap::new();
    let mut all_recent: Vec<LlmAuditRecord> = Vec::new();

    for (_, path) in files {
        let Ok(file) = open_regular_nofollow(&path) else {
            continue;
        };
        report.files_scanned += 1;
        let reader = BufReader::new(file);
        for line in reader.lines() {
            let Ok(raw) = line else {
                continue;
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            report.records_scanned = report.records_scanned.saturating_add(1);
            let Ok(rec) = serde_json::from_str::<LlmAuditRecord>(trimmed) else {
                continue;
            };
            if !matches_query(&rec, query) {
                continue;
            }
            report.matched_records = report.matched_records.saturating_add(1);
            accumulate_totals(&mut report.totals, &rec);

            let effective_provider = if !rec.provider_id.is_empty() {
                rec.provider_id.clone()
            } else if !rec.subscription_provider.is_empty() {
                rec.subscription_provider.clone()
            } else {
                rec.endpoint_host.clone()
            };
            let key = (
                effective_provider.clone(),
                rec.logical_model.clone(),
                rec.wire_model.clone(),
                rec.caller.clone(),
                rec.selection_reason.clone(),
            );
            let (grp, convs) = group_map.entry(key).or_insert_with(|| {
                (
                    LlmAuditGroup {
                        provider_id: effective_provider,
                        logical_model: rec.logical_model.clone(),
                        wire_model: rec.wire_model.clone(),
                        caller: rec.caller.clone(),
                        selection_reason: rec.selection_reason.clone(),
                        ..LlmAuditGroup::default()
                    },
                    BTreeSet::new(),
                )
            });
            grp.requests = grp.requests.saturating_add(1);
            if rec.status == "ok" {
                grp.ok = grp.ok.saturating_add(1);
            } else {
                grp.errors = grp.errors.saturating_add(1);
                if rec.http_status == Some(429)
                    || rec.error_kind == "quota"
                    || rec.error_kind == "ratelimit"
                {
                    grp.http_429 = grp.http_429.saturating_add(1);
                }
            }
            grp.input_tokens = grp.input_tokens.saturating_add(rec.input_tokens);
            grp.output_tokens = grp.output_tokens.saturating_add(rec.output_tokens);
            grp.total_tokens = grp.total_tokens.saturating_add(rec.total_tokens);
            if let Some(usd) = rec
                .estimated_cost_usd
                .filter(|v| v.is_finite() && *v >= 0.0)
            {
                grp.estimated_cost_usd += usd;
            }
            grp.first_ts = Some(grp.first_ts.map_or(rec.ts, |p| p.min(rec.ts)));
            grp.last_ts = Some(grp.last_ts.map_or(rec.ts, |p| p.max(rec.ts)));
            if !rec.conversation_id.is_empty() {
                convs.insert(rec.conversation_id.clone());
            }

            if query.limit > 0 {
                all_recent.push(rec);
            }
        }
    }

    let mut groups: Vec<LlmAuditGroup> = group_map
        .into_values()
        .map(|(mut grp, convs)| {
            grp.conversation_count = convs.len();
            grp.sample_conversations = convs.into_iter().take(10).collect();
            grp
        })
        .collect();
    groups.sort_by(|a, b| {
        b.requests
            .cmp(&a.requests)
            .then_with(|| b.total_tokens.cmp(&a.total_tokens))
            .then_with(|| a.provider_id.cmp(&b.provider_id))
            .then_with(|| a.logical_model.cmp(&b.logical_model))
    });
    report.groups = groups;

    if query.limit > 0 {
        all_recent.sort_by_key(|a| std::cmp::Reverse(a.ts));
        all_recent.truncate(query.limit);
        report.recent = all_recent;
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn utc_date_formatting_handles_leap_and_epoch_boundaries() {
        assert_eq!(utc_date_from_ms(0), "1970-01-01");
        // 2024-02-29T12:00:00Z
        assert_eq!(utc_date_from_ms(1_709_208_000_000), "2024-02-29");
        // 2026-12-21T16:03:29Z
        assert_eq!(utc_date_from_ms(1_797_869_009_000), "2026-12-21");
    }

    #[test]
    fn extract_endpoint_host_strips_paths_credentials_and_queries() {
        assert_eq!(
            extract_endpoint_host("https://user:secret@opencode.ai/inference/go/openai/v1?key=abc"),
            "opencode.ai"
        );
        assert_eq!(
            extract_endpoint_host("http://127.0.0.1:8080/v1/chat/completions"),
            "127.0.0.1:8080"
        );
        assert_eq!(extract_endpoint_host("not a url"), "");
    }

    #[test]
    fn record_and_query_roundtrip_with_scope_filters_and_grouping() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let day_ms = 1_797_869_009_000_i64; // 2026-12-21

        {
            let _scope = AuditScopeGuard::enter(AuditContext {
                process: "tofu-engine".into(),
                caller: "paper_panel_review:area_chair".into(),
                selection_reason: "auto_area_chair".into(),
                conversation_id: "conv-025c5c536e0e".into(),
                turn_id: "turn-1".into(),
            });
            let mut rec = LlmAuditRecord {
                ts: day_ms,
                owner_user_id: 1,
                provider_id: "opencode_go".into(),
                subscription_provider: "opencode_go".into(),
                credential_id: "cred_abc".into(),
                logical_model: "glm-5.3-fast".into(),
                wire_model: "glm-5.3-fast".into(),
                protocol: "openai".into(),
                endpoint_host: "opencode.ai".into(),
                status: "ok".into(),
                http_status: Some(200),
                elapsed_ms: Some(1420),
                ..LlmAuditRecord::default()
            };
            populate_usage_from_json(
                &mut rec,
                "glm-5.3-fast",
                &json!({"prompt_tokens": 12000, "completion_tokens": 800, "total_tokens": 12800}),
            );
            assert!(record_to_dir(rec, &logs));
        }

        // Second record outside scope infers caller/conversation from lineage.
        let rec2 = LlmAuditRecord {
            ts: day_ms + 5000,
            owner_user_id: 1,
            lineage: "conv-6c2737ba8b84".into(),
            trace_id: "resident-abc".into(),
            provider_id: "opencode_go".into(),
            logical_model: "glm-5.3-fast".into(),
            wire_model: "glm-5.3-fast".into(),
            status: "http_error".into(),
            http_status: Some(429),
            error_kind: classify_http_error_kind(429, "insufficient_quota").into(),
            ..LlmAuditRecord::default()
        };
        assert!(record_to_dir(rec2, &logs));

        // Third record for a different model should be filtered out when querying glm-5.3-fast.
        let rec3 = LlmAuditRecord {
            ts: day_ms + 9000,
            owner_user_id: 1,
            lineage: "conv-other:compaction".into(),
            provider_id: "sub_credit_antigravity".into(),
            logical_model: "gemini-3.5-flash-lite".into(),
            wire_model: "models/gemini-3.5-flash-lite".into(),
            status: "ok".into(),
            http_status: Some(200),
            total_tokens: 5000,
            ..LlmAuditRecord::default()
        };
        assert!(record_to_dir(rec3, &logs));

        let report = query_dir_at(
            &logs,
            &AuditQuery {
                days: 7,
                model: Some("glm-5.3-fast".into()),
                provider: Some("opencode_go".into()),
                ..AuditQuery::default()
            },
            day_ms + 60_000,
        );
        assert_eq!(report.files_scanned, 1);
        assert_eq!(report.records_scanned, 3);
        assert_eq!(report.matched_records, 2);
        assert_eq!(report.totals.requests, 2);
        assert_eq!(report.totals.ok, 1);
        assert_eq!(report.totals.http_429, 1);
        assert_eq!(report.totals.errors, 1);
        assert_eq!(report.totals.total_tokens, 12800);
        assert_eq!(report.groups.len(), 2);
        let ac_group = report
            .groups
            .iter()
            .find(|g| g.caller == "paper_panel_review:area_chair")
            .expect("area chair group present");
        assert_eq!(ac_group.selection_reason, "auto_area_chair");
        assert_eq!(ac_group.sample_conversations, vec!["conv-025c5c536e0e"]);
        // Recent is newest-first.
        assert_eq!(report.recent[0].status, "http_error");
        assert_eq!(report.recent[0].caller, "chat_turn");
        assert_eq!(report.recent[0].conversation_id, "conv-6c2737ba8b84");
    }

    #[test]
    fn prunes_daily_files_older_than_retention_window() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let audit_dir = stream_directory(&logs);
        fs::create_dir_all(&audit_dir).unwrap();
        let ancient = audit_dir.join("llm-audit-2026-01-01.jsonl");
        let recent = audit_dir.join("llm-audit-2026-12-10.jsonl");
        fs::write(&ancient, "{}\n").unwrap();
        fs::write(&recent, "{}\n").unwrap();

        let rec = LlmAuditRecord {
            ts: 1_797_869_009_000, // 2026-12-21
            logical_model: "glm-5.3-fast".into(),
            status: "ok".into(),
            ..LlmAuditRecord::default()
        };
        assert!(record_to_dir(rec, &logs));
        assert!(!ancient.exists(), "expired audit file must be pruned");
        assert!(recent.exists(), "file within 30-day window must be kept");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_targets_fail_closed() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let audit_dir = stream_directory(&logs);
        fs::create_dir_all(&audit_dir).unwrap();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, "untouched").unwrap();
        symlink(&outside, audit_dir.join("llm-audit-2026-12-21.jsonl")).unwrap();

        let rec = LlmAuditRecord {
            ts: 1_797_869_009_000,
            logical_model: "glm-5.3-fast".into(),
            status: "ok".into(),
            ..LlmAuditRecord::default()
        };
        assert!(!record_to_dir(rec, &logs));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");
    }
}
