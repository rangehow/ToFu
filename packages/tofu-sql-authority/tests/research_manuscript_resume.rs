//! Recovery must use local process-incarnation evidence and publish the
//! manuscript workspace and terminal result in one actual SQL transaction.

#![cfg(target_os = "linux")]

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_process_identity::checkpoint_writer;
use tofu_sql_authority::{
    backend::{Backend, Config},
    ops::registry,
};

#[test]
fn manuscript_recovery_requires_exit_and_rolls_back_on_terminal_insert_failure() {
    assert_recovery(false);
}

#[test]
fn analysis_recovery_requires_owned_run_and_rolls_back_on_terminal_insert_failure() {
    assert_recovery(true);
}

fn assert_recovery(analysis: bool) {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let command = |name: &str, id: &str, payload: Value| {
        let spec = &registry()[name];
        backend.command(
            name,
            &hex::encode(Sha256::digest(payload.to_string())),
            Some(id),
            &|session| (spec.handler)(session, payload.as_object().unwrap()),
            deadline(),
            spec.receipt_required,
            spec.transaction_timeout_s,
        )
    };
    let query = |name: &str, payload: Value| {
        let spec = &registry()[name];
        backend.query(|session| (spec.handler)(session, payload.as_object().unwrap()), deadline()).unwrap()
    };
    let execute = |sql: &str| {
        backend
            .command(
                "test.setup",
                "",
                None,
                &|session| {
                    session.execute(sql, &[])?;
                    Ok(Value::Null)
                },
                deadline(),
                false,
                None,
            )
            .unwrap();
    };

    let paper_hash = "0123456789abcdef0123456789abcdef";
    let run = json!({"id":"run-owned","task_id":"experiment","execution_status":"completed","artifact_refs":["owned.csv"],
        "tool_receipts":[{"status":"done","artifact_ref":"owned.csv","result_digest":"b".repeat(64)}]});
    let (action, kind, initial, updated) = if analysis {
        (
            "analyze",
            "analysis",
            json!({"revision":1,"stage":"experiment","runs":[run]}),
            json!({"revision":2,"stage":"evidence","runs":[run],"claims":[{"evidence_refs":["owned.csv"]}]}),
        )
    } else {
        (
            "manuscript",
            "manuscript",
            json!({"revision":1,"stage":"selection"}),
            json!({"revision":2,"stage":"writing","manuscript":{"title":"Recovered"}}),
        )
    };
    let usage = json!({"calls":1,"agent_tokens":42});
    let digest = "a".repeat(64);
    let workspace_query = json!({"user_id":11,"paper_hash":paper_hash,"lang":"en"});
    command(
        "research.workspace.put",
        "initial-workspace",
        json!({
            "user_id":11,"paper_hash":paper_hash,"lang":"en","expected_revision":0,
            "updated_at":10,"workspace":initial,
        }),
    )
    .unwrap();
    let workspace = || query("research.workspace.get", workspace_query.clone());
    let put = |namespace: &str, key: &str, value: Value| {
        command(
            "record.put",
            &format!("{namespace}:{key}"),
            json!({"namespace":namespace,"key":key,"value":value,"expected_version":0}),
        )
        .unwrap()
    };
    if analysis {
        let prefix = format!("11:{:x}:", Sha256::digest(json!({"task_id":"experiment"}).to_string()));
        put(
            "research.action_terminal.v1",
            &prefix,
            json!({
                "schema_version":1,"user_id":11,"task_id":"experiment","direction_hash":paper_hash,"lang":"en",
                "action":"experiment","status":"done","replay_allowed":false,
                "result":{"action":"experiment","workspace":initial},
            }),
        );
    }
    let request_digest = "c".repeat(64);

    let kernel = checkpoint_writer::capture().unwrap();
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let writer = json!({
        "host":hostname.trim_end(),"boot":kernel["boot_id"],"pid":kernel["pid"],
        "pid_namespace":kernel["pid_namespace"].as_u64().unwrap().to_string(),
        "started":kernel["start_ticks"].as_u64().unwrap().to_string(),
    });
    let mut exited = writer.clone();
    exited["started"] = json!((kernel["start_ticks"].as_u64().unwrap() + 1).to_string());
    for (task, actor, can_recover) in [("live", writer, false), ("exited", exited, true)] {
        let prefix = format!("11:{:x}:", Sha256::digest(json!({"task_id":task}).to_string()));
        let binding = json!({"user_id":11,"task_id":task,"direction_hash":paper_hash,"lang":"en","revision":1});
        for (namespace, key, value) in [
            (
                "research.execution_owners.v1",
                prefix.clone(),
                json!({
                    "schema_version":1,"binding":binding,"process":actor,"replay_allowed":false,
                }),
            ),
            (
                "research.model_call_usage.v1",
                format!("{prefix}1"),
                json!({
                    "schema_version":1,"binding":binding,"usage_snapshot":usage,"response_digest":digest,
                    "usage_mapping_received":true,"ordinal":1,"admission_id":"call",
                }),
            ),
        ] {
            command(
                "record.put",
                &format!("{task}:{namespace}"),
                json!({
                    "namespace":namespace,"key":key,"value":value,"expected_version":0,
                }),
            )
            .unwrap();
        }
        if analysis {
            let call = format!("{prefix}1");
            let request_key = format!("{prefix}{request_digest}");
            put(
                "research.model_call_intents.v1",
                &call,
                json!({
                    "schema_version":1,"binding":binding,"ordinal":1,"round_index":0,"request_digest":request_digest,"admission_id":"call",
                }),
            );
            put(
                "research.model_responses.v1",
                &call,
                json!({
                    "schema_version":1,"binding":binding,"ordinal":1,"response_digest":digest,"admission_id":"call",
                }),
            );
            put(
                "research.request_contexts.v1",
                &request_key,
                json!({
                    "schema_version":1,"binding":binding,"request_digest":request_digest,
                    "action_definition":{"action":"analyze","confirm_external_writes":false,"expected_revision":1,"lang":"en"},
                }),
            );
        }
        let terminal = json!({
            "schema_version":1,"user_id":11,"task_id":task,"direction_hash":paper_hash,
            "lang":"en","action":action,"expected_revision":1,"status":"done",
            "committed_workspace_revision":2,"replay_allowed":false,
            "result":{"action":action,"workspace":updated,"tool_receipts":[],"usage_snapshot":usage},"usage_snapshot":usage,
        });
        let read_terminal = || {
            query(
                "record.get",
                json!({
                    "namespace":"research.action_terminal.v1","key":prefix,
                }),
            )
        };
        let mut recovery = json!({"user_id":11,"paper_hash":paper_hash,"lang":"en",
            "expected_revision":format!("research-{kind}-resume/v1"),"updated_at":20,"workspace":updated});
        let revision = format!("{kind}_expected_revision");
        let settlement = format!("{kind}_settlement");
        recovery[&revision] = json!(1);
        recovery[&settlement] = json!({"terminal":terminal,"response_digest":digest});
        if analysis {
            recovery[&settlement]["evidence"] = json!({
                "request_digest":request_digest,"experiment_task":"experiment","run_id":"run-owned",
            });
            let mut missing = recovery.clone();
            missing[&settlement]["evidence"]["experiment_task"] = json!("unowned-experiment");
            assert!(command("research.workspace.put", &format!("{task}:unowned"), missing).is_err());
            let mut with_effects = recovery.clone();
            with_effects[&settlement]["terminal"]["result"]["tool_receipts"] = json!([{"status":"done"}]);
            assert!(command("research.workspace.put", &format!("{task}:effects"), with_effects).is_err());
            assert_eq!(workspace()["revision"], 1);
            assert!(read_terminal().is_null());
        }
        if !can_recover {
            assert!(command("research.workspace.put", task, recovery).is_err());
            assert_eq!(workspace()["workspace"], initial);
            assert!(read_terminal().is_null());
            continue;
        }

        let mut foreign = recovery.clone();
        foreign["user_id"] = json!(12);
        assert!(command("research.workspace.put", "foreign-terminal", foreign).is_err());
        assert_eq!(workspace()["revision"], 1);
        assert!(read_terminal().is_null());

        execute(
            "CREATE TRIGGER fail_manuscript_terminal BEFORE INSERT ON storage_records
            WHEN NEW.namespace = 'research.action_terminal.v1'
             AND EXISTS (SELECT 1 FROM storage_records WHERE namespace = 'research.workspace.v1' AND version = 2)
            BEGIN SELECT RAISE(ABORT, 'injected failure after workspace write'); END",
        );
        assert!(command("research.workspace.put", task, recovery.clone()).is_err());
        assert_eq!(workspace()["revision"], 1);
        assert_eq!(workspace()["workspace"], initial);
        assert!(read_terminal().is_null());
        execute("DROP TRIGGER fail_manuscript_terminal");

        let receipt = command("research.workspace.put", task, recovery.clone()).unwrap();
        assert_eq!(receipt["revision"], 2);
        assert_eq!(workspace()["workspace"], updated);
        let retained = read_terminal();
        assert_eq!(retained["version"], 1);
        assert_eq!(retained["value"], terminal);
        assert_eq!(command("research.workspace.put", task, recovery).unwrap(), receipt);
        assert_eq!(read_terminal(), retained);
    }
    backend.close();
}
