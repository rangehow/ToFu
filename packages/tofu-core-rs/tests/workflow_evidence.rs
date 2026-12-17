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
