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
//!
//! `tofu-xtask retired-tests [--git]` verifies the deleted-Python-test
//! coverage ledger and, with `--git`, recomputes its owner inventory from the
//! boundary commit.
//! `tofu-xtask package-map [--check|--write-guides-baseline]` renders
//! `docs/PACKAGE_MAP.md` from the first-party Cargo manifests and ratchets the
//! set of crates that still lack an `AGENTS.md`/`README.md` owner guide.
//! `tofu-xtask docs-paths [--check|--write-baseline]` reports stale repository
//! paths in tracked Markdown and validates `docs/catalog.json`.
//! `tofu-xtask ci-matrix` prints the standalone-crate matrix generated from
//! first-party manifests, replacing the hand-maintained CI list.
//! `tofu-xtask native-proof <engine-wire|sql-wire>` verifies a clean Git snapshot.
//! `tofu-xtask server-test-authority` prints the local standalone authority path.

mod api_v1;
mod ci_matrix;
mod docs_paths;
mod events;
mod json;
mod names;
mod native_proof;
mod output;
mod package_map;
mod python;
mod retired_tests;
mod wire_fixtures;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use output::Output;

enum Command {
    Contracts {
        check: bool,
    },
    RetiredTests {
        git: bool,
    },
    PackageMap {
        check: bool,
        write_guides_baseline: bool,
    },
    DocsPaths {
        check: bool,
        write_baseline: bool,
    },
    CiMatrix,
}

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

fn split_root(
    args: impl IntoIterator<Item = String>,
) -> Result<(Vec<String>, Option<PathBuf>), String> {
    let mut args = args.into_iter();
    let mut root = None;
    let mut command = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--root" {
            if root.is_some() {
                return Err("Supply --root once".into());
            }
            root = Some(PathBuf::from(
                args.next().ok_or("--root requires a directory")?,
            ));
        } else {
            command.push(arg);
        }
    }
    Ok((command, root))
}

fn resolve_root(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    let is_checkout = |path: &Path| {
        path.join(api_v1::CONTRACT).is_file()
            && path.join("packages/tofu-xtask/Cargo.toml").is_file()
    };
    if let Some(root) = explicit {
        let canonical = root
            .canonicalize()
            .map_err(|error| format!("Cannot resolve ToFu checkout {}: {error}", root.display()))?;
        if is_checkout(&canonical) {
            return Ok(canonical);
        }
        return Err(format!(
            "{} is not a ToFu checkout root",
            canonical.display()
        ));
    }
    let current = std::env::current_dir().map_err(|error| error.to_string())?;
    current
        .ancestors()
        .find(|path| is_checkout(path))
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            format!(
                "No ToFu checkout contains {}. Use --root DIR",
                current.display()
            )
        })
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    let mut check = false;
    let mut git = false;
    let mut write_baseline = false;
    let mut write_guides_baseline = false;
    let mut command = None;
    for arg in args {
        match arg.as_str() {
            "contracts" | "retired-tests" | "package-map" | "docs-paths" | "ci-matrix" => {
                command = Some(arg.as_str())
            }
            "--check" => check = true,
            "--git" => git = true,
            "--write-baseline" => write_baseline = true,
            "--write-guides-baseline" => write_guides_baseline = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    match command {
        Some("contracts") => Ok(Command::Contracts { check }),
        Some("retired-tests") if check => Err("retired-tests always verifies; drop --check".into()),
        Some("retired-tests") => Ok(Command::RetiredTests { git }),
        Some("package-map") => Ok(Command::PackageMap {
            check,
            write_guides_baseline,
        }),
        Some("docs-paths") => Ok(Command::DocsPaths {
            check,
            write_baseline,
        }),
        Some("ci-matrix") if check || git || write_baseline || write_guides_baseline => {
            Err("ci-matrix takes no flags".into())
        }
        Some("ci-matrix") => Ok(Command::CiMatrix),
        _ => Err("usage: tofu-xtask [--root DIR] <contracts|retired-tests|package-map|docs-paths|ci-matrix|native-proof|server-test-authority>".into()),
    }
}

fn run() -> Result<ExitCode, String> {
    let (args, explicit) = split_root(std::env::args().skip(1))?;
    if args.as_slice() == ["server-test-authority"] {
        let root = resolve_root(explicit)?;
        println!("{}", native_proof::server_test_authority(&root)?.display());
        return Ok(ExitCode::SUCCESS);
    }
    if args.first().is_some_and(|arg| arg == "native-proof") {
        return native_proof::run(&args[1..], &resolve_root(explicit)?);
    }
    let command = parse_args(&args)?;
    let root = resolve_root(explicit)?;
    let check = match command {
        Command::RetiredTests { git } => {
            return match retired_tests::verify(&root, git) {
                Ok(summary) => {
                    println!("{summary}");
                    Ok(ExitCode::SUCCESS)
                }
                Err(errors) => {
                    eprintln!("{errors}");
                    Ok(ExitCode::FAILURE)
                }
            };
        }
        Command::PackageMap {
            check,
            write_guides_baseline,
        } => return package_map::run(&root, check, write_guides_baseline),
        Command::DocsPaths {
            check,
            write_baseline,
        } => return docs_paths::run(&root, check, write_baseline),
        Command::CiMatrix => return ci_matrix::run(&root),
        Command::Contracts { check } => check,
    };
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
