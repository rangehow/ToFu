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
fn search_tools_parses_compact_ts_signatures_and_namespace_inventory() {
    // 1. Default compact TS signature output (no `arguments_schema` / `summary`).
    let compact_output = json!({
        "status": "ok",
        "detail_level": "compact",
        "total": 2,
        "next_cursor": null,
        "fail_open": false,
        "items": [
            {
                "name": "mcp__github__create_issue",
                "namespace": "github",
                "signature": "mcp__github__create_issue(owner: string, labels?: string[] = [\"bug, urgent\"], opts?: { a: number, b: \"x, y\", meta: Record<string, unknown> }, limit?: integer = 25) \u{2014} Create an issue (supports \"quoted, parens)\" cleanly)"
            },
            {
                "name": "mcp__github__whoami",
                "namespace": "github",
                "signature": "mcp__github__whoami()"
            }
        ]
    })
    .to_string();
    let res = format_tool_result("search_tools", &json!({}), &compact_output, false);
    let rows = res.results.expect("compact search_tools results");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["type"], "tool_catalog_match");
    assert_eq!(rows[0]["toolName"], "mcp__github__create_issue");
    assert_eq!(rows[0]["namespace"], "github");
    assert_eq!(
        rows[0]["snippet"],
        "Create an issue (supports \"quoted, parens)\" cleanly)"
    );
    let args = rows[0]["arguments"].as_array().expect("parsed arguments");
    assert_eq!(
        args.len(),
        4,
        "nesting/quote-aware splitter must preserve 4 args: {args:?}"
    );
    assert_eq!(
        args[0],
        json!({"name": "owner", "type": "string", "required": true})
    );
    assert_eq!(
        args[1],
        json!({"name": "labels", "type": "string[]", "required": false})
    );
    assert_eq!(
        args[2],
        json!({
            "name": "opts",
            "type": "{ a: number, b: \"x, y\", meta: Record<string, unknown> }",
            "required": false
        })
    );
    assert_eq!(
        args[3],
        json!({"name": "limit", "type": "integer", "required": false})
    );
    // Without `— brief`, snippet falls back to the full signature and empty `()` yields `[]`.
    assert_eq!(rows[1]["arguments"], json!([]));
    assert_eq!(rows[1]["snippet"], "mcp__github__whoami()");
    assert_eq!(res.extra_fields["toolSearchTotal"], json!(2));

    // 2. Signature whose default string contains `)` and `—` and escaped quotes must not break.
    let tricky_output = json!({
        "status": "ok",
        "detail_level": "compact",
        "total": 1,
        "items": [{
            "name": "fmt",
            "namespace": "",
            "signature": "fmt(sep?: string = \"a) \\\"b\\\" \u{2014} c\", pair: [string, number]) \u{2014} Format values"
        }]
    })
    .to_string();
    let tricky = format_tool_result("search_tools", &json!({}), &tricky_output, false);
    let trows = tricky.results.expect("tricky results");
    assert_eq!(trows[0]["namespace"], "general");
    assert_eq!(trows[0]["snippet"], "Format values");
    assert_eq!(
        trows[0]["arguments"],
        json!([
            {"name": "sep", "type": "string", "required": false},
            {"name": "pair", "type": "[string, number]", "required": true}
        ])
    );

    // 3. Namespace inventory browse mode with MCP prefix (`items: []`, `tool_names: [...]`).
    let inv_output = json!({
        "status": "ok",
        "namespace": "github",
        "detail_level": "inventory",
        "total": 3,
        "items": [],
        "prefix": "mcp__github__",
        "tool_names": ["create_issue", "get_issue", "list_issues"],
        "next_cursor": null
    })
    .to_string();
    let inv = format_tool_result("search_tools", &json!({}), &inv_output, false);
    let irows = inv.results.expect("inventory results");
    assert_eq!(irows.len(), 3);
    assert_eq!(irows[0]["type"], "tool_catalog_match");
    assert_eq!(irows[0]["toolName"], "mcp__github__create_issue");
    assert_eq!(irows[0]["title"], "mcp__github__create_issue");
    assert_eq!(irows[0]["namespace"], "github");
    assert_eq!(irows[0]["arguments"], json!([]));
    assert_eq!(irows[2]["toolName"], "mcp__github__list_issues");
    assert_eq!(inv.extra_fields["toolSearchTotal"], json!(3));

    // 4. Namespace inventory browse mode without prefix.
    let inv_plain = json!({
        "status": "ok",
        "detail_level": "inventory",
        "total": 2,
        "items": [],
        "tool_names": ["browser_click", "browser_navigate"]
    })
    .to_string();
    let inv_p = format_tool_result("search_tools", &json!({}), &inv_plain, false);
    let prows = inv_p.results.expect("plain inventory results");
    assert_eq!(prows.len(), 2);
    assert_eq!(prows[0]["toolName"], "browser_click");
    assert_eq!(prows[0]["namespace"], "general");
    assert_eq!(inv_p.extra_fields["toolSearchTotal"], json!(2));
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

    // Modern unified `read_file` accepts `reads`, `paths`, and `limit` arguments.
    assert_eq!(
        format_tool_start(
            "read_file",
            &json!({"reads": [{"path": "frontend/src/main.ts", "start_line": 10, "end_line": 45}]})
        )
        .query,
        "Read frontend/src/main.ts L10-45"
    );
    assert_eq!(
        format_tool_start(
            "read_file",
            &json!({"reads": [
                {"path": "a/foo.rs", "start_line": 10, "limit": 20},
                {"path": "b/foo.rs"}
            ]})
        )
        .query,
        "Read 2 files: a/foo.rs L10-29; b/foo.rs"
    );
    assert_eq!(
        format_tool_start("read_file", &json!({"paths": ["src/a.rs", "src/b.rs"]})).query,
        "Read 2 files: a.rs; b.rs"
    );
    assert_eq!(
        format_tool_start(
            "read_file",
            &json!({"paths": ["src/only.rs"], "start_line": 5, "limit": 10})
        )
        .query,
        "Read src/only.rs L5-14"
    );
    assert_eq!(
        format_tool_start("read_file", &json!({"path": "src/lib.rs", "limit": 50})).query,
        "Read src/lib.rs L1-50"
    );
    assert_eq!(
        format_tool_start("search_tools", &json!({"describe": "read_file, edit_file"})).query,
        "Search tools: read_file, edit_file"
    );
    assert_eq!(
        format_tool_start("search_tools", &json!({"names": ["poll", "kill"]})).query,
        "Search tools: poll, kill"
    );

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

    // Malformed JSON strings, non-object JSON, null, arrays, and numbers never panic.
    for bad in [
        Value::Null,
        json!(42),
        json!([1, 2, 3]),
        json!("not-json"),
        json!("[1,2,3]"),
    ] {
        let d = format_tool_start("read_file", &bad);
        assert_eq!(d.query, "Read file");
        assert_eq!(d.attention_kind, "routine");
    }
}

#[test]
fn secret_and_credential_redaction_protects_urls_mcp_and_generic_fallback() {
    // short_url strips userinfo credentials, query tokens, and fragments.
    assert_eq!(
        short_url(
            "https://alice:super_secret_pw@api.example.com/v1/data?api_key=sk-live-999#tok",
            60
        ),
        "api.example.com/v1/data"
    );
    assert_eq!(
        short_url(
            "//user:pass@cdn.example.com/path/to/file.bin?sig=secret",
            60
        ),
        "cdn.example.com/path/to/file.bin"
    );

    // Download tools put credential-free host+path into _display_query.
    let dl = format_tool_start(
        "download_file",
        &json!({"url": "https://user:hunter2@files.example.com/archive.tar.gz?token=tok123"}),
    );
    let dq = dl.extra_fields["_display_query"].as_str().unwrap();
    assert_eq!(dq, "Download to server: files.example.com/archive.tar.gz");
    assert!(!dq.contains("hunter2"));
    assert!(!dq.contains("tok123"));
    assert_eq!(dl.extra_fields["_serverDownload"], json!(true));

    // MCP URL args strip userinfo and query secrets.
    let mcp_url = format_tool_start(
        "mcp__http__fetch",
        &json!({"url": "https://svc:mysecret@internal.example.com/v2/items?api_key=sk-abc"}),
    );
    assert_eq!(mcp_url.query, "http/fetch — internal.example.com/v2/items");
    assert!(!mcp_url.query.contains("mysecret"));
    assert!(!mcp_url.query.contains("sk-abc"));

    // Generic fallback NEVER echoes secret/token/password/credential/cookie/authorization keys.
    let only_secrets = format_tool_start(
        "custom_auth_sync",
        &json!({
            "api_key": "sk-secret-123",
            "password": "my-password",
            "access_token": "ghp_secret",
            "authorization": "Bearer xyz",
            "client_secret": "s3cr3t",
            "private_key": "-----BEGIN KEY-----",
            "cookie": "session=abc",
            "credential": "cred-val"
        }),
    );
    assert_eq!(only_secrets.query, "Custom auth sync");
    for leaked in [
        "sk-secret-123",
        "my-password",
        "ghp_secret",
        "Bearer",
        "s3cr3t",
        "BEGIN KEY",
        "session=abc",
        "cred-val",
    ] {
        assert!(
            !only_secrets.query.contains(leaked),
            "generic fallback leaked secret {leaked:?}: {}",
            only_secrets.query
        );
    }

    // Generic fallback picks non-sensitive scalar over sensitive keys and redacts URL creds.
    let mixed = format_tool_start(
        "custom_webhook",
        &json!({
            "api_key": "sk-secret-999",
            "url": "https://bot:pw123@hooks.example.com/trigger?secret=xyz"
        }),
    );
    assert_eq!(mixed.query, "Custom webhook: hooks.example.com/trigger");
    assert!(!mixed.query.contains("sk-secret-999"));
    assert!(!mixed.query.contains("pw123"));
    assert!(!mixed.query.contains("xyz"));
}

#[test]
fn browser_tool_family_covers_every_action_and_tab_title_truncation() {
    let long_title = "测".repeat(70);
    let long_tab = format_tool_start("browser_snapshot", &json!({"_tab_title": long_title}));
    assert!(long_tab.query.starts_with("Snapshot \""));
    assert!(long_tab.query.ends_with("…\""));
    assert_eq!(long_tab.attention_kind, "routine");

    assert_eq!(
        format_tool_start("browser_site", &json!({})).query,
        "Discover site capabilities"
    );
    assert_eq!(
        format_tool_start(
            "browser_site",
            &json!({"site": "github", "operation": "issues"})
        )
        .query,
        "Site github — issues"
    );
    assert_eq!(
        format_tool_start("browser_site", &json!({"site": "docs"})).query,
        "Site docs — inspect"
    );
    assert_eq!(
        format_tool_start("browser_list_tabs", &json!({})).query,
        "List browser tabs"
    );
    assert_eq!(
        format_tool_start("browser_tabs", &json!({})).query,
        "List browser tabs"
    );
    assert_eq!(
        format_tool_start("browser_read_page", &json!({"mode": "auto"})).query,
        "Read current tab"
    );
    assert_eq!(
        format_tool_start(
            "browser_read_page",
            &json!({"tabId": 7, "mode": "markdown"})
        )
        .query,
        "Read tab [markdown]"
    );
    assert_eq!(
        format_tool_start("browser_get_text", &json!({})).query,
        "Extract text from current tab"
    );
    assert_eq!(
        format_tool_start("browser_wait", &json!({"selector": "#ready"})).query,
        "Wait on current tab: #ready"
    );
    assert_eq!(
        format_tool_start("browser_wait", &json!({})).query,
        "Wait on current tab"
    );
    assert_eq!(
        format_tool_start("browser_som_overlay", &json!({})).query,
        "Mark interactive elements in current tab"
    );
    assert_eq!(
        format_tool_start("browser_research_page", &json!({"url": "https://a.test"})).query,
        "Research website → https://a.test"
    );
    assert_eq!(
        format_tool_start("browser_research_page", &json!({})).query,
        "Research website"
    );
    assert_eq!(
        format_tool_start("browser_devtools", &json!({})).query,
        "DevTools console read (current tab)"
    );
    assert_eq!(
        format_tool_start("browser_devtools", &json!({"action": "network_log"})).query,
        "DevTools network log (current tab)"
    );
    assert_eq!(
        format_tool_start("browser_execute_js", &json!({"tab_id": 2})).query,
        "Execute JS in tab"
    );
    assert_eq!(
        format_tool_start("browser_screenshot", &json!({"fullPage": false})).query,
        "Screenshot (viewport) current tab"
    );
    assert_eq!(
        format_tool_start("browser_screenshot", &json!({"full_page": true})).query,
        "Screenshot (full page) current tab"
    );
    assert_eq!(
        format_tool_start("browser_get_cookies", &json!({"domain": "example.com"})).query,
        "Get cookies [example.com]"
    );
    assert_eq!(
        format_tool_start("browser_get_cookies", &json!({})).query,
        "Get cookies [all]"
    );
    assert_eq!(
        format_tool_start("browser_get_history", &json!({"query": "rust"})).query,
        "Search history [rust]"
    );
    assert_eq!(
        format_tool_start("browser_close_tab", &json!({"tabIds": [1, 2, 3]})).query,
        "Close 3 tabs"
    );
    assert_eq!(
        format_tool_start("browser_close_tab", &json!({"tabId": 5})).query,
        "Close tab"
    );
    assert_eq!(
        format_tool_start("browser_close", &json!({"tab_id": 5})).query,
        "Close tab"
    );
    let exec_res = format_tool_result(
        "browser_execute_js",
        &json!({"tab_id": 2, "expression": "document.title"}),
        &json!({"ok": true, "value": "Dashboard", "page": {"tab_id": 2, "title": "Admin Dashboard", "url": "https://app.example/"}}).to_string(),
        false,
    );
    assert_eq!(
        exec_res.query_override.as_deref(),
        Some("Execute JS in \"Admin Dashboard\"")
    );
    assert_eq!(
        exec_res
            .results
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|v| v["tabTitle"].as_str()),
        Some("Admin Dashboard")
    );
    let snap_res = format_tool_result(
        "browser_snapshot",
        &json!({"tab_id": 2}),
        &json!({"url": "https://app.example/", "title": "Settings", "text": ""}).to_string(),
        false,
    );
    assert_eq!(
        snap_res.query_override.as_deref(),
        Some("Snapshot \"Settings\"")
    );
    assert!(snap_res.results.is_none());
    assert_eq!(
        format_tool_start(
            "browser_navigate",
            &json!({"url": "https://x.test", "newTab": true})
        )
        .query,
        "Open new tab → https://x.test"
    );
    assert_eq!(
        format_tool_start("browser_navigate", &json!({"url": "https://x.test"})).query,
        "Navigate current tab → https://x.test"
    );
    assert_eq!(
        format_tool_start(
            "browser_click",
            &json!({"rightClick": true, "selector": "#menu"})
        )
        .query,
        "Right-click current tab: #menu"
    );
    assert_eq!(
        format_tool_start("browser_type", &json!({"text": "hello"})).query,
        "Type into current tab: hello"
    );
    assert_eq!(
        format_tool_start("browser_press_key", &json!({"keys": "Enter"})).query,
        "Press Enter (current tab)"
    );
    assert_eq!(
        format_tool_start(
            "browser_scroll",
            &json!({"direction": "up", "selector": "#feed"})
        )
        .query,
        "Scroll up (current tab): #feed"
    );
    assert_eq!(
        format_tool_start(
            "browser_check",
            &json!({"checked": false, "text": "Opt-in"})
        )
        .query,
        "Uncheck current tab: Opt-in"
    );
    assert_eq!(
        format_tool_start("browser_select_option", &json!({"option": "US"})).query,
        "Select option current tab: US"
    );
    assert_eq!(
        format_tool_start("browser_menu_click", &json!({"item_text": "Export"})).query,
        "Menu click (current tab): Export"
    );
    assert_eq!(
        format_tool_start("browser_fill_form", &json!({"fields": [{}, {}]})).query,
        "Fill form current tab: 2 fields"
    );
    assert_eq!(
        format_tool_start("browser_preview_page", &json!({"path": "index.html"})).query,
        "Render page preview: index.html"
    );
    assert_eq!(
        format_tool_start("browser_preview_page", &json!({})).query,
        "Render page preview"
    );
}

#[test]
fn mcp_tool_formatting_covers_namespacing_containers_resources_modifiers_and_batches() {
    assert_eq!(parse_namespaced_mcp_name("mcp____tool"), None);
    assert_eq!(parse_namespaced_mcp_name("mcp__srv__"), None);
    assert_eq!(parse_namespaced_mcp_name("plain_tool"), None);
    assert_eq!(
        parse_namespaced_mcp_name("mcp__git__diff"),
        Some(("git".to_string(), "diff".to_string()))
    );

    // mcp_call variations.
    assert_eq!(
        format_tool_start(
            "mcp_call",
            &json!({"server": "github", "tool": "get_issue", "arguments": {"owner": "acme", "repo": "core", "issue_number": 42}})
        )
        .query,
        "github/get_issue — acme/core#42"
    );
    assert_eq!(
        format_tool_start("mcp_call", &json!({"tool": "ping"})).query,
        "MCP ping"
    );
    assert_eq!(
        format_tool_start("mcp_call", &json!({"server": "redis"})).query,
        "MCP redis"
    );
    assert_eq!(format_tool_start("mcp_call", &json!({})).query, "MCP call");

    // Cluster/namespace + long job_id shortening + job_ids > 2 + doc URL cid extraction.
    assert_eq!(
        format_tool_start(
            "mcp__k8s__logs",
            &json!({"cluster": "prod", "namespace": "ml", "pod_name": "psx-worker-long-identifier-123456"})
        )
        .query,
        "k8s/logs — psx-work…123456 @ prod/ml"
    );
    assert_eq!(
        format_tool_start("mcp__batch__status", &json!({"job_ids": "j1, j2, j3, j4"})).query,
        "batch/status — j1, j2 +2 more"
    );
    assert_eq!(
        format_tool_start(
            "mcp__wiki__read",
            &json!({"doc": "https://wiki.internal/collabpage/987654/edit", "field": "body", "node_id": "n1", "dry_run": true})
        )
        .query,
        "wiki/read — 987654 · field=body · node_id=n1"
    );

    // Batch paths with creates & deletes + owner/repo scope.
    let batch = format_tool_start(
        "mcp__github__push_files",
        &json!({
            "owner": "acme",
            "repo": "web",
            "files": [{"path": "src/a.ts"}, "src/b.ts"],
            "delete_paths": ["old.ts"]
        }),
    );
    assert_eq!(
        batch.query,
        "github/push_files — 3 files @ acme/web:\n• src/a.ts\n• src/b.ts\n• − old.ts"
    );
}

#[test]
fn fs_patch_search_git_command_and_gateway_edge_cases() {
    // Execute gateway edge cases.
    assert_eq!(
        format_tool_start("execute", &json!({"program": "return 1;"})).query,
        "Programmatic tool call"
    );
    assert_eq!(
        format_tool_start("execute", &json!({"input": "{\"execution\": {}}"})).query,
        "Tool execution batch"
    );
    assert_eq!(
        format_tool_start("execute", &json!({"input": "{\"calls\": [broken"})).query,
        "Tool execution batch"
    );
    assert_eq!(
        format_tool_start("execute", &json!({"calls": [{}, {}]})).query,
        "Tool batch (2 calls)"
    );
    assert_eq!(
        format_tool_start("execute", &json!({})).query,
        "Tool execution batch"
    );

    // read_files shorthand, stringified reads, attachments, >4 files, rootnames.
    assert_eq!(
        format_tool_start("read_files", &json!({"paths": ["a.rs", "b.rs"]})).query,
        "Read 2 files: a.rs; b.rs"
    );
    assert_eq!(
        format_tool_start(
            "read_files",
            &json!({"reads": r#"[{"path":"att_media_1"},{"path":"r1:dir/a.rs","start_line":5},{"path":"x/b.rs"},{"path":"x/c.rs"},{"path":"x/d.rs"}]"#})
        )
        .query,
        "Read 5 files: uploaded attachment att_media_1; r1:a.rs L5+; b.rs; c.rs +1 more"
    );
    assert_eq!(
        format_tool_start("read_files", &json!({})).query,
        "Read files (empty)"
    );

    // Write/edit/diff/insert/patch/list/glob/grep/git/create_project.
    assert_eq!(
        format_tool_start(
            "write_file",
            &json!({"path": "a.rs", "description": "init"})
        )
        .query,
        "Write a.rs — init"
    );
    assert_eq!(
        format_tool_start(
            "multi_edit",
            &json!({"edits": [{"path": "a.rs"}, {"path": "b.rs"}]})
        )
        .query,
        "Edit 2 files"
    );
    assert_eq!(
        format_tool_start("apply_diff", &json!({"path": "a.rs"})).query,
        "Patch a.rs"
    );
    assert_eq!(
        format_tool_start(
            "apply_diffs",
            &json!({"edits": [{"path": "a.rs"}, {"path": "b.rs"}, {"path": "c.rs"}, {"path": "d.rs"}]})
        )
        .query,
        "Patch 4 files"
    );
    assert_eq!(
        format_tool_start(
            "insert_content",
            &json!({"path": "a.rs", "position": "before", "description": "header"})
        )
        .query,
        "Insert into a.rs (before) — header"
    );
    assert_eq!(
        format_tool_start("insert_contents", &json!({})).query,
        "Insert (empty)"
    );
    assert_eq!(
        format_tool_start(
            "apply_patch",
            &json!({"patch": "--- a/x.rs\n+++ b/x.rs\n*** Add File: y.rs\n"})
        )
        .query,
        "Apply patch: x.rs, y.rs"
    );
    assert_eq!(format_tool_start("list_dir", &json!({})).query, "List .");
    assert_eq!(
        format_tool_start(
            "glob",
            &json!({"searches": [{"pattern": "*.rs", "path": "src"}, {"pattern": "*.toml"}]})
        )
        .query,
        "Find 2 patterns: *.rs in src; *.toml"
    );
    assert_eq!(
        format_tool_start(
            "grep_search",
            &json!({"pattern": "fn main", "include": "*.rs", "path": "packages"})
        )
        .query,
        "Search /fn main/ in *.rs (packages)"
    );
    assert_eq!(
        format_tool_start(
            "grep_search",
            &json!({"searches": [
                {"query": "Conversation Watch Event"},
                {"query": "cw-"},
                {"query": "transition_sig"},
                {"query": "conversations_watch|conversation_watch"}
            ]})
        )
        .query,
        "Search 4 patterns: /Conversation Watch Event/; /cw-/; /transition_sig/; /conversations_watch|conversati/"
    );
    assert_eq!(
        format_tool_start(
            "grep_search",
            &json!({"searches": [{"pattern": "alpha", "glob": "*.rs"}, {"query": "beta"}]})
        )
        .query,
        "Search 2 patterns: /alpha/ in *.rs; /beta/"
    );
    assert_eq!(
        format_tool_start("git_status", &json!({"path": "src"})).query,
        "Git status (src)"
    );
    assert_eq!(
        format_tool_start("git_log", &json!({"branch": "main"})).query,
        "Git log: main"
    );
    assert_eq!(
        format_tool_start("create_project", &json!({"path": "/tmp/p", "name": "demo"})).query,
        "Create project /tmp/p (name=demo)"
    );

    // Command & handle formatting with _handle_labels.
    assert_eq!(
        format_tool_start("code_exec", &json!({"code": "print(1)\nprint(2)"})).query,
        "$ print(1) print(2)"
    );
    assert_eq!(
        format_tool_start(
            "poll",
            &json!({"ids": ["bg_1", "bg_2"], "_handle_labels": {"bg_1": "cargo test"}, "wait_s": 5})
        )
        .query,
        "Poll 2 handles: cargo test +1 (wait)"
    );
    assert_eq!(
        format_tool_start(
            "kill",
            &json!({"id": "bg_1", "_handle_labels": {"bg_1": "build"}})
        )
        .query,
        "Kill: build"
    );
}

#[test]
fn coordination_domain_paper_research_media_and_resource_families() {
    // Coordination, swarm, project, scheduler, desktop.
    assert_eq!(
        format_tool_start("delegate_project_work", &json!({})).query,
        "Delegate project work"
    );
    assert_eq!(
        format_tool_start("ask_human", &json!({"question": "Approve deploy?"})).query,
        "Approve deploy?"
    );
    assert_eq!(
        format_tool_start("request_approval", &json!({"reason": "Delete branch"})).query,
        "Request approval: Delete branch"
    );
    assert_eq!(
        format_tool_start(
            "todo_write",
            &json!({"todos": [{"status": "completed"}, {"status": "pending"}]})
        )
        .query,
        "Checklist: 2 steps (1 done)"
    );
    let sp = format_tool_start("spawn_agents", &json!({"agents": [{}, {}]}));
    assert_eq!(sp.query, "Spawning 2 agents…");
    assert_eq!(sp.extra_fields["_swarm"], json!(true));
    assert_eq!(
        format_tool_start("await_agents", &json!({"ids": ["a1"], "mode": "all"})).query,
        "Awaiting 1 agent (all)"
    );
    assert_eq!(
        format_tool_start("get_agent_result", &json!({"agent_ids": ["a1", "a2"]})).query,
        "Fetching 2 agent results"
    );
    assert_eq!(
        format_tool_start("worktree_create", &json!({"branch": "feat/x"})).query,
        "Create worktree: feat/x"
    );
    assert_eq!(
        format_tool_start(
            "project_intervene",
            &json!({"_conv_title": "Lead", "hard_abort": true})
        )
        .query,
        "Hard intervene → \"Lead\""
    );
    assert_eq!(
        format_tool_start("project_board_claim", &json!({"task_id": "t-9"})).query,
        "Board claim: t-9"
    );
    assert_eq!(
        format_tool_start("coordinator_checkpoint", &json!({"summary": "wave 1"})).query,
        "Coordinator checkpoint: wave 1"
    );
    assert_eq!(
        format_tool_start("integration_submit", &json!({"summary": "PR ready"})).query,
        "Submit Git integration: PR ready"
    );
    assert_eq!(
        format_tool_start(
            "schedule_create",
            &json!({"name": "Nightly", "schedule": "0 2 * * *"})
        )
        .query,
        "Create schedule \"Nightly\" · 0 2 * * *"
    );
    assert_eq!(
        format_tool_start("timer_create", &json!({"check_instruction": "check CI"})).query,
        "Create timer watcher: check CI"
    );
    assert_eq!(
        format_tool_start(
            "desktop_gui_action",
            &json!({"action": "type", "text": "hi"})
        )
        .query,
        "Desktop GUI: type \"hi\""
    );
    assert_eq!(
        format_tool_start("await_device", &json!({"device": "mac", "reason": "build"})).query,
        "Wait for device: mac · build"
    );

    // Memory, knowledge, artifacts, skills, conversations, media, motion, deliverables, paper, research, local_serve.
    assert_eq!(
        format_tool_start(
            "merge_memories",
            &json!({"memory_ids": [1, 2], "name": "Prefs"})
        )
        .query,
        "Merging 2 memories → Prefs"
    );
    assert_eq!(
        format_tool_start(
            "search_memories",
            &json!({"mode": "owner", "query": "style"})
        )
        .query,
        "Searching owner memory: style"
    );
    assert_eq!(
        format_tool_start("knowledge_get", &json!({"id": "doc-7"})).query,
        "Read knowledge: doc-7"
    );
    assert_eq!(
        format_tool_start("search_tool_artifact", &json!({"searches": [{}, {}]})).query,
        "Search 2 saved tool results"
    );
    assert_eq!(
        format_tool_start(
            "read_skill_resource",
            &json!({"skill_id": "doc-pipe", "resource": "skill://doc-pipe/GUIDE.md"})
        )
        .query,
        "Read doc-pipe: GUIDE.md"
    );
    let img = format_tool_start("generate_image", &json!({"prompt": "sunrise over sea"}));
    assert_eq!(img.query, "Generating: sunrise over sea");
    assert_eq!(img.extra_fields["imagePrompt"], "sunrise over sea");
    assert_eq!(
        format_tool_start(
            "inspect_image",
            &json!({"path": "a/b/shot.png", "zoom": 2.5, "rotate": 90, "grid": true})
        )
        .query,
        "shot.png — 2.5×, 90°, grid"
    );
    assert_eq!(
        format_tool_start(
            "inspect_video",
            &json!({"path": "clips/demo.mp4", "start": 65, "end": 3661})
        )
        .query,
        "demo.mp4 — 01:05–1:01:01"
    );
    assert_eq!(
        format_tool_start(
            "motion_video_render",
            &json!({"project_dir": "v/intro", "output": "out/intro.mp4", "quality": "high"})
        )
        .query,
        "Render intro → intro.mp4 (high)"
    );
    assert_eq!(
        format_tool_start(
            "produce_report",
            &json!({"topic": "AI Safety", "depth": "deep"})
        )
        .query,
        "Research report: AI Safety (deep)"
    );
    assert_eq!(
        format_tool_start(
            "produce_research",
            &json!({"direction": "sparse attention"})
        )
        .query,
        "Research ideas: sparse attention"
    );
    assert_eq!(
        format_tool_start(
            "paper_build",
            &json!({"action": "check", "path": "main.tex"})
        )
        .query,
        "Paper build diagnostics: main.tex"
    );
    assert_eq!(
        format_tool_start("paper_import_arxiv", &json!({"arxiv_id": "2401.00001"})).query,
        "Import arXiv: 2401.00001"
    );
    assert_eq!(
        format_tool_start("research_search", &json!({"query": "diffusion models"})).query,
        "Research search: diffusion models"
    );
    assert_eq!(
        format_tool_start("resource_execute", &json!({"command": "nvidia-smi"})).query,
        "Resource execute: nvidia-smi"
    );
    assert_eq!(
        format_tool_start(
            "local_serve_deploy",
            &json!({"model_path": "/models/qwen.gguf", "engine": "vllm"})
        )
        .query,
        "Deploy local model: qwen.gguf · vllm"
    );
}

#[test]
fn result_cards_handle_plain_text_errors_empty_and_edge_variants() {
    // search_tools non-JSON / non-catalog returns None; enum/oneOf schema types parsed.
    assert_eq!(
        format_tool_result("search_tools", &json!({}), "not json", false).results,
        None
    );
    assert_eq!(
        format_tool_result("search_tools", &json!({}), "{}", false).results,
        None
    );
    let st_out = json!({
        "results": [{
            "toolName": "x",
            "parameters": {
                "properties": {
                    "mode": {"enum": ["a", "b"]},
                    "val": {"oneOf": [{"type": "string"}]},
                    "empty_type": {"type": ["null"]}
                }
            }
        }]
    })
    .to_string();
    let st_res = format_tool_result("search_tools", &json!({}), &st_out, false);
    let st_row = &st_res.results.unwrap()[0];
    assert_eq!(st_row["namespace"], "general");
    let args = st_row["arguments"].as_array().unwrap();
    assert_eq!(args.len(), 3);

    // run_command JSON receipt, interrupted marker, error without exit code, standalone bg handle.
    let json_cmd = format_tool_result(
        "code_exec",
        &json!({"code": "x=1"}),
        &json!({"exitCode": "background", "commandId": "bg_aabbccddeeff"}).to_string(),
        false,
    );
    let jm = &json_cmd.results.unwrap()[0];
    assert_eq!(jm["backgrounded"], true);
    assert_eq!(jm["backgroundCommandId"], "bg_aabbccddeeff");
    assert_eq!(jm["badge"], "background");

    let intr = format_tool_result(
        "run_command",
        &json!({"command": "make"}),
        "running...\n[Command interrupted by user]",
        true,
    );
    let im = &intr.results.unwrap()[0];
    assert_eq!(im["interrupted"], true);
    assert_eq!(im["exitCode"], "interrupted");
    assert_eq!(im["badge"], "interrupted");

    let bare_err = format_tool_result("run_command", &json!({"command": "bad"}), "boom", true);
    let bm = &bare_err.results.unwrap()[0];
    assert_eq!(bm["exitCode"], "?");
    assert_eq!(bm["badge"], "failed");

    let bg_plain = format_tool_result(
        "run_command",
        &json!({"command": "serve"}),
        "[Running in background as bg_0123456789af]",
        false,
    );
    assert_eq!(
        bg_plain.results.unwrap()[0]["backgroundCommandId"],
        "bg_0123456789af"
    );

    // Write/insert_contents JSON editSummaries and plain error card.
    let ins = format_tool_result(
        "insert_contents",
        &json!({"edits": [{"path": "src/a.rs"}]}),
        &json!({"edit_summaries": [{"path": "src/a.rs", "status": "ok"}]}).to_string(),
        false,
    );
    let ins_meta = &ins.results.unwrap()[0];
    assert_eq!(ins_meta["path"], "src/a.rs");
    assert_eq!(ins_meta["badge"], "1/1 insertions");
    let wr_err = format_tool_result("write_file", &json!({"path": "a.rs"}), "disk full", true);
    assert_eq!(wr_err.results.unwrap()[0]["badge"], "error");

    // web_search plain markdown evidence + [S1] deduplication.
    let plain_ws = "### Evidence [1] — Rust Docs\nURL: https://doc.rust-lang.org\nSource: web\nSummary: Official docs\n\n[S2] Duplicate\nURL: https://doc.rust-lang.org\n\n[S3] Cargo Book\nURL: https://doc.rust-lang.org/cargo\n> Package manager";
    let ws_res = format_tool_result("web_search", &json!({}), plain_ws, false)
        .results
        .unwrap();
    assert_eq!(ws_res.len(), 2);
    assert_eq!(ws_res[0]["title"], "Rust Docs");
    assert_eq!(ws_res[0]["fetched"], true);
    assert_eq!(ws_res[1]["title"], "Cargo Book");
    assert_eq!(ws_res[1]["fetched"], false);

    // web_fetch plain text headers + body snippet + error flag.
    let wf_plain = format_tool_result(
        "fetch_url",
        &json!({"url": "https://example.com/a"}),
        "Title: Example Page\n\nFirst body line here.",
        true,
    )
    .results
    .unwrap();
    assert_eq!(wf_plain[0]["title"], "Example Page");
    assert_eq!(wf_plain[0]["snippet"], "First body line here.");
    assert_eq!(wf_plain[0]["fetched"], false);
    assert_eq!(
        format_tool_result("fetch_url", &json!({}), "no url anywhere", false).results,
        None
    );

    // todo_write cleared, no_op, rejected with reason, and missing todos.
    let cleared = format_tool_result("todo_write", &json!({"todos": []}), "", false)
        .results
        .unwrap();
    assert_eq!(cleared[0]["badge"], "cleared");
    assert_eq!(cleared[0]["title"], "Checklist cleared");

    let rej = format_tool_result(
        "todo_write",
        &json!({}),
        &json!({"todos": [{"content": "a", "status": "pending"}], "rejected": true, "reason": "stale"})
            .to_string(),
        false,
    )
    .results
    .unwrap();
    assert_eq!(rej[0]["badge"], "rejected");
    assert_eq!(rej[0]["todoRejectReason"], "stale");

    let noop = format_tool_result(
        "todo_write",
        &json!({}),
        &json!({"state": {"todos": [{"content": "a", "status": "pending"}]}, "no_op": true})
            .to_string(),
        false,
    )
    .results
    .unwrap();
    assert_eq!(noop[0]["badge"], "unchanged");
    assert_eq!(
        format_tool_result("todo_write", &json!({}), "plain", false).results,
        None
    );

    // spawn_agents missing shape returns None; agents-only populates badge.
    assert_eq!(
        format_tool_result("spawn_agents", &json!({}), "{}", false).results,
        None
    );
    let sp_res = format_tool_result(
        "spawn_subagent",
        &json!({}),
        &json!({"agents": [{"id": "a1"}, {"id": "a2"}]}).to_string(),
        false,
    );
    assert_eq!(sp_res.results.unwrap()[0]["badge"], "2 agents");
    assert_eq!(sp_res.extra_fields["_swarm"], true);

    // Native spawn receipts carry `spawned`/`agent_id` and `swarm_key`.
    let native = format_tool_result(
        "spawn_agents",
        &json!({}),
        &json!({
            "ok": true,
            "swarm_key": "swarm:1:conv-a",
            "swarm_run_id": "run-native",
            "spawned": [{"agent_id": "coder-1", "role": "coder", "status": "pending"}]
        })
        .to_string(),
        false,
    );
    let native_receipt = &native.results.as_ref().unwrap()[0];
    assert_eq!(native_receipt["badge"], "1 agents");
    assert_eq!(native_receipt["swarm_key"], "swarm:1:conv-a");
    assert_eq!(native_receipt["agents"][0]["id"], "coder-1");
    assert_eq!(native_receipt["agents"][0]["agent_id"], "coder-1");
    assert_eq!(native.extra_fields["_swarmKey"], "swarm:1:conv-a");
    assert_eq!(native.extra_fields["_swarmAgents"][0]["id"], "coder-1");
}
