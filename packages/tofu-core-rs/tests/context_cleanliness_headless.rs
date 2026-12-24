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
    for term in [
        "catalog.search",
        "verified outcomes",
        "tools.invoke",
        "stops",
        "tools.call(",
        "status",
        "tools.value",
    ] {
        assert!(exec_str.contains(term), "missing failure semantics: {term}");
    }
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
        detail: "",
        include_schema: false,
        describe: "",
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
        preloaded_layer1_snapshot: None,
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
fn coordination_note_uses_owner_request_source_not_reply_turn_id() {
    use tofu_core_rs::engine::storage_v2::coordination_owner_source;

    let owner_turn = json!({
        "turnId": "owner-turn-1",
        "actor": "human",
        "projection": {
            "role": "user",
            "content": "欢迎界面的样式好像有点问题，图标偏位了。",
            "origin": {"initiator": "human"}
        }
    });
    let reply_turn = json!({
        "turnId": "reply-turn-2",
        "actor": "assistant",
        "parentTurnId": "owner-turn-1",
        "projection": {"content": ""}
    });
    let source =
        coordination_owner_source(&reply_turn, Some(&owner_turn), 1).expect("owner source");
    assert_eq!(source["turnId"], "owner-turn-1");
    assert!(source.get("steerId").is_none());
    let note = compose_coordination_turn_note(SessionRole::GlobalRouterL0, Some(&source)).unwrap();
    assert!(note.contains("source_turn_id=\"owner-turn-1\""), "{note}");
    assert!(!note.contains("reply-turn-2"), "{note}");

    // A nonhuman wake/notice parent is not an owner request.
    let notice_turn = json!({
        "turnId": "notice-turn-1",
        "actor": "virtual_user",
        "projection": {
            "role": "user",
            "content": "[Watchdog Notice]",
            "origin": {"initiator": "proactive"}
        }
    });
    assert!(coordination_owner_source(&reply_turn, Some(&notice_turn), 1).is_none());
    assert!(compose_coordination_turn_note(SessionRole::GlobalRouterL0, None).is_none());
    assert!(compose_coordination_turn_note(SessionRole::ProjectCoordinatorL1, None).is_none());

    // A forwarded parent is the Project Coordinator's owner request, but the
    // router must not be told to forward it again (route_to_project refuses it).
    let forwarded_turn = json!({
        "turnId": "forwarded-turn-1",
        "actor": "human",
        "projection": {
            "role": "user",
            "content": "fix the welcome icons",
            "origin": {
                "initiator": "human",
                "forwardedFrom": {"conversationId": "router-conv", "turnId": "owner-0"}
            }
        }
    });
    let forwarded_source = coordination_owner_source(&reply_turn, Some(&forwarded_turn), 1)
        .expect("forwarded owner source");
    assert_eq!(forwarded_source["turnId"], "forwarded-turn-1");
    assert_eq!(forwarded_source["forwarded"], true);
    let router_note =
        compose_coordination_turn_note(SessionRole::GlobalRouterL0, Some(&forwarded_source))
            .unwrap();
    assert!(!router_note.contains("source_turn_id"), "{router_note}");
    let coordinator_note =
        compose_coordination_turn_note(SessionRole::ProjectCoordinatorL1, Some(&forwarded_source))
            .unwrap();
    assert!(
        coordinator_note.contains("This Turn answers the owner's own message"),
        "{coordinator_note}"
    );

    // A delivered human steer on a nonhuman-triggered reply is the owner's request.
    let steered_reply = json!({
        "turnId": "reply-turn-3",
        "actor": "assistant",
        "parentTurnId": "notice-turn-1",
        "projection": {
            "_userSteerInjects": [{
                "blockId": "injection:user-steer:steer-9",
                "commandId": "steer-9",
                "deliveryState": "delivered",
                "author": {
                    "actor": "human",
                    "text": "顺便也看看图标",
                    "origin": {"initiator": "human"}
                }
            }]
        }
    });
    let source =
        coordination_owner_source(&steered_reply, Some(&notice_turn), 1).expect("steer source");
    assert_eq!(source["steerId"], "steer-9");
    let note = compose_coordination_turn_note(SessionRole::GlobalRouterL0, Some(&source)).unwrap();
    assert!(note.contains("source_steer_id=\"steer-9\""), "{note}");

    // A synthetic steer author or an undelivered steer never creates owner authority.
    let nonhuman_steer = json!({
        "turnId": "reply-turn-4",
        "actor": "assistant",
        "parentTurnId": "notice-turn-1",
        "projection": {
            "_userSteerInjects": [{
                "blockId": "injection:user-steer:steer-10",
                "commandId": "steer-10",
                "deliveryState": "delivered",
                "author": {
                    "actor": "virtual_user",
                    "text": "notice",
                    "origin": {"initiator": "proactive"}
                }
            }]
        }
    });
    assert!(coordination_owner_source(&nonhuman_steer, Some(&notice_turn), 1).is_none());
    let queued_steer = json!({
        "turnId": "reply-turn-5",
        "actor": "assistant",
        "parentTurnId": "notice-turn-1",
        "projection": {
            "_userSteerInjects": [{
                "blockId": "injection:user-steer:steer-11",
                "commandId": "steer-11",
                "deliveryState": "queued",
                "author": {
                    "actor": "human",
                    "text": "queued follow-up",
                    "origin": {"initiator": "human"}
                }
            }]
        }
    });
    assert!(coordination_owner_source(&queued_steer, Some(&notice_turn), 1).is_none());

    // A pending human steer on a human-parented reply is the current request
    // and outranks both the reply Turn and the pairing human parent Turn.
    let pending_human_steer = json!({
        "turnId": "reply-turn-6",
        "actor": "assistant",
        "parentTurnId": "owner-turn-1",
        "projection": {
            "_userSteerInjects": [{
                "blockId": "injection:user-steer:steer-12",
                "commandId": "steer-12",
                "deliveryState": "pending",
                "author": {
                    "actor": "human",
                    "text": "also center the title",
                    "origin": {"initiator": "human"}
                }
            }]
        }
    });
    let source = coordination_owner_source(&pending_human_steer, Some(&owner_turn), 1)
        .expect("pending steer source");
    assert_eq!(source["steerId"], "steer-12");
    assert!(source.get("turnId").is_none(), "{source}");
    let note = compose_coordination_turn_note(SessionRole::GlobalRouterL0, Some(&source)).unwrap();
    assert!(note.contains("source_steer_id=\"steer-12\""), "{note}");
    assert!(!note.contains("owner-turn-1"), "{note}");
    assert!(!note.contains("reply-turn-6"), "{note}");

    // An executed human Turn itself names its own turnId.
    let human_self = coordination_owner_source(&owner_turn, None, 1).expect("human self source");
    assert_eq!(human_self["turnId"], "owner-turn-1");
    assert!(human_self.get("steerId").is_none());

    // Owner-scoped evidence, when present, must name the same owner.
    let foreign_owner_turn = json!({
        "turnId": "owner-turn-2",
        "user_id": 99,
        "actor": "human",
        "projection": {"role": "user", "content": "foreign", "origin": {"initiator": "human"}}
    });
    assert!(coordination_owner_source(&reply_turn, Some(&foreign_owner_turn), 1).is_none());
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
        owner_request: None,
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
    let row = format!("{}\n", "x".repeat(64));
    let rows = tofu_core_rs::engine::tools::fs_ops::HARD_READ_MAX_BYTES / row.len() + 1;
    let log = format!(
        "HEAD_LINE_0001\n{}TAIL_COMPILER_ERROR_FINAL\n",
        row.repeat(rows)
    );
    std::fs::write(ws.join("experiment.log"), log).unwrap();
    let big_cmd = "cat experiment.log";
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
    let read_tail = port.run(
        &ToolCall {
            id: "c-read-spill-tail".into(),
            name: "read_file".into(),
            arguments: json!({
                "path": spill_file.to_string_lossy(),
                "start_line": rows + 2,
                "limit": 1,
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(&read_tail, ToolRun::Finished { output, is_error: false } if output.contains("TAIL_COMPILER_ERROR_FINAL")),
        "read_file must reach the spilled tail beyond the prefix ceiling: {read_tail:?}"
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
    openai_batch_sse(&[(call_id, name, args.clone())])
}

fn openai_batch_sse(calls: &[(&str, &str, Value)]) -> String {
    let calls: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, args))| {
            json!({
                "index":index,"id":id,"type":"function",
                "function":{"name":name,"arguments":args.to_string()}
            })
        })
        .collect();
    let chunk1 = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "model": "mock-coder",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": calls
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
fn repeated_checks_execute_twice_but_reuse_visible_output_only_on_the_wire() {
    let ws = unique_temp_dir("repeated-check");
    let log: String = (0..12)
        .map(|i| format!("case {i} passed with the expected result\n"))
        .collect();
    std::fs::write(ws.join("log"), &log).unwrap();
    let args = json!({"command":"echo ran >> runs && cat log"});
    let (url, captured, server) = spawn_mock_openai_server(vec![
        openai_tool_call_sse("first", "run_command", &args),
        openai_tool_call_sse("second", "run_command", &args),
        openai_tool_call_sse("proof", "run_command", &json!({"command":"cat runs"})),
        openai_text_sse("Checked twice."),
    ]);
    let mut cfg = StandaloneRunConfig::new(ws.clone(), "mock-coder".into(), url, "sk-test".into());
    cfg.auto_checkpoint = false;
    let result = AgentRunner::new(cfg)
        .run_turn(
            &[Message::text(Role::User, "Run the same check twice.")],
            None,
            None,
            &CancelToken::new(),
        )
        .unwrap();
    server.join().unwrap();
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let receipt = |id: &str| {
        requests[3]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    assert_eq!(receipt("proof"), "ran\nran\n");
    assert_eq!(receipt("first"), log);
    for id in ["first", "second"] {
        let raw = result
            .outcome
            .messages
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(id))
            .unwrap();
        assert_eq!(raw.content, log);
    }
    for pair in requests.windows(2) {
        let prefix = pair[0]["messages"].as_array().unwrap();
        assert!(pair[1]["messages"].as_array().unwrap().starts_with(prefix));
    }
    assert!(receipt("second").len() < log.len());
    assert!(receipt("second").contains("same output"));
    std::fs::remove_dir_all(ws).unwrap();
}

#[test]
fn lean_edit_and_check_share_a_reply_without_losing_either_receipt() {
    let ws = unique_temp_dir("ordered-batch");
    std::fs::write(ws.join("factor"), "old\n").unwrap();
    let (url, captured, server) = spawn_mock_openai_server(vec![
        openai_tool_call_sse("read", "read_file", &json!({"path":"factor"})),
        openai_batch_sse(&[
            (
                "edit",
                "edit_file",
                json!({"path":"factor","target":"old","replacement":"fresh"}),
            ),
            ("check", "run_command", json!({"command":"cat factor"})),
        ]),
        openai_text_sse("Done."),
    ]);
    let mut cfg = StandaloneRunConfig::new(ws.clone(), "mock-coder".into(), url, "sk-test".into());
    cfg.checkpoint_store_root = Some(ws.join("shadow-checkpoints"));
    let result = AgentRunner::new(cfg)
        .run_turn(
            &[Message::text(
                Role::User,
                "Change the factor and verify it.",
            )],
            None,
            None,
            &CancelToken::new(),
        )
        .unwrap();
    server.join().unwrap();
    assert_ne!(
        result.pre_turn_checkpoint.unwrap().tree_oid,
        result.workspace_checkpoint.unwrap().tree_oid
    );
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let receipts: Vec<_> = requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(receipts.len(), 3);
    assert_eq!(receipts[1]["tool_call_id"], "edit");
    assert_eq!(receipts[2]["tool_call_id"], "check");
    assert_eq!(receipts[2]["content"], "fresh\n");
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains("read_file before edit_file") && system.contains("Shell reads don't count"),
        "explain the read prerequisite before the first edit, including shell-only inspection"
    );
    assert!(
        system.contains("same response") && system.contains("both results"),
        "guide ordered verification and require evidence from the edit as well as the check"
    );
    std::fs::remove_dir_all(ws).unwrap();
}

#[test]
fn lean_batch_keeps_failed_edits_visible_and_honors_disabled_commands() {
    for disabled in [false, true] {
        let ws = unique_temp_dir("ordered-batch-refusal");
        std::fs::write(ws.join("factor"), "old\n").unwrap();
        let (url, captured, server) = spawn_mock_openai_server(vec![
            openai_tool_call_sse("read", "read_file", &json!({"path":"factor"})),
            openai_batch_sse(&[
                (
                    "bad-edit",
                    "edit_file",
                    json!({"path":"factor","target":"absent","replacement":"fresh"}),
                ),
                (
                    "check",
                    "run_command",
                    json!({"command":"cat factor > observed && cat observed"}),
                ),
            ]),
            openai_text_sse("Edit failed."),
        ]);
        let mut cfg =
            StandaloneRunConfig::new(ws.clone(), "mock-coder".into(), url, "sk-test".into());
        cfg.auto_checkpoint = false;
        if disabled {
            cfg.disabled_tools.insert("run_command".into());
        }
        AgentRunner::new(cfg)
            .run_turn(
                &[Message::text(
                    Role::User,
                    "Change the factor and verify it.",
                )],
                None,
                None,
                &CancelToken::new(),
            )
            .unwrap();
        server.join().unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("factor")).unwrap(), "old\n");
        assert_eq!(ws.join("observed").exists(), !disabled);
        let requests = captured.lock().unwrap();
        assert_eq!(
            requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| tool_name(t) == "run_command"),
            !disabled
        );
        let receipts = requests[2]["messages"].as_array().unwrap();
        let receipt = |id: &str| {
            receipts
                .iter()
                .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
                .and_then(|m| m["content"].as_str())
                .expect("each call retains its own result")
        };
        let edit = receipt("bad-edit").to_lowercase();
        assert!(
            edit.contains("error") || edit.contains("not found"),
            "{edit}"
        );
        if disabled {
            assert!(receipt("check").to_lowercase().contains("disabled"));
        } else {
            assert_eq!(receipt("check"), "old\n");
        }
        std::fs::remove_dir_all(ws).unwrap();
    }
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
        lower.contains("unique") && lower.contains("edits") && lower.contains("unchanged"),
        "guide small, unambiguous batched changes without rewriting unchanged code"
    );
    assert!(
        lower.contains("read_file") && lower.contains("paths") && lower.contains("directly"),
        "when paths are known, start with a direct batch read"
    );
    assert!(
        lower.contains("required checks") && lower.contains("combine"),
        "consolidate verification without dropping required checks"
    );
    assert!(
        lower.contains("call sites") && lower.contains("small") && lower.contains("boundary"),
        "guide interface discovery and independent checks before large test runs"
    );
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

#[test]
fn every_outbound_tool_schema_and_response_format_has_zero_defs_or_refs() {
    use tofu_core_rs::schema::{has_schema_defs_or_refs, sanitize_wire_tools};
    use tofu_core_rs::tools_catalog::{gateway_schema, moonshot_schema};
    use tofu_core_rs::wire::prepare_request_json;

    // 1. Collect every built-in tool schema across static, browser, coordinator,
    //    gateway, and advertised role tool surfaces (internal `device_wait`,
    //    `coordinator_board`, `coordinator_report`, and `registry` builders are
    //    additionally audited directly in `engine::tools::tests`).
    let mut all_tools: Vec<Value> = all_tool_specifications_ref().values().cloned().collect();
    assert!(
        all_tools.len() > 50,
        "expected full built-in tool specification catalog, got {}",
        all_tools.len()
    );
    all_tools.push(gateway_schema::search_tools_schema());
    all_tools.push(gateway_schema::execute_schema(true));
    all_tools.push(gateway_schema::execute_schema(false));
    all_tools.push(gateway_schema::execute_tools_schema(true));
    all_tools.push(gateway_schema::execute_program_schema());

    for spec in &all_tools {
        let name = tool_name(spec);
        assert!(
            !has_schema_defs_or_refs(spec),
            "built-in tool '{name}' leaked $defs/definitions/$ref: {spec}"
        );
    }

    // 2. Synthetic Pydantic-style MCP tool schema with nested `$defs`, legacy `definitions`,
    //    `$ref`, and a self-referential cycle.
    let mcp_with_defs = json!({
        "type": "function",
        "function": {
            "name": "mcp__automationbench__complex_order",
            "description": "Create nested order.",
            "parameters": {
                "type": "object",
                "$defs": {
                    "Address": {
                        "type": "object",
                        "properties": {
                            "city": {"type": "string"},
                            "parent": {"$ref": "#/$defs/Address"}
                        },
                        "required": ["city"]
                    }
                },
                "definitions": {
                    "Priority": {"type": "string", "enum": ["low", "high"]}
                },
                "properties": {
                    "ship_to": {"$ref": "#/$defs/Address"},
                    "priority": {"$ref": "#/definitions/Priority"}
                },
                "required": ["ship_to"]
            }
        }
    });

    // 3. Every sanitizer / projector must eliminate 100% of `$defs`, `definitions`, `$ref`.
    let (sanitized_core, _isolated) =
        sanitize_wire_tools(std::slice::from_ref(&mcp_with_defs), "muse-ember-1.1")
            .expect("sanitize_wire_tools");
    assert!(!has_schema_defs_or_refs(&sanitized_core[0]));

    for kimi in [false, true] {
        let sanitized_gw =
            gateway_schema::sanitize_wire_tools(std::slice::from_ref(&mcp_with_defs), kimi);
        assert!(
            !has_schema_defs_or_refs(&sanitized_gw[0]),
            "gateway_schema::sanitize_wire_tools(kimi={kimi}) leaked $defs/$ref: {}",
            sanitized_gw[0]
        );
    }

    let mfjs = moonshot_schema::project_mfjs_schema(
        &mcp_with_defs["function"]["parameters"],
        "parameters",
    );
    assert!(
        !has_schema_defs_or_refs(&mfjs.schema),
        "project_mfjs_schema leaked $defs/$ref: {}",
        mfjs.schema
    );

    // 4. Full wire::prepare_request_json across all protocols with both MCP `$defs` tools
    //    AND `response_format` containing `$defs`/`$ref` (the exact live 400 failure vector).
    let response_format_with_defs = json!({
        "type": "json_schema",
        "json_schema": {
            "name": "audit_result",
            "strict": true,
            "schema": {
                "type": "object",
                "$defs": {
                    "Finding": {
                        "type": "object",
                        "properties": {
                            "severity": {"type": "string", "enum": ["info", "error"]},
                            "message": {"type": "string"}
                        },
                        "required": ["severity", "message"],
                        "additionalProperties": false
                    }
                },
                "properties": {
                    "findings": {"type": "array", "items": {"$ref": "#/$defs/Finding"}}
                },
                "required": ["findings"],
                "additionalProperties": false
            }
        }
    });

    let mut wire_tools = all_tools.clone();
    wire_tools.push(mcp_with_defs);

    for (protocol, model, base_url) in [
        ("openai", "muse-ember-1.1", "https://api.example.com/v1"),
        (
            "anthropic",
            "claude-sonnet-4-5",
            "https://api.anthropic.com/v1",
        ),
        ("responses", "gpt-5.2", "https://api.openai.com/v1"),
        (
            "gemini",
            "gemini-2.5-pro",
            "https://generativelanguage.googleapis.com/v1beta",
        ),
    ] {
        let body_extra = if protocol == "openai" {
            json!({ "response_format": response_format_with_defs })
        } else {
            json!({})
        };
        let req = json!({
            "protocol": protocol,
            "model": model,
            "base_url": base_url,
            "max_tokens": 1024,
            "api_key": "test-key",
            "messages": [{"role": "user", "content": "audit"}],
            "tools": wire_tools,
            "body_extra": body_extra,
        });
        let sealed = prepare_request_json(&req)
            .unwrap_or_else(|e| panic!("prepare_request_json failed for {protocol}: {e}"));
        let parsed: Value = serde_json::from_slice(&sealed.payload).expect("valid wire JSON");
        assert!(
            !has_schema_defs_or_refs(&parsed),
            "wire payload for protocol={protocol} leaked $defs/definitions/$ref: {}",
            String::from_utf8_lossy(&sealed.payload)
        );
        if protocol == "openai" {
            assert_eq!(
                parsed["response_format"]["json_schema"]["schema"]["properties"]["findings"]
                    ["items"]["properties"]["severity"]["enum"],
                json!(["info", "error"]),
                "response_format $ref must be losslessly inlined on the wire"
            );
        }
    }

    // Also verify `sanitize_body_response_schemas` compiles Anthropic `output_config.format`
    // and OpenAI Responses `text.format` schemas containing `$defs`/`$ref`.
    let mut multi_body = Map::new();
    multi_body.insert("response_format".into(), response_format_with_defs.clone());
    multi_body.insert(
        "output_config".into(),
        json!({
            "format": {
                "type": "json_schema",
                "schema": response_format_with_defs["json_schema"]["schema"]
            }
        }),
    );
    multi_body.insert(
        "text".into(),
        json!({
            "format": {
                "type": "json_schema",
                "name": "audit_result",
                "schema": response_format_with_defs["json_schema"]["schema"]
            }
        }),
    );
    tofu_core_rs::schema::sanitize_body_response_schemas(&mut multi_body);
    for (key, val) in &multi_body {
        assert!(
            !has_schema_defs_or_refs(val),
            "sanitize_body_response_schemas leaked $defs/$ref in {key}: {val}"
        );
    }
}

#[test]
fn search_tools_and_ptc_mcp_namespace_inventory_compact_ts_and_dedup() {
    let ws = unique_temp_dir("wave6-search-ptc");
    std::fs::write(ws.join("notes.txt"), "alpha=1\nbeta=2\n").expect("write notes");

    let mcp_catalog = vec![
        json!({
            "type": "function",
            "function": {
                "name": "mcp__automationbench__xero_create_bill",
                "description": "[MCP:automationbench] Create a bill (accounts payable invoice) in Xero.\n\nArgs:\n    contact_name: Supplier contact name (required).\n    status: DRAFT or AUTHORISED.\n\nReturns:\n    JSON string with created bill details.",
                "parameters": {
                    "type": "object",
                    "$defs": {
                        "Currency": {"type": "string", "enum": ["USD", "EUR", "GBP"]}
                    },
                    "properties": {
                        "contact_name": {"type": "string"},
                        "currency": {"anyOf": [{"$ref": "#/$defs/Currency"}, {"type": "null"}], "default": null},
                        "status": {"type": "string", "default": "DRAFT"},
                        "line_unit_amount": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null}
                    },
                    "required": ["contact_name"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "mcp__automationbench__xero_update_contact",
                "description": "[MCP:automationbench] Update an existing contact in Xero.\n\nArgs:\n    contact_id: Contact ID to update.\n    contact_status: ACTIVE, ARCHIVED, or GDPRREQUEST.\n\nReturns:\n    JSON string.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "contact_id": {"type": "string"},
                        "contact_status": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null}
                    },
                    "required": ["contact_id"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "mcp__automationbench__google_sheets_get_many_rows",
                "description": "[MCP:automationbench] Get multiple rows from a worksheet.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "spreadsheet": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null},
                        "range": {"type": "string", "default": "A:Z"},
                        "row_count": {"type": "integer", "default": 10}
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "mcp__github__list_issues",
                "description": "[MCP:github] List GitHub repository issues.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "repo": {"type": "string"},
                        "state": {"type": "string", "enum": ["open", "closed"], "default": "open"}
                    },
                    "required": ["repo"]
                }
            }
        }),
    ];

    let empty_map = Map::new();
    let empty_set = std::collections::HashSet::new();

    // 1. Bare MCP server alias, `mcp__<server>`, `mcp:<server>`, and `"mcp"` all match cleanly.
    for ns in [
        "automationbench",
        "mcp__automationbench",
        "mcp:automationbench",
        "mcp",
    ] {
        let res = search_executable_catalog(&SearchRequest {
            catalog: &mcp_catalog,
            query: "xero bill",
            namespace: ns,
            limit: Some(10),
            cursor: "",
            detail: "",
            include_schema: false,
            describe: "",
            namespace_by_name: &empty_map,
            search_text_by_name: &empty_map,
            contract_documents_by_name: &empty_map,
            visible_names: &empty_set,
            disclosed_names: &empty_set,
            execution_gateway: "execute",
            pre_resolved_alias: None,
        });
        let items = res["items"].as_array().expect("items array");
        assert!(
            items
                .iter()
                .any(|i| i["name"] == "mcp__automationbench__xero_create_bill"),
            "namespace={ns:?} must match automationbench tools: {res}"
        );
        assert_eq!(res["detail_level"], json!("compact"));
        assert!(
            items[0].get("arguments_schema").is_none(),
            "compact multi-tool search must omit raw arguments_schema bloat: {res}"
        );
        let sig = items[0]["signature"].as_str().expect("signature string");
        assert!(
            sig.contains("contact_name: string")
                && sig.contains("currency?: \"USD\" | \"EUR\" | \"GBP\"")
                && sig.contains("status?: string = \"DRAFT\"")
                && !sig.contains("| null")
                && !sig.contains("[MCP:automationbench]"),
            "compact TS signature must be lossless and clean: {sig}"
        );
        // Verify massive size reduction vs raw JSON Schema.
        let raw_bytes = serde_json::to_string(&mcp_catalog[0]).unwrap().len();
        let compact_bytes = serde_json::to_string(&items[0]).unwrap().len();
        assert!(
            compact_bytes * 2 < raw_bytes,
            "compact TS item ({compact_bytes} B) must be dramatically smaller than raw schema ({raw_bytes} B)"
        );
    }

    // 2. Unknown namespace surfaces `available_namespaces` and `available_mcp_servers`.
    let miss = search_executable_catalog(&SearchRequest {
        catalog: &mcp_catalog,
        query: "xero",
        namespace: "nonexistent_srv",
        limit: Some(5),
        cursor: "",
        detail: "",
        include_schema: false,
        describe: "",
        namespace_by_name: &empty_map,
        search_text_by_name: &empty_map,
        contract_documents_by_name: &empty_map,
        visible_names: &empty_set,
        disclosed_names: &empty_set,
        execution_gateway: "execute",
        pre_resolved_alias: None,
    });
    assert_eq!(miss["total"], json!(0));
    assert!(miss["available_mcp_servers"]
        .as_array()
        .is_some_and(|a| a.contains(&json!("automationbench")) && a.contains(&json!("github"))));

    // 3. Full MCP server inventory browse (`namespace` alone, bare server query,
    //    or server name + browse words like `"automationbench tools list"`).
    for (q, ns) in [
        ("", "automationbench"),
        ("automationbench", ""),
        ("mcp__automationbench", ""),
        ("automationbench", "mcp__automationbench"),
        ("automationbench tools list", "automationbench"),
    ] {
        let inv = search_executable_catalog(&SearchRequest {
            catalog: &mcp_catalog,
            query: q,
            namespace: ns,
            limit: None,
            cursor: "",
            detail: "",
            include_schema: false,
            describe: "",
            namespace_by_name: &empty_map,
            search_text_by_name: &empty_map,
            contract_documents_by_name: &empty_map,
            visible_names: &empty_set,
            disclosed_names: &empty_set,
            execution_gateway: "execute",
            pre_resolved_alias: None,
        });
        assert_eq!(
            inv["detail_level"],
            json!("inventory"),
            "q={q:?} ns={ns:?}: {inv}"
        );
        assert_eq!(inv["prefix"], json!("mcp__automationbench__"));
        assert_eq!(inv["total"], json!(3));
        assert_eq!(
            inv["tool_names"],
            json!([
                "google_sheets_get_many_rows",
                "xero_create_bill",
                "xero_update_contact"
            ])
        );
    }

    // 4. Multi-tool batch `describe` preserves docstring `Args:` notes and flags missing names.
    let batch_desc = search_executable_catalog(&SearchRequest {
        catalog: &mcp_catalog,
        query: "",
        namespace: "",
        limit: None,
        cursor: "",
        detail: "",
        include_schema: false,
        describe: "xero_create_bill, xero_update_contact, xero_delete_bill",
        namespace_by_name: &empty_map,
        search_text_by_name: &empty_map,
        contract_documents_by_name: &empty_map,
        visible_names: &empty_set,
        disclosed_names: &empty_set,
        execution_gateway: "execute",
        pre_resolved_alias: None,
    });
    assert_eq!(batch_desc["detail_level"], json!("describe"));
    assert_eq!(batch_desc["total"], json!(2));
    assert_eq!(batch_desc["missing_names"], json!(["xero_delete_bill"]));
    let update_item = batch_desc["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "mcp__automationbench__xero_update_contact")
        .expect("xero_update_contact in batch describe");
    assert!(
        update_item["notes"]
            .as_str()
            .is_some_and(|n| n.contains("ACTIVE, ARCHIVED, or GDPRREQUEST")),
        "batch describe must preserve docstring enum notes: {update_item}"
    );

    // 5. Exact single `describe` exposes full grammar-inlined JSON Schema with zero `$defs`/`$ref`.
    let single_desc = search_executable_catalog(&SearchRequest {
        catalog: &mcp_catalog,
        query: "",
        namespace: "",
        limit: None,
        cursor: "",
        detail: "",
        include_schema: false,
        describe: "xero_create_bill",
        namespace_by_name: &empty_map,
        search_text_by_name: &empty_map,
        contract_documents_by_name: &empty_map,
        visible_names: &empty_set,
        disclosed_names: &empty_set,
        execution_gateway: "execute",
        pre_resolved_alias: None,
    });
    let full_schema = &single_desc["items"][0]["arguments_schema"];
    assert!(
        full_schema.is_object(),
        "single describe must return arguments_schema: {single_desc}"
    );
    assert!(
        !tofu_core_rs::schema::has_schema_defs_or_refs(full_schema),
        "single describe arguments_schema must be grammar-inlined: {full_schema}"
    );

    // 6. ProductionToolPort: concurrent parallel `search_tools` deduplicates cleanly,
    //    AND JS PTC `execute` supports `catalog.search(...)` + `tools.invoke(...)` without
    //    leaking raw child call outputs into the LLM tool result.
    let mut catalog_with_read = mcp_catalog.clone();
    catalog_with_read.push(all_tool_specifications_ref()["read_file"].clone());
    let proj = tofu_core_rs::engine::tools::surface::reconcile_turn_tool_surface_with_deferred(
        vec![all_tool_specifications_ref()["read_file"].clone()],
        &mcp_catalog,
        &Map::new(),
        7,
        "conv-wave6-ptc",
        0,
        None,
        &[],
    );
    let port = Arc::new(
        ProductionToolPort::new(ws.clone(), 7, "t-wave6", None, None)
            .with_lifecycle_projection(&proj, &[]),
    );
    let cancel = CancelToken::new();

    // Concurrent parallel searches for overlapping query must emit each tool signature once.
    let handles: Vec<_> = (0..4)
        .map(|i| {
            let p = Arc::clone(&port);
            let c = cancel.clone();
            thread::spawn(move || {
                let run = p.run(
                    &ToolCall {
                        id: format!("par-search-{i}"),
                        name: "search_tools".into(),
                        arguments: json!({"query": "xero", "namespace": "automationbench"})
                            .to_string(),
                    },
                    &c,
                );
                match run {
                    ToolRun::Finished {
                        output,
                        is_error: false,
                    } => serde_json::from_str::<Value>(&output).expect("valid search json"),
                    other => panic!("unexpected search result: {other:?}"),
                }
            })
        })
        .collect();
    let results: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let total_emitted: usize = results
        .iter()
        .map(|r| r["items"].as_array().map_or(0, Vec::len))
        .sum();
    assert_eq!(
        total_emitted, 2,
        "4 concurrent overlapping search_tools calls must emit the 2 xero tools exactly once total: {results:?}"
    );
    assert!(
        results
            .iter()
            .any(|r| r["already_disclosed_matches"].as_array().is_some_and(|a| !a.is_empty())),
        "subsequent concurrent searches must report already_disclosed_matches instead of empty confusion: {results:?}"
    );

    // JS PTC `execute`: discover inventory + describe + read file in ONE script, and
    // verify raw `childCalls` output NEVER leaks into the LLM `role: tool` payload.
    let ptc_script = r#"
const inv = await catalog.search("automationbench");
const described = await catalog.search(["xero_create_bill", "xero_update_contact"]);
const raw = await tools.invoke("read_file", { path: "notes.txt" });
return {
  serverTools: inv.tool_names.length,
  describedCount: described.items.length,
  hasAlpha: String(raw).includes("alpha=1"),
};
"#;
    let ToolRun::Finished {
        output: ptc_out,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "ptc-wave6".into(),
            name: "execute".into(),
            arguments: json!({"input": ptc_script}).to_string(),
        },
        &cancel,
    )
    else {
        panic!("PTC execute failed");
    };
    let ptc_json: Value = serde_json::from_str(&ptc_out).expect("valid PTC output JSON");
    assert_eq!(ptc_json["status"], json!("ok"), "{ptc_json}");
    assert_eq!(ptc_json["result"]["serverTools"], json!(3), "{ptc_json}");
    assert_eq!(ptc_json["result"]["describedCount"], json!(2), "{ptc_json}");
    assert_eq!(ptc_json["result"]["hasAlpha"], json!(true), "{ptc_json}");
    assert!(
        ptc_json.get("childCalls").is_none() && !ptc_out.contains("beta=2"),
        "JS PTC model-facing output must NOT leak raw unfiltered childCalls output: {ptc_out}"
    );

    // A computed name must go through the same child bridge on the first try.
    let ToolRun::Finished {
        output: indexed_out,
        is_error: false,
    } = port.run(
        &ToolCall {
            id: "ptc-indexed".into(),
            name: "execute".into(),
            arguments: json!({"input": r#"
                const name = "read_file";
                const raw = await tools[name]({path: "notes.txt"});
                return String(raw).includes("alpha=1");
            "#})
            .to_string(),
        },
        &cancel,
    )
    else {
        panic!("expected the computed call to succeed");
    };
    let indexed: Value = serde_json::from_str(&indexed_out).expect("valid result JSON");
    assert_eq!(indexed["result"], true, "{indexed}");
    assert_eq!(indexed["stats"]["tool_calls"], 1);
    assert!(indexed.get("hint").is_none());
    assert!(indexed.get("childCalls").is_none() && !indexed_out.contains("beta=2"));

    // 7. System prompt omits coding-agent instructions when all local coding tools are disabled.
    let mut saas_cfg = Map::new();
    saas_cfg.insert("workspace".into(), json!(ws.to_string_lossy().to_string()));
    saas_cfg.insert("presentationSurface".into(), json!("headless"));
    saas_cfg.insert(
        "systemPrompt".into(),
        json!("You are a workflow automation agent."),
    );
    saas_cfg.insert(
        "disabledTools".into(),
        json!(["read_file", "write_file", "edit_file"]),
    );
    saas_cfg.insert("code_exec_enabled".into(), json!(false));
    let saas_prompt =
        compose_system_prompt(SessionRole::Unspecified, &saas_cfg, None, &[]).expect("saas prompt");
    assert!(
        !saas_prompt.contains("software engineering agent") && !saas_prompt.contains("edit_file"),
        "disabled local coding tools must not inject coding prompt: {saas_prompt}"
    );
    assert!(saas_prompt.contains("workflow automation agent"));

    // Secondary web_search / web_fetch tools must ALSO stay deferred off Turn-1 wire
    // on pure SaaS / MCP workspace sessions where local coding tools are disabled.
    let saas_opts = ToolSurfaceOptions {
        role: SessionRole::Unspecified,
        config: &saas_cfg,
        ledger_active: true,
        can_write_worker: false,
        has_git_workspace: false,
        conversation_input_allowed: false,
        has_project_workspace: true,
        mcp_tools: &mcp_catalog,
    };
    let saas_proj = resolve_turn_tool_surface(
        Vec::new(),
        &saas_opts,
        ToolProfile::Full,
        SurfaceProfile::Headless,
        false,
        1,
        "conv-saas-mcp",
        0,
        None,
        &[],
    );
    let saas_wire_names: Vec<&str> = saas_proj.wire_tools.iter().map(tool_name).collect();
    assert!(
        !saas_wire_names.contains(&"web_search") && !saas_wire_names.contains(&"web_fetch"),
        "pure MCP workspace session must keep web_search/web_fetch deferred off Turn-1 wire: {saas_wire_names:?}"
    );
    let saas_exec_names: Vec<&str> = saas_proj.executable_catalog.iter().map(tool_name).collect();
    for noisy in [
        "browser_navigate",
        "browser_site",
        "browser_snapshot",
        "todo_list",
        "conversation_tail",
        "web_search",
        "web_fetch",
    ] {
        assert!(
            !saas_exec_names.contains(&noisy),
            "pure headless MCP session must not pollute search catalog with {noisy}: {saas_exec_names:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn headless_run_session_persists_layer4_meta_before_user_without_duplicating_user_and_resumes_prefix(
) {
    let ws = unique_temp_dir("run-session-layer4");
    let session_path = ws.join("session.jsonl");
    std::fs::write(ws.join("note.txt"), "NOTE_TOOL_BODY\n").unwrap();
    let pm = ProjectMemoryStore::new(&ws);
    pm.update_state(
        UpdateStateRequest {
            expected_revision: None,
            objective: Some("keep TURN1_RUN_STATE marker".into()),
            active_focus: None,
            open_threads: None,
            blockers: None,
            recent_milestones: None,
            compaction_snapshot: None,
        },
        ActorClass::Owner,
    )
    .unwrap();

    let (base_url, captured, server) = spawn_mock_openai_server(vec![
        // Turn 1 round 1: tool call (exercises assistant tool-call + tool-result tail persistence).
        openai_tool_call_sse("call_read_note", "read_file", &json!({"path": "note.txt"})),
        // Turn 1 round 2: final answer.
        openai_text_sse("First run reply."),
        // Turn 2 round 1: final answer.
        openai_text_sse("Second run reply."),
    ]);
    std::env::set_var("TOFU_TEST_RUN_SESSION_KEY", "sk-test-run-session");
    let run_turn = |prompt: &str| {
        run_headless_cli_code(&[
            "-p".into(),
            prompt.into(),
            "--cwd".into(),
            ws.to_string_lossy().into_owned(),
            "--model".into(),
            "mock-coder".into(),
            "--provider-url".into(),
            format!("{base_url}/v1"),
            "--api-key-env".into(),
            "TOFU_TEST_RUN_SESSION_KEY".into(),
            "--profile".into(),
            "coding".into(),
            "--no-hooks".into(),
            "--session".into(),
            session_path.to_string_lossy().into_owned(),
        ])
    };
    assert_eq!(run_turn("First run prompt"), 0, "turn 1 exits 0");

    let after_turn1 = JsonlTreeSession::load(session_path.clone())
        .expect("reload session after turn 1")
        .active_branch_messages();
    assert_eq!(
        after_turn1.len(),
        5,
        "session must hold [layer4 meta, user, assistant(tool_call), tool_result, assistant]: {:?}",
        after_turn1
    );
    assert!(
        after_turn1[0].role == Role::User
            && after_turn1[0].is_meta
            && after_turn1[0].content.starts_with("<system_turn_context")
            && after_turn1[0].content.contains("TURN1_RUN_STATE"),
        "Layer-4 meta must be persisted FIRST: {:?}",
        after_turn1[0]
    );
    assert_eq!(after_turn1[1].role, Role::User);
    assert!(!after_turn1[1].is_meta);
    assert_eq!(after_turn1[1].content, "First run prompt");
    assert_eq!(after_turn1[2].role, Role::Assistant);
    assert_eq!(
        after_turn1[2].tool_calls.first().map(|c| c.name.as_str()),
        Some("read_file"),
        "assistant tool-call message must persist in order after user: {:?}",
        after_turn1[2]
    );
    assert_eq!(after_turn1[3].role, Role::Tool);
    assert!(
        after_turn1[3].content.contains("NOTE_TOOL_BODY"),
        "tool result message must persist after assistant tool call: {:?}",
        after_turn1[3]
    );
    assert_eq!(after_turn1[4].role, Role::Assistant);
    assert_eq!(after_turn1[4].content, "First run reply.");
    assert_eq!(
        after_turn1
            .iter()
            .filter(|m| !m.is_meta && m.content == "First run prompt")
            .count(),
        1,
        "user prompt must be persisted exactly once (no duplicate): {:?}",
        after_turn1
    );
    let meta1_content = after_turn1[0].content.clone();

    // Fresh state for Turn 2; resume the same JSONL session.
    let rev = pm.read_state().unwrap().revision;
    pm.update_state(
        UpdateStateRequest {
            expected_revision: Some(rev),
            objective: Some("keep TURN2_RUN_STATE marker".into()),
            active_focus: None,
            open_threads: None,
            blockers: None,
            recent_milestones: None,
            compaction_snapshot: None,
        },
        ActorClass::Owner,
    )
    .unwrap();
    assert_eq!(run_turn("Second run prompt"), 0, "turn 2 exits 0");
    server.join().expect("mock provider finished");

    let after_turn2 = JsonlTreeSession::load(session_path.clone())
        .expect("reload session after turn 2")
        .active_branch_messages();
    let shape: Vec<(bool, String)> = after_turn2
        .iter()
        .map(|m| (m.is_meta, m.content.clone()))
        .collect();
    assert_eq!(
        after_turn2.len(),
        8,
        "session must hold turn1 [meta,user,assistant_tool,tool,assistant] + turn2 [meta,user,assistant]: {shape:?}"
    );
    assert!(after_turn2[0].is_meta && after_turn2[0].content == meta1_content);
    assert!(!after_turn2[1].is_meta && after_turn2[1].content == "First run prompt");
    assert!(!after_turn2[2].is_meta && after_turn2[2].role == Role::Assistant);
    assert!(!after_turn2[3].is_meta && after_turn2[3].role == Role::Tool);
    assert!(!after_turn2[4].is_meta && after_turn2[4].content == "First run reply.");
    assert!(
        after_turn2[5].is_meta
            && after_turn2[5].content.starts_with("<system_turn_context")
            && after_turn2[5].content.contains("TURN2_RUN_STATE"),
        "turn 2 fresh Layer-4 meta must precede its user message: {:?}",
        after_turn2[5]
    );
    assert!(!after_turn2[6].is_meta && after_turn2[6].content == "Second run prompt");
    assert!(!after_turn2[7].is_meta && after_turn2[7].content == "Second run reply.");
    assert_eq!(
        after_turn2
            .iter()
            .filter(|m| !m.is_meta && m.content == "Second run prompt")
            .count(),
        1,
        "second prompt must appear once: {shape:?}"
    );

    // Wire requests match the persisted order: meta+user coalesced at the tail,
    // and Turn 2's request extends Turn 1's exact sent prefix.
    let reqs = captured.lock().unwrap();
    assert_eq!(
        reqs.len(),
        3,
        "expected 2 rounds in Turn 1 + 1 round in Turn 2"
    );
    let m1_round1 = reqs[0]["messages"].as_array().unwrap();
    let m1_round2 = reqs[1]["messages"].as_array().unwrap();
    let m2 = reqs[2]["messages"].as_array().unwrap();
    let turn1_user = m1_round1
        .last()
        .and_then(|m| m["content"].as_str())
        .unwrap();
    assert!(
        turn1_user.starts_with("<system_turn_context") && turn1_user.ends_with("First run prompt"),
        "Turn 1 wire user must carry layer4 before prompt: {turn1_user}"
    );
    assert!(
        m1_round2.len() > m1_round1.len() && m1_round2[..m1_round1.len()] == m1_round1[..],
        "Turn 1 round 2 must extend round 1's exact prefix with assistant tool-call + tool result: m1={m1_round1:?} round2={m1_round2:?}"
    );
    assert!(
        m2.len() > m1_round2.len() && m2[..m1_round2.len()] == m1_round2[..],
        "Turn 2 wire prompt must extend Turn 1 round 2's exact sent prefix: round2={m1_round2:?} m2={m2:?}"
    );
    let turn2_wire = serde_json::to_string(m2).unwrap();
    assert!(
        turn2_wire.contains("TURN1_RUN_STATE") && turn2_wire.contains("TURN2_RUN_STATE"),
        "Turn 2 wire must replay Turn 1 meta and append latest meta: {turn2_wire}"
    );
    let m2_user = m2.last().and_then(|m| m["content"].as_str()).unwrap();
    assert!(
        m2_user.starts_with("<system_turn_context") && m2_user.ends_with("Second run prompt"),
        "Turn 2 wire tail must be fresh layer4 + current prompt: {m2_user}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn interactive_web_coding_wire_contract_and_turn2_prefix_stability() {
    let ws = unique_temp_dir("interactive-web-cli-grade");
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::write(ws.join(".git/HEAD"), "ref: refs/heads/feat/wave2-spec\n").unwrap();
    std::fs::write(ws.join("AGENTS.md"), "# Workspace Rules\nRun tests.\n").unwrap();

    let mut cfg = Map::new();
    cfg.insert("workspace".into(), json!(ws.to_string_lossy()));
    cfg.insert("savedConversation".into(), json!(true));
    cfg.insert("presentationSurface".into(), json!("interactive_web"));

    let opts = ToolSurfaceOptions {
        role: SessionRole::Unspecified,
        config: &cfg,
        ledger_active: false,
        can_write_worker: true,
        has_git_workspace: true,
        conversation_input_allowed: true,
        has_project_workspace: true,
        mcp_tools: &[],
    };

    // 1. Hot Round-0 wire exposes `todo_write` directly while keeping `todo_list` deferred.
    let proj = resolve_turn_tool_surface(
        Vec::new(),
        &opts,
        ToolProfile::Full,
        SurfaceProfile::InteractiveWeb,
        false,
        1,
        "conv-interactive-web",
        0,
        None,
        &[],
    );
    let wire_names: Vec<&str> = proj.wire_tools.iter().map(tool_name).collect();
    assert!(
        wire_names.contains(&"todo_write"),
        "InteractiveWeb workspace must expose hot todo_write on Round-0 wire: {wire_names:?}"
    );
    assert!(
        !wire_names.contains(&"todo_list"),
        "todo_list should stay deferred while todo_write is hot: {wire_names:?}"
    );

    // 2. Turn 1 Layer-1 system prompt carries the engineering contract + frozen `<workspace_git>`.
    let input_t1 = Layer1AssemblyInput {
        storage_client: None,
        owner_user_id: 1,
        conversation_id: "conv-interactive-web",
        compaction_epoch: 0,
        attempt_id: "att-1",
        role: SessionRole::Unspecified,
        profile: ToolProfile::Full,
        config: &cfg,
        data_root: None,
        workspace: Some(&ws),
        include_resource_context: false,
        colab_execution_available: false,
        resource_charter: None,
        preloaded_routing_authority: None,
        precomputed_stable_ctx: None,
        precomputed_resource_ctx: None,
        preloaded_layer1_snapshot: Some(None),
    };
    let l1_t1 = assemble_layer1_system_prompt(&input_t1).expect("Turn 1 Layer-1 prompt");
    assert!(
        l1_t1.contains("read_file") && l1_t1.contains("edit_file") && l1_t1.contains("todo_write"),
        "InteractiveWeb workspace Layer-1 must carry the engineering operating contract: {l1_t1}"
    );
    assert!(
        l1_t1.contains("<workspace_git>") && l1_t1.contains("branch=feat/wave2-spec"),
        "InteractiveWeb workspace Layer-1 must carry zero-subprocess <workspace_git>: {l1_t1}"
    );

    // Extract the static suffix frozen into `session_layer1_prefix_v1` at Turn 1 and mutate
    // `.git/HEAD` on disk to simulate a mid-conversation branch switch.
    let base = compose_system_prompt(SessionRole::Unspecified, &cfg, None, &[])
        .expect("InteractiveWeb workspace base system prompt");
    let frozen_static = l1_t1
        .strip_prefix(&base)
        .expect("Layer-1 prompt begins with canonical base prompt")
        .trim_start_matches('\n')
        .to_owned();
    std::fs::write(ws.join(".git/HEAD"), "ref: refs/heads/mutated-mid-turn\n").unwrap();

    // 3. Turn 2 with frozen Layer-1 snapshot stays 100% byte-identical for KV-cache stability.
    let input_t2 = Layer1AssemblyInput {
        preloaded_layer1_snapshot: Some(Some((
            "u1:conv-interactive-web:pfull".to_owned(),
            frozen_static,
        ))),
        attempt_id: "att-2",
        ..input_t1
    };
    let l1_t2 = assemble_layer1_system_prompt(&input_t2).expect("Turn 2 Layer-1 prompt");
    assert_eq!(
        l1_t1, l1_t2,
        "Turn 2 Layer-1 system prompt must stay byte-identical across mid-turn git HEAD changes"
    );

    // 4. Non-workspace InteractiveWeb chat receives grounding contract without coding/git blocks.
    let mut chat_cfg = Map::new();
    chat_cfg.insert("presentationSurface".into(), json!("interactive_web"));
    let chat_base = compose_system_prompt(SessionRole::Unspecified, &chat_cfg, None, &[])
        .expect("non-workspace InteractiveWeb grounding prompt");
    assert!(
        chat_base.contains("never fabricate") && !chat_base.contains("<workspace_git>"),
        "non-workspace InteractiveWeb must receive grounding contract without workspace_git: {chat_base}"
    );

    let _ = std::fs::remove_dir_all(&ws);
}
