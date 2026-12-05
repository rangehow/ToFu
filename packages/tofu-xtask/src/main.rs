//! Rust/TypeScript contract generation.
//!
//! `tofu-xtask contracts [--check] [--root DIR]` renders the retained
//! non-Python artifacts from the machine-readable contracts:
//!
//! - `contracts/api_v1.yaml` -> `packages/tofu-contracts/src/generated_api_v1.rs`
//!   and `contracts/api_endpoint_index_v1.json`;
//! - `contracts/events_v1.json` -> `packages/tofu-contracts/src/generated_events_v1.rs`
//!   and `frontend/src/api/event-contract.generated.ts`;
//! - `contracts/events_v1.json` + `contracts/conversation_sync_v3.yaml` -> the
//!   87 golden wire fixtures.
//!
//! Python emitters and Python-owner checks were retired with the Python tree;
//! retained Python artifacts are not regenerated.

mod api_v1;
mod events;
mod json;
mod names;
mod native_proof;
mod output;
mod python;
mod wire_fixtures;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use output::Output;

fn read(root: &Path, relative: &str) -> Result<String, String> {
    fs::read_to_string(root.join(relative)).map_err(|error| format!("{relative}: {error}"))
}

fn contract_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let api = api_v1::load(&read(root, api_v1::CONTRACT)?)?;
    let events = events::load(&read(root, events::CONTRACT)?)?;
    let mut outputs = vec![
        Output::borrowed(
            api_v1::RUST_OUTPUT,
            output::rustfmt(root, api_v1::RUST_OUTPUT, api_v1::render_rust(&api)?)?,
        ),
        Output::borrowed(api_v1::INDEX_OUTPUT, api_v1::render_index(&api)?),
        Output::borrowed(
            events::RUST_OUTPUT,
            output::rustfmt(root, events::RUST_OUTPUT, events::render_rust(&events)?)?,
        ),
        Output::borrowed(events::TS_OUTPUT, events::render_typescript(&events)?),
    ];
    outputs.extend(wire_fixtures::render_outputs(
        &read(root, wire_fixtures::EVENTS_CONTRACT)?,
        &read(root, wire_fixtures::SYNC_CONTRACT)?,
    )?);
    Ok(outputs)
}

fn parse_args(args: &[String]) -> Result<(bool, PathBuf), String> {
    let mut check = false;
    let mut root: Option<PathBuf> = None;
    let mut command = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "contracts" => command = true,
            "--check" => check = true,
            "--root" => {
                index += 1;
                root = Some(PathBuf::from(
                    args.get(index).ok_or("--root requires a directory")?,
                ));
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        index += 1;
    }
    if !command {
        return Err("usage: tofu-xtask contracts [--check] [--root DIR]".into());
    }
    let root = root.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    Ok((check, root))
}

fn run() -> Result<ExitCode, String> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.first().is_some_and(|arg| arg == "native-proof") {
        return native_proof::run(
            &args[1..],
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
        );
    }
    let (check, root) = parse_args(&args)?;
    let outputs = contract_outputs(&root)?;
    let expected: HashSet<String> = outputs
        .iter()
        .filter(|output| output.path.starts_with("contracts/fixtures/"))
        .map(|output| output.path.to_string())
        .collect();
    let orphans = wire_fixtures::find_orphan_fixtures(&root, &expected)?;
    let changed = output::publish(&root, &outputs, check)?;
    if check {
        if changed.is_empty() && orphans.is_empty() {
            println!("contract outputs fresh: {} files", outputs.len());
            return Ok(ExitCode::SUCCESS);
        }
        for path in &changed {
            eprintln!("{path} is stale");
        }
        for path in &orphans {
            eprintln!("{path} is an orphan fixture");
        }
        eprintln!("run: make contracts");
        return Ok(ExitCode::FAILURE);
    }
    for path in &orphans {
        let _ = fs::remove_file(root.join(path));
        println!("removed {path}");
    }
    for path in &changed {
        println!("wrote {path}");
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
