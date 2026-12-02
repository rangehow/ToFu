//! tofu-xtask: the repository's contract generators (Rust rewrite Phase 7,
//! docs/RUST_REWRITE_EVIDENCE.md "Contracts as the single source of Rust types").
//!
//! `tofu-xtask contracts [--check] [--root DIR]` renders every artefact derived
//! from the machine-readable contracts and writes the changed ones atomically,
//! or with `--check` lists stale outputs and exits 1. It reads only the
//! contracts; the Python owners that still implement a contract (route
//! assembly, the event registry, the sidecar operation registry) are checked
//! against it by the matching `scripts/gen_*` checker, which renders nothing.
//! Focused subcommands render a single contract family so callers holding just
//! that contract can delegate rendering without reading unrelated contracts.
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
//! | `contracts/tofudb_ir_v1.json` | `lib/storage_authority_sql/generated_storage_receipts.py`, `packages/tofu-db/src/generated_paper_build.rs`, `packages/tofu-db/src/generated_tofudb_ir.rs`, `lib/storage/generated_tofudb_migration.py`, `packages/tofu-db/src/generated_conversation_search.rs`, `lib/storage/generated_worker_job_contract.py`, `lib/storage_authority_sql/native_worker_clock/generated_clock_contract.h`, `lib/billing/generated_billing_contract.py` |
//! | `contracts/tofusql_catalog_v1.json` | `packages/tofu-db/src/generated_tofusql_catalog.rs` |
//! | `contracts/automation_v1.schema.json` (+ actions, management) | `frontend/src/api/automation.generated.ts` |
//! | `contracts/oauth_accounts_v1.schema.json` | `frontend/src/api/oauth-accounts.generated.ts`, `lib/oauth/generated_accounts_http.py` |
//! | `contracts/oauth_usage_v1.schema.json` | `frontend/src/api/oauth-usage.generated.ts` |
//! | `contracts/project_dispatch_v1.schema.json` | `frontend/src/api/project-dispatch.generated.ts` |
//! | `contracts/project_scope_change_v1.schema.json` (+ responsibility, shared_files) | `frontend/src/api/project-continuity.generated.ts` |
//! | `contracts/project_dispatch_storage_v2.json` | `lib/storage/generated_project_dispatch_contract.py`, `packages/tofu-db/src/generated_project_dispatch_storage.rs` |
//! | `contracts/channels_v1.schema.json` | `frontend/src/api/channels.generated.ts` |
//! | `contracts/artifact_review_v1.schema.json` | `frontend/src/api/artifact-review.generated.ts` |
//! | `contracts/working_facts_v1.schema.json` | `frontend/src/api/working-facts.generated.ts` |
//! | `contracts/paper_build_v1.schema.json` (+ file_receipts) | `frontend/src/api/paper-build.generated.ts`, `packages/tofu-overleaf-mcp/tofu_overleaf_mcp/paper_build.generated.json`, `packages/tofu-overleaf-mcp/tofu_overleaf_mcp/file_receipts.generated.json` |
//! | `contracts/model_context_v1.schema.json` | `lib/storage/generated_model_context_projection.py`, `packages/tofu-db/src/generated_model_context_projection.rs` |
//! | `contracts/task_event_delivery_v1.json` | `lib/storage_contracts/generated_task_event_delivery_profile.py`, `lib/storage_contracts/generated_task_event_delivery_contract.py`, `lib/storage/generated_task_event_delivery_profile.py`, `lib/storage/generated_task_event_delivery_contract.py`, `lib/agent_core/generated_task_event_delivery_profile.py`, `lib/agent_core/generated_task_event_delivery_contract.py`, `packages/tofu-db/src/generated_task_event_delivery.rs` |
//! | `contracts/worker_control_v1.json` (+ conversation_control) | `lib/storage/generated_worker_control.py`, `packages/tofu-db/src/generated_worker_control.rs`, `tofu_db/generated_commit_watch.py`, `contracts/native_commit_watch_abi_v1.h` |
//! | `contracts/request_inspector_projection_v1.json` | `lib/task_replay/generated_request_inspector_projection.py`, `packages/tofu-db/src/generated_request_inspector_projection.rs` |
//! | `contracts/native_checkpoint_control_v1.schema.json` (+ IR, goal claim, cost, handoff) | `tofu_db/generated_checkpoint_control.py`, `packages/tofu-db/src/generated_checkpoint_transport.rs`, `packages/tofu-db/contracts/native_checkpoint_control_v1.schema.json` |
//! | `contracts/resource_policy_v1.json` | `bootstrap_pkg/resource_policy_generated.py` |
//! | `contracts/tool_result_surfaces_v1.json` | `lib/tools/result_surfaces_generated.py`, `frontend/src/conversation/presentation/tool-result-surfaces.generated.ts` |
//! | `contracts/command_control_v1.json` | `lib/tasks_pkg/generated_command_control.py` |
//! | `contracts/native_token_count_abi_v1.json` | `packages/tofu-runtime/src/generated_token_count_abi.rs`, `lib/agent_core/native_token_count_contract.py` |
//! | `contracts/tool_result_query_v1.json` | `lib/tool_results/tool_result_query_generated.py` |
//! | `contracts/native_flow_abi_v1.json` | `packages/tofu-runtime/src/generated_flow_abi.rs`, `lib/orchestration/native_flow_contract.py` |
//! | `contracts/execution_account_frontier_v1.schema.json` | `lib/agent_core/account_frontier_contract.py` |
//! | `contracts/research_progress_v1.schema.json` | `frontend/src/api/research-progress.generated.ts` |
//! | `contracts/native_checkpoint_storage_abi_v1.json` | `contracts/native_checkpoint_storage_abi_v1.h`, `packages/tofu-runtime/src/generated_checkpoint_storage_abi.rs`, `lib/native_binary/generated_checkpoint_storage_contract.py`, `lib/storage_authority_sql/generated_checkpoint_storage_contract.py` |
//! | `contracts/native_html_projection_abi_v1.json` | `packages/tofu-runtime/src/generated_html_projection_abi.rs`, `lib/agent_core/native_html_projection_contract.py` |
//! | `contracts/native_agent_stdio_v1.schema.json` | `packages/tofu-runtime/src/generated_usage_aggregate.rs` |
//! | `contracts/events_v1.json` + `contracts/conversation_sync_v3.yaml` | `contracts/fixtures/{events,push,sync_v3}/*.json` (87 golden wire fixtures) |
//! | `tofu_workers/executor.py` | `packages/tofu-search/tofu_search/_worker_executor.py`, `plugins/tofu-trading/tofu_trading/_worker_executor.py` |
//! | `tofu_workers/resources.py` (+ process_group, pdf_validation_limits, url_blocklist) | `packages/tofu-search/tofu_search/generated_{resources,process_groups,process_lifetime,url_blocklist}.py` |
//! | `lib/orchestration/loop_policy.py` (+ loop_runtime, _stuck, _handoff, _config) | `packages/tofu-runtime/src/generated_loop_policy.rs` |
//! | `lib/agent_verdict/_handoff.py` | `frontend/src/conversation/presentation/agent-machine-tokens.generated.ts`, `packages/tofu-db/src/turn/agent_machine_tokens.generated.rs` |
//! | `lib/agent_core/execution_session.py` (+ native stdio/checkpoint/artifact contracts) | `packages/tofu-runtime/src/execution_contract.rs`, `lib/agent_core/native_content_contract.py` |
//! | `lib/orchestration/wire_formats.py` | `frontend/src/features/orchestration/wire-formats.generated.ts` |

mod api_v1;
mod api_v1_model_routing;
mod api_v4;
mod automation;
mod conversation_sync;
mod events;
mod execution_and_tokens;
mod json;
mod json_schema_ts;
mod names;
mod oauth;
mod orchestration_and_docs;
mod output;
mod packaged_runtime;
mod policy_and_abi;
mod project_contracts;
mod py_literal;
mod python;
mod schema_ts;
mod sha256;
mod storage_and_replay;
mod storage_operations;
mod storage_v2;
mod tofudb_ir;
mod tofusql_catalog;
mod wire_fixtures;

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Map, Value};

use output::Output;

const USAGE: &str =
    "usage: tofu-xtask contracts|check|generate|<subcommand> [--check] [--root DIR]";

#[derive(Default)]
struct ModelRoutingOptions {
    inference_defaults_source: Option<String>,
    python_output: Option<String>,
    typescript_output: Option<String>,
    inference_defaults_output: Option<String>,
    print_inference_defaults: bool,
    print_contract: bool,
}

#[derive(Default)]
struct ConversationSyncOptions {
    print_typescript: bool,
    print_contract: bool,
    document_stdin: bool,
}

#[derive(Default)]
struct TofudbIrOptions {
    bundle_stdin: bool,
    emit_json: bool,
}

#[derive(Default)]
struct EmitOptions {
    document_stdin: bool,
    input_stdin: bool,
    emit_stdout: bool,
    emit_json: bool,
    print_contract: bool,
    source: Option<String>,
    source_dir: Option<PathBuf>,
    sample_schema: Option<String>,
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

fn tofusql_catalog_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let doc = tofusql_catalog::load(
        &read(root, tofusql_catalog::CONTRACT)?,
        &read(root, tofusql_catalog::IR_CONTRACT)?,
    )?;
    Ok(vec![Output::borrowed(
        tofusql_catalog::RUST_OUTPUT,
        tofusql_catalog::render_rust(&doc)?,
    )])
}

fn automation_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![Output::borrowed(
        automation::TYPESCRIPT_OUTPUT,
        automation::render_typescript(
            &read(root, automation::CONTRACT)?,
            &read(root, automation::ACTIONS_CONTRACT)?,
            &read(root, automation::MANAGEMENT_CONTRACT)?,
        )?,
    )])
}

fn oauth_accounts_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let src = read(root, oauth::ACCOUNTS_CONTRACT)?;
    Ok(vec![
        Output::borrowed(oauth::ACCOUNTS_TS_OUTPUT, oauth::render_accounts_ts(&src)?),
        Output::borrowed(oauth::ACCOUNTS_PY_OUTPUT, oauth::render_accounts_py(&src)?),
    ])
}

fn oauth_usage_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let src = read(root, oauth::USAGE_CONTRACT)?;
    Ok(vec![Output::borrowed(
        oauth::USAGE_TS_OUTPUT,
        oauth::render_usage_ts(&src)?,
    )])
}

fn project_dispatch_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let src = read(root, project_contracts::DISPATCH_CONTRACT)?;
    Ok(vec![Output::borrowed(
        project_contracts::DISPATCH_TS_OUTPUT,
        project_contracts::render_dispatch_ts(&src)?,
    )])
}

fn project_continuity_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![Output::borrowed(
        project_contracts::CONTINUITY_TS_OUTPUT,
        project_contracts::render_continuity_ts(root)?,
    )])
}

fn project_dispatch_storage_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let spec = project_contracts::load_dispatch_storage(&read(
        root,
        project_contracts::DISPATCH_STORAGE_CONTRACT,
    )?)?;
    Ok(vec![
        Output::borrowed(
            project_contracts::DISPATCH_STORAGE_PY_OUTPUT,
            project_contracts::render_dispatch_storage_py(&spec),
        ),
        Output::borrowed(
            project_contracts::DISPATCH_STORAGE_RS_OUTPUT,
            output::rustfmt(
                root,
                project_contracts::DISPATCH_STORAGE_RS_OUTPUT,
                project_contracts::render_dispatch_storage_rs(&spec)?,
            )?,
        ),
    ])
}

fn channels_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![Output::borrowed(
        schema_ts::CHANNELS_TS_OUTPUT,
        schema_ts::render_channels_ts(&read(root, schema_ts::CHANNELS_CONTRACT)?)?,
    )])
}

fn artifact_review_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![Output::borrowed(
        schema_ts::ARTIFACT_REVIEW_TS_OUTPUT,
        schema_ts::render_artifact_review_ts(&read(root, schema_ts::ARTIFACT_REVIEW_CONTRACT)?)?,
    )])
}

fn working_facts_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![Output::borrowed(
        schema_ts::WORKING_FACTS_TS_OUTPUT,
        schema_ts::render_working_facts_ts(&read(root, schema_ts::WORKING_FACTS_CONTRACT)?)?,
    )])
}

fn paper_build_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let (ts, mcp_paper, mcp_receipts) = schema_ts::render_paper_build(
        &read(root, schema_ts::PAPER_BUILD_CONTRACT)?,
        &read(root, schema_ts::FILE_RECEIPTS_CONTRACT)?,
    )?;
    Ok(vec![
        Output::borrowed(schema_ts::PAPER_BUILD_TS_OUTPUT, ts),
        Output::borrowed(schema_ts::PAPER_BUILD_MCP_OUTPUT, mcp_paper),
        Output::borrowed(schema_ts::FILE_RECEIPTS_MCP_OUTPUT, mcp_receipts),
    ])
}

fn model_context_projection_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let (py, rs_raw) = storage_and_replay::render_model_context_projection(&read(
        root,
        storage_and_replay::MODEL_CONTEXT_CONTRACT,
    )?)?;
    Ok(vec![
        Output::borrowed(storage_and_replay::MODEL_CONTEXT_PY_OUTPUT, py),
        Output::borrowed(
            storage_and_replay::MODEL_CONTEXT_RS_OUTPUT,
            output::rustfmt(root, storage_and_replay::MODEL_CONTEXT_RS_OUTPUT, rs_raw)?,
        ),
    ])
}

fn task_event_delivery_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let del = storage_and_replay::render_task_event_delivery(&read(
        root,
        storage_and_replay::DELIVERY_CONTRACT,
    )?)?;
    Ok(vec![
        Output::borrowed(
            storage_and_replay::DELIVERY_NEUTRAL_PROFILE_OUTPUT,
            del.neutral_profile,
        ),
        Output::borrowed(
            storage_and_replay::DELIVERY_NEUTRAL_CONTRACT_OUTPUT,
            del.neutral_contract,
        ),
        Output::borrowed(
            storage_and_replay::DELIVERY_STORAGE_PROFILE_OUTPUT,
            del.storage_profile,
        ),
        Output::borrowed(
            storage_and_replay::DELIVERY_STORAGE_CONTRACT_OUTPUT,
            del.storage_contract,
        ),
        Output::borrowed(
            storage_and_replay::DELIVERY_CORE_PROFILE_OUTPUT,
            del.core_profile,
        ),
        Output::borrowed(
            storage_and_replay::DELIVERY_CORE_CONTRACT_OUTPUT,
            del.core_contract,
        ),
        Output::borrowed(storage_and_replay::DELIVERY_RS_OUTPUT, del.rust),
    ])
}

fn worker_control_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let wc = storage_and_replay::render_worker_control(
        &read(root, storage_and_replay::WORKER_CONTROL_CONTRACT)?,
        &read(root, storage_and_replay::CONVERSATION_CONTROL_CONTRACT)?,
    )?;
    Ok(vec![
        Output::borrowed(storage_and_replay::WORKER_CONTROL_PY_OUTPUT, wc.python),
        Output::borrowed(storage_and_replay::WORKER_CONTROL_RS_OUTPUT, wc.rust),
        Output::borrowed(storage_and_replay::COMMIT_WATCH_PY_OUTPUT, wc.abi_python),
        Output::borrowed(storage_and_replay::COMMIT_WATCH_H_OUTPUT, wc.abi_header),
    ])
}

fn request_inspector_projection_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let (py, rs) = storage_and_replay::render_request_inspector_projection(&read(
        root,
        storage_and_replay::INSPECTOR_CONTRACT,
    )?)?;
    Ok(vec![
        Output::borrowed(storage_and_replay::INSPECTOR_PY_OUTPUT, py),
        Output::borrowed(storage_and_replay::INSPECTOR_RS_OUTPUT, rs),
    ])
}

fn native_checkpoint_control_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let (py, rs, schema_copy) = storage_and_replay::render_native_checkpoint_control(
        &read(root, storage_and_replay::CHECKPOINT_CONTROL_CONTRACT)?,
        &read(root, storage_and_replay::CHECKPOINT_IR_CONTRACT)?,
        &read(root, storage_and_replay::CHECKPOINT_GOAL_CLAIM_CONTRACT)?,
        &read(root, storage_and_replay::CHECKPOINT_COST_CONTRACT)?,
        &read(root, storage_and_replay::CHECKPOINT_HANDOFF_CONTRACT)?,
    )?;
    Ok(vec![
        Output::borrowed(storage_and_replay::CHECKPOINT_CONTROL_PY_OUTPUT, py),
        Output::borrowed(storage_and_replay::CHECKPOINT_TRANSPORT_RS_OUTPUT, rs),
        Output::borrowed(
            storage_and_replay::CHECKPOINT_SCHEMA_COPY_OUTPUT,
            schema_copy,
        ),
    ])
}

fn resource_policy_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![Output::borrowed(
        policy_and_abi::RESOURCE_POLICY_PY_OUTPUT,
        policy_and_abi::render_resource_policy(&read(
            root,
            policy_and_abi::RESOURCE_POLICY_CONTRACT,
        )?)?,
    )])
}

fn tool_result_surfaces_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let (py, ts) = policy_and_abi::render_tool_result_surfaces(&read(
        root,
        policy_and_abi::TOOL_SURFACES_CONTRACT,
    )?)?;
    Ok(vec![
        Output::borrowed(policy_and_abi::TOOL_SURFACES_PY_OUTPUT, py),
        Output::borrowed(policy_and_abi::TOOL_SURFACES_TS_OUTPUT, ts),
    ])
}

fn command_control_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![Output::borrowed(
        policy_and_abi::COMMAND_CONTROL_PY_OUTPUT,
        policy_and_abi::render_command_control(&read(
            root,
            policy_and_abi::COMMAND_CONTROL_CONTRACT,
        )?)?,
    )])
}

fn native_token_count_abi_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let (rs, py) = policy_and_abi::render_native_token_count_abi(&read(
        root,
        policy_and_abi::TOKEN_COUNT_ABI_CONTRACT,
    )?)?;
    Ok(vec![
        Output::borrowed(policy_and_abi::TOKEN_COUNT_ABI_RS_OUTPUT, rs),
        Output::borrowed(policy_and_abi::TOKEN_COUNT_ABI_PY_OUTPUT, py),
    ])
}

fn tool_result_query_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![Output::borrowed(
        policy_and_abi::TOOL_QUERY_PY_OUTPUT,
        policy_and_abi::render_tool_result_query(&read(
            root,
            policy_and_abi::TOOL_QUERY_CONTRACT,
        )?)?,
    )])
}

fn native_flow_abi_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let (rs_raw, py) =
        policy_and_abi::render_native_flow_abi(&read(root, policy_and_abi::FLOW_ABI_CONTRACT)?)?;
    Ok(vec![
        Output::borrowed(
            policy_and_abi::FLOW_ABI_RS_OUTPUT,
            output::rustfmt(root, policy_and_abi::FLOW_ABI_RS_OUTPUT, rs_raw)?,
        ),
        Output::borrowed(policy_and_abi::FLOW_ABI_PY_OUTPUT, py),
    ])
}

fn execution_account_frontier_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![Output::borrowed(
        policy_and_abi::ACCOUNT_FRONTIER_PY_OUTPUT,
        policy_and_abi::render_execution_account_frontier(&read(
            root,
            policy_and_abi::ACCOUNT_FRONTIER_CONTRACT,
        )?)?,
    )])
}

fn research_progress_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![Output::borrowed(
        schema_ts::RESEARCH_PROGRESS_TS_OUTPUT,
        schema_ts::render_research_progress_ts(&read(
            root,
            schema_ts::RESEARCH_PROGRESS_CONTRACT,
        )?)?,
    )])
}

fn native_checkpoint_storage_abi_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let ckpt = policy_and_abi::render_native_checkpoint_storage_abi(&read(
        root,
        policy_and_abi::CHECKPOINT_STORAGE_ABI_CONTRACT,
    )?)?;
    Ok(vec![
        Output::borrowed(policy_and_abi::CHECKPOINT_STORAGE_ABI_H_OUTPUT, ckpt.header),
        Output::borrowed(policy_and_abi::CHECKPOINT_STORAGE_ABI_RS_OUTPUT, ckpt.rust),
        Output::borrowed(
            policy_and_abi::CHECKPOINT_STORAGE_ABI_PY_OUTPUT,
            ckpt.python,
        ),
        Output::borrowed(
            policy_and_abi::CHECKPOINT_STORAGE_ABI_COMPAT_PY_OUTPUT,
            ckpt.compat_python,
        ),
    ])
}

fn native_html_projection_abi_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let (rs, py) = policy_and_abi::render_native_html_projection_abi(&read(
        root,
        policy_and_abi::HTML_PROJECTION_ABI_CONTRACT,
    )?)?;
    Ok(vec![
        Output::borrowed(policy_and_abi::HTML_PROJECTION_ABI_RS_OUTPUT, rs),
        Output::borrowed(policy_and_abi::HTML_PROJECTION_ABI_PY_OUTPUT, py),
    ])
}

fn native_usage_aggregate_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let rs_raw = policy_and_abi::render_native_usage_aggregate(&read(
        root,
        policy_and_abi::USAGE_AGGREGATE_CONTRACT,
    )?)?;
    Ok(vec![Output::borrowed(
        policy_and_abi::USAGE_AGGREGATE_RS_OUTPUT,
        output::rustfmt(root, policy_and_abi::USAGE_AGGREGATE_RS_OUTPUT, rs_raw)?,
    )])
}

fn wire_fixtures_outputs(root: &Path) -> Result<Vec<Output>, String> {
    wire_fixtures::render_outputs(
        &read(root, wire_fixtures::EVENTS_CONTRACT)?,
        &read(root, wire_fixtures::SYNC_CONTRACT)?,
    )
}

fn packaged_demand_workers_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let bytes = fs::read(root.join(packaged_runtime::WORKER_EXECUTOR_SOURCE))
        .map_err(|e| format!("{}: {e}", packaged_runtime::WORKER_EXECUTOR_SOURCE))?;
    packaged_runtime::render_packaged_demand_workers(&bytes)
}

fn packaged_search_runtime_outputs(root: &Path) -> Result<Vec<Output>, String> {
    packaged_runtime::render_packaged_search_runtime(root)
}

fn native_loop_policy_outputs(root: &Path) -> Result<Vec<Output>, String> {
    Ok(vec![packaged_runtime::render_native_loop_policy(root)?])
}

fn agent_machine_tokens_outputs(root: &Path) -> Result<Vec<Output>, String> {
    execution_and_tokens::render_agent_machine_tokens_outputs(root)
}

fn rust_execution_contract_outputs(root: &Path) -> Result<Vec<Output>, String> {
    execution_and_tokens::render_rust_execution_contract_outputs(root)
}

fn orchestration_wire_formats_outputs(root: &Path) -> Result<Vec<Output>, String> {
    orchestration_and_docs::render_orchestration_wire_formats_outputs(root)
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
    outputs.extend(tofusql_catalog_outputs(root)?);
    outputs.extend(automation_outputs(root)?);
    outputs.extend(oauth_accounts_outputs(root)?);
    outputs.extend(oauth_usage_outputs(root)?);
    outputs.extend(project_dispatch_outputs(root)?);
    outputs.extend(project_continuity_outputs(root)?);
    outputs.extend(project_dispatch_storage_outputs(root)?);
    outputs.extend(channels_outputs(root)?);
    outputs.extend(artifact_review_outputs(root)?);
    outputs.extend(working_facts_outputs(root)?);
    outputs.extend(paper_build_outputs(root)?);
    outputs.extend(model_context_projection_outputs(root)?);
    outputs.extend(task_event_delivery_outputs(root)?);
    outputs.extend(worker_control_outputs(root)?);
    outputs.extend(request_inspector_projection_outputs(root)?);
    outputs.extend(native_checkpoint_control_outputs(root)?);
    outputs.extend(resource_policy_outputs(root)?);
    outputs.extend(tool_result_surfaces_outputs(root)?);
    outputs.extend(command_control_outputs(root)?);
    outputs.extend(native_token_count_abi_outputs(root)?);
    outputs.extend(tool_result_query_outputs(root)?);
    outputs.extend(native_flow_abi_outputs(root)?);
    outputs.extend(execution_account_frontier_outputs(root)?);
    outputs.extend(research_progress_outputs(root)?);
    outputs.extend(native_checkpoint_storage_abi_outputs(root)?);
    outputs.extend(native_html_projection_abi_outputs(root)?);
    outputs.extend(native_usage_aggregate_outputs(root)?);
    outputs.extend(wire_fixtures_outputs(root)?);
    outputs.extend(packaged_demand_workers_outputs(root)?);
    outputs.extend(packaged_search_runtime_outputs(root)?);
    outputs.extend(native_loop_policy_outputs(root)?);
    outputs.extend(agent_machine_tokens_outputs(root)?);
    outputs.extend(rust_execution_contract_outputs(root)?);
    outputs.extend(orchestration_wire_formats_outputs(root)?);
    Ok(outputs)
}

fn emit_outputs_json(outputs: Vec<Output>) -> Result<(), String> {
    let mut map = Map::with_capacity(outputs.len());
    for item in outputs {
        map.insert(item.path.into_owned(), Value::String(item.text));
    }
    let encoded = serde_json::to_string(&Value::Object(map))
        .map_err(|error| format!("encode outputs JSON: {error}"))?;
    print!("{encoded}");
    Ok(())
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

fn is_valid_command(command: &str) -> bool {
    matches!(
        command,
        "contracts"
            | "check"
            | "generate"
            | "storage-v2"
            | "api-v4"
            | "api-v1-model-routing"
            | "conversation-sync"
            | "tofudb-ir"
            | "tofusql-catalog"
            | "automation"
            | "oauth-accounts"
            | "oauth-usage"
            | "project-dispatch"
            | "project-continuity"
            | "project-dispatch-storage"
            | "channels"
            | "artifact-review"
            | "working-facts"
            | "paper-build"
            | "model-context-projection"
            | "task-event-delivery"
            | "worker-control"
            | "request-inspector-projection"
            | "native-checkpoint-control"
            | "resource-policy"
            | "tool-result-surfaces"
            | "command-control"
            | "native-token-count-abi"
            | "tool-result-query"
            | "native-flow-abi"
            | "execution-account-frontier"
            | "research-progress"
            | "native-checkpoint-storage-abi"
            | "native-html-projection-abi"
            | "native-usage-aggregate"
            | "wire-fixtures"
            | "packaged-demand-workers"
            | "packaged-search-runtime"
            | "native-loop-policy"
            | "native-token-rank-tables"
            | "agent-machine-tokens"
            | "rust-execution-contract"
            | "orchestration-wire-formats"
            | "orchestration-http-contract"
            | "orchestration-authoring-metadata"
            | "concept-index"
    )
}

fn marker_for(command: &str) -> &'static str {
    match command {
        "storage-v2" => storage_v2::CONTRACT,
        "api-v4" => api_v4::CONTRACT,
        "api-v1-model-routing" => api_v1_model_routing::CONTRACT,
        "conversation-sync" => conversation_sync::CONTRACT,
        "tofudb-ir" => tofudb_ir::CONTRACT,
        "tofusql-catalog" => tofusql_catalog::CONTRACT,
        "automation" => automation::CONTRACT,
        "oauth-accounts" => oauth::ACCOUNTS_CONTRACT,
        "oauth-usage" => oauth::USAGE_CONTRACT,
        "project-dispatch" => project_contracts::DISPATCH_CONTRACT,
        "project-continuity" => "contracts/project_scope_change_v1.schema.json",
        "project-dispatch-storage" => project_contracts::DISPATCH_STORAGE_CONTRACT,
        "channels" => schema_ts::CHANNELS_CONTRACT,
        "artifact-review" => schema_ts::ARTIFACT_REVIEW_CONTRACT,
        "working-facts" => schema_ts::WORKING_FACTS_CONTRACT,
        "paper-build" => schema_ts::PAPER_BUILD_CONTRACT,
        "model-context-projection" => storage_and_replay::MODEL_CONTEXT_CONTRACT,
        "task-event-delivery" => storage_and_replay::DELIVERY_CONTRACT,
        "worker-control" => storage_and_replay::WORKER_CONTROL_CONTRACT,
        "request-inspector-projection" => storage_and_replay::INSPECTOR_CONTRACT,
        "native-checkpoint-control" => storage_and_replay::CHECKPOINT_CONTROL_CONTRACT,
        "resource-policy" => policy_and_abi::RESOURCE_POLICY_CONTRACT,
        "tool-result-surfaces" => policy_and_abi::TOOL_SURFACES_CONTRACT,
        "command-control" => policy_and_abi::COMMAND_CONTROL_CONTRACT,
        "native-token-count-abi" => policy_and_abi::TOKEN_COUNT_ABI_CONTRACT,
        "tool-result-query" => policy_and_abi::TOOL_QUERY_CONTRACT,
        "native-flow-abi" => policy_and_abi::FLOW_ABI_CONTRACT,
        "execution-account-frontier" => policy_and_abi::ACCOUNT_FRONTIER_CONTRACT,
        "research-progress" => schema_ts::RESEARCH_PROGRESS_CONTRACT,
        "native-checkpoint-storage-abi" => policy_and_abi::CHECKPOINT_STORAGE_ABI_CONTRACT,
        "native-html-projection-abi" => policy_and_abi::HTML_PROJECTION_ABI_CONTRACT,
        "native-usage-aggregate" => policy_and_abi::USAGE_AGGREGATE_CONTRACT,
        "wire-fixtures" => wire_fixtures::EVENTS_CONTRACT,
        "packaged-demand-workers" => packaged_runtime::WORKER_EXECUTOR_SOURCE,
        "packaged-search-runtime" => packaged_runtime::SEARCH_RUNTIME_OWNERS[0].0,
        "native-loop-policy" => packaged_runtime::LOOP_POLICY_SOURCES[0],
        "agent-machine-tokens" => execution_and_tokens::MACHINE_TOKENS_SOURCE,
        "rust-execution-contract" => execution_and_tokens::EXEC_SESSION_SOURCE,
        "orchestration-wire-formats" => orchestration_and_docs::WIRE_FORMATS_SOURCE,
        "concept-index" => orchestration_and_docs::CONCEPT_README,
        _ => api_v1::CONTRACT,
    }
}

fn run(arguments: &[String]) -> Result<ExitCode, String> {
    let mut check = false;
    let mut root = None;
    let mut model_routing = ModelRoutingOptions::default();
    let mut conv_sync = ConversationSyncOptions::default();
    let mut ir_opts = TofudbIrOptions::default();
    let mut emit_opts = EmitOptions::default();
    let mut rest = arguments.iter();
    let command = rest.next().map(String::as_str);
    let Some(raw_cmd) = command.filter(|c| is_valid_command(c)) else {
        return Err(USAGE.into());
    };
    let cmd = match raw_cmd {
        "check" => {
            check = true;
            "contracts"
        }
        "generate" => "contracts",
        other => other,
    };
    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "--check" => check = true,
            "--root" => root = Some(PathBuf::from(rest.next().ok_or(USAGE)?)),
            "--inference-defaults-source" if cmd == "api-v1-model-routing" => {
                model_routing.inference_defaults_source = Some(rest.next().ok_or(USAGE)?.clone());
            }
            "--python-output" if cmd == "api-v1-model-routing" => {
                model_routing.python_output = Some(rest.next().ok_or(USAGE)?.clone());
            }
            "--typescript-output" if cmd == "api-v1-model-routing" => {
                model_routing.typescript_output = Some(rest.next().ok_or(USAGE)?.clone());
            }
            "--inference-defaults-output" if cmd == "api-v1-model-routing" => {
                model_routing.inference_defaults_output = Some(rest.next().ok_or(USAGE)?.clone());
            }
            "--print-inference-defaults" if cmd == "api-v1-model-routing" => {
                model_routing.print_inference_defaults = true;
            }
            "--print-contract" if cmd == "api-v1-model-routing" => {
                model_routing.print_contract = true;
            }
            "--print-typescript" if cmd == "conversation-sync" => {
                conv_sync.print_typescript = true;
            }
            "--print-contract" if cmd == "conversation-sync" => {
                conv_sync.print_contract = true;
            }
            "--document-stdin" if cmd == "conversation-sync" => {
                conv_sync.document_stdin = true;
            }
            "--source" if cmd == "api-v4" => {
                emit_opts.source = Some(rest.next().ok_or(USAGE)?.clone());
            }
            "--print-contract" if cmd == "api-v4" => {
                emit_opts.print_contract = true;
            }
            "--document-stdin" if matches!(cmd, "tofusql-catalog" | "resource-policy") => {
                emit_opts.document_stdin = true;
            }
            "--input-stdin"
                if matches!(
                    cmd,
                    "orchestration-http-contract" | "orchestration-authoring-metadata"
                ) =>
            {
                emit_opts.input_stdin = true;
            }
            "--emit-stdout"
                if matches!(
                    cmd,
                    "tofusql-catalog"
                        | "resource-policy"
                        | "orchestration-wire-formats"
                        | "orchestration-http-contract"
                        | "orchestration-authoring-metadata"
                ) =>
            {
                emit_opts.emit_stdout = true;
            }
            "--source-dir" if cmd == "native-token-rank-tables" => {
                emit_opts.source_dir = Some(PathBuf::from(rest.next().ok_or(USAGE)?));
            }
            "--sample-schema" if cmd == "wire-fixtures" => {
                emit_opts.sample_schema = Some(rest.next().ok_or(USAGE)?.clone());
            }
            "--json" if cmd == "concept-index" => {
                emit_opts.emit_json = true;
            }
            "--bundle-stdin" if cmd == "tofudb-ir" => {
                ir_opts.bundle_stdin = true;
            }
            "--emit-json" if cmd == "tofudb-ir" => {
                ir_opts.emit_json = true;
            }
            "--emit-json"
                if matches!(
                    cmd,
                    "task-event-delivery"
                        | "native-checkpoint-storage-abi"
                        | "native-html-projection-abi"
                        | "native-usage-aggregate"
                        | "wire-fixtures"
                        | "agent-machine-tokens"
                ) =>
            {
                emit_opts.emit_json = true;
            }
            _ => return Err(USAGE.into()),
        }
    }
    let root = match root {
        Some(root) => root,
        None => repository_root(marker_for(cmd))?,
    };
    if cmd == "api-v4" && emit_opts.print_contract {
        let source_text = match &emit_opts.source {
            Some(path) => fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?,
            None => read(&root, api_v4::CONTRACT)?,
        };
        let doc = api_v4::load(&source_text)?;
        let encoded =
            serde_json::to_string(&doc).map_err(|e| format!("encode api-v4 contract JSON: {e}"))?;
        print!("{encoded}");
        return Ok(ExitCode::SUCCESS);
    }
    if cmd == "api-v1-model-routing" && model_routing.print_contract {
        let loaded = api_v1_model_routing::load(
            &read(&root, api_v1_model_routing::CONTRACT)?,
            &read(&root, api_v1_model_routing::ENTITY_SCHEMA)?,
            &read(&root, api_v1_model_routing::RECIPE_SCHEMA)?,
        )?;
        let encoded = serde_json::to_string(loaded.document())
            .map_err(|e| format!("encode model-routing contract JSON: {e}"))?;
        print!("{encoded}");
        return Ok(ExitCode::SUCCESS);
    }
    if cmd == "api-v1-model-routing" && model_routing.print_inference_defaults {
        let source = model_routing
            .inference_defaults_source
            .as_deref()
            .unwrap_or(api_v1_model_routing::INFERENCE_DEFAULTS_SOURCE);
        let rendered = api_v1_model_routing::render_inference_defaults(&read(&root, source)?)?;
        print!("{rendered}");
        return Ok(ExitCode::SUCCESS);
    }
    if cmd == "conversation-sync" && conv_sync.print_contract {
        let loaded = conversation_sync::load(
            &read(&root, conversation_sync::CONTRACT)?,
            &read(&root, conversation_sync::API_RELEASE_CONTRACT)?,
        )?;
        let encoded = serde_json::to_string(loaded.document())
            .map_err(|e| format!("encode conversation-sync contract JSON: {e}"))?;
        print!("{encoded}");
        return Ok(ExitCode::SUCCESS);
    }
    if cmd == "conversation-sync" && conv_sync.print_typescript {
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
    if cmd == "wire-fixtures" {
        if let Some(schema_name) = &emit_opts.sample_schema {
            let sampled = wire_fixtures::render_sample_schema(
                &read(&root, wire_fixtures::SYNC_CONTRACT)?,
                schema_name,
            )?;
            print!("{sampled}");
            return Ok(ExitCode::SUCCESS);
        }
        if emit_opts.emit_json {
            let map = wire_fixtures::render_relative_map(
                &read(&root, wire_fixtures::EVENTS_CONTRACT)?,
                &read(&root, wire_fixtures::SYNC_CONTRACT)?,
            )?;
            let mut obj = Map::with_capacity(map.len());
            for (k, v) in map {
                obj.insert(k, Value::String(v));
            }
            let encoded = serde_json::to_string(&Value::Object(obj))
                .map_err(|e| format!("encode wire-fixtures JSON: {e}"))?;
            print!("{encoded}");
            return Ok(ExitCode::SUCCESS);
        }
    }
    if cmd == "orchestration-wire-formats" && emit_opts.emit_stdout {
        let src = read(&root, orchestration_and_docs::WIRE_FORMATS_SOURCE)?;
        print!(
            "{}",
            orchestration_and_docs::render_orchestration_wire_formats(&src)?
        );
        return Ok(ExitCode::SUCCESS);
    }
    if cmd == "orchestration-http-contract" {
        if !emit_opts.input_stdin {
            return Err("orchestration-http-contract requires --input-stdin".into());
        }
        let rendered = orchestration_and_docs::render_orchestration_http_contract(&read_stdin()?)?;
        if emit_opts.emit_stdout {
            print!("{rendered}");
            return Ok(ExitCode::SUCCESS);
        }
        let outputs = vec![Output::borrowed(
            orchestration_and_docs::ORCH_HTTP_TS_OUTPUT,
            rendered,
        )];
        let changed = output::publish(&root, &outputs, check)?;
        if check {
            if changed.is_empty() {
                println!("contract outputs fresh: {} files", outputs.len());
                return Ok(ExitCode::SUCCESS);
            }
            for path in &changed {
                eprintln!("{path} is stale");
            }
            return Ok(ExitCode::FAILURE);
        }
        for path in &changed {
            println!("wrote {path}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    if cmd == "orchestration-authoring-metadata" {
        if !emit_opts.input_stdin {
            return Err("orchestration-authoring-metadata requires --input-stdin".into());
        }
        let rendered =
            orchestration_and_docs::render_orchestration_authoring_metadata(&read_stdin()?)?;
        if emit_opts.emit_stdout {
            print!("{rendered}");
            return Ok(ExitCode::SUCCESS);
        }
        let outputs = vec![Output::borrowed(
            orchestration_and_docs::ORCH_AUTHORING_JS_OUTPUT,
            rendered,
        )];
        let changed = output::publish(&root, &outputs, check)?;
        if check {
            if changed.is_empty() {
                println!("contract outputs fresh: {} files", outputs.len());
                return Ok(ExitCode::SUCCESS);
            }
            for path in &changed {
                eprintln!("{path} is stale");
            }
            return Ok(ExitCode::FAILURE);
        }
        for path in &changed {
            println!("wrote {path}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    if cmd == "concept-index" {
        let data = orchestration_and_docs::collect_concept_index(&root)?;
        if !data.failures.is_empty() {
            eprintln!("concept-index: unresolved navigation references:");
            for failure in &data.failures {
                eprintln!("  - {failure}");
            }
        }
        if emit_opts.emit_json {
            let encoded = serde_json::to_string_pretty(&data.concepts)
                .map_err(|e| format!("encode concept-index JSON: {e}"))?;
            println!("{encoded}");
            return Ok(ExitCode::SUCCESS);
        }
        let rendered = orchestration_and_docs::render_concept_index_markdown(&data.concepts);
        let outputs = vec![Output::borrowed(
            orchestration_and_docs::CONCEPT_INDEX_OUTPUT,
            rendered,
        )];
        let changed = output::publish(&root, &outputs, check)?;
        if check {
            if changed.is_empty() {
                println!("concept index fresh: {} concepts", data.concepts.len());
                return Ok(ExitCode::SUCCESS);
            }
            for path in &changed {
                eprintln!("{path} is stale");
            }
            return Ok(ExitCode::FAILURE);
        }
        println!(
            "Wrote {} ({} concepts)",
            root.join(orchestration_and_docs::CONCEPT_INDEX_OUTPUT)
                .display(),
            data.concepts.len()
        );
        return Ok(ExitCode::SUCCESS);
    }
    if cmd == "tofudb-ir" && ir_opts.emit_json {
        let loaded = if ir_opts.bundle_stdin {
            tofudb_ir::load_from_bundle_json(&read_stdin()?)?
        } else {
            tofudb_ir::load_from_dir(&root)?
        };
        let outputs = tofudb_ir::render_all(&loaded, &root)?;
        emit_outputs_json(outputs)?;
        return Ok(ExitCode::SUCCESS);
    }
    if cmd == "tofusql-catalog" && emit_opts.emit_stdout {
        let catalog_text = if emit_opts.document_stdin {
            read_stdin()?
        } else {
            read(&root, tofusql_catalog::CONTRACT)?
        };
        let ir_text = read(&root, tofusql_catalog::IR_CONTRACT)?;
        let doc = tofusql_catalog::load(&catalog_text, &ir_text)?;
        print!("{}", tofusql_catalog::render_rust(&doc)?);
        return Ok(ExitCode::SUCCESS);
    }
    if cmd == "resource-policy" && emit_opts.emit_stdout {
        let text = if emit_opts.document_stdin {
            read_stdin()?
        } else {
            read(&root, policy_and_abi::RESOURCE_POLICY_CONTRACT)?
        };
        print!("{}", policy_and_abi::render_resource_policy(&text)?);
        return Ok(ExitCode::SUCCESS);
    }
    if emit_opts.emit_json {
        let outputs = match cmd {
            "task-event-delivery" => task_event_delivery_outputs(&root)?,
            "native-checkpoint-storage-abi" => native_checkpoint_storage_abi_outputs(&root)?,
            "native-html-projection-abi" => native_html_projection_abi_outputs(&root)?,
            "native-usage-aggregate" => native_usage_aggregate_outputs(&root)?,
            "agent-machine-tokens" => agent_machine_tokens_outputs(&root)?,
            _ => return Err(USAGE.into()),
        };
        emit_outputs_json(outputs)?;
        return Ok(ExitCode::SUCCESS);
    }
    let outputs = match cmd {
        "storage-v2" => storage_v2_outputs(&root)?,
        "api-v4" => api_v4_outputs(&root)?,
        "api-v1-model-routing" => api_v1_model_routing_outputs(&root, &model_routing)?,
        "conversation-sync" => conversation_sync_outputs(&root)?,
        "tofudb-ir" => {
            if ir_opts.bundle_stdin {
                let loaded = tofudb_ir::load_from_bundle_json(&read_stdin()?)?;
                tofudb_ir::render_all(&loaded, &root)?
            } else {
                tofudb_ir_outputs(&root)?
            }
        }
        "tofusql-catalog" => tofusql_catalog_outputs(&root)?,
        "automation" => automation_outputs(&root)?,
        "oauth-accounts" => oauth_accounts_outputs(&root)?,
        "oauth-usage" => oauth_usage_outputs(&root)?,
        "project-dispatch" => project_dispatch_outputs(&root)?,
        "project-continuity" => project_continuity_outputs(&root)?,
        "project-dispatch-storage" => project_dispatch_storage_outputs(&root)?,
        "channels" => channels_outputs(&root)?,
        "artifact-review" => artifact_review_outputs(&root)?,
        "working-facts" => working_facts_outputs(&root)?,
        "paper-build" => paper_build_outputs(&root)?,
        "model-context-projection" => model_context_projection_outputs(&root)?,
        "task-event-delivery" => task_event_delivery_outputs(&root)?,
        "worker-control" => worker_control_outputs(&root)?,
        "request-inspector-projection" => request_inspector_projection_outputs(&root)?,
        "native-checkpoint-control" => native_checkpoint_control_outputs(&root)?,
        "resource-policy" => resource_policy_outputs(&root)?,
        "tool-result-surfaces" => tool_result_surfaces_outputs(&root)?,
        "command-control" => command_control_outputs(&root)?,
        "native-token-count-abi" => native_token_count_abi_outputs(&root)?,
        "tool-result-query" => tool_result_query_outputs(&root)?,
        "native-flow-abi" => native_flow_abi_outputs(&root)?,
        "execution-account-frontier" => execution_account_frontier_outputs(&root)?,
        "research-progress" => research_progress_outputs(&root)?,
        "native-checkpoint-storage-abi" => native_checkpoint_storage_abi_outputs(&root)?,
        "native-html-projection-abi" => native_html_projection_abi_outputs(&root)?,
        "native-usage-aggregate" => native_usage_aggregate_outputs(&root)?,
        "wire-fixtures" => wire_fixtures_outputs(&root)?,
        "packaged-demand-workers" => packaged_demand_workers_outputs(&root)?,
        "packaged-search-runtime" => packaged_search_runtime_outputs(&root)?,
        "native-loop-policy" => native_loop_policy_outputs(&root)?,
        "native-token-rank-tables" => {
            let source_dir = emit_opts
                .source_dir
                .as_deref()
                .ok_or("native-token-rank-tables requires --source-dir DIR")?;
            packaged_runtime::render_native_token_rank_tables(source_dir)?
        }
        "agent-machine-tokens" => agent_machine_tokens_outputs(&root)?,
        "rust-execution-contract" => rust_execution_contract_outputs(&root)?,
        "orchestration-wire-formats" => orchestration_wire_formats_outputs(&root)?,
        _ => contract_outputs(&root)?,
    };
    let orphans = if matches!(cmd, "wire-fixtures" | "contracts") {
        let expected: HashSet<String> = outputs
            .iter()
            .filter(|o| o.path.starts_with("contracts/fixtures/"))
            .map(|o| o.path.to_string())
            .collect();
        wire_fixtures::find_orphan_fixtures(&root, &expected)?
    } else {
        Vec::new()
    };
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

    fn assert_write_check_and_drift(subcommand: &str, contracts: &[&str], mutated_output: &str) {
        let root = repo_root();
        let scratch = temp_dir(subcommand);
        for contract in contracts {
            copy_file(&root, &scratch, contract);
        }

        let args = |extra: &[&str]| -> Vec<String> {
            let mut list = vec![
                subcommand.to_string(),
                "--root".to_string(),
                scratch.to_string_lossy().into_owned(),
            ];
            list.extend(extra.iter().map(|s| (*s).to_string()));
            list
        };

        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::FAILURE);
        assert_eq!(run(&args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::SUCCESS);

        let mutated = scratch.join(mutated_output);
        fs::write(&mutated, "// drifted\n").expect("mutate output");
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::FAILURE);

        assert_eq!(run(&args(&[])).unwrap(), ExitCode::SUCCESS);
        assert_eq!(run(&args(&["--check"])).unwrap(), ExitCode::SUCCESS);

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn api_v4_write_check_and_drift_detection() {
        assert_write_check_and_drift("api-v4", &[api_v4::CONTRACT], api_v4::TYPESCRIPT_OUTPUT);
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
        assert_write_check_and_drift(
            "conversation-sync",
            &[
                conversation_sync::CONTRACT,
                conversation_sync::API_RELEASE_CONTRACT,
                "packages/tofu-db/Cargo.toml",
            ],
            conversation_sync::RUST_NOTE_VOCABULARY_OUTPUT,
        );
    }

    #[test]
    fn tofudb_ir_write_check_and_drift_detection() {
        assert_write_check_and_drift(
            "tofudb-ir",
            &[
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
            ],
            tofudb_ir::IR_OUTPUT,
        );
    }

    #[test]
    fn batch3_subcommands_write_check_and_drift_detection() {
        assert_write_check_and_drift(
            "tofusql-catalog",
            &[tofusql_catalog::CONTRACT, tofusql_catalog::IR_CONTRACT],
            tofusql_catalog::RUST_OUTPUT,
        );
        assert_write_check_and_drift(
            "automation",
            &[
                automation::CONTRACT,
                automation::ACTIONS_CONTRACT,
                automation::MANAGEMENT_CONTRACT,
            ],
            automation::TYPESCRIPT_OUTPUT,
        );
        assert_write_check_and_drift(
            "oauth-accounts",
            &[oauth::ACCOUNTS_CONTRACT],
            oauth::ACCOUNTS_PY_OUTPUT,
        );
        assert_write_check_and_drift(
            "oauth-usage",
            &[oauth::USAGE_CONTRACT],
            oauth::USAGE_TS_OUTPUT,
        );
        assert_write_check_and_drift(
            "project-dispatch",
            &[project_contracts::DISPATCH_CONTRACT],
            project_contracts::DISPATCH_TS_OUTPUT,
        );
        assert_write_check_and_drift(
            "project-continuity",
            &[
                "contracts/project_scope_change_v1.schema.json",
                "contracts/project_responsibility_v1.schema.json",
                "contracts/project_shared_files_v1.schema.json",
                "contracts/project_dispatch_v1.schema.json",
                "contracts/automation_v1.schema.json",
            ],
            project_contracts::CONTINUITY_TS_OUTPUT,
        );
        assert_write_check_and_drift(
            "project-dispatch-storage",
            &[
                project_contracts::DISPATCH_STORAGE_CONTRACT,
                "packages/tofu-db/Cargo.toml",
            ],
            project_contracts::DISPATCH_STORAGE_RS_OUTPUT,
        );
        assert_write_check_and_drift(
            "channels",
            &[schema_ts::CHANNELS_CONTRACT],
            schema_ts::CHANNELS_TS_OUTPUT,
        );
        assert_write_check_and_drift(
            "artifact-review",
            &[schema_ts::ARTIFACT_REVIEW_CONTRACT],
            schema_ts::ARTIFACT_REVIEW_TS_OUTPUT,
        );
        assert_write_check_and_drift(
            "working-facts",
            &[schema_ts::WORKING_FACTS_CONTRACT],
            schema_ts::WORKING_FACTS_TS_OUTPUT,
        );
        assert_write_check_and_drift(
            "paper-build",
            &[
                schema_ts::PAPER_BUILD_CONTRACT,
                schema_ts::FILE_RECEIPTS_CONTRACT,
            ],
            schema_ts::PAPER_BUILD_MCP_OUTPUT,
        );
        assert_write_check_and_drift(
            "model-context-projection",
            &[
                storage_and_replay::MODEL_CONTEXT_CONTRACT,
                "packages/tofu-db/Cargo.toml",
            ],
            storage_and_replay::MODEL_CONTEXT_RS_OUTPUT,
        );
        assert_write_check_and_drift(
            "task-event-delivery",
            &[storage_and_replay::DELIVERY_CONTRACT],
            storage_and_replay::DELIVERY_RS_OUTPUT,
        );
        assert_write_check_and_drift(
            "worker-control",
            &[
                storage_and_replay::WORKER_CONTROL_CONTRACT,
                storage_and_replay::CONVERSATION_CONTROL_CONTRACT,
            ],
            storage_and_replay::COMMIT_WATCH_H_OUTPUT,
        );
        assert_write_check_and_drift(
            "request-inspector-projection",
            &[storage_and_replay::INSPECTOR_CONTRACT],
            storage_and_replay::INSPECTOR_RS_OUTPUT,
        );
        assert_write_check_and_drift(
            "native-checkpoint-control",
            &[
                storage_and_replay::CHECKPOINT_CONTROL_CONTRACT,
                storage_and_replay::CHECKPOINT_IR_CONTRACT,
                storage_and_replay::CHECKPOINT_GOAL_CLAIM_CONTRACT,
                storage_and_replay::CHECKPOINT_COST_CONTRACT,
                storage_and_replay::CHECKPOINT_HANDOFF_CONTRACT,
            ],
            storage_and_replay::CHECKPOINT_TRANSPORT_RS_OUTPUT,
        );
        assert_write_check_and_drift(
            "resource-policy",
            &[policy_and_abi::RESOURCE_POLICY_CONTRACT],
            policy_and_abi::RESOURCE_POLICY_PY_OUTPUT,
        );
        assert_write_check_and_drift(
            "tool-result-surfaces",
            &[policy_and_abi::TOOL_SURFACES_CONTRACT],
            policy_and_abi::TOOL_SURFACES_TS_OUTPUT,
        );
        assert_write_check_and_drift(
            "command-control",
            &[policy_and_abi::COMMAND_CONTROL_CONTRACT],
            policy_and_abi::COMMAND_CONTROL_PY_OUTPUT,
        );
        assert_write_check_and_drift(
            "native-token-count-abi",
            &[policy_and_abi::TOKEN_COUNT_ABI_CONTRACT],
            policy_and_abi::TOKEN_COUNT_ABI_RS_OUTPUT,
        );
        assert_write_check_and_drift(
            "tool-result-query",
            &[policy_and_abi::TOOL_QUERY_CONTRACT],
            policy_and_abi::TOOL_QUERY_PY_OUTPUT,
        );
        assert_write_check_and_drift(
            "native-flow-abi",
            &[
                policy_and_abi::FLOW_ABI_CONTRACT,
                "packages/tofu-runtime/Cargo.toml",
                "Cargo.toml",
            ],
            policy_and_abi::FLOW_ABI_RS_OUTPUT,
        );
        assert_write_check_and_drift(
            "execution-account-frontier",
            &[policy_and_abi::ACCOUNT_FRONTIER_CONTRACT],
            policy_and_abi::ACCOUNT_FRONTIER_PY_OUTPUT,
        );
    }

    #[test]
    fn batch4_subcommands_write_check_and_drift_detection() {
        assert_write_check_and_drift(
            "research-progress",
            &[schema_ts::RESEARCH_PROGRESS_CONTRACT],
            schema_ts::RESEARCH_PROGRESS_TS_OUTPUT,
        );
        assert_write_check_and_drift(
            "native-checkpoint-storage-abi",
            &[policy_and_abi::CHECKPOINT_STORAGE_ABI_CONTRACT],
            policy_and_abi::CHECKPOINT_STORAGE_ABI_H_OUTPUT,
        );
        assert_write_check_and_drift(
            "native-html-projection-abi",
            &[policy_and_abi::HTML_PROJECTION_ABI_CONTRACT],
            policy_and_abi::HTML_PROJECTION_ABI_RS_OUTPUT,
        );
        assert_write_check_and_drift(
            "native-usage-aggregate",
            &[
                policy_and_abi::USAGE_AGGREGATE_CONTRACT,
                "packages/tofu-runtime/Cargo.toml",
                "Cargo.toml",
            ],
            policy_and_abi::USAGE_AGGREGATE_RS_OUTPUT,
        );
    }

    #[test]
    fn batch5_subcommands_write_check_and_drift_detection() {
        assert_write_check_and_drift(
            "wire-fixtures",
            &[wire_fixtures::EVENTS_CONTRACT, wire_fixtures::SYNC_CONTRACT],
            "contracts/fixtures/events/done.json",
        );
        assert_write_check_and_drift(
            "packaged-demand-workers",
            &[packaged_runtime::WORKER_EXECUTOR_SOURCE],
            packaged_runtime::WORKER_SEARCH_OUTPUT,
        );
        assert_write_check_and_drift(
            "packaged-search-runtime",
            &[
                packaged_runtime::SEARCH_RUNTIME_OWNERS[0].0,
                packaged_runtime::SEARCH_RUNTIME_OWNERS[1].0,
                packaged_runtime::SEARCH_RUNTIME_OWNERS[2].0,
                packaged_runtime::SEARCH_RUNTIME_OWNERS[3].0,
            ],
            packaged_runtime::SEARCH_RUNTIME_OWNERS[0].1,
        );
        assert_write_check_and_drift(
            "native-loop-policy",
            packaged_runtime::LOOP_POLICY_SOURCES,
            packaged_runtime::LOOP_POLICY_OUTPUT,
        );
        assert_write_check_and_drift(
            "agent-machine-tokens",
            &[
                execution_and_tokens::MACHINE_TOKENS_SOURCE,
                "packages/tofu-db/Cargo.toml",
            ],
            execution_and_tokens::MACHINE_TOKENS_TS_OUTPUT,
        );
        assert_write_check_and_drift(
            "rust-execution-contract",
            &[
                execution_and_tokens::EXEC_SESSION_SOURCE,
                execution_and_tokens::EXEC_REPLAY_SOURCE,
                execution_and_tokens::EXEC_TOOL_CALLER_SOURCE,
                execution_and_tokens::EXEC_SSE_CORE_SOURCE,
                execution_and_tokens::EXEC_STREAM_RESULT_SOURCE,
                execution_and_tokens::EXEC_SSE_FRAMER_SOURCE,
                execution_and_tokens::EXEC_TERMINAL_RECOVERY_SOURCE,
                execution_and_tokens::EXEC_ERROR_BUILD_SOURCE,
                execution_and_tokens::EXEC_ERROR_CLASSIFY_SOURCE,
                execution_and_tokens::EXEC_ERROR_CONSTANTS_SOURCE,
                execution_and_tokens::EXEC_LLM_ERRORS_SOURCE,
                execution_and_tokens::EXEC_TOOLS_CONTRACTS_SOURCE,
                execution_and_tokens::EXEC_RESPONSES_SSE_SOURCE,
                execution_and_tokens::EXEC_CONVERSION_SOURCE,
                execution_and_tokens::EXEC_TO_RESPONSES_SOURCE,
                execution_and_tokens::EXEC_MESSAGE_PHASE_SOURCE,
                execution_and_tokens::EXEC_SANITIZE_FIELDS_SOURCE,
                execution_and_tokens::EXEC_CANONICAL_WIRE_SOURCE,
                execution_and_tokens::EXEC_SANITIZE_MESSAGES_SOURCE,
                execution_and_tokens::EXEC_IMAGE_MIME_SOURCE,
                execution_and_tokens::EXEC_ANTHROPIC_SSE_SOURCE,
                execution_and_tokens::EXEC_FROM_ANTHROPIC_SOURCE,
                execution_and_tokens::EXEC_APPROVAL_SOURCE,
                execution_and_tokens::EXEC_COST_SOURCE,
                execution_and_tokens::EXEC_TOKEN_BASE_SOURCE,
                execution_and_tokens::EXEC_STDIO_SCHEMA,
                execution_and_tokens::EXEC_CHECKPOINT_SCHEMA,
                execution_and_tokens::EXEC_ARTIFACT_CONTRACT,
                "packages/tofu-runtime/Cargo.toml",
                "Cargo.toml",
            ],
            execution_and_tokens::EXEC_PY_OUTPUT,
        );
        assert_write_check_and_drift(
            "orchestration-wire-formats",
            &[orchestration_and_docs::WIRE_FORMATS_SOURCE],
            orchestration_and_docs::WIRE_FORMATS_TS_OUTPUT,
        );
    }

    #[test]
    fn wire_fixtures_detects_orphan_files() {
        let root = repo_root();
        let scratch = temp_dir("wire-fixtures-orphan");
        copy_file(&root, &scratch, wire_fixtures::EVENTS_CONTRACT);
        copy_file(&root, &scratch, wire_fixtures::SYNC_CONTRACT);
        let root_arg = scratch.to_string_lossy().into_owned();
        assert_eq!(
            run(&["wire-fixtures".into(), "--root".into(), root_arg.clone()]).unwrap(),
            ExitCode::SUCCESS
        );
        let orphan = scratch.join("contracts/fixtures/events/orphan.json");
        fs::write(&orphan, "{}\n").unwrap();
        assert_eq!(
            run(&[
                "wire-fixtures".into(),
                "--check".into(),
                "--root".into(),
                root_arg.clone()
            ])
            .unwrap(),
            ExitCode::FAILURE
        );
        assert_eq!(
            run(&["wire-fixtures".into(), "--root".into(), root_arg.clone()]).unwrap(),
            ExitCode::SUCCESS
        );
        assert!(!orphan.exists());
        assert_eq!(
            run(&[
                "wire-fixtures".into(),
                "--check".into(),
                "--root".into(),
                root_arg
            ])
            .unwrap(),
            ExitCode::SUCCESS
        );
        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn check_and_generate_aliases_work_on_repository() {
        let root = repo_root();
        let root_arg = root.to_string_lossy().into_owned();
        assert_eq!(
            run(&["check".into(), "--root".into(), root_arg]).unwrap(),
            ExitCode::SUCCESS
        );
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
