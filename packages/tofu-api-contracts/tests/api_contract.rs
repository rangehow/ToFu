//! The generated HTTP contract covers the derived endpoint index exactly, and
//! its Conversation Sync bodies decode the golden wire fixtures losslessly.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;
use tofu_api_contracts::generated_api_v1::{self as api, Transport, OPERATIONS};

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn operations_match_the_endpoint_index() {
    let text = fs::read_to_string(repository().join("contracts/api_endpoint_index_v1.json"))
        .expect("endpoint index");
    let index: serde_json::Value = serde_json::from_str(&text).expect("index json");
    let expected: BTreeSet<(String, String, String)> = index["endpoints"]
        .as_array()
        .expect("endpoints")
        .iter()
        .map(|endpoint| {
            (
                endpoint["method"].as_str().unwrap().to_owned(),
                endpoint["path"].as_str().unwrap().to_owned(),
                endpoint["transport"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let actual: BTreeSet<(String, String, String)> = OPERATIONS
        .iter()
        .map(|operation| {
            let transport = match operation.transport {
                Transport::Http => "http",
                Transport::Websocket => "websocket",
            };
            (
                operation.method.to_owned(),
                operation.rule.to_owned(),
                transport.to_owned(),
            )
        })
        .collect();
    assert_eq!(actual.len(), OPERATIONS.len(), "duplicate operations");
    assert_eq!(actual, expected);
    assert_eq!(index["apiMajor"].as_u64(), Some(u64::from(api::API_MAJOR)));
    let push = api::operation("GET", "/api/push").expect("push websocket");
    assert_eq!(push.transport, Transport::Websocket);
}

fn round_trip<T: DeserializeOwned + Serialize>(fixture: &str) {
    let path = repository()
        .join("contracts/fixtures/sync_v3")
        .join(fixture);
    let text = fs::read_to_string(&path).expect("fixture");
    let original: serde_json::Value = serde_json::from_str(&text).expect("fixture json");
    let decoded: T = serde_json::from_value(original.clone())
        .unwrap_or_else(|error| panic!("{fixture} does not decode: {error}"));
    assert_eq!(
        serde_json::to_value(&decoded).expect("encode"),
        original,
        "{fixture} changed in a round trip"
    );
}

#[test]
fn endpoint_index_owners_are_native_rust_files() {
    let text = fs::read_to_string(repository().join("contracts/api_endpoint_index_v1.json"))
        .expect("endpoint index");
    let index: serde_json::Value = serde_json::from_str(&text).expect("index json");
    for endpoint in index["endpoints"].as_array().expect("endpoints") {
        let owner = endpoint["owner"].as_str().expect("owner");
        assert!(
            owner.starts_with("packages/tofu-front-rs/host/src/") && owner.ends_with(".rs"),
            "endpoint {} has non-native owner {owner}",
            endpoint["path"].as_str().unwrap_or("?")
        );
        assert!(
            repository().join(owner).is_file(),
            "endpoint {} owner does not exist: {owner}",
            endpoint["path"].as_str().unwrap_or("?")
        );
        let native = endpoint["nativeOwner"]
            .as_array()
            .expect("nativeOwner array");
        assert!(!native.is_empty(), "empty nativeOwner for {owner}");
        for file in native {
            let file = file.as_str().expect("nativeOwner string");
            assert!(
                file.starts_with("packages/tofu-front-rs/host/src/") && file.ends_with(".rs"),
                "endpoint {} has non-native module {file}",
                endpoint["path"].as_str().unwrap_or("?")
            );
            assert!(
                repository().join(file).is_file(),
                "endpoint {} native module does not exist: {file}",
                endpoint["path"].as_str().unwrap_or("?")
            );
        }
    }
}

#[test]
fn operations_table_is_a_complete_route_registration_table() {
    use tofu_api_contracts::generated_api_v1::{Transport, OPERATIONS};
    let mut seen = BTreeSet::new();
    for operation in OPERATIONS {
        assert!(!operation.method.is_empty(), "empty method");
        assert!(!operation.rule.is_empty(), "empty rule");
        assert!(
            !operation.owner.is_empty(),
            "empty owner for {}",
            operation.rule
        );
        assert!(
            !operation.handler.is_empty(),
            "empty handler for {}",
            operation.rule
        );
        assert!(matches!(
            operation.transport,
            Transport::Http | Transport::Websocket
        ));
        let transport = match operation.transport {
            Transport::Http => "http",
            Transport::Websocket => "websocket",
        };
        assert!(
            seen.insert((operation.method, operation.rule, transport)),
            "duplicate operation {} {}",
            operation.method,
            operation.rule
        );
    }
}

#[test]
fn operations_match_the_route_registry() {
    use tofu_api_contracts::route_registry::ROUTES;

    // Match the generator's full sort key, including HTTP before WebSocket.
    let mut routes: Vec<_> = ROUTES.iter().collect();
    routes.sort_by_key(|r| (r.rule, r.method, r.transport == Transport::Websocket));
    assert_eq!(routes.len(), OPERATIONS.len());
    for (route, operation) in routes.into_iter().zip(OPERATIONS) {
        let expected = api::Operation {
            method: route.method,
            path: route.path,
            rule: route.rule,
            operation_id: route.operation_id,
            transport: route.transport,
            response_contract: route.response_contract,
            raw_success: route.raw_success,
            scope: route.scope,
            public: route.public,
            required_scopes: route.required_scopes,
            bridge: route.bridge,
            documented: route.documented,
            owner: route.owner,
            handler: route.handler,
        };
        assert_eq!(*operation, expected, "{} {}", route.method, route.rule);
    }
}

#[test]
fn conversation_sync_fixtures_round_trip() {
    round_trip::<api::ConversationSyncV3ConversationSyncSnapshot>("ConversationSyncSnapshot.json");
    round_trip::<api::ConversationSyncV3ConversationTurnPage>("ConversationTurnPage.json");
    round_trip::<api::ConversationSyncV3ConversationChange>("ConversationChange.json");
    round_trip::<api::ConversationSyncV3SyncHeartbeat>("SyncHeartbeat.json");
    round_trip::<api::ConversationSyncV3SyncResetRequired>("SyncResetRequired.json");
}

#[test]
fn closed_problem_envelope_round_trips_and_refuses_undeclared_members() {
    let text = r#"{"type":"about:blank","title":"Not Found","status":404,"detail":"x","instance":"/api/v4/x","code":"not_found","requestId":"r","retryAfterSec":3}"#;
    let original: serde_json::Value = serde_json::from_str(text).unwrap();
    let decoded: api::Problem = serde_json::from_value(original.clone()).expect("problem");
    assert_eq!(serde_json::to_value(&decoded).unwrap(), original);
    let mut extended = original.clone();
    extended["traceId"] = serde_json::Value::from("t");
    let err = serde_json::from_value::<api::Problem>(extended)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("unknown field `traceId`"),
        "expected unknown field rejection, got: {err}"
    );
}

#[test]
fn api_wire_types_reject_missing_required_fields_null_and_wrong_primitives() {
    let problem_base: serde_json::Value = serde_json::from_str(
        r#"{"type":"about:blank","title":"Not Found","status":404,"detail":"x","instance":"/api/v4/x","code":"not_found","requestId":"r"}"#,
    )
    .unwrap();

    // Missing required field (`status` and `title`).
    for required in ["type", "title", "status", "code", "requestId"] {
        let mut missing = problem_base.clone();
        missing.as_object_mut().unwrap().remove(required);
        let err = serde_json::from_value::<api::Problem>(missing)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("missing field `{required}`")),
            "expected missing field `{required}`, got: {err}"
        );
    }

    // Wrong primitive type (`status` as string instead of integer).
    let mut bad_status = problem_base.clone();
    bad_status["status"] = serde_json::json!("404");
    let err = serde_json::from_value::<api::Problem>(bad_status)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("invalid type"),
        "expected invalid type error for status, got: {err}"
    );

    // Explicit `null` for non-nullable required field `title`.
    let mut null_title = problem_base;
    null_title["title"] = serde_json::Value::Null;
    let err = serde_json::from_value::<api::Problem>(null_title)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("invalid type: null"),
        "expected null rejection for title, got: {err}"
    );

    // SyncHeartbeat fixture negative controls: missing field, wrong primitive, null, undeclared field.
    let hb_path = repository().join("contracts/fixtures/sync_v3/SyncHeartbeat.json");
    let hb_base: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(hb_path).unwrap()).unwrap();
    for required in [
        "conversationId",
        "cursor",
        "degraded",
        "serverBootId",
        "type",
    ] {
        let mut hb_missing = hb_base.clone();
        hb_missing.as_object_mut().unwrap().remove(required);
        let err = serde_json::from_value::<api::ConversationSyncV3SyncHeartbeat>(hb_missing)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("missing field `{required}`")),
            "expected missing `{required}`, got: {err}"
        );
    }

    let mut hb_bad_bool = hb_base.clone();
    hb_bad_bool["degraded"] = serde_json::json!("true");
    let err = serde_json::from_value::<api::ConversationSyncV3SyncHeartbeat>(hb_bad_bool)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("invalid type"),
        "expected invalid type for degraded, got: {err}"
    );

    let mut hb_null_cursor = hb_base.clone();
    hb_null_cursor["cursor"] = serde_json::Value::Null;
    let err = serde_json::from_value::<api::ConversationSyncV3SyncHeartbeat>(hb_null_cursor)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("invalid type: null"),
        "expected null rejection for cursor, got: {err}"
    );

    let mut hb_extra = hb_base;
    hb_extra["unexpectedField"] = serde_json::json!(1);
    let err = serde_json::from_value::<api::ConversationSyncV3SyncHeartbeat>(hb_extra)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("unknown field `unexpectedField`"),
        "expected unknown field rejection on SyncHeartbeat, got: {err}"
    );

    // SyncResetRequired fixture: wrong enum/discriminator value and null reason.
    let reset_path = repository().join("contracts/fixtures/sync_v3/SyncResetRequired.json");
    let reset_base: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(reset_path).unwrap()).unwrap();
    let mut reset_null = reset_base.clone();
    reset_null["reason"] = serde_json::Value::Null;
    let err = serde_json::from_value::<api::ConversationSyncV3SyncResetRequired>(reset_null)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("invalid type: null"),
        "expected null rejection for reason, got: {err}"
    );

    let mut reset_bad_reason = reset_base;
    reset_bad_reason["reason"] = serde_json::json!("bogus_reset_reason");
    let err = serde_json::from_value::<api::ConversationSyncV3SyncResetRequired>(reset_bad_reason)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("unknown variant `bogus_reset_reason`"),
        "expected unknown variant rejection for reason, got: {err}"
    );
}

#[test]
fn turn_projection_whitelist_matches_openapi_schema() {
    use tofu_contracts::turn_steer::{is_valid_projection_key, VALID_PROJECTION_KEYS};

    // Binary search requires strict ascending lexicographical order.
    for pair in VALID_PROJECTION_KEYS.windows(2) {
        assert!(
            pair[0] < pair[1],
            "VALID_PROJECTION_KEYS must be strictly sorted: {:?} vs {:?}",
            pair[0],
            pair[1]
        );
    }

    let yaml = fs::read_to_string(repository().join("contracts/api_v1.yaml")).expect("api_v1.yaml");
    let mut in_schema = false;
    let mut in_props = false;
    let mut expected = BTreeSet::new();
    for line in yaml.lines() {
        if !in_schema {
            if line == "    ConversationSyncV3_TurnProjection:" {
                in_schema = true;
            }
            continue;
        }
        if line.starts_with("    ") && !line.starts_with("     ") && line.ends_with(':') {
            break;
        }
        if line == "      properties:" {
            in_props = true;
            continue;
        }
        if in_props && line.starts_with("      ") && !line.starts_with("       ") {
            in_props = false;
            continue;
        }
        if in_props {
            if let Some(rest) = line.strip_prefix("        ") {
                if !rest.starts_with(' ') {
                    if let Some((name, _)) = rest.split_once(':') {
                        expected.insert(name.to_owned());
                    }
                }
            }
        }
    }
    assert!(
        !expected.is_empty(),
        "failed to parse ConversationSyncV3_TurnProjection properties from contracts/api_v1.yaml"
    );
    let actual: BTreeSet<String> = VALID_PROJECTION_KEYS
        .iter()
        .map(|k| (*k).to_owned())
        .collect();
    assert_eq!(actual, expected);
    assert!(is_valid_projection_key("content"));
    assert!(!is_valid_projection_key("input_actor"));
    assert!(!is_valid_projection_key("_requeuedFromSteer"));
}

#[test]
fn every_non_public_operation_declares_non_empty_required_scopes() {
    let mut unscoped = Vec::new();
    for operation in OPERATIONS {
        if operation.public == Some(true) {
            continue;
        }
        let empty = operation
            .required_scopes
            .is_none_or(|scopes| scopes.is_empty());
        if empty {
            unscoped.push(format!("{} {}", operation.method, operation.rule));
        }
    }
    assert!(
        unscoped.is_empty(),
        "found {} non-public operation(s) with missing or empty required_scopes:\n{}",
        unscoped.len(),
        unscoped.join("\n")
    );
}

#[test]
fn delivery_unknown_error_kind_is_contract_serializable() {
    use tofu_api_contracts::generated_api_v1::{
        TypedErrorEnvelope, TypedErrorEnvelopeKind, TypedErrorEnvelopeSeverity,
    };
    use tofu_api_contracts::openapi_components::{ComponentCategory, COMPONENTS};

    assert_eq!(
        serde_json::to_value(TypedErrorEnvelopeKind::DeliveryUnknown).unwrap(),
        serde_json::json!("delivery_unknown")
    );
    assert_eq!(
        serde_json::from_value::<TypedErrorEnvelopeKind>(serde_json::json!("delivery_unknown"))
            .unwrap(),
        TypedErrorEnvelopeKind::DeliveryUnknown
    );

    let component = COMPONENTS
        .iter()
        .find(|component| {
            component.category == ComponentCategory::Schema
                && component.name == "TypedErrorEnvelope"
        })
        .expect("TypedErrorEnvelope OpenAPI component");
    let schema: serde_json::Value =
        serde_json::from_str(component.json).expect("TypedErrorEnvelope schema json");
    assert!(
        schema["properties"]["kind"]["enum"]
            .as_array()
            .expect("kind enum")
            .iter()
            .any(|value| value == "delivery_unknown"),
        "TypedErrorEnvelope.kind enum must list delivery_unknown"
    );

    let wire = serde_json::json!({
        "kind": "delivery_unknown",
        "severity": "error",
        "retryable": false,
        "message": "Response lost after delivery",
        "hint": "",
        "detail": "provider_delivery_unknown: response head failed: unexpected EOF",
        "model": "gpt-5",
        "context": "",
        "source": "llm-stream",
        "raw": ""
    });
    let envelope: TypedErrorEnvelope =
        serde_json::from_value(wire.clone()).expect("delivery_unknown envelope decodes");
    assert_eq!(envelope.kind, TypedErrorEnvelopeKind::DeliveryUnknown);
    assert_eq!(envelope.severity, TypedErrorEnvelopeSeverity::Error);
    assert!(!envelope.retryable);
    assert_eq!(serde_json::to_value(&envelope).unwrap(), wire);
}
