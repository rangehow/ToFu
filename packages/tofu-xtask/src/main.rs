//! Rust, TypeScript, Kotlin, Swift, C, and JSON contract generation.
//!
//! `tofu-xtask contracts [--check] [--root DIR]` renders every retained
//! non-Python artifact from the machine-readable contracts in `contracts/`:
//!
//! - `contracts/api_v1.yaml` -> `packages/tofu-api-contracts/src/generated_api_v1.rs`
//!   and `contracts/api_endpoint_index_v1.json`
//! - `contracts/events_v1.json` -> `packages/tofu-contracts/src/generated_events_v1.rs`
//!   and `frontend/src/api/event-contract.generated.ts`
//! - `contracts/storage_operations_v1.json` -> `packages/tofu-contracts/src/generated_storage_operations.rs`
//! - `contracts/storage_v2.json` -> `packages/tofu-contracts/src/generated_storage_v2.rs`
//! - `contracts/api_v4.yaml` -> `clients/typescript/src/api-v4.generated.ts`,
//!   `android/app/src/main/java/com/tofu/client/api/ApiV4Generated.kt`,
//!   `ios/Sources/TofuClientCore/ApiV4Generated.swift`
//! - `contracts/api_v1_model_routing.yaml` (+ schemas) -> `frontend/src/api/api-v1-model-routing.generated.ts`
//! - `contracts/conversation_sync_v3.yaml` -> `packages/tofu-db/src/generated_system_note_vocabulary.rs`,
//!   `packages/tofu-db/src/generated_conversation_change_page.rs`,
//!   `frontend/src/api/conversation-sync.generated.ts`
//! - `contracts/tofudb_ir_v1.json` (+ search/worker/paper/automation schemas) ->
//!   `packages/tofu-db/src/generated_paper_build.rs`, `packages/tofu-db/src/generated_tofudb_ir.rs`,
//!   `packages/tofu-db/src/generated_conversation_search.rs`,
//!   `lib/storage_authority_sql/native_worker_clock/generated_clock_contract.h`
//! - `contracts/automation_v1.schema.json` (+ actions, management) -> `frontend/src/api/automation.generated.ts`
//! - `contracts/oauth_{accounts,usage}_v1.schema.json` -> `frontend/src/api/oauth-{accounts,usage}.generated.ts`
//! - `contracts/project_*` + `contracts/router_v1.schema.json` ->
//!   `frontend/src/api/{project-dispatch,project-continuity,project-coordination,router}.generated.ts`,
//!   `packages/tofu-db/src/generated_project_dispatch_storage.rs`
//! - `contracts/{channels,artifact_review,working_facts,paper_build,project_file_receipts}_v1.schema.json` ->
//!   `frontend/src/api/{channels,artifact-review,working-facts,paper-build}.generated.ts`,
//!   `contracts/generated/{paper_build_v1,file_receipts_v1}.json`
//! - `contracts/{model_context,task_event_delivery,worker_control,conversation_control,request_inspector_projection,native_checkpoint_control}*` ->
//!   `packages/tofu-db/src/generated_{model_context_projection,task_event_delivery,worker_control,request_inspector_projection,checkpoint_transport}.rs`,
//!   `contracts/native_commit_watch_abi_v1.h`, `packages/tofu-db/contracts/native_checkpoint_control_v1.schema.json`
//! - `contracts/{tool_result_surfaces_v1,native_checkpoint_storage_abi_v1}.json` ->
//!   `frontend/src/conversation/presentation/tool-result-surfaces.generated.ts`,
//!   `packages/tofu-runtime/src/generated_checkpoint_storage_abi.rs`,
//!   `contracts/native_checkpoint_storage_abi_v1.h`
//! - `contracts/events_v1.json` + `contracts/conversation_sync_v3.yaml` -> golden wire fixtures.
//!
//! `tofu-xtask retired-tests [--git]` verifies the deleted-Python-test
//! coverage ledger and, with `--git`, recomputes its owner inventory from the
//! boundary commit.
//! `tofu-xtask package-map [--check|--write-guides-baseline]` renders
//! `docs/PACKAGE_MAP.md` from the first-party Cargo manifests and ratchets the
//! set of crates that still lack an `AGENTS.md`/`README.md` owner guide.
//! `tofu-xtask docs-paths [--check|--write-baseline]` reports stale repository
//! paths in tracked Markdown and validates `docs/catalog.json`.
//! `tofu-xtask native-proof <engine-wire|sql-wire>` verifies a clean Git snapshot.
//! `tofu-xtask server-test-authority` prints the local standalone authority path.
//! `tofu-xtask android-check-proot <ANDROID_NATIVE_DIR> [BUILD_DIR]` checks Android proot ELF packages.
//! `tofu-xtask build-musl [--dist] [--bin NAME]... [--verify-only] [--docker-verify] [--json]` builds and verifies 100% static Linux musl ELF binaries.

mod android_proot;
mod api_v1;
mod api_v1_model_routing;
mod api_v4;
mod architecture;
mod automation;
mod bench;
mod conversation_sync;
mod docs_paths;
mod events;
mod execution_spec;
mod git_changes;
mod json;
mod json_schema_ts;
mod media_generation;
mod model_catalog_bundle;
mod names;
mod native_proof;
mod oauth;
mod output;
mod package_map;
mod policy_and_abi;
mod portable_musl;
mod project_contracts;
mod retired_tests;
mod schema_ts;
mod ship;
mod storage_and_replay;
mod storage_operations;
mod storage_v2;
mod supply_resilience;
mod test_behavior;
#[cfg(test)]
mod test_behavior_gaps_tests;
mod test_behavior_rules;
mod test_parallel;
mod tofudb_ir;
mod wire_fixtures;
mod yaml_json;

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
    Architecture,
}

fn read(root: &Path, relative: &str) -> Result<String, String> {
    fs::read_to_string(root.join(relative)).map_err(|error| format!("{relative}: {error}"))
}

fn contract_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let api_paths = api_v1::load_paths_source(root)?;
    let api = api_v1::load_with_components(&api_paths)?;
    let events = events::load(&read(root, events::CONTRACT)?)?;
    let storage_ops = storage_operations::load(&read(root, storage_operations::CONTRACT)?)?;
    let storage_v2_doc = storage_v2::load(&read(root, storage_v2::CONTRACT)?)?;
    let api_v4_doc = api_v4::load(&read(root, api_v4::CONTRACT)?)?;
    let model_routing = api_v1_model_routing::load(
        &read(root, api_v1_model_routing::CONTRACT)?,
        &read(root, api_v1_model_routing::ENTITY_SCHEMA)?,
        &read(root, api_v1_model_routing::RECIPE_SCHEMA)?,
    )?;
    let conv_sync = conversation_sync::load(
        &read(root, conversation_sync::CONTRACT)?,
        &read(root, conversation_sync::API_RELEASE_CONTRACT)?,
    )?;
    let ir_loaded = tofudb_ir::load_from_dir(root)?;
    let dispatch_storage = project_contracts::load_dispatch_storage(&read(
        root,
        project_contracts::DISPATCH_STORAGE_CONTRACT,
    )?)?;
    let (paper_ts, paper_json, file_receipts_json) = schema_ts::render_paper_build(
        &read(root, schema_ts::PAPER_BUILD_CONTRACT)?,
        &read(root, schema_ts::FILE_RECEIPTS_CONTRACT)?,
    )?;
    let worker_control = storage_and_replay::render_worker_control(
        &read(root, storage_and_replay::WORKER_CONTROL_CONTRACT)?,
        &read(root, storage_and_replay::CONVERSATION_CONTROL_CONTRACT)?,
    )?;
    let (checkpoint_rs, checkpoint_schema_copy) =
        storage_and_replay::render_native_checkpoint_control(&read(
            root,
            storage_and_replay::CHECKPOINT_CONTROL_CONTRACT,
        )?)?;
    let checkpoint_storage_abi = policy_and_abi::render_native_checkpoint_storage_abi(&read(
        root,
        policy_and_abi::CHECKPOINT_STORAGE_ABI_CONTRACT,
    )?)?;
    let (browser_timeouts_rs, browser_timeouts_js) =
        policy_and_abi::render_browser_command_timeouts(&read(
            root,
            policy_and_abi::BROWSER_COMMAND_TIMEOUTS_CONTRACT,
        )?)?;

    let offers = read(root, "contracts/commercial_offers_v1.json")?;
    serde_json::from_str::<serde_json::Value>(&offers).map_err(|error| error.to_string())?;
    let mut outputs = vec![
        Output::borrowed(
            "site/offers.generated.js",
            format!(
                "// Generated from contracts/commercial_offers_v1.json by make contracts.\nconst offers = {};\n",
                offers.trim()
            ),
        ),
        // API v1
        Output::borrowed(api_v1::CONTRACT, api_v1::render_yaml(&api_paths)?),
        Output::borrowed(
            api_v1::RUST_OUTPUT,
            api_v1::render_rust(&api, tofu_api_contracts::route_registry::ROUTES)?,
        ),
        Output::borrowed(
            api_v1::INDEX_OUTPUT,
            api_v1::render_index(&api, tofu_api_contracts::route_registry::ROUTES)?,
        ),
        // Events v1
        Output::borrowed(events::RUST_OUTPUT, events::render_rust(&events)?),
        Output::borrowed(events::TS_OUTPUT, events::render_typescript(&events)?),
        // Storage operations v1
        Output::borrowed(
            storage_operations::RUST_OUTPUT,
            storage_operations::render_rust(&storage_ops)?,
        ),
        // Storage v2
        Output::borrowed(
            storage_v2::RUST_OUTPUT,
            storage_v2::render_rust(&storage_v2_doc)?,
        ),
        // API v4 SDK bootstrap clients
        Output::borrowed(
            api_v4::TYPESCRIPT_OUTPUT,
            api_v4::render_typescript_client(&api_v4_doc)?,
        ),
        Output::borrowed(
            api_v4::KOTLIN_OUTPUT,
            api_v4::render_kotlin_client(&api_v4_doc)?,
        ),
        Output::borrowed(
            api_v4::SWIFT_OUTPUT,
            api_v4::render_swift_client(&api_v4_doc)?,
        ),
        // Model routing v1/v2 TS + signed cloud model catalog bundle Rust/TS
        Output::borrowed(
            api_v1_model_routing::TYPESCRIPT_OUTPUT,
            api_v1_model_routing::render_typescript(&model_routing)?,
        ),
        Output::borrowed(
            model_catalog_bundle::RUST_OUTPUT,
            model_catalog_bundle::render_rust(&read(root, model_catalog_bundle::CONTRACT)?)?,
        ),
        Output::borrowed(
            model_catalog_bundle::TS_OUTPUT,
            model_catalog_bundle::render_typescript(&read(root, model_catalog_bundle::CONTRACT)?)?,
        ),
        // Unified multimodal media generation v1 Rust + TS
        Output::borrowed(
            media_generation::RUST_OUTPUT,
            media_generation::render_rust(&read(root, media_generation::CONTRACT)?)?,
        ),
        Output::borrowed(
            media_generation::TS_OUTPUT,
            media_generation::render_typescript(&read(root, media_generation::CONTRACT)?)?,
        ),
        // Unified execution specification v1 Rust
        Output::borrowed(
            execution_spec::RUST_OUTPUT,
            execution_spec::render_rust(&read(root, execution_spec::CONTRACT)?)?,
        ),
        // Unified supply resilience v1 Rust + TS
        Output::borrowed(
            supply_resilience::RUST_OUTPUT,
            supply_resilience::render_rust(&read(root, supply_resilience::CONTRACT)?)?,
        ),
        Output::borrowed(
            supply_resilience::TS_OUTPUT,
            supply_resilience::render_typescript(&read(root, supply_resilience::CONTRACT)?)?,
        ),
        // Conversation sync v3
        Output::borrowed(
            conversation_sync::RUST_NOTE_VOCABULARY_OUTPUT,
            conversation_sync::render_rust_note_vocabulary(&conv_sync)?,
        ),
        Output::borrowed(
            conversation_sync::RUST_CHANGE_PAGE_OUTPUT,
            conversation_sync::render_rust_change_page(&conv_sync)?,
        ),
        Output::borrowed(
            conversation_sync::TYPESCRIPT_OUTPUT,
            conversation_sync::render_typescript(&conv_sync)?,
        ),
        // Automation TS
        Output::borrowed(
            automation::TYPESCRIPT_OUTPUT,
            automation::render_typescript(
                &read(root, automation::CONTRACT)?,
                &read(root, automation::ACTIONS_CONTRACT)?,
                &read(root, automation::MANAGEMENT_CONTRACT)?,
            )?,
        ),
        // OAuth TS
        Output::borrowed(
            oauth::ACCOUNTS_TS_OUTPUT,
            oauth::render_accounts_ts(&read(root, oauth::ACCOUNTS_CONTRACT)?)?,
        ),
        Output::borrowed(
            oauth::USAGE_TS_OUTPUT,
            oauth::render_usage_ts(&read(root, oauth::USAGE_CONTRACT)?)?,
        ),
        // Project dispatch, continuity, coordination, router, and dispatch storage
        Output::borrowed(
            project_contracts::DISPATCH_TS_OUTPUT,
            project_contracts::render_dispatch_ts(&read(
                root,
                project_contracts::DISPATCH_CONTRACT,
            )?)?,
        ),
        Output::borrowed(
            project_contracts::CONTINUITY_TS_OUTPUT,
            project_contracts::render_continuity_ts(root)?,
        ),
        Output::borrowed(
            project_contracts::COORDINATION_TS_OUTPUT,
            project_contracts::render_coordination_ts(
                &read(root, project_contracts::COORDINATION_CONTRACT)?,
                &read(root, project_contracts::MESSAGES_CONTRACT)?,
            )?,
        ),
        Output::borrowed(
            project_contracts::ROUTER_TS_OUTPUT,
            project_contracts::render_router_ts(&read(root, project_contracts::ROUTER_CONTRACT)?)?,
        ),
        Output::borrowed(
            project_contracts::DISPATCH_STORAGE_RS_OUTPUT,
            project_contracts::render_dispatch_storage_rs(&dispatch_storage)?,
        ),
        Output::borrowed(
            project_contracts::DELIVERY_MANIFEST_TS_OUTPUT,
            project_contracts::render_delivery_manifest_ts(&read(
                root,
                project_contracts::DELIVERY_MANIFEST_CONTRACT,
            )?)?,
        ),
        Output::borrowed(
            project_contracts::DELIVERY_MANIFEST_RS_OUTPUT,
            project_contracts::render_delivery_manifest_rs(&read(
                root,
                project_contracts::DELIVERY_MANIFEST_CONTRACT,
            )?)?,
        ),
        // Domain schema TS & embedded JSON mirrors
        Output::borrowed(
            schema_ts::CHANNELS_TS_OUTPUT,
            schema_ts::render_channels_ts(&read(root, schema_ts::CHANNELS_CONTRACT)?)?,
        ),
        Output::borrowed(
            schema_ts::ARTIFACT_REVIEW_TS_OUTPUT,
            schema_ts::render_artifact_review_ts(&read(
                root,
                schema_ts::ARTIFACT_REVIEW_CONTRACT,
            )?)?,
        ),
        Output::borrowed(
            schema_ts::WORKING_FACTS_TS_OUTPUT,
            schema_ts::render_working_facts_ts(&read(root, schema_ts::WORKING_FACTS_CONTRACT)?)?,
        ),
        Output::borrowed(schema_ts::PAPER_BUILD_TS_OUTPUT, paper_ts),
        Output::borrowed(schema_ts::PAPER_BUILD_MCP_OUTPUT, paper_json),
        Output::borrowed(schema_ts::FILE_RECEIPTS_MCP_OUTPUT, file_receipts_json),
        // Storage & replay contracts
        Output::borrowed(
            storage_and_replay::MODEL_CONTEXT_RS_OUTPUT,
            storage_and_replay::render_model_context_projection(&read(
                root,
                storage_and_replay::MODEL_CONTEXT_CONTRACT,
            )?)?,
        ),
        Output::borrowed(
            storage_and_replay::DELIVERY_RS_OUTPUT,
            storage_and_replay::render_task_event_delivery(&read(
                root,
                storage_and_replay::DELIVERY_CONTRACT,
            )?)?,
        ),
        Output::borrowed(storage_and_replay::WORKER_CONTROL_RS_OUTPUT, worker_control),
        Output::borrowed(
            storage_and_replay::INSPECTOR_RS_OUTPUT,
            storage_and_replay::render_request_inspector_projection(&read(
                root,
                storage_and_replay::INSPECTOR_CONTRACT,
            )?)?,
        ),
        Output::borrowed(
            storage_and_replay::CHECKPOINT_TRANSPORT_RS_OUTPUT,
            checkpoint_rs,
        ),
        Output::borrowed(
            storage_and_replay::CHECKPOINT_SCHEMA_COPY_OUTPUT,
            checkpoint_schema_copy,
        ),
        // Tool surfaces & native ABIs
        Output::borrowed(
            policy_and_abi::TOOL_SURFACES_TS_OUTPUT,
            policy_and_abi::render_tool_result_surfaces(&read(
                root,
                policy_and_abi::TOOL_SURFACES_CONTRACT,
            )?)?,
        ),
        Output::borrowed(
            policy_and_abi::CHECKPOINT_STORAGE_ABI_RS_OUTPUT,
            checkpoint_storage_abi,
        ),
        Output::borrowed(
            policy_and_abi::BROWSER_COMMAND_TIMEOUTS_RS_OUTPUT,
            browser_timeouts_rs,
        ),
        Output::borrowed(
            policy_and_abi::BROWSER_COMMAND_TIMEOUTS_JS_OUTPUT,
            browser_timeouts_js,
        ),
    ];
    let rustfmt_paths = [
        api_v1::RUST_OUTPUT,
        events::RUST_OUTPUT,
        storage_v2::RUST_OUTPUT,
        conversation_sync::RUST_NOTE_VOCABULARY_OUTPUT,
        conversation_sync::RUST_CHANGE_PAGE_OUTPUT,
        project_contracts::DISPATCH_STORAGE_RS_OUTPUT,
        project_contracts::DELIVERY_MANIFEST_RS_OUTPUT,
        media_generation::RUST_OUTPUT,
        execution_spec::RUST_OUTPUT,
        supply_resilience::RUST_OUTPUT,
        model_catalog_bundle::RUST_OUTPUT,
        storage_and_replay::MODEL_CONTEXT_RS_OUTPUT,
        policy_and_abi::BROWSER_COMMAND_TIMEOUTS_RS_OUTPUT,
    ];
    let (fmt_res, ir_res, wire_res) = std::thread::scope(|scope| {
        let fmt_handle =
            scope.spawn(|| output::rustfmt_outputs(root, &mut outputs, &rustfmt_paths));
        let ir_handle = scope.spawn(|| tofudb_ir::render_all(&ir_loaded, root));
        let wire_handle = scope.spawn(|| {
            wire_fixtures::render_outputs(
                &read(root, wire_fixtures::EVENTS_CONTRACT)?,
                &read(root, wire_fixtures::SYNC_CONTRACT)?,
            )
        });
        (
            fmt_handle
                .join()
                .unwrap_or_else(|_| Err("rustfmt_outputs panicked".into())),
            ir_handle
                .join()
                .unwrap_or_else(|_| Err("tofudb_ir::render_all panicked".into())),
            wire_handle
                .join()
                .unwrap_or_else(|_| Err("wire_fixtures::render_outputs panicked".into())),
        )
    });
    fmt_res?;
    outputs.extend(ir_res?);
    outputs.extend(wire_res?);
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
            "contracts" | "retired-tests" | "package-map" | "docs-paths" | "architecture" => {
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
        Some("architecture") if check || git || write_baseline || write_guides_baseline => {
            Err("architecture takes no flags".into())
        }
        Some("architecture") => Ok(Command::Architecture),
        _ => Err("usage: tofu-xtask [--root DIR] <contracts|retired-tests|package-map|docs-paths|architecture|native-proof|server-test-authority|android-check-proot|build-musl>".into()),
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
    if args.first().is_some_and(|arg| arg == "android-check-proot") {
        return android_proot::run(&args[1..]);
    }
    if args.first().is_some_and(|arg| arg == "bench") {
        return bench::run(&args[1..], &resolve_root(explicit)?);
    }
    if args.first().is_some_and(|arg| arg == "test-parallel") {
        return test_parallel::run(&args[1..], &resolve_root(explicit)?);
    }
    if args.first().is_some_and(|arg| arg == "test-behavior") {
        return test_behavior::run(&args[1..], &resolve_root(explicit)?);
    }
    if args.first().is_some_and(|arg| arg == "ship") {
        return ship::run_ship(&args[1..], &resolve_root(explicit)?);
    }
    if args.first().is_some_and(|arg| arg == "verify-live") {
        return ship::run_verify_live(&args[1..], &resolve_root(explicit)?);
    }
    if args.first().is_some_and(|arg| arg == "catalog-bundle") {
        return model_catalog_bundle::run_cli(&args[1..], &resolve_root(explicit)?);
    }
    if args.first().is_some_and(|arg| arg == "build-musl") {
        return portable_musl::run(&args[1..], &resolve_root(explicit)?);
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
        Command::Architecture => return architecture::run(&root),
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

pub(crate) fn verify_contracts_check(root: &Path) -> Result<ExitCode, String> {
    let outputs = contract_outputs(root)?;
    let expected: HashSet<String> = outputs
        .iter()
        .filter(|output| output.path.starts_with("contracts/fixtures/"))
        .map(|output| output.path.to_string())
        .collect();
    let orphans = wire_fixtures::find_orphan_fixtures(root, &expected)?;
    let changed = output::publish(root, &outputs, true)?;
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
    Ok(ExitCode::FAILURE)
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
