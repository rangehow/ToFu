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

#[test]
fn sqlite_desktop_device_waits_registration_is_fenced_and_atomic() {
    let (root, storage, sidecar, app) = fixture();
    let fixture_command = |operation: &str, command: &str, payload: Value| {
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
    };
    let node = "registered-wait-desktop";
    let device_hash = format!("{:x}", Sha256::digest(format!("id:{node}")));
    let device_key = &device_hash[..32];
    let conversation = "device-wait-registration";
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
            "worker_id":worker,"task_kinds":["conversation-attempt"],"now_ms":now_unix_ms(),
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
    let mut body = json!({
        "namespace":WAITS,
        "device_wait_registration":{
            "conversationId":conversation,"turnId":turn,"attemptId":attempt,"workerClaim":claim,
            "device":{"selector":node,"agentId":node,"name":null,"key":device_key},"reason":"Wait for fixture desktop",
        },
    });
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
