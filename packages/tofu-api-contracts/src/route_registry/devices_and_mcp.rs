//! Desktop/mobile devices, MCP servers, resource fabric, browser, and skills routes.

use super::{route, v4, Access::Public, Access::Require, Owner, RouteRegistration};

const BROWSER_EXTENSION_PACKAGE: Owner = owner!("routes/browser/extension_package");
const BROWSER_WITH_EXTENSION_PACKAGE: Owner =
    owner!("routes/browser", "routes/browser/extension_package");
const BROWSER_WS: Owner = owner!("routes/browser/ws");
const DEVICES_WS: Owner = owner!("routes/devices/ws");
const DEVICES_WITH_DESKTOP_WORKSPACE: Owner =
    owner!("routes/devices/mod", "routes/desktop_workspace");
const DEVICES_FABRIC_PUBLIC_PAGE: Owner = owner!("routes/devices/fabric/public_page");
const DEVICES_FABRIC_TCP: Owner = owner!("routes/devices/fabric/tcp");
const DESKTOP_WORKSPACE: Owner = owner!("routes/desktop_workspace");
const BROWSER_WITH_WS: Owner = owner!("routes/browser", "routes/browser/ws");
const DEVICES: Owner = owner!("routes/devices/mod");
const DEVICES_FABRIC: Owner = owner!("routes/devices/fabric");
const MCP: Owner = owner!("routes/mcp", "routes/mcp_media_ext");
const MOBILE: Owner = owner!("routes/mobile");
const CLIENT_SUPPORT: Owner = owner!("routes/client_support");
const DEVICES_FABRIC_CHANGES_API: Owner = owner!("routes/devices/fabric/changes_api");
const COLAB: Owner = owner!("routes/colab");
const GDRIVE: Owner = owner!("routes/gdrive");
const RESOURCES_HUB: Owner = owner!("routes/resources_hub/mod");
const PUBLIC_PAGES: Owner = owner!("routes/public_pages");
const REMOTE_ACCESS: Owner = owner!("routes/remote_access");
const SKILLS: Owner = owner!("routes/skills");
const MCP_SERVER: Owner = owner!("routes/mcp_server");

pub(super) const ROUTES: &[RouteRegistration] = &[
    route("GET", "/api/browser/download", Require(&["chat"]))
        .operation("browser_browser_download_get")
        .describe(&["legacy"], "Download the paired browser extension")
        .raw_success()
        .handler(BROWSER_EXTENSION_PACKAGE, "browser_download"),
    route("DELETE", "/api/browser/file-transfers/<transfer_id>", Require(&["agents:bridge"]))
        .operation("browser_browser_file_transfer_abort_delete")
        .openapi_path("/api/browser/file-transfers/{transfer_id}")
        .describe(&["legacy"], "browser.browser_file_transfer_abort")
        .undocumented()
        .bridge()
        .handler(BROWSER_WITH_EXTENSION_PACKAGE, "browser_file_transfer_abort"),
    route("PUT", "/api/browser/file-transfers/<transfer_id>/chunks/<int:sequence>", Require(&["agents:bridge"]))
        .operation("browser_browser_file_transfer_chunk_put")
        .openapi_path("/api/browser/file-transfers/{transfer_id}/chunks/{sequence}")
        .describe(&["legacy"], "browser.browser_file_transfer_chunk")
        .undocumented()
        .bridge()
        .handler(BROWSER_WITH_EXTENSION_PACKAGE, "browser_file_transfer_chunk"),
    route("POST", "/api/browser/file-transfers/<transfer_id>/complete", Require(&["agents:bridge"]))
        .operation("browser_browser_file_transfer_complete_post")
        .openapi_path("/api/browser/file-transfers/{transfer_id}/complete")
        .describe(&["legacy"], "browser.browser_file_transfer_complete")
        .undocumented()
        .bridge()
        .handler(BROWSER_WITH_EXTENSION_PACKAGE, "browser_file_transfer_complete"),
    route("POST", "/api/browser/file-transfers/<transfer_id>/start", Require(&["agents:bridge"]))
        .operation("browser_browser_file_transfer_start_post")
        .openapi_path("/api/browser/file-transfers/{transfer_id}/start")
        .describe(&["legacy"], "browser.browser_file_transfer_start")
        .undocumented()
        .bridge()
        .handler(BROWSER_WITH_EXTENSION_PACKAGE, "browser_file_transfer_start"),
    route("POST", "/api/browser/poll", Require(&["agents:bridge"]))
        .operation("browser_browser_poll_post")
        .describe(&["legacy"], "browser.browser_poll")
        .undocumented()
        .bridge()
        .handler(BROWSER_WITH_EXTENSION_PACKAGE, "browser_poll"),
    route("GET", "/api/browser/ws", Require(&["agents:bridge"]))
        .operation("browser_ws_get")
        .describe(&["browser"], "Browser extension bridge WebSocket")
        .websocket()
        .bridge()
        .handler(BROWSER_WS, "handle_upgrade"),
    v4("POST", "/api/desktop/pair", Public)
        .operation("api_v1_desktop_v4_desktop_pair_15_post")
        .describe(&["capabilities"], "Exchange a pairing code for a bridge token")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_pair"),
    route("POST", "/api/desktop/poll", Require(&["agents:bridge"]))
        .operation("desktop_desktop_poll_post")
        .describe(&["legacy"], "desktop.desktop_poll")
        .undocumented()
        .bridge()
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_poll"),
    route("GET", "/api/desktop/ws", Require(&["agents:bridge"]))
        .operation("desktop_ws_get")
        .describe(&["devices"], "Paired desktop node bridge WebSocket")
        .websocket()
        .bridge()
        .handler(DEVICES_WS, "handle_upgrade"),
    route("POST", "/api/desktop/public-page", Require(&["agents:bridge"]))
        .operation("desktop_borrow_public_page")
        .describe(&[], "Read a web resource through an approved paired node")
        .scope(None)
        .raw_success()
        .bridge()
        .handler(DEVICES_FABRIC_PUBLIC_PAGE, "peer_public_page"),
    route("POST", "/api/desktop/tcp-forward", Require(&["agents:bridge"]))
        .operation("desktop_open_tcp_forward")
        .describe(&[], "Open an approved paired TCP service")
        .scope(None)
        .raw_success()
        .bridge()
        .handler(DEVICES_FABRIC_TCP, "open"),
    route("GET", "/api/desktop/workspace-stream/<transfer_id>", Require(&["agents:bridge"]))
        .operation("desktop_receive_workspace_stream")
        .openapi_path("/api/desktop/workspace-stream/{transfer_id}")
        .describe(&[], "Stream an approved workspace to the paired node")
        .scope(None)
        .bridge()
        .handler(DESKTOP_WORKSPACE, "stream"),
    route("PUT", "/api/desktop/workspace-stream/<transfer_id>", Require(&["agents:bridge"]))
        .operation("desktop_send_workspace_stream")
        .openapi_path("/api/desktop/workspace-stream/{transfer_id}")
        .describe(&[], "Receive an approved workspace from the paired node")
        .scope(None)
        .bridge()
        .handler(DESKTOP_WORKSPACE, "stream"),
    v4("GET", "/api/v4/browser/access", Require(&["admin"]))
        .operation("api_v1_browser_v4_browser_access_get_3_get")
        .describe(&["browser"], "Get browser domain access policy")
        .handler(BROWSER_WITH_WS, "browser_access_get"),
    v4("PUT", "/api/v4/browser/access", Require(&["admin"]))
        .operation("api_v1_browser_v4_browser_access_put_4_put")
        .describe(&["browser"], "Update browser domain access policy")
        .handler(BROWSER_WITH_WS, "browser_access_put"),
    v4("GET", "/api/v4/browser/adapters", Require(&["agents:browser"]))
        .operation("api_v1_browser_v4_browser_adapters_5_get")
        .describe(&["browser"], "List browser site adapters and health")
        .handler(BROWSER_WITH_WS, "browser_adapters"),
    v4("GET", "/api/v4/browser/clients", Require(&["agents:browser"]))
        .operation("api_v1_browser_v4_browser_clients_1_get")
        .describe(&["capabilities"], "List connected browser extension clients")
        .handler(BROWSER_WITH_WS, "browser_clients"),
    v4("GET", "/api/v4/browser/credit-hub-quota", Require(&["agents:browser"]))
        .operation("api_v1_browser_v4_browser_credit_hub_quota_2_get")
        .describe(&["capabilities"], "Latest CatPaw Credit-Hub quota snapshot")
        .handler(BROWSER_WITH_WS, "browser_credit_hub_quota"),
    v4("POST", "/api/v4/browser/open-extensions", Require(&["admin"]))
        .operation("api_v1_browser_v4_browser_open_extensions_7_post")
        .describe(&["capabilities"], "Open the local Chromium-family browser at its extensions page")
        .handler(BROWSER_WITH_WS, "browser_open_extensions"),
    v4("GET", "/api/v4/browser/status", Require(&["agents:browser"]))
        .operation("api_v1_browser_v4_browser_status_0_get")
        .describe(&["capabilities"], "Browser-extension connection status")
        .handler(BROWSER_WITH_WS, "browser_status"),
    v4("GET", "/api/v4/browser/test", Require(&["agents:browser"]))
        .operation("api_v1_browser_v4_browser_test_6_get")
        .describe(&["capabilities"], "Browser bridge round-trip probe")
        .handler(BROWSER_WITH_WS, "browser_test"),
    v4("GET", "/api/v4/desktop/build", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_build_6_get")
        .describe(&["capabilities"], "Inspect (GET) or kick (POST) an on-server desktop build")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_build"),
    v4("POST", "/api/v4/desktop/build", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_build_6_post")
        .describe(&["capabilities"], "Inspect (GET) or kick (POST) an on-server desktop build")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_build"),
    v4("GET", "/api/v4/desktop/client-diag", Require(&["capabilities"]))
        .operation("api_v1_desktop_v4_desktop_client_diag_list_9_get")
        .describe(&["capabilities"], "List recent pasted agent-diagnostics bundles")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_client_diag_list"),
    v4("POST", "/api/v4/desktop/client-diag", Require(&["capabilities"]))
        .operation("api_v1_desktop_v4_desktop_client_diag_submit_8_post")
        .describe(&["capabilities"], "Store a pasted agent-diagnostics bundle")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_client_diag_submit"),
    v4("GET", "/api/v4/desktop/device-waits", Require(&["conversations"]))
        .operation("api_v1_desktop_v4_desktop_device_waits_12_get")
        .describe(&["capabilities"], "Conversations waiting for one of the caller's devices to reconnect")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_device_waits"),
    v4("POST", "/api/v4/desktop/device-waits/<wait_id>/cancel", Require(&["conversations"]))
        .operation("api_v1_desktop_v4_desktop_device_wait_cancel_13_post")
        .openapi_path("/api/v4/desktop/device-waits/{wait_id}/cancel")
        .describe(&["capabilities"], "Cancel one of the caller's device waits")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_device_wait_cancel"),
    v4("GET", "/api/v4/desktop/devices", Require(&["capabilities"]))
        .operation("api_v1_desktop_v4_desktop_devices_11_get")
        .describe(&["capabilities"], "Devices page: the caller's agents + their bridge tokens")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_devices"),
    v4("GET", "/api/v4/desktop/download/<path:filename>", Require(&["capabilities"]))
        .operation("api_v1_desktop_v4_desktop_download_7_get")
        .openapi_path("/api/v4/desktop/download/{filename}")
        .describe(&["capabilities"], "Download a server-hosted desktop installer")
        .raw_success()
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_download"),
    v4("GET", "/api/v4/desktop/nodes", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_nodes_1_get")
        .describe(&["capabilities"], "List the caller's nodes (this machine and other machines)")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_nodes"),
    v4("DELETE", "/api/v4/desktop/nodes/<node_id>", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_node_remove_5_delete")
        .openapi_path("/api/v4/desktop/nodes/{node_id}")
        .describe(&["capabilities"], "Remove one of the caller's nodes")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_node_remove"),
    v4("PATCH", "/api/v4/desktop/nodes/<node_id>", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_node_rename_4_patch")
        .openapi_path("/api/v4/desktop/nodes/{node_id}")
        .describe(&["capabilities"], "Rename one of the caller's nodes")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_node_rename"),
    v4("POST", "/api/v4/desktop/nodes/<node_id>/confirm", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_node_confirm_2_post")
        .openapi_path("/api/v4/desktop/nodes/{node_id}/confirm")
        .describe(&["capabilities"], "Confirm a node that redeemed a pairing")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_node_confirm"),
    v4("POST", "/api/v4/desktop/nodes/<node_id>/reject", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_node_reject_3_post")
        .openapi_path("/api/v4/desktop/nodes/{node_id}/reject")
        .describe(&["capabilities"], "Reject a node that redeemed a pairing")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_node_reject"),
    v4("POST", "/api/v4/desktop/pair-code", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_pair_code_mint_14_post")
        .describe(&["capabilities"], "Mint a one-time pairing link (and its 6-digit code)")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_pair_code_mint"),
    v4("GET", "/api/v4/desktop/status", Require(&["capabilities"]))
        .operation("api_v1_desktop_v4_desktop_status_0_get")
        .describe(&["capabilities"], "Node presence and setup status for the Local Control panel")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_status"),
    v4("GET", "/api/v4/desktop/streams/<cmd_id>", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_stream_10_get")
        .openapi_path("/api/v4/desktop/streams/{cmd_id}")
        .describe(&["v4"], "api_v1_desktop_v4.desktop_stream_10")
        .undocumented()
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_stream"),
    v4("POST", "/api/v4/desktop/token", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_token_mint_16_post")
        .describe(&["capabilities"], "Mint a per-user bridge token (scope agents:bridge)")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_token_mint"),
    v4("DELETE", "/api/v4/desktop/token/<key_id>", Require(&["admin"]))
        .operation("api_v1_desktop_v4_desktop_token_revoke_17_delete")
        .openapi_path("/api/v4/desktop/token/{key_id}")
        .describe(&["capabilities"], "Revoke one of the caller's OWN bridge tokens")
        .handler(DEVICES_WITH_DESKTOP_WORKSPACE, "desktop_token_revoke"),
    v4("PUT", "/api/v4/devices/<node_id>/ceiling", Require(&["admin"]))
        .operation("api_v1_devices_v4_device_ceiling_1_put")
        .openapi_path("/api/v4/devices/{node_id}/ceiling")
        .describe(&["capabilities"], "Set the Home permission ceiling of one of the caller's devices")
        .handler(DEVICES, "device_ceiling"),
    v4("GET", "/api/v4/devices/defaults", Require(&["admin"]))
        .operation("api_v1_devices_v4_device_defaults_2_get")
        .describe(&["capabilities"], "The caller's default device per kind")
        .handler(DEVICES, "device_defaults"),
    v4("PUT", "/api/v4/devices/defaults", Require(&["admin"]))
        .operation("api_v1_devices_v4_update_device_defaults_3_put")
        .describe(&["capabilities"], "Mark or clear the caller's default device per kind")
        .handler(DEVICES, "update_device_defaults"),
    v4("GET", "/api/v4/devices/fabric", Require(&["capabilities"]))
        .operation("api_v1_devices_v4_device_fabric_4_get")
        .describe(&["capabilities"], "The caller's Resource Fabric 2.0 projection (nodes, manifests, reachability, workspaces, services, graph)")
        .handler(DEVICES_FABRIC, "get"),
    v4("PUT", "/api/v4/devices/fabric/config", Require(&["admin"]))
        .operation("api_v1_devices_v4_update_device_fabric_config_5_put")
        .describe(&["capabilities"], "Update the caller's Resource Fabric registrations (SSH hosts, distributed workspaces, grants, services, network exports)")
        .handler(DEVICES_FABRIC, "put"),
    v4("POST", "/api/v4/devices/fabric/ssh-hosts/<node_id>/discover", Require(&["admin"]))
        .operation("api_v1_devices_v4_discover_ssh_host_6_post")
        .openapi_path("/api/v4/devices/fabric/ssh-hosts/{node_id}/discover")
        .describe(&["capabilities"], "Run basic read-only discovery on an owner-registered SSH host without installing ToFu")
        .handler(DEVICES_FABRIC, "discover_ssh_host"),
    v4("GET", "/api/v4/devices/permissions", Require(&["capabilities"]))
        .operation("api_v1_devices_v4_device_permissions_0_get")
        .describe(&["capabilities"], "The Home ceiling, device switch and effective permissions of the caller's devices")
        .handler(DEVICES, "device_permissions"),
    v4("GET", "/api/v4/mcp/catalog", Require(&["admin"]))
        .operation("api_v1_mcp_v4_get_catalog_v1_7_get")
        .describe(&["mcp"], "Curated MCP server catalog")
        .handler(MCP, "get_catalog_v1"),
    v4("POST", "/api/v4/mcp/catalog/install", Require(&["admin"]))
        .operation("api_v1_mcp_v4_install_from_catalog_v1_8_post")
        .describe(&["mcp"], "One-click install + connect")
        .handler(MCP, "install_from_catalog_v1"),
    v4("GET", "/api/v4/mcp/catalog/install/status", Require(&["admin"]))
        .operation("api_v1_mcp_v4_install_status_v1_9_get")
        .describe(&["mcp"], "Poll an async catalog install")
        .handler(MCP, "install_status_v1"),
    v4("POST", "/api/v4/mcp/catalog/uninstall", Require(&["admin"]))
        .operation("api_v1_mcp_v4_uninstall_from_catalog_v1_10_post")
        .describe(&["mcp"], "Uninstall (soft by default)")
        .handler(MCP, "uninstall_from_catalog_v1"),
    v4("POST", "/api/v4/mcp/connect", Require(&["admin"]))
        .operation("api_v1_mcp_v4_connect_servers_v1_3_post")
        .describe(&["mcp"], "Connect MCP server(s)")
        .handler(MCP, "connect_servers_v1"),
    v4("POST", "/api/v4/mcp/disconnect", Require(&["admin"]))
        .operation("api_v1_mcp_v4_disconnect_servers_v1_4_post")
        .describe(&["mcp"], "Disconnect MCP server(s)")
        .handler(MCP, "disconnect_servers_v1"),
    v4("GET", "/api/v4/mcp/servers", Require(&["admin"]))
        .operation("api_v1_mcp_v4_list_servers_v1_0_get")
        .describe(&["mcp"], "List configured MCP servers")
        .handler(MCP, "list_servers_v1"),
    v4("POST", "/api/v4/mcp/servers", Require(&["admin"]))
        .operation("api_v1_mcp_v4_upsert_server_v1_1_post")
        .describe(&["mcp"], "Add or update a server config")
        .handler(MCP, "upsert_server_v1"),
    v4("DELETE", "/api/v4/mcp/servers/<name>", Require(&["admin"]))
        .operation("api_v1_mcp_v4_delete_server_v1_2_delete")
        .openapi_path("/api/v4/mcp/servers/{name}")
        .describe(&["mcp"], "Remove a server config (disconnects first)")
        .handler(MCP, "delete_server_v1"),
    v4("PUT", "/api/v4/mcp/servers/<name>/tools", Require(&["admin"]))
        .operation("api_v1_mcp_v4_set_server_tools_v1_6_put")
        .openapi_path("/api/v4/mcp/servers/{name}/tools")
        .describe(&["mcp"], "Set per-tool enable/disable on a server")
        .handler(MCP, "set_server_tools_v1"),
    v4("GET", "/api/v4/mcp/tools", Require(&["admin"]))
        .operation("api_v1_mcp_v4_list_tools_v1_5_get")
        .describe(&["mcp"], "List discovered MCP tools")
        .handler(MCP, "list_tools_v1"),
    v4("GET", "/api/v4/mcp/updates", Require(&["admin"]))
        .operation("api_v1_mcp_v4_check_updates_v1_11_get")
        .describe(&["mcp"], "Check installed servers for upstream updates")
        .handler(MCP, "check_updates_v1"),
    v4("POST", "/api/v4/mcp/updates/apply", Require(&["admin"]))
        .operation("api_v1_mcp_v4_apply_update_v1_12_post")
        .describe(&["mcp"], "Pin a server to the latest upstream release and reconnect")
        .handler(MCP, "apply_update_v1"),
    v4("GET", "/api/v4/mobile/android", Require(&["admin"]))
        .operation("api_v1_mobile_v4_mobile_android_page_v1_2_get")
        .describe(&["mobile"], "Scan-to-install page for the local Android APK")
        .raw_success()
        .handler(MOBILE, "mobile_android_page_v1"),
    v4("GET", "/api/v4/mobile/android/apk", Require(&["mobile:apk"]))
        .operation("api_v1_mobile_v4_mobile_android_apk_v1_0_get")
        .describe(&["mobile"], "Download the locally built Android APK")
        .raw_success()
        .handler(MOBILE, "mobile_android_apk_v1"),
    v4("GET", "/api/v4/mobile/android/link", Require(&["admin"]))
        .operation("api_v1_mobile_v4_mobile_android_link_v1_1_get")
        .describe(&["mobile"], "Absolute download URL + QR for the local Android APK")
        .handler(MOBILE, "mobile_android_link_v1"),
    v4("GET", "/api/v4/mobile/client-report", Require(&["admin"]))
        .operation("api_v1_client_support_v4_mobile_client_report_list_v1_1_get")
        .describe(&["mobile"], "List recent native client support reports")
        .handler(CLIENT_SUPPORT, "mobile_client_report_list_v1"),
    v4("POST", "/api/v4/mobile/client-report", Require(&["admin"]))
        .operation("api_v1_client_support_v4_mobile_client_report_post_v1_0_post")
        .describe(&["mobile"], "Ingest a native client support report")
        .handler(CLIENT_SUPPORT, "mobile_client_report_post_v1"),
    v4("GET", "/api/v4/mobile/connect", Require(&["admin"]))
        .operation("api_v1_mobile_v4_mobile_connect_page_v1_4_get")
        .describe(&["mobile"], "Scan-to-connect page for this Tofu server")
        .raw_success()
        .handler(MOBILE, "mobile_connect_page_v1"),
    v4("GET", "/api/v4/mobile/connect/link", Require(&["admin"]))
        .operation("api_v1_mobile_v4_mobile_connect_link_v1_3_get")
        .describe(&["mobile"], "Build a Tofu connect deep link and QR for a server address")
        .handler(MOBILE, "mobile_connect_link_v1"),
    v4("GET", "/api/v4/resources", Require(&["capabilities"]))
        .operation("resources_list")
        .describe(&["capabilities"], "The caller's Resource Fabric 2.0 projection (nodes, manifests, reachability, workspaces, services, graph)")
        .handler(DEVICES_FABRIC, "get"),
    v4("POST", "/api/v4/resources/changes", Require(&["capabilities"]))
        .operation("resources_create_change")
        .describe(&["capabilities"], "Prepare an owner-scoped resource registration")
        .handler(DEVICES_FABRIC_CHANGES_API, "create"),
    v4("GET", "/api/v4/resources/changes/<change_id>", Require(&["capabilities"]))
        .operation("resources_read_change")
        .openapi_path("/api/v4/resources/changes/{change_id}")
        .describe(&["capabilities"], "Review a resource change and its settlement status")
        .handler(DEVICES_FABRIC_CHANGES_API, "view"),
    v4("POST", "/api/v4/resources/changes/<change_id>/confirm", Require(&["admin"]))
        .operation("resources_confirm_change")
        .openapi_path("/api/v4/resources/changes/{change_id}/confirm")
        .describe(&["capabilities"], "Confirm or reconcile a resource change")
        .handler(DEVICES_FABRIC_CHANGES_API, "confirm"),
    v4("POST", "/api/v4/resources/changes/<change_id>/prepare", Require(&["admin"]))
        .operation("resources_prepare_change")
        .openapi_path("/api/v4/resources/changes/{change_id}/prepare")
        .describe(&["capabilities"], "Find reusable Colab compute or prepare a creation offer")
        .handler(DEVICES_FABRIC_CHANGES_API, "prepare"),
    v4("DELETE", "/api/v4/resources/colab", Require(&["admin"]))
        .operation("resources_colab_disconnect")
        .describe(&["capabilities"], "Remove the owner’s Colab authorization from Tofu")
        .handler(COLAB, "serve"),
    v4("GET", "/api/v4/resources/colab", Require(&["admin"]))
        .operation("resources_colab_list")
        .describe(&["capabilities"], "List the owner’s Colab runtimes and available specifications")
        .handler(COLAB, "serve"),
    v4("POST", "/api/v4/resources/colab/allocate", Require(&["admin"]))
        .operation("resources_colab_allocate")
        .describe(&["capabilities"], "Directly allocate or reuse a Google Colab runtime in one step")
        .handler(COLAB, "serve"),
    v4("POST", "/api/v4/resources/colab/release", Require(&["admin"]))
        .operation("resources_colab_release")
        .describe(&["capabilities"], "Release a Google Colab runtime assignment")
        .handler(COLAB, "serve"),
    v4("POST", "/api/v4/resources/colab/allocations", Require(&["admin"]))
        .operation("resources_colab_cancel_wait")
        .describe(&["capabilities"], "Cancel a background Colab capacity wait")
        .handler(COLAB, "serve"),
    v4("GET", "/api/v4/resources/colab/config", Require(&["admin"]))
        .operation("resources_colab_config")
        .describe(&["capabilities"], "Read Colab OAuth configuration and authorization status")
        .handler(COLAB, "serve"),
    v4("PUT", "/api/v4/resources/colab/config", Require(&["admin"]))
        .operation("resources_colab_configure")
        .describe(&["capabilities"], "Configure Google Colab OAuth client directly from the UI")
        .handler(COLAB, "serve"),
    v4("POST", "/api/v4/resources/colab/oauth/authorize", Require(&["admin"]))
        .operation("resources_colab_authorize")
        .describe(&["capabilities"], "Begin Google authorization for Colab")
        .handler(COLAB, "serve"),
    v4("GET", "/api/v4/resources/colab/oauth/callback", Require(&["admin"]))
        .operation("resources_colab_authorize_callback")
        .describe(&["capabilities"], "Return from Google authorization for Colab")
        .handler(COLAB, "serve"),
    v4("DELETE", "/api/v4/resources/gdrive", Require(&["admin"]))
        .operation("resources_gdrive_disconnect")
        .describe(&["capabilities"], "Remove the owner's Google Drive authorization from Tofu")
        .handler(GDRIVE, "serve"),
    v4("GET", "/api/v4/resources/gdrive", Require(&["admin"]))
        .operation("resources_gdrive_status")
        .describe(&["capabilities"], "Inspect Google Drive OAuth status and storage quota")
        .handler(GDRIVE, "serve"),
    v4("PUT", "/api/v4/resources/gdrive/config", Require(&["admin"]))
        .operation("resources_gdrive_configure")
        .describe(&["capabilities"], "Configure Google Drive OAuth client directly from the UI")
        .handler(GDRIVE, "serve"),
    v4("GET", "/api/v4/resources/gdrive/files", Require(&["admin"]))
        .operation("resources_gdrive_files_list")
        .describe(&["capabilities"], "List or search files in connected Google Drive")
        .handler(GDRIVE, "serve"),
    v4("POST", "/api/v4/resources/gdrive/files/read", Require(&["admin"]))
        .operation("resources_gdrive_file_read")
        .describe(&["capabilities"], "Preview or export a file from connected Google Drive")
        .handler(GDRIVE, "serve"),
    v4("POST", "/api/v4/resources/gdrive/oauth/authorize", Require(&["admin"]))
        .operation("resources_gdrive_authorize")
        .describe(&["capabilities"], "Begin Google authorization for Google Drive")
        .handler(GDRIVE, "serve"),
    v4("GET", "/api/v4/resources/gdrive/oauth/callback", Require(&["admin"]))
        .operation("resources_gdrive_authorize_callback")
        .describe(&["capabilities"], "Return from Google authorization for Google Drive")
        .handler(GDRIVE, "serve"),
    v4("GET", "/api/v4/resources/hub", Require(&["capabilities"]))
        .operation("resources_hub_snapshot")
        .describe(&["capabilities"], "Unified Resource Hub snapshot aggregating nodes, compute/Colab, network, cloud drives, workspaces, subscriptions, connectors and shared resource credentials")
        .handler(RESOURCES_HUB, "handle"),
    v4("GET", "/api/v4/resources/credentials", Require(&["capabilities"]))
        .operation("resources_credentials_list")
        .describe(&["capabilities"], "List owner-scoped shared resource credentials (redacted summaries and linked resources, never plaintext secrets)")
        .handler(RESOURCES_HUB, "handle"),
    v4("POST", "/api/v4/resources/credentials", Require(&["admin"]))
        .operation("resources_credentials_create")
        .describe(&["capabilities"], "Create a reusable Fernet-sealed shared resource credential for Resource Center resources")
        .handler(RESOURCES_HUB, "handle"),
    v4("PATCH", "/api/v4/resources/credentials/<credential_id>", Require(&["admin"]))
        .operation("resources_credentials_patch")
        .openapi_path("/api/v4/resources/credentials/{credential_id}")
        .describe(&["capabilities"], "Rename, annotate, or rotate the secret of a shared resource credential once for all linked resources")
        .handler(RESOURCES_HUB, "handle"),
    v4("DELETE", "/api/v4/resources/credentials/<credential_id>", Require(&["admin"]))
        .operation("resources_credentials_delete")
        .openapi_path("/api/v4/resources/credentials/{credential_id}")
        .describe(&["capabilities"], "Delete a shared resource credential (refuses when still referenced unless force=true)")
        .handler(RESOURCES_HUB, "handle"),
    v4("GET", "/api/v4/resources/hub/items", Require(&["capabilities"]))
        .operation("resources_hub_items_list")
        .describe(&["capabilities"], "List owner-registered custom resources (cloud drives, cloud compute, custom network endpoints)")
        .handler(RESOURCES_HUB, "handle"),
    v4("POST", "/api/v4/resources/hub/items", Require(&["admin"]))
        .operation("resources_hub_items_create")
        .describe(&["capabilities"], "Register a custom cloud drive, compute endpoint, or network resource")
        .handler(RESOURCES_HUB, "handle"),
    v4("DELETE", "/api/v4/resources/hub/items/<item_id>", Require(&["admin"]))
        .operation("resources_hub_items_delete")
        .openapi_path("/api/v4/resources/hub/items/{item_id}")
        .describe(&["capabilities"], "Delete a custom resource item")
        .handler(RESOURCES_HUB, "handle"),
    v4("GET", "/api/v4/resources/hub/items/<item_id>", Require(&["capabilities"]))
        .operation("resources_hub_items_get")
        .openapi_path("/api/v4/resources/hub/items/{item_id}")
        .describe(&["capabilities"], "Read one custom resource item")
        .handler(RESOURCES_HUB, "handle"),
    v4("PATCH", "/api/v4/resources/hub/items/<item_id>", Require(&["admin"]))
        .operation("resources_hub_items_patch")
        .openapi_path("/api/v4/resources/hub/items/{item_id}")
        .describe(&["capabilities"], "Update a custom resource item")
        .handler(RESOURCES_HUB, "handle"),
    v4("GET", "/api/v4/resources/hub/discover", Require(&["capabilities"]))
        .operation("resources_hub_discover")
        .describe(&["capabilities"], "Discover locally available runtimes, inference servers, AList/rclone remotes, and cloud-drive sync folders")
        .handler(RESOURCES_HUB, "handle"),
    v4("POST", "/api/v4/resources/hub/probe-all", Require(&["admin"]))
        .operation("resources_hub_probe_all")
        .describe(&["capabilities"], "Concurrently probe connectivity, account health, and storage quotas across all enabled custom resources")
        .handler(RESOURCES_HUB, "handle"),
    v4("POST", "/api/v4/resources/hub/items/<item_id>/probe", Require(&["admin"]))
        .operation("resources_hub_items_probe")
        .openapi_path("/api/v4/resources/hub/items/{item_id}/probe")
        .describe(&["capabilities"], "Probe connectivity or local mount reachability for a custom resource item")
        .handler(RESOURCES_HUB, "handle"),
    v4("GET", "/api/v4/resources/hub/items/<item_id>/files", Require(&["admin"]))
        .operation("resources_hub_items_files_list")
        .openapi_path("/api/v4/resources/hub/items/{item_id}/files")
        .describe(&["capabilities"], "List or search files inside a connected native cloud drive (Baidu, Quark, Aliyun, 123Pan, AList, WebDAV, S3/OSS, OneDrive, Dropbox) or mounted directory")
        .handler(RESOURCES_HUB, "handle"),
    v4("POST", "/api/v4/resources/hub/items/<item_id>/files/read", Require(&["admin"]))
        .operation("resources_hub_items_files_read")
        .openapi_path("/api/v4/resources/hub/items/{item_id}/files/read")
        .describe(&["capabilities"], "Read or preview a file inside a connected cloud drive or mounted storage resource")
        .handler(RESOURCES_HUB, "handle"),
    v4("POST", "/api/v4/resources/hub/items/<item_id>/files/write", Require(&["admin"]))
        .operation("resources_hub_items_files_write")
        .openapi_path("/api/v4/resources/hub/items/{item_id}/files/write")
        .describe(&["capabilities"], "Write a file or create a folder inside a writable cloud drive or mounted storage resource")
        .handler(RESOURCES_HUB, "handle"),
    v4("POST", "/api/v4/resources/hub/items/<item_id>/files/import-knowledge", Require(&["admin"]))
        .operation("resources_hub_items_files_import_knowledge")
        .openapi_path("/api/v4/resources/hub/items/{item_id}/files/import-knowledge")
        .describe(&["capabilities"], "Download a file or sync a folder from a connected cloud drive or mounted storage into the owner's Knowledge Base")
        .handler(RESOURCES_HUB, "handle"),
    v4("GET", "/api/v4/resources/public-pages", Require(&["capabilities"]))
        .operation("resources_public_pages_list")
        .describe(&["capabilities"], "List active revocable public deliverable share links (network/public_page) for the authenticated owner")
        .handler(PUBLIC_PAGES, "handle_api"),
    v4("POST", "/api/v4/resources/public-pages", Require(&["capabilities"]))
        .operation("resources_public_pages_create")
        .describe(&["capabilities"], "Publish a report, slide deck, video, or artifact deliverable as a revocable public share link (network/public_page)")
        .handler(PUBLIC_PAGES, "handle_api"),
    v4("DELETE", "/api/v4/resources/public-pages/<token>", Require(&["capabilities"]))
        .operation("resources_public_pages_delete")
        .openapi_path("/api/v4/resources/public-pages/{token}")
        .describe(&["capabilities"], "Revoke a published public deliverable share link")
        .handler(PUBLIC_PAGES, "handle_api"),
    v4("GET", "/api/v4/resources/charter", Require(&["capabilities"]))
        .operation("resources_charter_get")
        .describe(&["capabilities"], "Read the effective global or project-scoped Resource Charter governing Lead and Worker resource utilization and free-supply failover")
        .handler(RESOURCES_HUB, "handle"),
    v4("PUT", "/api/v4/resources/charter", Require(&["admin"]))
        .operation("resources_charter_put")
        .describe(&["capabilities"], "Update the global or project-scoped Resource Charter for Lead and Worker resource grants and free-supply routing strategy")
        .handler(RESOURCES_HUB, "handle"),
    v4("POST", "/api/v4/resources/supply/reset-health", Require(&["admin"]))
        .operation("resources_supply_reset_health")
        .describe(&["capabilities"], "Clear tripped circuit-breaker cooldowns on free or external intelligence supply entries")
        .handler(RESOURCES_HUB, "handle"),
    v4("GET", "/api/v4/resources/network-route", Require(&["capabilities"]))
        .operation("resource_network_route_get")
        .describe(&["capabilities"], "Check access to a shared network address from Home or a workspace")
        .handler(DEVICES_FABRIC, "get_network_route"),
    v4("GET", "/api/v4/resources/observations", Require(&["capabilities"]))
        .operation("resource_observations_get")
        .describe(&["capabilities"], "Read compute, storage, runtime and network observations for one resource binding")
        .handler(DEVICES_FABRIC, "get_observations"),
    v4("GET", "/api/v4/resources/remote-access", Require(&["admin"]))
        .operation("resources_remote_access_status")
        .describe(&["capabilities"], "Inspect public tunnel status, Tailscale state, and mobile QR info")
        .handler(REMOTE_ACCESS, "serve"),
    v4("PUT", "/api/v4/resources/remote-access/config", Require(&["admin"]))
        .operation("resources_remote_access_configure")
        .describe(&["capabilities"], "Save public tunnel provider and credentials configuration")
        .handler(REMOTE_ACCESS, "serve"),
    v4("POST", "/api/v4/resources/remote-access/install", Require(&["admin"]))
        .operation("resources_remote_access_install")
        .describe(&["capabilities"], "Download and install official cloudflared binary for public tunnels")
        .handler(REMOTE_ACCESS, "serve"),
    v4("POST", "/api/v4/resources/remote-access/mobile-link", Require(&["admin"]))
        .operation("resources_remote_access_mobile_link")
        .describe(&["capabilities"], "Mint a revocable mobile login link and QR code for the public URL")
        .handler(REMOTE_ACCESS, "serve"),
    v4("POST", "/api/v4/resources/remote-access/start", Require(&["admin"]))
        .operation("resources_remote_access_start")
        .describe(&["capabilities"], "Start the configured outbound public tunnel")
        .handler(REMOTE_ACCESS, "serve"),
    v4("POST", "/api/v4/resources/remote-access/stop", Require(&["admin"]))
        .operation("resources_remote_access_stop")
        .describe(&["capabilities"], "Stop the active outbound public tunnel")
        .handler(REMOTE_ACCESS, "serve"),
    v4("GET", "/api/v4/resources/workspace-move", Require(&["capabilities"]))
        .operation("resource_workspace_move_get")
        .describe(&["capabilities"], "Check a workspace move against its saved dependencies")
        .handler(DEVICES_FABRIC, "workspace_move_preflight"),
    v4("POST", "/api/v4/resources/workspace-move", Require(&["capabilities"]))
        .operation("resource_workspace_move_recheck")
        .describe(&["capabilities"], "Recheck a pinned workspace move")
        .handler(DEVICES_FABRIC, "workspace_move_preflight"),
    v4("GET", "/api/v4/skills", Require(&["capabilities"]))
        .operation("api_v1_skills_v4_list_skills_v1_0_get")
        .describe(&["skills"], "List installed skill packages")
        .handler(SKILLS, "list_skills_v1"),
    v4("DELETE", "/api/v4/skills/<skill_id>", Require(&["admin"]))
        .operation("api_v1_skills_v4_uninstall_skill_v1_1_delete")
        .openapi_path("/api/v4/skills/{skill_id}")
        .describe(&["skills"], "Uninstall a skill package")
        .handler(SKILLS, "uninstall_skill_v1"),
    v4("GET", "/api/v4/skills/<skill_id>/env", Require(&["admin"]))
        .operation("api_v1_skills_v4_skill_env_status_v1_4_get")
        .openapi_path("/api/v4/skills/{skill_id}/env")
        .describe(&["skills"], "Skill env bindings status (redacted)")
        .handler(SKILLS, "skill_env_status_v1"),
    v4("PUT", "/api/v4/skills/<skill_id>/env", Require(&["admin"]))
        .operation("api_v1_skills_v4_skill_env_set_v1_5_put")
        .openapi_path("/api/v4/skills/{skill_id}/env")
        .describe(&["skills"], "Set a skill env binding (vault-backed)")
        .handler(SKILLS, "skill_env_set_v1"),
    v4("DELETE", "/api/v4/skills/<skill_id>/env/<env_name>", Require(&["admin"]))
        .operation("api_v1_skills_v4_skill_env_delete_v1_6_delete")
        .openapi_path("/api/v4/skills/{skill_id}/env/{env_name}")
        .describe(&["skills"], "Delete a skill env binding")
        .handler(SKILLS, "skill_env_delete_v1"),
    v4("GET", "/api/v4/skills/<skill_id>/files", Require(&["admin"]))
        .operation("api_v1_skills_v4_skill_files_v1_3_get")
        .openapi_path("/api/v4/skills/{skill_id}/files")
        .describe(&["skills"], "List files inside an installed skill package")
        .handler(SKILLS, "skill_files_v1"),
    v4("POST", "/api/v4/skills/<skill_id>/scope", Require(&["admin"]))
        .operation("api_v1_skills_v4_skill_scope_v1_7_post")
        .openapi_path("/api/v4/skills/{skill_id}/scope")
        .describe(&["skills"], "Move skill files to an explicit destination")
        .handler(SKILLS, "skill_scope_v1"),
    v4("POST", "/api/v4/skills/<skill_id>/toggle", Require(&["admin"]))
        .operation("api_v1_skills_v4_toggle_skill_v1_2_post")
        .openapi_path("/api/v4/skills/{skill_id}/toggle")
        .describe(&["skills"], "Enable / disable a skill package")
        .handler(SKILLS, "toggle_skill_v1"),
    v4("GET", "/api/v4/skills/catalog", Require(&["admin"]))
        .operation("api_v1_skills_v4_skill_catalog_v1_9_get")
        .describe(&["skills"], "Curated skill catalog")
        .handler(SKILLS, "skill_catalog_v1"),
    v4("POST", "/api/v4/skills/catalog/install", Require(&["admin"]))
        .operation("api_v1_skills_v4_skill_catalog_install_v1_11_post")
        .describe(&["skills"], "Install or update a skill package from a verified catalog")
        .handler(SKILLS, "skill_catalog_install_v1"),
    v4("GET", "/api/v4/skills/catalog/search", Require(&["admin"]))
        .operation("api_v1_skills_v4_skill_catalog_search_v1_10_get")
        .describe(&["skills"], "Search the online skill catalog on demand")
        .handler(SKILLS, "skill_catalog_search_v1"),
    v4("POST", "/api/v4/skills/install", Require(&["admin"]))
        .operation("api_v1_skills_v4_install_skill_package_v1_8_post")
        .describe(&["skills"], "Install a skill package")
        .handler(SKILLS, "install_skill_package_v1"),
    route("POST", "/mcp", Require(&["mcp:serve"]))
        .operation("mcp_streamable_http_post")
        .describe(&["mcp"], "MCP Streamable HTTP JSON-RPC endpoint")
        .raw_success()
        .handler(MCP_SERVER, "mcp_streamable_post"),
    route("GET", "/mcp", Require(&["mcp:serve"]))
        .operation("mcp_streamable_http_get")
        .describe(&["mcp"], "MCP Streamable HTTP SSE event stream")
        .raw_success()
        .handler(MCP_SERVER, "mcp_streamable_get"),
    route("DELETE", "/mcp", Require(&["mcp:serve"]))
        .operation("mcp_streamable_http_delete")
        .describe(&["mcp"], "Terminate an MCP Streamable HTTP session")
        .raw_success()
        .handler(MCP_SERVER, "mcp_streamable_delete"),
];
