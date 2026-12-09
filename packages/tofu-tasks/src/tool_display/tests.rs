use std::collections::HashSet;

use serde_json::{json, Value};

use super::{
    format_tool_result, format_tool_start, mint_program_call_id, parse_namespaced_mcp_name,
    short_url, tool_attention_kind,
};

#[test]
fn execute_gateways_set_hidden_adapter_and_never_echo_bare_execute() {
    let prog = format_tool_start(
        "execute",
        &json!({"input": "const x = await tools.invoke('read_files', {}); return x;"}),
    );
    assert_eq!(prog.query, "Programmatic tool call");
    assert_eq!(
        prog.extra_fields.get("_hiddenToolAdapter"),
        Some(&json!(true))
    );
    assert_eq!(prog.attention_kind, "important");

    let prog_legacy = format_tool_start("execute_program", &json!({"code": "return 1;"}));
    assert_eq!(prog_legacy.query, "Programmatic tool call");
    assert_eq!(
        prog_legacy.extra_fields.get("_hiddenToolAdapter"),
        Some(&json!(true))
    );

    let batch_unified = format_tool_start(
        "execute",
        &json!({
            "input": r#"{"calls":[{"name":"read_files","arguments":{}},{"name":"grep_search","arguments":{}}]}"#
        }),
    );
    assert_eq!(batch_unified.query, "Tool batch: read_files, grep_search");
    assert_eq!(
        batch_unified.extra_fields.get("_hiddenToolAdapter"),
        Some(&json!(true))
    );

    let batch_many = format_tool_start(
        "execute_tools",
        &json!({
            "calls": [
                {"name": "a"},
                {"name": "b"},
                {"name": "c"},
                {"name": "d"}
            ]
        }),
    );
    assert_eq!(batch_many.query, "Tool batch: a, b, c +1 more");
    assert_eq!(
        batch_many.extra_fields.get("_hiddenToolAdapter"),
        Some(&json!(true))
    );
}

#[test]
fn search_tools_start_and_result_card_metadata() {
    let start = format_tool_start(
        "search_tools",
        &json!({"query": "browser screenshot", "namespace": "browser"}),
    );
    assert_eq!(
        start.query,
        "Search tools: \"browser screenshot\" (browser)"
    );
    assert_eq!(start.attention_kind, "routine");

    let ns_only = format_tool_start("search_tools", &json!({"namespace": "paper"}));
    assert_eq!(ns_only.query, "Search tools: paper");

    let output = json!({
        "status": "ok",
        "total": 2,
        "next_cursor": "cur_2",
        "fail_open": false,
        "items": [{
            "name": "browser_screenshot",
            "namespace": "browser",
            "summary": "Capture a screenshot",
            "score": 0.95,
            "arguments_schema": {
                "properties": {
                    "fullPage": {"type": "boolean"},
                    "tabId": {"type": ["integer", "null"]}
                },
                "required": ["tabId"]
            }
        }],
        "capability_availability": [{
            "namespace": "desktop",
            "reason_code": "environment_capability_missing",
            "message": "Desktop offline",
            "recovery_hint": "Start the desktop bridge"
        }]
    })
    .to_string();
    let res = format_tool_result("search_tools", &json!({}), &output, false);
    let rows = res.results.expect("search_tools results");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["type"], "tool_catalog_match");
    assert_eq!(rows[0]["toolName"], "browser_screenshot");
    assert_eq!(rows[0]["title"], "browser_screenshot");
    assert_eq!(rows[0]["namespace"], "browser");
    assert_eq!(rows[0]["snippet"], "Capture a screenshot");
    assert_eq!(rows[0]["arguments"].as_array().unwrap().len(), 2);
    assert_eq!(rows[1]["type"], "tool_catalog_availability");
    assert_eq!(rows[1]["reasonCode"], "environment_capability_missing");
    assert_eq!(res.extra_fields["toolSearchTotal"], json!(2));
    assert_eq!(res.extra_fields["toolSearchNextCursor"], json!("cur_2"));
    assert_eq!(res.extra_fields["toolSearchFailOpen"], json!(false));
}

#[test]
fn project_fs_and_git_tools_format_cleanly() {
    let rf = format_tool_start(
        "read_files",
        &json!({
            "reads": [
                {"path": "a/foo.rs", "start_line": 10, "end_line": 5},
                {"path": "b/foo.rs"}
            ]
        }),
    );
    assert_eq!(rf.query, "Read 2 files: a/foo.rs L5-10; b/foo.rs");
    assert_eq!(rf.attention_kind, "routine");

    let single_rf = format_tool_start(
        "read_file",
        &json!({"path": "src/lib.rs", "start_line": 1, "end_line": 40}),
    );
    assert_eq!(single_rf.query, "Read src/lib.rs L1-40");

    let edit = format_tool_start(
        "edit_file",
        &json!({"path": "x.rs", "description": "fix bug", "edits": [{"anchor": "a", "content": "b"}]}),
    );
    assert_eq!(edit.query, "Edit x.rs — fix bug");
    assert_eq!(edit.attention_kind, "important");

    assert_eq!(
        format_tool_start("move_file", &json!({"from": "a.rs", "to": "b.rs"})).query,
        "Move a.rs → b.rs"
    );
    assert_eq!(
        format_tool_start("delete_file", &json!({"path": "old.rs"})).query,
        "Delete old.rs"
    );
    assert_eq!(
        format_tool_start(
            "apply_patch",
            &json!({"patch": "*** Begin Patch\n*** Update File: src/main.rs\n@@\n"})
        )
        .query,
        "Apply patch: src/main.rs"
    );
    assert_eq!(
        format_tool_start("git_diff", &json!({"staged": true, "path": "Cargo.toml"})).query,
        "Git diff --staged: Cargo.toml"
    );
    assert_eq!(
        format_tool_start("repo_map", &json!({"path": "packages/tofu-tasks"})).query,
        "Repo map: packages/tofu-tasks"
    );
    assert_eq!(
        format_tool_start(
            "code_symbols",
            &json!({"query": "ToolStartDisplay", "path": "packages/tofu-tasks"})
        )
        .query,
        "Code symbols: ToolStartDisplay in packages/tofu-tasks"
    );
}

#[test]
fn command_tools_start_and_result_parsing() {
    let with_desc = format_tool_start(
        "run_command",
        &json!({"command": "cargo test", "description": "Run unit tests"}),
    );
    assert_eq!(with_desc.query, "Run unit tests");

    let without_desc = format_tool_start("run_command", &json!({"command": "git status -sb"}));
    assert_eq!(without_desc.query, "$ git status -sb");

    let poll = format_tool_start("poll", &json!({"id": "bg_abcdef012345", "wait_s": 10}));
    assert_eq!(poll.query, "Poll: bg_abcdef012345 (wait)");
    assert_eq!(poll.attention_kind, "routine");

    let ok_res = format_tool_result(
        "run_command",
        &json!({"command": "echo hi", "description": "Print greeting"}),
        "$ echo hi\nhi\n[exit code: 0]",
        false,
    );
    let meta = &ok_res.results.unwrap()[0];
    assert_eq!(meta["command"], "echo hi");
    assert_eq!(meta["description"], "Print greeting");
    assert_eq!(meta["exitCode"], json!(0));
    assert_eq!(meta["timedOut"], json!(false));
    assert_eq!(meta["interrupted"], json!(false));
    assert_eq!(meta["backgrounded"], json!(false));
    assert_eq!(meta["badge"], "exit 0");

    let timeout_res = format_tool_result(
        "run_command",
        &json!({"command": "sleep 99"}),
        "$ sleep 99\n[exit code: -1]\n[outcome: {\"timed_out\":true,\"cancelled\":false}]",
        true,
    );
    let tmeta = &timeout_res.results.unwrap()[0];
    assert_eq!(tmeta["timedOut"], json!(true));
    assert_eq!(tmeta["exitCode"], "timeout");
    assert_eq!(tmeta["badge"], "timeout");

    let bg_res = format_tool_result(
        "run_command",
        &json!({"command": "cargo build"}),
        "$ cargo build\n[backgrounded: command_id=bg_0123456789ab pid=4242]",
        false,
    );
    let bmeta = &bg_res.results.unwrap()[0];
    assert_eq!(bmeta["backgrounded"], json!(true));
    assert_eq!(bmeta["exitCode"], "background");
    assert_eq!(bmeta["backgroundCommandId"], "bg_0123456789ab");
    assert_eq!(bmeta["badge"], "background");
}

#[test]
fn web_browser_mcp_and_generic_fallback() {
    assert_eq!(
        short_url("https://github.com/org/repo/", 60),
        "github.com/org/repo"
    );

    let ws = format_tool_start(
        "web_search",
        &json!({"queries": [{"query": "rust"}, {"query": "wasm"}]}),
    );
    assert_eq!(ws.query, "2 searches:\n• rust\n• wasm");
    assert_eq!(ws.extra_fields["_batchQueries"], json!(["rust", "wasm"]));

    let wf = format_tool_start(
        "fetch_url",
        &json!({"urls": ["https://a.example/x", "https://b.example/y"]}),
    );
    assert_eq!(
        wf.query,
        "2 URLs:\n• https://a.example/x\n• https://b.example/y"
    );
    assert_eq!(
        wf.extra_fields["_batchUrls"],
        json!(["https://a.example/x", "https://b.example/y"])
    );

    let br = format_tool_start(
        "browser_click",
        &json!({"tabId": 3, "_tab_title": "Docs", "text": "Submit"}),
    );
    assert_eq!(br.query, "Click \"Docs\": Submit");
    assert_eq!(br.attention_kind, "important");

    assert_eq!(
        parse_namespaced_mcp_name("mcp__github__list_issues"),
        Some(("github".to_string(), "list_issues".to_string()))
    );
    let mcp = format_tool_start(
        "mcp__overleaf__search_tex",
        &json!({
            "file_path": "main.tex",
            "section_title": "Introduction",
            "project_id": "69f21000000000000000cca7",
            "regex": "foo.*bar",
            "dry_run": true
        }),
    );
    assert_eq!(
        mcp.query,
        "overleaf/search_tex — main.tex › Introduction · /foo.*bar/ · dry-run @ 69f21…cca7"
    );

    // Generic fallback never dumps raw JSON or returns empty
    let fb = format_tool_start(
        "custom_widget_sync",
        &json!({"nested": {"a": 1}, "topic": "quarterly metrics"}),
    );
    assert_eq!(fb.query, "Custom widget sync: quarterly metrics");
    assert!(!fb.query.contains('{'));

    let fb_empty = format_tool_start("custom_ping", &json!({}));
    assert_eq!(fb_empty.query, "Custom ping");
}

#[test]
fn rich_result_cards_for_write_web_todo_spawn_and_gateway() {
    let gw = format_tool_result("execute", &json!({"input": "return 1;"}), "{}", true);
    assert_eq!(gw.results.as_ref().unwrap()[0]["type"], "tool_gateway");
    assert_eq!(
        gw.results.as_ref().unwrap()[0]["badge"],
        "tool gateway error"
    );

    let wr = format_tool_result(
        "edit_file",
        &json!({"path": "src/lib.rs"}),
        "[0] OK src/lib.rs\n[1] FAIL src/lib.rs [match-not-found]: missing",
        true,
    );
    let wmeta = &wr.results.unwrap()[0];
    assert_eq!(wmeta["writeOk"], json!(false));
    assert_eq!(wmeta["path"], "src/lib.rs");
    assert_eq!(wmeta["badge"], "1/2 edits");
    assert_eq!(wmeta["editSummaries"].as_array().unwrap().len(), 2);

    let web_json = json!([
        {"title": "Rust", "url": "https://rust-lang.org", "snippet": "Fast", "source": "ddg"}
    ])
    .to_string();
    let web_res = format_tool_result("web_search", &json!({}), &web_json, false);
    assert_eq!(web_res.results.as_ref().unwrap()[0]["title"], "Rust");
    assert_eq!(
        format_tool_result("web_search", &json!({}), "plain text output", false).results,
        None
    );

    let todo_res = format_tool_result(
        "todo_write",
        &json!({
            "todos": [
                {"content": "Step 1", "status": "completed"},
                {"content": "Step 2", "status": "in_progress"}
            ],
            "explanation": "Halfway there"
        }),
        "Checklist updated",
        false,
    );
    let tmeta = &todo_res.results.unwrap()[0];
    assert_eq!(tmeta["todos"].as_array().unwrap().len(), 2);
    assert_eq!(tmeta["todoExplanation"], "Halfway there");
    assert_eq!(tmeta["badge"], "1/2");

    let spawn_res = format_tool_result(
        "spawn_agents",
        &json!({}),
        &json!({"status": "async_launched", "swarm_run_id": "run_9", "agents": [{"id": "a1"}]})
            .to_string(),
        false,
    );
    assert_eq!(spawn_res.extra_fields["_swarmRunId"], "run_9");
    assert_eq!(
        spawn_res.results.as_ref().unwrap()[0]["swarm_run_id"],
        "run_9"
    );

    let other = format_tool_result("read_files", &json!({}), "file body", false);
    assert!(other.results.is_none());
    assert!(other.query_override.is_none());
    assert!(other.extra_fields.is_empty());
}

#[test]
fn mint_program_call_id_matches_frontend_local_alias_contract() {
    let mut used = HashSet::new();
    assert_eq!(mint_program_call_id(" call_abc ", &mut used), "call_abc");
    assert_eq!(
        mint_program_call_id("call_abc", &mut used),
        "call_abc__tofu_local_1"
    );
    assert_eq!(
        mint_program_call_id("call_abc", &mut used),
        "call_abc__tofu_local_2"
    );

    let mut used_empty = HashSet::new();
    assert_eq!(mint_program_call_id("   ", &mut used_empty), "program");
    assert_eq!(
        mint_program_call_id("", &mut used_empty),
        "program__tofu_local_1"
    );

    let long_id = "x".repeat(120);
    let mut used_long = HashSet::new();
    let minted = mint_program_call_id(&long_id, &mut used_long);
    assert_eq!(minted.chars().count(), 80);
    assert_eq!(
        mint_program_call_id(&long_id, &mut used_long),
        format!("{minted}__tofu_local_1")
    );
}

#[test]
fn attention_kind_covers_interactive_routine_and_important() {
    assert_eq!(tool_attention_kind("ask_human"), "interactive");
    assert_eq!(tool_attention_kind("request_approval"), "interactive");
    assert_eq!(tool_attention_kind("read_files"), "routine");
    assert_eq!(tool_attention_kind("search_tools"), "routine");
    assert_eq!(tool_attention_kind("cinema_cost_quote"), "routine");
    assert_eq!(tool_attention_kind("write_file"), "important");
    assert_eq!(tool_attention_kind("run_command"), "important");
    assert_eq!(tool_attention_kind("execute"), "important");
    assert_eq!(tool_attention_kind("unknown_future_tool"), "important");
    assert_eq!(
        format_tool_start("cinema_render_cutlist", &json!({"output": "out/final.mp4"})).query,
        "Render cutlist: final.mp4"
    );
    assert_eq!(
        format_tool_start("resource_query", &json!({"query": "workspaces"})).query,
        "Query resources: workspaces"
    );
}

#[test]
fn stringified_json_args_are_parsed_gracefully() {
    let start = format_tool_start(
        "read_file",
        &Value::String(r#"{"path":"src/main.rs"}"#.into()),
    );
    assert_eq!(start.query, "Read src/main.rs");
}
