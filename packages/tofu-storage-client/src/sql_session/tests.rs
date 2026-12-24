use super::connector::*;
use super::coordination_scope::*;
use super::operation_catalog::*;
use super::*;
use crate::client::{unix_ms_after, SessionConnector};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn channel_outbox_reads_stay_in_the_configured_owner_and_index() {
    let scope = |operation, payload: Value| {
        channel_outbox_read_scope(7, operation, payload.as_object().unwrap())
    };
    let list = |prefix, field: &str, cursor| {
        json!({
            "namespace": "channels.v1", "user_id": 7, "prefix": prefix,
            "include_value": true, "limit": 32, (field): cursor,
        })
    };
    assert_eq!(
        scope(
            "record.get",
            json!({
                "namespace": "channels.v1", "user_id": 7, "key": "u7/thread/github:fixture/repo#12",
            })
        ),
        Some(true)
    );
    assert_eq!(
        scope(
            "record.list",
            list("u7/audit/github/", "before_key", "u7/audit/github/~")
        ),
        Some(true)
    );
    assert_eq!(
        scope(
            "record.list",
            list("u7/audit/github/", "before_key", "u7/audit/wecom/~")
        ),
        Some(false)
    );
    assert_eq!(
        scope(
            "record.list",
            list("u8/audit/github/", "before_key", "u8/audit/github/~")
        ),
        Some(false)
    );
    assert_eq!(
        scope(
            "record.list",
            list(
                "u7/outbox-active/",
                "after_key",
                "u7/outbox-active/github:fixture/repo#12/draft"
            )
        ),
        Some(true)
    );
    assert_eq!(
        scope(
            "record.list",
            list("u7/outbox-active/", "before_key", "u7/outbox-active/~")
        ),
        Some(false)
    );
    for ch in ["feishu", "telegram", "webhook"] {
        assert_eq!(
            scope(
                "record.get",
                json!({
                    "namespace": "channels.v1",
                    "user_id": 7,
                    "key": format!("u7/account/{ch}"),
                })
            ),
            Some(true)
        );
        assert_eq!(
            scope(
                "record.get",
                json!({
                    "namespace": "channels.v1",
                    "user_id": 7,
                    "key": format!("u8/account/{ch}"),
                })
            ),
            Some(false)
        );
    }
}

#[test]
fn initial_project_router_binding_requires_the_exact_owner_path_identity_and_receipt() {
    let mut request = json!({
        "namespace": "project.coordination.binding.v1",
        "key": "7:4c92ce3babb53d978d3b98d59b1368c1724e365237465ff9cda3b5526d80d05d",
        "value": {
            "user_id": 7,
            "projectPath": "/fixture/project",
            "conversationId": "coordinator-1285b3f292e1afff76b61d8712ad19f1"
        },
        "expected_version": 0
    });
    let receipt =
        "project-coordination:9b7d1ed82e5d2cd354095f017c37bb246d662649c3822695df27cc97cf6a8702";
    let accepts = |owner, operation, value: &Value, command_id| {
        initial_coordination_binding(owner, operation, value.as_object().unwrap(), command_id)
            .is_some()
    };
    assert!(accepts(7, "record.put", &request, Some(receipt)));
    assert!(!accepts(8, "record.put", &request, Some(receipt)));
    assert!(!accepts(7, "record.delete", &request, Some(receipt)));
    assert!(!accepts(7, "record.put", &request, None));
    assert!(!accepts(
        7,
        "record.put",
        &request,
        Some("unrelated-receipt")
    ));
    let mut injected = request.clone();
    injected["user_id"] = json!(7);
    assert!(accepts(7, "record.put", &injected, Some(receipt)));
    injected["user_id"] = json!(8);
    assert!(!accepts(7, "record.put", &injected, Some(receipt)));
    for (key, alternate) in [
        ("user_id", json!(8)),
        ("projectPath", json!("/fixture/unrelated")),
        ("conversationId", json!("coordinator-unrelated")),
    ] {
        let mut invalid = request.clone();
        invalid["value"][key] = alternate;
        assert!(!accepts(7, "record.put", &invalid, Some(receipt)));
    }
    request["expected_version"] = json!(1);
    assert!(!accepts(7, "record.put", &request, Some(receipt)));
}

#[test]
fn replacement_project_router_binding_requires_the_create_identity_and_receipt() {
    let path = "/fixture/replaced-project";
    let key = format!("7:{:x}", Sha256::digest(path.as_bytes()));
    let identity = "1285b3f292e1afff76b61d8712ad19f1";
    let receipt = format!(
        "project-coordination:{:x}",
        Sha256::digest(format!("{key}\0create:{identity}").as_bytes())
    );
    let mut request = json!({
        "namespace": "project.coordination.binding.v1",
        "key": key,
        "value": {
            "user_id": 7,
            "projectPath": path,
            "conversationId": format!("coordinator-{identity}"),
        },
        "expected_version": 1,
    });
    let accepts = |owner, value: &Value, receipt: Option<&str>| {
        replacement_coordination_binding(owner, "record.put", value.as_object().unwrap(), receipt)
            .is_some()
    };
    assert!(accepts(7, &request, Some(&receipt)));
    assert!(!accepts(8, &request, Some(&receipt)));
    assert!(!accepts(
        7,
        &request,
        Some("project-coordination:unrelated")
    ));
    let mut injected = request.clone();
    injected["user_id"] = json!(7);
    assert!(accepts(7, &injected, Some(&receipt)));
    injected["user_id"] = json!(8);
    assert!(!accepts(7, &injected, Some(&receipt)));
    request["expected_version"] = json!(0);
    assert!(!accepts(7, &request, Some(&receipt)));
    request["expected_version"] = json!(1);
    request["value"]["conversationId"] = json!("coordinator-not-hex");
    assert!(!accepts(7, &request, Some(&receipt)));
    request["value"]["conversationId"] = json!(format!("coordinator-{identity}"));
    request["key"] = json!("7:unrelated");
    assert!(!accepts(7, &request, Some(&receipt)));
}

#[test]
fn project_coordination_reads_require_a_single_owned_record_partition() {
    let digest = "a".repeat(64);
    for namespace in [
        &crate::contract::project_coordination()["taskProgress"]["namespace"],
        crate::contract::project_shared_files_namespace(),
    ] {
        let request = |owner: u64, key: String| {
            json!({
                "namespace": namespace, "user_id": owner, "key": key
            })
        };
        for (user, key, expected) in [
            (7, format!("7:{digest}"), true),
            (8, format!("7:{digest}"), false),
            (7, format!("8:{digest}"), false),
            (7, "7:".to_owned(), false),
        ] {
            let request = request(user, key);
            assert_eq!(
                project_coordination_read_scope(7, "record.get", request.as_object().unwrap()),
                Some(expected)
            );
            assert_eq!(
                project_coordination_read_scope(7, "record.put", request.as_object().unwrap()),
                None
            );
        }
    }
    for namespace in [
        &crate::contract::project_coordination()["taskProgress"]["historyNamespace"],
        &crate::contract::project_coordination()["reporting"]["linkNamespace"],
    ] {
        let owned = format!("7:{digest}:");
        for (prefix, cursor, tenant, expected) in [
            (owned.clone(), format!("{owned}item"), "", true),
            (owned.clone(), format!("8:{digest}:item"), "", false),
            ("7:".into(), format!("{owned}item"), "", false),
            (owned.clone(), format!("{owned}item"), "foreign", false),
        ] {
            let request = json!({
                "namespace": namespace, "user_id": 7, "prefix": prefix,
                "after_key": cursor, "tenant_id": tenant
            });
            assert_eq!(
                project_coordination_read_scope(7, "record.list", request.as_object().unwrap()),
                Some(expected)
            );
        }
        if namespace != &crate::contract::project_coordination()["taskProgress"]["historyNamespace"]
        {
            continue;
        }
        // The board fast path point-reads one exact owned history row
        // instead of paging the whole archive. That single-record read is
        // the same partition as the admitted list above.
        let task = "b".repeat(32);
        for (user, key, expected) in [
            (7, format!("7:{digest}:{task}"), true),
            (8, format!("7:{digest}:{task}"), false),
            (7, format!("8:{digest}:{task}"), false),
            (7, format!("7:{digest}:"), false),
            (7, format!("7:{digest}:short"), false),
            (7, format!("7:{digest}:{task}:extra"), false),
            (7, format!("7:{digest}:{}", "B".repeat(32)), false),
        ] {
            let request = json!({"namespace": namespace, "user_id": user, "key": key});
            assert_eq!(
                project_coordination_read_scope(7, "record.get", request.as_object().unwrap()),
                Some(expected),
                "{request}"
            );
        }
    }
}

#[test]
fn project_mailbox_transport_admits_only_the_bound_owner_and_append_slots() {
    let binding = r#"{"owner": 7, "project": "/owned", "recipient": "worker"}"#;
    let mailbox = format!("{:x}", Sha256::digest(binding.as_bytes()));
    let id = "ee7c35cf-31de-4ebc-8657-a52f61195072";
    let payload = json!({
        "user_id":7,"namespace":PROJECT_MAILBOX_NAMESPACE,"project_mailbox_binding":binding,
        "key":format!("{mailbox}:arrival:1"),"value":{"id":id,"state":"submitted"},"expected_version":0,
    });
    let transport = |owner, operation, payload: &Value| {
        project_mailbox_transport(owner, operation, payload.as_object().unwrap())
    };
    assert_eq!(transport(7, "record.put", &payload), Some("command"));
    assert_eq!(transport(8, "record.put", &payload), None);
    let mut altered = payload.clone();
    altered["key"] = json!(format!("{}:arrival:1", "0".repeat(64)));
    assert_eq!(transport(7, "record.get", &altered), None);
    altered["key"] = json!(mailbox);
    assert_eq!(transport(7, "record.get", &altered), Some("query"));
    assert_eq!(transport(7, "record.put", &altered), None);
    altered = payload.clone();
    altered["expected_version"] = json!(1);
    assert_eq!(transport(7, "record.put", &altered), None);
    altered["key"] = json!(format!("{mailbox}:message:{id}"));
    altered["value"] = json!({"segment":0});
    assert_eq!(transport(7, "record.put", &altered), None);
    altered["value"] = json!({"ticket":2});
    assert_eq!(transport(7, "record.put", &altered), Some("command"));
}

#[test]
fn staging_marker_alone_does_not_enable_sql_consultation_dispatch() {
    use std::{net::TcpListener, thread};

    for (backend, advertise, events, expect_enabled) in [
        ("sqlite", false, 1, false),
        ("sqlite", true, 0, false),
        ("postgres", false, 1, false),
        ("postgres", true, 0, false),
        ("sqlite", true, 1, true),
        ("postgres", true, 1, true),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let responder = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut health = json!({
                "backend":backend,"protocol":protocol(),"ownerScopedWorkerClaims":1,
                "ownerScopedTurnEvents":events,
            });
            if advertise {
                health["ownerScopedProjectConsultationDispatch"] = json!(1);
            }
            for (operation, result) in [
                ("system.health", health),
                (
                    "system.schema_version",
                    json!({"version":43,"projectConsultationDispatch":1}),
                ),
            ] {
                let request = read_frame(&mut stream).unwrap();
                assert_eq!(request["auth"], "test-sidecar-token");
                assert_eq!(request["operation"], operation);
                let response = json!({
                    "protocol":protocol(),"request_id":request["request_id"],"ok":true,"result":result,
                    "keep_alive":{},
                }).to_string();
                stream
                    .write_all(&(response.len() as u32).to_be_bytes())
                    .unwrap();
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let connector = SqlConnector {
            host: "127.0.0.1".to_owned(),
            port,
            token: Arc::from("test-sidecar-token"),
            owner: 7,
            backend,
            capabilities: if backend == "postgres" {
                crate::StorageBackend::Postgres.capabilities()
            } else {
                crate::StorageBackend::Sqlite.capabilities()
            },
        };
        let mut session = connector.open(Duration::from_secs(10), None).unwrap();
        let response = session
            .request(
                "system.schema_version",
                &Map::new(),
                None,
                unix_ms_after(Duration::from_secs(10)),
            )
            .unwrap();
        let expected = if expect_enabled {
            json!({
                "version": 43,
                "projectConsultationDispatch": 1,
                "projectConsultationOwnerOnly": true,
            })
        } else {
            json!({"version": 43})
        };
        assert_eq!(
            response.payload_value,
            Some(expected),
            "{backend} {advertise} {events}"
        );
        responder.join().unwrap();
    }
}

#[test]
fn older_sql_sidecars_do_not_receive_owner_dependent_claims() {
    assert_eq!(
        supported_kind("billing.wallet.settle", true, true, false),
        None
    );
    assert_eq!(
        supported_kind("billing.wallet.settle", true, true, true),
        Some("command")
    );
    assert_eq!(
        supported_kind("worker_job.claim_next", false, false, false),
        None
    );
    assert_eq!(
        supported_kind("worker_job.claim_horizon", false, false, false),
        None
    );
    assert_eq!(
        supported_kind("worker_job.complete", false, false, false),
        None
    );
    assert_eq!(
        supported_kind("turn.attempt.start", false, false, false),
        None
    );
    assert_eq!(
        supported_kind("turn.event.record", true, false, false),
        None
    );
    assert_eq!(
        supported_kind("turn.event.record_batch", true, true, false),
        Some("command")
    );
    assert_eq!(
        supported_kind("worker_job.claim_next", true, false, false),
        Some("command")
    );
    assert_eq!(
        supported_kind("worker_job.get", false, false, false),
        Some("query")
    );
}

#[test]
fn colab_sql_authorization_requires_owner_key_and_versioned_writes() {
    use super::desktop_and_knowledge::resource_record_kind;

    let scope =
        |op: &str, request: &Value| resource_record_kind(7, op, request.as_object().unwrap());
    let mut auth =
        json!({"namespace":"resource_fabric.colab.authorization.v1","user_id":7,"key":"7"});
    assert_eq!(scope("record.get", &auth), Some("query"));
    assert_eq!(scope("record.list", &auth), None);
    assert_eq!(scope("record.delete", &auth), None);
    auth["value"] = json!({"pending":null,"grant":null});
    assert_eq!(scope("record.put", &auth), None);
    auth["expected_version"] = json!(0);
    assert_eq!(scope("record.put", &auth), Some("command"));
    for (field, value) in [
        ("user_id", json!(8)),
        ("key", json!("8")),
        ("key", json!("7:other")),
        ("tenant_id", json!("t")),
    ] {
        let mut other = auth.clone();
        other[field] = value;
        assert_eq!(scope("record.get", &other), None);
        assert_eq!(scope("record.put", &other), None);
    }
    for (field, value) in [
        ("expected_version", json!(-1)),
        ("value", json!({"access_token":"secret"})),
    ] {
        let mut invalid = auth.clone();
        invalid[field] = value;
        assert_eq!(scope("record.put", &invalid), None);
    }
    let mut allocations =
        json!({"namespace":"resource_fabric.change.v1","user_id":7,"prefix":"7:","after_key":""});
    assert_eq!(scope("record.list", &allocations), Some("query"));
    assert_eq!(scope("record.put", &allocations), None);
    allocations["after_key"] = json!("8:other");
    assert_eq!(scope("record.list", &allocations), None);
    allocations["prefix"] = json!("8:");
    assert_eq!(scope("record.list", &allocations), None);
}

#[test]
fn remote_access_config_is_read_only_for_the_exact_sql_sidecar_owner() {
    use super::desktop_and_knowledge::resource_record_kind;

    let request = json!({
        "namespace": crate::contract::resource_fabric_records()["remote_access_config"],
        "user_id": 7,
        "key": "7",
    });
    let scope = |operation: &str, value: &Value| {
        resource_record_kind(7, operation, value.as_object().unwrap())
    };
    assert_eq!(scope("record.get", &request), Some("query"));
    for operation in ["record.list", "record.put", "record.delete"] {
        assert_eq!(scope(operation, &request), None);
    }
    for (field, value) in [
        ("key", json!("8")),
        ("key", json!("7:other")),
        ("user_id", json!(8)),
        ("user_id", Value::Null),
        ("tenant_id", json!("other")),
    ] {
        let mut other = request.clone();
        other[field] = value;
        assert_eq!(scope("record.get", &other), None);
    }
}

#[test]
fn public_pages_records_enforce_owner_and_hex_key_scope_on_sql_sidecar() {
    use super::desktop_and_knowledge::resource_record_kind;

    let ns = crate::contract::PUBLIC_PAGES_NAMESPACE;
    let secret = "0123456789abcdef0123456789abcdef";
    let own_key = format!("7:{secret}");

    let list_ok = json!({
        "namespace": ns,
        "prefix": "7:",
        "after_key": "",
        "limit": 256,
        "user_id": 7,
    });
    assert_eq!(
        resource_record_kind(7, "record.list", list_ok.as_object().unwrap()),
        Some("query")
    );

    let list_cross_owner = json!({
        "namespace": ns,
        "prefix": "8:",
        "user_id": 7,
    });
    assert_eq!(
        resource_record_kind(7, "record.list", list_cross_owner.as_object().unwrap()),
        None
    );

    let put_ok = json!({
        "namespace": ns,
        "key": own_key,
        "user_id": 7,
        "value": { "owner_id": 7, "token": format!("7-{secret}") },
        "expected_version": 0,
    });
    assert_eq!(
        resource_record_kind(7, "record.put", put_ok.as_object().unwrap()),
        Some("command")
    );

    let put_bad_key = json!({
        "namespace": ns,
        "key": "7:not-32-hex",
        "user_id": 7,
        "value": { "owner_id": 7 },
        "expected_version": 0,
    });
    assert_eq!(
        resource_record_kind(7, "record.put", put_bad_key.as_object().unwrap()),
        None
    );

    let delete_ok = json!({
        "namespace": ns,
        "key": own_key,
        "user_id": 7,
        "expected_version": 1,
    });
    assert_eq!(
        resource_record_kind(7, "record.delete", delete_ok.as_object().unwrap()),
        Some("command")
    );
}

#[test]
fn gdrive_and_resource_hub_records_enforce_owner_scope_on_sql_sidecar() {
    use super::desktop_and_knowledge::resource_record_kind;

    let scope =
        |op: &str, request: &Value| resource_record_kind(7, op, request.as_object().unwrap());

    // Google Drive OAuth authorization shares the exact same owner-keyed
    // two-slot versioned write model as Colab.
    let mut gdrive = json!({
        "namespace": "resource_fabric.gdrive.authorization.v1",
        "user_id": 7,
        "key": "7",
    });
    assert_eq!(scope("record.get", &gdrive), Some("query"));
    assert_eq!(scope("record.list", &gdrive), None);
    assert_eq!(scope("record.delete", &gdrive), None);
    gdrive["value"] = json!({"pending": null, "grant": null});
    gdrive["expected_version"] = json!(0);
    assert_eq!(scope("record.put", &gdrive), Some("command"));
    let mut gdrive_other = gdrive.clone();
    gdrive_other["key"] = json!("8");
    assert_eq!(scope("record.get", &gdrive_other), None);
    assert_eq!(scope("record.put", &gdrive_other), None);

    // Resource Hub items & shared credentials enforce owner prefix and matching id.
    for ns in ["resource_hub.items.v1", "resource_hub.credentials.v1"] {
        let list_ok = json!({
            "namespace": ns,
            "user_id": 7,
            "prefix": "7:",
            "after_key": "",
            "limit": 256,
        });
        assert_eq!(scope("record.list", &list_ok), Some("query"));
        let mut list_cross = list_ok.clone();
        list_cross["prefix"] = json!("8:");
        assert_eq!(scope("record.list", &list_cross), None);

        let get_ok = json!({
            "namespace": ns,
            "user_id": 7,
            "key": "7:cred-abc123",
        });
        assert_eq!(scope("record.get", &get_ok), Some("query"));
        let mut get_bad = get_ok.clone();
        get_bad["key"] = json!("7:BAD/KEY");
        assert_eq!(scope("record.get", &get_bad), None);

        let put_ok = json!({
            "namespace": ns,
            "user_id": 7,
            "key": "7:cred-abc123",
            "expected_version": 0,
            "value": { "id": "cred-abc123", "name": "Shared S3" },
        });
        assert_eq!(scope("record.put", &put_ok), Some("command"));
        let mut put_mismatch = put_ok.clone();
        put_mismatch["value"] = json!({ "id": "other-id" });
        assert_eq!(scope("record.put", &put_mismatch), None);

        let del_ok = json!({
            "namespace": ns,
            "user_id": 7,
            "key": "7:cred-abc123",
            "expected_version": 1,
        });
        assert_eq!(scope("record.delete", &del_ok), Some("command"));
        let mut del_zero = del_ok.clone();
        del_zero["expected_version"] = json!(0);
        assert_eq!(scope("record.delete", &del_zero), None);
    }
}
