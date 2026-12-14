//! Behavioral contracts for the project mailbox append protocol.
//!
//! The in-memory store below implements the exact `record.get` /
//! `record.put` contract the production `ScopeMailbox` adapter exposes
//! (versioned rows, expected-version CAS returning `None` on conflict,
//! command-id replay returning the original receipt). Tests drive the
//! real `append` entry point through fresh writes, idempotent replays,
//! voided tickets, body-mismatch rejection, and segment locators — the
//! CAS/idempotency properties the front-host and MCP callers rely on.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};
use tofu_turn_lifecycle::{
    project_domain,
    project_mailbox_write::{self, MailboxStore},
    restart_session,
};

#[derive(Debug, Clone, PartialEq)]
struct StoreError {
    code: String,
    detail: String,
}

#[derive(Default)]
struct MemoryStore {
    rows: Mutex<HashMap<(String, String), (u64, Value)>>,
    commands: Mutex<HashMap<String, u64>>,
}

impl MemoryStore {
    fn seed(&self, namespace: &str, key: &str, value: Value) -> u64 {
        let mut rows = self.rows.lock().unwrap();
        let version = rows
            .get(&(namespace.to_owned(), key.to_owned()))
            .map_or(1, |(v, _)| v + 1);
        rows.insert((namespace.to_owned(), key.to_owned()), (version, value));
        version
    }
    fn raw(&self, namespace: &str, key: &str) -> Option<Value> {
        self.rows
            .lock()
            .unwrap()
            .get(&(namespace.to_owned(), key.to_owned()))
            .map(|(_, v)| v.clone())
    }
}

impl MailboxStore for MemoryStore {
    type Error = StoreError;

    fn get(&self, namespace: &str, key: &str) -> Result<Value, StoreError> {
        let rows = self.rows.lock().unwrap();
        Ok(match rows.get(&(namespace.to_owned(), key.to_owned())) {
            Some((version, value)) => json!({"version": version, "value": value}),
            None => Value::Null,
        })
    }

    fn put(
        &self,
        namespace: &str,
        key: &str,
        value: &Value,
        expected: Option<u64>,
        command: Option<&str>,
    ) -> Result<Option<Value>, StoreError> {
        if let Some(command) = command {
            let done = self.commands.lock().unwrap();
            if let Some(version) = done.get(command) {
                return Ok(Some(json!({"version": version})));
            }
        }
        let mut rows = self.rows.lock().unwrap();
        let id = (namespace.to_owned(), key.to_owned());
        let current = rows.get(&id).map_or(0, |(v, _)| *v);
        if let Some(want) = expected {
            if want != current {
                return Ok(None);
            }
        }
        let version = current + 1;
        rows.insert(id, (version, value.clone()));
        if let Some(command) = command {
            self.commands
                .lock()
                .unwrap()
                .insert(command.to_owned(), version);
        }
        Ok(Some(json!({"version": version})))
    }

    fn retryable(_error: &StoreError) -> bool {
        false
    }

    fn error(&self, code: &str, detail: &str) -> StoreError {
        StoreError {
            code: code.to_owned(),
            detail: detail.to_owned(),
        }
    }
}

fn binding() -> Value {
    json!({"owner": 7, "project": "proj-a", "recipient": "conv-b"})
}

fn prepared(content: &str, idempotency_key: &str) -> Value {
    project_domain::prepare_submit_message(
        "mailbox-key-1",
        "conv-a",
        &json!({"content": content, "idempotency_key": idempotency_key}),
        "",
        "",
        1_700_000_000_000,
        project_mailbox_write::limit("messageChars"),
        project_mailbox_write::limit("messageBytes"),
    )
    .expect("valid prepared message")
}

#[test]
fn fresh_append_claims_ticket_locates_and_fills_arrival() {
    let store = MemoryStore::default();
    let ns = project_mailbox_write::mailbox_namespace();
    let msg = prepared("hello project", "key-1");
    let result = project_mailbox_write::append(&store, "mbx", &binding(), &msg).expect("append");
    // The returned receipt is the stored original message itself.
    assert_eq!(result, msg["message"]);
    assert_eq!(result["id"], msg["message_id"]);
    assert_eq!(result["content"], "hello project");
    // A ticket was claimed via the tickets row (versioned counter).
    let ticket_row = store.get(ns, "mbx:tickets").unwrap();
    let ticket = ticket_row["version"].as_u64().unwrap();
    assert!(ticket >= 1);
    // The locator points at that ticket and the arrival slot holds the
    // exact prepared message (immutable once filled).
    let id = msg["message_id"].as_str().unwrap();
    assert_eq!(
        store.raw(ns, &format!("mbx:message:{id}")),
        Some(json!({"ticket": ticket}))
    );
    assert_eq!(
        store.raw(ns, &format!("mbx:arrival:{ticket}")),
        Some(msg["message"].clone())
    );
}

#[test]
fn replaying_same_prepared_message_is_idempotent_and_keeps_original() {
    let store = MemoryStore::default();
    let msg = prepared("same body", "key-1");
    let first = project_mailbox_write::append(&store, "mbx", &binding(), &msg).unwrap();
    let ticket_versions_before = store
        .get(project_mailbox_write::mailbox_namespace(), "mbx:tickets")
        .unwrap()["version"]
        .clone();
    let second = project_mailbox_write::append(&store, "mbx", &binding(), &msg).unwrap();
    assert_eq!(first, second, "replay must return the original receipt");
    // No second ticket was burned on the replay path.
    let after = store
        .get(project_mailbox_write::mailbox_namespace(), "mbx:tickets")
        .unwrap()["version"]
        .clone();
    assert_eq!(ticket_versions_before, after);
}

#[test]
fn same_idempotency_key_with_changed_body_is_rejected_not_overwritten() {
    let store = MemoryStore::default();
    let ns = project_mailbox_write::mailbox_namespace();
    let first = prepared("original body", "key-1");
    let stored = project_mailbox_write::append(&store, "mbx", &binding(), &first).unwrap();
    // Same mailbox+sender+key derives the same message id, but the body
    // differs: append must fail closed instead of overwriting history.
    let mutated = prepared("tampered body", "key-1");
    assert_eq!(first["message_id"], mutated["message_id"]);
    let err = project_mailbox_write::append(&store, "mbx", &binding(), &mutated)
        .expect_err("changed body under same key must be rejected");
    assert_eq!(err.code, "database_integrity");
    // The original arrival is untouched.
    let id = first["message_id"].as_str().unwrap();
    let locator = store.raw(ns, &format!("mbx:message:{id}")).unwrap();
    let ticket = locator["ticket"].as_u64().unwrap();
    assert_eq!(
        store.raw(ns, &format!("mbx:arrival:{ticket}")),
        Some(stored.clone())
    );
    assert_eq!(stored["content"], "original body");
}

#[test]
fn voided_ticket_is_skipped_and_next_ticket_used() {
    let store = MemoryStore::default();
    let ns = project_mailbox_write::mailbox_namespace();
    let msg = prepared("after void", "key-9");
    let id = msg["message_id"].as_str().unwrap();
    // Simulate a lost race: ticket 1 was claimed by a writer that voided
    // its arrival slot, and the locator already points at it.
    store.seed(ns, "mbx:arrival:1", json!({"void": true}));
    store.seed(ns, &format!("mbx:message:{id}"), json!({"ticket": 1}));
    store.seed(ns, "mbx:tickets", json!({"messageId": "someone-else"}));
    let result = project_mailbox_write::append(&store, "mbx", &binding(), &msg).unwrap();
    assert_eq!(result, msg["message"]);
    // The void slot is preserved (immutable) and the message landed in a
    // later ticket.
    assert_eq!(store.raw(ns, "mbx:arrival:1"), Some(json!({"void": true})));
    let locator = store.raw(ns, &format!("mbx:message:{id}")).unwrap();
    let ticket = locator["ticket"].as_u64().unwrap();
    assert!(ticket > 1, "message must not reuse the voided ticket");
    assert_eq!(
        store.raw(ns, &format!("mbx:arrival:{ticket}")),
        Some(msg["message"].clone())
    );
}

#[test]
fn segment_locator_reads_sealed_head_and_checks_binding() {
    let store = MemoryStore::default();
    let ns = project_mailbox_write::mailbox_namespace();
    let msg = prepared("in segment", "key-seg");
    let id = msg["message_id"].as_str().unwrap().to_owned();
    // Segment 0 is the open head: binding + sealed counter + messages.
    let head = json!({
        "binding": binding(), "sealed": 0,
        "messages": [msg["message"]],
    });
    store.seed(ns, "mbx", head);
    store.seed(ns, &format!("mbx:message:{id}"), json!({"segment": 0}));
    let got = project_mailbox_write::append(&store, "mbx", &binding(), &msg).unwrap();
    assert_eq!(got, msg["message"]);

    // A locator escaping its mailbox binding is an integrity error.
    let foreign = json!({"owner": 99, "project": "proj-a", "recipient": "conv-b"});
    let err = project_mailbox_write::append(&store, "mbx", &foreign, &msg)
        .expect_err("foreign binding must be rejected");
    assert_eq!(err.code, "database_integrity");
    // A segment locator with no matching original is a conflict, and the
    // caller must not fabricate a second copy.
    let orphan = prepared("nowhere", "key-orphan");
    let oid = orphan["message_id"].as_str().unwrap();
    store.seed(ns, &format!("mbx:message:{oid}"), json!({"segment": 0}));
    let err = project_mailbox_write::append(&store, "mbx", &binding(), &orphan)
        .expect_err("missing original must conflict");
    assert_eq!(err.code, "database_conflict");
}

#[test]
fn prepared_message_identity_is_deterministic_and_body_bound() {
    let a = prepared("body one", "k");
    let b = prepared("body one", "k");
    let c = prepared("body one", "other-key");
    assert_eq!(a["message_id"], b["message_id"], "same key derives same id");
    assert_ne!(a["message_id"], c["message_id"]);
    // Body fields embedded in the stored message match the prepared body
    // exactly (validate_submit_same compares subset-wise, so extra stored
    // fields like state/revision must not mask a body change).
    assert_eq!(a["message"]["content"], a["body"]["content"]);
    assert_eq!(a["message"]["sender"], a["body"]["sender"]);
    // Empty/oversize content and empty keys never prepare.
    for bad in [
        json!({"content": "  ", "idempotency_key": "k"}),
        json!({"content": "x", "idempotency_key": ""}),
        json!({"content": "x", "idempotency_key": "k", "kind": "bogus-kind"}),
    ] {
        assert_eq!(
            project_domain::prepare_submit_message(
                "mb",
                "s",
                &bad,
                "",
                "",
                0,
                project_mailbox_write::limit("messageChars"),
                project_mailbox_write::limit("messageBytes"),
            ),
            Err(tofu_turn_lifecycle::error::RpcError::project_message(
                "Invalid message content, kind or idempotency identity"
            )),
            "must reject with exact project_message error: {bad}"
        );
    }
}

#[test]
fn restart_pause_reason_guards_storm_manual_shutdown_and_repeated_unfinished_stops() {
    // Storm takes precedence; the writer (engine serve) persists a bool.
    let storm = restart_session::pause_reason(&json!({
        "restart_storm": true, "verdict": "clean", "reason": "manual"
    }))
    .expect("storm pauses");
    assert_eq!(storm["guard"], "restart_storm");
    let manual = restart_session::pause_reason(&json!({
        "restart_storm": false, "verdict": "clean", "reason": "manual"
    }))
    .expect("manual shutdown pauses");
    assert_eq!(manual["guard"], "manual_shutdown");
    // Crash verdicts without a storm, and clean non-manual stops, resume.
    for allowed in [
        json!({"verdict": "crash", "reason": "panic"}),
        json!({"verdict": "clean", "reason": "deploy"}),
        json!({"restart_storm": false}),
        json!({}),
    ] {
        assert_eq!(restart_session::pause_reason(&allowed), None, "{allowed}");
    }
    // Non-object shutdown records never pause (and never panic).
    assert_eq!(restart_session::pause_reason(&Value::Null), None);
    assert_eq!(restart_session::pause_reason(&json!("clean")), None);
}

#[test]
fn restart_pause_reason_names_unfinished_stops_without_calling_them_crashes() {
    // Stops that keep not finishing are their own guard, and it only applies to
    // that shape: a plain clean stop stays silent.
    let repeat = restart_session::pause_reason(&json!({
        "restart_storm": false,
        "verdict": "clean",
        "reason": "shutdown_intent_drain_timeout",
        "drain_timeout_repeat": true,
    }))
    .expect("repeated unfinished stops pause auto-resume");
    assert_eq!(repeat["guard"], "drain_timeout_repeat");
    assert_ne!(repeat["guard"], "restart_storm", "{repeat}");
    let reason = repeat["reason"].as_str().unwrap_or_default().to_lowercase();
    assert!(
        reason.contains("asked to stop") && reason.contains("draining"),
        "the reason must state the honest shape: {repeat}"
    );
    for forbidden in ["crash", "crash loop"] {
        assert!(
            !reason.contains(forbidden),
            "a drain that did not finish is not a crash, so {forbidden:?} must not appear: {repeat}"
        );
    }
    // One unfinished stop is not a pattern.
    assert_eq!(
        restart_session::pause_reason(&json!({
            "verdict": "clean",
            "reason": "shutdown_intent_drain_timeout",
            "drain_timeout_repeat": false,
        })),
        None
    );
    let unresolved = restart_session::pause_reason(&json!({
        "verdict": "clean",
        "reason": "shutdown_intent_drain_timeout",
    }));
    assert!(
        unresolved.is_none(),
        "an absent flag never pauses: {unresolved:?}"
    );
}
