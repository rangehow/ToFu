//! Recover a charged first analysis answer from two durable experiment receipts.
#![cfg(target_os = "linux")]

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;
use tofu_research::json_util::{canonical_digest, canonical_json_sorted};
use tofu_research::research::{
    program::dependency_digests,
    records_action::{normalize_workspace, research_direction_hash},
};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const TERMINAL: &str = "research.action_terminal.v1";
const DIRECTION: &str = "Compare two synthetic experiment records";
const TASK: &str = "analysis_two_sources";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Verified,
    Single,
    WrongLanguage,
    SourceRace,
}

#[test]
fn sqlite_research_analysis_recovers_two_verified_sources() {
    verify(true, Case::Verified);
}

#[test]
fn sqlite_research_analysis_preserves_single_source_settlement() {
    verify(true, Case::Single);
}

#[test]
fn sqlite_research_analysis_rejects_a_source_from_another_scope() {
    verify(true, Case::WrongLanguage);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_research_analysis_recovers_two_verified_sources() {
    verify(false, Case::Verified);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_research_analysis_preserves_single_source_settlement() {
    verify(false, Case::Single);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_research_analysis_rejects_a_source_from_another_scope() {
    verify(false, Case::WrongLanguage);
}

fn task_prefix(task: &str) -> String {
    format!(
        "1:{:x}:",
        Sha256::digest(json!({"task_id":task}).to_string())
    )
}

#[test]
fn sqlite_research_analysis_rolls_back_if_a_second_source_changes_during_settlement() {
    verify(true, Case::SourceRace);
}

fn verify(sqlite: bool, case: Case) {
    let root = scratch("research-multi-source-analysis");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let connection = if let Some(sql) = &sql {
        json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":native.as_ref().unwrap().address.port(),
            "token":TOKEN,"tenantId":1,"ownerId":1})
    };
    let config = root.join("analysis-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let command = |op, payload: Value, id: &str| {
        if let Some(sql) = &sql {
            sql.seed(op, payload, id)
        } else {
            client
                .command(op, payload.as_object(), Some(id), None)
                .unwrap()
        }
    };
    let query = |op, payload: Value| {
        if let Some(sql) = &sql {
            sql.query_fixture(op, payload)
        } else {
            client.query(op, payload.as_object(), None, None).unwrap()
        }
    };
    let put = |namespace: &str, key: &str, value| {
        command(
            "record.put",
            json!({"namespace":namespace,"key":key,"value":value,
            "user_id":1,"expected_version":0}),
            &format!("{namespace}:{key}"),
        );
    };
    let paper_hash = research_direction_hash(&json!(DIRECTION));
    let deps = dependency_digests(&json!({})).unwrap();
    let runs = [
        ("run-a", "experiment-a", "samples-a.csv"),
        ("run-b", "experiment-b", "samples-b.csv"),
    ]
    .map(|(run_id, task, file)| {
        json!({
            "id":run_id,"task_id":task,"execution_status":"completed",
            "protocol_digest":deps.protocol_digest,"hypothesis_digest":deps.hypothesis_digest,
            "artifact_ref":file,"artifact_refs":[file],
            "tool_receipts":[{"status":"done","artifact_ref":file,"result_digest":"a".repeat(64)}],
        })
    });
    let run_count = if case == Case::Single { 1 } else { runs.len() };
    let workspace = normalize_workspace(
        DIRECTION,
        "en",
        &json!({"stage":"experiment","updated_at":1,"runs":&runs[..run_count]}),
        1,
    )
    .unwrap();
    command(
        "research.workspace.put",
        json!({"user_id":1,"paper_hash":paper_hash,"lang":"en",
        "updated_at":1,"expected_revision":0,"workspace":workspace}),
        "seed-analysis-workspace",
    );
    let saved = || {
        query(
            "research.workspace.get",
            json!({"user_id":1,"paper_hash":paper_hash,"lang":"en"}),
        )
    };
    let before = saved();
    for (index, task) in ["experiment-a", "experiment-b"]
        .into_iter()
        .take(run_count)
        .enumerate()
    {
        let prior =
            normalize_workspace(DIRECTION, "en", &json!({"runs":[runs[index]]}), 1).unwrap();
        let result = json!({"action":"experiment","workspace":prior});
        put(
            TERMINAL,
            &task_prefix(task),
            json!({
                "schema_version":1,"user_id":1,"task_id":task,"direction_hash":paper_hash,
                "lang":if index == 1 && case == Case::WrongLanguage { "zh" } else { "en" },
                "status":"done","action":"experiment","replay_allowed":false,
                "result_digest":canonical_digest(&result),"result":result,
            }),
        );
    }

    let basis = json!({"hypothesis":workspace["hypothesis"],"protocol":workspace["protocol"]});
    let binding = json!({"user_id":1,"task_id":TASK,"direction_hash":paper_hash,
        "lang":"en","revision":1,"basis_digest":canonical_digest(&basis)});
    let prefix = task_prefix(TASK);
    let record = |namespace, suffix, mut value: Value| {
        value["schema_version"] = json!(1);
        value["binding"] = binding.clone();
        put(namespace, &format!("{prefix}{suffix}"), value);
    };
    let mut writer = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = writer.id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let started = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap();
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let namespace = std::fs::metadata("/proc/self/ns/pid").unwrap().ino();
    record(
        "research.execution_owners.v1",
        "",
        json!({"replay_allowed":false,"process":{
            "host":host.trim(),"boot":boot.trim(),"pid":pid,"pid_namespace":namespace.to_string(),"started":started,
        }}),
    );
    writer.kill().unwrap();
    writer.wait().unwrap();
    record("research.action_observation_bindings.v1", "", json!({}));
    record(
        "research.action_observation_basis.v1",
        "",
        json!({"basis":basis}),
    );
    let definition = json!({"action":"analyze","confirm_external_writes":false,"direction":DIRECTION,
        "lang":"en","expected_revision":1,"tool_epoch_hash":"epoch",
        "logical_budget":{"token_budget":1000,"dispatch_budget":2},"model_override":"fixture"});
    let request = json!({"action_definition":definition,"max_output":100,
        "messages":[{"role":"user","content":"Compare the two runs"}],"tools":[]});
    let request_hash = canonical_digest(&request);
    let expected_refs = ["samples-a.csv", "samples-b.csv"][..run_count].to_vec();
    let mut proposed_refs = expected_refs.clone();
    proposed_refs.push("unsupported.csv");
    let content = json!({"summary":"Compared the two completed runs","claims":[{
        "id":"comparison","text":"Both synthetic runs produced an observation","status":"draft",
        "evidence_refs":proposed_refs,
    }]})
    .to_string();
    let response = json!({"finish":"stop","message":{"role":"assistant","content":content,
        "_responses_items":[{"type":"message","role":"assistant","phase":"final_answer",
        "content":[{"type":"output_text","text":content}]}]}});
    let response_hash = canonical_digest(&response);
    let call_id = "0123456789abcdef0123456789abcdef";
    let prior = json!({"version":"v1","calls":0,"agent_dispatches":1,"agent_tokens":0,"total_tokens":0,
        "agent_token_budget":1000,"agent_dispatch_budget":2,"unmetered_calls":0});
    let mut usage = prior.clone();
    usage["calls"] = json!(1);
    usage["agent_tokens"] = json!(47);
    usage["total_tokens"] = json!(47);
    record(
        "research.model_call_intents.v1",
        "1",
        json!({
            "ordinal":1,"round_index":0,"admission_id":call_id,"requested_model":"fixture",
            "request_snapshot_version":1,"response_snapshot_version":1,"max_output":100,
            "request_digest":request_hash,"usage_before":prior,
        }),
    );
    record(
        "research.model_call_usage.v1",
        "1",
        json!({"ordinal":1,"admission_id":call_id,
        "usage_mapping_received":true,"response_digest":response_hash,"usage_snapshot":usage}),
    );
    let request_body = canonical_json_sorted(&request);
    let response_body = canonical_json_sorted(&response);
    record(
        "research.request_contexts.v1",
        &request_hash,
        json!({
            "request_digest":request_hash,"request_chars":request_body.chars().count(),
            "parts":[request_hash],"action_definition":definition,
        }),
    );
    record(
        "research.model_responses.v1",
        "1",
        json!({"ordinal":1,"admission_id":call_id,
        "response_digest":response_hash,"response_chars":response_body.chars().count(),"parts":[response_hash]}),
    );
    for (hash, bytes) in [
        (&request_hash, request_body),
        (&response_hash, response_body),
    ] {
        record(
            "research.request_context_parts.v1",
            hash,
            json!({"content_digest":hash,"content":bytes}),
        );
    }

    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_PROJECT_PATH");
    });
    let path = format!("/api/v4/research/actions/{TASK}/resume");
    let resume = || request_with_body(server.address, "POST", &path, None, "{}");
    let terminal = || {
        query(
            "record.get",
            json!({"namespace":TERMINAL,"key":prefix,"user_id":1}),
        )
    };
    if !sqlite && case == Case::Verified {
        // The native write authority must reject a wrong second digest even if both
        // experiment terminals exist and a frontend submits a complete workspace.
        let prior_digest = query(
            "record.get",
            json!({"namespace":TERMINAL,
            "key":task_prefix("experiment-a"),"user_id":1}),
        )["value"]["result_digest"]
            .clone();
        let mut updated = workspace.clone();
        updated["revision"] = json!(2);
        updated["stage"] = json!("evidence");
        updated["updated_at"] = json!(2);
        updated["claims"] = json!([{"id":"comparison","text":"Both produced an observation",
            "status":"draft","evidence_refs":expected_refs}]);
        let result = json!({"action":"analyze","workspace":updated,
            "tool_receipts":[],"usage_snapshot":usage});
        let forged = json!({"user_id":1,"paper_hash":paper_hash,"lang":"en","updated_at":2,
        "workspace":updated,"expected_revision":"research-analysis-resume/v1","analysis_expected_revision":1,
        "analysis_settlement":{"response_digest":response_hash,
            "evidence":{"request_digest":request_hash,"sources":[
                {"experiment_task":"experiment-a","run_id":"run-a","terminal_digest":prior_digest},
                {"experiment_task":"experiment-b","run_id":"run-b","terminal_digest":"f".repeat(64)},
            ]},
            "terminal":{"schema_version":1,"user_id":1,"task_id":TASK,"action":"analyze","status":"done",
                "direction_hash":paper_hash,"lang":"en","expected_revision":1,"committed_workspace_revision":2,
                "result_digest":canonical_digest(&result),"result":result,"replay_allowed":false,"usage_snapshot":usage},
        }});
        let refused = client
            .command(
                "research.workspace.put",
                forged.as_object(),
                Some("forged-analysis-proof"),
                None,
            )
            .unwrap_err();
        assert!(
            format!("{refused:?}").contains("database_conflict"),
            "{refused:?}"
        );
        assert!(terminal().is_null());
        assert_eq!(saved(), before);
    }
    if case == Case::WrongLanguage {
        let declined = json_response(&resume(), 501);
        assert_eq!(declined["code"], "research_action_runtime_required");
        assert!(terminal().is_null());
        assert_eq!(saved(), before);
        return;
    }
    if case == Case::SourceRace {
        let sql = sql.as_ref().expect("SQLite pause fixture");
        let (arrived, reached) = mpsc::channel();
        let (release, released) = mpsc::channel();
        *sql.authority.pause.lock().unwrap() = Some(PausedStorageCommand {
            operation: "research.workspace.put",
            kind: None,
            disconnect: false,
            arrived,
            release: released,
        });
        thread::scope(|scope| {
            let request = scope.spawn(resume);
            let id = reached
                .recv_timeout(HTTP_RESPONSE_TIMEOUT)
                .unwrap()
                .unwrap();
            assert!(
                id.strip_prefix("native-sql:1:")
                    .is_some_and(|hash| hash.len() == 64),
                "{id}"
            );
            assert!(sql
                .authority
                .seen
                .lock()
                .unwrap()
                .iter()
                .any(|(operation, payload)| {
                    operation == "research.workspace.put"
                        && payload["expected_revision"] == "research-analysis-resume/v1"
                        && payload["analysis_settlement"]["evidence"]["sources"]
                            .as_array()
                            .is_some_and(|sources| sources.len() == 2)
                }));
            let key = task_prefix("experiment-b");
            let mut changed = query(
                "record.get",
                json!({"namespace":TERMINAL,"key":key,"user_id":1}),
            )["value"]
                .clone();
            changed["lang"] = json!("zh");
            command(
                "record.put",
                json!({"namespace":TERMINAL,"key":key,"user_id":1,
                "value":changed,"expected_version":1}),
                "change-second-analysis-source",
            );
            release.send(()).unwrap();
            let declined = json_response(&request.join().unwrap(), 409);
            assert_eq!(declined["code"], "research_action_resume_conflict");
        });
        assert!(terminal().is_null());
        assert_eq!(saved(), before);
        return;
    }
    assert_eq!(
        json_response(&resume(), 200)["data"],
        json!({"task_id":TASK,"resumed":true,"deduped":false})
    );
    let receipt = terminal();
    assert_eq!(receipt["value"]["usage_snapshot"], usage);
    assert_eq!(receipt["value"]["replay_allowed"], false);
    assert_eq!(
        receipt["value"]["result"]["workspace"]["claims"][0]["evidence_refs"],
        json!(expected_refs)
    );
    assert_eq!(saved()["revision"], 2);
    assert_eq!(
        saved()["workspace"],
        receipt["value"]["result"]["workspace"]
    );
    assert_eq!(json_response(&resume(), 200)["data"]["deduped"], true);
    assert_eq!(terminal(), receipt);
}
