//! `tofu-harness-db` CLI — initialize, serve, sql, sync, inspect, verify, salvage, backup, and restore.
//!
//! ## Responsibility
//! Provides a crisp, zero-external-arg-parser pure-Rust CLI for operating a
//! `tofu-harness-db` store locally, synchronizing with S3/local object storage,
//! running strictly read-only analytical SQL queries, or serving the HTTP/JSON + SSE API.
//!
//! ## Invariants
//! - Zero hidden `std::env` tuning knobs; all behavior is controlled explicitly
//!   through CLI flags.
//! - Every administrative subcommand (`init`, `sync`, `inspect`, `verify`, `salvage`,
//!   `backup`, `restore`) emits structured JSON to stdout for both humans and
//!   automated harnesses; `sql` emits either an aligned ASCII table (`--format table`,
//!   default) or structured JSON (`--format json`).

#![deny(unsafe_code)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::json;
#[cfg(feature = "sql")]
use serde_json::Value;
#[cfg(feature = "sql")]
use tofu_harness_db::SqlQueryResult;
#[cfg(feature = "s3")]
use tofu_harness_db::{S3Config, S3ObjectStore};
use tofu_harness_db::{
    serve_until_ctrl_c, Durability, HarnessConfig, HarnessDb, HydrationFilter, LocalObjectStore,
    ObjectStore, Scope, ServerConfig, VectorQuantization, DEFAULT_SESSION_BRANCH,
};

fn usage() -> &'static str {
    "\
tofu-harness-db — Standalone pure-Rust Agent Harness Database

USAGE:
  tofu-harness-db init    --data-dir <path> [--durability strict|normal]
  tofu-harness-db serve   --data-dir <path> [--bind 127.0.0.1:7432] [--durability strict|normal]
                          [--bearer-token <tok>] [--auto-maintenance] [--quantization fp32|sq8]
  tofu-harness-db sql     --data-dir <path> [--tenant-id <id>] [--owner-id <id>] [--format table|json] \"<SQL>\"
  tofu-harness-db sync push --data-dir <path>
                          (--local-store <dir> | --s3-endpoint <url> --s3-bucket <bucket> --s3-region <region>
                           --s3-access-key <ak> --s3-secret-key <sk> [--s3-prefix <pfx>] [--s3-session-token <tok>] [--s3-force-path-style])
  tofu-harness-db sync hydrate --data-dir <path>
                          (--local-store <dir> | --s3-endpoint <url> --s3-bucket <bucket> --s3-region <region>
                           --s3-access-key <ak> --s3-secret-key <sk> [--s3-prefix <pfx>] [--s3-session-token <tok>] [--s3-force-path-style])
                          [--session-id <sid> [--branch <br>] [--tenant-id <t>] [--owner-id <o>]]
                          [--durability strict|normal] [--quantization fp32|sq8] [--auto-maintenance]
  tofu-harness-db inspect --data-dir <path>
  tofu-harness-db verify  --data-dir <path>
  tofu-harness-db salvage --data-dir <path> --output-dir <path>
  tofu-harness-db backup  --data-dir <path> --backup-dir <path>
  tofu-harness-db restore --backup-dir <path> --data-dir <path>
"
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        print!("{}", usage());
        return ExitCode::SUCCESS;
    }

    match run_cli(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run_cli(args: &[String]) -> std::result::Result<(), String> {
    let subcmd = args[0].as_str();
    let rest = &args[1..];

    match subcmd {
        "init" => {
            let data_dir = require_flag_path(rest, "--data-dir")?;
            let durability = parse_durability(optional_flag(rest, "--durability")?)?;
            let db = HarnessDb::open(
                &data_dir,
                HarnessConfig {
                    durability,
                    ..HarnessConfig::default()
                },
            )
            .map_err(|e| e.to_string())?;
            let out = json!({
                "initialized": true,
                "data_dir": data_dir.display().to_string(),
                "store_uuid": db.store_uuid(),
                "current_sequence": db.current_sequence(),
                "durability": durability_label(durability),
            });
            print_json(&out)?;
            Ok(())
        }
        "serve" => {
            let data_dir = require_flag_path(rest, "--data-dir")?;
            let bind_str = optional_flag(rest, "--bind")?.unwrap_or_else(|| "127.0.0.1:7432".into());
            let bind_addr: SocketAddr = bind_str
                .parse()
                .map_err(|e| format!("invalid --bind '{bind_str}': {e}"))?;
            let durability = parse_durability(optional_flag(rest, "--durability")?)?;
            let bearer_token = optional_flag(rest, "--bearer-token")?;
            let auto_maintenance = has_bool_flag(rest, "--auto-maintenance");
            let vector_quantization = parse_quantization(optional_flag(rest, "--quantization")?)?;

            let db = Arc::new(
                HarnessDb::open(
                    &data_dir,
                    HarnessConfig {
                        durability,
                        auto_maintenance,
                        vector_quantization,
                        ..HarnessConfig::default()
                    },
                )
                .map_err(|e| e.to_string())?,
            );

            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("failed to build tokio runtime: {e}"))?;

            let cfg = ServerConfig {
                bind_addr,
                require_explicit_scope: bearer_token.is_some(),
                bearer_token,
            };
            rt.block_on(serve_until_ctrl_c(db, cfg))
                .map_err(|e| e.to_string())
        }
        "sync" => run_sync_subcmd(rest),
        #[cfg(feature = "sql")]
        "sql" => run_sql_subcmd(rest),
        #[cfg(not(feature = "sql"))]
        "sql" => Err("the 'sql' subcommand requires compiling with the 'sql' feature".into()),
        "inspect" => {
            let data_dir = require_flag_path(rest, "--data-dir")?;
            // Zero-mutation inspection via ReadOnlyShadowVfs offline verify!
            let report = HarnessDb::verify_offline(&data_dir, None).map_err(|e| e.to_string())?;
            let out = json!({
                "data_dir": data_dir.display().to_string(),
                "store_uuid": report.store_uuid,
                "control_generation": report.control_generation,
                "durable_sequence": report.durable_sequence,
                "valid_control_slots": report.valid_control_slots,
                "wal_frames_replayed": report.wal_frames_replayed,
                "torn_wal_tail_bytes": report.torn_wal_tail_bytes,
                "branches": report.branches_verified,
                "snapshot_pins": report.snapshot_pins_verified,
                "blobs": report.blobs_verified,
                "blocks": report.blocks_verified,
                "segments": report.segments_verified,
            });
            print_json(&out)?;
            Ok(())
        }
        "verify" => {
            let data_dir = require_flag_path(rest, "--data-dir")?;
            let report = HarnessDb::verify_offline(&data_dir, None).map_err(|e| e.to_string())?;
            print_json(&report)?;
            Ok(())
        }
        "salvage" => {
            let data_dir = require_flag_path(rest, "--data-dir")?;
            let output_dir = require_flag_path(rest, "--output-dir")?;
            let report = HarnessDb::salvage_offline(&data_dir, &output_dir, None)
                .map_err(|e| e.to_string())?;
            print_json(&report)?;
            Ok(())
        }
        "backup" => {
            let data_dir = require_flag_path(rest, "--data-dir")?;
            let backup_dir = require_flag_path(rest, "--backup-dir")?;
            let db = HarnessDb::open(&data_dir, HarnessConfig::default())
                .map_err(|e| e.to_string())?;
            let report = db
                .backup_incremental(&backup_dir)
                .map_err(|e| e.to_string())?;
            print_json(&report)?;
            Ok(())
        }
        "restore" => {
            let backup_dir = require_flag_path(rest, "--backup-dir")?;
            let data_dir = require_flag_path(rest, "--data-dir")?;
            let report = HarnessDb::restore_backup(&backup_dir, &data_dir, None)
                .map_err(|e| e.to_string())?;
            print_json(&report)?;
            Ok(())
        }
        other => Err(format!("unknown subcommand '{other}'\n\n{}", usage())),
    }
}

fn optional_flag(args: &[String], flag: &str) -> std::result::Result<Option<String>, String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            let val = args
                .get(i + 1)
                .ok_or_else(|| format!("missing value for {flag}"))?;
            return Ok(Some(val.clone()));
        }
        if let Some(eq_val) = args[i].strip_prefix(&format!("{flag}=")) {
            return Ok(Some(eq_val.to_string()));
        }
        i += 1;
    }
    Ok(None)
}

fn has_bool_flag(args: &[String], flag: &str) -> bool {
    let prefix = format!("{flag}=");
    for arg in args {
        if arg == flag {
            return true;
        }
        if let Some(val) = arg.strip_prefix(&prefix) {
            return matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
        }
    }
    false
}

fn require_flag_path(args: &[String], flag: &str) -> std::result::Result<PathBuf, String> {
    optional_flag(args, flag)?
        .map(PathBuf::from)
        .ok_or_else(|| format!("missing required flag {flag}"))
}

fn parse_durability(raw: Option<String>) -> std::result::Result<Durability, String> {
    match raw.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None | Some("strict") => Ok(Durability::Strict),
        Some("normal") => Ok(Durability::Normal),
        Some(other) => Err(format!(
            "invalid --durability '{other}' (expected 'strict' or 'normal')"
        )),
    }
}

fn parse_quantization(raw: Option<String>) -> std::result::Result<VectorQuantization, String> {
    match raw.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None | Some("sq8") => Ok(VectorQuantization::Sq8),
        Some("fp32") => Ok(VectorQuantization::Fp32),
        Some(other) => Err(format!(
            "invalid --quantization '{other}' (expected 'fp32' or 'sq8')"
        )),
    }
}

fn open_cli_object_store(args: &[String]) -> std::result::Result<Box<dyn ObjectStore>, String> {
    let local_store = optional_flag(args, "--local-store")?;
    let s3_endpoint = optional_flag(args, "--s3-endpoint")?;
    let s3_bucket = optional_flag(args, "--s3-bucket")?;
    let s3_region = optional_flag(args, "--s3-region")?;
    let s3_access_key = optional_flag(args, "--s3-access-key")?;
    let s3_secret_key = optional_flag(args, "--s3-secret-key")?;
    let s3_prefix = optional_flag(args, "--s3-prefix")?.unwrap_or_default();
    let s3_session_token = optional_flag(args, "--s3-session-token")?;
    let s3_force_path_style = has_bool_flag(args, "--s3-force-path-style");

    let has_any_s3 = s3_endpoint.is_some()
        || s3_bucket.is_some()
        || s3_region.is_some()
        || s3_access_key.is_some()
        || s3_secret_key.is_some()
        || !s3_prefix.is_empty()
        || s3_session_token.is_some()
        || s3_force_path_style;

    if local_store.is_some() && has_any_s3 {
        return Err("cannot specify both --local-store and --s3-* flags".into());
    }
    if let Some(dir) = local_store {
        let store = LocalObjectStore::open(dir).map_err(|e| e.to_string())?;
        return Ok(Box::new(store));
    }
    if !has_any_s3 {
        return Err("missing object store target: specify --local-store <dir> or --s3-* flags".into());
    }

    let endpoint = s3_endpoint.ok_or_else(|| "missing required flag --s3-endpoint".to_string())?;
    let bucket = s3_bucket.ok_or_else(|| "missing required flag --s3-bucket".to_string())?;
    let region = s3_region.ok_or_else(|| "missing required flag --s3-region".to_string())?;
    let access_key_id =
        s3_access_key.ok_or_else(|| "missing required flag --s3-access-key".to_string())?;
    let secret_access_key =
        s3_secret_key.ok_or_else(|| "missing required flag --s3-secret-key".to_string())?;

    #[cfg(feature = "s3")]
    {
        let cfg = S3Config {
            endpoint,
            region,
            bucket,
            prefix: s3_prefix,
            access_key_id,
            secret_access_key,
            session_token: s3_session_token,
            force_path_style: s3_force_path_style,
        };
        let store = S3ObjectStore::new(cfg).map_err(|e| e.to_string())?;
        Ok(Box::new(store))
    }
    #[cfg(not(feature = "s3"))]
    {
        let _ = (
            endpoint,
            bucket,
            region,
            access_key_id,
            secret_access_key,
            s3_prefix,
            s3_session_token,
            s3_force_path_style,
        );
        Err("S3 cloud sync requires compiling tofu-harness-db with the 's3' feature".into())
    }
}

fn run_sync_subcmd(args: &[String]) -> std::result::Result<(), String> {
    let Some((action, rest)) = args.split_first() else {
        return Err("missing sync action (expected 'sync push' or 'sync hydrate')".into());
    };
    match action.as_str() {
        "push" => {
            let data_dir = require_flag_path(rest, "--data-dir")?;
            let store = open_cli_object_store(rest)?;
            let db = HarnessDb::open(&data_dir, HarnessConfig::default())
                .map_err(|e| e.to_string())?;
            let report = db.push_cloud(store.as_ref()).map_err(|e| e.to_string())?;
            print_json(&report)?;
            Ok(())
        }
        "hydrate" => {
            let data_dir = require_flag_path(rest, "--data-dir")?;
            let store = open_cli_object_store(rest)?;
            let durability = parse_durability(optional_flag(rest, "--durability")?)?;
            let vector_quantization = parse_quantization(optional_flag(rest, "--quantization")?)?;
            let auto_maintenance = has_bool_flag(rest, "--auto-maintenance");
            let session_id = optional_flag(rest, "--session-id")?;
            let branch = optional_flag(rest, "--branch")?;
            let tenant_id = optional_flag(rest, "--tenant-id")?.unwrap_or_else(|| "default".into());
            let owner_id = optional_flag(rest, "--owner-id")?.unwrap_or_else(|| "local".into());

            let cfg = HarnessConfig {
                durability,
                auto_maintenance,
                vector_quantization,
                ..HarnessConfig::default()
            };

            let (_db, report) = if let Some(sid) = session_id {
                let target_branch = branch.unwrap_or_else(|| DEFAULT_SESSION_BRANCH.to_string());
                let scope = Scope::new(tenant_id, owner_id).map_err(|e| e.to_string())?;
                HarnessDb::hydrate_session_branch(
                    &data_dir,
                    store.as_ref(),
                    cfg,
                    scope,
                    &sid,
                    &target_branch,
                )
                .map_err(|e| e.to_string())?
            } else {
                if branch.is_some() {
                    return Err("--branch requires --session-id".into());
                }
                HarnessDb::hydrate_from_cloud(
                    &data_dir,
                    store.as_ref(),
                    cfg,
                    HydrationFilter::FullStore,
                )
                .map_err(|e| e.to_string())?
            };
            print_json(&report)?;
            Ok(())
        }
        other => Err(format!(
            "unknown sync action '{other}' (expected 'push' or 'hydrate')"
        )),
    }
}

fn durability_label(d: Durability) -> &'static str {
    match d {
        Durability::Strict => "strict",
        Durability::Normal => "normal",
    }
}

fn print_json<T: serde::Serialize>(value: &T) -> std::result::Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    println!("{text}");
    Ok(())
}

#[cfg(feature = "sql")]
fn run_sql_subcmd(args: &[String]) -> std::result::Result<(), String> {
    let mut data_dir: Option<PathBuf> = None;
    let mut tenant_id = "default".to_string();
    let mut owner_id = "local".to_string();
    let mut format = "table".to_string();
    let mut sql_parts: Vec<String> = Vec::new();
    let mut after_double_dash = false;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if after_double_dash {
            sql_parts.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if arg == "--data-dir" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| "missing value for --data-dir".to_string())?;
            data_dir = Some(PathBuf::from(val));
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--data-dir=") {
            data_dir = Some(PathBuf::from(v));
            i += 1;
        } else if arg == "--tenant-id" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| "missing value for --tenant-id".to_string())?;
            tenant_id = val.clone();
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--tenant-id=") {
            tenant_id = v.to_string();
            i += 1;
        } else if arg == "--owner-id" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| "missing value for --owner-id".to_string())?;
            owner_id = val.clone();
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--owner-id=") {
            owner_id = v.to_string();
            i += 1;
        } else if arg == "--format" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| "missing value for --format".to_string())?;
            format = val.to_ascii_lowercase();
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--format=") {
            format = v.to_ascii_lowercase();
            i += 1;
        } else if arg.starts_with('-') {
            return Err(format!("unknown flag '{arg}' for sql subcommand"));
        } else {
            sql_parts.push(arg.clone());
            i += 1;
        }
    }

    let data_dir = data_dir.ok_or_else(|| "missing required flag --data-dir".to_string())?;
    if sql_parts.is_empty() {
        return Err("missing required positional <SQL> query argument".to_string());
    }
    if sql_parts.len() > 1 {
        return Err("expected a single quoted <SQL> query argument".to_string());
    }
    if format != "table" && format != "json" {
        return Err(format!(
            "invalid --format '{format}' (expected 'table' or 'json')"
        ));
    }

    let scope = Scope::new(tenant_id, owner_id).map_err(|e| e.to_string())?;
    let db = HarnessDb::open(&data_dir, HarnessConfig::default()).map_err(|e| e.to_string())?;
    let result = db
        .query_sql(scope, &sql_parts[0], &[])
        .map_err(|e| e.to_string())?;

    if format == "json" {
        print_json(&result)?;
    } else {
        print!("{}", format_sql_table(&result));
    }
    Ok(())
}

#[cfg(feature = "sql")]
fn format_sql_table(result: &SqlQueryResult) -> String {
    let mut widths: Vec<usize> = result.columns.iter().map(|c| c.chars().count()).collect();
    let formatted_rows: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(idx, val)| {
                    let cell = format_sql_cell(val);
                    if let Some(w) = widths.get_mut(idx) {
                        *w = (*w).max(cell.chars().count());
                    }
                    cell
                })
                .collect()
        })
        .collect();

    let mut out = String::new();
    let write_border = |buf: &mut String, widths: &[usize]| {
        buf.push('+');
        for &w in widths {
            for _ in 0..(w + 2) {
                buf.push('-');
            }
            buf.push('+');
        }
        buf.push('\n');
    };
    let write_row = |buf: &mut String, cells: &[String], widths: &[usize]| {
        buf.push('|');
        for (cell, &w) in cells.iter().zip(widths.iter()) {
            buf.push(' ');
            buf.push_str(cell);
            let pad = w.saturating_sub(cell.chars().count());
            for _ in 0..pad {
                buf.push(' ');
            }
            buf.push_str(" |");
        }
        buf.push('\n');
    };

    write_border(&mut out, &widths);
    write_row(&mut out, &result.columns, &widths);
    write_border(&mut out, &widths);
    for row in &formatted_rows {
        write_row(&mut out, row, &widths);
    }
    write_border(&mut out, &widths);
    out.push_str(&format!(
        "({} {}, {:.2} ms)\n",
        result.row_count,
        if result.row_count == 1 { "row" } else { "rows" },
        result.elapsed_us as f64 / 1000.0
    ));
    out
}

#[cfg(feature = "sql")]
fn format_sql_cell(val: &Value) -> String {
    match val {
        Value::Null => "NULL".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.replace(['\r', '\n'], " "),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(val).unwrap_or_default(),
    }
}
