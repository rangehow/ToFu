use super::*;
use serde_json::json;

fn v2_offering() -> Value {
    json!([{
        "offering_id": "off-kling-40",
        "provider_access_id": "access-klingai",
        "enabled": true,
        "capabilities": ["video_gen"],
        "model": {"creator_id": "kuaishou", "model_id": "kling-4.0"},
    }])
}

fn v2_deployments() -> Value {
    json!([{
        "deployment_id": "dep-kling-40",
        "offering_id": "off-kling-40",
        "connection_id": "conn-klingai",
        "wire_model_id": "kling-4.0",
        "priority": 100,
    }])
}

fn v2_accesses() -> Value {
    json!([{
        "provider_access_id": "access-klingai",
        "provider_id": "klingai",
        "enabled": true,
    }])
}

fn matched(
    requested: Option<&str>,
    preferred: Option<&str>,
) -> Option<(String, String, String, String, String)> {
    let offerings = v2_offering();
    let deployments = v2_deployments();
    let accesses = v2_accesses();
    match_v2_flat_target(
        offerings.as_array().unwrap(),
        deployments.as_array().unwrap(),
        accesses.as_array().unwrap(),
        requested,
        preferred,
        "video_gen",
    )
}

#[test]
fn v2_join_matches_official_model_and_creator() {
    assert_eq!(
        matched(Some("kling-4.0"), Some("kuaishou")),
        Some((
            "kling-4.0".to_owned(),
            "kling-4.0".to_owned(),
            "klingai".to_owned(),
            "conn-klingai".to_owned(),
            "access-klingai".to_owned(),
        ))
    );
}

#[test]
fn v2_join_matches_namespaced_wire_and_provider_key() {
    let got = matched(Some("klingai/kling-4.0"), Some("klingai")).unwrap();
    assert_eq!(got.1, "kling-4.0");
    assert_eq!(got.2, "klingai");
}

#[test]
fn v2_join_rejects_wrong_creator_and_unknown_model() {
    assert_eq!(matched(Some("kling-4.0"), Some("bytedance")), None);
    assert_eq!(matched(Some("no-such-model"), None), None);
    assert_eq!(matched(None, Some("bytedance")), None);
}

#[test]
fn v2_join_chat_capability_never_matches_image_or_video_gen() {
    let offerings = json!([
        {
            "offering_id": "off-img",
            "provider_access_id": "access-klingai",
            "enabled": true,
            "capabilities": ["image_gen"],
            "model": {"creator_id": "google", "model_id": "gemini-3.1-flash-lite-image"},
        },
        {
            "offering_id": "off-vid",
            "provider_access_id": "access-klingai",
            "enabled": true,
            "capabilities": ["video_gen"],
            "model": {"creator_id": "kuaishou", "model_id": "kling-4.0"},
        }
    ]);
    let deployments = json!([
        {
            "deployment_id": "dep-img",
            "offering_id": "off-img",
            "connection_id": "conn-klingai",
            "wire_model_id": "gemini-3.1-flash-lite-image",
            "priority": 1,
        },
        {
            "deployment_id": "dep-vid",
            "offering_id": "off-vid",
            "connection_id": "conn-klingai",
            "wire_model_id": "kling-4.0",
            "priority": 2,
        }
    ]);
    let accesses = v2_accesses();
    assert_eq!(
        match_v2_flat_target(
            offerings.as_array().unwrap(),
            deployments.as_array().unwrap(),
            accesses.as_array().unwrap(),
            None,
            None,
            "chat",
        ),
        None
    );
}

#[test]
fn v2_join_skips_pending_identity_offerings() {
    let offerings = json!([{
        "offering_id": "off-pending",
        "provider_access_id": "access-klingai",
        "enabled": true,
        "capabilities": ["video_gen"],
        "pending_model_id": "kling-99",
    }]);
    let deployments = json!([{
        "deployment_id": "dep-pending",
        "offering_id": "off-pending",
        "connection_id": "conn-klingai",
        "wire_model_id": "kling-99",
    }]);
    let accesses = v2_accesses();
    assert_eq!(
        match_v2_flat_target(
            offerings.as_array().unwrap(),
            deployments.as_array().unwrap(),
            accesses.as_array().unwrap(),
            Some("kling-99"),
            None,
            "video_gen",
        ),
        None
    );
}
