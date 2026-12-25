//! Direct CLI driver for ToFu's pure-Rust Cinema Director engine (`dispatch_cinema_op`).
//!
//! Usage:
//!   tofu-cinema-cli <op> <payload.json>
//!   tofu-cinema-cli <op> -   # read JSON payload from stdin

use std::io::Read;
use std::process::ExitCode;

use serde_json::Value;
use tofu_media_studio::motion::cinema::dispatch_cinema_op;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(op) = args.next() else {
        eprintln!("usage: tofu-cinema-cli <op> <payload.json|->");
        return ExitCode::from(2);
    };
    let Some(payload_arg) = args.next() else {
        eprintln!("usage: tofu-cinema-cli <op> <payload.json|->");
        return ExitCode::from(2);
    };
    let raw = if payload_arg == "-" {
        let mut buf = String::new();
        if let Err(err) = std::io::stdin().read_to_string(&mut buf) {
            eprintln!("failed to read stdin: {err}");
            return ExitCode::from(1);
        }
        buf
    } else {
        match std::fs::read_to_string(&payload_arg) {
            Ok(text) => text,
            Err(err) => {
                eprintln!("failed to read {payload_arg}: {err}");
                return ExitCode::from(1);
            }
        }
    };
    let payload: Value = match serde_json::from_str(&raw) {
        Ok(val) => val,
        Err(err) => {
            eprintln!("invalid JSON payload: {err}");
            return ExitCode::from(2);
        }
    };
    match dispatch_cinema_op(&op, &payload) {
        Ok(result) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string())
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}
