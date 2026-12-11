//! The generated HTTP contract covers the derived endpoint index exactly, and
//! its Conversation Sync bodies decode the golden wire fixtures losslessly.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;
use tofu_contracts::generated_api_v1::{self as api, Transport, OPERATIONS};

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
    use tofu_contracts::generated_api_v1::{Transport, OPERATIONS};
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
    use tofu_contracts::generated_api_v1::{Transport, OPERATIONS};
    use tofu_contracts::route_registry::ROUTES;
    assert_eq!(ROUTES.len(), OPERATIONS.len());
    for route in ROUTES {
        let operation = OPERATIONS
            .iter()
            .find(|operation| {
                operation.method.eq_ignore_ascii_case(route.method)
                    && operation.rule == route.rule
                    && matches!(
                        (operation.transport, route.transport),
                        (Transport::Http, Transport::Http)
                            | (Transport::Websocket, Transport::Websocket)
                    )
            })
            .unwrap_or_else(|| panic!("{} {} not in OPERATIONS", route.method, route.rule));
        assert_eq!(operation.owner, route.owner, "{} owner", route.rule);
        assert_eq!(operation.handler, route.handler, "{} handler", route.rule);
        assert_eq!(
            operation.required_scopes, route.required_scopes,
            "{} scopes",
            route.rule
        );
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
    let mut extended = original;
    extended["traceId"] = serde_json::Value::from("t");
    assert!(serde_json::from_value::<api::Problem>(extended).is_err());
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
