use super::{make_principal, new_temp_dir, Wave7MockStore};
use bytes::Bytes;
use http::{header::CONTENT_TYPE, HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tofu_front_host::{resource_egress, routes::NativeRoutes};
use tofu_resource_fabric::network::public_page::{PublicPage, PublicWebScope, PublicWebShare};
use tofu_resource_fabric::network::relay_socket;

#[tokio::test]
async fn shared_public_page_traverses_the_owner_local_port_and_paired_queue() {
    exercise_public_web_share(PublicWebScope::Page).await;
}

#[tokio::test]
async fn shared_public_site_authorizes_other_paths_at_one_origin() {
    exercise_public_web_share(PublicWebScope::Site).await;
}

async fn exercise_public_web_share(scope: PublicWebScope) {
    let directory = new_temp_dir("public-web");
    let store = Wave7MockStore::new();
    let target = "https://pages.example/article";
    let page = PublicPage::parse(target).unwrap();
    let share = PublicWebShare::for_request(page.clone(), scope).unwrap();
    let (share_operation, revoke_operation, endpoint) = match scope {
        PublicWebScope::Page => ("share_public_page", "revoke_public_page", target),
        PublicWebScope::Site => (
            "share_public_site",
            "revoke_public_site",
            "https://pages.example/from-chat",
        ),
    };
    let feature = scope.feature();
    let page_feature = PublicWebScope::Page.feature();
    store.records.lock().unwrap().extend([
        (
            ("desktop.node.v1".into(), "1:gpu-01".into()),
            (json!({
                "version":1,"owner":1,"nodeId":"gpu-01","state":"active",
                "credentialId":"bridge-1","name":"GPU"
            }), 1),
        ),
        (
            ("desktop.device_policy.v1".into(), "1".into()),
            (json!({
                "version":1,"owner":1,"defaults":{"computer":null,"server":null,"browser":null},
                "ceilings":{"gpu-01":{"write":false,"exec":false,"gui":false,"egress":true,"codex_login":false}}
            }), 1),
        ),
    ]);
    let routes = NativeRoutes::with_store(store.clone());
    let _listener = resource_egress::Listener::bind(&directory.0, 1, Arc::clone(&routes), |pid| {
        pid == std::process::id()
    })
    .unwrap();
    let mut admin = make_principal(1, "owner", &["admin"], false);
    let mut attached = make_principal(1, "bridge-1", &["agents:bridge"], false);
    let mut unrelated = make_principal(1, "bridge-2", &["agents:bridge"], false);
    for principal in [&mut admin, &mut attached, &mut unrelated] {
        principal.tenant_id = None;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let mut agent = json!({
        "agent_id":"gpu-01", "protocol_version":3, "execution_slots":0, "active_command_ids":[],
        "protocol_features":{"resource_manifest":1,(page_feature):1}, "capabilities":{"egress":true},
        "manifest":{
            "schema":"tofu.node-manifest/v1",
            "node":{"id":"gpu-01","name":"GPU","kind":"server","platform":"linux","architecture":"x86_64","boot_id":"boot-1"},
            "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native","collected_at":now,"ttl_seconds":300},
            "network":{
                "exported_services":[{"service_id":"article","target":share.target(),"protocol":"https","bridge_kind":"service_relay"}],
                "reachability":[{
                    "source_node_id":"gpu-01","target":share.target(),"access_kind":"native","protocol":"https",
                    "state":"reachable","evidence_source":"probe","observed_at":now,"ttl_seconds":300,"revision":1
                }]
            }
        }
    });
    let poll = |principal, agent: Value, results: Value| {
        let routes = Arc::clone(&routes);
        let headers = headers.clone();
        async move {
            let envelope = json!({"agent":agent,"results":results,"streams":[]});
            let response = routes
                .handle(
                    &Method::POST,
                    "/api/desktop/poll",
                    None,
                    &headers,
                    Bytes::from(envelope.to_string()),
                    Some(principal),
                    "shared-page-test",
                )
                .await
                .unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    agent["protocol_features"][feature] = json!(1);
    let mut manifest_update = agent.clone();
    let first = poll(&attached, agent.clone(), json!([])).await;
    assert_eq!(first["manifest_resync_required"], false, "{first}");
    agent.as_object_mut().unwrap().remove("manifest");

    let read = |owner, page| {
        let path = directory.0.clone();
        tokio::task::spawn_blocking(move || {
            let socket = relay_socket::connect(&path, Duration::from_secs(10))?;
            relay_socket::request(socket, owner, &page)
        })
    };
    let wrong_owner = read(2, page.clone()).await.unwrap();
    assert!(wrong_owner.is_err());
    let other_page = PublicPage::parse("https://pages.example/other").unwrap();
    assert!(read(1, other_page).await.unwrap().unwrap().is_none());
    assert!(read(1, page.clone()).await.unwrap().unwrap().is_none());
    let reviewed_endpoint = share.page().target();
    let confirm_change = |operation| {
        let routes = Arc::clone(&routes);
        let headers = headers.clone();
        let owner = &admin;
        async move {
            let body = json!({"operation":operation,"endpoint":endpoint});
            let created = routes
                .handle(
                    &Method::POST,
                    "/api/v4/resources/changes",
                    None,
                    &headers,
                    Bytes::from(body.to_string()),
                    Some(owner),
                    "shared-page-create",
                )
                .await
                .unwrap();
            let status = created.status();
            let bytes = created.into_body().collect().await.unwrap().to_bytes();
            assert!(status.is_success(), "{}", String::from_utf8_lossy(&bytes));
            let draft: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                draft["data"]["preview"]["intent"]["endpoint"],
                reviewed_endpoint
            );
            let id = draft["data"]["id"].as_str().unwrap();
            let path = format!("/api/v4/resources/changes/{id}/confirm");
            let receipt = routes
                .handle(
                    &Method::POST,
                    &path,
                    None,
                    &headers,
                    Bytes::from_static(b"{}"),
                    Some(owner),
                    "shared-page-confirm",
                )
                .await
                .unwrap();
            let status = receipt.status();
            let bytes = receipt.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            let receipt: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(receipt["data"]["state"], "applied", "{receipt}");
        }
    };
    confirm_change(share_operation).await;
    let other_port = PublicPage::parse("https://pages.example:8443/article").unwrap();
    assert!(read(1, other_port).await.unwrap().unwrap().is_none());
    let fetch = read(1, page.clone());
    assert_eq!(
        poll(&unrelated, agent.clone(), json!([])).await["commands"],
        json!([])
    );
    let command = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let poll_result = poll(&attached, agent.clone(), json!([])).await;
            if let Some(command) = poll_result["commands"]
                .as_array()
                .and_then(|items| items.first())
            {
                break command.clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(command["type"], "egress_http");
    assert_eq!(
        command["params"],
        json!({"target":feature,"method":"GET","url":target})
    );
    assert_eq!(command["home_tiers"]["egress"], true);
    poll(&attached, agent.clone(), json!([{"id":command["id"],"error":null,"result":{
        "status":200,"content_type":"text/plain","location":null,"body_b64":"ZnJvbSBub2Rl","truncated":false
    }}])).await;
    let reply = fetch.await.unwrap().unwrap().unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body_b64, "ZnJvbSBub2Rl");

    if scope == PublicWebScope::Site {
        let mut old_agent = agent.clone();
        old_agent["protocol_features"]
            .as_object_mut()
            .unwrap()
            .remove(feature);
        poll(&attached, old_agent, json!([])).await;
        assert!(read(1, page.clone()).await.unwrap().unwrap().is_none());

        manifest_update["manifest"]["inventory"]["generation"] = json!(2);
        manifest_update["manifest"]["network"]["reachability"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "source_node_id":"gpu-01","target":target,"access_kind":"native","protocol":"https",
                "state":"policy_denied","evidence_source":"probe","observed_at":now,
                "ttl_seconds":300,"revision":2,"http_status":403
            }));
        let updated = poll(&attached, manifest_update, json!([])).await;
        assert_eq!(updated["manifest_resync_required"], false, "{updated}");
        assert!(read(1, page.clone()).await.unwrap().unwrap().is_none());
    }

    confirm_change(revoke_operation).await;
    assert!(read(1, page).await.unwrap().unwrap().is_none());
    assert_eq!(
        poll(&attached, agent, json!([])).await["commands"],
        json!([])
    );
}
