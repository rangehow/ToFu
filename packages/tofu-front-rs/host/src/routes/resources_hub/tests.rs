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
    assert_eq!(sanitize_proxy_url(""), "");
    assert_eq!(sanitize_proxy_url("   "), "");
    assert_eq!(
        sanitize_proxy_url("socks5h://alice:secret@proxy.internal:1080"),
        "socks5h://proxy.internal:1080"
    );
}

#[test]
fn sanitize_proxy_url_fails_closed_on_malformed_urls_with_credentials() {
    for bad in [
        "http://user:PASS@[::1:8080",
        "http://user:PASS@proxy.internal:99999/path",
        "user:PASS@proxy.internal:8080",
        "data:text/plain,user:PASS",
        "socks5://user:PASS@",
    ] {
        let out = sanitize_proxy_url(bad);
        assert_eq!(out, "[redacted-url]", "input={bad}");
        assert!(
            !out.contains("user") && !out.contains("PASS"),
            "input={bad}"
        );
    }
}

fn make_item(
    id: &str,
    category: tofu_resource_fabric::hub::HubCategory,
    subtype: &str,
    status: HubHealthStatus,
) -> tofu_resource_fabric::hub::HubResourceItem {
    tofu_resource_fabric::hub::HubResourceItem {
        id: id.into(),
        category,
        subtype: subtype.into(),
        name: id.into(),
        provider: None,
        status,
        summary: String::new(),
        location: None,
        endpoint: None,
        mount_path: None,
        access_mode: None,
        linked_subscription: None,
        metrics: Vec::new(),
        tags: Vec::new(),
        notes: None,
        source: tofu_resource_fabric::hub::HubSourceKind::Fabric,
        managed: false,
        enabled: true,
        has_secret: false,
        credential_id: None,
        credential_name: None,
        version: None,
        last_probe: None,
        action: None,
        supply_tier: None,
        free_quota: None,
        meta: None,
    }
}

#[test]
fn inventory_stats_empty_inventory() {
    let stats =
        stats::compute_inventory_stats(&[], &tofu_resource_fabric::hub::HubHighlights::default());
    assert_eq!(stats.total, 0);
    assert_eq!(stats.by_health.online, 0);
    assert_eq!(stats.by_health.healthy, 0);
    assert_eq!(stats.by_health.attention, 0);
    assert_eq!(stats.by_health.degraded, 0);
    assert_eq!(stats.by_health.offline, 0);
    assert_eq!(stats.by_health.unconfigured, 0);
    assert_eq!(stats.by_category.compute_gpu.total, 0);
    assert_eq!(stats.by_category.hosts_ssh.total, 0);
    assert_eq!(stats.by_category.storage_drives.total, 0);
    assert_eq!(stats.by_category.services_tools.total, 0);
    assert_eq!(stats.by_category.devices_remote.total, 0);
    assert_eq!(stats.highlights.gpu_count, 0);
    assert_eq!(stats.highlights.gpu_vram_total_gib, None);
    assert_eq!(stats.highlights.gpu_vram_free_gib, None);
    assert_eq!(stats.highlights.mounted_drives, 0);
    assert_eq!(stats.highlights.connected_hosts, 0);
    assert_eq!(stats.highlights.running_services, 0);
    assert_eq!(stats.highlights.paired_devices, 0);
    assert!(!stats.highlights.remote_access_active);
}

#[test]
fn inventory_stats_partial_inventory_with_unconfigured_cloud_services() {
    use tofu_resource_fabric::hub::{HubCategory, HubHighlights};

    let items = vec![
        make_item(
            "node:home",
            HubCategory::Nodes,
            "home_host",
            HubHealthStatus::Online,
        ),
        make_item(
            "storage:home-engine",
            HubCategory::Storage,
            "storage_engine",
            HubHealthStatus::Online,
        ),
        make_item(
            "colab:managed",
            HubCategory::Compute,
            "google_colab",
            HubHealthStatus::Unconfigured,
        ),
        make_item(
            "gdrive:managed",
            HubCategory::Storage,
            "google_drive",
            HubHealthStatus::Unconfigured,
        ),
        make_item(
            "network:remote-access",
            HubCategory::Network,
            "remote_access",
            HubHealthStatus::Ready,
        ),
    ];
    let st = stats::compute_inventory_stats(&items, &HubHighlights::default());

    assert_eq!(st.total, 5);
    assert_eq!(st.by_health.online, 3);
    assert_eq!(st.by_health.healthy, 3);
    assert_eq!(st.by_health.attention, 0);
    assert_eq!(st.by_health.offline, 2);
    assert_eq!(st.by_health.unconfigured, 2);
    assert_eq!(
        st.by_health.online + st.by_health.attention + st.by_health.offline,
        st.total
    );

    assert_eq!(st.by_category.hosts_ssh.total, 1);
    assert_eq!(st.by_category.hosts_ssh.online, 1);
    assert_eq!(st.by_category.compute_gpu.total, 1);
    assert_eq!(st.by_category.compute_gpu.offline, 1);
    assert_eq!(st.by_category.storage_drives.total, 2);
    assert_eq!(st.by_category.storage_drives.online, 1);
    assert_eq!(st.by_category.storage_drives.offline, 1);
    assert_eq!(st.by_category.devices_remote.total, 1);
    assert_eq!(st.by_category.devices_remote.online, 1);

    assert_eq!(st.highlights.connected_hosts, 1);
    // Home storage engine and unconfigured Google Drive are not counted as mounted drives.
    assert_eq!(st.highlights.mounted_drives, 0);
    assert!(!st.highlights.remote_access_active);
}

#[test]
fn inventory_stats_degraded_and_offline_inventory() {
    use tofu_resource_fabric::hub::{HubCategory, HubHighlights};

    let mut paused_drive = make_item(
        "custom:baidu-paused",
        HubCategory::Storage,
        "baidu_pan",
        HubHealthStatus::Offline,
    );
    paused_drive.enabled = false;

    let items = vec![
        make_item(
            "node:ssh-lab",
            HubCategory::Nodes,
            "ssh_host",
            HubHealthStatus::Offline,
        ),
        make_item(
            "proxy:edge",
            HubCategory::Network,
            "proxy_pool",
            HubHealthStatus::Degraded,
        ),
        make_item(
            "sub:codex",
            HubCategory::Subscriptions,
            "oauth_subscription",
            HubHealthStatus::Attention,
        ),
        make_item(
            "mcp:github",
            HubCategory::Subscriptions,
            "mcp_server",
            HubHealthStatus::Ready,
        ),
        paused_drive,
    ];
    let st = stats::compute_inventory_stats(&items, &HubHighlights::default());

    assert_eq!(st.total, 5);
    assert_eq!(st.by_health.online, 1);
    assert_eq!(st.by_health.attention, 2);
    assert_eq!(st.by_health.degraded, 1);
    assert_eq!(st.by_health.offline, 2);
    assert_eq!(st.by_health.unconfigured, 0);
    assert_eq!(st.by_category.hosts_ssh.offline, 1);
    assert_eq!(st.by_category.services_tools.total, 3);
    assert_eq!(st.by_category.services_tools.online, 1);
    assert_eq!(st.by_category.services_tools.attention, 2);
    assert_eq!(st.by_category.storage_drives.offline, 1);
    assert_eq!(st.highlights.connected_hosts, 0);
    assert_eq!(st.highlights.mounted_drives, 0);
    assert_eq!(st.highlights.running_services, 1);
}

#[test]
fn inventory_stats_rich_multi_gpu_and_drives_inventory() {
    use serde_json::json;
    use tofu_resource_fabric::hub::{HubCategory, HubHighlights, HubSnapshot, HUB_CONTRACT};

    let mut gpu_home = make_item(
        "gpu:home:0",
        HubCategory::Compute,
        "gpu_accelerator",
        HubHealthStatus::Online,
    );
    gpu_home.meta = Some(json!({
        "gpu_count": 2,
        "vram_gib_per_device": 24.0,
        "vram_total_gib": 48.0,
        "vram_free_gib": 36.5,
    }));
    let mut gpu_ssh = make_item(
        "gpu:lab:0",
        HubCategory::Compute,
        "gpu_accelerator",
        HubHealthStatus::Online,
    );
    gpu_ssh.meta = Some(json!({
        "gpu_count": 1,
        "vram_gib_per_device": 80.0,
        "vram_free_gib": 64.0,
    }));

    let items = vec![
        make_item(
            "node:home",
            HubCategory::Nodes,
            "home_host",
            HubHealthStatus::Online,
        ),
        make_item(
            "node:lab",
            HubCategory::Nodes,
            "ssh_host",
            HubHealthStatus::Online,
        ),
        make_item(
            "node:macbook",
            HubCategory::Nodes,
            "paired_node",
            HubHealthStatus::Online,
        ),
        make_item(
            "browser:chrome-1",
            HubCategory::Nodes,
            "browser_extension",
            HubHealthStatus::Online,
        ),
        gpu_home,
        gpu_ssh,
        make_item(
            "storage:home-engine",
            HubCategory::Storage,
            "storage_engine",
            HubHealthStatus::Online,
        ),
        make_item(
            "custom:baidu",
            HubCategory::Storage,
            "baidu_pan",
            HubHealthStatus::Online,
        ),
        make_item(
            "custom:quark",
            HubCategory::Storage,
            "quark_pan",
            HubHealthStatus::Ready,
        ),
        make_item(
            "gdrive:managed",
            HubCategory::Storage,
            "google_drive",
            HubHealthStatus::Online,
        ),
        make_item(
            "knowledge:tofu-library",
            HubCategory::Knowledge,
            "knowledge_base",
            HubHealthStatus::Online,
        ),
        make_item(
            "mcp:filesystem",
            HubCategory::Subscriptions,
            "mcp_server",
            HubHealthStatus::Ready,
        ),
        make_item(
            "provider:openai",
            HubCategory::Subscriptions,
            "model_provider",
            HubHealthStatus::Online,
        ),
        make_item(
            "channel:wechat",
            HubCategory::Network,
            "channel_wechat",
            HubHealthStatus::Online,
        ),
        make_item(
            "network:remote-access",
            HubCategory::Network,
            "remote_access",
            HubHealthStatus::Online,
        ),
    ];

    let base_highlights = HubHighlights {
        gpu_count: 3,
        free_models: 7,
        remote_access_active: true,
        ..Default::default()
    };

    let summary = tofu_resource_fabric::hub::summarize_hub(&items, base_highlights);
    let st = stats::compute_inventory_stats(&items, &summary.highlights);

    assert_eq!(st.total, 15);
    assert_eq!(st.by_health.online, 15);
    assert_eq!(st.by_health.healthy, 15);
    assert_eq!(st.by_health.attention, 0);
    assert_eq!(st.by_health.offline, 0);

    let bucket_sum = st.by_category.compute_gpu.total
        + st.by_category.hosts_ssh.total
        + st.by_category.storage_drives.total
        + st.by_category.services_tools.total
        + st.by_category.devices_remote.total;
    assert_eq!(bucket_sum, st.total);
    assert_eq!(st.by_category.compute_gpu.total, 2);
    assert_eq!(st.by_category.hosts_ssh.total, 2);
    assert_eq!(st.by_category.storage_drives.total, 5);
    assert_eq!(st.by_category.services_tools.total, 3);
    assert_eq!(st.by_category.devices_remote.total, 3);

    assert_eq!(st.highlights.gpu_count, 3);
    assert_eq!(st.highlights.gpu_vram_total_gib, Some(128.0));
    assert_eq!(st.highlights.gpu_vram_free_gib, Some(100.5));
    assert_eq!(st.highlights.mounted_drives, 3);
    assert_eq!(st.highlights.connected_hosts, 2);
    assert_eq!(st.highlights.running_services, 3);
    assert_eq!(st.highlights.paired_devices, 2);
    assert!(st.highlights.remote_access_active);
    assert_eq!(st.highlights.free_models, 7);
    assert_eq!(st.highlights.knowledge_sources, 1);

    // Verify JSON serialization preserves legacy `summary` fields and attaches `stats` + `summary.by_health`.
    let snap = HubSnapshot {
        schema: HUB_CONTRACT.into(),
        generated_at_ms: 1_700_000_000_000,
        rev: 9,
        can_manage: true,
        summary,
        sources: std::collections::BTreeMap::new(),
        items,
        presets: Vec::new(),
        credentials: Vec::new(),
        supply_waterfall: Vec::new(),
        opportunities: Vec::new(),
        resilience: Vec::new(),
        charter: None,
    };
    let serialized = stats::serialize_snapshot_with_stats(snap, &st);
    assert_eq!(serialized["summary"]["total"], 15);
    assert_eq!(serialized["summary"]["online"], 15);
    assert_eq!(serialized["summary"]["offline"], 0);
    assert_eq!(serialized["summary"]["by_health"]["healthy"], 15);
    assert_eq!(serialized["stats"]["total"], 15);
    assert_eq!(serialized["stats"]["highlights"]["gpu_count"], 3);
    assert_eq!(
        serialized["stats"]["highlights"]["gpu_vram_total_gib"],
        128.0
    );
    assert_eq!(serialized["stats"]["highlights"]["mounted_drives"], 3);
    assert_eq!(
        serialized["stats"]["by_category"]["compute_gpu"]["total"],
        2
    );
    assert_eq!(serialized["stats"]["by_category"]["hosts_ssh"]["total"], 2);
    assert_eq!(
        serialized["stats"]["by_category"]["storage_drives"]["total"],
        5
    );
    assert_eq!(
        serialized["stats"]["by_category"]["services_tools"]["total"],
        3
    );
    assert_eq!(
        serialized["stats"]["by_category"]["devices_remote"]["total"],
        3
    );
}
