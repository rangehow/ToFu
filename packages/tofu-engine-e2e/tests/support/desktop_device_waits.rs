//! Owned desktop wait listing and atomic cancellation through the SQLite sidecar.

use super::{fs, json, sqlite_fixture_command, unique_test_dir, ComposedHttp, SqlSidecar, Value};
use super::{now_unix_ms, OWNER_ID, WATCHDOG};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, time::Instant};

const OWNER_TOKEN: &str = "tofu_live_desktop_wait_owner_fixture";
const DEVICE_KEY: &str = "ab2e924f044f10f047c6a619e376d8b1";
const WAITS: &str = "desktop.device_wait.v1";
const PENDING: &str = "desktop.device_wait.pending.v1";
const LIST: &str = "/api/v4/desktop/device-waits";

fn seed_wait(sidecar: &SqlSidecar, owner: u64, wait: &str, conversation: &str, indexed: bool) {
    sqlite_fixture_command(
        &sidecar.backend,
        "record.put",
        &format!("seed-{owner}-{wait}"),
        json!({
            "namespace":WAITS, "key":format!("{owner}:{wait}"), "expected_version":0,
            "value":{"version":1, "owner":owner, "waitId":wait, "state":"pending",
                "conversationId":conversation,
                "device":{"selector":"fixture desktop","agentId":null,"name":null,"key":DEVICE_KEY},
                "reason":"Wait for fixture desktop","wake":{"toolsConfig":{},"overrides":{}},
                "source":{"taskId":"fixture-task","turnId":null},"createdAt":1000,
                "delivery":null,"closedAt":null,"closeReason":null},
        }),
    );
    if indexed {
        sqlite_fixture_command(
            &sidecar.backend,
            "record.put",
            &format!("seed-pointer-{owner}-{wait}"),
            json!({
                "namespace":PENDING, "key":format!("{owner}:{DEVICE_KEY}:{conversation}"),
                "expected_version":0,
                "value":{"version":1,"owner":owner,"waitId":wait,"conversationId":conversation,"deviceKey":DEVICE_KEY},
            }),
        );
    }
}

fn fixture() -> (PathBuf, PathBuf, SqlSidecar, ComposedHttp) {
    let root = unique_test_dir("desktop-device-waits-sqlite");
    let storage = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    let foreign = OWNER_ID + 1;
    sqlite_fixture_command(
        &sidecar.backend,
        "credential.create",
        "device-wait-owner",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"wait-owner",
            "name":"wait-owner","prefix":"tofu_live_","scopes":["conversations"],
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
            "secret_hash":format!("{:x}", Sha256::digest(OWNER_TOKEN)),
        }),
    );
    seed_wait(&sidecar, OWNER_ID, "wait-own", "conv-own", true);
    seed_wait(&sidecar, foreign, "wait-foreign", "conv-foreign", true);
    let app = ComposedHttp::start(&root, &storage);
    (root, storage, sidecar, app)
}

#[test]
fn public_sqlite_desktop_device_waits_cancels_without_a_prior_list() {
    let (root, _storage, sidecar, app) = fixture();
    let result = app.request(
        "POST",
        &format!("{LIST}/wait-own/cancel"),
        OWNER_TOKEN,
        Some(json!({})),
        200,
    );
    assert_eq!(result["data"]["state"], "cancelled");
    drop(app);
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_sqlite_desktop_device_waits_list_and_cancel_by_owner() {
    let (root, storage, sidecar, app) = fixture();
    let foreign = OWNER_ID + 1;
    let list =
        |path: &str| app.request("GET", path, OWNER_TOKEN, None, 200)["data"]["waits"].clone();
    let own = list(LIST);
    assert_eq!(own.as_array().unwrap().len(), 1);
    assert_eq!(own[0]["waitId"], "wait-own");
    assert_eq!(own[0]["state"], "pending");
    assert!(own[0].get("wake").is_none());
    assert!(own[0]["device"].get("key").is_none());
    let cancel = |id: &str, status| {
        app.request(
            "POST",
            &format!("{LIST}/{id}/cancel"),
            OWNER_TOKEN,
            Some(json!({})),
            status,
        )
    };
    cancel("wait-foreign", 404);
    let client = sidecar.client(&storage);
    for (operation, body) in [
        (
            "record.list",
            json!({"namespace":WAITS,"prefix":format!("{foreign}:")}),
        ),
        (
            "record.get",
            json!({"namespace":WAITS,"key":format!("{foreign}:wait-foreign")}),
        ),
        (
            "record.list",
            json!({"namespace":PENDING,"prefix":format!("{OWNER_ID}:"),"after_key":format!("{foreign}:{DEVICE_KEY}:conv-foreign")}),
        ),
    ] {
        assert_eq!(
            client
                .query(operation, body.as_object(), None, None)
                .unwrap_err()
                .code,
            "database_forbidden"
        );
    }
    let device_page = json!({
        "namespace":PENDING,
        "prefix":format!("{OWNER_ID}:{DEVICE_KEY}:"),
        "after_key":format!("{OWNER_ID}:{}:conv-own", "a".repeat(32)),
    });
    assert_eq!(
        client
            .query("record.list", device_page.as_object(), None, None)
            .unwrap_err()
            .code,
        "database_forbidden",
    );
    let read = |namespace, key| {
        let body = json!({"namespace":namespace,"key":key});
        let spec = &tofu_sql_authority::ops::registry()["record.get"];
        sidecar
            .backend
            .query(
                |session| (spec.handler)(session, body.as_object().unwrap()),
                Instant::now() + WATCHDOG,
            )
            .unwrap()
    };
    let own_key = format!("{OWNER_ID}:wait-own");
    let mut forged = read(WAITS, own_key.clone())["value"].clone();
    forged["state"] = json!("cancelled");
    forged["closeReason"] = json!("owner_cancelled");
    forged["closedAt"] = json!(now_unix_ms());
    forged["reason"] = json!("Changed outside the cancellation contract");
    let put = json!({"namespace":WAITS, "key":own_key, "expected_version":1, "value":forged});
    assert_eq!(
        client
            .command(
                "record.put",
                put.as_object(),
                Some("forged-desktop-wait-cancel"),
                None
            )
            .unwrap_err()
            .code,
        "database_forbidden"
    );
    assert_eq!(list(LIST), own);
    let write_schema = |sql: &str| {
        sidecar
            .backend
            .command(
                "test.desktop_wait_schema",
                "",
                None,
                &|session| {
                    session.execute(sql, &[])?;
                    Ok(Value::Null)
                },
                Instant::now() + WATCHDOG,
                false,
                None,
            )
            .unwrap();
    };
    let pointer = format!("{OWNER_ID}:{DEVICE_KEY}:conv-own");
    write_schema(concat!(
        "CREATE TRIGGER force_device_wait_cancel_failure BEFORE DELETE ON storage_records ",
        "WHEN OLD.namespace = 'desktop.device_wait.pending.v1' BEGIN ",
        "SELECT RAISE(ABORT, 'test-only pending wait index deletion failure'); END",
    ));
    cancel("wait-own", 500);
    assert_eq!(list(LIST), own);
    assert_eq!(read(WAITS, format!("{OWNER_ID}:wait-own"))["version"], 1);
    assert_eq!(
        read(PENDING, pointer.clone())["value"]["waitId"],
        "wait-own"
    );
    write_schema("DROP TRIGGER force_device_wait_cancel_failure");
    let cancelled = cancel("wait-own", 200)["data"].clone();
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(cancelled["closeReason"], "owner_cancelled");
    assert!(cancelled["closedAt"].as_u64().unwrap() >= 1000);
    assert_eq!(cancel("wait-own", 200)["data"], cancelled);
    assert_eq!(read(WAITS, format!("{OWNER_ID}:wait-own"))["version"], 2);
    assert!(read(PENDING, pointer.clone()).is_null());
    assert_eq!(list(LIST), json!([]));
    assert_eq!(
        list(&format!("{LIST}?includeClosed=true")),
        json!([cancelled])
    );
    assert_eq!(
        read(WAITS, format!("{foreign}:wait-foreign"))["value"]["state"],
        "pending"
    );
    assert_eq!(
        read(PENDING, format!("{foreign}:{DEVICE_KEY}:conv-foreign"))["value"]["waitId"],
        "wait-foreign"
    );

    seed_wait(&sidecar, OWNER_ID, "wait-stale", "conv-own", false);
    seed_wait(&sidecar, OWNER_ID, "wait-newer", "conv-own", true);
    cancel("wait-stale", 200);
    assert_eq!(read(PENDING, pointer)["value"]["waitId"], "wait-newer");
    assert_eq!(list(LIST)[0]["waitId"], "wait-newer");

    drop(client);
    drop(app);
    drop(sidecar);
    let reopened = SqlSidecar::start(&root, &storage);
    let app = ComposedHttp::start(&root, &storage);
    assert_eq!(
        app.request(
            "POST",
            &format!("{LIST}/wait-own/cancel"),
            OWNER_TOKEN,
            Some(json!({})),
            200
        )["data"],
        cancelled,
    );
    assert_eq!(
        app.request("GET", LIST, OWNER_TOKEN, None, 200)["data"]["waits"][0]["waitId"],
        "wait-newer",
    );
    drop(app);
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}

const REGISTERED_NODE: &str = "registered-wait-desktop";
const WAIT_CONVERSATION: &str = "device-wait-registration";

fn fixture_command(sidecar: &SqlSidecar, operation: &str, command: &str, payload: Value) -> Value {
    let spec = &tofu_sql_authority::ops::registry()[operation];
    let mut result = sidecar
        .backend
        .command(
            operation,
            &format!("{:x}", Sha256::digest(payload.to_string())),
            Some(command),
            &|session| {
                let payload = payload.as_object().unwrap();
                let result = (spec.handler)(session, payload)?;
                match spec.after {
                    Some(after) => after(session, operation, payload, result),
                    None => Ok(result),
                }
            },
            Instant::now() + WATCHDOG,
            spec.receipt_required,
            spec.transaction_timeout_s,
        )
        .unwrap();
    if result["_storageCommitContract"].is_string() {
        result["value"].take()
    } else {
        result
    }
}

fn start_registration_attempt(fixture_command: impl Fn(&str, &str, Value) -> Value) -> Value {
    let node = REGISTERED_NODE;
    let device_hash = format!("{:x}", Sha256::digest(format!("id:{node}")));
    let device_key = &device_hash[..32];
    let conversation = WAIT_CONVERSATION;
    fixture_command(
        "record.put",
        "fixture-active-node",
        json!({
            "namespace":"desktop.node.v1","key":format!("{OWNER_ID}:{node}"),"expected_version":0,
            "value":{"version":1,"owner":OWNER_ID,"nodeId":node,"state":"active"},
        }),
    );
    fixture_command(
        "conversation.create",
        "fixture-create-wait-conversation",
        json!({
            "conv_id":conversation,"user_id":OWNER_ID,"settings":{"desktopEnabled":true},
        }),
    );
    let birth = fixture_command(
        "turn.create_pair",
        "fixture-birth-wait-conversation",
        json!({
            "conversation_id":conversation,"user_id":OWNER_ID,"command_id":"fixture-birth-wait-conversation",
            "input_projection":{"content":"Wait for the selected device when offline"},
            "dispatch_mode":"conversation_executor","dispatch_worker":true,
            "config":{"model":"wait-model","schedulerEnabled":true,"desktopEnabled":true,"toolSchemas":[{}],"_attended":true},
        }),
    );
    let attempt = &birth["attempt"]["attemptId"];
    let turn = &birth["turn"]["turnId"];
    let task = &birth["attempt"]["taskId"];
    let worker = "desktop-wait-resident-fixture";
    let job = fixture_command(
        "worker_job.claim_next",
        "fixture-claim-wait-attempt",
        json!({
            "worker_id":worker,"user_id":OWNER_ID,"task_kinds":["conversation-attempt"],"now_ms":now_unix_ms(),
        }),
    );
    assert_eq!(job["taskId"], *task, "{job}");
    let claim = json!({"worker_id":worker,"fencing_token":job["fencingToken"]});
    let started = fixture_command(
        "turn.attempt.start",
        "fixture-start-wait-attempt",
        json!({
            "user_id":OWNER_ID,"attempt_id":attempt,"task_id":task,"worker_claim":claim,
        }),
    );
    assert_eq!(started["status"], "running", "{started}");
    json!({
        "namespace":WAITS,
        "device_wait_registration":{
            "conversationId":conversation,"turnId":turn,"attemptId":attempt,"workerClaim":claim,
            "device":{"selector":node,"agentId":node,"name":null,"key":device_key},"reason":"Wait for fixture desktop",
        },
    })
}

#[test]
fn sqlite_desktop_device_waits_registration_is_fenced_and_atomic() {
    let (root, storage, sidecar, app) = fixture();
    let mut body = start_registration_attempt(|operation, command, body| {
        fixture_command(&sidecar, operation, command, body)
    });
    let turn = body["device_wait_registration"]["turnId"].clone();
    let task = format!(
        "conversation-attempt:{}",
        body["device_wait_registration"]["attemptId"]
            .as_str()
            .unwrap()
    );
    let conversation = WAIT_CONVERSATION;
    let client = sidecar.client(&storage);
    let register =
        |id, payload: &Value| client.command("record.put", payload.as_object(), Some(id), None);
    for (field, value) in [
        ("conversationId", json!("other-conversation")),
        ("turnId", json!("other-turn")),
        (
            "workerClaim",
            json!({"worker_id":"another-worker","fencing_token":1}),
        ),
    ] {
        let mut changed = body.clone();
        changed["device_wait_registration"][field] = value;
        assert_eq!(
            register(field, &changed).unwrap_err().code,
            "database_conflict"
        );
    }
    let set_desktop_enabled = |enabled| {
        fixture_command(
            &sidecar,
            "conversation.settings.update",
            if enabled {
                "enable-device-wait"
            } else {
                "disable-device-wait"
            },
            json!({"conv_id":conversation,"user_id":OWNER_ID,"updates":{"desktopEnabled":enabled}}),
        )
    };
    assert_eq!(set_desktop_enabled(false)["applied"], true);
    assert_eq!(
        register("attended-without-saved-desktop", &body)
            .unwrap_err()
            .code,
        "database_forbidden",
    );
    assert_eq!(set_desktop_enabled(true)["applied"], true);
    let mut forged = body.clone();
    forged["tenant_id"] = json!("foreign");
    assert_eq!(
        register("foreign-tenant", &forged).unwrap_err().code,
        "database_forbidden"
    );

    let write_schema = |sql: &str| {
        sidecar
            .backend
            .command(
                "test.device_wait_registration_schema",
                "",
                None,
                &|session| {
                    session.execute(sql, &[])?;
                    Ok(Value::Null)
                },
                Instant::now() + WATCHDOG,
                false,
                None,
            )
            .unwrap()
    };
    let history = || {
        app.request(
            "GET",
            &format!("{LIST}?includeClosed=true"),
            OWNER_TOKEN,
            None,
            200,
        )["data"]["waits"]
            .clone()
    };
    let original_history = history();
    write_schema(concat!(
        "CREATE TRIGGER force_device_wait_registration_failure BEFORE INSERT ON storage_records ",
        "WHEN NEW.namespace='desktop.device_wait.pending.v1' BEGIN ",
        "SELECT RAISE(ABORT, 'test-only pending pointer write failure'); END"
    ));
    assert!(register("atomic-wait-registration", &body).is_err());
    assert_eq!(history(), original_history);
    write_schema("DROP TRIGGER force_device_wait_registration_failure");
    let admitted = register("atomic-wait-registration", &body).unwrap();
    assert_eq!(admitted["created"], true);
    assert_eq!(
        admitted["wait"]["source"],
        json!({"taskId":task,"turnId":turn})
    );
    assert_eq!(
        admitted["wait"]["wake"]["toolsConfig"],
        json!({"model":"wait-model","schedulerEnabled":true})
    );
    assert_eq!(
        register("atomic-wait-registration", &body).unwrap(),
        admitted
    );
    body["device_wait_registration"]["reason"] = json!("A new call reuses the pending wait");
    let repeated = register("second-wait-registration", &body).unwrap();
    assert_eq!(repeated, json!({"wait":admitted["wait"],"created":false}));
    drop(client);
    drop(app);
    drop(sidecar);
    let sidecar = SqlSidecar::start(&root, &storage);
    let app = ComposedHttp::start(&root, &storage);
    let wait_id = admitted["wait"]["waitId"].as_str().unwrap();
    let listed = app.request("GET", LIST, OWNER_TOKEN, None, 200);
    assert_eq!(
        listed["data"]["waits"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|wait| wait["waitId"] == wait_id)
            .count(),
        1
    );
    let cancelled = app.request(
        "POST",
        &format!("{LIST}/{wait_id}/cancel"),
        OWNER_TOKEN,
        Some(json!({})),
        200,
    );
    assert_eq!(cancelled["data"]["state"], "cancelled");
    drop(app);
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sqlite_desktop_device_waits_wake_is_fenced_atomic_and_replayable() {
    use tofu_db::desktop_device_waits::{DELIVER, REGISTER};
    use tofu_sql_authority::params;

    const BRIDGE: &str = "native-wait-bridge";
    let (root, storage, sidecar, app) = fixture();
    let registration = start_registration_attempt(|operation, command, body| {
        fixture_command(&sidecar, operation, command, body)
    });
    let client = sidecar.client(&storage);
    let wait = client
        .command(
            "record.put",
            registration.as_object(),
            Some("register-before-wake"),
            None,
        )
        .unwrap()["wait"]
        .clone();
    let wait_id = wait["waitId"].as_str().unwrap();
    let wait_created = wait["createdAt"].as_u64().unwrap();
    let setup = |operation, command, body| fixture_command(&sidecar, operation, command, body);
    setup(
        "credential.create",
        "native-wait-bridge-credential",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":BRIDGE,"name":"Test wait bridge",
            "prefix":"tofu_live_","secret_hash":"a".repeat(64),"scopes":["agents:bridge"],
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
        }),
    );
    setup(
        "record.put",
        "native-wait-node-binding",
        json!({
            "namespace":"desktop.node.v1","key":format!("{OWNER_ID}:{REGISTERED_NODE}"),"expected_version":1,
            "value":{"version":1,"owner":OWNER_ID,"nodeId":REGISTERED_NODE,"state":"active","credentialId":BRIDGE},
        }),
    );
    setup(
        "record.put",
        "native-wait-reverse-binding",
        json!({
            "namespace":"desktop.node.credential.v1","key":format!("{OWNER_ID}:{BRIDGE}"),"expected_version":0,
            "value":{"version":1,"owner":OWNER_ID,"nodeId":REGISTERED_NODE,"credentialId":BRIDGE},
        }),
    );

    let wake = |id, body: &Value| client.command("record.put", body.as_object(), Some(id), None);
    let mut body = json!({
        "namespace":WAITS,
        DELIVER:{
            "waitId":wait_id,"agentId":REGISTERED_NODE,"credentialId":BRIDGE,"connectionEpoch":1,
            "observedAt":wait_created,"connectedAt":wait_created,
        },
    });
    let mut wrong = body.clone();
    wrong[DELIVER]["credentialId"] = json!("unrelated-bridge");
    assert_eq!(
        wake("wrong-bridge", &wrong).unwrap_err().code,
        "database_forbidden"
    );
    wrong = body.clone();
    wrong["tenant_id"] = json!("foreign");
    assert_eq!(
        wake("wrong-tenant", &wrong).unwrap_err().code,
        "database_forbidden"
    );
    wrong = body.clone();
    wrong[DELIVER]["observedAt"] = json!(wait_created - 1);
    wrong[DELIVER]["connectedAt"] = json!(wait_created - 1);
    assert_eq!(
        wake("observation-before-wait", &wrong).unwrap()["outcome"],
        "stale"
    );
    assert_eq!(wake("still-running", &body).unwrap()["outcome"], "busy");

    let attempt = registration[REGISTER]["attemptId"].as_str().unwrap();
    setup(
        "turn.event.record",
        "finish-registering-turn",
        json!({
            "user_id":OWNER_ID,"attempt_id":attempt,"task_id":format!("conversation-attempt:{attempt}"),
            "worker_claim":registration[REGISTER]["workerClaim"],"terminal":true,"status":"completed",
            "projection":{"content":"Waiting for the device."},
            "settlement":{"outcome":"completed","cause":"completed","resumeOptions":[]},
        }),
    );
    let set_plan = |enabled, id| {
        setup(
            "conversation.settings.update",
            id,
            json!({
                "conv_id":WAIT_CONVERSATION,"user_id":OWNER_ID,"updates":{"planMode":enabled},
            }),
        )
    };
    set_plan(true, "set-planning");
    assert_eq!(wake("planning", &body).unwrap()["outcome"], "busy");
    set_plan(false, "finish-planning");
    setup(
        "queue.enqueue",
        "enqueue-existing-goal",
        json!({
            "conv_id":WAIT_CONVERSATION,"user_id":OWNER_ID,"queue_id":"existing-goal",
            "kind":"goal_continuation","priority":100,"message":{"text":"Continue goal"},"config":{},
        }),
    );
    assert_eq!(wake("existing-goal", &body).unwrap()["outcome"], "busy");
    let queued =
        sidecar
            .backend
            .query(
                |session| {
                    Ok(json!(session.fetch_one(
            "SELECT id FROM storage_queue_items WHERE user_id=? AND conv_id=? AND id=?",
            &params![OWNER_ID as i64, WAIT_CONVERSATION, "existing-goal"],
        )?.is_some()))
                },
                Instant::now() + WATCHDOG,
            )
            .unwrap();
    assert_eq!(queued, true);
    setup(
        "queue.remove",
        "remove-existing-goal",
        json!({
            "conv_id":WAIT_CONVERSATION,"user_id":OWNER_ID,"queue_id":"existing-goal",
        }),
    );

    let stop = now_unix_ms();
    let stop_key = format!("{OWNER_ID}:{:x}", Sha256::digest(WAIT_CONVERSATION));
    setup(
        "record.put",
        "stop-before-device-observation-can-wake",
        json!({
            "namespace":"conversation.pending_abort.v1","key":stop_key,"expected_version":0,
            "value":{"owner":OWNER_ID,"conversationId":WAIT_CONVERSATION,"occurredAt":stop as f64 / 1000.0},
        }),
    );
    assert_eq!(
        wake("observed-before-stop", &body).unwrap()["outcome"],
        "busy"
    );
    // The real sidecar clock must observe a later millisecond than the Stop.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let fresh = now_unix_ms();
    assert!(fresh > stop);
    body[DELIVER]["connectionEpoch"] = json!(2);
    body[DELIVER]["observedAt"] = json!(fresh);
    body[DELIVER]["connectedAt"] = json!(fresh);

    let count = |statement| {
        sidecar
            .backend
            .query(
                |session| {
                    let row = session
                        .fetch_one(statement, &params![OWNER_ID as i64])?
                        .unwrap();
                    Ok(json!(row.int("amount")?))
                },
                Instant::now() + WATCHDOG,
            )
            .unwrap()
            .as_i64()
            .unwrap()
    };
    let evidence = || {
        [
            count("SELECT COUNT(*) AS amount FROM storage_conversation_turns WHERE user_id=?"),
            count("SELECT COUNT(*) AS amount FROM storage_worker_jobs WHERE user_id=?"),
            count("SELECT COUNT(*) AS amount FROM storage_conversation_changes WHERE user_id=?"),
        ]
    };
    let original = evidence();
    let write_schema = |sql| {
        sidecar
            .backend
            .command(
                "test.desktop_wake_schema",
                "",
                None,
                &|session| {
                    session.execute(sql, &[])?;
                    Ok(Value::Null)
                },
                Instant::now() + WATCHDOG,
                false,
                None,
            )
            .unwrap()
    };
    write_schema(concat!(
        "CREATE TRIGGER force_desktop_wake_failure BEFORE DELETE ON storage_records ",
        "WHEN OLD.namespace='desktop.device_wait.pending.v1' BEGIN ",
        "SELECT RAISE(ABORT, 'test-only wake index retirement failure'); END"
    ));
    assert!(wake("atomic-device-wake", &body).is_err());
    assert_eq!(evidence(), original);
    let still_pending = app.request("GET", LIST, OWNER_TOKEN, None, 200);
    assert!(still_pending["data"]["waits"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["waitId"] == wait_id));
    write_schema("DROP TRIGGER force_desktop_wake_failure");
    let admitted = wake("atomic-device-wake", &body).unwrap();
    assert_eq!(admitted["outcome"], "started", "{admitted}");
    assert_eq!(admitted["wait"]["state"], "delivered");
    assert_eq!(admitted["wait"]["delivery"]["connectionEpoch"], 2);
    let after = evidence();
    assert_eq!(after[0], original[0] + 2);
    assert_eq!(after[1], original[1] + 1);
    assert!(after[2] > original[2]);
    assert_eq!(wake("atomic-device-wake", &body).unwrap(), admitted);
    assert_eq!(wake("separate-retry", &body).unwrap()["outcome"], "closed");
    assert_eq!(evidence(), after);
    drop(client);
    drop(app);
    drop(sidecar);

    let reopened = SqlSidecar::start(&root, &storage);
    let app = ComposedHttp::start(&root, &storage);
    let client = reopened.client(&storage);
    assert_eq!(
        client
            .command(
                "record.put",
                body.as_object(),
                Some("atomic-device-wake"),
                None
            )
            .unwrap(),
        admitted
    );
    let history = app.request(
        "GET",
        &format!("{LIST}?includeClosed=true"),
        OWNER_TOKEN,
        None,
        200,
    );
    let closed = history["data"]["waits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["waitId"] == wait_id)
        .unwrap();
    assert_eq!(closed["delivery"], admitted["wait"]["delivery"]);
    let worker = client
        .query(
            "worker_job.get",
            json!({
                "user_id":OWNER_ID,"task_id":admitted["execution_task_id"],
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(worker["status"], "queued");
    let attempt = client.query("turn.attempt.get", json!({
        "user_id":OWNER_ID,"attempt_id":worker["payload"]["attemptId"],"include_execution_config":true,
    }).as_object(), None, None).unwrap();
    assert_eq!(attempt["config"]["model"], "wait-model");
    assert_eq!(attempt["config"]["desktopEnabled"], true);
    assert!(attempt["config"]["toolSchemas"].is_null());
    drop(client);
    drop(app);
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}

fn settle_wait_source(setup: &impl Fn(&str, &str, Value) -> Value, registration: &Value) {
    use tofu_db::desktop_device_waits::REGISTER;
    let attempt = registration[REGISTER]["attemptId"].as_str().unwrap();
    setup(
        "turn.event.record",
        "source-turn-complete-before-reconnect",
        json!({
            "user_id":OWNER_ID,"attempt_id":attempt,"task_id":format!("conversation-attempt:{attempt}"),
            "worker_claim":registration[REGISTER]["workerClaim"],"terminal":true,"status":"completed",
            "projection":{"content":"Waiting for the device."},
            "settlement":{"outcome":"completed","cause":"completed","resumeOptions":[]},
        }),
    );
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum WaitObservationOrder {
    RegistrationFirst,
    PollFirst,
    DelayedPublication,
}

fn seed_public_v3_wait_foreign_credential(setup: impl Fn(&str, &str, Value) -> Value) {
    const FOREIGN: &str = "tofu_live_foreign_wait_bridge_fixture";
    setup(
        "credential.create",
        "foreign-wait-bridge",
        json!({
            "owner_user_id": OWNER_ID + 1, "tenant_id": "", "credential_id": "foreign-wait-bridge",
            "name": "foreign-wait-bridge", "prefix": "tofu_live_",
            "secret_hash": format!("{:x}", Sha256::digest(FOREIGN)),
            "scopes": json!(["agents:bridge"]), "rate_limit_rpm": 0, "rate_limit_tpd": 0,
            "created_at": now_unix_ms() as f64 / 1000.0,
        }),
    );
}

fn public_v3_wait_observation(
    root: &std::path::Path,
    storage: &std::path::Path,
    client: &super::StorageV2Client,
    setup: impl Fn(&str, &str, Value) -> Value,
    seed_foreign: bool,
    order: WaitObservationOrder,
) {
    const BRIDGE: &str = "active-wait-bridge";
    const TOKEN: &str = "tofu_live_active_wait_bridge_fixture";
    const STALE: &str = "tofu_live_old_wait_bridge_fixture";
    const FOREIGN: &str = "tofu_live_foreign_wait_bridge_fixture";
    for (owner, credential, token, scopes) in [
        (
            OWNER_ID,
            "wait-poll-owner",
            OWNER_TOKEN,
            json!(["conversations"]),
        ),
        (OWNER_ID, BRIDGE, TOKEN, json!(["agents:bridge"])),
        (OWNER_ID, "old-wait-bridge", STALE, json!(["agents:bridge"])),
    ] {
        setup(
            "credential.create",
            credential,
            json!({
                "owner_user_id":owner,"tenant_id":"","credential_id":credential,"name":credential,
                "prefix":"tofu_live_","secret_hash":format!("{:x}", Sha256::digest(token)),
                "scopes":scopes,"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
            }),
        );
    }
    if seed_foreign {
        seed_public_v3_wait_foreign_credential(&setup);
    }
    let registration = start_registration_attempt(&setup);
    setup(
        "record.put",
        "active-wait-node-binding",
        json!({
            "namespace":"desktop.node.v1","key":format!("{OWNER_ID}:{REGISTERED_NODE}"),"expected_version":1,
            "value":{"version":1,"owner":OWNER_ID,"nodeId":REGISTERED_NODE,"state":"active","credentialId":BRIDGE,
                     "name":"Wake fixture","platform":"linux","kind":"server","origin":"pairing"},
        }),
    );
    let bind_reverse = || {
        setup(
            "record.put",
            "active-wait-reverse-binding",
            json!({
                "namespace":"desktop.node.credential.v1","key":format!("{OWNER_ID}:{BRIDGE}"),"expected_version":0,
                "value":{"version":1,"owner":OWNER_ID,"nodeId":REGISTERED_NODE,"credentialId":BRIDGE},
            }),
        );
    };
    if order != WaitObservationOrder::DelayedPublication {
        bind_reverse();
    }
    let poll = |app: &ComposedHttp, token, statuses: &[u16]| {
        app.request_with_auth(
        "POST", "/api/desktop/poll", &format!("X-Bridge-Secret: {token}"),
        Some(json!({"agent":{
            "agent_id":REGISTERED_NODE,"protocol_version":3,"execution_slots":1,"active_command_ids":[],
            "protocol_features":{"resource_manifest":1},
        }})), statuses,
    )
    };
    if order == WaitObservationOrder::PollFirst {
        let app = ComposedHttp::start(root, storage);
        poll(&app, TOKEN, &[200]);
        let register = |key| {
            client
                .command("record.put", registration.as_object(), Some(key), None)
                .unwrap()
        };
        let answer =
            json!({"outcome":"online","agentId":REGISTERED_NODE,"created":false,"wait":null});
        assert_eq!(register("poll-first-online"), answer);
        let list = || {
            client
                .query(
                    "record.list",
                    json!({
                        "namespace":WAITS,"prefix":format!("{OWNER_ID}:"),
                    })
                    .as_object(),
                    None,
                    None,
                )
                .unwrap()
        };
        assert_eq!(list(), json!([]));
        drop(app);
        assert_eq!(register("stored-observation-after-ingress-stops"), answer);
        assert_eq!(list(), json!([]));
        setup(
            "credential.revoke",
            "revoke-positively-observed-bridge",
            json!({
                "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":BRIDGE,
                "revoked_at":now_unix_ms() as f64 / 1000.0,
            }),
        );
        let parked = register("after-observed-credential-revocation");
        assert_eq!(parked["created"], true, "{parked}");
        assert_eq!(parked["wait"]["state"], "pending");
        assert_eq!(list().as_array().unwrap().len(), 1);
        return;
    }
    let delayed = if order == WaitObservationOrder::DelayedPublication {
        let app = ComposedHttp::start(root, storage);
        let accepted = poll(&app, TOKEN, &[200]);
        assert_eq!(accepted["manifest_resync_required"], true);
        let observed = (accepted["server_time"].as_f64().unwrap() * 1000.0) as u64;
        // Advance the fixture past the accepted observation's millisecond.
        std::thread::sleep(std::time::Duration::from_millis(2));
        Some((app, observed))
    } else {
        None
    };
    let pending = client
        .command(
            "record.put",
            registration.as_object(),
            Some("wait-via-v3"),
            None,
        )
        .unwrap()["wait"]
        .clone();
    let wait_id = pending["waitId"].as_str().unwrap();
    if let Some((app, observed)) = delayed {
        use tofu_db::desktop_device_waits::OBSERVE;
        assert!(pending["createdAt"].as_u64().unwrap() > observed);
        bind_reverse();
        assert_eq!(
            client
                .command(
                    "credential.touch",
                    json!({
                        "owner_user_id":OWNER_ID,OBSERVE:{
                            "agentId":REGISTERED_NODE,"credentialId":BRIDGE,"connectionEpoch":1,
                            "observedAt":observed,"connectedAt":observed,
                        },
                    })
                    .as_object(),
                    None,
                    None
                )
                .unwrap()["newConnection"],
            true,
        );
        settle_wait_source(&setup, &registration);
        poll(&app, TOKEN, &[200]);
        let history = app.request(
            "GET",
            &format!("{LIST}?includeClosed=true"),
            OWNER_TOKEN,
            None,
            200,
        );
        let delivered = history["data"]["waits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|wait| wait["waitId"] == wait_id)
            .unwrap();
        assert_eq!(delivered["state"], "delivered", "{history}");
        assert_eq!(delivered["delivery"]["connectionEpoch"], 1);
        assert_eq!(delivered["delivery"]["connectedAt"], observed);
        return;
    }
    setup(
        "record.put",
        "unrelated-wait-record",
        json!({
            "namespace":WAITS,"key":format!("{OWNER_ID}:unrelated-wait"),"expected_version":0,
            "value":{"version":1,"owner":OWNER_ID,"waitId":"unrelated-wait","state":"pending",
                "conversationId":WAIT_CONVERSATION,"device":{"selector":"unrelated","agentId":"unrelated","name":null,"key":DEVICE_KEY},
                "reason":"Wait for a different desktop","wake":{"toolsConfig":{},"overrides":{}},
                "source":{"taskId":"fixture-task","turnId":null},"createdAt":now_unix_ms(),
                "delivery":null,"closedAt":null,"closeReason":null},
        }),
    );
    setup(
        "record.put",
        "unrelated-wait-index",
        json!({
            "namespace":PENDING,"key":format!("{OWNER_ID}:{DEVICE_KEY}:{WAIT_CONVERSATION}"),"expected_version":0,
            "value":{"version":1,"owner":OWNER_ID,"waitId":"unrelated-wait","conversationId":WAIT_CONVERSATION,"deviceKey":DEVICE_KEY},
        }),
    );
    let history = |app: &ComposedHttp| {
        app.request(
            "GET",
            &format!("{LIST}?includeClosed=true"),
            OWNER_TOKEN,
            None,
            200,
        )["data"]["waits"]
            .as_array()
            .unwrap()
            .clone()
    };
    let job_list = || {
        client
            .query(
                "worker_job.active.list",
                json!({
                    "user_id":OWNER_ID,"task_kinds":["conversation-attempt"],
                })
                .as_object(),
                None,
                None,
            )
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    };

    let app = ComposedHttp::start(root, storage);
    let initial = job_list();
    for token in [STALE, FOREIGN] {
        poll(&app, token, &[200, 401, 403, 503]);
        assert_eq!(job_list(), initial);
        assert!(history(&app)
            .iter()
            .any(|row| row["waitId"] == wait_id && row["state"] == "pending"));
    }
    let busy = poll(&app, TOKEN, &[200]);
    assert_eq!(busy["commands"], json!([]));
    assert!(history(&app)
        .iter()
        .any(|row| row["waitId"] == wait_id && row["state"] == "pending"));
    assert_eq!(job_list(), initial);
    settle_wait_source(&setup, &registration);
    let baseline = job_list();
    poll(&app, TOKEN, &[200]);
    assert!(history(&app)
        .iter()
        .any(|row| row["waitId"] == wait_id && row["state"] == "pending"));
    assert_eq!(job_list(), baseline);
    drop(app);

    // The first accepted poll of the reopened ingress is a fresh connection
    // observation without inventing a heartbeat window for the fixture.
    let app = ComposedHttp::start(root, storage);
    let connected = poll(&app, TOKEN, &[200]);
    assert_eq!(connected["commands"], json!([]));
    let afterward = history(&app);
    let delivered = afterward
        .iter()
        .find(|row| row["waitId"] == wait_id)
        .unwrap();
    assert_eq!(delivered["state"], "delivered", "{afterward:?}");
    assert_eq!(delivered["delivery"]["agentId"], REGISTERED_NODE);
    assert_eq!(delivered["delivery"]["disposition"], "started");
    assert!(afterward
        .iter()
        .any(|row| row["waitId"] == "unrelated-wait" && row["state"] == "pending"));
    let after = job_list();
    let new: Vec<_> = after
        .iter()
        .filter(|job| baseline.iter().all(|old| old["taskId"] != job["taskId"]))
        .collect();
    assert_eq!(new.len(), 1);
    assert_eq!(new[0]["status"], "queued");
    assert_eq!(new[0]["conversationId"], WAIT_CONVERSATION);
    poll(&app, TOKEN, &[200]);
    assert_eq!(job_list(), after);
    assert_eq!(history(&app), afterward);
}

fn sqlite_public_v3_wait(order: WaitObservationOrder) {
    let root = unique_test_dir("sqlite-desktop-real-wake");
    let storage = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    let client = sidecar.client(&storage);
    public_v3_wait_observation(
        &root,
        &storage,
        &client,
        |operation, command, value| fixture_command(&sidecar, operation, command, value),
        true,
        order,
    );
    drop(client);
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}

fn tofudb_public_v3_wait(order: WaitObservationOrder) {
    let root = unique_test_dir("tofudb-desktop-real-wake");
    let storage = root.join("storage.json");
    let db_dir = {
        let foreign_backend =
            super::IsolatedTofuDb::open_or_init_for_owner(root.join("db"), OWNER_ID + 1);
        let foreign_client = foreign_backend.client();
        seed_public_v3_wait_foreign_credential(|operation, command, value| {
            foreign_client
                .command(operation, value.as_object(), Some(command), None)
                .unwrap()
        });
        drop(foreign_client);
        foreign_backend.shutdown()
    };
    let backend = super::IsolatedTofuDb::open_or_init(db_dir);
    backend.write_storage_config(&storage);
    let client = backend.client();
    public_v3_wait_observation(
        &root,
        &storage,
        &client,
        |operation, command, value| {
            client
                .command(operation, value.as_object(), Some(command), None)
                .unwrap()
        },
        false,
        order,
    );
    drop(client);
    drop(backend);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_v3_desktop_wait_sqlite_reconnect_creates_one_owned_job() {
    sqlite_public_v3_wait(WaitObservationOrder::RegistrationFirst);
}

#[test]
fn public_v3_desktop_wait_tofudb_reconnect_creates_one_owned_job() {
    tofudb_public_v3_wait(WaitObservationOrder::RegistrationFirst);
}

#[test]
fn public_v3_desktop_wait_sqlite_poll_wins_registration_race() {
    sqlite_public_v3_wait(WaitObservationOrder::PollFirst);
}

#[test]
fn public_v3_desktop_wait_tofudb_poll_wins_registration_race() {
    tofudb_public_v3_wait(WaitObservationOrder::PollFirst);
}

#[test]
fn public_v3_desktop_wait_sqlite_delayed_observation_is_caught_up() {
    sqlite_public_v3_wait(WaitObservationOrder::DelayedPublication);
}

#[test]
fn public_v3_desktop_wait_tofudb_delayed_observation_is_caught_up() {
    tofudb_public_v3_wait(WaitObservationOrder::DelayedPublication);
}

fn exercise_public_resident_await_device(
    root: &std::path::Path,
    storage: &std::path::Path,
    client: &super::StorageV2Client,
    setup: impl Fn(&str, &str, Value) -> Value,
    seed_model: impl Fn(&std::path::Path, &str),
) {
    use super::{
        read_http_post_json, read_turn_record, sse_chunk, sse_finish, sse_text, sse_tool_call,
        wait_until, MockHttpServer, ResidentChild,
    };
    use std::io::Write;

    const CHAT_TOKEN: &str = "tofu_live_await_device_resident_owner";
    const ONLINE_TOKEN: &str = "tofu_live_await_device_online_bridge";
    const PARKED_TOKEN: &str = "tofu_live_await_device_parked_bridge";
    const FIRST_SELECTOR_TOKEN: &str = "tofu_live_await_device_selector_first";
    const SECOND_SELECTOR_TOKEN: &str = "tofu_live_await_device_selector_second";
    for (id, key, scopes) in [
        (
            "wait-resident-owner",
            CHAT_TOKEN,
            json!(["chat", "conversations"]),
        ),
        ("online-bridge", ONLINE_TOKEN, json!(["agents:bridge"])),
        ("parked-bridge", PARKED_TOKEN, json!(["agents:bridge"])),
        (
            "first-selector-bridge",
            FIRST_SELECTOR_TOKEN,
            json!(["agents:bridge"]),
        ),
        (
            "second-selector-bridge",
            SECOND_SELECTOR_TOKEN,
            json!(["agents:bridge"]),
        ),
    ] {
        setup(
            "credential.create",
            id,
            json!({
                "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":id,"name":id,"prefix":"tofu_live_",
                "secret_hash":format!("{:x}", Sha256::digest(key)),"scopes":scopes,
                "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
            }),
        );
    }
    let register = |id: &str, node: &str, name: &str| {
        setup(
            "record.put",
            &format!("fixture-node-{node}"),
            json!({
                "namespace":"desktop.node.v1","key":format!("{OWNER_ID}:{node}"),"expected_version":0,
                "value":{"version":1,"owner":OWNER_ID,"nodeId":node,"state":"active",
                    "credentialId":id,"name":name,"platform":"linux","kind":"server","origin":"pairing"},
            }),
        );
        setup(
            "record.put",
            &format!("fixture-binding-{id}"),
            json!({
                "namespace":"desktop.node.credential.v1","key":format!("{OWNER_ID}:{id}"),"expected_version":0,
                "value":{"version":1,"owner":OWNER_ID,"nodeId":node,"credentialId":id},
            }),
        );
    };
    register("online-bridge", "online-node", "Online Workstation");
    register("parked-bridge", "parked-node", "Parked Workstation");
    for (conversation, enabled) in [
        ("await-online", true),
        ("await-parked", true),
        ("await-denied", false),
        ("await-selector", true),
        ("await-ambiguous", true),
    ] {
        setup(
            "conversation.create",
            &format!("create-{conversation}"),
            json!({
                "conv_id":conversation,"user_id":OWNER_ID,"settings":{"desktopEnabled":enabled},
            }),
        );
    }

    enum Probe {
        Menu(String, usize),
        Result(String),
        Reconnected(String),
    }
    let (observed, probes) = std::sync::mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let messages = request["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        let content = last["content"].to_string();
        let find_case_and_selector = || {
            let user_text = messages
                .iter()
                .filter(|m| m["role"] == "user")
                .map(|m| m["content"].to_string())
                .collect::<Vec<_>>()
                .join("\n");
            if user_text.contains("fixture-case-online") {
                ("online", "ONLINE WORKSTATION")
            } else if user_text.contains("fixture-case-parked") {
                ("parked", "parked-node")
            } else if user_text.contains("fixture-case-selector") {
                ("selector", "STRASSE-WORKSTATION")
            } else if user_text.contains("fixture-case-ambiguous") {
                ("ambiguous", "STRASSE-WORKSTATION")
            } else {
                assert!(user_text.contains("fixture-case-denied"), "{user_text}");
                ("denied", "parked-node")
            }
        };
        let events = if last["role"] == "tool"
            && last["tool_call_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("discover-wait-"))
        {
            let (case, selector) = find_case_and_selector();
            let discovered = last["content"]
                .as_str()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|val| val["items"].as_array().cloned())
                .into_iter()
                .flatten()
                .filter(|item| item["name"] == "await_device")
                .count();
            observed
                .send(Probe::Menu(case.to_owned(), discovered))
                .unwrap();
            let args = json!({"device":selector,"reason":"Continue the controlled fixture work."});
            sse_tool_call(&format!("wait-{case}"), "await_device", &args.to_string())
                + &sse_finish("tool_calls")
        } else if last["role"] == "tool" {
            observed.send(Probe::Result(content)).unwrap();
            sse_text("I have finished this turn.\n\n[END_TURN: done]") + &sse_finish("stop")
        } else if content.contains("Device online: nonhuman notice") {
            observed.send(Probe::Reconnected(content)).unwrap();
            sse_text("I received the desktop connection notice.\n\n[END_TURN: done]")
                + &sse_finish("stop")
        } else {
            let (case, _) = find_case_and_selector();
            // `await_device` is deferred off Round-0 wire behind `search_tools`;
            // verify Round-0 does not eagerly advertise it and discover via `search_tools`.
            assert!(
                !request["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|tool| tool["function"]["name"] == "await_device"),
                "await_device should stay deferred off Round-0 wire"
            );
            sse_tool_call(
                &format!("discover-wait-{case}"),
                "search_tools",
                &json!({"query": "await_device"}).to_string(),
            ) + &sse_finish("tool_calls")
        };
        socket.write_all(crate::ONE_SHOT_SSE_HEAD).unwrap();
        sse_chunk(&mut socket, &(events + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
        socket.flush().unwrap();
    });

    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    seed_model(&data, &provider.base_url());
    let state = root.join("state.json");
    let child = ResidentChild::spawn_with_state(
        storage,
        &data,
        &root.join("control.json"),
        "",
        "fixture-await-device",
        root.join("engine.stderr"),
        Some(&state),
    );
    let app = ComposedHttp::start_with_resident(root, storage, Some(&state));
    let poll = |node, key, reported_name| {
        app.request_with_auth(
            "POST",
            "/api/desktop/poll",
            &format!("X-Bridge-Secret: {key}"),
            Some(json!({"agent":{
                "agent_id":node,"name":reported_name,"protocol_version":3,
                "execution_slots":1,"active_command_ids":[],
                "protocol_features":{"resource_manifest":1},
            }})),
            &[200],
        )
    };
    poll("online-node", ONLINE_TOKEN, "Online Workstation");
    // A real desktop client keeps its 15-second presence window fresh while a
    // Turn waits to be claimed. Under a parallel suite the claim can take
    // longer than the window, so mirror that heartbeat here. The guard joins on
    // drop, including when an assertion panics before the explicit stop.
    struct Heartbeat {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
    }
    impl Heartbeat {
        fn stop(mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
    impl Drop for Heartbeat {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
    let heartbeat = {
        let address = app.address;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stop = std::sync::Arc::clone(&stop);
        let worker = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let body = json!({"agent":{
                "agent_id":"online-node","name":"Online Workstation",
                "protocol_version":3,"execution_slots":1,"active_command_ids":[],
                "protocol_features":{"resource_manifest":1},
            }})
            .to_string();
            while !worker_stop.load(std::sync::atomic::Ordering::SeqCst) {
                // Best-effort heartbeat: a refused or slow connection is the
                // same as a desktop client that dropped off the network.
                if let Ok(mut socket) = std::net::TcpStream::connect(address) {
                    let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                    let header = format!("X-Bridge-Secret: {ONLINE_TOKEN}");
                    let _ = write!(socket,
                        "POST /api/desktop/poll HTTP/1.1\r\nHost: {address}\r\n{header}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let mut response = [0_u8; 64];
                    let _ = socket.read(&mut response);
                }
                for _ in 0..50 {
                    if worker_stop.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        });
        Heartbeat {
            stop,
            worker: Some(worker),
        }
    };
    let submit = |case: &str, advertised: usize, expected: &str| {
        let conversation = format!("await-{case}");
        let accepted = app.request(
            "POST",
            &format!("/api/v4/conversations/{conversation}/turns"),
            CHAT_TOKEN,
            Some(json!({
                "commandId":format!("await-fixture-{case}"),
                "message":{"text":format!("fixture-case-{case}")},
                "config":{"model":"gpt-4.1","desktopEnabled":true},
            })),
            200,
        );
        let turn = accepted["data"]["turn"]["turnId"].as_str().unwrap();
        match probes.recv_timeout(WATCHDOG).unwrap() {
            Probe::Menu(requested, count) => {
                assert_eq!((requested.as_str(), count), (case, advertised))
            }
            _ => panic!("Missing tool advertisement for {case}"),
        }
        match probes.recv_timeout(WATCHDOG).unwrap() {
            Probe::Result(result) => assert!(result.contains(expected), "{case}: {result}"),
            _ => panic!("Missing tool result for {case}"),
        }
        wait_until(
            &format!("{case} await_device source Turn completion"),
            || {
                let row = read_turn_record(client, OWNER_ID, &conversation, turn).ok()?;
                (row["status"] == "completed").then_some(row)
            },
        );
    };
    submit("online", 1, "is online now, so no wait was registered");
    submit("parked", 1, "Registered wait");
    submit("denied", 0, "await_device");
    let history = || {
        app.request(
            "GET",
            &format!("{LIST}?includeClosed=true"),
            CHAT_TOKEN,
            None,
            200,
        )["data"]["waits"]
            .as_array()
            .unwrap()
            .clone()
    };
    let parked = history();
    assert_eq!(parked.len(), 1, "{parked:?}");
    assert_eq!(parked[0]["conversationId"], "await-parked");
    assert_eq!(parked[0]["state"], "pending");
    poll("parked-node", PARKED_TOKEN, "Parked Workstation");
    assert!(matches!(
        probes.recv_timeout(WATCHDOG).unwrap(),
        Probe::Reconnected(content) if content.contains("agent parked-node")
    ));
    let delivered = history();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0]["waitId"], parked[0]["waitId"]);
    assert_eq!(delivered[0]["state"], "delivered");
    assert_eq!(delivered[0]["delivery"]["agentId"], "parked-node");
    poll("parked-node", PARKED_TOKEN, "Parked Workstation");
    assert_eq!(history(), delivered);

    submit("selector", 1, "Registered wait");
    let selector_wait = || {
        history()
            .into_iter()
            .find(|wait| wait["conversationId"] == "await-selector")
            .unwrap()
    };
    let unknown = selector_wait();
    assert_eq!(unknown["state"], "pending");
    assert!(unknown["device"]["agentId"].is_null());
    poll("online-node", ONLINE_TOKEN, "Straße-Workstation");
    assert_eq!(selector_wait(), unknown);

    register(
        "first-selector-bridge",
        "first-selector-node",
        "Straße-Workstation",
    );
    register(
        "second-selector-bridge",
        "second-selector-node",
        "Straße-Workstation",
    );
    let now = now_unix_ms();
    let without_observation = client
        .command(
            "record.put",
            json!({
                "namespace":"desktop.device_wait.v1","user_id":OWNER_ID,
                "device_wait_delivery":{
                    "waitId":unknown["waitId"],"agentId":"first-selector-node",
                    "credentialId":"first-selector-bridge","tenantLabel":"",
                    "connectionEpoch":1,"connectedAt":now,"observedAt":now,
                },
            })
            .as_object(),
            Some("selector-delivery-without-bridge-observation"),
            None,
        )
        .unwrap();
    assert_eq!(without_observation["outcome"], "stale");
    assert_eq!(selector_wait(), unknown);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            poll(
                "first-selector-node",
                FIRST_SELECTOR_TOKEN,
                "Other reported name",
            )
        });
        scope.spawn(|| {
            poll(
                "second-selector-node",
                SECOND_SELECTOR_TOKEN,
                "Other reported name",
            )
        });
    });
    let selected = selector_wait();
    let chosen = selected["delivery"]["agentId"].as_str().unwrap();
    assert!(matches!(
        chosen,
        "first-selector-node" | "second-selector-node"
    ));
    assert_eq!(selected["state"], "delivered");
    assert_eq!(selected["waitId"], unknown["waitId"]);
    assert_eq!(selected["device"]["agentId"], chosen);
    assert!(matches!(
        probes.recv_timeout(WATCHDOG).unwrap(),
        Probe::Reconnected(content) if content.contains(&format!("agent {chosen}"))
    ));
    poll(
        "first-selector-node",
        FIRST_SELECTOR_TOKEN,
        "Straße-Workstation",
    );
    poll(
        "second-selector-node",
        SECOND_SELECTOR_TOKEN,
        "Straße-Workstation",
    );
    assert_eq!(selector_wait(), selected);
    submit("ambiguous", 1, "Pass its agent ID");
    assert_eq!(history().len(), 2);
    heartbeat.stop();
    child.terminate_and_expect_clean_exit();
    drop(app);
    drop(provider);
}

#[test]
fn public_resident_await_device_tofudb_round_trip() {
    let root = unique_test_dir("resident-await-device-tofudb");
    let storage = root.join("storage.json");
    let backend = super::IsolatedTofuDb::open_or_init(root.join("db"));
    backend.write_storage_config(&storage);
    let client = backend.client();
    exercise_public_resident_await_device(
        &root,
        &storage,
        &client,
        |op, command, body| {
            client
                .command(op, body.as_object(), Some(command), None)
                .unwrap()
        },
        |data, provider| super::seed_orchestration_role_model_route(&client, data, provider),
    );
    drop(client);
    drop(backend);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_resident_await_device_sqlite_round_trip() {
    let root = unique_test_dir("resident-await-device-sqlite");
    let storage = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    let client = sidecar.client(&storage);
    exercise_public_resident_await_device(
        &root,
        &storage,
        &client,
        |op, command, body| fixture_command(&sidecar, op, command, body),
        |data, provider| super::seed_sql_fixture_model_route(&sidecar.backend, data, provider),
    );
    drop(client);
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}
