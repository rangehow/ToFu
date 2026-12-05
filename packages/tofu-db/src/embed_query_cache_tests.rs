//! Actual shared semantic execution must certify every shortcut and refuse
//! stale, foreign, time-dependent, closed, poisoned or uncertain sources.
use super::*;
fn open() -> (tempfile::TempDir, EmbeddedRuntime) {
    let directory = tempfile::tempdir().unwrap();
    // The embedded runtime puts its default backup store next to the data directory.
    let data_dir = directory.path().join("authority");
    drop(AuthorityDatabase::initialize(&data_dir).unwrap());
    let mut secret = [7; 32];
    let runtime = EmbeddedRuntime::open(&data_dir, 11, Some(7), None, &mut secret).unwrap();
    (directory, runtime)
}
fn execute(runtime: &EmbeddedRuntime, operation: &str, payload: Value) -> Value {
    runtime
        .execute_json(&EmbeddedRequest {
            operation: operation.into(),
            payload: &payload,
            command_id: (operation == "record.put" || operation == "record.delete")
                .then(|| uuid::Uuid::new_v4().to_string()),
            deadline_unix_ms: now_unix_ms() + 10000,
        })
        .unwrap()
}

#[test]
fn embedded_fixtures_publish_backups_inside_their_own_directories() {
    let (first_directory, first) = open();
    let (second_directory, second) = open();
    for (directory, runtime) in [(first_directory, first), (second_directory, second)] {
        let response = runtime
            .execute_json(&EmbeddedRequest {
                operation: "system.backup".into(),
                payload: &json!({}),
                command_id: None,
                deadline_unix_ms: now_unix_ms() + 30_000,
            })
            .unwrap();
        assert_eq!(response["status"], 0, "{response}");
        let backup = std::path::Path::new(response["payload"]["backup"].as_str().unwrap());
        assert!(backup.starts_with(directory.path()), "{backup:?}");
        let manifest = std::path::Path::new(response["payload"]["manifest"].as_str().unwrap());
        assert!(manifest.starts_with(backup) && manifest.is_file(), "{manifest:?}");
        runtime.close().unwrap();
    }
}
fn key() -> Value {
    json!({"namespace":"cache-test","key":"one","user_id":11})
}
fn cached(runtime: &EmbeddedRuntime, payload: &Value) -> Option<Value> {
    runtime
        .try_cached_json(
            "record.get",
            &serde_json::to_vec(payload).unwrap(),
            None,
            now_unix_ms() + 10000,
            || true,
        )
        .map(|result| serde_json::from_slice(&result.unwrap()).unwrap())
}
/// Reuse is best-effort: a contended health lock (the 1 ms WAL barrier worker)
/// declines a lookup or omits an observation, and maintenance may publish an
/// equivalent snapshot between a read and its lookup. Identical reads of an
/// unchanged key must still be served; exact admission counts are pinned by
/// `query_result_cache_tests`.
fn served_after_reads<T>(read: impl Fn() -> Value, lookup: impl Fn() -> Option<T>) -> (Value, T) {
    for _ in 0..32 {
        let answer = read();
        if let Some(hit) = lookup() {
            return (answer, hit);
        }
    }
    panic!("identical reads of an unchanged key were never served from the cache");
}
fn served_get(runtime: &EmbeddedRuntime) -> Value {
    let (answer, hit) = served_after_reads(
        || execute(runtime, "record.get", key()),
        || cached(runtime, &key()),
    );
    assert_eq!(hit, answer);
    answer
}
fn warm(runtime: &EmbeddedRuntime) -> Value {
    let mut payload = key();
    payload["value"] = json!({"v":1});
    assert_eq!(execute(runtime, "record.put", payload)["status"], 0);
    let answer = execute(runtime, "record.get", key());
    assert_eq!(answer["status"], 0);
    assert_eq!(served_get(runtime), answer);
    answer
}
#[test]
fn query_result_cache_tracks_writes_deletes_missing_results_and_ir_policy() {
    let (_directory, runtime) = open();
    let first = warm(&runtime);
    let mut payload = key();
    payload["value"] = json!({"v":2});
    assert_eq!(execute(&runtime, "record.put", payload)["status"], 0);
    assert!(cached(&runtime, &key()).is_none());
    let second = execute(&runtime, "record.get", key());
    assert_ne!(second, first);
    assert_eq!(second["payload"]["value"], json!({"v":2}));
    assert_eq!(served_get(&runtime), second);
    assert_eq!(execute(&runtime, "record.delete", key())["status"], 0);
    assert!(cached(&runtime, &key()).is_none());
    let missing = execute(&runtime, "record.get", key());
    assert!(missing["payload"].is_null());
    assert_eq!(served_get(&runtime), missing);
    let task = json!({"namespace":"task_results","key":"absent","user_id":11});
    execute(&runtime, "record.get", task.clone());
    assert!(cached(&runtime, &task).is_none());
    let payload = serde_json::to_vec(&key()).unwrap();
    assert!(runtime
        .try_cached_json("record.get", &payload, None, 1, || true)
        .is_none());
    assert!(runtime
        .try_cached_json(
            "record.get",
            &payload,
            Some("explicit"),
            now_unix_ms() + 10000,
            || true
        )
        .is_none());
}
#[test]
fn query_result_cache_preserves_scope_admission_and_no_permanent_pins() {
    let (_directory, runtime) = open();
    warm(&runtime);
    let payload = serde_json::to_vec(&key()).unwrap();
    let lookup = crate::query_result_cache::Lookup {
        owner_id: 11,
        tenant_id: Some(7),
        schema_id: STORAGE_SCHEMA_VERSION,
        operation: "record.get",
        payload: &payload,
    };
    let view = runtime
        .dispatch_bindings
        .published_queries
        .as_ref()
        .unwrap();
    let (answer, hit) = served_after_reads(
        || execute(&runtime, "record.get", key()),
        || {
            view.try_cached(lookup)
                .map(|hit| serde_json::from_slice::<Value>(&hit.into_response()).unwrap())
        },
    );
    assert_eq!(hit, answer["payload"]);
    assert!(view
        .try_cached(crate::query_result_cache::Lookup {
            owner_id: 12,
            ..lookup
        })
        .is_none());
    assert!(view
        .try_cached(crate::query_result_cache::Lookup {
            tenant_id: Some(8),
            ..lookup
        })
        .is_none());
    // Every driver may publish a commit while it runs, and each in-flight
    // publication legitimately holds a staged pin until a reader promotes its
    // acknowledged root. Wait for any transient publication to drain, proving
    // the cache holds no permanent pin.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let _ = view.try_build();
        let active = runtime
            .database
            .lock()
            .unwrap()
            .snapshot_pin_metrics()
            .unwrap()
            .active_handles;
        if active == 0 || std::time::Instant::now() >= deadline {
            assert_eq!(active, 0);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(runtime
        .try_cached_json("record.get", &payload, None, now_unix_ms() + 10000, || {
            false
        })
        .is_none());
    let cold =
        serde_json::to_vec(&json!({"namespace":"cache-test","key":"never-read","user_id":11}))
            .unwrap();
    assert!(runtime
        .try_cached_json("record.get", &cold, None, now_unix_ms() + 10000, || panic!(
            "cold lookup inspected transport"
        ))
        .is_none());
    *runtime.closed.lock().unwrap() = true;
    assert!(cached(&runtime, &key()).is_none());
    *runtime.closed.lock().unwrap() = false;
}
#[test]
fn query_result_cache_wal_error_and_authority_poison_refuse_reuse() {
    let (_directory, runtime) = open();
    warm(&runtime);
    runtime
        .dispatch_bindings
        .wal_barrier
        .as_ref()
        .unwrap()
        .inject_background_error_for_test(io::Error::other("cache WAL fault"));
    assert!(cached(&runtime, &key()).is_none());
    runtime.disarm_drop();
    drop(runtime);
    let (_directory, runtime) = open();
    warm(&runtime);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = runtime.database.lock().unwrap();
        panic!("authority poison");
    }))
    .is_err());
    assert!(cached(&runtime, &key()).is_none());
    runtime.disarm_drop();
}

#[test]
fn query_result_cache_concurrent_writer_ack_invalidates_and_held_results_are_immutable() {
    let (_directory, runtime) = open();
    warm(&runtime);
    let bytes = serde_json::to_vec(&key()).unwrap();
    let view = runtime
        .dispatch_bindings
        .published_queries
        .as_ref()
        .unwrap();
    let (_, old) = served_after_reads(
        || execute(&runtime, "record.get", key()),
        || {
            view.try_cached(crate::query_result_cache::Lookup {
                owner_id: 11,
                tenant_id: Some(7),
                schema_id: STORAGE_SCHEMA_VERSION,
                operation: "record.get",
                payload: &bytes,
            })
        },
    );
    std::thread::scope(|scope| {
        let (acked, receive_ack) = std::sync::mpsc::channel();
        let (read, receive_read) = std::sync::mpsc::channel();
        let runtime = &runtime;
        let writer = scope.spawn(move || {
            for version in 2..66 {
                let mut payload = key();
                payload["value"] = json!({"v":version});
                assert_eq!(execute(runtime, "record.put", payload)["status"], 0);
                acked.send(version).unwrap();
                receive_read
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
            }
        });
        for expected in 2..66 {
            assert_eq!(
                receive_ack
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap(),
                expected
            );
            assert!(
                cached(runtime, &key()).is_none(),
                "previous snapshot survived acknowledged write"
            );
            let (answer, hit) = served_after_reads(
                || {
                    let answer = execute(runtime, "record.get", key());
                    assert_eq!(answer["payload"]["value"], json!({"v":expected}));
                    answer
                },
                || cached(runtime, &key()),
            );
            assert_eq!(hit, answer);
            read.send(()).unwrap();
        }
        writer.join().unwrap();
    });
    let old: Value = serde_json::from_slice(&old.into_response()).unwrap();
    assert_eq!(old["value"], json!({"v":1}));
    // A maintenance publication can still stale the entry between serving it
    // and the release; a lifecycle decline that evicted it fails every round.
    let served_again = (0..32).any(|_| {
        assert_eq!(served_get(&runtime)["payload"]["value"], json!({"v":65}));
        let closed = runtime.closed.lock().unwrap();
        assert!(
            cached(&runtime, &key()).is_none(),
            "caller must not wait on lifecycle mutex"
        );
        drop(closed);
        cached(&runtime, &key()).is_some()
    });
    assert!(
        served_again,
        "a lifecycle decline must leave the served entry reusable"
    );
}

#[test]
fn query_result_cache_snapshot_tracks_acknowledged_turns_and_exact_window_identity() {
    let (_directory, runtime) = open();
    let query = |limit| json!({"conversation_id":"cached-history","user_id":11,"turn_limit":limit});
    let lookup = |payload: &Value| {
        runtime
            .try_cached_json(
                "turn.sync.snapshot",
                &serde_json::to_vec(payload).unwrap(),
                None,
                now_unix_ms() + 10000,
                || true,
            )
            .map(|result| serde_json::from_slice::<Value>(&result.unwrap()).unwrap())
    };
    let read = |payload: Value| execute(&runtime, "turn.sync.snapshot", payload);
    let missing = read(query(1));
    assert_eq!(missing["status"], 0);
    assert!(missing["payload"].is_null());
    let (again, hit) = served_after_reads(|| read(query(1)), || lookup(&query(1)));
    assert_eq!(again, missing);
    assert_eq!(hit, missing);
    for ordinal in 0..3 {
        let payload = json!({"conversation_id":"cached-history","user_id":11,
            "actor":"human","status":"completed","projection":{"content":format!("turn {ordinal}")},
            "lane_id":"main","command_id":format!("append-{ordinal}"),
            "turn_id":format!("turn-{ordinal}"),"created_at":1000+ordinal,"now":1000+ordinal,
            "conversation_defaults":{"allowCreate":true,"title":"History","createdAt":1000,"settings":{}}});
        let appended = runtime
            .execute_json(&EmbeddedRequest {
                operation: "turn.append_settled".into(),
                payload: &payload,
                command_id: Some(format!("receipt-{ordinal}")),
                deadline_unix_ms: now_unix_ms() + 10000,
            })
            .unwrap();
        assert_eq!(appended["status"], 0, "{appended}");
        assert!(
            lookup(&query(1)).is_none(),
            "acknowledged append left an older snapshot reusable"
        );
        let answer = read(query(1));
        assert_eq!(answer["status"], 0, "{answer}");
        assert_eq!(answer["payload"]["turns"].as_array().unwrap().len(), 1);
        assert_eq!(
            answer["payload"]["turns"][0]["turnId"],
            format!("turn-{ordinal}")
        );
        assert_eq!(answer["payload"]["turnWindow"]["totalTurns"], ordinal + 1);
        assert_eq!(answer["payload"]["turnWindow"]["hasMore"], ordinal != 0);
        assert!(
            lookup(&query(1)).is_none(),
            "first read after a write must not refresh a copied snapshot"
        );
        let (again, hit) = served_after_reads(|| read(query(1)), || lookup(&query(1)));
        assert_eq!(again, answer);
        assert_eq!(hit, answer);
    }
    assert!(
        lookup(&query(2)).is_none(),
        "different window was incorrectly reused"
    );
    let wider = read(query(2));
    assert_eq!(wider["payload"]["turns"].as_array().unwrap().len(), 2);
    let (again, hit) = served_after_reads(|| read(query(2)), || lookup(&query(2)));
    assert_eq!(again, wider);
    assert_eq!(hit, wider);
    let bytes = serde_json::to_vec(&query(1)).unwrap();
    assert!(runtime
        .try_cached_json("turn.sync.snapshot", &bytes, None, 1, || true)
        .is_none());
    assert!(runtime
        .try_cached_json(
            "turn.sync.snapshot",
            &bytes,
            Some("command"),
            now_unix_ms() + 10000,
            || true
        )
        .is_none());
    let view = runtime
        .dispatch_bindings
        .published_queries
        .as_ref()
        .unwrap();
    let identity = crate::query_result_cache::Lookup {
        owner_id: 12,
        tenant_id: Some(7),
        schema_id: STORAGE_SCHEMA_VERSION,
        operation: "turn.sync.snapshot",
        payload: &bytes,
    };
    assert!(view.try_cached(identity).is_none());
    assert!(view
        .try_cached(crate::query_result_cache::Lookup {
            owner_id: 11,
            tenant_id: Some(8),
            ..identity
        })
        .is_none());
    // Every driver may publish a commit while it runs, and each in-flight
    // publication legitimately holds a staged pin until a reader promotes its
    // acknowledged root. Stop the drivers, then promote through the shared
    // build path and prove no snapshot handle survives the runtime's work.
    runtime.close().unwrap();
    drop(
        view.try_build()
            .expect("published query view is available")
            .unwrap(),
    );
    assert_eq!(
        runtime
            .database
            .lock()
            .unwrap()
            .snapshot_pin_metrics()
            .unwrap()
            .active_handles,
        0
    );
}

#[test]
fn inline_and_cached_queries_cover_conversations_lists_and_invalidate_on_writes() {
    let (_directory, runtime) = open();
    let create_payload = json!({
        "conv_id": "conv-inline-1",
        "title": "Inline Cached",
        "created_at": 1000,
        "updated_at": 1000,
        "settings": {},
        "user_id": 11
    });
    let created = runtime
        .execute_json(&EmbeddedRequest {
            operation: "conversation.create".into(),
            payload: &create_payload,
            command_id: Some("create-conv-inline-1".into()),
            deadline_unix_ms: now_unix_ms() + 10_000,
        })
        .unwrap();
    assert_eq!(created["status"], 0, "{created}");

    let count_payload = json!({"user_id": 11});
    let get_payload = json!({"conv_id": "conv-inline-1", "derive_messages": true, "user_id": 11});
    let list_payload = json!({"limit": 20, "order": "updated_desc", "user_id": 11});
    for (op, payload) in [
        ("conversation.count", &count_payload),
        ("conversation.get", &get_payload),
        ("conversation.list", &list_payload),
    ] {
        let bytes = serde_json::to_vec(payload).unwrap();
        let (answer, hit) = served_after_reads(
            || execute(&runtime, op, payload.clone()),
            || {
                runtime
                    .try_cached_json(op, &bytes, None, now_unix_ms() + 10_000, || true)
                    .map(|res| serde_json::from_slice::<Value>(&res.unwrap()).unwrap())
            },
        );
        assert_eq!(answer["status"], 0, "{op}: {answer}");
        assert_eq!(hit, answer, "{op} cached answer must match executed answer");
    }

    // Inline cache-only query serves warm pages without touching the worker.
    let inline = runtime
        .try_inline_query_json(
            "conversation.list".into(),
            serde_json::to_vec(&list_payload).unwrap(),
            now_unix_ms() + 10_000,
            || true,
        )
        .expect("warm conversation.list should serve inline")
        .unwrap();
    let inline_json: Value = serde_json::from_slice(&inline).unwrap();
    assert_eq!(inline_json["status"], 0);
    assert_eq!(inline_json["payload"].as_array().unwrap().len(), 1);

    // Acknowledged mutation immediately invalidates cached conversation queries.
    let create_second = json!({
        "conv_id": "conv-inline-2",
        "title": "Second",
        "created_at": 2000,
        "updated_at": 2000,
        "settings": {},
        "user_id": 11
    });
    assert_eq!(
        runtime
            .execute_json(&EmbeddedRequest {
                operation: "conversation.create".into(),
                payload: &create_second,
                command_id: Some("create-conv-inline-2".into()),
                deadline_unix_ms: now_unix_ms() + 10_000,
            })
            .unwrap()["status"],
        0
    );
    assert!(runtime
        .try_cached_json(
            "conversation.count",
            &serde_json::to_vec(&count_payload).unwrap(),
            None,
            now_unix_ms() + 10_000,
            || true
        )
        .is_none());
    assert!(runtime
        .try_cached_json(
            "conversation.list",
            &serde_json::to_vec(&list_payload).unwrap(),
            None,
            now_unix_ms() + 10_000,
            || true
        )
        .is_none());
    let updated_count = execute(&runtime, "conversation.count", count_payload);
    assert_eq!(updated_count["payload"]["count"], 2);
}
