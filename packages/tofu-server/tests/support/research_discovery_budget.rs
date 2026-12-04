//! Resume budgeted discovery through the production server and its selected authority.

use super::*;
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;

fn digest(value: &Value) -> String {
    let mut value = value.clone();
    value.sort_all_objects();
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}

#[test]
fn budgeted_discovery_resumes_at_the_pending_publication_stage() {
    verify_budgeted_publication(true, true);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_budgeted_discovery_resumes_at_the_pending_publication_stage() {
    verify_budgeted_publication(false, true);
}

fn start_native_authority(root: &Path) -> RunningServer {
    let binary = PathBuf::from(
        std::env::var_os("TOFUDB_CERTIFICATION_BIN")
            .expect("absolute path to a standalone tofu-db built with its default features"),
    );
    assert!(binary.is_absolute() && binary.is_file());
    let data = root.join("authority");
    drop(AuthorityDatabase::initialize(&data).unwrap());
    let mut child = Command::new(binary)
        .args(["serve", "--data-dir"])
        .arg(data)
        .args(["--owner-id", "1", "--tenant-id", "1"])
        .env("TOFU_STORAGE_TOKEN", TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (send, received) = mpsc::channel();
    thread::spawn(move || {
        let mut readiness = String::new();
        let _ = BufReader::new(stdout).read_line(&mut readiness);
        let _ = send.send(serde_json::from_str::<Value>(&readiness));
    });
    let mut authority = RunningServer {
        child,
        address: "127.0.0.1:0".parse().unwrap(),
        data_dir: root.to_path_buf(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    let readiness = received
        .recv_timeout(Duration::from_secs(15))
        .unwrap()
        .unwrap();
    assert_eq!(readiness["type"], "storage.ready", "{readiness}");
    authority
        .address
        .set_port(readiness["port"].as_u64().unwrap().try_into().unwrap());
    authority
}

#[test]
fn legacy_paid_evaluation_without_a_durable_review_receipt_is_not_replayed() {
    verify_budgeted_publication(true, false);
}

fn verify_budgeted_publication(sqlite: bool, evaluated: bool) {
    use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

    let root = scratch(if sqlite {
        "research-discovery-budget-sql"
    } else {
        "research-discovery-budget-native"
    });
    let sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root));
    let connection = if let Some(sidecar) = &sidecar {
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":native.as_ref().unwrap().address.port(),
            "token":TOKEN,"tenantId":1,"ownerId":1})
    };
    let config = root.join("research-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let storage = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_PROJECT_PATH");
    });
    let put = |namespace, key: &str, value| {
        let payload =
            json!({"namespace":namespace,"key":key,"user_id":1,"value":value,"expected_version":0});
        let command = format!("{namespace}:{key}");
        if let Some(sidecar) = &sidecar {
            sidecar.seed("record.put", payload, &command);
        } else {
            storage
                .command("record.put", payload.as_object(), Some(&command), None)
                .unwrap();
        }
    };
    let get = |namespace, key: &str| {
        let payload = json!({"namespace":namespace,"key":key,"user_id":1});
        storage
            .query("record.get", payload.as_object(), None, None)
            .unwrap()
    };
    let task = "research_budgeted_fixture";
    let run_key = format!("1:{task}");
    let identity = json!({"created_at":10,"direction":"Synthetic corpus comparison","lang":"en",
        "request":{"model":"fixture"},"task_id":task});
    let budget = json!({"schema_version":1,"owner_user_id":1,"task_id":task,
        "source_identity_sha256":digest(&identity),
        "execution_limits":{"max_tokens":100,"max_tool_calls":null,"deadline":null}});
    let binding_digest = digest(&budget);
    let key_tail = format!("{:x}", Sha256::digest(task.as_bytes()));
    let budget_key = format!("1:{key_tail}");
    let mut record = identity.clone();
    record["schema_version"] = json!(1);
    record["status"] = json!("running");
    record["updated_at"] = json!(11);
    record["checkpoint"] = json!({"version":1,"stages":{}});
    for (name, version, contract, artifact) in [
        (
            "harvest",
            "",
            "4abc21ca2565e76363d51ea7f8ed250fc0dfaad7725aee61aab2c52b9e04e090",
            json!({"arxiv_ids":["2210.00001"],"harvested":1,"usage":{"total_tokens":7}}),
        ),
        (
            "survey",
            "comparison-matrix-v2",
            "cfde6c54c3300102fad97c6692451b755abae01fa83d711d8ee8055507bde293",
            json!({"open_gaps":{},"survey_md":"Recovered survey","usage":{"total_tokens":8}}),
        ),
        (
            "ideate",
            "causal-mechanism-v2",
            "dda6f4b361ec5555fca218fd0444b7e1a55d12aae2748ea337006b8464543437",
            json!({"accepted":[],"rejected":[],"usage":{"total_tokens":5}}),
        ),
        (
            "evaluate",
            "cross-stage-revision-v2",
            "dcdfc185aab4c12d927901d819fc264dc0ed4a4a36afb68f46f5e007c507d363",
            json!({"review_usage":{"total_tokens":3},"research_cycle":{"status":"done"}}),
        ),
    ] {
        if evaluated || name != "evaluate" {
            record["checkpoint"]["stages"][name] = json!({"ok":true,"checkpoint_version":version,
                "checkpoint_contract":contract,"artifact":artifact});
        }
    }
    put("research.runs.v1", &run_key, record);
    put(
        "research.model_budget_bindings.v1",
        &budget_key,
        budget.clone(),
    );

    let mut old = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = old.id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let started = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap();
    let namespace = std::fs::metadata("/proc/self/ns/pid").unwrap().ino();
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let process = json!({"host":host.trim(),"boot":boot.trim(),"pid":pid,
        "pid_namespace":namespace.to_string(),"started":started});
    put(
        "research.discovery_execution_owners.v1",
        &budget_key,
        json!({"schema_version":1,"binding_sha256":binding_digest,
            "nonce":"11111111111111111111111111111111","process":process,"replay_allowed":false}),
    );

    let mut consumed = 0;
    let mut final_receipt = None;
    for (ordinal, tokens) in [(1, 7), (2, 8), (3, 5), (4, 3)] {
        for phase in ["dispatch_intent", "settled"] {
            let settled = phase == "settled";
            if settled {
                consumed += tokens;
            }
            let key_phase = if settled { "terminal" } else { phase };
            let key = format!("1:{key_tail}-{ordinal:020}-{key_phase}");
            let value = json!({"schema_version":1,"binding_sha256":binding_digest,
                    "producer_id":"22222222222222222222222222222222","attempt_ordinal":ordinal,
                    "attempt_task_id":format!("research-attempt-{ordinal}"),"phase":phase,
                    "usage_complete":settled,"reserved_tokens":10,
                    "reported_tokens":if settled {tokens} else {0},"account_observed_tokens":consumed});
            if ordinal == 4 && settled {
                final_receipt = Some((key, value));
            } else {
                put("research.physical_model_attempts.v1", &key, value);
            }
        }
    }

    let path = format!("/api/v4/research/records/{task}/resume");
    let resume = || request_with_body(server.address, "POST", &path, None, "{}");
    let before = get("research.runs.v1", &run_key);
    if !evaluated {
        old.kill().unwrap();
        old.wait().unwrap();
        let (key, value) = final_receipt.unwrap();
        put("research.physical_model_attempts.v1", &key, value);
        let response = resume();
        assert!(
            response.starts_with("HTTP/1.1 501")
                && response.contains("research_resume_runtime_required"),
            "{response}"
        );
        assert_eq!(get("research.runs.v1", &run_key), before);
        return;
    }
    let alive = resume();
    old.kill().unwrap();
    old.wait().unwrap();
    assert!(alive.starts_with("HTTP/1.1 409"), "{alive}");
    assert_eq!(get("research.runs.v1", &run_key), before);
    let unconfirmed = resume();
    assert!(unconfirmed.starts_with("HTTP/1.1 409"), "{unconfirmed}");
    assert_eq!(get("research.runs.v1", &run_key), before);
    let (key, value) = final_receipt.unwrap();
    put("research.physical_model_attempts.v1", &key, value);
    let first = resume();
    assert!(first.starts_with("HTTP/1.1 200"), "{first}");
    assert!(first.contains("\"deduped\":false"), "{first}");
    let saved = get("research.runs.v1", &run_key);
    assert_eq!(
        saved["value"]["checkpoint"]["stages"]["publish"]["artifact"]["confirmed"],
        true
    );
    assert_eq!(
        saved["value"]["result"]["usage"]["total"]["total_tokens"],
        23
    );
    assert_eq!(saved["value"]["status"], "done");
    let detail = super::get(server.address, &format!("/api/v4/research/records/{task}"));
    assert!(
        detail.starts_with("HTTP/1.1 200") && detail.contains("Recovered survey"),
        "{detail}"
    );
    assert_eq!(
        get("research.model_budget_bindings.v1", &budget_key)["value"],
        budget
    );
    let replay = resume();
    assert!(
        replay.starts_with("HTTP/1.1 200") && replay.contains("\"deduped\":true"),
        "{replay}"
    );
    assert_eq!(get("research.runs.v1", &run_key), saved);
}
