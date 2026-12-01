//! tofu-xtask: the repository's contract generators (Rust rewrite Phase 7,
//! docs/RUST_REWRITE_EVIDENCE.md "Contracts as the single source of Rust types").
//!
//! `tofu-xtask contracts [--check] [--root DIR]` renders every artefact derived
//! from the machine-readable contracts and writes the changed ones atomically,
//! or with `--check` lists stale outputs and exits 1. It reads only the
//! contracts; the Python owners that still implement a contract (route
//! assembly, the event registry, the sidecar operation registry) are checked
//! against it by the matching `scripts/gen_*` checker, which renders nothing.
//! Focused subcommands (`storage-v2`, `api-v4`, `api-v1-model-routing`,
//! `conversation-sync`, `tofudb-ir`) render a single contract family so callers
//! holding just that contract can delegate rendering without reading unrelated
//! contracts.
//!
//! | Contract | Outputs |
//! |---|---|
//! | `contracts/api_v1.yaml` | `packages/tofu-contracts/src/generated_api_v1.rs`, `contracts/api_endpoint_index_v1.json` |
//! | `contracts/events_v1.json` | `packages/tofu-contracts/src/generated_events_v1.rs`, `frontend/src/api/event-contract.generated.ts` |
//! | `contracts/storage_operations_v1.json` | `packages/tofu-db/src/generated_storage_operations.rs`, `scripts/generated_storage_operations.py`, `tofu_db/generated_contract.py` |
//! | `contracts/storage_v2.json` | `packages/tofu-db/src/generated_storage_v2.rs`, `lib/storage/generated_v2_semantics.py`, `tofu_db/generated_v2.py`, `scripts/generated_storage_v2.py` |
//! | `contracts/api_v4.yaml` | `lib/generated_api_v4_constants.py`, `lib/generated_api_v4.py`, `clients/python/tofu_sdk/api_v4_generated.py`, `clients/typescript/src/api-v4.generated.ts`, `android/app/src/main/java/com/tofu/client/api/ApiV4Generated.kt`, `ios/Sources/TofuClientCore/ApiV4Generated.swift` |
//! | `contracts/api_v1_model_routing.yaml` | `lib/generated_api_v1_model_routing.py`, `frontend/src/api/api-v1-model-routing.generated.ts`, `lib/model_routing/generated_inference_defaults.py` |
//! | `contracts/conversation_sync_v3.yaml` | `lib/conversation_sync/generated_contract.py`, `packages/tofu-db/src/generated_system_note_vocabulary.rs`, `packages/tofu-db/src/generated_conversation_change_page.rs`, `frontend/src/api/conversation-sync.generated.ts` |
//! | `contracts/tofudb_ir_v1.json` | `lib/storage_authority_sql/generated_storage_receipts.py`, `packages/tofu-db/src/generated_paper_build.rs`, `packages/tofu-db/src/generated_tofudb_ir.rs`, `lib/storage_authority_sql/migration/generated_tofudb_migration.py`, `packages/tofu-db/src/generated_conversation_search.rs`, `lib/storage/generated_worker_job_contract.py`, `lib/storage_authority_sql/native_worker_clock/generated_clock_contract.h`, `lib/storage_authority_sql/generated_billing_contract.py` |

mod api_v1;
mod api_v1_model_routing;
mod api_v4;
mod conversation_sync;
mod events;
mod json;
mod names;
mod output;
mod python;
mod storage_operations;
mod storage_v2;
mod tofudb_ir;

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Map, Value};

use output::Output;

const USAGE: &str = "usage: tofu-xtask contracts|storage-v2|api-v4|api-v1-model-routing|conversation-sync|tofudb-ir [--check] [--root DIR]";

#[derive(Default)]
struct ModelRoutingOptions {
    inference_defaults_source: Option<String>,
    python_output: Option<String>,
    typescript_output: Option<String>,
    inference_defaults_output: Option<String>,
    print_inference_defaults: bool,
}

#[derive(Default)]
struct ConversationSyncOptions {
    print_typescript: bool,
    document_stdin: bool,
}

#[derive(Default)]
struct TofudbIrOptions {
    bundle_stdin: bool,
    emit_json: bool,
}

fn read(root: &Path, relative: &str) -> Result<String, String> {
    fs::read_to_string(root.join(relative)).map_err(|error| format!("{relative}: {error}"))
}

fn read_stdin() -> Result<String, String> {
    let mut buffer = String::new();
    io::stdin()
        .read_to_string(&mut buffer)
        .map_err(|error| format!("stdin: {error}"))?;
    Ok(buffer)
}

fn storage_v2_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let storage = storage_v2::load(&read(root, storage_v2::CONTRACT)?)?;
    Ok(vec![
        Output::borrowed(
            storage_v2::RUST_OUTPUT,
            output::rustfmt(
                root,
                storage_v2::RUST_OUTPUT,
                storage_v2::render_rust(&storage)?,
            )?,
        ),
        Output::borrowed(
            storage_v2::PYTHON_OUTPUT,
            storage_v2::render_python_semantics(&storage)?,
        ),
        Output::borrowed(
            storage_v2::WIRE_PYTHON_OUTPUT,
            storage_v2::render_wire_python(&storage)?,
        ),
        Output::borrowed(
            storage_v2::COMPAT_PYTHON_OUTPUT,
            storage_v2::render_compat_python(),
        ),
    ])
}

fn api_v4_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let document = api_v4::load(&read(root, api_v4::CONTRACT)?)?;
    Ok(vec![
        Output::borrowed(
            api_v4::SERVER_CONSTANTS_OUTPUT,
            api_v4::render_server_constants(&document)?,
        ),
        Output::borrowed(
            api_v4::SERVER_OUTPUT,
            api_v4::render_server_python(&document)?,
        ),
        Output::borrowed(
            api_v4::PYTHON_OUTPUT,
            api_v4::render_python_client(&document)?,
        ),
        Output::borrowed(
            api_v4::TYPESCRIPT_OUTPUT,
            api_v4::render_typescript_client(&document)?,
        ),
        Output::borrowed(
            api_v4::KOTLIN_OUTPUT,
            api_v4::render_kotlin_client(&document)?,
        ),
        Output::borrowed(
            api_v4::SWIFT_OUTPUT,
            api_v4::render_swift_client(&document)?,
        ),
    ])
}

fn api_v1_model_routing_outputs(
    root: &Path,
    options: &ModelRoutingOptions,
) -> Result<Vec<Output>, String> {
    let loaded = api_v1_model_routing::load(
        &read(root, api_v1_model_routing::CONTRACT)?,
        &read(root, api_v1_model_routing::ENTITY_SCHEMA)?,
        &read(root, api_v1_model_routing::RECIPE_SCHEMA)?,
    )?;
    let defaults_source = options
        .inference_defaults_source
        .as_deref()
        .unwrap_or(api_v1_model_routing::INFERENCE_DEFAULTS_SOURCE);
    let defaults_json = read(root, defaults_source)?;

    let python_out = match &options.python_output {
        Some(path) => Output::owned(path.clone(), api_v1_model_routing::render_python(&loaded)),
        None => Output::borrowed(
            api_v1_model_routing::PYTHON_OUTPUT,
            api_v1_model_routing::render_python(&loaded),
        ),
    };
    let ts_out = match &options.typescript_output {
        Some(path) => Output::owned(
            path.clone(),
            api_v1_model_routing::render_typescript(&loaded)?,
        ),
        None => Output::borrowed(
            api_v1_model_routing::TYPESCRIPT_OUTPUT,
            api_v1_model_routing::render_typescript(&loaded)?,
        ),
    };
    let defaults_out = match &options.inference_defaults_output {
        Some(path) => Output::owned(
            path.clone(),
            api_v1_model_routing::render_inference_defaults(&defaults_json)?,
        ),
        None => Output::borrowed(
            api_v1_model_routing::INFERENCE_DEFAULTS_OUTPUT,
            api_v1_model_routing::render_inference_defaults(&defaults_json)?,
        ),
    };
    Ok(vec![python_out, ts_out, defaults_out])
}

fn conversation_sync_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let loaded = conversation_sync::load(
        &read(root, conversation_sync::CONTRACT)?,
        &read(root, conversation_sync::API_RELEASE_CONTRACT)?,
    )?;
    Ok(vec![
        Output::borrowed(
            conversation_sync::PYTHON_OUTPUT,
            conversation_sync::render_python(&loaded)?,
        ),
        Output::borrowed(
            conversation_sync::RUST_NOTE_VOCABULARY_OUTPUT,
            output::rustfmt(
                root,
                conversation_sync::RUST_NOTE_VOCABULARY_OUTPUT,
                conversation_sync::render_rust_note_vocabulary(&loaded)?,
            )?,
        ),
        Output::borrowed(
            conversation_sync::RUST_CHANGE_PAGE_OUTPUT,
            output::rustfmt(
                root,
                conversation_sync::RUST_CHANGE_PAGE_OUTPUT,
                conversation_sync::render_rust_change_page(&loaded)?,
            )?,
        ),
        Output::borrowed(
            conversation_sync::TYPESCRIPT_OUTPUT,
            conversation_sync::render_typescript(&loaded)?,
        ),
    ])
}

fn tofudb_ir_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let loaded = tofudb_ir::load_from_dir(root)?;
    tofudb_ir::render_all(&loaded, root)
}

fn contract_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let api = api_v1::load(&read(root, api_v1::CONTRACT)?)?;
    let events = events::load(&read(root, events::CONTRACT)?)?;
    let storage = storage_operations::load(&read(root, storage_operations::CONTRACT)?)?;
    let storage_python = storage_operations::render_python(&storage)?;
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
        Output::borrowed(
            storage_operations::RUST_OUTPUT,
            storage_operations::render_rust(&storage)?,
        ),
        Output::borrowed(storage_operations::PYTHON_OUTPUT, storage_python.clone()),
        Output::borrowed(storage_operations::PACKAGE_PYTHON_OUTPUT, storage_python),
    ];
    outputs.extend(storage_v2_outputs(root)?);
    outputs.extend(api_v4_outputs(root)?);
    outputs.extend(api_v1_model_routing_outputs(
        root,
        &ModelRoutingOptions::default(),
    )?);
    outputs.extend(conversation_sync_outputs(root)?);
    outputs.extend(tofudb_ir_outputs(root)?);
    Ok(outputs)
}

/// The nearest directory at or above the working directory holding `marker`.
fn repository_root(marker: &str) -> Result<PathBuf, String> {
    let start = std::env::current_dir().map_err(|error| format!("working directory: {error}"))?;
    start
        .ancestors()
        .find(|directory| directory.join(marker).is_file())
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("no {marker} at or above {}", start.display()))
}

fn run(arguments: &[String]) -> Result<ExitCode, String> {
    let mut check = false;
    let mut root = None;
    let mut model_routing = ModelRoutingOptions::default();
    let mut conv_sync = ConversationSyncOptions::default();
    let mut ir_opts = TofudbIrOptions::default();
    let mut rest = arguments.iter();
    let command = rest.next().map(String::as_str);
    match command {
        Some(
            "contracts"
            | "storage-v2"
            | "api-v4"
            | "api-v1-model-routing"
            | "conversation-sync"
            | "tofudb-ir",
        ) => {}
        _ => return Err(USAGE.into()),
    }
    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "--check" => check = true,
            "--root" => root = Some(PathBuf::from(rest.next().ok_or(USAGE)?)),
            "--inference-defaults-source" if command == Some("api-v1-model-routing") => {
                model_routing.inference_defaults_source = Some(rest.next().ok_or(USAGE)?.clone());
            }
            "--python-output" if command == Some("api-v1-model-routing") => {
                model_routing.python_output = Some(rest.next().ok_or(USAGE)?.clone());
            }
            "--typescript-output" if command == Some("api-v1-model-routing") => {
                model_routing.typescript_output = Some(rest.next().ok_or(USAGE)?.clone());
            }
            "--inference-defaults-output" if command == Some("api-v1-model-routing") => {
                model_routing.inference_defaults_output = Some(rest.next().ok_or(USAGE)?.clone());
            }
            "--print-inference-defaults" if command == Some("api-v1-model-routing") => {
                model_routing.print_inference_defaults = true;
            }
            "--print-typescript" if command == Some("conversation-sync") => {
                conv_sync.print_typescript = true;
            }
            "--document-stdin" if command == Some("conversation-sync") => {
                conv_sync.document_stdin = true;
            }
            "--bundle-stdin" if command == Some("tofudb-ir") => {
                ir_opts.bundle_stdin = true;
            }
            "--emit-json" if command == Some("tofudb-ir") => {
                ir_opts.emit_json = true;
            }
            _ => return Err(USAGE.into()),
        }
    }
    let root = match root {
        Some(root) => root,
        None => repository_root(match command {
            Some("storage-v2") => storage_v2::CONTRACT,
            Some("api-v4") => api_v4::CONTRACT,
            Some("api-v1-model-routing") => api_v1_model_routing::CONTRACT,
            Some("conversation-sync") => conversation_sync::CONTRACT,
            Some("tofudb-ir") => tofudb_ir::CONTRACT,
            _ => api_v1::CONTRACT,
        })?,
    };
    if command == Some("api-v1-model-routing") && model_routing.print_inference_defaults {
        let source = model_routing
            .inference_defaults_source
            .as_deref()
            .unwrap_or(api_v1_model_routing::INFERENCE_DEFAULTS_SOURCE);
        let rendered = api_v1_model_routing::render_inference_defaults(&read(&root, source)?)?;
        print!("{rendered}");
        return Ok(ExitCode::SUCCESS);
    }
    if command == Some("conversation-sync") && conv_sync.print_typescript {
        let release_yaml = read(&root, conversation_sync::API_RELEASE_CONTRACT)?;
        let rendered = if conv_sync.document_stdin {
            let document_json = read_stdin()?;
            conversation_sync::render_typescript_from_json(&document_json, &release_yaml)?
        } else {
            let loaded =
                conversation_sync::load(&read(&root, conversation_sync::CONTRACT)?, &release_yaml)?;
            conversation_sync::render_typescript(&loaded)?
        };
        print!("{rendered}");
        return Ok(ExitCode::SUCCESS);
    }
    if command == Some("tofudb-ir") && ir_opts.emit_json {
        let loaded = if ir_opts.bundle_stdin {
            let bundle_json = read_stdin()?;
            tofudb_ir::load_from_bundle_json(&bundle_json)?
        } else {
            tofudb_ir::load_from_dir(&root)?
        };
        let outputs = tofudb_ir::render_all(&loaded, &root)?;
        let mut map = Map::with_capacity(outputs.len());
        for item in outputs {
            map.insert(item.path.into_owned(), Value::String(item.text));
        }
        let encoded = serde_json::to_string(&Value::Object(map))
            .map_err(|error| format!("encode outputs JSON: {error}"))?;
        print!("{encoded}");
        return Ok(ExitCode::SUCCESS);
    }
    let outputs = match command {
        Some("storage-v2") => storage_v2_outputs(&root)?,
        Some("api-v4") => api_v4_outputs(&root)?,
        Some("api-v1-model-routing") => api_v1_model_routing_outputs(&root, &model_routing)?,
        Some("conversation-sync") => conversation_sync_outputs(&root)?,
        Some("tofudb-ir") => {
            if ir_opts.bundle_stdin {
                let loaded = tofudb_ir::load_from_bundle_json(&read_stdin()?)?;
                tofudb_ir::render_all(&loaded, &root)?
            } else {
                tofudb_ir_outputs(&root)?
            }
        }
        _ => contract_outputs(&root)?,
    };
    let changed = output::publish(&root, &outputs, check)?;
    if check {
        if changed.is_empty() {
            println!("contract outputs fresh: {} files", outputs.len());
            return Ok(ExitCode::SUCCESS);
        }
        for path in &changed {
            eprintln!("{path} is stale");
        }
        eprintln!("run: make contracts");
        return Ok(ExitCode::FAILURE);
    }
    for path in &changed {
        println!("wrote {path}");
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match run(&arguments) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("tofu-xtask: {message}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("packages/tofu-xtask sits two levels below repository root")
            .to_path_buf()
    }

    fn temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tofu-xtask-{label}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn copy_file(src_root: &Path, dst_root: &Path, relative: &str) {
        let dst = dst_root.join(relative);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::copy(src_root.join(relative), dst).expect("copy fixture file");
    }

    #[test]
    fn api_v4_write_check_and_drift_detection() {
        let root = repo_root();
        let scratch = temp_dir("api-v4");
        copy_file(&root, &scratch, api_v4::CONTRACT);

        let args = |extra: &[&str]| -> Vec<String> {
            let mut list = vec![
                "api-v4".to_string(),
                "--root".to_string(),
                scratch.to_string_lossy().into_owned(),
            ];
            list.extend(extra.iter().map(|s| (*s).to_string()));
            list
        };

        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::FAILURE);
        assert_eq!(run(&args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::SUCCESS);

        // Mutating one rendered output causes --check to fail.
        let mutated = scratch.join(api_v4::TYPESCRIPT_OUTPUT);
        fs::write(&mutated, "// drifted\n").expect("mutate output");
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::FAILURE);

        // Regenerating repairs drift cleanly.
        assert_eq!(run(&args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::SUCCESS);

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn api_v1_model_routing_write_check_and_drift_detection() {
        let root = repo_root();
        let scratch = temp_dir("model-routing");
        copy_file(&root, &scratch, api_v1_model_routing::CONTRACT);
        copy_file(&root, &scratch, api_v1_model_routing::ENTITY_SCHEMA);
        copy_file(&root, &scratch, api_v1_model_routing::RECIPE_SCHEMA);
        copy_file(
            &root,
            &scratch,
            api_v1_model_routing::INFERENCE_DEFAULTS_SOURCE,
        );

        let args = |extra: &[&str]| -> Vec<String> {
            let mut list = vec![
                "api-v1-model-routing".to_string(),
                "--root".to_string(),
                scratch.to_string_lossy().into_owned(),
            ];
            list.extend(extra.iter().map(|s| (*s).to_string()));
            list
        };

        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::FAILURE);
        assert_eq!(run(&args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::SUCCESS);

        let mutated = scratch.join(api_v1_model_routing::INFERENCE_DEFAULTS_OUTPUT);
        fs::write(&mutated, "# drifted\n").expect("mutate defaults output");
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::FAILURE);

        assert_eq!(run(&args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::SUCCESS);

        // Explicit path overrides (used by tests exercising drift on custom copies).
        let custom_dir = scratch.join("custom");
        let custom_defaults_src = scratch.join("alt-defaults.json");
        fs::copy(
            scratch.join(api_v1_model_routing::INFERENCE_DEFAULTS_SOURCE),
            &custom_defaults_src,
        )
        .expect("copy alt defaults");
        let custom_py = custom_dir.join("py.py");
        let custom_ts = custom_dir.join("ts.ts");
        let custom_def = custom_dir.join("def.py");
        let custom_args = |extra: &[&str]| -> Vec<String> {
            let mut list = vec![
                "api-v1-model-routing".to_string(),
                "--root".to_string(),
                scratch.to_string_lossy().into_owned(),
                "--inference-defaults-source".to_string(),
                custom_defaults_src.to_string_lossy().into_owned(),
                "--python-output".to_string(),
                custom_py.to_string_lossy().into_owned(),
                "--typescript-output".to_string(),
                custom_ts.to_string_lossy().into_owned(),
                "--inference-defaults-output".to_string(),
                custom_def.to_string_lossy().into_owned(),
            ];
            list.extend(extra.iter().map(|s| (*s).to_string()));
            list
        };
        assert_eq!(run(&custom_args(&["--check"])).unwrap(), ExitCode::FAILURE);
        assert_eq!(run(&custom_args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&custom_args(&["--check"])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(
            fs::read_to_string(&custom_def).unwrap(),
            fs::read_to_string(scratch.join(api_v1_model_routing::INFERENCE_DEFAULTS_OUTPUT))
                .unwrap()
        );

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn conversation_sync_write_check_and_drift_detection() {
        let root = repo_root();
        let scratch = temp_dir("conversation-sync");
        copy_file(&root, &scratch, conversation_sync::CONTRACT);
        copy_file(&root, &scratch, conversation_sync::API_RELEASE_CONTRACT);
        copy_file(&root, &scratch, "packages/tofu-db/Cargo.toml");

        let args = |extra: &[&str]| -> Vec<String> {
            let mut list = vec![
                "conversation-sync".to_string(),
                "--root".to_string(),
                scratch.to_string_lossy().into_owned(),
            ];
            list.extend(extra.iter().map(|s| (*s).to_string()));
            list
        };

        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::FAILURE);
        assert_eq!(run(&args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::SUCCESS);

        let mutated = scratch.join(conversation_sync::RUST_NOTE_VOCABULARY_OUTPUT);
        fs::write(&mutated, "// drifted\n").expect("mutate rust output");
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::FAILURE);

        assert_eq!(run(&args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::SUCCESS);

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn tofudb_ir_write_check_and_drift_detection() {
        let root = repo_root();
        let scratch = temp_dir("tofudb-ir");
        for contract in [
            tofudb_ir::CONTRACT,
            tofudb_ir::CATALOG_CONTRACT,
            tofudb_ir::SEARCH_CONTRACT,
            tofudb_ir::WORKER_CONTRACT,
            tofudb_ir::PAPER_CONTRACT,
            tofudb_ir::AUTOMATION_CONTRACT,
            tofudb_ir::AUTOMATION_STORAGE_CONTRACT,
            tofudb_ir::AUTOMATION_ACTIONS_CONTRACT,
            tofudb_ir::AUTOMATION_SKILL_SOURCES_CONTRACT,
            "packages/tofu-db/Cargo.toml",
        ] {
            copy_file(&root, &scratch, contract);
        }

        let args = |extra: &[&str]| -> Vec<String> {
            let mut list = vec![
                "tofudb-ir".to_string(),
                "--root".to_string(),
                scratch.to_string_lossy().into_owned(),
            ];
            list.extend(extra.iter().map(|s| (*s).to_string()));
            list
        };

        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::FAILURE);
        assert_eq!(run(&args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::SUCCESS);

        let mutated = scratch.join(tofudb_ir::IR_OUTPUT);
        fs::write(&mutated, "// drifted\n").expect("mutate ir output");
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::FAILURE);

        assert_eq!(run(&args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::SUCCESS);

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn contracts_check_passes_on_repository() {
        let root = repo_root();
        let args = vec![
            "contracts".to_string(),
            "--check".to_string(),
            "--root".to_string(),
            root.to_string_lossy().into_owned(),
        ];
        assert_eq!(run(&args).unwrap(), ExitCode::SUCCESS);
    }
}
