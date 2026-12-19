//! Behavior spec for the owner-scoped paper submission ledger:
//! - `POST` / `GET /api/v4/projects/{project_id}/paper-submission-ledger`
//!
//! Covers owner isolation (A cannot read/write B), honest null for
//! missing/unknown/tampered fields (never fabricated), readable
//! prior/concurrent submission facts, and server-assigned recording time.

use std::collections::BTreeSet;
use std::sync::Arc;

use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};

struct MockProjectStore;

impl ApiStoragePort for MockProjectStore {
    fn query(
        &self,
        operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "record.list" {
            return Ok(Value::Array(Vec::new()));
        }
        Ok(Value::Null)
    }

    fn command(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
    }
}

fn owner_principal(owner_id: i64) -> AuthContext {
    AuthContext {
        key_id: "test-key".into(),
        name: "test-owner".into(),
        scopes: BTreeSet::new(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner_id),
        account_user_id: owner_id.to_string(),
        tenant_id: None,
    }
}

macro_rules! body_json {
    ($resp:expr) => {
        serde_json::from_slice::<Value>(&$resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap()
    };
}

#[tokio::test]
async fn submission_ledger_is_owner_isolated_and_never_fabricates_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let routes = NativeRoutes::with_store(Arc::new(MockProjectStore)).with_data_dir(&data_dir);
    let owner_a = owner_principal(42);
    let owner_b = owner_principal(43);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let path = "/api/v4/projects/projA/paper-submission-ledger";

    // Unauthenticated access fails closed.
    let unauth_get = routes
        .handle(
            &Method::GET,
            path,
            None,
            &HeaderMap::new(),
            Bytes::new(),
            None,
            "req-1",
        )
        .await
        .expect("route matched");
    assert_eq!(unauth_get.status(), StatusCode::UNAUTHORIZED);
    let unauth_post = routes
        .handle(
            &Method::POST,
            path,
            None,
            &headers,
            Bytes::from_static(b"{}"),
            None,
            "req-2",
        )
        .await
        .expect("route matched");
    assert_eq!(unauth_post.status(), StatusCode::UNAUTHORIZED);

    // Missing venue is rejected, never invented.
    let no_venue = routes
        .handle(
            &Method::POST,
            path,
            None,
            &headers,
            Bytes::from(serde_json::to_vec(&json!({"source": "user"})).unwrap()),
            Some(&owner_a),
            "req-3",
        )
        .await
        .expect("route matched");
    assert_eq!(no_venue.status(), StatusCode::BAD_REQUEST);

    // Owner A records a prior submission with an unknown concurrent flag,
    // an unknown author role, a tampered client time and unknown fields.
    let client_tampered_time = 1_i64;
    let first = routes
        .handle(
            &Method::POST,
            path,
            None,
            &headers,
            Bytes::from(
                serde_json::to_vec(&json!({
                    "venue": "acl-arr",
                    "cycle": "acl-2026",
                    "authors": [
                        {"author_ref": "orcid:0000-0001", "role": "first"},
                        {"author_ref": "bob"}
                    ],
                    "prior_submission": true,
                    "concurrent_submission": "maybe",
                    "state": "submitted",
                    "source": "user_confirmed",
                    "entry_id": "sub-prior-1",
                    "recorded_at_ms": client_tampered_time,
                    "unexpected_partner_field": {"should": "be ignored"}
                }))
                .unwrap(),
            ),
            Some(&owner_a),
            "req-4",
        )
        .await
        .expect("route matched");
    assert_eq!(first.status(), StatusCode::OK);
    let first_body = body_json!(first);
    assert_eq!(first_body["data"]["schema"], "paper.submission_ledger.v1");
    let entry = &first_body["data"]["entry"];
    assert_eq!(entry["venue"], "acl-arr");
    assert_eq!(entry["prior_submission"], true);
    assert!(
        entry["concurrent_submission"].is_null(),
        "non-bool is honest null"
    );
    assert_eq!(entry["authors"][0]["role"], "first");
    assert!(
        entry["authors"][1]["role"].is_null(),
        "missing role is null"
    );
    assert_ne!(
        entry["recorded_at_ms"].as_i64().unwrap(),
        client_tampered_time,
        "client-supplied time is ignored"
    );
    assert!(
        entry.get("unexpected_partner_field").is_none(),
        "unknown fields ignored"
    );

    // Owner A records a second, concurrent submission with an unknown state.
    let second = routes
        .handle(
            &Method::POST,
            path,
            None,
            &headers,
            Bytes::from(
                serde_json::to_vec(&json!({
                    "venue": "acl-arr",
                    "prior_submission": false,
                    "concurrent_submission": true,
                    "source": "user_confirmed"
                }))
                .unwrap(),
            ),
            Some(&owner_a),
            "req-5",
        )
        .await
        .expect("route matched");
    assert_eq!(second.status(), StatusCode::OK);
    let second_body = body_json!(second);
    assert_eq!(
        second_body["data"]["entry"]["state"],
        Value::Null,
        "missing state stays null"
    );
    assert_eq!(
        second_body["data"]["entry"]["authors"],
        Value::Null,
        "missing authors stays null"
    );

    // Owner A reads both facts back, including duplicate/concurrent facts.
    let a_get = routes
        .handle(
            &Method::GET,
            path,
            None,
            &headers,
            Bytes::new(),
            Some(&owner_a),
            "req-6",
        )
        .await
        .expect("route matched");
    assert_eq!(a_get.status(), StatusCode::OK);
    let a_body = body_json!(a_get);
    let a_entries = a_body["data"]["entries"].as_array().unwrap();
    assert_eq!(a_entries.len(), 2);
    assert_eq!(a_entries[0]["entry_id"], "sub-prior-1");
    assert_eq!(a_entries[0]["prior_submission"], true);
    assert_eq!(a_entries[1]["prior_submission"], false);
    assert_eq!(a_entries[1]["concurrent_submission"], true);

    // Owner B cannot read owner A's ledger, even for the same project id…
    let b_get = routes
        .handle(
            &Method::GET,
            path,
            None,
            &headers,
            Bytes::new(),
            Some(&owner_b),
            "req-7",
        )
        .await
        .expect("route matched");
    assert_eq!(b_get.status(), StatusCode::OK);
    let b_body = body_json!(b_get);
    assert_eq!(b_body["data"]["owner_user_id"], 43);
    assert_eq!(b_body["data"]["entries"], json!([]));

    // …and owner B writes to an isolated file; owner A's ledger is untouched.
    let b_post = routes
        .handle(
            &Method::POST,
            path,
            None,
            &headers,
            Bytes::from(
                serde_json::to_vec(&json!({"venue": "icml-2027", "concurrent_submission": true}))
                    .unwrap(),
            ),
            Some(&owner_b),
            "req-8",
        )
        .await
        .expect("route matched");
    assert_eq!(b_post.status(), StatusCode::OK);
    let a_after_b = routes
        .handle(
            &Method::GET,
            path,
            None,
            &headers,
            Bytes::new(),
            Some(&owner_a),
            "req-9",
        )
        .await
        .expect("route matched");
    let a_after_body = body_json!(a_after_b);
    assert_eq!(a_after_body["data"]["entries"].as_array().unwrap().len(), 2);
    assert_eq!(a_after_body["data"]["entries"][0]["venue"], "acl-arr");

    // Tampered/missing stored fields are projected as honest null, intact
    // fields stay readable.
    let stored = data_dir.join("config/paper-submission-ledger/default/42/projA.json");
    assert!(stored.is_file(), "owner-scoped file exists at {stored:?}");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&stored).unwrap()).unwrap();
    let row = doc["entries"][0].as_object_mut().unwrap();
    row.remove("prior_submission");
    row.insert("venue".into(), json!(123));
    row.insert("state".into(), json!("nonsense_state"));
    row["authors"][0]["role"] = json!("bogus_role");
    std::fs::write(&stored, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
    let tampered = routes
        .handle(
            &Method::GET,
            path,
            None,
            &headers,
            Bytes::new(),
            Some(&owner_a),
            "req-10",
        )
        .await
        .expect("route matched");
    assert_eq!(tampered.status(), StatusCode::OK);
    let tampered_body = body_json!(tampered);
    let rows = tampered_body["data"]["entries"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0]["prior_submission"].is_null());
    assert!(rows[0]["venue"].is_null());
    assert!(rows[0]["state"].is_null());
    assert!(rows[0]["authors"][0]["role"].is_null());
    assert_eq!(rows[0]["authors"][0]["author_ref"], "orcid:0000-0001");
    assert_eq!(rows[1]["prior_submission"], false);
    assert_eq!(rows[1]["concurrent_submission"], true);
}
