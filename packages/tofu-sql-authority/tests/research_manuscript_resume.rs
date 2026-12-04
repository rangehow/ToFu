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
    let initial = json!({"revision":1,"stage":"selection"});
    let updated = json!({"revision":2,"stage":"writing","manuscript":{"title":"Recovered"}});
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
        let terminal = json!({
            "schema_version":1,"user_id":11,"task_id":task,"direction_hash":paper_hash,
            "lang":"en","action":"manuscript","expected_revision":1,"status":"done",
            "committed_workspace_revision":2,"replay_allowed":false,
            "result":{"workspace":updated},"usage_snapshot":usage,
        });
        let read_terminal = || {
            query(
                "record.get",
                json!({
                    "namespace":"research.action_terminal.v1","key":prefix,
                }),
            )
        };
        let recovery = json!({
            "user_id":11,"paper_hash":paper_hash,"lang":"en","expected_revision":"research-manuscript-resume/v1",
            "manuscript_expected_revision":1,"updated_at":20,"workspace":updated,
            "manuscript_settlement":{"terminal":terminal,"response_digest":digest},
        });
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
