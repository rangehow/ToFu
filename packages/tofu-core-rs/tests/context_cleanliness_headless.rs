//! Behavioral specifications for ToFu's Context Cleanliness & Minimal Headless
//! Agent Foundation (benchmarking against Mario Zechner's `pi` coding agent).
//!
//! Covers:
//! 1. `ToolProfile::MinimalCoding` (4 primitives <= 2.2 KB) & `CodingWithSearch` (6 tools <= 2.9 KB),
//!    deterministic `BTreeMap` schema order, deduplicated `web_search` / `resource_brief`,
//!    deferred 60 deliverable tools & on-demand `execute` JS PTC manual.
//! 2. Layer-1 `Role::System` cross-turn byte-level immutability (volatile coordination lines
//!    moved to Layer-4, single canonical System message, <1k tok headless coding prompt).
//! 3. Single outer `PASSIVE_BACKGROUND_NOTICE` (no 5x repetition).
//! 4. `run_command` tail-preserving ring buffer + scratch spill readable via `read_file`,
//!    zero `$ cmd` echo, zero `[exit code: 0]` noise, zero raw `[outcome: {...}]` JSON.
//! 5. L1 oversized tool output scratch offload pointing to hot `read_file` (not dead `read_artifact`).
//! 6. Flat-priced 1M models (`deepseek-v4.1-flash`) unblocked from 272K clamp while real
//!    pricing cliffs (`gpt-6.1-terra` 272K, `muse-ember-1.0` 200K) remain guarded.
//! 7. Session-scoped `read_before_edit` (persists across Turn 2+, cites `read_file` not `read_files`).
//! 8. Standalone `tofu run --mode json` end-to-end headless execution (zero daemon / zero DB,
//!    loopback OpenAI mock, real 4-tool loop, JSONL tree session, ATIF-v1.2 trajectory export).
//! 9. Quantitative Before vs After Turn-1 byte & token comparison report.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_core_rs::engine::agent_runner::{
    assemble_layer1_system_prompt, assemble_layer4_turn_context, resolve_turn_tool_surface,
    AgentRunner, Layer1AssemblyInput, Layer4TailInput, StandaloneRunConfig,
};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::compaction::AdmissionBudget;
use tofu_core_rs::engine::context::{maybe_offload_large_tool_result, ScratchArtifactOffloader};
use tofu_core_rs::engine::headless_cli::run_headless_cli_code;
use tofu_core_rs::engine::jsonl_session::JsonlTreeSession;
use tofu_core_rs::engine::ledger_runtime::LedgerStorageConfig;
use tofu_core_rs::engine::memory_index::{
    build_stable_turn1_context, build_turn_tail_injection, PASSIVE_BACKGROUND_NOTICE,
};
use tofu_core_rs::engine::ports::ToolPort;
use tofu_core_rs::engine::session::consolidate_system_messages;
use tofu_core_rs::engine::tools::surface::{
    advertise_role_tools_with_profile, all_tool_specifications_ref, compose_coordination_turn_note,
    compose_system_prompt, SurfaceProfile, ToolProfile, ToolSurfaceOptions,
};
use tofu_core_rs::engine::tools::{ProductionToolPort, SessionRole};
use tofu_core_rs::engine::types::{Message, Role, ToolCall, ToolRun};
use tofu_core_rs::tools_catalog::gateway_schema::execute_schema;
use tofu_core_rs::tools_catalog::gateway_search::{search_executable_catalog, SearchRequest};
use tofu_core_utils::pricing::first_pricing_increase_boundary;
use tofu_memory::project_memory::{
    ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore, UpdateStateRequest,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tofu-ctx-clean-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn tool_name(spec: &Value) -> &str {
    spec.pointer("/function/name")
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn wire_bytes(specs: &[Value]) -> usize {
    serde_json::to_string(specs).map(|s| s.len()).unwrap_or(0)
}

#[test]
fn tool_profile_minimal_and_coding_with_search_meet_pi_budgets_and_determinism() {
    let mut cfg = Map::new();
    cfg.insert("workspace".into(), json!("/tmp/sample-repo"));
    cfg.insert("presentationSurface".into(), json!("headless"));

    let opts = ToolSurfaceOptions {
        role: SessionRole::Unspecified,
        config: &cfg,
        ledger_active: false,
        can_write_worker: true,
        has_git_workspace: true,
        conversation_input_allowed: false,
        has_project_workspace: true,
        mcp_tools: &[],
    };

    // 1. MinimalCoding: strictly 4 core primitives, zero workspace_candidates, <= 2.2 KB (~550 tok).
    let mut minimal_specs = Vec::new();
    advertise_role_tools_with_profile(&mut minimal_specs, &opts, ToolProfile::MinimalCoding, false);
    let minimal_names: Vec<&str> = minimal_specs.iter().map(tool_name).collect();
    assert_eq!(
        minimal_names,
        vec!["read_file", "write_file", "edit_file", "run_command"],
        "MinimalCoding must expose strictly the 4 core primitives in deterministic canonical order"
    );
    let minimal_wire = serde_json::to_string(&minimal_specs).unwrap();
    assert!(
        !minimal_wire.contains("workspace_candidates"),
        "single-node run_command must omit 380B workspace_candidates schema"
    );
    assert!(
        minimal_wire.len() <= 2_200,
        "MinimalCoding wire tools must stay <= 2,200 B (~550 tok), got {} B",
        minimal_wire.len()
    );

    // 2. CodingWithSearch: strictly 6 tools (+ glob, grep_search), <= 2.9 KB.
    let mut search_specs = Vec::new();
    advertise_role_tools_with_profile(
        &mut search_specs,
        &opts,
        ToolProfile::CodingWithSearch,
        false,
    );
    let search_names: Vec<&str> = search_specs.iter().map(tool_name).collect();
    assert_eq!(
        search_names,
        vec![
            "read_file",
            "write_file",
            "edit_file",
            "glob",
            "grep_search",
            "run_command"
        ],
        "CodingWithSearch must expose strictly the 6 core coding+search tools"
    );
    let search_wire_bytes = wire_bytes(&search_specs);
    assert!(
        search_wire_bytes <= 2_900,
        "CodingWithSearch wire tools must stay <= 2,900 B, got {} B",
        search_wire_bytes
    );

    // 3. Ordinary coding session via resolve_turn_tool_surface does NOT mount 60 deliverable tools
    //    or activate search_gateway_active when no deferred tools exist.
    let minimal_proj = resolve_turn_tool_surface(
        Vec::new(),
        &opts,
        ToolProfile::MinimalCoding,
        SurfaceProfile::Headless,
        false,
        1,
        "conv-minimal",
        0,
        None,
        &[],
    );
    assert!(!minimal_proj.search_gateway_active);
    assert_eq!(minimal_proj.wire_tools.len(), 4);
    assert!(
        !minimal_proj
            .wire_tools
            .iter()
            .any(|t| matches!(tool_name(t), "search_tools" | "execute")),
        "MinimalCoding must not inject search_tools/execute when zero deferred tools exist"
    );

    // 4. Full attended coding workspace does NOT eagerly inject 60 cinema/slides/paper tools
    //    or bloated secondary tools (spawn_agents, manage_agents, poll, web_search, web_fetch,
    //    conversations_*, resource_brief).
    let mut attended_cfg = Map::new();
    attended_cfg.insert("workspace".into(), json!("/tmp/sample-repo"));
    attended_cfg.insert("savedConversation".into(), json!(true));
    let attended_opts = ToolSurfaceOptions {
        role: SessionRole::Unspecified,
        config: &attended_cfg,
        ledger_active: false,
        can_write_worker: true,
        has_git_workspace: true,
        conversation_input_allowed: true,
        has_project_workspace: true,
        mcp_tools: &[],
    };
    let full_proj = resolve_turn_tool_surface(
        Vec::new(),
        &attended_opts,
        ToolProfile::Full,
        SurfaceProfile::InteractiveWeb,
        false,
        1,
        "conv-full",
        0,
        None,
        &[],
    );
    let full_names: Vec<&str> = full_proj.wire_tools.iter().map(tool_name).collect();
    for forbidden_eager in [
        "cinema_plan",
        "slides_init",
        "paper_init",
        "spawn_agents",
        "manage_agents",
        "conversations_list",
        "web_search",
        "web_fetch",
        "resource_brief",
    ] {
        assert!(
            !full_names.contains(&forbidden_eager),
            "{forbidden_eager} must not be eagerly pushed onto default coding wire: {full_names:?}"
        );
    }

    // 5. Catalog schema hygiene: BTreeMap deterministic order, no 3x web_search `depth` bug,
    //    single concise resource_brief schema, lean execute schema with on-demand PTC manual.
    let catalog = all_tool_specifications_ref();
    let keys_a: Vec<&String> = catalog.keys().collect();
    let mut keys_sorted = keys_a.clone();
    keys_sorted.sort();
    assert_eq!(
        keys_a, keys_sorted,
        "catalog must preserve deterministic sorted order"
    );

    let mut web_specs = Vec::new();
    tofu_core_rs::engine::tools::web::advertise_search(&mut web_specs);
    let web_search_str = serde_json::to_string(&web_specs[0]).unwrap();
    let depth_hits = web_search_str.matches("auto (default)").count();
    assert!(
        depth_hits <= 1,
        "web_search depth description must not be pasted 3x (found {depth_hits}): {web_search_str}"
    );
    let resource_brief_str = serde_json::to_string(&catalog["resource_brief"]).unwrap();
    assert!(
        resource_brief_str.len() <= 750,
        "resource_brief schema must be a single concise definition, got {} B",
        resource_brief_str.len()
    );
    let exec_str = serde_json::to_string(&execute_schema(true)).unwrap();
    assert!(
        exec_str.len() <= 950 && !exec_str.contains("Promise.all"),
        "execute schema must not eagerly embed the 1,450B JS PTC manual, got {} B",
        exec_str.len()
    );
    let empty_map = Map::new();
    let empty_set = std::collections::HashSet::new();
    let ptc_search = search_executable_catalog(&SearchRequest {
        catalog: &[],
        query: "javascript execute program",
        namespace: "",
        limit: Some(5),
        cursor: "",
        namespace_by_name: &empty_map,
        search_text_by_name: &empty_map,
        contract_documents_by_name: &empty_map,
        visible_names: &empty_set,
        disclosed_names: &empty_set,
        execution_gateway: "execute",
        pre_resolved_alias: None,
    });
    assert!(
        ptc_search
            .get("program_manual")
            .and_then(Value::as_str)
            .is_some_and(|m| m.contains("Promise.all") && m.contains("tools.invoke") && m.len() > 200),
        "searching for execute/javascript must disclose the JS PTC program_manual on demand: {ptc_search}"
    );
}

#[test]
fn layer1_system_prompt_is_byte_immutable_across_turns_and_single_canonical_message() {
    let mut cfg = Map::new();
    cfg.insert("workspace".into(), json!("/tmp/sample-repo"));

    // 1. GlobalRouterL0 and ProjectCoordinatorL1 keep Layer-1 byte-identical across Turn 1 vs Turn 2
    //    even as turnId and steerId mutate every turn; volatile lines move to Layer-4.
    let turn1 = json!({
        "turnId": "turn-101",
        "request": { "text": "check status" }
    });
    let turn2 = json!({
        "turnId": "turn-102",
        "steerId": "steer-beta",
        "request": { "text": "deploy now" }
    });
    for role in [
        SessionRole::GlobalRouterL0,
        SessionRole::ProjectCoordinatorL1,
    ] {
        let sys1 = compose_system_prompt(role, &cfg, Some(&turn1), &[]).unwrap();
        let sys2 = compose_system_prompt(role, &cfg, Some(&turn2), &[]).unwrap();
        assert_eq!(
            sys1, sys2,
            "Layer-1 system prompt for {role:?} must be strictly byte-identical across turns"
        );
        assert!(
            !sys1.contains("turn-101") && !sys1.contains("steer-beta"),
            "Layer-1 for {role:?} must never embed volatile turnId/steerId"
        );
        let note1 = compose_coordination_turn_note(role, Some(&turn1)).unwrap();
        let note2 = compose_coordination_turn_note(role, Some(&turn2)).unwrap();
        if role == SessionRole::GlobalRouterL0 {
            assert!(note1.contains("Turn turn-101"), "{note1}");
            assert!(note2.contains("steer_id=steer-beta"), "{note2}");
        } else {
            assert!(!note1.is_empty() && !note2.is_empty());
        }
    }

    // 2. Headless coding base prompt for SessionRole::Unspecified is < 1k tokens (< 4000 bytes).
    let mut headless_cfg = Map::new();
    headless_cfg.insert("workspace".into(), json!("/tmp/sample-repo"));
    headless_cfg.insert("presentationSurface".into(), json!("headless"));
    let headless_sys = compose_system_prompt(SessionRole::Unspecified, &headless_cfg, None, &[])
        .expect("headless coding prompt");
    assert!(
        headless_sys.len() < 3_500,
        "headless coding base prompt must be < 1k tokens, got {} B (~{} tok)",
        headless_sys.len(),
        headless_sys.len() / 4
    );

    // 3. MinimalCoding Layer-1 ignores mid-session mutations to `.tofu/memory/INDEX.md`.
    let ws = unique_temp_dir("layer1-immut");
    std::fs::create_dir_all(ws.join(".tofu/memory")).unwrap();
    std::fs::write(ws.join("AGENTS.md"), "# Repo Rules\nAlways test.\n").unwrap();
    std::fs::write(ws.join(".tofu/memory/INDEX.md"), "index-v1").unwrap();
    let input = Layer1AssemblyInput {
        storage_client: None,
        owner_user_id: 1,
        conversation_id: "conv-1",
        compaction_epoch: 0,
        attempt_id: "att-1",
        role: SessionRole::Unspecified,
        profile: ToolProfile::MinimalCoding,
        config: &headless_cfg,
        data_root: None,
        workspace: Some(&ws),
        include_resource_context: false,
        colab_execution_available: false,
        resource_charter: None,
        preloaded_routing_authority: None,
        precomputed_stable_ctx: None,
        precomputed_resource_ctx: None,
    };
    let l1_before = assemble_layer1_system_prompt(&input).unwrap();
    std::fs::write(
        ws.join(".tofu/memory/INDEX.md"),
        "index-v2-mutated-by-compaction",
    )
    .unwrap();
    let l1_after = assemble_layer1_system_prompt(&input).unwrap();
    assert_eq!(
        l1_before, l1_after,
        "MinimalCoding Layer-1 must remain byte-identical when INDEX.md mutates"
    );
    assert!(!l1_before.contains("index-v1"));

    // 4. `consolidate_system_messages` merges multiple leading Role::System messages into ONE.
    let mut msgs = vec![
        Message::text(Role::System, "Part A"),
        Message::text(Role::System, "Part B"),
        Message::text(Role::System, "Part C"),
        Message::text(Role::User, "Hello"),
    ];
    consolidate_system_messages(&mut msgs);
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].role, Role::System);
    assert!(msgs[0].content.contains("Part A") && msgs[0].content.contains("Part C"));
    assert_eq!(msgs[1].role, Role::User);

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn passive_background_notice_is_emitted_once_not_five_times() {
    let root = unique_temp_dir("passive-once");
    let data_root = root.join("data");
    let ws = root.join("ws");
    std::fs::create_dir_all(&data_root).unwrap();
    std::fs::create_dir_all(ws.join(".tofu/memory")).unwrap();
    let pm = ProjectMemoryStore::new(&ws);
    pm.create_item(CreateMemoryRequest {
        id: None,
        kind: MemoryKind::Decision,
        title: "Keep edits atomic".into(),
        summary: Some("Atomic edits keep context clean".into()),
        body: "Always verify after editing.".into(),
        tags: vec!["context".into()],
        related_paths: vec![],
        evidence: vec![],
        trust: None,
        review_state: None,
        visibility: None,
        supersedes_id: None,
        source_fingerprint: None,
        author_agent: None,
        actor: ActorClass::Owner,
    })
    .unwrap();
    pm.update_state(
        UpdateStateRequest {
            expected_revision: None,
            objective: Some("Refactor context pipeline".into()),
            active_focus: Some(vec!["Verify cache stability".into()]),
            open_threads: None,
            blockers: None,
            recent_milestones: None,
            compaction_snapshot: None,
        },
        ActorClass::Owner,
    )
    .unwrap();

    let stable = build_stable_turn1_context(Some(&data_root), Some(&ws), 7).unwrap();
    let stable_count = stable.matches(PASSIVE_BACKGROUND_NOTICE).count();
    assert_eq!(
        stable_count, 1,
        "Layer-1 stable context must stamp PASSIVE_BACKGROUND_NOTICE exactly once (got {stable_count})"
    );

    let tail_only =
        build_turn_tail_injection(None, Some(&data_root), Some(&ws), 7, "hello", true).unwrap();
    assert_eq!(
        tail_only.matches(PASSIVE_BACKGROUND_NOTICE).count(),
        1,
        "build_turn_tail_injection must emit PASSIVE_BACKGROUND_NOTICE exactly once"
    );

    let cfg = Map::new();
    let l4_msg = assemble_layer4_turn_context(Layer4TailInput {
        storage_client: None,
        data_root: Some(&data_root),
        workspace: Some(&ws),
        owner_user_id: 7,
        role: SessionRole::Unspecified,
        turn: None,
        config: &cfg,
        last_user_text: Some("hello"),
        memory_enabled: true,
        preloaded_memories: None,
        lifecycle_projection: None,
        initial_disclosed_tools: &[],
        watchdog_advisory: None,
        mailbox_blocks: Vec::new(),
    })
    .expect("Layer-4 context");
    assert_eq!(
        l4_msg.content.matches(PASSIVE_BACKGROUND_NOTICE).count(),
        1,
        "Layer-4 <system_turn_context> must wrap PASSIVE_BACKGROUND_NOTICE exactly once, not 5x: {}",
        l4_msg.content
    );
    assert!(l4_msg.is_meta);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn run_command_preserves_tail_spills_to_scratch_readable_by_read_file_and_formats_cleanly() {
    let ws = unique_temp_dir("cmd-tail");
    let scratch = ws.join(".scratch");
    let port = ProductionToolPort::new(ws.clone(), 1, "cmd-tail-test", None, None)
        .with_tool_output_scratch_dir(scratch.clone());
    let cancel = CancelToken::new();

    // 1. Clean exit-0 output: NO `$ cmd` echo and NO `[exit code: 0]` noise!
    let ok_run = port.run(
        &ToolCall {
            id: "c-ok".into(),
            name: "run_command".into(),
            arguments: json!({"command": "printf 'clean-stdout\\n'"}).to_string(),
        },
        &cancel,
    );
    let ToolRun::Finished {
        output: ok_out,
        is_error: false,
    } = ok_run
    else {
        panic!("expected clean exit 0, got {ok_run:?}");
    };
    assert_eq!(ok_out, "clean-stdout\n");
    assert!(!ok_out.contains("$ printf"));
    assert!(!ok_out.contains("[exit code: 0]"));
    assert!(!ok_out.contains("[outcome:"));

    // 2. Non-zero exit emits crisp semantic `[exit code: 7]`, never raw JSON `[outcome: {...}]`.
    let fail_run = port.run(
        &ToolCall {
            id: "c-fail".into(),
            name: "run_command".into(),
            arguments: json!({"command": "printf 'boom\\n'; exit 7"}).to_string(),
        },
        &cancel,
    );
    let ToolRun::Finished {
        output: fail_out,
        is_error: true,
    } = fail_run
    else {
        panic!("expected non-zero exit, got {fail_run:?}");
    };
    assert!(fail_out.contains("boom"));
    assert!(fail_out.contains("[exit code: 7]"), "{fail_out}");
    assert!(!fail_out.contains("[outcome:"), "{fail_out}");

    // 3. Oversized (> 512 KiB) output preserves the TAIL error line, spills complete stream to
    //    session scratch file, AND `read_file` can inspect earlier lines directly!
    let big_cmd = "python3 -c \"print('HEAD_LINE_0001'); [print(f'mid-{i:06d}-' + 'x'*64) for i in range(9000)]; print('TAIL_COMPILER_ERROR_FINAL')\"";
    let big_run = port.run(
        &ToolCall {
            id: "c-big".into(),
            name: "run_command".into(),
            arguments: json!({"command": big_cmd}).to_string(),
        },
        &cancel,
    );
    let ToolRun::Finished {
        output: big_out,
        is_error: false,
    } = big_run
    else {
        panic!("expected oversized run to finish, got {big_run:?}");
    };
    assert!(
        big_out.contains("TAIL_COMPILER_ERROR_FINAL"),
        "tail ring buffer must preserve final compiler/test errors!"
    );
    assert!(
        !big_out.contains("HEAD_LINE_0001"),
        "ring buffer must drop early head noise from inline buffer"
    );
    assert!(
        big_out.contains("read_file"),
        "spill notice must guide model to read_file: {big_out}"
    );
    // Extract spilled file path inside session scratch dir and inspect line 1 via hot `read_file`.
    let spill_file = std::fs::read_dir(&scratch)
        .expect("scratch dir exists")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.is_file() && p.to_string_lossy().contains("cmd_"))
        .expect("spilled command output file in scratch dir");
    let read_spill = port.run(
        &ToolCall {
            id: "c-read-spill".into(),
            name: "read_file".into(),
            arguments: json!({
                "path": spill_file.to_string_lossy(),
                "start_line": 1,
                "end_line": 3
            })
            .to_string(),
        },
        &cancel,
    );
    let ToolRun::Finished {
        output: spill_head,
        is_error: false,
    } = read_spill
    else {
        panic!("expected read_file to inspect spilled command scratch file, got {read_spill:?}");
    };
    assert!(
        spill_head.contains("HEAD_LINE_0001"),
        "spilled file must preserve full head output for read_file inspection: {spill_head}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn l1_tool_output_offload_spills_to_scratch_and_guides_to_hot_read_file() {
    let ws = unique_temp_dir("l1-offload");
    let scratch = ws.join(".scratch");
    let offloader = ScratchArtifactOffloader::new(scratch.clone());
    let mut big_payload = String::new();
    for i in 1..=400 {
        big_payload.push_str(&format!(
            "line-{i:04}: payload-data-block-0123456789abcdef\n"
        ));
    }

    let notice = maybe_offload_large_tool_result(
        Some(&offloader),
        "call-offload-1",
        "grep_search",
        &big_payload,
        4_096,
    )
    .expect("oversized tool output must offload");

    assert!(
        notice.preview.contains("read_file"),
        "L1 offload notice must point to hot read_file: {}",
        notice.preview
    );
    assert!(
        !notice.preview.contains("read_artifact"),
        "L1 offload notice must NOT point to dead read_artifact: {}",
        notice.preview
    );

    // Verify `ProductionToolPort` with the same scratch dir can read the offloaded file via `read_file`.
    let port = ProductionToolPort::new(ws.clone(), 1, "l1-offload-test", None, None)
        .with_tool_output_scratch_dir(scratch.clone());
    let cancel = CancelToken::new();
    let offloaded_file = std::fs::read_dir(&scratch)
        .expect("scratch dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.is_file())
        .expect("offloaded scratch file");
    let read_res = port.run(
        &ToolCall {
            id: "c-read-offload".into(),
            name: "read_file".into(),
            arguments: json!({
                "path": offloaded_file.to_string_lossy(),
                "start_line": 150,
                "end_line": 155
            })
            .to_string(),
        },
        &cancel,
    );
    let ToolRun::Finished {
        output,
        is_error: false,
    } = read_res
    else {
        panic!("read_file must read offloaded scratch file: {read_res:?}");
    };
    assert!(output.contains("line-0150:") && output.contains("[Showing lines 150-155 of"));

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn flat_1m_models_unblocked_while_real_pricing_cliffs_stay_guarded() {
    // 1. Authoritative pricing cliff lookup.
    assert_eq!(
        first_pricing_increase_boundary("deepseek-v4.1-flash", None),
        None,
        "deepseek-v4.1-flash is flat-priced across 1M tokens"
    );
    assert_eq!(
        first_pricing_increase_boundary("gpt-6.1-terra", None),
        Some(272_000),
        "gpt-6.1-terra has a documented 272K pricing tier jump"
    );
    assert_eq!(
        first_pricing_increase_boundary("muse-ember-1.0", None),
        Some(200_000),
        "muse-ember-1.0 has a documented 200K pricing tier jump"
    );

    // 2. AdmissionBudget honors real pricing cliffs without mis-locking flat 1M models.
    let flat_budget = AdmissionBudget::resolve_for_model(
        1_000_000,
        16_000,
        false,
        Some("deepseek-v4.1-flash"),
        None,
    );
    assert!(
        flat_budget.hard_ceiling > 700_000,
        "flat 1M model should enjoy full ~1M admission window, got {}",
        flat_budget.hard_ceiling
    );
    let cliff_272 =
        AdmissionBudget::resolve_for_model(1_000_000, 16_000, false, Some("gpt-6.1-terra"), None);
    assert!(cliff_272.hard_ceiling <= 272_000);
    let cliff_200 =
        AdmissionBudget::resolve_for_model(1_000_000, 16_000, false, Some("muse-ember-1.0"), None);
    assert!(cliff_200.hard_ceiling <= 200_000);

    // 3. LedgerStorageConfig honors real pricing cliffs without mis-locking flat 1M models.
    let flat_ledger = LedgerStorageConfig::select_for_model(
        Some(1_000_000),
        16_000,
        4_000,
        None,
        None,
        0,
        false,
        true,
        Some("deepseek-v4.1-flash"),
        None,
    );
    assert!(
        flat_ledger.b_hist_tokens > 700_000,
        "flat 1M model ledger b_hist_tokens must not be locked at 272K: {flat_ledger:?}"
    );
    let cliff_ledger = LedgerStorageConfig::select_for_model(
        Some(1_000_000),
        16_000,
        4_000,
        None,
        None,
        0,
        false,
        true,
        Some("gpt-6.1-terra"),
        None,
    );
    assert!(u64::from(cliff_ledger.b_hist_tokens) < 272_000);
}

#[test]
fn session_scoped_read_before_edit_remembers_turn1_reads_without_retired_read_files_wording() {
    let ws = unique_temp_dir("rbe-session");
    std::fs::write(ws.join("a.txt"), "hello world\n").unwrap();
    std::fs::write(ws.join("b.txt"), "untouched\n").unwrap();
    let cancel = CancelToken::new();

    // Simulate Turn 1 history where `a.txt` was read successfully.
    let mut turn1_assistant = Message::text(Role::Assistant, "");
    turn1_assistant.tool_calls = vec![ToolCall {
        id: "t1-read-a".into(),
        name: "read_file".into(),
        arguments: json!({"path": "a.txt"}).to_string(),
    }];
    let turn1_tool =
        Message::tool_result("t1-read-a", "   1\thello world\n[Showing lines 1-1 of 1]");
    let history = vec![turn1_assistant, turn1_tool];

    // Turn 2 fresh ProductionToolPort seeded from session history remembers `a.txt`.
    let turn2_port =
        ProductionToolPort::new(ws.clone(), 1, "rbe-turn2", None, None).with_read_before_edit(true);
    turn2_port.seed_read_paths_from_messages(&history);

    let edit_a = turn2_port.run(
        &ToolCall {
            id: "t2-edit-a".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "a.txt",
                "old_text": "hello world",
                "new_text": "hello tofu"
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(
            edit_a,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "Turn 2 must allow editing a.txt read in Turn 1 without forcing re-read: {edit_a:?}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("a.txt")).unwrap(),
        "hello tofu\n"
    );

    // Editing unread `b.txt` is still blocked, citing `read_file` (NEVER retired `read_files`).
    let edit_b = turn2_port.run(
        &ToolCall {
            id: "t2-edit-b".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "b.txt",
                "old_text": "untouched",
                "new_text": "modified"
            })
            .to_string(),
        },
        &cancel,
    );
    let ToolRun::Finished {
        output: err_b,
        is_error: true,
    } = edit_b
    else {
        panic!("expected read_before_edit block on unread b.txt, got {edit_b:?}");
    };
    assert!(
        err_b.contains("read_file"),
        "must direct to read_file: {err_b}"
    );
    assert!(
        !err_b.contains("read_files"),
        "must not reference retired read_files: {err_b}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

/// Minimal loopback OpenAI-compatible HTTP server scripted with sequential SSE responses.
fn spawn_mock_openai_server(
    responses: Vec<String>,
) -> (String, Arc<Mutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock OpenAI");
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);
    let expected = responses.len();
    let idx = Arc::new(AtomicUsize::new(0));
    let idx_bg = Arc::clone(&idx);

    let handle = thread::spawn(move || {
        listener.set_nonblocking(false).ok();
        for _ in 0..expected {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(_) => break,
            };
            stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let hdrs = String::from_utf8_lossy(&raw[..pos]);
                                for line in hdrs.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(he) = header_end {
                            if raw.len() >= he + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            if let Some(he) = header_end {
                let body_bytes = &raw[he..raw.len().min(he + content_len)];
                if let Ok(parsed) = serde_json::from_slice::<Value>(body_bytes) {
                    captured_bg.lock().unwrap().push(parsed);
                }
            }
            let step = idx_bg.fetch_add(1, Ordering::SeqCst);
            let sse_body = responses.get(step).cloned().unwrap_or_default();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    (
        format!("http://127.0.0.1:{}/v1", addr.port()),
        captured,
        handle,
    )
}

fn openai_tool_call_sse(call_id: &str, name: &str, args: &Value) -> String {
    let args_str = serde_json::to_string(args).unwrap();
    let chunk1 = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "model": "mock-coder",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": { "name": name, "arguments": args_str }
                }]
            },
            "finish_reason": null
        }]
    });
    let chunk2 = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "model": "mock-coder",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
        "usage": { "prompt_tokens": 320, "completion_tokens": 40, "total_tokens": 360 }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
}

fn openai_text_sse(text: &str) -> String {
    let chunk1 = json!({
        "id": "chatcmpl-final",
        "object": "chat.completion.chunk",
        "model": "mock-coder",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": null
        }]
    });
    let chunk2 = json!({
        "id": "chatcmpl-final",
        "object": "chat.completion.chunk",
        "model": "mock-coder",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 410, "completion_tokens": 25, "total_tokens": 435 }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
}

#[test]
fn tofu_run_standalone_headless_json_session_and_atif_end_to_end() {
    let ws = unique_temp_dir("tofu-run-e2e");
    let session_path = ws.join("session.jsonl");
    let atif_path = ws.join("trajectory.atif.json");

    // Script a 4-round agentic coding loop:
    // Round 1: write_file hello.txt
    // Round 2: edit_file hello.txt
    // Round 3: run_command `cat hello.txt`
    // Round 4: final answer
    let (base_url, captured, server) = spawn_mock_openai_server(vec![
        openai_tool_call_sse(
            "call_1",
            "write_file",
            &json!({"path": "hello.txt", "content": "hello world\n"}),
        ),
        openai_tool_call_sse(
            "call_2",
            "edit_file",
            &json!({"path": "hello.txt", "old_text": "hello world", "new_text": "hello pi-clean tofu"}),
        ),
        openai_tool_call_sse(
            "call_3",
            "run_command",
            &json!({"command": "cat hello.txt"}),
        ),
        openai_text_sse("Created, edited, and verified hello.txt: hello pi-clean tofu"),
    ]);

    // Invoke `tofu run` entry point with zero daemon and zero DB.
    std::env::set_var("TOFU_TEST_MOCK_OPENAI_KEY", "sk-test-headless-123456");
    let args: Vec<String> = vec![
        "-p".into(),
        "Create hello.txt, update it, and verify with cat".into(),
        "--cwd".into(),
        ws.to_string_lossy().into_owned(),
        "--model".into(),
        "mock-coder".into(),
        "--provider-url".into(),
        base_url,
        "--api-key-env".into(),
        "TOFU_TEST_MOCK_OPENAI_KEY".into(),
        "--profile".into(),
        "minimal".into(),
        "--mode".into(),
        "json".into(),
        "--session".into(),
        session_path.to_string_lossy().into_owned(),
        "--export-atif".into(),
        atif_path.to_string_lossy().into_owned(),
    ];
    let code = run_headless_cli_code(&args);
    server.join().expect("mock OpenAI server finished");
    assert_eq!(code, 0, "tofu run --mode json must exit 0");

    // 1. Verify workspace side effect actually occurred on disk.
    assert_eq!(
        std::fs::read_to_string(ws.join("hello.txt")).unwrap(),
        "hello pi-clean tofu\n"
    );

    // 2. Verify exact wire payload sent on Round 1 matches pi-level cleanliness!
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 4, "expected 4 provider rounds");
    let tools = reqs[0]["tools"].as_array().expect("tools array on wire");
    assert_eq!(tools.len(), 4, "MinimalCoding sends strictly 4 wire tools");
    let tools_bytes = serde_json::to_string(tools).unwrap().len();
    assert!(
        tools_bytes <= 2_200,
        "MinimalCoding wire tools must stay <= 2,200 B, got {tools_bytes}"
    );
    let sys_msgs: Vec<&Value> = reqs[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "system")
        .collect();
    assert_eq!(sys_msgs.len(), 1, "strictly ONE canonical system message");
    let sys_bytes = sys_msgs[0]["content"].as_str().unwrap().len();
    assert!(
        sys_bytes < 3_500,
        "MinimalCoding system prompt must be < 1k tok, got {sys_bytes} B"
    );
    // Verify clean `run_command` tool output sent back on Round 4 has no `$ cat` or `[exit code: 0]`.
    let round4_msgs = reqs[3]["messages"].as_array().unwrap();
    let cmd_result = round4_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .expect("run_command tool result");
    assert_eq!(cmd_result, "hello pi-clean tofu\n");

    // 3. Verify append-only JSONL tree session persisted cleanly and reloads.
    let reloaded = JsonlTreeSession::load(session_path.clone()).expect("reload JSONL session");
    let branch = reloaded.active_branch_messages();
    assert!(
        branch.len() >= 6,
        "JSONL tree session should contain user + assistant + tool messages, got {}",
        branch.len()
    );

    // 4. Verify ATIF-v1.7 trajectory export is complete & Harbor/Terminal-Bench ready.
    let atif: Value = serde_json::from_str(&std::fs::read_to_string(&atif_path).unwrap()).unwrap();
    assert_eq!(atif["schema_version"], "ATIF-v1.7");
    assert_eq!(atif["agent"]["name"], "tofu");
    assert_eq!(atif["agent"]["model_name"], "mock-coder");
    let steps = atif["steps"].as_array().expect("ATIF steps array");
    let tool_steps = steps
        .iter()
        .filter(|s| {
            s.get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        })
        .count();
    assert_eq!(
        tool_steps, 3,
        "ATIF trajectory must record all 3 real tool-calling steps"
    );
    assert!(
        steps.iter().any(|s| s
            .pointer("/observation/results/0/content")
            .and_then(Value::as_str)
            == Some("hello pi-clean tofu\n")),
        "ATIF observations must pair real tool outputs: {atif}"
    );
    assert!(
        atif["final_metrics"]["total_prompt_tokens"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn measure_before_vs_after_turn1_budget_report() {
    let ws = unique_temp_dir("turn1-metrics");

    let run_minimal = AgentRunner::new(StandaloneRunConfig::new(
        ws.clone(),
        "mock-coder".into(),
        "http://127.0.0.1:1/v1".into(),
        "sk-none".into(),
    ));
    let (min_tools, _, min_sys) = run_minimal.build_surface_and_system_prompt();
    let min_sys_b = min_sys.as_deref().map(str::len).unwrap_or(0);
    let min_tools_b = wire_bytes(&min_tools);

    let mut search_cfg = StandaloneRunConfig::new(
        ws.clone(),
        "mock-coder".into(),
        "http://127.0.0.1:1/v1".into(),
        "sk-none".into(),
    );
    search_cfg.profile = ToolProfile::CodingWithSearch;
    let run_search = AgentRunner::new(search_cfg);
    let (search_tools, _, search_sys) = run_search.build_surface_and_system_prompt();
    let search_sys_b = search_sys.as_deref().map(str::len).unwrap_or(0);
    let search_tools_b = wire_bytes(&search_tools);

    let mut full_cfg = Map::new();
    full_cfg.insert("workspace".into(), json!(ws.to_string_lossy()));
    full_cfg.insert("savedConversation".into(), json!(true));
    let full_opts = ToolSurfaceOptions {
        role: SessionRole::Unspecified,
        config: &full_cfg,
        ledger_active: false,
        can_write_worker: true,
        has_git_workspace: true,
        conversation_input_allowed: true,
        has_project_workspace: true,
        mcp_tools: &[],
    };
    let full_proj = resolve_turn_tool_surface(
        Vec::new(),
        &full_opts,
        ToolProfile::Full,
        SurfaceProfile::InteractiveWeb,
        false,
        1,
        "conv-metrics",
        0,
        None,
        &[],
    );
    let full_sys =
        compose_system_prompt(SessionRole::Unspecified, &full_cfg, None, &[]).unwrap_or_default();
    let full_tools_b = wire_bytes(&full_proj.wire_tools);

    println!("=== TURN-1 COLD OVERHEAD REPORT (AFTER) ===");
    println!(
        "MinimalCoding (tofu run default): tools={} ({} B / ~{} tok) | system={} B (~{} tok) | TOTAL={} B (~{} tok)",
        min_tools.len(),
        min_tools_b,
        min_tools_b / 4,
        min_sys_b,
        min_sys_b / 4,
        min_tools_b + min_sys_b,
        (min_tools_b + min_sys_b) / 4,
    );
    println!(
        "CodingWithSearch (6 tools):       tools={} ({} B / ~{} tok) | system={} B (~{} tok) | TOTAL={} B (~{} tok)",
        search_tools.len(),
        search_tools_b,
        search_tools_b / 4,
        search_sys_b,
        search_sys_b / 4,
        search_tools_b + search_sys_b,
        (search_tools_b + search_sys_b) / 4,
    );
    println!(
        "Full Attended Workspace:          tools={} ({} B / ~{} tok) | system={} B (~{} tok) | TOTAL={} B (~{} tok)",
        full_proj.wire_tools.len(),
        full_tools_b,
        full_tools_b / 4,
        full_sys.len(),
        full_sys.len() / 4,
        full_tools_b + full_sys.len(),
        (full_tools_b + full_sys.len()) / 4,
    );

    // Hard assertions enforcing our pi-grade cold overhead targets!
    assert_eq!(min_tools.len(), 4);
    assert!(min_tools_b <= 2_200);
    assert!(
        (min_tools_b + min_sys_b) <= 6_000,
        "MinimalCoding total Turn-1 cold overhead must rival pi (<= 6,000 B / ~1.5k tok), got {} B (~{} tok)",
        min_tools_b + min_sys_b,
        (min_tools_b + min_sys_b) / 4
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn minimal_prompt_is_under_900_bytes_with_stop_rule_and_clear_edit_file_schema() {
    use tofu_core_rs::engine::tools::surface::MINIMAL_HEADLESS_CODING_PROMPT;

    assert!(
        MINIMAL_HEADLESS_CODING_PROMPT.len() < 900,
        "MINIMAL_HEADLESS_CODING_PROMPT must stay strictly < 900 B, got {} B",
        MINIMAL_HEADLESS_CODING_PROMPT.len()
    );
    let lower = MINIMAL_HEADLESS_CODING_PROMPT.to_ascii_lowercase();
    assert!(
        lower.contains("stop immediately") && lower.contains("redundant"),
        "MINIMAL_HEADLESS_CODING_PROMPT must contain concise stop-when-verified guidance: {MINIMAL_HEADLESS_CODING_PROMPT}"
    );
    assert!(
        MINIMAL_HEADLESS_CODING_PROMPT.contains("target")
            && MINIMAL_HEADLESS_CODING_PROMPT.contains("replacement"),
        "MINIMAL_HEADLESS_CODING_PROMPT must clarify edit_file parameter names: {MINIMAL_HEADLESS_CODING_PROMPT}"
    );

    let ws = unique_temp_dir("edit-schema-check");
    let runner = AgentRunner::new(StandaloneRunConfig::new(
        ws.clone(),
        "deepseek-v4.1-flash".into(),
        "http://127.0.0.1:1/v1".into(),
        "sk-none".into(),
    ));
    let (tools, _, _) = runner.build_surface_and_system_prompt();
    assert_eq!(tools.len(), 4);
    assert!(wire_bytes(&tools) <= 2_200);
    let edit_spec = tools
        .iter()
        .find(|t| t["function"]["name"] == "edit_file")
        .expect("edit_file tool schema");
    let props = &edit_spec["function"]["parameters"]["properties"];
    assert!(
        props["path"]["description"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "edit_file.path must carry an explicit description: {edit_spec}"
    );
    assert!(
        props["target"]["description"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "edit_file.target must carry an explicit description: {edit_spec}"
    );
    assert!(
        props["replacement"]["description"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "edit_file.replacement must carry an explicit description: {edit_spec}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn tofu_run_passes_reasoning_effort_to_upstream_wire_and_exports_strict_atif_v17() {
    let ws = unique_temp_dir("tofu-run-reasoning-atif17");
    let atif_path = ws.join("trajectory.atif.json");

    let chunk_with_reasoning_usage = |text: &str| {
        let c1 = json!({
            "id": "chatcmpl-r1",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "deepseek-v4.1-flash",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "reasoning_content": "checking workspace carefully",
                    "content": text
                },
                "finish_reason": null
            }]
        });
        let c2 = json!({
            "id": "chatcmpl-r1",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "deepseek-v4.1-flash",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 500,
                "completion_tokens": 80,
                "total_tokens": 580,
                "prompt_tokens_details": { "cached_tokens": 256 },
                "completion_tokens_details": { "reasoning_tokens": 42 }
            }
        });
        format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
    };

    // 1. Invalid --reasoning-effort exits 2 cleanly.
    let bad_code = run_headless_cli_code(&[
        "-p".into(),
        "hi".into(),
        "--reasoning-effort".into(),
        "turbo-invalid".into(),
    ]);
    assert_eq!(bad_code, 2, "invalid --reasoning-effort must exit 2");

    // 2. Valid --reasoning-effort low forwards reasoning_effort="low" on OpenAI wire
    //    and exports Harbor 0.28.0 strict ATIF-v1.7 JSON.
    let (base_url, captured, server) = spawn_mock_openai_server(vec![
        openai_tool_call_sse(
            "call_w",
            "write_file",
            &json!({"path": "ok.txt", "content": "verified\n"}),
        ),
        chunk_with_reasoning_usage("Done and verified."),
    ]);
    std::env::set_var("TOFU_TEST_REASONING_KEY", "sk-test-reasoning");
    let code = run_headless_cli_code(&[
        "-p".into(),
        "Write ok.txt".into(),
        "--cwd".into(),
        ws.to_string_lossy().into_owned(),
        "--model".into(),
        "deepseek-v4.1-flash".into(),
        "--provider-url".into(),
        base_url,
        "--api-key-env".into(),
        "TOFU_TEST_REASONING_KEY".into(),
        "--profile".into(),
        "minimal".into(),
        "--reasoning-effort".into(),
        "low".into(),
        "--mode".into(),
        "json".into(),
        "--export-atif".into(),
        atif_path.to_string_lossy().into_owned(),
    ]);
    assert_eq!(code, 0);
    server.join().unwrap();

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[0]["reasoning_effort"], "low",
        "tofu run --reasoning-effort low must send reasoning_effort='low' on wire: {}",
        reqs[0]
    );
    assert_eq!(reqs[1]["reasoning_effort"], "low");

    // Strict Harbor 0.28.0 ATIF-v1.7 schema check (matching Pydantic extra="forbid").
    let atif: Value = serde_json::from_str(&std::fs::read_to_string(&atif_path).unwrap()).unwrap();
    assert_eq!(atif["schema_version"], "ATIF-v1.7");
    assert!(atif["trajectory_id"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    assert_eq!(atif["agent"]["extra"]["reasoning_effort"], "low");
    assert_eq!(atif["extra"]["exit_reason"], "completed");
    assert_eq!(atif["extra"]["interrupted"], false);

    let steps = atif["steps"].as_array().unwrap();
    assert!(!steps.is_empty());
    for (idx, step) in steps.iter().enumerate() {
        assert_eq!(step["step_id"].as_u64(), Some((idx + 1) as u64));
        let obj = step.as_object().unwrap();
        let allowed_step_keys = [
            "step_id",
            "timestamp",
            "source",
            "model_name",
            "reasoning_effort",
            "message",
            "reasoning_content",
            "tool_calls",
            "observation",
            "metrics",
            "is_copied_context",
            "llm_call_count",
            "extra",
        ];
        for key in obj.keys() {
            assert!(
                allowed_step_keys.contains(&key.as_str()),
                "forbidden extra Step field in ATIF-v1.7: {key}"
            );
        }
        if step["source"] == "agent" {
            assert_eq!(step["reasoning_effort"], "low");
            assert_eq!(step["llm_call_count"], 1);
            if let Some(obs_results) = step
                .pointer("/observation/results")
                .and_then(Value::as_array)
            {
                for res in obs_results {
                    let ro = res.as_object().unwrap();
                    assert!(
                        !ro.contains_key("is_error"),
                        "ATIF-v1.7 ObservationResult forbids top-level is_error (must live under extra): {res}"
                    );
                    for k in ro.keys() {
                        assert!(
                            [
                                "source_call_id",
                                "content",
                                "subagent_trajectory_ref",
                                "extra"
                            ]
                            .contains(&k.as_str()),
                            "forbidden ObservationResult field: {k}"
                        );
                    }
                    assert!(res
                        .pointer("/extra/is_error")
                        .and_then(Value::as_bool)
                        .is_some());
                }
            }
            if let Some(metrics) = step.get("metrics").and_then(Value::as_object) {
                for k in metrics.keys() {
                    assert!(
                        [
                            "prompt_tokens",
                            "completion_tokens",
                            "cached_tokens",
                            "cost_usd",
                            "prompt_token_ids",
                            "completion_token_ids",
                            "logprobs",
                            "extra"
                        ]
                        .contains(&k.as_str()),
                        "forbidden Metrics field: {k}"
                    );
                }
            }
        }
    }
    let fm = atif["final_metrics"].as_object().unwrap();
    for k in fm.keys() {
        assert!(
            [
                "total_prompt_tokens",
                "total_completion_tokens",
                "total_cached_tokens",
                "total_cost_usd",
                "total_steps",
                "extra"
            ]
            .contains(&k.as_str()),
            "forbidden FinalMetrics field: {k}"
        );
    }
    assert_eq!(atif["final_metrics"]["extra"]["total_reasoning_tokens"], 42);
    assert_eq!(atif["final_metrics"]["total_cached_tokens"], 256);

    let _ = std::fs::remove_dir_all(&ws);
}
