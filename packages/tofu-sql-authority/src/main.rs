//! Process entry point (`lib/storage_authority_sql/__main__.py` and
//! `lib/storage_authority_sql/cli.py`): the same environment, project lease,
//! stdout startup envelope, stdin/PPID ownership channel, and offline SQLite
//! maintenance commands as the Python Sidecar.
//!
//! Commands:
//! - `tofu-sql-authority [serve] [--root <project_root>]`
//! - `tofu-sql-authority unported`
//! - `tofu-sql-authority status [--root <project_root>] [--json]`
//! - `tofu-sql-authority preflight [--root <project_root>] [--json]`
//! - `tofu-sql-authority preflight-import-source --db <offline_snapshot> [--json]`, optionally with one record, conversation or Turn selector pair
//! - `tofu-sql-authority backup [--root <project_root>] [--json]`
//! - `tofu-sql-authority baseline [--root <project_root>] [--json]`
//! - `tofu-sql-authority integrity-check [--root <project_root>] [--json]`
//! - `tofu-sql-authority pg-integrity-check --dsn-file <path> [--json]`
//! - `tofu-sql-authority restore --backup <path> --confirm [--root <project_root>] [--json]`
//! - `tofu-sql-authority retire-fastpath --confirm [--root <project_root>] [--json]`
//! - `tofu-sql-authority cutover-check [--root <project_root>] [--json]`
//! - `tofu-sql-authority handoff --target-host <host> [--force] [--reason <text>] [--root <project_root>] [--json]`
//! - `tofu-sql-authority integration-status --root <path> --user-id <n> [--data-dir <path>] [--project-root <path>] [--json]`
//! - `tofu-sql-authority inspect --conv-id <id> [--db <path> | --data-dir <path> | --root <path>] [--user-id <n>] [--json]`
//! - `tofu-sql-authority deep-clean [--root <project_root>] (--analyze | --offline | --retire-rollback <basename>) [--ttl-days <f>] [--no-vacuum | --low-space] [--retire-legacy-conversation-mirrors] [--confirm] [--json]`

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

mod connection_handoff;

use connection_handoff::ConnectionHandoff;
use serde_json::{json, Value};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::error::StorageError;
use tofu_sql_authority::lease::ProjectLease;
use tofu_sql_authority::maintenance;
use tofu_sql_authority::maintenance_sqlite_cutover;
use tofu_sql_authority::pg_backend::{self, PgBackend, PgBackendConfig};
use tofu_sql_authority::server::{Server, PROTOCOL_VERSION};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

#[derive(Debug, PartialEq)]
enum PgMaintenanceAction {
    Migrate,
    IntegrityCheck,
}

#[derive(Debug, PartialEq)]
enum ImportSourcePoint {
    Record(String, String),
    Conversation(String, i64),
    Turn(String, i64),
}

#[derive(Debug, PartialEq)]
enum Command {
    Serve {
        root: Option<PathBuf>,
        backend: Option<String>,
        dsn: Option<String>,
        dsn_file: Option<PathBuf>,
        allow_schema_migration: bool,
    },
    Unported,
    PgMaintenance {
        action: PgMaintenanceAction,
        dsn: Option<String>,
        dsn_file: Option<PathBuf>,
        json_output: bool,
    },
    InitSqlite {
        db: PathBuf,
        json_output: bool,
    },
    PreflightImportSource {
        db: PathBuf,
        point: Option<ImportSourcePoint>,
        json_output: bool,
    },
    SettleSource {
        db: PathBuf,
        execute: bool,
        max_rows: i64,
        json_output: bool,
    },
    ResolveSqliteAuthority {
        root: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        db: Option<PathBuf>,
        json_output: bool,
    },
    SqliteCutover {
        action: SqliteCutoverAction,
        json_output: bool,
    },
    Status {
        root: Option<PathBuf>,
        json_output: bool,
    },
    Preflight {
        root: Option<PathBuf>,
        json_output: bool,
    },
    Backup {
        root: Option<PathBuf>,
        json_output: bool,
    },
    Baseline {
        root: Option<PathBuf>,
        json_output: bool,
    },
    IntegrityCheck {
        root: Option<PathBuf>,
        json_output: bool,
    },
    Restore {
        root: Option<PathBuf>,
        backup: PathBuf,
        json_output: bool,
    },
    RetireFastpath {
        root: Option<PathBuf>,
        json_output: bool,
    },
    IntegrationStatus {
        root: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        project_root: Option<String>,
        user_id: i64,
        json_output: bool,
    },
    CutoverCheck {
        root: Option<PathBuf>,
        json_output: bool,
    },
    Handoff {
        root: Option<PathBuf>,
        target_host: String,
        force: bool,
        reason: String,
        json_output: bool,
    },
    Inspect {
        root: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        db: Option<PathBuf>,
        conv_id: String,
        user_id: Option<i64>,
        json_output: bool,
    },
    DeepClean {
        root: Option<PathBuf>,
        mode: DeepCleanMode,
        ttl_days: f64,
        no_vacuum: bool,
        low_space: bool,
        retire_legacy_conversation_mirrors: bool,
        confirm: bool,
        json_output: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum DeepCleanMode {
    Analyze,
    Offline,
    RetireRollback(String),
}

#[derive(Debug, PartialEq, Eq)]
enum SqliteCutoverAction {
    Validate {
        candidate: PathBuf,
        report: PathBuf,
        data_dir: PathBuf,
    },
    Activate {
        candidate: PathBuf,
        report: PathBuf,
        canonical: PathBuf,
        data_dir: PathBuf,
        owner_approved: bool,
        source_still_read_only: bool,
    },
    VerifyMarker {
        db: PathBuf,
        data_dir: PathBuf,
    },
    PgHistory {
        pgdata: PathBuf,
        data_dir: PathBuf,
    },
    PgQuiescence {
        dsn: Option<String>,
        dsn_file: Option<PathBuf>,
    },
}

fn parse_root_flag(items: &[String], index: &mut usize) -> Result<Option<PathBuf>, String> {
    let arg = items[*index].as_str();
    if arg == "--root" {
        *index += 1;
        let Some(value) = items.get(*index) else {
            return Err("--root requires a path".into());
        };
        if value.trim().is_empty() {
            return Err("--root requires a non-empty path".into());
        }
        *index += 1;
        return Ok(Some(PathBuf::from(value)));
    }
    if let Some(value) = arg.strip_prefix("--root=") {
        if value.trim().is_empty() {
            return Err("--root requires a non-empty path".into());
        }
        *index += 1;
        return Ok(Some(PathBuf::from(value)));
    }
    Ok(None)
}

fn parse_simple_maintenance_args(items: &[String]) -> Result<(Option<PathBuf>, bool), String> {
    let mut root = None;
    let mut json_output = false;
    let mut index = 1usize;
    while index < items.len() {
        if let Some(parsed_root) = parse_root_flag(items, &mut index)? {
            root = Some(parsed_root);
            continue;
        }
        match items[index].as_str() {
            "--json" => {
                json_output = true;
                index += 1;
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok((root, json_output))
}

fn parse_flag_value(items: &[String], index: &mut usize, name: &str) -> Result<Option<String>, String> {
    let arg = items[*index].as_str();
    if arg == name {
        *index += 1;
        let Some(value) = items.get(*index) else {
            return Err(format!("{name} requires a value"));
        };
        if value.trim().is_empty() {
            return Err(format!("{name} requires a non-empty value"));
        }
        *index += 1;
        return Ok(Some(value.clone()));
    }
    let prefix = format!("{name}=");
    if let Some(value) = arg.strip_prefix(&prefix) {
        if value.trim().is_empty() {
            return Err(format!("{name} requires a non-empty value"));
        }
        *index += 1;
        return Ok(Some(value.to_owned()));
    }
    Ok(None)
}

fn parse_args<I, S>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let items: Vec<String> = args.into_iter().map(|item| item.as_ref().to_owned()).collect();
    if items.is_empty() {
        return Ok(Command::Serve {
            root: None,
            backend: None,
            dsn: None,
            dsn_file: None,
            allow_schema_migration: false,
        });
    }
    match items[0].as_str() {
        "unported" => {
            if items.len() > 1 {
                return Err(format!("unexpected argument {:?} for unported", items[1]));
            }
            return Ok(Command::Unported);
        }
        operation @ ("pg-migrate" | "pg-integrity-check") => {
            let mut dsn = None;
            let mut dsn_file = None;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(v) = parse_flag_value(&items, &mut index, "--dsn")? {
                    dsn = Some(v);
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--dsn-file")? {
                    dsn_file = Some(PathBuf::from(v));
                } else if items[index] == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {:?}", items[index]));
                }
            }
            if dsn.is_none() && dsn_file.is_none() {
                return Err(format!("{operation} requires --dsn or --dsn-file"));
            }
            let action = if operation == "pg-migrate" {
                PgMaintenanceAction::Migrate
            } else {
                PgMaintenanceAction::IntegrityCheck
            };
            return Ok(Command::PgMaintenance { action, dsn, dsn_file, json_output });
        }
        operation @ ("init-sqlite" | "preflight-import-source") => {
            let mut db = None;
            let mut record_namespace = None;
            let mut record_key = None;
            let mut conversation_id = None;
            let mut conversation_owner = None;
            let mut turn_id = None;
            let mut turn_owner = None;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(v) = parse_flag_value(&items, &mut index, "--db")? {
                    db = Some(PathBuf::from(v));
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--record-namespace")? {
                    record_namespace = Some(v);
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--record-key")? {
                    record_key = Some(v);
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--conversation-id")? {
                    conversation_id = Some(v);
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--conversation-owner-id")? {
                    conversation_owner = Some(v.parse::<i64>().ok().filter(|owner| *owner > 0)
                        .ok_or("--conversation-owner-id requires a positive SQLite user id")?);
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--turn-id")? {
                    turn_id = Some(v);
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--turn-owner-id")? {
                    turn_owner = Some(v.parse::<i64>().ok().filter(|owner| *owner > 0)
                        .ok_or("--turn-owner-id requires a positive SQLite user id")?);
                } else if items[index] == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {:?}", items[index]));
                }
            }
            let Some(db) = db else {
                return Err(format!("{operation} requires --db"));
            };
            if operation == "init-sqlite" && (record_namespace.is_some() || record_key.is_some()) {
                return Err("record witness arguments require preflight-import-source".into());
            }
            if record_namespace.is_some() != record_key.is_some() {
                return Err("preflight-import-source requires --record-namespace and --record-key together".into());
            }
            if conversation_id.is_some() != conversation_owner.is_some() {
                return Err("preflight-import-source requires --conversation-id and --conversation-owner-id together".into());
            }
            if conversation_id.is_some() && (operation == "init-sqlite" || record_namespace.is_some()) {
                return Err("conversation witness arguments require preflight-import-source without record selectors".into());
            }
            if turn_id.is_some() != turn_owner.is_some() {
                return Err("preflight-import-source requires --turn-id and --turn-owner-id together".into());
            }
            if turn_id.is_some() && (operation == "init-sqlite" || record_namespace.is_some() || conversation_id.is_some()) {
                return Err("turn witness arguments require preflight-import-source without other selectors".into());
            }
            let point = record_namespace.zip(record_key).map(|(namespace, key)| ImportSourcePoint::Record(namespace, key))
                .or_else(|| conversation_id.zip(conversation_owner).map(|(id, owner)| ImportSourcePoint::Conversation(id, owner)))
                .or_else(|| turn_id.zip(turn_owner).map(|(id, owner)| ImportSourcePoint::Turn(id, owner)));
            return Ok(if operation == "init-sqlite" {
                Command::InitSqlite { db, json_output }
            } else {
                Command::PreflightImportSource {
                    db,
                    point,
                    json_output,
                }
            });
        }
        "settle-source" => {
            let mut db = None;
            let mut execute = false;
            let mut max_rows: i64 = 8;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(v) = parse_flag_value(&items, &mut index, "--db")? {
                    db = Some(PathBuf::from(v));
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--max-rows")? {
                    max_rows = v.trim().parse::<i64>().map_err(|_| "--max-rows must be a positive integer")?;
                    if max_rows < 1 {
                        return Err("--max-rows must be a positive integer".into());
                    }
                } else if items[index] == "--execute" {
                    execute = true;
                    index += 1;
                } else if items[index] == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {:?}", items[index]));
                }
            }
            let Some(db) = db else {
                return Err("settle-source requires --db".into());
            };
            return Ok(Command::SettleSource { db, execute, max_rows, json_output });
        }
        "resolve-sqlite-authority" => {
            let mut root = None;
            let mut data_dir = None;
            let mut db = None;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
                    root = Some(parsed_root);
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--data-dir")? {
                    data_dir = Some(PathBuf::from(v));
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--db")? {
                    db = Some(PathBuf::from(v));
                } else if items[index] == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {:?}", items[index]));
                }
            }
            return Ok(Command::ResolveSqliteAuthority { root, data_dir, db, json_output });
        }
        "sqlite-cutover" => {
            let Some(sub) = items.get(1).map(String::as_str) else {
                return Err("sqlite-cutover requires a subcommand: validate, activate, verify-marker, pg-history, or pg-quiescence".into());
            };
            let mut index = 2usize;
            let mut candidate = None;
            let mut report = None;
            let mut canonical = None;
            let mut data_dir = None;
            let mut db = None;
            let mut pgdata = None;
            let mut dsn = None;
            let mut dsn_file = None;
            let mut owner_approved = false;
            let mut source_still_read_only = false;
            let mut json_output = false;
            while index < items.len() {
                if let Some(v) = parse_flag_value(&items, &mut index, "--candidate")? {
                    candidate = Some(PathBuf::from(v));
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--report")? {
                    report = Some(PathBuf::from(v));
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--canonical")? {
                    canonical = Some(PathBuf::from(v));
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--data-dir")? {
                    data_dir = Some(PathBuf::from(v));
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--db")? {
                    db = Some(PathBuf::from(v));
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--pgdata")? {
                    pgdata = Some(PathBuf::from(v));
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--dsn")? {
                    dsn = Some(v);
                } else if let Some(v) = parse_flag_value(&items, &mut index, "--dsn-file")? {
                    dsn_file = Some(PathBuf::from(v));
                } else if items[index] == "--owner-approved" {
                    owner_approved = true;
                    index += 1;
                } else if items[index] == "--source-still-read-only" {
                    source_still_read_only = true;
                    index += 1;
                } else if items[index] == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {:?}", items[index]));
                }
            }
            let action = match sub {
                "validate" => SqliteCutoverAction::Validate {
                    candidate: candidate.ok_or("sqlite-cutover validate requires --candidate")?,
                    report: report.ok_or("sqlite-cutover validate requires --report")?,
                    data_dir: data_dir.ok_or("sqlite-cutover validate requires --data-dir")?,
                },
                "activate" => SqliteCutoverAction::Activate {
                    candidate: candidate.ok_or("sqlite-cutover activate requires --candidate")?,
                    report: report.ok_or("sqlite-cutover activate requires --report")?,
                    canonical: canonical.ok_or("sqlite-cutover activate requires --canonical")?,
                    data_dir: data_dir.ok_or("sqlite-cutover activate requires --data-dir")?,
                    owner_approved,
                    source_still_read_only,
                },
                "verify-marker" => SqliteCutoverAction::VerifyMarker {
                    db: db.ok_or("sqlite-cutover verify-marker requires --db")?,
                    data_dir: data_dir.ok_or("sqlite-cutover verify-marker requires --data-dir")?,
                },
                "pg-history" => SqliteCutoverAction::PgHistory {
                    pgdata: pgdata.ok_or("sqlite-cutover pg-history requires --pgdata")?,
                    data_dir: data_dir.ok_or("sqlite-cutover pg-history requires --data-dir")?,
                },
                "pg-quiescence" => {
                    if dsn.is_none() && dsn_file.is_none() {
                        return Err("sqlite-cutover pg-quiescence requires --dsn or --dsn-file".into());
                    }
                    SqliteCutoverAction::PgQuiescence { dsn, dsn_file }
                }
                other => return Err(format!("unknown sqlite-cutover subcommand {other:?}")),
            };
            return Ok(Command::SqliteCutover { action, json_output });
        }
        "status" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::Status { root, json_output });
        }
        "preflight" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::Preflight { root, json_output });
        }
        "backup" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::Backup { root, json_output });
        }
        "baseline" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::Baseline { root, json_output });
        }
        "integrity-check" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::IntegrityCheck { root, json_output });
        }
        "restore" => {
            let mut root = None;
            let mut backup: Option<PathBuf> = None;
            let mut confirm = false;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
                    root = Some(parsed_root);
                    continue;
                }
                let arg = items[index].as_str();
                if arg == "--backup" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--backup requires a path".into());
                    };
                    if value.trim().is_empty() {
                        return Err("--backup requires a non-empty path".into());
                    }
                    backup = Some(PathBuf::from(value));
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--backup=") {
                    if value.trim().is_empty() {
                        return Err("--backup requires a non-empty path".into());
                    }
                    backup = Some(PathBuf::from(value));
                    index += 1;
                } else if arg == "--confirm" {
                    confirm = true;
                    index += 1;
                } else if arg == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {arg:?}"));
                }
            }
            let Some(backup) = backup else {
                return Err("restore requires --backup PATH".into());
            };
            if !confirm {
                return Err("restore requires --confirm".into());
            }
            return Ok(Command::Restore { root, backup, json_output });
        }
        "retire-fastpath" => {
            let mut root = None;
            let mut confirm = false;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
                    root = Some(parsed_root);
                    continue;
                }
                match items[index].as_str() {
                    "--confirm" => {
                        confirm = true;
                        index += 1;
                    }
                    "--json" => {
                        json_output = true;
                        index += 1;
                    }
                    other => return Err(format!("unknown argument {other:?}")),
                }
            }
            if !confirm {
                return Err("retire-fastpath requires --confirm".into());
            }
            return Ok(Command::RetireFastpath { root, json_output });
        }
        "integration-status" => {
            let mut root = None;
            let mut data_dir: Option<PathBuf> = None;
            let mut project_root: Option<String> = None;
            let mut user_id: Option<i64> = None;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
                    root = Some(parsed_root);
                    continue;
                }
                let arg = items[index].as_str();
                if arg == "--data-dir" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--data-dir requires a path".into());
                    };
                    if value.trim().is_empty() {
                        return Err("--data-dir requires a non-empty path".into());
                    }
                    data_dir = Some(PathBuf::from(value));
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--data-dir=") {
                    if value.trim().is_empty() {
                        return Err("--data-dir requires a non-empty path".into());
                    }
                    data_dir = Some(PathBuf::from(value));
                    index += 1;
                } else if arg == "--project-root" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--project-root requires a path".into());
                    };
                    if value.trim().is_empty() {
                        return Err("--project-root requires a non-empty path".into());
                    }
                    project_root = Some(value.clone());
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--project-root=") {
                    if value.trim().is_empty() {
                        return Err("--project-root requires a non-empty path".into());
                    }
                    project_root = Some(value.to_owned());
                    index += 1;
                } else if arg == "--user-id" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--user-id requires an integer".into());
                    };
                    let parsed = value.trim().parse::<i64>().map_err(|_| "--user-id must be a positive integer")?;
                    if parsed < 1 {
                        return Err("--user-id must be a positive integer".into());
                    }
                    user_id = Some(parsed);
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--user-id=") {
                    let parsed = value.trim().parse::<i64>().map_err(|_| "--user-id must be a positive integer")?;
                    if parsed < 1 {
                        return Err("--user-id must be a positive integer".into());
                    }
                    user_id = Some(parsed);
                    index += 1;
                } else if arg == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {arg:?}"));
                }
            }
            let Some(user_id) = user_id else {
                return Err("integration-status requires --user-id N".into());
            };
            return Ok(Command::IntegrationStatus { root, data_dir, project_root, user_id, json_output });
        }
        "cutover-check" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::CutoverCheck { root, json_output });
        }
        "handoff" => {
            let mut root = None;
            let mut target_host: Option<String> = None;
            let mut force = false;
            let mut reason = String::new();
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
                    root = Some(parsed_root);
                    continue;
                }
                let arg = items[index].as_str();
                if arg == "--target-host" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--target-host requires a value".into());
                    };
                    if value.trim().is_empty() {
                        return Err("--target-host requires a non-empty value".into());
                    }
                    target_host = Some(value.clone());
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--target-host=") {
                    if value.trim().is_empty() {
                        return Err("--target-host requires a non-empty value".into());
                    }
                    target_host = Some(value.to_owned());
                    index += 1;
                } else if arg == "--reason" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--reason requires a value".into());
                    };
                    reason = value.clone();
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--reason=") {
                    reason = value.to_owned();
                    index += 1;
                } else if arg == "--force" {
                    force = true;
                    index += 1;
                } else if arg == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {arg:?}"));
                }
            }
            let Some(target_host) = target_host else {
                return Err("handoff requires --target-host HOST".into());
            };
            return Ok(Command::Handoff { root, target_host, force, reason, json_output });
        }
        "inspect" => {
            let mut root = None;
            let mut data_dir: Option<PathBuf> = None;
            let mut db: Option<PathBuf> = None;
            let mut conv_id: Option<String> = None;
            let mut user_id: Option<i64> = None;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
                    root = Some(parsed_root);
                    continue;
                }
                let arg = items[index].as_str();
                if arg == "--conv-id" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--conv-id requires a value".into());
                    };
                    if value.trim().is_empty() {
                        return Err("--conv-id requires a non-empty value".into());
                    }
                    conv_id = Some(value.clone());
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--conv-id=") {
                    if value.trim().is_empty() {
                        return Err("--conv-id requires a non-empty value".into());
                    }
                    conv_id = Some(value.to_owned());
                    index += 1;
                } else if arg == "--db" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--db requires a path".into());
                    };
                    if value.trim().is_empty() {
                        return Err("--db requires a non-empty path".into());
                    }
                    db = Some(PathBuf::from(value));
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--db=") {
                    if value.trim().is_empty() {
                        return Err("--db requires a non-empty path".into());
                    }
                    db = Some(PathBuf::from(value));
                    index += 1;
                } else if arg == "--data-dir" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--data-dir requires a path".into());
                    };
                    if value.trim().is_empty() {
                        return Err("--data-dir requires a non-empty path".into());
                    }
                    data_dir = Some(PathBuf::from(value));
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--data-dir=") {
                    if value.trim().is_empty() {
                        return Err("--data-dir requires a non-empty path".into());
                    }
                    data_dir = Some(PathBuf::from(value));
                    index += 1;
                } else if arg == "--user-id" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--user-id requires an integer".into());
                    };
                    let parsed = value.trim().parse::<i64>().map_err(|_| "--user-id must be a positive integer")?;
                    if parsed < 1 {
                        return Err("--user-id must be a positive integer".into());
                    }
                    user_id = Some(parsed);
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--user-id=") {
                    let parsed = value.trim().parse::<i64>().map_err(|_| "--user-id must be a positive integer")?;
                    if parsed < 1 {
                        return Err("--user-id must be a positive integer".into());
                    }
                    user_id = Some(parsed);
                    index += 1;
                } else if arg == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {arg:?}"));
                }
            }
            let Some(conv_id) = conv_id else {
                return Err("inspect requires --conv-id ID".into());
            };
            return Ok(Command::Inspect { root, data_dir, db, conv_id, user_id, json_output });
        }
        "deep-clean" => {
            let mut root = None;
            let mut mode: Option<DeepCleanMode> = None;
            let mut ttl_days = 1.0f64;
            let mut no_vacuum = false;
            let mut low_space = false;
            let mut retire_mirrors = false;
            let mut confirm = false;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
                    root = Some(parsed_root);
                    continue;
                }
                let arg = items[index].as_str();
                if arg == "--analyze" {
                    if mode.is_some() {
                        return Err("deep-clean accepts only one of --analyze, --offline, or --retire-rollback".into());
                    }
                    mode = Some(DeepCleanMode::Analyze);
                    index += 1;
                } else if arg == "--offline" {
                    if mode.is_some() {
                        return Err("deep-clean accepts only one of --analyze, --offline, or --retire-rollback".into());
                    }
                    mode = Some(DeepCleanMode::Offline);
                    index += 1;
                } else if arg == "--retire-rollback" {
                    if mode.is_some() {
                        return Err("deep-clean accepts only one of --analyze, --offline, or --retire-rollback".into());
                    }
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--retire-rollback requires a basename".into());
                    };
                    mode = Some(DeepCleanMode::RetireRollback(value.clone()));
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--retire-rollback=") {
                    if mode.is_some() {
                        return Err("deep-clean accepts only one of --analyze, --offline, or --retire-rollback".into());
                    }
                    mode = Some(DeepCleanMode::RetireRollback(value.to_owned()));
                    index += 1;
                } else if arg == "--ttl-days" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--ttl-days requires a number".into());
                    };
                    ttl_days = value.trim().parse::<f64>().map_err(|_| "--ttl-days must be a number")?;
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--ttl-days=") {
                    ttl_days = value.trim().parse::<f64>().map_err(|_| "--ttl-days must be a number")?;
                    index += 1;
                } else if arg == "--no-vacuum" {
                    no_vacuum = true;
                    index += 1;
                } else if arg == "--low-space" {
                    low_space = true;
                    index += 1;
                } else if arg == "--retire-legacy-conversation-mirrors" {
                    retire_mirrors = true;
                    index += 1;
                } else if arg == "--confirm" {
                    confirm = true;
                    index += 1;
                } else if arg == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {arg:?}"));
                }
            }
            let Some(mode) = mode else {
                return Err("deep-clean requires --analyze, --offline, or --retire-rollback BASENAME".into());
            };
            return Ok(Command::DeepClean {
                root,
                mode,
                ttl_days,
                no_vacuum,
                low_space,
                retire_legacy_conversation_mirrors: retire_mirrors,
                confirm,
                json_output,
            });
        }
        _ => {}
    }

    let mut index = 0usize;
    match items[0].as_str() {
        "serve" => index = 1,
        other
            if other == "--root"
                || other.starts_with("--root=")
                || other == "--backend"
                || other.starts_with("--backend=")
                || other == "--dsn"
                || other.starts_with("--dsn=")
                || other == "--dsn-file"
                || other.starts_with("--dsn-file=")
                || other == "--allow-schema-migration" => {}
        other => {
            return Err(format!(
                "unknown command {other:?}; expected serve, unported, pg-migrate, pg-integrity-check, preflight-import-source, resolve-sqlite-authority, \
                 sqlite-cutover, status, preflight, backup, baseline, integrity-check, restore, \
                 retire-fastpath, cutover-check, handoff, integration-status, inspect, or deep-clean"
            ));
        }
    }
    let mut root: Option<PathBuf> = None;
    let mut backend: Option<String> = None;
    let mut dsn: Option<String> = None;
    let mut dsn_file: Option<PathBuf> = None;
    let mut allow_schema_migration = false;
    while index < items.len() {
        if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
            root = Some(parsed_root);
        } else if let Some(v) = parse_flag_value(&items, &mut index, "--backend")? {
            let norm = v.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "sqlite" | "postgres") {
                return Err("--backend must be sqlite or postgres".into());
            }
            backend = Some(norm);
        } else if let Some(v) = parse_flag_value(&items, &mut index, "--dsn")? {
            dsn = Some(v);
        } else if let Some(v) = parse_flag_value(&items, &mut index, "--dsn-file")? {
            dsn_file = Some(PathBuf::from(v));
        } else if items[index] == "--allow-schema-migration" {
            allow_schema_migration = true;
            index += 1;
        } else {
            return Err(format!("unknown argument {:?}", items[index]));
        }
    }
    Ok(Command::Serve { root, backend, dsn, dsn_file, allow_schema_migration })
}

fn startup_error(code: &str, diagnostic: &str) {
    let line = json!({
        "type": "storage.error",
        "protocol": PROTOCOL_VERSION,
        "code": code.chars().take(80).collect::<String>(),
        "diagnostic": diagnostic.chars().take(500).collect::<String>(),
    });
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

struct Environment {
    data_dir: PathBuf,
    token: String,
    parent_pid: Option<i32>,
    backend: String,
    handoff: Option<ConnectionHandoff>,
    read_only_preview: bool,
}

fn resolve_requested_root(cli_root: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(root) = cli_root {
        return Ok(root);
    }
    let allow_override = std::env::var("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE").as_deref() == Ok("1");
    let env_root = std::env::var("TOFU_STORAGE_PROJECT_ROOT").unwrap_or_default();
    let env_root = env_root.trim();
    if !env_root.is_empty() {
        if !allow_override {
            return Err("project-root override requires explicit test authority".into());
        }
        return Ok(PathBuf::from(env_root));
    }
    Err("the Rust SQL authority requires --root or TOFU_STORAGE_PROJECT_ROOT".into())
}

fn environment(
    cli_root: Option<PathBuf>,
    cli_backend: Option<String>,
    has_explicit_dsn: bool,
) -> Result<Environment, String> {
    let allow_override = std::env::var("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE").as_deref() == Ok("1");
    let distributed = std::env::var("TOFU_DEPLOYMENT_MODE")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("distributed");
    let env_backend = std::env::var("TOFU_STORAGE_TEST_BACKEND").unwrap_or_default().trim().to_lowercase();
    let backend = if let Some(b) = cli_backend {
        b
    } else if !env_backend.is_empty() {
        if !allow_override {
            return Err("TOFU_STORAGE_TEST_BACKEND requires explicit test authority".into());
        }
        if !matches!(env_backend.as_str(), "sqlite" | "postgres") {
            return Err("TOFU_STORAGE_TEST_BACKEND must be sqlite or postgres".into());
        }
        env_backend
    } else if has_explicit_dsn || distributed {
        "postgres".to_owned()
    } else {
        "sqlite".to_owned()
    };
    if backend == "sqlite" {
        let _ = tofu_sql_authority::native_checkpoint::NativeCheckpointConfiguration::from_environment()?;
    }
    let preview_mode = std::env::var("TOFU_DISTRIBUTED_PREVIEW_MODE").unwrap_or_default();
    let read_only_preview = match preview_mode.trim().to_ascii_lowercase().as_str() {
        "" if !distributed => false,
        "read-only" => true,
        _ => return Err("Distributed preview requires TOFU_DISTRIBUTED_PREVIEW_MODE=read-only".into()),
    };
    let parent_pid = match std::env::var("TOFU_STORAGE_PARENT_PID").unwrap_or_default().trim() {
        "" => None,
        raw => match raw.parse::<i32>() {
            Ok(pid) if pid > 1 => Some(pid),
            _ => return Err("invalid TOFU_STORAGE_PARENT_PID".into()),
        },
    };
    let configured_token = std::env::var("TOFU_STORAGE_TOKEN").unwrap_or_default();
    let connection_file = std::env::var("TOFU_STORAGE_CONNECTION_FILE").unwrap_or_default();
    let connection_file = connection_file.trim();
    let (handoff, token) = if connection_file.is_empty() {
        if configured_token.len() < 32 {
            return Err("TOFU_STORAGE_TOKEN is missing or too short".into());
        }
        (None, configured_token)
    } else {
        if parent_pid.is_some() || !configured_token.is_empty() {
            return Err("Storage connection-file mode cannot use a supervisor PID or an injected token".into());
        }
        let owner = std::env::var("TOFUDB_OWNER_ID").unwrap_or_default();
        let owner_id = match owner.trim() {
            "" => 1,
            raw => raw.parse::<u64>().ok().filter(|id| *id > 0)
                .ok_or("TOFUDB_OWNER_ID must be a positive integer")?,
        };
        let handoff = ConnectionHandoff::acquire(std::path::Path::new(connection_file), owner_id)
            .map_err(|error| format!("Storage connection file: {error}"))?;
        let token = handoff.token().to_owned();
        (Some(handoff), token)
    };
    let env_root = std::env::var("TOFU_STORAGE_PROJECT_ROOT").unwrap_or_default();
    let env_root = env_root.trim();
    let requested_root = if !env_root.is_empty() {
        if !allow_override {
            return Err("project-root override requires explicit test authority".into());
        }
        PathBuf::from(env_root)
    } else if let Some(root) = cli_root {
        root
    } else {
        return Err("the Rust SQL authority requires --root or TOFU_STORAGE_PROJECT_ROOT".into());
    };
    std::fs::create_dir_all(&requested_root).map_err(|error| format!("project root: {error}"))?;
    let project_root = std::fs::canonicalize(&requested_root).map_err(|error| format!("project root: {error}"))?;
    let data_dir = project_root.join("data");
    std::fs::create_dir_all(&data_dir).map_err(|error| format!("data dir: {error}"))?;
    std::fs::create_dir_all(project_root.join("logs")).map_err(|error| format!("logs dir: {error}"))?;
    Ok(Environment { data_dir, token, parent_pid, backend, handoff, read_only_preview })
}

fn watch_parent(parent_pid: i32) {
    std::thread::Builder::new()
        .name("storage-parent-watch".into())
        .spawn(move || {
            let mut stdin = std::io::stdin();
            let mut byte = [0u8; 1];
            // EOF on the ownership pipe covers parent death and exec.
            loop {
                match stdin.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
            STOP.store(true, Ordering::SeqCst);
        })
        .expect("parent watch thread");
    std::thread::Builder::new()
        .name("storage-ppid-watch".into())
        .spawn(move || loop {
            if unsafe { libc::getppid() } != parent_pid {
                STOP.store(true, Ordering::SeqCst);
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        })
        .expect("ppid watch thread");
}

fn serve(
    cli_root: Option<PathBuf>,
    cli_backend: Option<String>,
    cli_dsn: Option<String>,
    cli_dsn_file: Option<PathBuf>,
    allow_schema_migration: bool,
) -> i32 {
    let mut environment = match environment(cli_root, cli_backend, cli_dsn.is_some() || cli_dsn_file.is_some()) {
        Ok(environment) => environment,
        Err(diagnostic) => {
            startup_error("database_unavailable", &diagnostic);
            return 2;
        }
    };
    let mut lease = match ProjectLease::acquire(&environment.data_dir, environment.parent_pid) {
        Ok(lease) => lease,
        Err(error) => {
            startup_error(&error.code, &error.message);
            return 2;
        }
    };

    enum BackendClose {
        Sqlite(Arc<Backend>),
        Postgres(Arc<PgBackend>),
    }

    let (server, backend_close, ready_backend) = if environment.backend == "postgres" {
        let pg_config = match PgBackendConfig::from_environment(
            environment.data_dir.clone(),
            cli_dsn,
            cli_dsn_file,
            allow_schema_migration,
        ) {
            Ok(cfg) => cfg,
            Err(diagnostic) => {
                startup_error("database_unavailable", &diagnostic);
                return 2;
            }
        };
        if environment.read_only_preview && pg_config.allow_schema_migration {
            startup_error("database_unavailable", "Read-only preview requires PostgreSQL schema migration before startup");
            return 2;
        }
        let pg_backend = match PgBackend::start(pg_config) {
            Ok(b) => Arc::new(b),
            Err(error) => {
                startup_error(&error.code, &error.message);
                return 2;
            }
        };
        lease.publish_storage_locator(pg_backend.diagnostic_locator());
        let server = Server::new_postgres(Arc::clone(&pg_backend), environment.token, environment.read_only_preview);
        (server, BackendClose::Postgres(pg_backend), "postgres")
    } else {
        let config = match Config::from_environment(environment.data_dir.clone()) {
            Ok(config) => config,
            Err(diagnostic) => {
                startup_error("database_unavailable", &diagnostic);
                return 2;
            }
        };
        let backend = match Backend::start(config) {
            Ok(backend) => Arc::new(backend),
            Err(error) => {
                startup_error(&error.code, &error.message);
                return 2;
            }
        };
        lease.publish_storage_locator(backend.diagnostic_locator());
        let server = Server::new(Arc::clone(&backend), environment.token, environment.read_only_preview);
        (server, BackendClose::Sqlite(backend), "sqlite")
    };

    let listener = match Server::bind() {
        Ok(listener) => listener,
        Err(error) => {
            startup_error("database_unavailable", &format!("bind failed: {error}"));
            return 2;
        }
    };
    let port = listener.local_addr().map(|address| address.port()).unwrap_or(0);
    unsafe {
        libc::signal(libc::SIGTERM, request_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, request_stop as *const () as libc::sighandler_t);
    }
    if let Some(parent) = environment.parent_pid {
        watch_parent(parent);
        if unsafe { libc::getppid() } != parent {
            startup_error("database_unavailable", "Storage supervisor exited during startup");
            return 2;
        }
    }
    let accept_server = Arc::clone(&server);
    std::thread::Builder::new()
        .name("storage-accept".into())
        .spawn(move || accept_server.serve(listener))
        .expect("accept thread");
    let publication = environment.handoff.as_mut().map(|handoff| handoff.publish(port, ready_backend)).transpose();
    let exit_code = match publication {
        Err(error) => {
            startup_error("database_unavailable", &format!("Storage connection publication failed: {error}"));
            2
        }
        Ok(_) => {
            let ready = json!({"type": "storage.ready", "protocol": PROTOCOL_VERSION, "port": port, "backend": ready_backend});
            let mut stdout = std::io::stdout();
            let _ = writeln!(stdout, "{ready}");
            let _ = stdout.flush();
            while !STOP.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(200));
            }
            0
        }
    };
    server.stop();
    match backend_close {
        BackendClose::Sqlite(b) => b.close(),
        BackendClose::Postgres(b) => b.close(),
    }
    drop(environment.handoff);
    lease.release();
    exit_code
}

fn load_cli_dsn(dsn: Option<String>, dsn_file: Option<PathBuf>) -> Result<String, StorageError> {
    if let Some(raw) = dsn.filter(|v| !v.trim().is_empty()) {
        return Ok(raw.trim().to_owned());
    }
    let Some(path) = dsn_file else {
        return Err(StorageError::new("database_invalid_payload", "PostgreSQL DSN or --dsn-file is required"));
    };
    if !path.is_absolute() {
        return Err(StorageError::new(
            "database_invalid_payload",
            "PostgreSQL DSN secret file must be an absolute path",
        ));
    }
    let meta = std::fs::metadata(&path)
        .map_err(|_| StorageError::new("database_invalid_payload", "PostgreSQL DSN secret file is unreadable"))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 16 * 1024 {
        return Err(StorageError::new(
            "database_invalid_payload",
            "PostgreSQL DSN secret file must contain 1..16384 bytes",
        ));
    }
    let raw = std::fs::read_to_string(&path).map_err(|_| {
        StorageError::new("database_invalid_payload", "PostgreSQL DSN secret file is not readable UTF-8")
    })?;
    let trimmed = raw.trim().to_owned();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(StorageError::new("database_invalid_payload", "PostgreSQL DSN secret file is invalid"));
    }
    Ok(trimmed)
}

fn emit_maintenance_result(outcome: Result<Value, StorageError>, _json_output: bool) -> i32 {
    match outcome {
        Ok(value) => {
            let encoded = tofu_sql_authority::json::dumps_sorted(&value);
            let mut stdout = std::io::stdout();
            let _ = stdout.write_all(&encoded);
            let _ = stdout.write_all(b"\n");
            let _ = stdout.flush();
            0
        }
        Err(error) => {
            let error_name = match error.code.as_str() {
                "database_not_found" => "FileNotFoundError",
                "database_forbidden" => "SQLiteAuthorityDiscoveryError",
                "database_invalid_payload" => "ValueError",
                _ => "RuntimeError",
            };
            let encoded = tofu_sql_authority::json::dumps_sorted(&json!({
                "ok": false,
                "error": error_name,
                "message": error.message,
            }));
            let mut stderr = std::io::stderr();
            let _ = stderr.write_all(&encoded);
            let _ = stderr.write_all(b"\n");
            let _ = stderr.flush();
            2
        }
    }
}

fn run_maintenance<F>(cli_root: Option<PathBuf>, json_output: bool, action: F) -> i32
where
    F: FnOnce(&PathBuf) -> Result<Value, StorageError>,
{
    let root = match resolve_requested_root(cli_root) {
        Ok(root) => root,
        Err(diagnostic) => {
            return emit_maintenance_result(Err(StorageError::new("database_unavailable", diagnostic)), json_output);
        }
    };
    emit_maintenance_result(action(&root), json_output)
}

fn main() {
    let command = match parse_args(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(diagnostic) => {
            eprintln!("{diagnostic}");
            std::process::exit(2);
        }
    };
    let code = match command {
        Command::Serve { root, backend, dsn, dsn_file, allow_schema_migration } => {
            serve(root, backend, dsn, dsn_file, allow_schema_migration)
        }
        Command::Unported => {
            for name in tofu_sql_authority::ops::unported_operations() {
                println!("{name}");
            }
            0
        }
        Command::PgMaintenance { action, dsn, dsn_file, json_output } => {
            let outcome = load_cli_dsn(dsn, dsn_file).and_then(|dsn| match action {
                PgMaintenanceAction::Migrate => pg_backend::migrate_external_postgres(&dsn)
                    .map(|version| json!({"ok": true, "backend": "postgres", "schema_version": version})),
                PgMaintenanceAction::IntegrityCheck => pg_backend::inspect_external_postgres_integrity(&dsn),
            });
            emit_maintenance_result(outcome, json_output)
        }
        Command::InitSqlite { db, json_output } => emit_maintenance_result(maintenance::init_sqlite(&db), json_output),
        Command::PreflightImportSource { db, point, json_output } => {
            let outcome = match point {
                Some(ImportSourcePoint::Record(namespace, key)) => maintenance::preflight_import_record(&db, &namespace, &key),
                Some(ImportSourcePoint::Conversation(id, owner)) => maintenance::preflight_import_conversation(&db, &id, owner),
                Some(ImportSourcePoint::Turn(id, owner)) => maintenance::preflight_import_turn(&db, &id, owner),
                None => maintenance::preflight_import_source(&db),
            };
            emit_maintenance_result(outcome, json_output)
        }
        Command::SettleSource { db, execute, max_rows, json_output } => {
            emit_maintenance_result(maintenance::settle_source(&db, execute, max_rows), json_output)
        }
        Command::ResolveSqliteAuthority { root, data_dir, db, json_output } => {
            let outcome = if let Some(explicit) = db {
                let resolved = std::fs::canonicalize(&explicit).unwrap_or(explicit);
                if !resolved.is_file() {
                    Err(StorageError::new(
                        "database_not_found",
                        format!("SQLite authority does not exist: {}", resolved.display()),
                    ))
                } else {
                    Ok(json!({
                        "path": resolved.to_string_lossy(),
                        "source": "explicit",
                        "fastpath_active": false,
                    }))
                }
            } else {
                let dir = match data_dir {
                    Some(d) => Ok(d),
                    None => resolve_requested_root(root)
                        .map(|r| r.join("data"))
                        .map_err(|diagnostic| StorageError::new("database_unavailable", diagnostic)),
                };
                dir.and_then(|d| maintenance::resolve_readonly_sqlite_authority_info(&d)).map(|loc| {
                    json!({
                        "path": loc.path.to_string_lossy(),
                        "source": loc.source,
                        "fastpath_active": loc.fastpath_active,
                    })
                })
            };
            emit_maintenance_result(outcome, json_output)
        }
        Command::SqliteCutover { action, json_output } => {
            let outcome = match action {
                SqliteCutoverAction::Validate { candidate, report, data_dir } => {
                    maintenance_sqlite_cutover::validate_candidate(&candidate, &report, &data_dir)
                }
                SqliteCutoverAction::Activate {
                    candidate,
                    report,
                    canonical,
                    data_dir,
                    owner_approved,
                    source_still_read_only,
                } => maintenance_sqlite_cutover::activate_candidate(
                    &candidate,
                    &report,
                    &canonical,
                    &data_dir,
                    owner_approved,
                    source_still_read_only,
                ),
                SqliteCutoverAction::VerifyMarker { db, data_dir } => {
                    maintenance_sqlite_cutover::validate_authority_marker(&db, &data_dir)
                }
                SqliteCutoverAction::PgHistory { pgdata, data_dir } => {
                    let exists = maintenance_sqlite_cutover::pg_history_exists(&pgdata, &data_dir);
                    Ok(json!({"pg_history_exists": exists}))
                }
                SqliteCutoverAction::PgQuiescence { dsn, dsn_file } => {
                    load_cli_dsn(dsn, dsn_file).and_then(|d| pg_backend::pg_quiescence(&d))
                }
            };
            emit_maintenance_result(outcome, json_output)
        }
        Command::Status { root, json_output } => run_maintenance(root, json_output, |r| maintenance::status(r)),
        Command::Preflight { root, json_output } => run_maintenance(root, json_output, |r| maintenance::preflight(r)),
        Command::Backup { root, json_output } => run_maintenance(root, json_output, |r| maintenance::backup(r)),
        Command::Baseline { root, json_output } => run_maintenance(root, json_output, |r| maintenance::baseline(r)),
        Command::IntegrityCheck { root, json_output } => {
            run_maintenance(root, json_output, |r| maintenance::integrity_check(r))
        }
        Command::Restore { root, backup, json_output } => {
            run_maintenance(root, json_output, |r| maintenance::restore(r, &backup))
        }
        Command::RetireFastpath { root, json_output } => {
            run_maintenance(root, json_output, |r| maintenance::retire_fastpath(r))
        }
        Command::CutoverCheck { root, json_output } => {
            run_maintenance(root, json_output, |r| maintenance::cutover_check(r))
        }
        Command::Handoff { root, target_host, force, reason, json_output } => {
            run_maintenance(root, json_output, |r| maintenance::handoff(r, &target_host, force, &reason))
        }
        Command::Inspect { root, data_dir, db, conv_id, user_id, json_output } => {
            let resolved_data_dir = match (&db, data_dir) {
                (Some(_), _) => Ok(None),
                (None, Some(dir)) => Ok(Some(dir)),
                (None, None) => resolve_requested_root(root)
                    .map(|r| Some(r.join("data")))
                    .map_err(|diagnostic| StorageError::new("database_unavailable", diagnostic)),
            };
            let outcome = resolved_data_dir
                .and_then(|dir| maintenance::inspect_conversation(dir.as_deref(), db.as_deref(), &conv_id, user_id));
            emit_maintenance_result(outcome, json_output)
        }
        Command::DeepClean {
            root,
            mode,
            ttl_days,
            no_vacuum,
            low_space,
            retire_legacy_conversation_mirrors,
            confirm,
            json_output,
        } => run_maintenance(root, json_output, |r| match mode {
            DeepCleanMode::Analyze => {
                if retire_legacy_conversation_mirrors {
                    return Err(StorageError::new(
                        "database_protocol_error",
                        "legacy mirror retirement is valid only with --offline",
                    ));
                }
                maintenance::deep_clean_analyze(r, ttl_days)
            }
            DeepCleanMode::RetireRollback(ref basename) => {
                if !confirm {
                    return Err(StorageError::new("database_protocol_error", "--retire-rollback requires --confirm"));
                }
                if no_vacuum || low_space {
                    return Err(StorageError::new(
                        "database_protocol_error",
                        "rollback retirement does not accept reclaim-mode flags",
                    ));
                }
                if retire_legacy_conversation_mirrors {
                    return Err(StorageError::new(
                        "database_protocol_error",
                        "rollback retirement does not accept legacy mirror flags",
                    ));
                }
                maintenance::deep_clean_retire_rollback(r, basename)
            }
            DeepCleanMode::Offline => {
                if !confirm {
                    return Err(StorageError::new("database_protocol_error", "--offline requires --confirm"));
                }
                maintenance::deep_clean_offline(r, ttl_days, !no_vacuum, low_space, retire_legacy_conversation_mirrors)
            }
        }),
        Command::IntegrationStatus { root, data_dir, project_root, user_id, json_output } => {
            let resolved = match data_dir {
                Some(data_dir) => {
                    let query_project = project_root
                        .or_else(|| root.map(|path| path.to_string_lossy().into_owned()))
                        .ok_or_else(|| {
                            StorageError::protocol(
                                "integration-status with --data-dir requires --project-root or --root",
                            )
                        });
                    query_project.map(|project| (data_dir, project))
                }
                None => resolve_requested_root(root)
                    .map_err(|diagnostic| StorageError::new("database_unavailable", diagnostic))
                    .map(|authority_root| {
                        let query_project =
                            project_root.unwrap_or_else(|| authority_root.to_string_lossy().into_owned());
                        (authority_root.join("data"), query_project)
                    }),
            };
            let outcome = resolved.and_then(|(data_dir, query_project)| {
                maintenance::integration_status(&data_dir, user_id, &query_project)
            });
            emit_maintenance_result(outcome, json_output)
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_accepts_serve_root_unported_and_maintenance_subcommands() {
        let default_serve = |root: Option<PathBuf>| Command::Serve {
            root,
            backend: None,
            dsn: None,
            dsn_file: None,
            allow_schema_migration: false,
        };
        assert_eq!(parse_args::<_, &str>([]), Ok(default_serve(None)));
        assert_eq!(parse_args(["serve"]), Ok(default_serve(None)));
        assert_eq!(parse_args(["--root", "/tmp/project"]), Ok(default_serve(Some(PathBuf::from("/tmp/project")))));
        assert_eq!(
            parse_args(["serve", "--root", "/tmp/project"]),
            Ok(default_serve(Some(PathBuf::from("/tmp/project"))))
        );
        assert_eq!(parse_args(["--root=/tmp/project"]), Ok(default_serve(Some(PathBuf::from("/tmp/project")))));
        assert_eq!(
            parse_args([
                "serve",
                "--backend",
                "postgres",
                "--dsn",
                "postgresql://u:p@127.0.0.1:5432/tofu",
                "--root",
                "/tmp/project",
                "--allow-schema-migration"
            ]),
            Ok(Command::Serve {
                root: Some(PathBuf::from("/tmp/project")),
                backend: Some("postgres".into()),
                dsn: Some("postgresql://u:p@127.0.0.1:5432/tofu".into()),
                dsn_file: None,
                allow_schema_migration: true,
            })
        );
        assert_eq!(
            parse_args(["pg-migrate", "--dsn", "postgresql://127.0.0.1/tofu", "--json"]),
            Ok(Command::PgMaintenance {
                action: PgMaintenanceAction::Migrate,
                dsn: Some("postgresql://127.0.0.1/tofu".into()),
                dsn_file: None,
                json_output: true,
            })
        );
        assert_eq!(
            parse_args(["pg-integrity-check", "--dsn-file", "/run/secrets/tofu/postgres-dsn"]),
            Ok(Command::PgMaintenance {
                action: PgMaintenanceAction::IntegrityCheck,
                dsn: None,
                dsn_file: Some(PathBuf::from("/run/secrets/tofu/postgres-dsn")),
                json_output: false,
            })
        );
        assert_eq!(
            parse_args(["init-sqlite", "--db", "/tmp/p/data/tofu.db", "--json"]),
            Ok(Command::InitSqlite { db: PathBuf::from("/tmp/p/data/tofu.db"), json_output: true })
        );
        assert_eq!(
            parse_args(["settle-source", "--db", "/tmp/p/data/tofu.db", "--execute", "--max-rows", "16", "--json"]),
            Ok(Command::SettleSource {
                db: PathBuf::from("/tmp/p/data/tofu.db"),
                execute: true,
                max_rows: 16,
                json_output: true,
            })
        );
        assert_eq!(
            parse_args(["resolve-sqlite-authority", "--data-dir", "/tmp/p/data", "--json"]),
            Ok(Command::ResolveSqliteAuthority {
                root: None,
                data_dir: Some(PathBuf::from("/tmp/p/data")),
                db: None,
                json_output: true,
            })
        );
        assert!(parse_args(["--backend", "mysql"]).is_err());
        assert_eq!(parse_args(["unported"]), Ok(Command::Unported));
        assert_eq!(
            parse_args(["status", "--root", "/tmp/p", "--json"]),
            Ok(Command::Status { root: Some(PathBuf::from("/tmp/p")), json_output: true })
        );
        assert_eq!(parse_args(["preflight"]), Ok(Command::Preflight { root: None, json_output: false }));
        assert_eq!(
            parse_args(["backup", "--root=/tmp/p"]),
            Ok(Command::Backup { root: Some(PathBuf::from("/tmp/p")), json_output: false })
        );
        assert_eq!(
            parse_args(["baseline", "--json", "--root", "/tmp/p"]),
            Ok(Command::Baseline { root: Some(PathBuf::from("/tmp/p")), json_output: true })
        );
        assert_eq!(
            parse_args(["integrity-check", "--root", "/tmp/p", "--json"]),
            Ok(Command::IntegrityCheck { root: Some(PathBuf::from("/tmp/p")), json_output: true })
        );
        assert_eq!(
            parse_args(["restore", "--backup", "/tmp/p/data/backups/a.sqlite3", "--confirm", "--root", "/tmp/p"]),
            Ok(Command::Restore {
                root: Some(PathBuf::from("/tmp/p")),
                backup: PathBuf::from("/tmp/p/data/backups/a.sqlite3"),
                json_output: false,
            })
        );
        assert_eq!(
            parse_args(["retire-fastpath", "--confirm", "--root=/tmp/p", "--json"]),
            Ok(Command::RetireFastpath { root: Some(PathBuf::from("/tmp/p")), json_output: true })
        );
        assert_eq!(
            parse_args(["integration-status", "--root", "/tmp/p", "--user-id", "7", "--json"]),
            Ok(Command::IntegrationStatus {
                root: Some(PathBuf::from("/tmp/p")),
                data_dir: None,
                project_root: None,
                user_id: 7,
                json_output: true,
            })
        );
        assert_eq!(
            parse_args([
                "integration-status",
                "--data-dir=/tmp/p/data",
                "--project-root=/project/a",
                "--user-id=1",
                "--json"
            ]),
            Ok(Command::IntegrationStatus {
                root: None,
                data_dir: Some(PathBuf::from("/tmp/p/data")),
                project_root: Some("/project/a".into()),
                user_id: 1,
                json_output: true,
            })
        );

        assert_eq!(
            parse_args(["cutover-check", "--root", "/tmp/p", "--json"]),
            Ok(Command::CutoverCheck { root: Some(PathBuf::from("/tmp/p")), json_output: true })
        );
        assert_eq!(
            parse_args([
                "handoff",
                "--target-host",
                "host-b",
                "--force",
                "--reason",
                "drill",
                "--root",
                "/tmp/p",
                "--json"
            ]),
            Ok(Command::Handoff {
                root: Some(PathBuf::from("/tmp/p")),
                target_host: "host-b".into(),
                force: true,
                reason: "drill".into(),
                json_output: true,
            })
        );
        assert_eq!(
            parse_args(["inspect", "--conv-id", "c-1", "--db", "/tmp/p/data/tofu.db", "--user-id", "3", "--json"]),
            Ok(Command::Inspect {
                root: None,
                data_dir: None,
                db: Some(PathBuf::from("/tmp/p/data/tofu.db")),
                conv_id: "c-1".into(),
                user_id: Some(3),
                json_output: true,
            })
        );
        assert_eq!(
            parse_args(["deep-clean", "--analyze", "--ttl-days", "2.5", "--root", "/tmp/p", "--json"]),
            Ok(Command::DeepClean {
                root: Some(PathBuf::from("/tmp/p")),
                mode: DeepCleanMode::Analyze,
                ttl_days: 2.5,
                no_vacuum: false,
                low_space: false,
                retire_legacy_conversation_mirrors: false,
                confirm: false,
                json_output: true,
            })
        );
        assert_eq!(
            parse_args([
                "deep-clean",
                "--offline",
                "--low-space",
                "--retire-legacy-conversation-mirrors",
                "--confirm",
                "--root=/tmp/p",
                "--json"
            ]),
            Ok(Command::DeepClean {
                root: Some(PathBuf::from("/tmp/p")),
                mode: DeepCleanMode::Offline,
                ttl_days: 1.0,
                no_vacuum: false,
                low_space: true,
                retire_legacy_conversation_mirrors: true,
                confirm: true,
                json_output: true,
            })
        );
        assert_eq!(
            parse_args(["deep-clean", "--retire-rollback", "tofu.db.pre-compact-1.bak", "--confirm", "--json"]),
            Ok(Command::DeepClean {
                root: None,
                mode: DeepCleanMode::RetireRollback("tofu.db.pre-compact-1.bak".into()),
                ttl_days: 1.0,
                no_vacuum: false,
                low_space: false,
                retire_legacy_conversation_mirrors: false,
                confirm: true,
                json_output: true,
            })
        );

        assert!(parse_args(["--root"]).is_err());
        assert!(parse_args(["--root", ""]).is_err());
        assert!(parse_args(["unknown"]).is_err());
        assert!(parse_args(["unported", "--root", "/tmp/x"]).is_err());
        assert!(parse_args(["restore", "--backup", "/tmp/x"]).is_err());
        assert!(parse_args(["restore", "--confirm"]).is_err());
        assert!(parse_args(["retire-fastpath"]).is_err());
        assert!(parse_args(["handoff"]).is_err());
        assert!(parse_args(["inspect", "--root", "/tmp/p"]).is_err());
        assert!(parse_args(["inspect", "--conv-id", "c-1", "--user-id", "0"]).is_err());
        assert!(parse_args(["deep-clean", "--root", "/tmp/p"]).is_err());
        assert!(parse_args(["deep-clean", "--analyze", "--offline"]).is_err());
        assert!(parse_args(["integration-status", "--root", "/tmp/p"]).is_err());
        assert!(parse_args(["integration-status", "--root", "/tmp/p", "--user-id", "0"]).is_err());
        assert!(parse_args(["integration-status", "--root", "/tmp/p", "--user-id", "abc"]).is_err());
    }
}
