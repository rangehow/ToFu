use super::*;

#[test]
fn route_matcher_claims_exact_hub_paths() {
    assert!(matches!(
        match_route(&Method::GET, "/api/v4/resources/hub"),
        Some(HubRoute::Snapshot)
    ));
    assert!(matches!(
        match_route(&Method::POST, "/api/v4/resources/hub/items"),
        Some(HubRoute::CreateItem)
    ));
    assert!(matches!(
        match_route(&Method::PATCH, "/api/v4/resources/hub/items/gdrive-1"),
        Some(HubRoute::PatchItem(id)) if id == "gdrive-1"
    ));
    assert!(matches!(
        match_route(&Method::DELETE, "/api/v4/resources/hub/items/gdrive-1"),
        Some(HubRoute::DeleteItem(id)) if id == "gdrive-1"
    ));
    assert!(matches!(
        match_route(&Method::POST, "/api/v4/resources/hub/items/gdrive-1/probe"),
        Some(HubRoute::ProbeItem(id)) if id == "gdrive-1"
    ));
    assert!(matches!(
        match_route(&Method::GET, "/api/v4/resources/hub/discover"),
        Some(HubRoute::Discover)
    ));
    assert!(matches!(
        match_route(&Method::POST, "/api/v4/resources/hub/probe-all"),
        Some(HubRoute::ProbeAll)
    ));
    assert!(matches!(
        match_route(&Method::GET, "/api/v4/resources/hub/items/baidu-1/files"),
        Some(HubRoute::FilesList(id)) if id == "baidu-1"
    ));
    assert!(matches!(
        match_route(&Method::POST, "/api/v4/resources/hub/items/baidu-1/files/read"),
        Some(HubRoute::FilesRead(id)) if id == "baidu-1"
    ));
    assert!(matches!(
        match_route(&Method::POST, "/api/v4/resources/hub/items/baidu-1/files/write"),
        Some(HubRoute::FilesWrite(id)) if id == "baidu-1"
    ));
    assert!(matches!(
        match_route(
            &Method::POST,
            "/api/v4/resources/hub/items/baidu-1/files/import-knowledge"
        ),
        Some(HubRoute::FilesImportKnowledge(id)) if id == "baidu-1"
    ));
    assert!(claims_mutation(
        &Method::POST,
        "/api/v4/resources/hub/probe-all"
    ));
    assert!(claims_mutation(
        &Method::POST,
        "/api/v4/resources/hub/items/x/files/read"
    ));
    assert!(claims_mutation(
        &Method::POST,
        "/api/v4/resources/hub/items/x/files/write"
    ));
    assert!(claims_mutation(
        &Method::POST,
        "/api/v4/resources/hub/items/x/files/import-knowledge"
    ));
    assert!(!claims_mutation(
        &Method::GET,
        "/api/v4/resources/hub/discover"
    ));
    assert!(!claims_mutation(
        &Method::GET,
        "/api/v4/resources/hub/items/x/files"
    ));
    assert!(match_route(&Method::GET, "/api/v4/resources").is_none());
    assert!(match_route(&Method::GET, "/api/v4/resources/colab").is_none());
    assert!(claims_mutation(
        &Method::POST,
        "/api/v4/resources/hub/items"
    ));
    assert!(claims_mutation(
        &Method::POST,
        "/api/v4/resources/hub/items/x/probe"
    ));
    assert!(matches!(
        match_route(&Method::GET, "/api/v4/resources/charter"),
        Some(HubRoute::GetCharter)
    ));
    assert!(matches!(
        match_route(&Method::PUT, "/api/v4/resources/charter"),
        Some(HubRoute::PutCharter)
    ));
    assert!(matches!(
        match_route(&Method::POST, "/api/v4/resources/supply/reset-health"),
        Some(HubRoute::ResetSupplyHealth)
    ));
    assert!(claims_mutation(&Method::PUT, "/api/v4/resources/charter"));
    assert!(claims_mutation(
        &Method::POST,
        "/api/v4/resources/supply/reset-health"
    ));
    assert!(!claims_mutation(&Method::GET, "/api/v4/resources/charter"));
    assert!(!claims_mutation(&Method::GET, "/api/v4/resources/hub"));
}

#[test]
fn sanitize_proxy_url_strips_credentials() {
    assert_eq!(
        sanitize_proxy_url("http://alice:secret@proxy.internal:8080/"),
        "http://proxy.internal:8080/"
    );
}
