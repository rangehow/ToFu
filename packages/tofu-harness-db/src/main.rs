//! `tofu-harness-db` CLI — initialize, serve, inspect, verify, salvage, backup, and restore.
//!
//! ## Responsibility
//! Provides a crisp, zero-external-arg-parser pure-Rust CLI for operating a
//! `tofu-harness-db` store locally or as an HTTP/JSON + SSE server.
//!
//! ## Invariants
//! - Zero hidden `std::env` tuning knobs; all behavior is controlled explicitly
//!   through CLI flags.
//! - Every administrative subcommand (`init`, `inspect`, `verify`, `salvage`,
//!   `backup`, `restore`) emits structured JSON to stdout for both humans and
//!   automated harnesses.

#![deny(unsafe_code)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::json;
use tofu_harness_db::{
    serve_until_ctrl_c, Durability, HarnessConfig, HarnessDb, ServerConfig,
};

fn usage() -> &'static str {
    "\
tofu-harness-db — Standalone pure-Rust Agent Harness Database

USAGE:
  tofu-harness-db init    --data-dir <path> [--durability strict|normal]
  tofu-harness-db serve   --data-dir <path> [--bind 127.0.0.1:7432] [--durability strict|normal] [--bearer-token <tok>]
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

            let db = Arc::new(
                HarnessDb::open(
                    &data_dir,
                    HarnessConfig {
                        durability,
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
