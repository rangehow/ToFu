use std::sync::Mutex;

use super::*;

struct MockBridge;

#[test]
fn ptc_workflow_nested_updates_keep_grouped_rows_and_evaluate_keys_once() {
    let result = execute_ptc_program(
        r#"
        const report = {groups:{}, tally:[{count:0}]};
        const rows = ["a","b","a"];
        let n = 0;
        for(const key of rows) {
            (report.groups[key] = report.groups[key] || []).push(n++);
            report.tally[0].count += 1;
        }
        let i = 0;
        report.groups.a[i++]++;
        report.groups.a.push((await tools.invoke("echo_num",{n:1})).v);
        return [report,i,n];
    "#,
        &MockBridge,
    );
    assert_eq!(
        result.value,
        json!([{"groups":{"a":[1,2,10],"b":[1]},"tally":[{"count":3}]},1,3]),
        "{:?}",
        result.error
    );
    assert_eq!(result.stats.tool_calls, 1);
    let unknown = execute_ptc_program("let o={}; o.missing.rows = [1]; return o;", &MockBridge);
    assert_eq!(unknown.status, "error");
}

#[test]
fn ptc_workflow_resolves_writable_locations_before_child_effects() {
    let updated = execute_ptc_program(
        r#"
        const groups = {"10":[]};
        groups[(await tools.invoke("echo_num", {n:1})).v].push("kept");
        const cells = [4]; cells[cells.length] = 7;
        return [groups, cells, cells[0.5] === undefined, cells["01"] === undefined];
        "#,
        &MockBridge,
    );
    assert_eq!(updated.stats.tool_calls, 1);
    assert_eq!(updated.value, json!([{"10":["kept"]}, [4,7], true, true]));
    for target in ["x.missing.rows", "x.a[2]", "x.a[0.5]", "x.a['01']"] {
        let program = format!(
            r#"let x={{a:[0]}}; {target} = await tools.invoke("echo_num", {{n:1}}); return x;"#
        );
        let failed = execute_ptc_program(&program, &MockBridge);
        assert_eq!(failed.status, "error", "{target}");
        assert_eq!(failed.stats.tool_calls, 0, "{target}");
    }
}

#[test]
fn ptc_workflow_declarations_and_callback_bindings_share_patterns() {
    let result = execute_ptc_program(
        r#"
        const orders = [{id:1,qty:2}, {id:2,qty:5}], min = orders[0].qty;
        let selected = 0, total = 0;
        for (let i=0, end=orders.length; i<end; i++) total += orders[i].qty;
        const above = orders.filter(({qty:q}) => q>min).map(({id})=>id);
        const pairs = Object.entries({a: [1], b: [1,2]});
        return [total, above, pairs.filter(([,v]) => v.length>1).map(([k,v]) => k+v.length)];
    "#,
        &MockBridge,
    );
    assert_eq!(result.value, json!([7, [2], ["b2"]]), "{:?}", result.error);
}

#[test]
fn ptc_parse_int_validates_guest_radix_and_reads_only_the_digit_prefix() {
    let result = execute_ptc_program(
        r#"return [parseInt("11",0),parseInt("-0x10"),parseInt("22px",10),isNaN(parseInt("1",1)),isNaN(parseInt("1",37))];"#,
        &MockBridge,
    );
    assert_eq!(result.value, json!([11, -16, 22, true, true]));
}

#[test]
fn ptc_rotating_dates_carry_through_leap_months_and_preserve_aliases() {
    let result = execute_ptc_program(
        r#"
        const d = new Date(2024, 1, 28, 23, 30);
        const alias=d, copy=new Date(d);
        const ret=alias.setUTCDate(alias.getUTCDate()+1);
        const next=d.toISOString();
        d.setUTCMonth(d.getUTCMonth()+1,0);
        d.setUTCDate(0);
        return [ret === Date.parse(next),next,d.toISOString(),copy.toISOString()];
    "#,
        &MockBridge,
    );
    assert_eq!(
        result.value,
        json!([
            true,
            "2024-02-29T23:30:00.000Z",
            "2024-01-31T23:30:00.000Z",
            "2024-02-28T23:30:00.000Z"
        ]),
        "{:?}",
        result.error
    );
}

#[test]
fn ptc_defaults_evaluate_left_to_right_on_undefined_only() {
    let result = execute_ptc_program(
        r#"
        function pair(n=3,k=n+2) {return [n,k];}
        const f=(x=false)=>x;
        function guarded(x=process()) {return x;}
        return [pair(),pair(1,0),pair(2,null),f(),f(true),guarded(4)];
    "#,
        &MockBridge,
    );
    assert_eq!(
        result.value,
        json!([[3, 5], [1, 0], [2, null], false, true, 4]),
        "{:?}",
        result.error
    );
    let fail = execute_ptc_program(
        "function f(x=require('x')){} try{f();}catch(e){} return 1;",
        &MockBridge,
    );
    assert!(fail.error.unwrap().contains("SecurityError"));
}

#[test]
fn ptc_workflow_deterministic_time_and_window_arithmetic() {
    let result = execute_ptc_program(
        r#"
        const a = new Date("2024-02-29T23:30:00-05:00");
        const b = new Date("2024-03-01T07:00:00Z");
        const start = Math.max(a, Date.parse("2024-03-01T03:00:00Z"));
        return [a.toISOString(), (b-start)/60000, a < b,
            new Date(a.getTime()).getTime() === Date.parse("2024-03-01T04:30:00.000Z"),
            isNaN(Date.parse("not a timestamp")), Date.parse("1970-01-01")];
    "#,
        &MockBridge,
    );
    assert_eq!(
        result.value,
        json!(["2024-03-01T04:30:00.000Z", 150, true, true, true, 0]),
        "{:?}",
        result.error
    );
    let now_res = execute_ptc_program("return Date.now();", &MockBridge);
    assert_eq!(now_res.status, "ok", "{:?}", now_res.error);
    assert!(
        now_res
            .value
            .as_f64()
            .is_some_and(|ms| ms > 1_700_000_000_000.0),
        "Date.now() should return epoch ms, got {:?}",
        now_res.value
    );
    for code in [
        "return new Date();",
        "return new Date(0);",
        "return new Date('invalid').toISOString();",
    ] {
        assert_eq!(
            execute_ptc_program(code, &MockBridge).status,
            "error",
            "{code}"
        );
    }
}

#[test]
fn ptc_workflow_set_membership_and_unique_order() {
    let result = execute_ptc_program(
        r#"
        const excluded = new Set(["red", "blue", "red", 1, "1"]);
        const keep = ["red","white","blue"].filter(v => !excluded.has(v));
        return [keep, excluded.size, [...excluded], Array.from(new Set([2,2,1]))];
    "#,
        &MockBridge,
    );
    assert_eq!(
        result.value,
        json!([["white"], 4, ["red", "blue", 1, "1"], [2, 1]]),
        "{:?}",
        result.error
    );
}

#[test]
fn ptc_selected_results_keep_host_coverage_without_leaking_source_rows() {
    let result = execute_ptc_program(
        r#"
            const data = await Promise.all([
              tools.invoke("project",{body:{items:["private"],has_more:true}}),
              tools.call("project",{body:{hasMore:true}}),
              tools.invoke("project",{body:{items:[{has_more:true}],partial:false}}),
              tools.call("project",{body:{partial:"true"}})
            ]);
            await tools.invoke("project",{body:{truncated:true}});
            await tools.call("project",{body:{partial:true}});
            return {count:data[0].items.length, has_more:true};
        "#,
        &MockBridge,
    );
    let payload = result.model_payload();
    assert_eq!(payload["status"], "ok", "{payload}");
    assert_eq!(payload["result"]["count"], 1);
    assert_eq!(
        payload["incompleteSources"],
        json!([
            {"index":0,"signal":"more"},
            {"index":1,"signal":"more"},
            {"index":4,"signal":"truncated"},
            {"index":5,"signal":"partial"}
        ]),
        "{payload}"
    );
    assert!(!payload.to_string().contains("private"));
    assert_eq!(result.stats.tool_calls, 6);
    let local = execute_ptc_program(
        r#"await tools.invoke("project",{body:{has_more:false}});return {has_more:true};"#,
        &MockBridge,
    );
    assert!(local.model_payload().get("incompleteSources").is_none());
}

#[test]
fn ptc_workflow_receipts_keep_success_and_invoke_still_stops() {
    let result = execute_ptc_program(
        r#"
        const rows = await Promise.all([tools.call("echo_num",{n:3}),tools.call("missing",{})]);
        return [await tools.value(rows[0]), rows[1].status];
    "#,
        &MockBridge,
    );
    assert_eq!(
        result.value,
        json!([{"v":30},"error"]),
        "{:?}",
        result.error
    );
    let failed = execute_ptc_program(
        r#"
        await tools.invoke("echo_num",{n:1});
        try { await tools.invoke("missing",{}); } catch (e) { return "ignored"; }
        await tools.invoke("echo_num",{n:2});
    "#,
        &MockBridge,
    );
    assert_eq!(failed.status, "error");
    assert_eq!(failed.stats.tool_calls, 2);
    let payload = failed.model_payload();
    assert_eq!(payload["completedCalls"][0]["name"], "echo_num");
    assert_eq!(
        payload["completedCalls"][0]["call_id"],
        failed.child_calls[0]["call_id"]
    );
    assert!(payload["completedCalls"][0].get("output").is_none());
    assert_eq!(payload["failedCalls"][0]["name"], "missing");
    assert!(payload["hint"].as_str().unwrap().contains("tools.call"));
    let wrong = execute_ptc_program(
        r#"return await tools.invoke("missing",{}).catch(e=>null);"#,
        &MockBridge,
    );
    assert_eq!(wrong.stats.tool_calls, 0);
    assert!(wrong.model_payload()["hint"]
        .as_str()
        .unwrap()
        .contains("tools.call"));
}
#[test]
fn ptc_computed_tool_calls_share_dispatch_order_and_receipts() {
    let code = r#"
        const api = tools;
        let i = 0;
        const names = ["echo_num", "invoke"];
        const [first, second] = await Promise.all([
            api[names[i++]]({n: i}), tools[names[i++]]("echo_num", {n: i})
        ]);
        const orders = await tools['fetch_orders']({});
        return [first.v, second.v, String(orders.items[0].id), i];
    "#;
    let res = execute_ptc_program(code, &MockBridge);
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(res.value, json!([10, 20, "9007199254740993", 2]));
    assert_eq!(res.stats.parallel_stages, 1);
    assert_eq!(res.stats.tool_calls, 3);
    assert_eq!(res.stats.successful_tool_calls, 3);
    assert_eq!(res.child_calls[2]["name"], "fetch_orders");
}

#[test]
fn ptc_computed_calls_preserve_receiver_and_failure_boundaries() {
    for code in [r#"await tools["then"]({});"#, "await tools.then({});"] {
        let res = execute_ptc_program(code, &MockBridge);
        assert_eq!(res.status, "error");
        assert!(res.child_calls.is_empty());
    }

    let res = execute_ptc_program(
        r#"const tools = [x => x + 1]; return tools[0](4);"#,
        &MockBridge,
    );
    assert_eq!(res.value, json!(5), "{:?}", res.error);
    assert!(res.child_calls.is_empty());

    let res = execute_ptc_program(
        r#"await tools["missing"]({}); return await tools.echo_num({n: 2});"#,
        &MockBridge,
    );
    assert_eq!(res.status, "error");
    assert_eq!(res.child_calls.len(), 1);
    assert_eq!(res.child_calls[0]["name"], "missing");
    assert_eq!(res.child_calls[0]["is_error"], true);
}

impl PtcHostBridge for MockBridge {
    fn is_read_only(&self, tool_name: &str) -> bool {
        tool_name != "mutate_thing"
    }

    fn invoke_tool(&self, tool_name: &str, args: &Value, call_index: usize) -> PtcChildOutcome {
        match tool_name {
            "project" => PtcChildOutcome {
                call_id: format!("c{call_index}"),
                name: tool_name.into(),
                output: args["body"].to_string(),
                is_error: false,
                read_only: true,
            },
            "fetch_orders" => PtcChildOutcome {
                call_id: format!("c{call_index}"),
                name: tool_name.into(),
                output: r#"{"items":[{"id":9007199254740993,"score":92},{"id":9007199254740999,"score":40}]}"#.into(),
                is_error: false,
                read_only: true,
            },
            "echo_num" => PtcChildOutcome {
                call_id: format!("c{call_index}"),
                name: tool_name.into(),
                output: json!({"v": args["n"].as_i64().unwrap_or(0) * 10}).to_string(),
                is_error: false,
                read_only: true,
            },
            _ => PtcChildOutcome {
                call_id: format!("c{call_index}"),
                name: tool_name.into(),
                output: "unknown mock tool".into(),
                is_error: true,
                read_only: true,
            },
        }
    }

    fn search_catalog(&self, args: &Value) -> Value {
        json!({"status": "ok", "query": args["query"], "items": [{"name": "fetch_orders"}]})
    }
}

#[test]
fn ptc_preserves_64bit_bigint_filters_maps_and_runs_promise_all() {
    let code = r#"
        const data = await tools.invoke("fetch_orders", {});
        const high = data.items.filter(x => x.score > 50).map(x => String(x.id));
        const [a, b] = await Promise.all([
            tools.invoke("echo_num", {n: 2}),
            tools.invoke("echo_num", {n: 5})
        ]);
        const cat = await catalog.search({query: "orders"});
        return { high, sum: a.v + b.v, found: cat.items[0].name };
    "#;
    let res = execute_ptc_program(code, &MockBridge);
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(res.value["high"], json!(["9007199254740993"]));
    assert_eq!(res.value["sum"], json!(70));
    assert_eq!(res.value["found"], json!("fetch_orders"));
    assert_eq!(res.child_calls.len(), 3);
}

#[test]
fn ptc_observe_unwinds_through_loops_and_try_catch_finally() {
    let code = r#"
        let reached_finally = false;
        try {
            for (let i = 0; i < 5; i++) {
                if (i === 2) {
                    tools.observe("needs_human_confirmation", { step: i });
                }
            }
        } catch (e) {
            return { caught: true };
        } finally {
            reached_finally = true;
        }
        return { reached_finally };
    "#;
    let res = execute_ptc_program(code, &MockBridge);
    assert_eq!(res.status, "observe");
    assert_eq!(
        res.observe_reason.as_deref(),
        Some("needs_human_confirmation")
    );
    assert_eq!(res.value["step"], json!(2));
}

#[test]
fn ptc_sandbox_forbids_imports_and_infinite_loops() {
    let r1 = execute_ptc_program("import fs from 'fs'; return 1;", &MockBridge);
    assert_eq!(r1.status, "error");
    assert!(r1.error.unwrap().contains("SecurityError"));

    let r2 = execute_ptc_program("let x = 0; while (true) { x++; } return x;", &MockBridge);
    assert_eq!(r2.status, "error");
    assert!(r2.error.unwrap().contains("step ceiling"));
}

#[test]
fn ptc_tracks_execution_stats_payload_contract_and_live_hooks() {
    struct HookBridge {
        events: Mutex<Vec<String>>,
    }
    impl PtcHostBridge for HookBridge {
        fn is_read_only(&self, tool_name: &str) -> bool {
            tool_name != "mutate_thing"
        }
        fn invoke_tool(&self, tool_name: &str, args: &Value, call_index: usize) -> PtcChildOutcome {
            match tool_name {
                "echo_num" => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: json!({"v": args["n"].as_i64().unwrap_or(0) * 10}).to_string(),
                    is_error: false,
                    read_only: true,
                },
                "truncated_read" => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: json!({"truncated": true, "body": "partial"}).to_string(),
                    is_error: false,
                    read_only: true,
                },
                _ => PtcChildOutcome {
                    call_id: format!("c{call_index}"),
                    name: tool_name.into(),
                    output: "failed".into(),
                    is_error: true,
                    read_only: true,
                },
            }
        }
        fn search_catalog(&self, args: &Value) -> Value {
            json!({"status": "ok", "query": args["query"], "items": []})
        }
        fn on_child_start(&self, tool_name: &str, _args: &Value, call_index: usize) {
            self.events
                .lock()
                .unwrap()
                .push(format!("start:{tool_name}:{call_index}"));
        }
        fn on_child_finish(&self, outcome: &PtcChildOutcome, call_index: usize) {
            self.events
                .lock()
                .unwrap()
                .push(format!("finish:{}:{call_index}", outcome.name));
        }
        fn on_catalog_search(&self, args: &Value, _result: &Value) {
            self.events
                .lock()
                .unwrap()
                .push(format!("search:{}", args["query"].as_str().unwrap_or("")));
        }
    }

    let bridge = HookBridge {
        events: Mutex::new(Vec::new()),
    };
    let code = r#"
        const r = await tools.call("truncated_read", {});
        const decoded = tools.value(r);
        const [a, b] = await Promise.all([
            tools.invoke("echo_num", {n: 2}),
            tools.invoke("echo_num", {n: 3})
        ]);
        await catalog.search({query: "files"});
        return { body: decoded.body, sum: a.v + b.v };
    "#;
    let res = execute_ptc_program(code, &bridge);
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(res.stats.engine, "tofu_ptc_rust");
    assert_eq!(res.stats.outcome, "completed");
    assert_eq!(res.stats.tool_calls, 3);
    assert_eq!(res.stats.successful_tool_calls, 3);
    assert_eq!(res.stats.call_stages, 2);
    assert_eq!(res.stats.parallel_stages, 1);
    assert_eq!(res.stats.catalog_searches, 1);
    assert_eq!(res.stats.result_reads, 1);
    assert_eq!(res.stats.truncated_results, 1);
    assert!(res.stats.steps > 0);
    assert!(res.stats.output_bytes > 0);
    assert!(res.stats.result_bytes > 0);

    let (status, result, stats_json) = res.to_program_output_payload();
    assert_eq!(status, "completed");
    assert_eq!(result, json!({"body": "partial", "sum": 50}));
    assert_eq!(stats_json["engine"], "tofu_ptc_rust");
    assert_eq!(stats_json["outcome"], "completed");
    assert_eq!(stats_json["tool_calls"], 3);
    assert_eq!(stats_json["successful_tool_calls"], 3);
    assert_eq!(stats_json["call_stages"], 2);
    assert_eq!(stats_json["parallel_stages"], 1);
    assert_eq!(stats_json["result_reads"], 1);
    assert_eq!(
        stats_json["result_delivery"]["outputBytes"],
        json!(res.stats.output_bytes)
    );
    assert_eq!(stats_json["result_delivery"]["truncatedResults"], json!(1));
    assert_eq!(serde_json::to_value(&res.stats).unwrap(), stats_json);

    let events = bridge.events.lock().unwrap();
    assert!(events.iter().any(|e| e == "start:truncated_read:0"));
    assert!(events.iter().any(|e| e == "finish:truncated_read:0"));
    assert!(events.iter().any(|e| e == "search:files"));
    assert_eq!(events.iter().filter(|e| e.starts_with("start:")).count(), 3);
    assert_eq!(
        events.iter().filter(|e| e.starts_with("finish:")).count(),
        3
    );
}

#[test]
fn ptc_observe_and_error_output_payloads_match_frontend_contract() {
    let obs = execute_ptc_program(
        r#"tools.observe("tool_not_done", { error: { code: "needs_approval" } });"#,
        &MockBridge,
    );
    let (obs_status, obs_result, obs_stats) = obs.to_program_output_payload();
    assert_eq!(obs_status, "completed");
    assert_eq!(obs_stats["outcome"], "needs_model");
    assert_eq!(obs_result["kind"], "observation");
    assert_eq!(obs_result["reason"], "tool_not_done");
    assert_eq!(obs_result["data"]["error"]["code"], "needs_approval");

    let err = execute_ptc_program(r#"throw "boom";"#, &MockBridge);
    let (err_status, err_result, err_stats) = err.to_program_output_payload();
    assert_eq!(err_status, "error");
    assert_eq!(err_stats["outcome"], "error");
    assert_eq!(err_result["code"], "program_error");
    assert!(err_result["message"]
        .as_str()
        .unwrap()
        .contains("Uncaught exception: boom"));
}

struct SizedAndPanicBridge {
    payload_bytes: usize,
    chunk_bytes: usize,
}

impl PtcHostBridge for SizedAndPanicBridge {
    fn is_read_only(&self, _tool_name: &str) -> bool {
        true
    }

    fn invoke_tool(&self, tool_name: &str, _args: &Value, call_index: usize) -> PtcChildOutcome {
        match tool_name {
            "big_text" => PtcChildOutcome {
                call_id: format!("c{call_index}"),
                name: tool_name.into(),
                output: "x".repeat(self.payload_bytes),
                is_error: false,
                read_only: true,
            },
            "chunk_text" => PtcChildOutcome {
                call_id: format!("c{call_index}"),
                name: tool_name.into(),
                output: "a".repeat(self.chunk_bytes),
                is_error: false,
                read_only: true,
            },
            "ok_tool" => PtcChildOutcome {
                call_id: format!("c{call_index}"),
                name: tool_name.into(),
                output: json!({"v": 42}).to_string(),
                is_error: false,
                read_only: true,
            },
            "boom" => panic!("simulated parallel child panic"),
            _ => PtcChildOutcome {
                call_id: format!("c{call_index}"),
                name: tool_name.into(),
                output: "unknown".into(),
                is_error: true,
                read_only: true,
            },
        }
    }

    fn search_catalog(&self, _args: &Value) -> Value {
        json!({"items": []})
    }

    fn workflow(&self, method: &str, args: &[Value]) -> Result<PtcLocalResult, String> {
        match (method, args) {
            ("keep", [v]) => Ok(PtcLocalResult::Json(v.clone())),
            _ => Err("retained_result_unavailable".into()),
        }
    }
}

#[test]
fn ptc_rejects_excessive_parser_nesting() {
    let valid = format!("return {}1{};", "(".repeat(10), ")".repeat(10));
    let ok = execute_ptc_program(&valid, &MockBridge);
    assert_eq!(ok.status, "ok", "{:?}", ok.error);
    assert_eq!(ok.value, json!(1));

    for (label, src) in [
        ("parens_4000", "(".repeat(4000) + &")".repeat(4000)),
        (
            "parens_500_val",
            format!("return {}1{};", "(".repeat(500), ")".repeat(500)),
        ),
        (
            "brackets_500",
            format!("return {}1{};", "[".repeat(500), "]".repeat(500)),
        ),
        (
            "blocks_500",
            format!("{}return 1;{}", "{".repeat(500), "}".repeat(500)),
        ),
        (
            "objects_500",
            format!("return ({}1{});", "{a:".repeat(500), "}".repeat(500)),
        ),
        (
            "templates_500",
            format!("return {}1{};", "`${".repeat(500), "}`".repeat(500)),
        ),
        (
            "dead_template_500",
            format!(
                "if (false) {{ const x = {}1{}; }} return 1;",
                "`${".repeat(500),
                "}`".repeat(500)
            ),
        ),
        ("unary_500", format!("return {}true;", "!".repeat(500))),
        ("pow_500", format!("return {}2;", "2**".repeat(500))),
        ("if_500", format!("{}return 1;", "if(1)".repeat(500))),
        (
            "arrow_default_500",
            format!(
                "const f = (x={}1{}) => x;",
                "(".repeat(500),
                ")".repeat(500)
            ),
        ),
    ] {
        let res = execute_ptc_program(&src, &MockBridge);
        assert_eq!(res.status, "error", "expected depth error for {label}");
        assert!(
            res.error
                .as_deref()
                .unwrap_or("")
                .contains("maximum nesting depth exceeded"),
            "{label}: {:?}",
            res.error
        );
    }
}

#[test]
fn ptc_rejects_string_repeat_and_concat_amplification() {
    for (label, code) in [
        (
            "repeat_nested",
            r#"return "a".repeat(10000).repeat(10000).length;"#,
        ),
        ("repeat_over_mib", r#"return "a".repeat(2000000).length;"#),
        ("repeat_inf", r#"return "a".repeat(Infinity).length;"#),
        (
            "add_double",
            r#"let s = "a"; for (let i = 0; i < 30; i++) s = s + s; return s.length;"#,
        ),
        (
            "add_assign_double",
            r#"let s = "a"; for (let i = 0; i < 30; i++) s += s; return s.length;"#,
        ),
        (
            "template_double",
            r#"let s = "a"; for (let i = 0; i < 30; i++) s = `${s}${s}`; return s.length;"#,
        ),
        (
            "stringify_double",
            r#"let s = "\\"; for (let i = 0; i < 30; i++) s = JSON.stringify(s); return s.length;"#,
        ),
    ] {
        let res = execute_ptc_program(code, &MockBridge);
        assert_eq!(res.status, "error", "expected overflow error for {label}");
        assert!(
            res.error.as_deref().unwrap_or("").contains("RangeError"),
            "{label}: {:?}",
            res.error
        );
    }

    let ok = execute_ptc_program(
        r#"return ["".repeat(Infinity), "a".repeat(20000).length];"#,
        &MockBridge,
    );
    assert_eq!(ok.status, "ok", "{:?}", ok.error);
    assert_eq!(ok.value, json!(["", 20000]));
}

#[test]
fn ptc_rejects_array_and_replace_all_amplification() {
    for (label, code) in [
        (
            "concat_num",
            r#"let a = [1]; for (let i = 0; i < 30; i++) a = a.concat(a); return a.length;"#,
        ),
        (
            "concat_str",
            r#"const s = "a".repeat(600000); return [s].concat([s]).length;"#,
        ),
        (
            "flat_json",
            r#"const row = "[" + "1,".repeat(4000) + "1]"; const nested = JSON.parse("[" + row + "," + row + "," + row + "]"); return nested.flat().length;"#,
        ),
        (
            "join_sep",
            r#"const a = Array.from("a".repeat(1000)); return a.join("x".repeat(2000)).length;"#,
        ),
        (
            "join_items",
            r#"const s = "a".repeat(300000); const a = [s, s, s]; return a.join("x".repeat(200000)).length;"#,
        ),
        (
            "array_tree",
            r#"let a = [1]; for (let i = 0; i < 30; i++) a = [a, a]; return a.length;"#,
        ),
        (
            "array_spread",
            r#"let a = [1]; for (let i = 0; i < 30; i++) a = [...a, ...a]; return a.length;"#,
        ),
        (
            "object_tree",
            r#"let o = {x: 1}; for (let i = 0; i < 30; i++) o = {a: o, b: o}; return o.a.x;"#,
        ),
        (
            "replace_all_str",
            r#"const s = "a".repeat(10000); return s.replaceAll("a", s).length;"#,
        ),
        (
            "replace_all_empty",
            r#"const s = "a".repeat(10000); return s.replaceAll("", "x".repeat(200)).length;"#,
        ),
        (
            "replace_single_str",
            r#"const s = "a".repeat(600000); return s.replace("a", s).length;"#,
        ),
        (
            "replace_all_re",
            r#"const s = "a".repeat(10000); return s.replace(/a/g, s).length;"#,
        ),
        (
            "replace_re_backref",
            r#"const s = "a".repeat(50000); return s.replace(/.+/, "$&".repeat(100)).length;"#,
        ),
    ] {
        let res = execute_ptc_program(code, &MockBridge);
        assert_eq!(res.status, "error", "expected overflow error for {label}");
        assert!(
            res.error.as_deref().unwrap_or("").contains("RangeError"),
            "{label}: {:?}",
            res.error
        );
    }

    let backref_ok = execute_ptc_program(
        r#"return ["ab".replace(/(a)(b)/, "$2-$1-$$"), "ab".replace(/(?<first>a)(b)/, "$<first>-$2")];"#,
        &MockBridge,
    );
    assert_eq!(backref_ok.status, "ok", "{:?}", backref_ok.error);
    assert_eq!(backref_ok.value, json!(["b-a-$", "a-b"]));
}

#[test]
fn ptc_rejects_bigint_i128_min_div_rem_overflow() {
    let div = execute_ptc_program(
        r#"return BigInt("-170141183460469231731687303715884105728") / -1n;"#,
        &MockBridge,
    );
    assert_eq!(div.status, "error");
    assert!(
        div.error
            .as_deref()
            .unwrap_or("")
            .contains("RangeError: BigInt division overflow"),
        "{:?}",
        div.error
    );

    let rem = execute_ptc_program(
        r#"return BigInt("-170141183460469231731687303715884105728") % -1n;"#,
        &MockBridge,
    );
    assert_eq!(rem.status, "error");
    assert!(
        rem.error
            .as_deref()
            .unwrap_or("")
            .contains("RangeError: BigInt division overflow"),
        "{:?}",
        rem.error
    );

    let zero = execute_ptc_program(r#"return 10n / 0n;"#, &MockBridge);
    assert_eq!(zero.status, "error");
    assert!(
        zero.error
            .as_deref()
            .unwrap_or("")
            .contains("Division by zero"),
        "{:?}",
        zero.error
    );

    let half = execute_ptc_program(
        r#"return String(BigInt("-170141183460469231731687303715884105728") / 2n);"#,
        &MockBridge,
    );
    assert_eq!(half.status, "ok", "{:?}", half.error);
    assert_eq!(half.value, json!((i128::MIN / 2).to_string()));
}

#[test]
fn ptc_rejects_oversized_observe_and_keep_and_charges_set_steps() {
    let bridge = SizedAndPanicBridge {
        payload_bytes: 2 * PTC_MAX_RESULT_BYTES,
        chunk_bytes: 600_000,
    };

    let obs = execute_ptc_program(
        r#"try { const big = await tools.invoke("big_text", {}); tools.observe("dump", big); } catch (e) { return "caught"; }"#,
        &bridge,
    );
    assert_eq!(obs.status, "error", "expected oversized observe error");
    assert!(
        obs.error
            .as_deref()
            .unwrap_or("")
            .contains("PTC observe payload exceeds"),
        "{:?}",
        obs.error
    );

    let obs_wrapper =
        execute_ptc_program(r#"tools.observe("r", "a".repeat(1048576));"#, &MockBridge);
    assert_eq!(obs_wrapper.status, "error");

    let keep_single = execute_ptc_program(
        r#"const big = await tools.invoke("big_text", {}); tools.keep(big);"#,
        &bridge,
    );
    assert_eq!(keep_single.status, "error", "expected oversized keep error");
    assert!(
        keep_single
            .error
            .as_deref()
            .unwrap_or("")
            .contains("tools.keep exceeds"),
        "{:?}",
        keep_single.error
    );

    let keep_cum = execute_ptc_program(
        r#"const c = await tools.invoke("chunk_text", {}); tools.keep(c); tools.keep(c);"#,
        &bridge,
    );
    assert_eq!(
        keep_cum.status, "error",
        "expected cumulative oversized keep error"
    );
    assert!(
        keep_cum
            .error
            .as_deref()
            .unwrap_or("")
            .contains("tools.keep exceeds"),
        "{:?}",
        keep_cum.error
    );
    assert_eq!(keep_cum.kept.len(), 1);

    let set_steps = execute_ptc_program(
        r#"const c = await tools.invoke("chunk_text", {}); return new Set(c).size;"#,
        &bridge,
    );
    assert_eq!(set_steps.status, "error", "expected Set(str) step error");
    assert!(
        set_steps
            .error
            .as_deref()
            .unwrap_or("")
            .contains("step ceiling"),
        "{:?}",
        set_steps.error
    );

    let set_small = execute_ptc_program(r#"return new Set("abca").size;"#, &MockBridge);
    assert_eq!(set_small.status, "ok", "{:?}", set_small.error);
    assert_eq!(set_small.value, json!(3));

    let arr_from = execute_ptc_program(
        r#"const c = await tools.invoke("chunk_text", {}); return Array.from(c).length;"#,
        &bridge,
    );
    assert_eq!(arr_from.status, "error");

    let split_empty = execute_ptc_program(
        r#"const c = await tools.invoke("chunk_text", {}); return c.split("").length;"#,
        &bridge,
    );
    assert_eq!(split_empty.status, "error");

    let lazy_for_of = execute_ptc_program(
        r#"const c = await tools.invoke("chunk_text", {}); let first = ""; for (const ch of c) { first = ch; break; } return first;"#,
        &bridge,
    );
    assert_eq!(lazy_for_of.status, "ok", "{:?}", lazy_for_of.error);
    assert_eq!(lazy_for_of.value, json!("a"));
}

#[test]
fn ptc_allows_large_tool_output_within_ceiling_and_blocks_amplification() {
    let bridge = SizedAndPanicBridge {
        payload_bytes: 2 * PTC_MAX_RESULT_BYTES,
        chunk_bytes: 600_000,
    };

    let ok = execute_ptc_program(
        r#"
        const big = await tools.invoke("big_text", {});
        const plus_one = big + "!";
        const replaced = big.replace("x", "y").slice(0, 2);
        const obj = { body: big };
        const overwritten = { ...obj, ...obj };
        return [plus_one.length, replaced, overwritten.body.length];
        "#,
        &bridge,
    );
    assert_eq!(ok.status, "ok", "{:?}", ok.error);
    assert_eq!(
        ok.value,
        json!([2 * PTC_MAX_RESULT_BYTES + 1, "yx", 2 * PTC_MAX_RESULT_BYTES])
    );

    let amp = execute_ptc_program(
        r#"const big = await tools.invoke("big_text", {}); return big.repeat(2).length;"#,
        &bridge,
    );
    assert_eq!(amp.status, "error");
    assert!(
        amp.error.as_deref().unwrap_or("").contains("RangeError"),
        "{:?}",
        amp.error
    );

    let ret_big = execute_ptc_program(r#"return await tools.invoke("big_text", {});"#, &bridge);
    assert_eq!(ret_big.status, "error");
}

#[test]
fn ptc_caches_regex_per_vm_and_enforces_size_limit() {
    let mut vm = Vm::new(&MockBridge);
    assert!(vm.compile_regex("foo+", "i").is_ok());
    assert!(vm.compile_regex("foo+", "i").is_ok());
    assert_eq!(vm.regex_cache.len(), 1);
    assert!(vm.compile_regex("foo+", "").is_ok());
    assert_eq!(vm.regex_cache.len(), 2);

    let too_big = execute_ptc_program(
        r#"return RegExp("\\w{5000}", "").test("abc");"#,
        &MockBridge,
    );
    assert_eq!(too_big.status, "error", "expected regex size limit error");
    assert!(
        too_big.error.as_deref().unwrap_or("").contains("limit"),
        "{:?}",
        too_big.error
    );
}

#[test]
fn ptc_charges_steps_in_array_join_concat_flat_sort() {
    let res = execute_ptc_program(
        r#"
        const a = Array.from("a".repeat(2000));
        const b = a.concat(a);
        const c = [a, a].flat();
        const d = a.join(",");
        const e = a.sort();
        return [b.length, c.length, d.length, e.length];
        "#,
        &MockBridge,
    );
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(res.value, json!([4000, 4000, 3999, 2000]));
    assert!(res.stats.steps > 10_000, "steps={}", res.stats.steps);
}

#[test]
fn ptc_catches_panicking_child_thread_in_promise_all() {
    let bridge = SizedAndPanicBridge {
        payload_bytes: 0,
        chunk_bytes: 0,
    };

    let call_res = execute_ptc_program(
        r#"
        const [a, b] = await Promise.all([
            tools.call("ok_tool", {}),
            tools.call("boom", {})
        ]);
        return [a.status, b.status, b.is_error, b.name];
        "#,
        &bridge,
    );
    assert_eq!(call_res.status, "ok", "{:?}", call_res.error);
    assert_eq!(call_res.value, json!(["ok", "error", true, "boom"]));

    let invoke_res = execute_ptc_program(
        r#"
        return await Promise.all([
            tools.invoke("ok_tool", {}),
            tools.invoke("boom", {})
        ]);
        "#,
        &bridge,
    );
    assert_eq!(invoke_res.status, "error");
    assert!(
        invoke_res
            .error
            .as_deref()
            .unwrap_or("")
            .contains("Child tool 'boom' failed"),
        "{:?}",
        invoke_res.error
    );
}

#[test]
fn ptc_standard_string_date_console_and_bigint_serialization() {
    let res = execute_ptc_program(
        r#"
        console.log("debug", 1, { ok: true });
        console.warn("warn");
        console.error("err");
        const s = "ab-cd-ab";
        const ts = Date.now();
        const bigI64 = 9007199254740993n;
        const bigU64 = 18446744073709551615n;
        const huge = 170141183460469231731687303715884105727n;
        const serialized = JSON.stringify({ id: bigI64, u: bigU64, huge });
        return {
            lastIdxAll: s.lastIndexOf("ab"),
            lastIdxBound: s.lastIndexOf("ab", 4),
            lastIdxMiss: s.lastIndexOf("zz"),
            lastIdxEmpty: s.lastIndexOf("", 3),
            padS: "7".padStart(4, "0"),
            padSDefault: "x".padStart(3),
            padE: "7".padEnd(4, "._"),
            charAt0: "héllo".charAt(1),
            charAtOob: "hi".charAt(9),
            atNeg: "héllo".at(-1),
            atPos: "héllo".at(1),
            atOob: "hi".at(-9) === undefined,
            cmpLt: "apple".localeCompare("banana"),
            cmpEq: "same".localeCompare("same"),
            cmpGt: "zeta".localeCompare("alpha"),
            searchRe: "foo-42-bar".search(/\d+/),
            searchStr: "foo-42-bar".search("42"),
            searchMiss: "foo".search(/\d+/),
            nowPositive: ts > 1700000000000,
            bigI64,
            bigU64,
            huge,
            serialized,
        };
        "#,
        &MockBridge,
    );
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(res.value["lastIdxAll"], 6);
    assert_eq!(res.value["lastIdxBound"], 0);
    assert_eq!(res.value["lastIdxMiss"], -1);
    assert_eq!(res.value["lastIdxEmpty"], 3);
    assert_eq!(res.value["padS"], "0007");
    assert_eq!(res.value["padSDefault"], "  x");
    assert_eq!(res.value["padE"], "7._.");
    assert_eq!(res.value["charAt0"], "é");
    assert_eq!(res.value["charAtOob"], "");
    assert_eq!(res.value["atNeg"], "o");
    assert_eq!(res.value["atPos"], "é");
    assert_eq!(res.value["atOob"], true);
    assert_eq!(res.value["cmpLt"], -1);
    assert_eq!(res.value["cmpEq"], 0);
    assert_eq!(res.value["cmpGt"], 1);
    assert_eq!(res.value["searchRe"], 4);
    assert_eq!(res.value["searchStr"], 4);
    assert_eq!(res.value["searchMiss"], -1);
    assert_eq!(res.value["nowPositive"], true);
    assert_eq!(res.value["bigI64"], json!(9_007_199_254_740_993_i64));
    assert_eq!(res.value["bigU64"], json!(u64::MAX));
    assert_eq!(
        res.value["huge"],
        json!("170141183460469231731687303715884105727")
    );
    assert!(res.value["serialized"]
        .as_str()
        .unwrap()
        .contains("9007199254740993"));

    // padStart/padEnd must still respect the VM byte ceiling.
    let oom = execute_ptc_program(r#"return "a".padStart(5000000, "x");"#, &MockBridge);
    assert_eq!(oom.status, "error");
    assert!(
        oom.error.as_deref().unwrap_or("").contains("RangeError"),
        "{:?}",
        oom.error
    );
}

#[test]
fn ptc_js_modern_syntax_and_stdlib_edge_cases() {
    let code = r#"
        // 1. Template literal with quoted braces & nested template
        const obj = {"a}b": "ok"};
        const t1 = `${true ? "}" : "{"}-${obj["a}b"]}-${`nested ${1 + 2}`}`;

        // 2. Rest parameters in function & arrow
        function collect(head, ...tail) { return [head, tail]; }
        const sumAll = (...nums) => nums.reduce((a, b) => a + b, 0);

        // 3. String.substring clamping and swap (distinct from slice)
        const sub1 = "abcdef".substring(4, 1);
        const sub2 = "abcdef".substring(-3, 2);

        // 4. String.split with regex, capture groups, and limit
        const sp1 = "a12b34c".split(/\d+/);
        const sp2 = "a12b34c".split(/\d+/, 2);
        const sp3 = "a12b".split(/(\d+)/);

        // 5. String.replace / replaceAll with callback
        const rp1 = "foo 3 bar 7".replace(/\d+/g, (m, off) => String(Number(m) * 2) + "@" + off);
        const rp2 = "ab-ab".replaceAll("ab", (m, off) => m.toUpperCase() + off);

        // 6. Array.from(arrayLike, mapFn)
        const af1 = Array.from({ length: 4 }, (_, i) => i * 10);
        const af2 = Array.from("hi", (ch, i) => ch + i);

        // 7. new Promise, Promise.resolve/reject, .then/.catch/.finally, allSettled/race/any
        const p1 = await new Promise((resolve) => resolve(21))
            .then(x => x * 2)
            .finally(() => "ignored_return");
        const pFinallyErr = await Promise.resolve("ok")
            .finally(() => { throw "finally_ran"; })
            .catch(e => e);
        const p2 = await Promise.reject("boom").catch(e => "caught:" + e);
        const settled = await Promise.allSettled([
            Promise.resolve("ok"),
            Promise.reject("bad"),
            tools.call("echo_num", { n: 2 }),
        ]);
        const raced = await Promise.race([Promise.resolve("first"), Promise.resolve("second")]);
        const anyOk = await Promise.any([Promise.reject("e1"), Promise.resolve("winner")]);

        return {
            t1,
            restFn: collect(1, 2, 3),
            restArrow: sumAll(1, 2, 3, 4),
            sub1, sub2,
            sp1, sp2, sp3,
            rp1, rp2,
            af1, af2,
            p1, pFinallyErr, p2,
            settledStatuses: settled.map(s => s.status),
            settledVal0: settled[0].value,
            settledReason1: settled[1].reason,
            raced, anyOk,
        };
    "#;
    let res = execute_ptc_program(code, &MockBridge);
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(res.value["t1"], "}-ok-nested 3");
    assert_eq!(res.value["restFn"], json!([1, [2, 3]]));
    assert_eq!(res.value["restArrow"], json!(10));
    assert_eq!(res.value["sub1"], "bcd");
    assert_eq!(res.value["sub2"], "ab");
    assert_eq!(res.value["sp1"], json!(["a", "b", "c"]));
    assert_eq!(res.value["sp2"], json!(["a", "b"]));
    assert_eq!(res.value["sp3"], json!(["a", "12", "b"]));
    assert_eq!(res.value["rp1"], "foo 6@4 bar 14@10");
    assert_eq!(res.value["rp2"], "AB0-AB3");
    assert_eq!(res.value["af1"], json!([0, 10, 20, 30]));
    assert_eq!(res.value["af2"], json!(["h0", "i1"]));
    assert_eq!(res.value["p1"], json!(42));
    assert_eq!(res.value["pFinallyErr"], "finally_ran");
    assert_eq!(res.value["p2"], "caught:boom");
    assert_eq!(
        res.value["settledStatuses"],
        json!(["fulfilled", "rejected", "fulfilled"])
    );
    assert_eq!(res.value["settledVal0"], "ok");
    assert_eq!(res.value["settledReason1"], "bad");
    assert_eq!(res.value["raced"], "first");
    assert_eq!(res.value["anyOk"], "winner");
}

#[test]
fn ptc_supports_tagged_template_literals_and_string_raw() {
    let code = r#"
        const s = String.raw;
        const w = "packages/tofu-research/src/research/writing_craft.rs";
        const edits = [[
            w,
            'old',
            s`    if !is_appendix_section_id(&sid) {\n        lint_reader_load(latex, &mut findings);\n    }`,
        ]];
        const directRaw = String.raw`line1\n\u{2014} ${2 + 3} \d+`;
        const callRaw = String.raw({ raw: ['a\\nb', 'c'] }, 42);
        const aliasCallRaw = s({ raw: ['x\\ty', 'z'] }, '!');
        const tag = (parts, ...vals) =>
            parts.map((p, i) => p.toUpperCase() + (i < vals.length ? `[${vals[i]}]` : '')).join('');
        const tagged = tag`hello ${'world'}!`;
        const plain = `cooked\n${1 + 2}`;
        return {
            editTarget: edits[0][2],
            directRaw,
            callRaw,
            aliasCallRaw,
            tagged,
            plain,
        };
    "#;
    let res = execute_ptc_program(code, &MockBridge);
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(
        res.value["editTarget"],
        "    if !is_appendix_section_id(&sid) {\\n        lint_reader_load(latex, &mut findings);\\n    }"
    );
    assert_eq!(res.value["directRaw"], "line1\\n\\u{2014} 5 \\d+");
    assert_eq!(res.value["callRaw"], "a\\nb42c");
    assert_eq!(res.value["aliasCallRaw"], "x\\ty!z");
    assert_eq!(res.value["tagged"], "HELLO [world]!");
    assert_eq!(res.value["plain"], "cooked\n3");
}

#[test]
fn ptc_supports_es6_destructuring_rest_optional_call_bitwise_computed_keys_and_sequence() {
    let code = r#"
        // 1. Object & array rest destructuring + defaults + nesting + computed key
        const dynKey = "extra";
        const src = { a: 1, b: 2, [dynKey]: 9, nested: { x: 42 }, tail1: "t1", tail2: "t2" };
        const { a, b: renamedB, missing = 7, [dynKey]: dynVal, nested: { x, y = 99 }, ...objRest } = src;
        const [first, , third = 30, [innerA, ...innerRest], ...arrRest] = [10, 20, undefined, [1, 2, 3], 4, 5];
        const arrowDestruct = ({ keep, ...others }) => ({ keep, restKeys: Object.keys(others) });

        // 2. Optional calls `fn?.()`, `obj.method?.()`, `obj[k]?.()` with argument short-circuit
        let sideEffects = 0;
        const bump = () => (++sideEffects, 123);
        const nilFn = null;
        const undefFn = undefined;
        const add1 = (n) => n + 1;
        const holder = {
            ok(v) { return v * 3; },
            async asyncOk(v) { return v + 10; },
            none: undefined,
            [dynKey](v) { return v - 1; },
        };
        const opt1 = nilFn?.(bump());
        const opt2 = undefFn?.(bump());
        const opt3 = holder.missing?.(bump());
        const opt4 = holder.none?.(bump());
        const opt5 = holder[("no_such")]?.(bump());
        const opt6 = add1?.(41);
        const opt7 = holder.ok?.(7);
        const opt8 = await holder.asyncOk?.(5);
        const opt9 = holder[dynKey]?.(10);

        // 3. Bitwise operators, precedence, 32-bit ToInt32/ToUint32, compound & logical assigns
        let mask = 0b0 || (1 << 0);
        mask |= 1 << 3;
        mask &= 0xff;
        mask ^= 1 << 1;
        const shifted = (-1 >>> 0);
        const signedShift = (-16 >> 2);
        const bitNot = (~0);
        const floorBit = (3.9 | 0);
        let rem = 17;
        rem %= 5;
        let lazyVal = null;
        lazyVal ??= 55;
        lazyVal ??= bump();
        let orVal = 0;
        orVal ||= 88;
        orVal ||= bump();
        let andVal = 1;
        andVal &&= 99;
        let zeroAnd = 0;
        zeroAnd &&= bump();

        // 4. Sequence (comma) expressions & prefix ++/--
        const counts = ["a", "b", "a", "c", "a"].reduce((acc, ch) => (acc[ch] = (acc[ch] || 0) + 1, acc), {});
        let p = 5;
        const preInc = ++p;
        const preDec = --p;
        let loopSum = 0;
        for (let i = 0, j = 3; i < j; i++, j--) {
            loopSum += i * 10 + j;
        }

        return {
            a, renamedB, missing, dynVal, x, y, objRest,
            first, third, innerA, innerRest, arrRest,
            arrowOut: arrowDestruct({ keep: "k", u: 1, v: 2 }),
            optNil: opt1 === undefined && opt2 === undefined && opt3 === undefined && opt4 === undefined && opt5 === undefined,
            sideEffects,
            opt6, opt7, opt8, opt9,
            mask, shifted, signedShift, bitNot, floorBit, rem,
            lazyVal, orVal, andVal, zeroAnd,
            counts, preInc, preDec, p, loopSum,
        };
    "#;
    let res = execute_ptc_program(code, &MockBridge);
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(res.value["a"], json!(1));
    assert_eq!(res.value["renamedB"], json!(2));
    assert_eq!(res.value["missing"], json!(7));
    assert_eq!(res.value["dynVal"], json!(9));
    assert_eq!(res.value["x"], json!(42));
    assert_eq!(res.value["y"], json!(99));
    assert_eq!(res.value["objRest"], json!({"tail1": "t1", "tail2": "t2"}));
    assert_eq!(res.value["first"], json!(10));
    assert_eq!(res.value["third"], json!(30));
    assert_eq!(res.value["innerA"], json!(1));
    assert_eq!(res.value["innerRest"], json!([2, 3]));
    assert_eq!(res.value["arrRest"], json!([4, 5]));
    assert_eq!(
        res.value["arrowOut"],
        json!({"keep": "k", "restKeys": ["u", "v"]})
    );
    assert_eq!(res.value["optNil"], json!(true));
    assert_eq!(
        res.value["sideEffects"],
        json!(0),
        "short-circuited optional calls and logical assigns must not evaluate RHS/args"
    );
    assert_eq!(res.value["opt6"], json!(42));
    assert_eq!(res.value["opt7"], json!(21));
    assert_eq!(res.value["opt8"], json!(15));
    assert_eq!(res.value["opt9"], json!(9));
    assert_eq!(res.value["mask"], json!(1 | 8 | 2));
    assert_eq!(res.value["shifted"], json!(4_294_967_295u64));
    assert_eq!(res.value["signedShift"], json!(-4));
    assert_eq!(res.value["bitNot"], json!(-1));
    assert_eq!(res.value["floorBit"], json!(3));
    assert_eq!(res.value["rem"], json!(2));
    assert_eq!(res.value["lazyVal"], json!(55));
    assert_eq!(res.value["orVal"], json!(88));
    assert_eq!(res.value["andVal"], json!(99));
    assert_eq!(res.value["zeroAnd"], json!(0));
    assert_eq!(res.value["counts"], json!({"a": 3, "b": 1, "c": 1}));
    assert_eq!(res.value["preInc"], json!(6));
    assert_eq!(res.value["preDec"], json!(5));
    assert_eq!(res.value["p"], json!(5));
    assert_eq!(res.value["loopSum"], json!(15));
}
