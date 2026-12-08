//! Pure-Rust PostgreSQL storage backend (`adapters/postgres.py::PostgresBackend`),
//! SQLite→PostgreSQL SQL dialect translation, one-shot external schema migration,
//! and cutover quiescence probing.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Value};

use crate::control::{WorkerControl, WorkerLeaseClock};
use crate::error::{map_failure, Failure, OpResult, StorageError};
use crate::mount;
use crate::params;
use crate::pg_wire::{PgConfig, PgConnection, PgPool};
use crate::receipt;
use crate::schema;
use crate::session::{Row, Session, SqlValue};
use crate::sync_util::lock_unpoisoned;
use crate::turn_projection_cache::TurnProjectionCache;

const MAX_DSN_FILE_BYTES: u64 = 16 * 1024;
const POSTGRES_INTEGRITY_QUERY: &str =
    "SELECT NOT pg_is_in_recovery() AS ok, current_setting('data_checksums') AS checksums";

// ── SQLite → PostgreSQL Dialect Translator ──────────────────────────────────

/// Translate internal catalog SQL authored in SQLite style into PostgreSQL SQL.
///
/// Respects single-quoted string literals, double-quoted identifiers, and SQL
/// comments (`--` / `/* ... */`) so literal contents are never altered.
pub fn translate_sql_for_postgres(sql: &str) -> String {
    let step1 = rewrite_sql_constructs(sql);
    replace_positional_placeholders(&step1)
}

/// Replace `?` positional placeholders outside string literals and comments with `$1..$N`.
pub fn replace_positional_placeholders(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 16);
    let mut i = 0usize;
    let mut param_idx = 0usize;

    while i < len {
        match bytes[i] {
            b'\'' => {
                out.push('\'');
                i += 1;
                while i < len {
                    let Some(ch) = sql[i..].chars().next() else {
                        break;
                    };
                    out.push(ch);
                    i += ch.len_utf8();
                    if ch == '\'' {
                        if i < len && bytes[i] == b'\'' {
                            out.push('\'');
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            b'"' => {
                out.push('"');
                i += 1;
                while i < len {
                    let Some(ch) = sql[i..].chars().next() else {
                        break;
                    };
                    out.push(ch);
                    i += ch.len_utf8();
                    if ch == '"' {
                        if i < len && bytes[i] == b'"' {
                            out.push('"');
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                while i < len && bytes[i] != b'\n' {
                    let Some(ch) = sql[i..].chars().next() else {
                        break;
                    };
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                out.push_str("/*");
                i += 2;
                while i < len {
                    if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                        out.push_str("*/");
                        i += 2;
                        break;
                    }
                    let Some(ch) = sql[i..].chars().next() else {
                        break;
                    };
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            b'?' => {
                param_idx += 1;
                out.push('$');
                out.push_str(&param_idx.to_string());
                i += 1;
            }
            _ => {
                let Some(ch) = sql[i..].chars().next() else {
                    break;
                };
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

fn rewrite_sql_constructs(sql: &str) -> String {
    let mut s = sql.to_owned();

    // 1. INSERT OR IGNORE INTO ... -> INSERT INTO ... ON CONFLICT DO NOTHING
    static RE_INSERT_IGNORE: OnceLock<Regex> = OnceLock::new();
    let re_ignore = RE_INSERT_IGNORE
        .get_or_init(|| Regex::new(r"(?i)\bINSERT\s+OR\s+IGNORE\s+INTO\b").expect("valid static regex"));
    if re_ignore.is_match(&s) {
        s = re_ignore.replace(&s, "INSERT INTO").into_owned();
        if !s.to_ascii_uppercase().contains("ON CONFLICT") {
            let trimmed = s.trim_end();
            if let Some(without_semi) = trimmed.strip_suffix(';') {
                s = format!("{without_semi} ON CONFLICT DO NOTHING;");
            } else {
                s = format!("{trimmed} ON CONFLICT DO NOTHING");
            }
        }
    }

    // 2. INSERT OR REPLACE INTO table(cols) VALUES (...) -> ON CONFLICT DO UPDATE
    static RE_INSERT_REPLACE: OnceLock<Regex> = OnceLock::new();
    let re_replace = RE_INSERT_REPLACE.get_or_init(|| {
        Regex::new(r"(?is)^\s*INSERT\s+OR\s+REPLACE\s+INTO\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(([^)]+)\)\s*VALUES\s*\((.+)\)\s*;?\s*$")
            .expect("valid static regex")
    });
    if let Some(caps) = re_replace.captures(&s) {
        let table = caps[1].trim();
        let cols_raw = caps[2].trim();
        let vals_raw = caps[3].trim();
        let cols: Vec<&str> = cols_raw.split(',').map(str::trim).filter(|c| !c.is_empty()).collect();
        if let Some((pk_cols, non_pk)) = split_conflict_columns(table, &cols) {
            if non_pk.is_empty() {
                s = format!(
                    "INSERT INTO {table}({cols_raw}) VALUES ({vals_raw}) ON CONFLICT ({}) DO NOTHING",
                    pk_cols.join(", ")
                );
            } else {
                let updates = non_pk.iter().map(|c| format!("{c} = EXCLUDED.{c}")).collect::<Vec<_>>().join(", ");
                s = format!(
                    "INSERT INTO {table}({cols_raw}) VALUES ({vals_raw}) ON CONFLICT ({}) DO UPDATE SET {updates}",
                    pk_cols.join(", ")
                );
            }
        }
    }

    // 3. COLLATE BINARY -> COLLATE "C"
    static RE_COLLATE_BINARY: OnceLock<Regex> = OnceLock::new();
    let re_collate =
        RE_COLLATE_BINARY.get_or_init(|| Regex::new(r"(?i)\bCOLLATE\s+BINARY\b").expect("valid static regex"));
    if re_collate.is_match(&s) {
        s = re_collate.replace_all(&s, r#"COLLATE "C""#).into_owned();
    }

    // 4. LENGTH(CAST(expr AS BLOB)) -> octet_length(convert_to(CAST(expr AS TEXT), 'UTF8'))
    static RE_LEN_CAST_BLOB: OnceLock<Regex> = OnceLock::new();
    let re_len_blob = RE_LEN_CAST_BLOB.get_or_init(|| {
        Regex::new(r"(?i)\bLENGTH\s*\(\s*CAST\s*\(\s*([^()]+?|\([^()]*\))\s+AS\s+BLOB\s*\)\s*\)")
            .expect("valid static regex")
    });
    if re_len_blob.is_match(&s) {
        s = re_len_blob.replace_all(&s, "octet_length(convert_to(CAST($1 AS TEXT), 'UTF8'))").into_owned();
    }

    // 5. CAST(expr AS BLOB) -> convert_to(CAST(expr AS TEXT), 'UTF8')
    static RE_CAST_BLOB: OnceLock<Regex> = OnceLock::new();
    let re_cast_blob = RE_CAST_BLOB.get_or_init(|| {
        Regex::new(r"(?i)\bCAST\s*\(\s*([^()]+?|\([^()]*\))\s+AS\s+BLOB\s*\)").expect("valid static regex")
    });
    if re_cast_blob.is_match(&s) {
        s = re_cast_blob.replace_all(&s, "convert_to(CAST($1 AS TEXT), 'UTF8')").into_owned();
    }

    // 6. json_extract(expr, '$.a.b') -> ((expr)::jsonb #>> '{a,b}')
    //    json_extract(expr, '$[0]') -> ((expr)::jsonb -> 0)
    static RE_JSON_EXTRACT_PATH: OnceLock<Regex> = OnceLock::new();
    let re_jpath = RE_JSON_EXTRACT_PATH.get_or_init(|| {
        Regex::new(r"(?i)\bjson_extract\s*\(\s*([^,]+?)\s*,\s*'\$\.([A-Za-z0-9_.]+)'\s*\)").expect("valid static regex")
    });
    if re_jpath.is_match(&s) {
        s = re_jpath
            .replace_all(&s, |caps: &regex::Captures<'_>| {
                let expr = caps[1].trim();
                let path = caps[2].replace('.', ",");
                format!("(({expr})::jsonb #>> '{{{path}}}')")
            })
            .into_owned();
    }
    static RE_JSON_EXTRACT_IDX: OnceLock<Regex> = OnceLock::new();
    let re_jidx = RE_JSON_EXTRACT_IDX.get_or_init(|| {
        Regex::new(r"(?i)\bjson_extract\s*\(\s*([^,]+?)\s*,\s*'\$\[(\d+)\]'\s*\)").expect("valid static regex")
    });
    if re_jidx.is_match(&s) {
        s = re_jidx.replace_all(&s, "(($1)::jsonb -> $2)").into_owned();
    }

    // 7. json_valid(expr) -> ((expr) IS NOT NULL) and json_type(expr) -> jsonb_typeof((expr)::jsonb)
    static RE_JSON_VALID: OnceLock<Regex> = OnceLock::new();
    let re_jvalid =
        RE_JSON_VALID.get_or_init(|| Regex::new(r"(?i)\bjson_valid\s*\(([^()]+)\)").expect("valid static regex"));
    if re_jvalid.is_match(&s) {
        s = re_jvalid.replace_all(&s, "(($1) IS NOT NULL)").into_owned();
    }
    static RE_JSON_TYPE: OnceLock<Regex> = OnceLock::new();
    let re_jtype =
        RE_JSON_TYPE.get_or_init(|| Regex::new(r"(?i)\bjson_type\s*\(([^()]+)\)").expect("valid static regex"));
    if re_jtype.is_match(&s) {
        s = re_jtype.replace_all(&s, "jsonb_typeof(($1)::jsonb)").into_owned();
    }

    // 8. datetime('now') and strftime('%s', 'now')
    static RE_DATETIME_NOW: OnceLock<Regex> = OnceLock::new();
    let re_dt =
        RE_DATETIME_NOW.get_or_init(|| Regex::new(r"(?i)\bdatetime\s*\(\s*'now'\s*\)").expect("valid static regex"));
    if re_dt.is_match(&s) {
        s = re_dt.replace_all(&s, "CURRENT_TIMESTAMP").into_owned();
    }
    static RE_STRFTIME_EPOCH: OnceLock<Regex> = OnceLock::new();
    let re_epoch = RE_STRFTIME_EPOCH
        .get_or_init(|| Regex::new(r"(?i)\bstrftime\s*\(\s*'%s'\s*,\s*'now'\s*\)").expect("valid static regex"));
    if re_epoch.is_match(&s) {
        s = re_epoch.replace_all(&s, "EXTRACT(EPOCH FROM NOW())::BIGINT").into_owned();
    }

    // 9. GLOB -> POSIX regex match (~) using glob pattern conversion
    static RE_GLOB: OnceLock<Regex> = OnceLock::new();
    let re_glob =
        RE_GLOB.get_or_init(|| Regex::new(r"(?i)\b([A-Za-z_][A-Za-z0-9_.]*)\s+GLOB\s+\?").expect("valid static regex"));
    if re_glob.is_match(&s) {
        s = re_glob
            .replace_all(
                &s,
                "$1 ~ ('^' || replace(replace(regexp_replace(?, '([.^$+(){}|\\[\\]\\\\])', '\\\\\\1', 'g'), '*', '.*'), '?', '.') || '$')",
            )
            .into_owned();
    }

    // 10. sqlite_master / sqlite_schema table/index probes
    static RE_SQLITE_TABLE_PROBE: OnceLock<Regex> = OnceLock::new();
    let re_tbl = RE_SQLITE_TABLE_PROBE.get_or_init(|| {
        Regex::new(r"(?i)FROM\s+sqlite_(?:master|schema)\s+WHERE\s+type\s*=\s*'table'\s+AND\s+name\s*=\s*\?")
            .expect("valid static regex")
    });
    if re_tbl.is_match(&s) {
        s = re_tbl
            .replace_all(&s, "FROM information_schema.tables WHERE table_schema = current_schema() AND table_name = ?")
            .into_owned();
    }

    s
}

fn split_conflict_columns<'a>(table: &str, cols: &[&'a str]) -> Option<(Vec<&'a str>, Vec<&'a str>)> {
    if cols.is_empty() {
        return None;
    }
    let pk_names: &[&str] = match table {
        "storage_meta" => &["meta_key"],
        "storage_records" => &["namespace", "record_key"],
        "storage_command_receipts_v2" => &["command_key"],
        "storage_conversations" => &["id"],
        "storage_conversation_turns" => &["conversation_id", "turn_id"],
        "storage_plugin_rows" => &["namespace", "table_name", "row_key"],
        _ => &[cols[0]],
    };
    let pk: Vec<&'a str> = cols.iter().copied().filter(|c| pk_names.contains(c)).collect();
    if pk.is_empty() {
        return Some((vec![cols[0]], cols[1..].to_vec()));
    }
    let non_pk: Vec<&'a str> = cols.iter().copied().filter(|c| !pk.contains(c)).collect();
    Some((pk, non_pk))
}

// ── PgBackend Configuration ─────────────────────────────────────────────────

pub struct PgBackendConfig {
    pub data_dir: PathBuf,
    pub dsn: String,
    pub allow_schema_migration: bool,
    pub read_pool_size: usize,
    pub write_pool_size: usize,
    pub rpc_capacity: i64,
    pub transaction_timeout_s: f64,
    pub turn_projection_cache_mib: i64,
    pub max_lifetime_s: f64,
    pub idle_lifetime_s: f64,
}

fn read_dsn_file(path: &Path, label: &str) -> Result<String, String> {
    if !path.is_absolute() || !path.is_file() {
        return Err(format!("{label} must be an absolute readable file"));
    }
    let meta = std::fs::metadata(path).map_err(|_| format!("{label} is not readable"))?;
    if meta.len() == 0 || meta.len() > MAX_DSN_FILE_BYTES {
        return Err(format!("{label} has invalid size"));
    }
    let content = std::fs::read_to_string(path).map_err(|_| format!("{label} is not readable"))?;
    let dsn = content.trim().to_owned();
    if dsn.is_empty() || dsn.contains('\0') {
        return Err(format!("{label} contains an invalid DSN"));
    }
    Ok(dsn)
}

fn env_bounded_int(name: &str, default: i64, min: i64, max: i64) -> Result<i64, String> {
    let val = match std::env::var(name).ok().filter(|v| !v.trim().is_empty()) {
        Some(raw) => raw.trim().parse::<i64>().map_err(|_| format!("invalid {name}"))?,
        None => default,
    };
    if !(min..=max).contains(&val) {
        return Err(format!("{name} must be between {min} and {max}"));
    }
    Ok(val)
}

fn env_bounded_float(name: &str, default: f64, min: f64, max: f64) -> Result<f64, String> {
    let val = match std::env::var(name).ok().filter(|v| !v.trim().is_empty()) {
        Some(raw) => raw.trim().parse::<f64>().map_err(|_| format!("invalid {name}"))?,
        None => default,
    };
    if !(min..=max).contains(&val) {
        return Err(format!("{name} must be between {min} and {max}"));
    }
    Ok(val)
}

impl PgBackendConfig {
    pub fn from_environment(
        data_dir: PathBuf,
        cli_dsn: Option<String>,
        cli_dsn_file: Option<PathBuf>,
        cli_allow_schema_migration: bool,
    ) -> Result<Self, String> {
        let allow_override = std::env::var("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE").as_deref() == Ok("1");
        let test_backend = std::env::var("TOFU_STORAGE_TEST_BACKEND").unwrap_or_default().trim().to_lowercase();

        let dsn = if let Some(explicit) = cli_dsn.filter(|v| !v.trim().is_empty()) {
            explicit.trim().to_owned()
        } else if let Some(file) = cli_dsn_file {
            read_dsn_file(&file, "--dsn-file")?
        } else {
            let prod_file = std::env::var("TOFU_POSTGRES_DSN_FILE").unwrap_or_default().trim().to_owned();
            if !prod_file.is_empty() {
                read_dsn_file(Path::new(&prod_file), "TOFU_POSTGRES_DSN_FILE")?
            } else {
                let test_file =
                    std::env::var("TOFU_STORAGE_TEST_POSTGRES_DSN_FILE").unwrap_or_default().trim().to_owned();
                if allow_override && !test_file.is_empty() {
                    read_dsn_file(Path::new(&test_file), "TOFU_STORAGE_TEST_POSTGRES_DSN_FILE")?
                } else {
                    return Err(
                        "PostgreSQL backend requires --dsn, --dsn-file, TOFU_POSTGRES_DSN_FILE, or TOFU_STORAGE_TEST_POSTGRES_DSN_FILE".into(),
                    );
                }
            }
        };

        let _ = PgConfig::parse_dsn(&dsn).map_err(|e| e.message().to_owned())?;

        Ok(Self {
            data_dir,
            dsn,
            allow_schema_migration: cli_allow_schema_migration || !test_backend.is_empty(),
            read_pool_size: env_bounded_int("TOFU_STORAGE_PG_READ_POOL", 32, 1, 256)? as usize,
            write_pool_size: env_bounded_int("TOFU_STORAGE_PG_WRITE_POOL", 16, 1, 128)? as usize,
            rpc_capacity: env_bounded_int("TOFU_STORAGE_RPC_CAPACITY", 64, 2, 256)?,
            transaction_timeout_s: env_bounded_float("TOFU_STORAGE_TRANSACTION_TIMEOUT_S", 5.0, 1.0, 120.0)?,
            turn_projection_cache_mib: env_bounded_int("TOFU_STORAGE_TURN_PROJECTION_CACHE_MIB", 16, 8, 1024)?,
            max_lifetime_s: 900.0,
            idle_lifetime_s: 60.0,
        })
    }
}

// ── PgBackend ───────────────────────────────────────────────────────────────

struct PgMetrics {
    queries: u64,
    commands: u64,
    retries: u64,
    failures: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TxPhase {
    Begin,
    Execute,
    Commit,
    Rollback,
}

pub struct PgBackend {
    pub config: PgBackendConfig,
    read_pool: PgPool,
    write_pool: PgPool,
    pub event_read_epoch: String,
    pub worker_control: WorkerControl,
    pub lease_clock: Option<WorkerLeaseClock>,
    preflight: Value,
    metrics: Mutex<PgMetrics>,
    turn_projection_cache: TurnProjectionCache,
    closed: Mutex<bool>,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn run_operation<T>(operation: impl FnOnce() -> OpResult<T>) -> OpResult<T> {
    match catch_unwind(AssertUnwindSafe(operation)) {
        Ok(result) => result,
        Err(_) => Err(Failure::Internal("operation panicked".into())),
    }
}

impl PgBackend {
    /// Start the PostgreSQL backend: durability preflight, schema validation/migration,
    /// and isolated read/write demand pools (`adapters/postgres.py::PostgresBackend.start`).
    pub fn start(config: PgBackendConfig) -> Result<Self, StorageError> {
        std::fs::create_dir_all(&config.data_dir)
            .map_err(|_| StorageError::retryable("database_unavailable", "PostgreSQL data dir is unavailable", 100))?;
        let fs_preflight = mount::filesystem_preflight(&config.data_dir)?;
        if config.dsn.trim().is_empty() {
            return Err(StorageError::new("database_unavailable", "External PostgreSQL DSN is missing"));
        }

        let base_pg = PgConfig::parse_dsn(&config.dsn).map_err(|e| e.to_storage_error())?;
        let probe_cfg = base_pg
            .clone()
            .with_application_name("tofu-storage-sidecar-startup")
            .with_connect_timeout(Duration::from_secs(5));
        let mut probe = PgConnection::connect(&probe_cfg).map_err(|e| e.to_storage_error())?;

        let settings = (|| -> Result<Value, StorageError> {
            probe.begin().map_err(|e| e.to_storage_error())?;
            let row = probe
                .query_one(
                    "SELECT current_setting('fsync') AS fsync, \
                     current_setting('synchronous_commit') AS synchronous_commit, \
                     current_setting('full_page_writes') AS full_page_writes, \
                     current_setting('data_checksums') AS data_checksums, \
                     current_setting('max_connections')::int AS max_connections, \
                     pg_is_in_recovery() AS in_recovery",
                    &[],
                )
                .map_err(|e| e.to_storage_error())?
                .ok_or_else(|| StorageError::new("database_unavailable", "PostgreSQL durability preflight failed"))?;

            let fsync = row.text("fsync");
            let sync_commit = row.text("synchronous_commit");
            let full_page = row.text("full_page_writes");
            let data_checksums = row.text("data_checksums");
            let max_connections = row.opt_int("max_connections").unwrap_or(0);
            let in_recovery = row.get("in_recovery").truthy();

            if fsync != "on"
                || !matches!(sync_commit.as_str(), "on" | "remote_apply")
                || full_page != "on"
                || in_recovery
            {
                return Err(StorageError::new("database_unavailable", "PostgreSQL durability preflight failed"));
            }

            {
                let startup_session = Session::new_postgres(&mut probe, "", None, config.allow_schema_migration);
                if config.allow_schema_migration {
                    schema::initialize_schema(&startup_session).map_err(|f| map_failure(f, false))?;
                    for statement in schema::deferred_index_statements_postgres() {
                        startup_session.execute(&statement, &[]).map_err(|f| map_failure(f, false))?;
                    }
                    for index_name in schema::OBSOLETE_DEFERRED_INDEX_NAMES {
                        startup_session
                            .execute(&format!("DROP INDEX IF EXISTS {index_name}"), &[])
                            .map_err(|f| map_failure(f, false))?;
                    }
                } else {
                    schema::validate_schema_version(&startup_session)?;
                }
            }
            if config.allow_schema_migration {
                probe.commit().map_err(|e| e.to_storage_error())?;
            } else {
                probe.rollback().map_err(|e| e.to_storage_error())?;
            }

            Ok(json!({
                "fsync": fsync,
                "synchronous_commit": sync_commit,
                "full_page_writes": full_page,
                "data_checksums": data_checksums,
                "max_connections": max_connections,
            }))
        })();

        let settings = match settings {
            Ok(val) => {
                probe.terminate();
                val
            }
            Err(err) => {
                let _ = probe.rollback();
                probe.terminate();
                return Err(err);
            }
        };

        let max_life = Duration::from_secs_f64(config.max_lifetime_s);
        let idle_life = Duration::from_secs_f64(config.idle_lifetime_s);
        let read_pool = PgPool::new(
            base_pg.clone().with_application_name("tofu-storage-read"),
            config.read_pool_size,
            max_life,
            idle_life,
        );
        let write_pool = PgPool::new(
            base_pg.with_application_name("tofu-storage-write"),
            config.write_pool_size,
            max_life,
            idle_life,
        );

        let mut preflight = fs_preflight;
        if let Some(obj) = preflight.as_object_mut() {
            obj.insert(
                "durability".into(),
                json!({
                    "fsync": settings["fsync"],
                    "synchronous_commit": settings["synchronous_commit"],
                    "full_page_writes": settings["full_page_writes"],
                    "data_checksums": settings["data_checksums"],
                }),
            );
            obj.insert("read_pool_capacity".into(), json!(0));
            obj.insert("write_pool_capacity".into(), json!(0));
            obj.insert("read_idle_reuse_hint".into(), json!(config.read_pool_size));
            obj.insert("write_idle_reuse_hint".into(), json!(config.write_pool_size));
            obj.insert("server_max_connections".into(), settings["max_connections"].clone());
            obj.insert(
                "schema_migration_authority".into(),
                json!(if config.allow_schema_migration { "test-only" } else { "external-job" }),
            );
        }

        let turn_projection_cache = TurnProjectionCache::new(config.turn_projection_cache_mib * 1024 * 1024);

        Ok(Self {
            config,
            read_pool,
            write_pool,
            event_read_epoch: uuid::Uuid::new_v4().simple().to_string(),
            worker_control: WorkerControl::default(),
            lease_clock: None,
            preflight,
            metrics: Mutex::new(PgMetrics { queries: 0, commands: 0, retries: 0, failures: 0 }),
            turn_projection_cache,
            closed: Mutex::new(false),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn transaction<T>(
        &self,
        pool: &PgPool,
        operation: &dyn Fn(&Session<'_>) -> OpResult<T>,
        deadline: Instant,
        readonly: bool,
        retries: usize,
        consistent_snapshot: bool,
        transaction_timeout_s: Option<f64>,
        replay_safe: bool,
    ) -> Result<T, StorageError> {
        if let Some(override_s) = transaction_timeout_s {
            if !(0.05..=300.0).contains(&override_s) {
                return Err(StorageError::protocol("Invalid storage transaction timeout override"));
            }
        }
        let mut attempt = 0usize;
        loop {
            let mut lease = pool.acquire(deadline)?;
            let mut phase = TxPhase::Begin;
            let now = Instant::now();
            let budget_s = transaction_timeout_s.unwrap_or(self.config.transaction_timeout_s);
            let remaining_s = deadline.saturating_duration_since(now).as_secs_f64().min(budget_s);
            let remaining_ms = ((remaining_s * 1000.0) as i64).max(1);
            let lock_ms = remaining_ms.min(2000);

            let outcome: OpResult<(T, Option<crate::session::WorkerHints>)> = (|| {
                let conn = lease.connection_mut();
                let _ = conn.set_io_timeout(Some(Duration::from_millis((remaining_ms as u64).saturating_add(2000))));
                conn.begin()?;
                if readonly {
                    if consistent_snapshot {
                        conn.simple_query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")?;
                    } else {
                        conn.simple_query("SET TRANSACTION READ ONLY")?;
                    }
                }
                conn.query_one("SELECT set_config('statement_timeout', $1, true)", &params![remaining_ms.to_string()])?;
                conn.query_one("SELECT set_config('lock_timeout', $1, true)", &params![lock_ms.to_string()])?;
                conn.query_one(
                    "SELECT set_config('idle_in_transaction_session_timeout', $1, true)",
                    &params![remaining_ms.to_string()],
                )?;

                phase = TxPhase::Execute;
                let (value, hints) = {
                    let session =
                        Session::new_postgres(conn, &self.event_read_epoch, self.lease_clock.as_ref(), !readonly)
                            .with_turn_projection_cache(&self.turn_projection_cache);
                    let value = run_operation(|| operation(&session))?;
                    (value, session.worker_hints.into_inner())
                };

                if readonly {
                    phase = TxPhase::Rollback;
                    conn.rollback()?;
                    Ok((value, None))
                } else {
                    phase = TxPhase::Commit;
                    conn.commit()?;
                    Ok((value, Some(hints)))
                }
            })();

            match outcome {
                Ok((value, hints)) => {
                    pool.release(lease);
                    if let Some(hints) = hints {
                        self.worker_control.publish(
                            hints.queue_changed,
                            &hints.cancelled_tasks,
                            &hints.conversation_changes,
                        );
                    }
                    return Ok(value);
                }
                Err(failure) => {
                    if matches!(&failure, Failure::Postgres(e) if e.is_connection_broken())
                        || lease.connection_mut().rollback().is_err()
                    {
                        lease.mark_broken();
                    }
                    pool.release(lease);

                    let mapped = map_failure(failure, Instant::now() >= deadline);
                    let can_retry = mapped.retryable
                        && attempt < retries
                        && (phase != TxPhase::Commit || replay_safe)
                        && Instant::now() + Duration::from_millis(20) < deadline;
                    if can_retry {
                        attempt += 1;
                        lock_unpoisoned(&self.metrics).retries += 1;
                        std::thread::sleep(Duration::from_millis(10 * (1u64 << attempt)));
                        continue;
                    }
                    lock_unpoisoned(&self.metrics).failures += 1;
                    return Err(mapped);
                }
            }
        }
    }

    pub fn query<T>(
        &self,
        operation_name: &str,
        operation: impl Fn(&Session<'_>) -> OpResult<T>,
        deadline: Instant,
    ) -> Result<T, StorageError> {
        let result = self.transaction(
            &self.read_pool,
            &operation,
            deadline,
            true,
            1,
            matches!(
                operation_name,
                "turn.context.read" | tofu_contracts::headless_client_sqlite::REPLAY_PAGE_OPERATION
            ),
            None,
            true,
        )?;
        lock_unpoisoned(&self.metrics).queries += 1;
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn command(
        &self,
        operation_name: &str,
        payload_digest: &str,
        command_id: Option<&str>,
        operation: &dyn Fn(&Session<'_>) -> OpResult<Value>,
        deadline: Instant,
        receipt_required: bool,
        transaction_timeout_s: Option<f64>,
    ) -> Result<Value, StorageError> {
        if receipt_required && !command_id.is_some_and(|id| !id.is_empty() && id.chars().count() <= 200) {
            return Err(StorageError::protocol("A valid command_id is required"));
        }
        let identity = if receipt_required {
            Some(receipt::command_receipt_identity_v2(command_id.unwrap_or_default(), operation_name, payload_digest)?)
        } else {
            None
        };
        if *lock_unpoisoned(&self.closed) {
            return Err(StorageError::retryable("database_unavailable", "PostgreSQL write pool is not ready", 100));
        }

        let transactional = |session: &Session<'_>| -> OpResult<Value> {
            if let Some((command_key, request_digest)) = &identity {
                session.fetch_one(
                    "SELECT pg_advisory_xact_lock(hashtext(?)) AS locked",
                    &params![command_id.unwrap_or_default()],
                )?;
                let rows = session.fetch_all(
                    receipt::COMMAND_RECEIPT_LOOKUP_SQL,
                    &params![
                        operation_name,
                        payload_digest,
                        command_id.unwrap_or_default(),
                        operation_name,
                        request_digest.clone(),
                        command_key.clone()
                    ],
                )?;
                if let Some(replay) = receipt::decode_command_receipt_lookup(&rows)? {
                    return Ok(replay);
                }
            }
            let response = operation(session)?;
            if let Some((command_key, request_digest)) = &identity {
                if receipt::receipt_cacheable(&response) {
                    session.execute(
                        "INSERT INTO storage_command_receipts_v2(command_key, operation, request_digest, \
                         response_json, committed_at_ms) VALUES (?, ?, ?, ?, ?)",
                        &params![
                            command_key.clone(),
                            operation_name,
                            request_digest.clone(),
                            SqlValue::Blob(receipt::encode_receipt_response(operation_name, &response)),
                            now_ms()
                        ],
                    )?;
                }
            }
            Ok(response)
        };

        let result = self.transaction(
            &self.write_pool,
            &transactional,
            deadline,
            false,
            3,
            false,
            transaction_timeout_s,
            receipt_required,
        )?;
        lock_unpoisoned(&self.metrics).commands += 1;
        Ok(result)
    }

    pub fn health(&self, deadline: Instant) -> Value {
        let deadline = deadline.min(Instant::now() + Duration::from_secs_f64(self.config.transaction_timeout_s));
        let closed = *lock_unpoisoned(&self.closed);
        let ready = if closed {
            false
        } else if let Ok(mut lease) = self.read_pool.acquire(deadline) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let connection = lease.connection_mut();
            let ready = !remaining.is_zero()
                && connection.set_io_timeout(Some(remaining)).is_ok()
                && connection.query_one("SELECT 1 AS ready", &[]).is_ok_and(|row| row.is_some())
                && Instant::now() < deadline;
            if !ready {
                lease.mark_broken();
            }
            self.read_pool.release(lease);
            ready
        } else {
            false
        };
        json!({
            "ready": ready,
            "backend": "postgres",
            "protocol": "storage.v1",
            "preflight": self.preflight,
            "authority_implementation": "rust",
        })
    }

    pub(crate) fn startup_preflight(&self) -> &Value {
        &self.preflight
    }

    pub fn diagnostic_locator(&self) -> Value {
        // Credential-free locator: never publish DSN/credentials into the lease file.
        json!({
            "format": "tofu.storage-locator/v1",
            "backend": "postgres",
        })
    }

    pub fn metrics(&self) -> Value {
        let m = lock_unpoisoned(&self.metrics);
        let rp = self.read_pool.metrics();
        let wp = self.write_pool.metrics();
        let rp_rot = rp["connections_num"].as_i64().unwrap_or(0) - rp["pool_size"].as_i64().unwrap_or(0);
        let wp_rot = wp["connections_num"].as_i64().unwrap_or(0) - wp["pool_size"].as_i64().unwrap_or(0);
        json!({
            "backend": "postgres",
            "queries": m.queries,
            "commands": m.commands,
            "retries": m.retries,
            "failures": m.failures,
            "read_pool_available": rp["pool_available"],
            "write_pool_available": wp["pool_available"],
            "read_pool_rotations": rp_rot.max(0),
            "write_pool_rotations": wp_rot.max(0),
            "read_pool": rp,
            "write_pool": wp,
            "turn_projection_cache": self.turn_projection_cache.stats(),
        })
    }

    pub fn integrity_check(&self, deadline: Instant) -> Result<Value, StorageError> {
        self.query(
            "system.integrity_check",
            |session| Ok(postgres_integrity_report(session.fetch_one(POSTGRES_INTEGRITY_QUERY, &[])?)?),
            deadline,
        )
    }

    pub fn backup(&self, _deadline: Instant) -> Result<Value, StorageError> {
        Err(StorageError::protocol("External PostgreSQL backups are platform-managed"))
    }

    pub fn baseline(&self, deadline: Instant) -> Result<Value, StorageError> {
        self.query(
            "system.baseline",
            |session| {
                let rows = session.fetch_all(
                    "SELECT tablename AS name FROM pg_tables WHERE schemaname = 'public' ORDER BY tablename",
                    &[],
                )?;
                let mut tables = Vec::with_capacity(rows.len());
                for row in rows {
                    if Instant::now() >= deadline {
                        return Err(StorageError::retryable(
                            "database_timeout",
                            "Storage baseline deadline expired",
                            100,
                        )
                        .into());
                    }
                    let name = row.text("name");
                    let ident = name.replace('"', "\"\"");
                    let count_row = session.fetch_one(&format!("SELECT COUNT(*) AS count FROM \"{ident}\""), &[])?;
                    let count = count_row.and_then(|r| r.opt_int("count")).unwrap_or(0);
                    tables.push(json!({"name": name, "rows": count}));
                }
                let index_rows = session.fetch_all(
                    "SELECT indexname AS name FROM pg_indexes WHERE schemaname = 'public' ORDER BY indexname",
                    &[],
                )?;
                let indexes: Vec<String> = index_rows.into_iter().map(|r| r.text("name")).collect();
                let version = session
                    .fetch_one("SELECT meta_value FROM storage_meta WHERE meta_key = ?", &params!["schema_version"])?
                    .and_then(|r| r.get("meta_value").as_int());
                Ok(json!({
                    "backend": "postgres",
                    "schema_version": version,
                    "tables": tables,
                    "indexes": indexes,
                }))
            },
            deadline,
        )
    }

    pub fn close(&self) {
        *lock_unpoisoned(&self.closed) = true;
        self.read_pool.begin_close();
        self.write_pool.begin_close();
        self.read_pool.close();
        self.write_pool.close();
        self.worker_control.close();
        self.turn_projection_cache.clear();
    }
}

// ── One-shot External PostgreSQL Migration & Cutover Quiescence ─────────────

fn postgres_integrity_report(row: Option<Row>) -> Result<Value, StorageError> {
    let row =
        row.ok_or_else(|| StorageError::new("database_unavailable", "PostgreSQL integrity check returned no rows"))?;
    Ok(json!({"ok": row.get("ok").truthy(), "checksums": row.text("checksums")}))
}

/// Report the existing primary and checksums witness from a configured external store.
pub fn inspect_external_postgres_integrity(dsn: &str) -> Result<Value, StorageError> {
    let cfg = PgConfig::parse_dsn(dsn)
        .map_err(|error| error.to_storage_error())?
        .with_application_name("tofu-storage-integrity-check")
        .with_connect_timeout(Duration::from_secs(10));
    let mut connection = PgConnection::connect(&cfg).map_err(|error| error.to_storage_error())?;
    let outcome = connection
        .query_one(POSTGRES_INTEGRITY_QUERY, &[])
        .map_err(|error| error.to_storage_error())
        .and_then(postgres_integrity_report);
    connection.terminate();

    let mut report = outcome?;
    if report["ok"] != true {
        return Err(StorageError::new("database_unavailable", "PostgreSQL is in recovery"));
    }
    report["backend"] = json!("postgres");
    Ok(report)
}

/// `lib/storage_authority_sql/migrate.py::migrate_external_postgres`.
pub fn migrate_external_postgres(dsn: &str) -> Result<i64, StorageError> {
    let cfg = PgConfig::parse_dsn(dsn)
        .map_err(|e| e.to_storage_error())?
        .with_application_name("tofu-storage-migrate")
        .with_connect_timeout(Duration::from_secs(10));
    let mut conn = PgConnection::connect(&cfg).map_err(|e| e.to_storage_error())?;

    let migrate_result = (|| -> Result<i64, StorageError> {
        conn.begin().map_err(|e| e.to_storage_error())?;
        {
            let session = Session::new_postgres(&mut conn, "", None, true);
            session.lock_key("tofu.storage", "schema-migration");
            schema::initialize_schema(&session).map_err(|f| map_failure(f, false))?;
            for statement in schema::deferred_index_statements_postgres() {
                session.execute(&statement, &[]).map_err(|f| map_failure(f, false))?;
            }
            for index_name in schema::OBSOLETE_DEFERRED_INDEX_NAMES {
                session
                    .execute(&format!("DROP INDEX IF EXISTS {index_name}"), &[])
                    .map_err(|f| map_failure(f, false))?;
            }
        }
        conn.commit().map_err(|e| e.to_storage_error())?;

        conn.begin().map_err(|e| e.to_storage_error())?;
        let version = {
            let session = Session::new_postgres(&mut conn, "", None, false);
            schema::validate_schema_version(&session)?
        };
        conn.rollback().map_err(|e| e.to_storage_error())?;
        Ok(version)
    })();

    if migrate_result.is_err() {
        let _ = conn.rollback();
    }
    conn.terminate();
    migrate_result
}

/// `scripts/activate_sqlite_cutover.py::_pg_quiescence` over pure-Rust PG wire v3.
pub fn pg_quiescence(dsn: &str) -> Result<Value, StorageError> {
    let cfg = PgConfig::parse_dsn(dsn)
        .map_err(|e| e.to_storage_error())?
        .with_application_name("tofu-sqlite-cutover-check")
        .with_connect_timeout(Duration::from_secs(10));
    let mut conn = PgConnection::connect(&cfg).map_err(|e| e.to_storage_error())?;
    let result = (|| -> Result<Value, StorageError> {
        let ro_out = conn.simple_query("SHOW default_transaction_read_only").map_err(|e| e.to_storage_error())?;
        let ro_text = ro_out
            .first()
            .and_then(|q| q.rows.first())
            .map(|r| r.first().text_or_empty().trim().to_ascii_lowercase())
            .unwrap_or_default();
        let read_only = ro_text == "on";

        let peers_rows = conn
            .query_rows(
                "SELECT pid, application_name, state \
                 FROM pg_stat_activity \
                 WHERE datname=current_database() \
                   AND pid <> pg_backend_pid() \
                   AND backend_type='client backend' \
                 ORDER BY pid",
                &[],
            )
            .map_err(|e| e.to_storage_error())?;
        let peer_sample: Vec<Value> = peers_rows
            .iter()
            .take(10)
            .map(|r| json!([r.opt_int("pid").unwrap_or(0), r.text("application_name"), r.text("state"),]))
            .collect();
        Ok(json!({
            "default_transaction_read_only": read_only,
            "other_client_sessions": peers_rows.len(),
            "peer_sample": peer_sample,
        }))
    })();
    conn.terminate();
    result
}
