//! Cross-program behavior at the same production entry as JSON batch calls.
use serde_json::{json, Value};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    ports::ToolPort,
    tools::ProductionToolPort,
    types::{ToolCall, ToolRun},
};

fn execute(port: &ProductionToolPort, id: &str, input: Value) -> Value {
    let ToolRun::Finished { output, .. } = port.run(
        &ToolCall {
            id: id.into(),
            name: "execute".into(),
            arguments: input.to_string(),
        },
        &CancelToken::new(),
    ) else {
        panic!("expected terminal tool output")
    };
    serde_json::from_str(&output).expect("execute JSON")
}

fn program(port: &ProductionToolPort, id: &str, source: &str) -> Value {
    execute(port, id, json!({"input":source}))
}

#[test]
fn explicit_reuse_preserves_a_snapshot_without_reissuing_calls_or_leaking_values() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    let saved = program(
        &port,
        "a",
        r#"
        const handle = tools.keep({secret:"never-eagerly-echo", keys:[1,2]});
        return handle.ref;
    "#,
    );
    assert!(!saved.to_string().contains("never-eagerly-echo"), "{saved}");
    let key = saved["result"].as_str().unwrap();
    assert!(key.starts_with("input_"));
    let read = format!(r#"const data=await tools.result({{ref:"{key}"}}); return data.keys;"#);
    let back = program(&port, "b", &read);
    assert_eq!(back["result"], json!([1, 2]), "{back}");
    assert_eq!(back["stats"]["tool_calls"], 0);
    let other = ProductionToolPort::new(dir.path().into(), 3, "two", None, None);
    let missed = program(&other, "c", &read);
    assert_eq!(missed["stats"]["tool_calls"], 0);
    assert!(missed.to_string().contains("retained_result_unavailable"));
}

#[test]
fn json_and_js_share_history_but_reuse_is_explicit_and_revocable() {
    let dir = tempfile::tempdir().unwrap();
    let mut port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    let file = dir.path().join("report.txt");
    std::fs::write(&file, "previous-data\n".repeat(500)).unwrap();
    let input = json!({"calls":[{"name":"read_file","arguments":{"path":"report.txt"}}]});
    let first = execute(&port, "a", input);
    assert_eq!(first["status"], "ok", "{first}");
    std::fs::write(&file, "later-data").unwrap();
    let source = r#"
        const page=tools.inputs({name:"read_file"});
        const previous=tools.result("read_file",{path:"report.txt"});
        return [page.total,String(previous).includes("previous-data")];
    "#;
    let reuse = program(&port, "b", source);
    assert_eq!(reuse["result"], json!([1, true]), "{reuse}");
    assert_eq!(reuse["stats"]["tool_calls"], 0);
    let fresh = program(
        &port,
        "c",
        r#"return String(await tools.invoke("read_file",{path:"report.txt"})).includes("later-data");"#,
    );
    assert_eq!(fresh["stats"]["tool_calls"], 1);
    assert_eq!(fresh["result"], true);
    port.disabled_tools.insert("read_file".into());
    let revoked = program(&port, "d", source);
    assert!(
        revoked.to_string().contains("retained_result_unavailable"),
        "{revoked}"
    );
    assert_eq!(revoked["stats"]["tool_calls"], 0);
}

#[test]
fn rediscovery_keeps_the_full_contract_and_never_replays_a_live_read() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "rediscovery", None, None);
    let path = dir.path().join("sample.txt");
    // Use an eligible text snapshot, as in the cross-program reuse test.
    std::fs::write(&path, "first version\n".repeat(500)).unwrap();
    let first = program(
        &port,
        "first",
        r#"
        const page = await catalog.search({describe:"read_file,list_dir"});
        await tools.invoke("read_file",{path:"sample.txt"});
        return page.items[0].signature;
    "#,
    );
    assert!(first["result"].as_str().unwrap().starts_with("read_file("));
    std::fs::write(&path, "second version").unwrap();
    let next = program(
        &port,
        "second",
        r#"
        const previous = tools.result("read_file",{path:"sample.txt"});
        const page = await catalog.search({describe:"read_file",include_schema:true});
        const live = await tools.invoke("read_file",{path:"sample.txt"});
        return [page.items[0].signature,page.items[0].arguments_schema.properties.path.type,
                String(previous).includes("first version"),String(live).includes("second version")];
    "#,
    );
    assert_eq!(
        next["result"],
        json!([first["result"], "string", true, true]),
        "{next}"
    );
    assert_eq!(next["stats"]["tool_calls"], 1);
    assert!(port.disclosed_tool_names().is_empty());
}

#[test]
fn expected_actions_are_checked_against_host_receipts_only() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    std::fs::write(dir.path().join("a"), "x").unwrap();
    let prep = program(
        &port,
        "a",
        r#"
        const a={name:"read_file",arguments:{path:"a"}};
        const b={name:"read_file",arguments:{path:"b"}};
        tools.plan([a,a,b]);
        tools.keep({status:"ok",name:"read_file",arguments:{path:"b"}});
        return tools.reconcile();
    "#,
    );
    assert_eq!(prep["result"]["missing"], 2, "{prep}");
    execute(
        &port,
        "b",
        json!({"calls":[{"name":"read_file","arguments":{"path":"a"}}]}),
    );
    let check = program(
        &port,
        "c",
        r#"
        await tools.call("read_file",{path:"a"});
        await tools.call("read_file",{path:"b"});
        return tools.reconcile();
    "#,
    );
    assert_eq!(check["result"]["confirmed"], 1, "{check}");
    assert_eq!(check["result"]["failed"], 1);
    assert_eq!(check["result"]["repeated"], 1);
    assert_eq!(check["stats"]["tool_calls"], 2);
    assert_eq!(check["workflow"]["failed"], 1);
    assert!(!check.to_string().contains("No such file"));
}

#[test]
fn sandbox_guidance_cannot_trigger_argument_effects_and_misses_stop_before_writes() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    for expr in ["require", "import", "process", "globalThis"] {
        let out = program(
            &port,
            expr,
            &format!(r#"return {expr}(await tools.invoke("read_file",{{path:"missing"}}));"#),
        );
        assert_eq!(out["stats"]["tool_calls"], 0, "{out}");
        assert!(
            out["hint"]
                .as_str()
                .is_some_and(|v| v.contains("tools.inputs")),
            "{out}"
        );
    }
    let miss = program(
        &port,
        "miss",
        r#"try { tools.result({ref:"input_unknown"}); } catch(e) {} return await tools.invoke("read_file",{path:"missing"});"#,
    );
    assert_eq!(miss["stats"]["tool_calls"], 0, "{miss}");
}

#[test]
fn cross_service_data_conversions_and_calendar_boundaries_are_deterministic() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    let out = program(
        &port,
        "date",
        r#"
        const parts = "2020-03-01".split("-").map(Number);
        const t = new Date(Date.UTC(parts[0],parts[1]-1,0,24,-1));
        return [t.toISOString(),t.getUTCFullYear(),t.getUTCMonth(),t.getUTCDate(),t.getUTCDay(),
           new Date(Date.UTC(99,12)).toISOString(), isNaN(Date.UTC(1e100,0)),
           [false,"",null,0,1,2].filter(Boolean).map(String)];
    "#,
    );
    assert_eq!(
        out["result"],
        json!([
            "2020-02-29T23:59:00.000Z",
            2020,
            1,
            29,
            6,
            "2000-01-01T00:00:00.000Z",
            true,
            ["1", "2"]
        ]),
        "{out}"
    );
}

#[test]
fn handled_failures_remain_visible_and_recovery_is_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    let call = r#"await tools.call("read_file",{path:"file"});return tools.status("read_file");"#;
    let first = program(&port, "fail", call);
    assert_eq!(first["failedTools"], json!(["read_file"]), "{first}");
    assert_eq!(first["result"]["latest"], "failed");
    let repeated = program(&port, "repeat", call);
    assert_eq!(repeated["result"]["attempts"], 2);
    assert!(repeated.get("repeatedFailures").is_some());
    std::fs::write(dir.path().join("file"), "found").unwrap();
    let recovered = program(&port, "retry", call);
    assert_eq!(recovered["result"]["latest"], "confirmed");
    assert_eq!(recovered["stats"]["tool_calls"], 1);
    assert!(recovered.get("failedTools").is_none());
}

#[test]
fn snapshots_are_immutable_and_unavailable_after_replacement_or_catalog_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    let file = dir.path().join("data");
    std::fs::write(&file, "old".repeat(2048)).unwrap();
    let capture = r#"await tools.invoke("read_file",{path:"data"});return tools.inputs({name:"read_file"}).inputs[0].ref;"#;
    let old = program(&port, "a", capture)["result"]
        .as_str()
        .unwrap()
        .to_owned();
    std::fs::write(&file, "new".repeat(2048)).unwrap();
    let new = program(&port, "b", capture)["result"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(old, new);
    let replaced = program(
        &port,
        "c",
        &format!(r#"return tools.result({{ref:"{old}"}});"#),
    );
    assert_eq!(replaced["error"], "retained_result_unavailable");
    let saved = program(&port, "d", r#"return tools.keep({cursor:"cursor"}).ref;"#);
    port.executable_catalog
        .push(json!({"function":{"name":"read_file"}}));
    let derived = program(
        &port,
        "e",
        &format!(r#"return tools.result({{ref:{}}});"#, saved["result"]),
    );
    assert_eq!(derived["error"], "retained_result_unavailable");
}

#[test]
fn computed_json_and_directory_paging_preserve_types_and_enforce_budgets() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    let page = program(
        &port,
        "a",
        r#"
        const first=tools.keep("[1,2]");
        tools.keep(null);
        const current=tools.inputs({limit:1});
        const older=tools.inputs({offset:current.nextOffset});
        return [current.total, current.nextOffset, older.nextOffset,
            tools.result({ref:older.inputs[0].ref}), tools.result({ref:current.inputs[0].ref}),
            tools.inputs({name:"read_file"}).total];
    "#,
    );
    assert_eq!(
        page["result"],
        json!([2, 1, null, "[1,2]", null, 0]),
        "{page}"
    );
    assert!(!page["kept"].to_string().contains("[1,2]"));
    let exhausted = program(
        &port,
        "b",
        r#"
        const ref=tools.inputs().inputs[0].ref;
        for (let i=0; i<17; i++) {tools.result({ref});}
        return await tools.invoke("read_file",{path:"absent"});
    "#,
    );
    assert_eq!(exhausted["stats"]["tool_calls"], 0);
    assert!(
        exhausted["error"]
            .as_str()
            .unwrap()
            .starts_with("retained_result_unavailable"),
        "{exhausted}"
    );
}

#[test]
fn exact_reconciliation_is_order_independent_and_plan_replacement_is_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    std::fs::write(dir.path().join("abc"), "ok").unwrap();
    let setup = program(
        &port,
        "a",
        r#"
        tools.plan([{name:"read_file",arguments:{path:"abc",offset:1}}]);
        await tools.invoke("read_file",{offset:1,path:"abc"});
        return tools.status("read_file",{offset:2,path:"abc"});
    "#,
    );
    assert_eq!(setup["workflow"]["confirmed"], 1, "{setup}");
    assert_eq!(setup["result"]["missing"], 1);
    let bad = program(
        &port,
        "b",
        r#"tools.plan([{name:"unknown_action",arguments:{}}]);"#,
    );
    assert_eq!(bad["status"], "error");
    assert_eq!(bad["workflow"]["confirmed"], 1);
    let clear = program(&port, "c", "tools.plan([]);return tools.reconcile();");
    assert_eq!(clear["result"]["total"], 0);
    assert!(clear.get("workflow").is_none());
}

#[test]
fn failed_program_exposes_only_live_child_handles_in_source_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    let secret = "private-content".repeat(400);
    std::fs::write(dir.path().join("private"), &secret).unwrap();
    let error = program(
        &port,
        "script",
        r#"
        await tools.invoke("read_file",{path:"private"});
        await tools.call("read_file",{path:"absent"});
        await tools.invoke("read_file",{path:"private"});
        await tools.invoke("read_file",{path:"other-absent"});
    "#,
    );
    assert_eq!(error["status"], "error", "{error}");
    assert_eq!(error["failedIndexes"], json!([1, 3]));
    let complete = error["completedCalls"].as_array().unwrap();
    assert_eq!(complete.len(), 2);
    assert_eq!(complete[0]["index"], 0);
    assert!(complete[0].get("ref").is_none(), "stale snapshot");
    assert_eq!(complete[1]["index"], 2);
    let handle = complete[1]["ref"].as_str().unwrap();
    assert!(!error.to_string().contains("private-content"));
    std::fs::remove_file(dir.path().join("private")).unwrap();
    let read = format!("return tools.result({{ref:'{handle}'}}).includes('private-content');");
    let reuse = program(&port, "reuse", &read);
    assert_eq!(reuse["result"], true, "{reuse}");
    assert_eq!(reuse["stats"]["tool_calls"], 0);
    port.disabled_tools.insert("read_file".into());
    let revoked = program(&port, "revoked", &read);
    assert_eq!(revoked["status"], "error");
    assert_eq!(
        program(&port, "inspect", "return tools.status();")["result"]["operations"],
        json!([])
    );
}

#[test]
fn handled_failures_report_positions_and_status_counts_distinct_arguments_without_values() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    std::fs::write(dir.path().join("secret"), "raw").unwrap();
    let result = program(
        &port,
        "partial",
        r#"
        await tools.call("read_file",{path:"secret"});
        await tools.call("read_file",{path:"missing"});
        await tools.call("read_file",{path:"missing"});
        return tools.status();
    "#,
    );
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["failedIndexes"], json!([1, 2]));
    assert_eq!(
        result["result"]["operations"],
        json!([{
            "name":"read_file", "latest":"failed", "attempts":3,
            "confirmed":1,"failed":1,"unknown":0,"snapshots":0
        }])
    );
    assert_eq!(result["result"]["historyIncomplete"], false);
    assert!(!result.to_string().contains("secret"));
    assert!(!result.to_string().contains("No such file"));
    std::fs::write(dir.path().join("missing"), "ok").unwrap();
    let ok = program(
        &port,
        "retry",
        r#"await tools.invoke("read_file",{path:"missing"});return tools.status();"#,
    );
    assert_eq!(ok["result"]["operations"][0]["failed"], 0);
    assert_eq!(ok["result"]["operations"][0]["confirmed"], 2);
    assert_eq!(ok["result"]["operations"][0]["latest"], "confirmed");
    assert!(ok.get("failedIndexes").is_none());
}

#[test]
fn spread_arguments_are_ordered_metered_and_use_the_same_tool_path() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    std::fs::write(dir.path().join("entry"), "sample").unwrap();
    let out = program(
        &port,
        "spread",
        r#"
        const input=["read_file",{path:"entry"}];
        const item = await tools["invoke"](...input);
        const a=[1,3], b=new Set([4,2]);
        const sum=(x,y,z)=>x+y+z;
        const values=[];
        values.push(0,...a,...b,5);
        return [item.includes("sample"),values,sum(...a,4), Math.max(...a,...b),
                new Date(...[2024,1,29]).getUTCDate(),[..."a😀"], String(...["ok"])];
    "#,
    );
    assert_eq!(
        out["result"],
        json!([true, [0, 1, 3, 4, 2, 5], 8, 4, 29, ["a", "😀"], "ok"]),
        "{out}"
    );
    assert_eq!(out["stats"]["tool_calls"], 1);
    for expr in [
        r#"Math.max(...{},await tools.invoke("read_file",{path:"entry"}))"#,
        r#"require(...[await tools.invoke("read_file",{path:"entry"})])"#,
    ] {
        let rejected = program(&port, "bad", &format!("return {expr};"));
        assert_eq!(rejected["status"], "error");
        assert_eq!(rejected["stats"]["tool_calls"], 0);
    }
    let large = program(
        &port,
        "meter",
        r#"const text="x".repeat(1000);for(let i=0;i<51;i++){String(...text);}"#,
    );
    assert!(
        large["error"].as_str().unwrap().contains("step ceiling"),
        "{large}"
    );
    let amplified = program(&port, "size", r#"return String(..."x".repeat(50001));"#);
    assert!(
        amplified["error"].as_str().unwrap().contains("size limit"),
        "{amplified}"
    );
}

#[test]
fn report_formatting_matches_decimal_ties_and_utf16_code_units() {
    let dir = tempfile::tempdir().unwrap();
    let port = ProductionToolPort::new(dir.path().into(), 3, "one", None, None);
    let out = program(
        &port,
        "numbers",
        r#"
        return [(2.5).toFixed(), (-2.5).toFixed(0), (0.125).toFixed(2),
          (1.005).toFixed(2), (2.55).toFixed(1), (-0.0).toFixed(2),
          (-0.01).toFixed(1), (1e21).toFixed(0), (123.5).toFixed(100).length,
          "a😀".charCodeAt(1), "a😀".charCodeAt(2), isNaN("a".charCodeAt(-1))];
    "#,
    );
    assert_eq!(
        out["result"],
        json!(["3", "-3", "0.13", "1.00", "2.5", "0.00", "-0.0", "1e+21", 104, 55357, 56832, true]),
        "{out}"
    );
    let escaped = program(&port, "precision", r#"return (1).toFixed(101);"#);
    assert!(
        escaped["error"].as_str().unwrap().contains("RangeError"),
        "{escaped}"
    );
}
