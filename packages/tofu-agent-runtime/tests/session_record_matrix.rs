//! Negative-input matrix for the runtime session/attempt record boundary.
//!
//! A `RuntimeSessionBinding` arrives as JSON produced by another process (the
//! conversation owner or a resumed turn), so the record decoder must reject
//! malformed input with a governed error and never accept a record whose
//! identifiers or generation counters are silently wrong.

use serde_json::{json, Value};
use tofu_agent_runtime::contracts::RuntimeError;
use tofu_agent_runtime::session::RuntimeSessionBinding;

fn record() -> Value {
    json!({
        "conversation_id": "conv-1",
        "owner_id": "owner-1",
        "runtime_instance_id": "rt-1",
        "external_session_id": "ext-1",
        "environment_id": "local",
        "workspace_id": "ws-1",
        "generation": 1,
        "last_committed_turn_id": "turn-1",
        "delivered_context_digest": "digest",
        "handoff_record_id": "handoff",
        "updated_at": 1.5
    })
}

fn with(field: &str, value: Value) -> Value {
    let mut copy = record();
    copy[field] = value;
    copy
}

#[test]
fn a_well_formed_record_round_trips() {
    let text = record().to_string();
    let decoded: RuntimeSessionBinding = serde_json::from_str(&text).expect("accepted");
    decoded.validate().expect("valid identifiers");
    let wire = serde_json::to_string(&decoded).expect("serializes");
    let again: RuntimeSessionBinding = serde_json::from_str(&wire).expect("round trip");
    assert_eq!(again, decoded, "record changed on the wire");

    // Every optional field may be absent; the defaults are then explicit.
    for field in [
        "environment_id",
        "workspace_id",
        "generation",
        "last_committed_turn_id",
        "delivered_context_digest",
        "handoff_record_id",
        "updated_at",
    ] {
        let mut copy = record();
        copy.as_object_mut().expect("object").remove(field);
        let decoded: RuntimeSessionBinding =
            serde_json::from_value(copy).unwrap_or_else(|error| panic!("{field}: {error}"));
        decoded
            .validate()
            .unwrap_or_else(|error| panic!("{field}: {error:?}"));
        match field {
            "environment_id" => assert_eq!(decoded.environment_id, "local"),
            "workspace_id" => assert_eq!(decoded.workspace_id, ""),
            "generation" => assert_eq!(decoded.generation, 1),
            "last_committed_turn_id" => assert_eq!(decoded.last_committed_turn_id, ""),
            "delivered_context_digest" => assert_eq!(decoded.delivered_context_digest, ""),
            "handoff_record_id" => assert_eq!(decoded.handoff_record_id, ""),
            "updated_at" => assert_eq!(decoded.updated_at, 0.0),
            other => unreachable!("unexpected optional field {other}"),
        }
    }
}

#[test]
fn malformed_records_are_rejected() {
    let cases = vec![
        ("empty text", String::new()),
        ("whitespace", "   \n\t ".to_string()),
        ("truncated object", "{\"conversation_id\": \"c\"".to_string()),
        ("array instead of record", "[]".to_string()),
        ("string instead of record", "\"nope\"".to_string()),
        ("null instead of record", "null".to_string()),
        ("duplicate key", "{\"conversation_id\":\"a\",\"conversation_id\":\"b\"}".to_string()),
        ("control character", "{\"conversation_id\":\"a\\u0000b\"}".to_string()),
        (
            "generation above u64",
            "{\"conversation_id\":\"c\",\"owner_id\":\"o\",\"runtime_instance_id\":\"r\",\"external_session_id\":\"e\",\"generation\":18446744073709551616}".to_string(),
        ),
        (
            "negative generation",
            "{\"conversation_id\":\"c\",\"owner_id\":\"o\",\"runtime_instance_id\":\"r\",\"external_session_id\":\"e\",\"generation\":-1}".to_string(),
        ),
        (
            "generation as string",
            "{\"conversation_id\":\"c\",\"owner_id\":\"o\",\"runtime_instance_id\":\"r\",\"external_session_id\":\"e\",\"generation\":\"3\"}".to_string(),
        ),
        (
            "updated_at out of range",
            "{\"conversation_id\":\"c\",\"owner_id\":\"o\",\"runtime_instance_id\":\"r\",\"external_session_id\":\"e\",\"updated_at\":1e400}".to_string(),
        ),
        (
            "unknown field",
            "{\"conversation_id\":\"c\",\"owner_id\":\"o\",\"runtime_instance_id\":\"r\",\"external_session_id\":\"e\",\"extra\":1}".to_string(),
        ),
    ];
    for (label, text) in cases {
        let err = match serde_json::from_str::<RuntimeSessionBinding>(&text) {
            Ok(decoded) => panic!("{label} was accepted: {text} -> {decoded:?}"),
            Err(err) => err,
        };
        assert!(
            err.is_syntax() || err.is_eof() || err.is_data(),
            "{label} produced unexpected error category: {err:?}"
        );
        assert!(
            !err.to_string().is_empty(),
            "{label} produced an empty error"
        );
    }

    // Invalid UTF-8 bytes are rejected rather than lossily decoded.
    let mut bytes = br#"{"conversation_id":"a"#.to_vec();
    bytes.push(0xff);
    bytes.extend_from_slice(
        br#"","owner_id":"o","runtime_instance_id":"r","external_session_id":"e"}"#,
    );
    let utf8_err = match serde_json::from_slice::<RuntimeSessionBinding>(&bytes) {
        Ok(decoded) => panic!("invalid UTF-8 was accepted: {decoded:?}"),
        Err(err) => err,
    };
    assert!(
        utf8_err.is_syntax() || utf8_err.is_data(),
        "unexpected error for invalid UTF-8: {utf8_err:?}"
    );
}

#[test]
fn blank_identifiers_and_zero_generation_are_refused() {
    for field in [
        "conversation_id",
        "owner_id",
        "runtime_instance_id",
        "external_session_id",
    ] {
        for blank in ["", "   ", "\n\t"] {
            let value: RuntimeSessionBinding =
                serde_json::from_value(with(field, json!(blank))).expect("shape is valid");
            assert_eq!(
                value.validate(),
                Err(RuntimeError::invalid(&format!("{field} is required"))),
                "blank {field} ({blank:?}) must return exact RuntimeError::InvalidInput"
            );
        }
    }
    let zero: RuntimeSessionBinding =
        serde_json::from_value(with("generation", json!(0))).expect("shape is valid");
    assert_eq!(
        zero.validate(),
        Err(RuntimeError::invalid("generation must be positive"))
    );

    let max: RuntimeSessionBinding =
        serde_json::from_value(with("generation", json!(u64::MAX))).expect("u64::MAX fits");
    assert_eq!(max.validate(), Ok(()));
}

#[test]
fn hostile_identifiers_are_preserved_verbatim() {
    // Identifiers are opaque: unicode, control characters and very long values
    // must survive the decoder unchanged instead of being truncated or rejected
    // by an accidental byte/char mix-up.
    let long = "x".repeat(100_000);
    for identifier in [
        "会话-1",
        "id with spaces",
        "line\nbreak",
        "nul\u{0}inside",
        long.as_str(),
    ] {
        let decoded: RuntimeSessionBinding =
            serde_json::from_value(with("conversation_id", json!(identifier)))
                .unwrap_or_else(|error| panic!("{identifier:?}: {error}"));
        assert_eq!(decoded.conversation_id, identifier);
        decoded
            .validate()
            .unwrap_or_else(|error| panic!("{identifier:?}: {error:?}"));
    }
}
