//! Model providers, model routing, OAuth, billing, pricing, and experiments routes.

use super::{route, v4, Access::Public, Access::Require, Owner, RouteRegistration};

const OAUTH: Owner = owner!("routes/oauth", "routes/oauth_ext", "routes/oauth_device");
const AUTH_SOURCES: Owner = owner!("routes/auth_sources");
const BILLING: Owner = owner!("routes/billing");
const CONFIG_SURFACE: Owner = owner!("routes/config_surface", "routes/server_config");
const LICENSING: Owner = owner!("routes/licensing");
const PROVIDERS: Owner = owner!("routes/providers", "routes/providers_ext");
const MODEL_CATALOG_SYNC_WITH_MODEL_ROUTING: Owner =
    owner!("routes/model_routing", "routes/model_catalog_sync").primary(1);
const MODEL_CATALOG_SYNC_WITH_PROVIDERS_EXT: Owner =
    owner!("routes/providers_ext", "routes/model_catalog_sync").primary(1);
const OAUTH_ACCOUNTS: Owner = owner!(
    "routes/oauth_accounts",
    "routes/oauth_accounts/quota",
    "routes/oauth_accounts/usage"
);
const PAGES: Owner = owner!("routes/pages", "routes/non_v4", "routes/meta");

pub(super) const ROUTES: &[RouteRegistration] = &[
    route("GET", "/api/oauth/callback", Require(&["admin"]))
        .operation("oauth_oauth_callback_get")
        .describe(&["legacy"], "oauth.oauth_callback")
        .undocumented()
        .handler(OAUTH, "oauth_callback"),
    route("POST", "/api/oauth/callback", Require(&["admin"]))
        .operation("oauth_oauth_callback_post")
        .describe(&["legacy"], "oauth.oauth_callback")
        .undocumented()
        .handler(OAUTH, "oauth_callback"),
    route("GET", "/api/oauth/login", Require(&["admin"]))
        .operation("oauth_oauth_login_get")
        .describe(&["legacy"], "oauth.oauth_login")
        .undocumented()
        .handler(OAUTH, "oauth_login"),
    route("POST", "/api/oauth/login", Require(&["admin"]))
        .operation("oauth_oauth_login_post")
        .describe(&["legacy"], "oauth.oauth_login")
        .undocumented()
        .handler(OAUTH, "oauth_login"),
    route("GET", "/api/oauth/logout", Require(&["admin"]))
        .operation("oauth_oauth_logout_get")
        .describe(&["legacy"], "oauth.oauth_logout")
        .undocumented()
        .handler(OAUTH, "oauth_logout"),
    route("POST", "/api/oauth/logout", Require(&["admin"]))
        .operation("oauth_oauth_logout_post")
        .describe(&["legacy"], "oauth.oauth_logout")
        .undocumented()
        .handler(OAUTH, "oauth_logout"),
    route("POST", "/api/oauth/store-token", Require(&["admin"]))
        .operation("oauth_oauth_store_token_post")
        .describe(&["legacy"], "oauth.oauth_store_token")
        .undocumented()
        .handler(OAUTH, "oauth_store_token"),
    v4("GET", "/api/v4/auth-sources", Require(&["admin"]))
        .operation("api_v1_auth_sources_v4_list_auth_sources_0_get")
        .describe(&["capabilities"], "List authenticated-fetch sources")
        .handler(AUTH_SOURCES, "list_auth_sources"),
    v4("POST", "/api/v4/auth-sources", Require(&["admin"]))
        .operation("api_v1_auth_sources_v4_upsert_auth_source_1_post")
        .describe(
            &["capabilities"],
            "Create or update an authenticated-fetch source",
        )
        .handler(AUTH_SOURCES, "upsert_auth_source"),
    v4(
        "DELETE",
        "/api/v4/auth-sources/<domain>",
        Require(&["admin"]),
    )
    .operation("api_v1_auth_sources_v4_delete_auth_source_4_delete")
    .openapi_path("/api/v4/auth-sources/{domain}")
    .describe(&["capabilities"], "Delete an authenticated-fetch source")
    .handler(AUTH_SOURCES, "delete_auth_source"),
    v4(
        "GET",
        "/api/v4/auth-sources/<domain>/live-session",
        Require(&["admin"]),
    )
    .operation("api_v1_auth_sources_v4_auth_source_live_session_3_get")
    .openapi_path("/api/v4/auth-sources/{domain}/live-session")
    .describe(
        &["capabilities"],
        "Probe the user's real browser for a live login on this domain",
    )
    .handler(AUTH_SOURCES, "auth_source_live_session"),
    v4(
        "POST",
        "/api/v4/auth-sources/<domain>/login",
        Require(&["admin"]),
    )
    .operation("api_v1_auth_sources_v4_interactive_login_5_post")
    .openapi_path("/api/v4/auth-sources/{domain}/login")
    .describe(
        &["capabilities"],
        "Interactive login to auto-capture cookies (headful browser)",
    )
    .handler(AUTH_SOURCES, "interactive_login"),
    v4(
        "POST",
        "/api/v4/auth-sources/<domain>/toggle",
        Require(&["admin"]),
    )
    .operation("api_v1_auth_sources_v4_toggle_auth_source_2_post")
    .openapi_path("/api/v4/auth-sources/{domain}/toggle")
    .describe(
        &["capabilities"],
        "Enable/disable an authenticated-fetch source",
    )
    .handler(AUTH_SOURCES, "toggle_auth_source"),
    v4(
        "POST",
        "/api/v4/billing/checkout",
        Require(&["conversations"]),
    )
    .operation("api_v1_billing_v4_create_checkout_route_11_post")
    .describe(&["billing"], "Create a checkout session")
    .handler(BILLING, "create_checkout_route"),
    v4("POST", "/api/v4/billing/debit", Require(&["admin"]))
        .operation("api_v1_billing_v4_debit_route_6_post")
        .describe(&["billing"], "Admin: debit credits")
        .handler(BILLING, "debit_route"),
    v4("POST", "/api/v4/billing/deposit", Require(&["admin"]))
        .operation("api_v1_billing_v4_deposit_route_5_post")
        .describe(&["billing"], "Admin: deposit credits")
        .handler(BILLING, "deposit_route"),
    v4("GET", "/api/v4/billing/ledger", Require(&["conversations"]))
        .operation("api_v1_billing_v4_get_ledger_route_3_get")
        .describe(&["billing"], "Read ledger entries")
        .handler(BILLING, "get_ledger_route"),
    v4(
        "GET",
        "/api/v4/billing/payments",
        Require(&["conversations"]),
    )
    .operation("api_v1_billing_v4_list_payments_route_12_get")
    .describe(&["billing"], "List payments")
    .handler(BILLING, "list_payments_route"),
    v4("GET", "/api/v4/billing/pricing", Public)
        .operation("api_v1_billing_v4_get_pricing_0_get")
        .describe(&["billing"], "Public price table")
        .handler(BILLING, "get_pricing"),
    v4("PUT", "/api/v4/billing/pricing", Require(&["admin"]))
        .operation("api_v1_billing_v4_put_pricing_route_1_put")
        .describe(&["billing"], "Admin: set the relay margin")
        .handler(BILLING, "put_pricing_route"),
    v4(
        "POST",
        "/api/v4/billing/redeem",
        Require(&["conversations"]),
    )
    .operation("api_v1_billing_v4_redeem_route_4_post")
    .describe(&["billing"], "Redeem a top-up code")
    .handler(BILLING, "redeem_route"),
    v4("GET", "/api/v4/billing/redeem-codes", Require(&["admin"]))
        .operation("api_v1_billing_v4_list_codes_route_8_get")
        .describe(&["billing"], "Admin: list redemption codes")
        .handler(BILLING, "list_codes_route"),
    v4("POST", "/api/v4/billing/redeem-codes", Require(&["admin"]))
        .operation("api_v1_billing_v4_mint_codes_route_7_post")
        .describe(&["billing"], "Admin: mint redemption codes")
        .handler(BILLING, "mint_codes_route"),
    v4("GET", "/api/v4/billing/wallet", Require(&["conversations"]))
        .operation("api_v1_billing_v4_get_wallet_route_2_get")
        .describe(&["billing"], "Read wallet balance")
        .handler(BILLING, "get_wallet_route"),
    v4("POST", "/api/v4/billing/webhooks/alipay", Public)
        .operation("api_v1_billing_v4_alipay_notify_route_10_post")
        .describe(&["billing"], "Alipay async-notify receiver")
        .handler(BILLING, "alipay_notify_route"),
    v4("POST", "/api/v4/billing/webhooks/stripe", Public)
        .operation("api_v1_billing_v4_stripe_webhook_route_9_post")
        .describe(&["billing"], "Stripe webhook receiver")
        .handler(BILLING, "stripe_webhook_route"),
    v4(
        "GET",
        "/api/v4/cost-experiments/report",
        Require(&["usage"]),
    )
    .operation("api_v1_config_v4_cost_experiment_report_2_get")
    .describe(&["v4"], "api_v1_config_v4.cost_experiment_report_2")
    .undocumented()
    .handler(CONFIG_SURFACE, "cost_experiment_report"),
    v4(
        "GET",
        "/api/v4/experiments/capabilities",
        Require(&["capabilities"]),
    )
    .operation("api_v1_config_v4_experiment_capabilities_1_get")
    .describe(&["v4"], "api_v1_config_v4.experiment_capabilities_1")
    .undocumented()
    .handler(CONFIG_SURFACE, "experiment_capabilities"),
    v4("DELETE", "/api/v4/licensing/activate", Require(&["admin"]))
        .operation("licensing_deactivate")
        .describe(&["licensing"], "Deactivate the current license")
        .handler(LICENSING, "handle_deactivate"),
    v4("POST", "/api/v4/licensing/activate", Require(&["admin"]))
        .operation("licensing_activate")
        .describe(&["licensing"], "Activate a license")
        .handler(LICENSING, "handle_activate"),
    v4(
        "POST",
        "/api/v4/licensing/admin/init-key",
        Require(&["admin"]),
    )
    .operation("licensing_admin_init_key")
    .describe(&["licensing"], "Initialize the license issuer key")
    .handler(LICENSING, "handle_admin_init_key"),
    v4(
        "POST",
        "/api/v4/licensing/admin/fulfillment",
        Require(&["admin"]),
    )
    .operation("licensing_admin_fulfillment")
    .describe(
        &["licensing"],
        "Record verified delivery or a completed full refund",
    )
    .handler(LICENSING, "handle_admin_fulfillment"),
    v4("POST", "/api/v4/licensing/admin/mint", Require(&["admin"]))
        .operation("licensing_admin_mint")
        .describe(&["licensing"], "Issue licenses")
        .handler(LICENSING, "handle_admin_mint"),
    v4(
        "GET",
        "/api/v4/licensing/admin/overview",
        Require(&["admin"]),
    )
    .operation("licensing_admin_overview")
    .describe(&["licensing"], "Read the licensing administration overview")
    .handler(LICENSING, "handle_admin_overview"),
    v4(
        "POST",
        "/api/v4/licensing/admin/revoke",
        Require(&["admin"]),
    )
    .operation("licensing_admin_revoke")
    .describe(&["licensing"], "Revoke a license")
    .handler(LICENSING, "handle_admin_set_revoked"),
    v4(
        "POST",
        "/api/v4/licensing/admin/unrevoke",
        Require(&["admin"]),
    )
    .operation("licensing_admin_unrevoke")
    .describe(&["licensing"], "Remove a license revocation")
    .handler(LICENSING, "handle_admin_set_revoked"),
    v4(
        "GET",
        "/api/v4/licensing/certificate",
        Require(&["capabilities"]),
    )
    .operation("licensing_certificate")
    .describe(&["licensing"], "Read the studio certificate")
    .handler(LICENSING, "handle_certificate"),
    v4("GET", "/api/v4/licensing/check", Require(&["capabilities"]))
        .operation("licensing_check")
        .describe(&["licensing"], "Check access to a licensed feature")
        .handler(LICENSING, "handle_check"),
    v4("DELETE", "/api/v4/licensing/devices", Require(&["admin"]))
        .operation("licensing_revoke_device")
        .describe(&["licensing"], "Revoke a device")
        .handler(LICENSING, "handle_revoke_device"),
    v4(
        "GET",
        "/api/v4/licensing/devices",
        Require(&["capabilities"]),
    )
    .operation("licensing_list_devices")
    .describe(&["licensing"], "List registered devices")
    .handler(LICENSING, "handle_list_devices"),
    v4("POST", "/api/v4/licensing/devices", Require(&["admin"]))
        .operation("licensing_register_device")
        .describe(&["licensing"], "Register a device")
        .handler(LICENSING, "handle_register_device"),
    v4(
        "POST",
        "/api/v4/licensing/export-gate",
        Require(&["capabilities"]),
    )
    .operation("licensing_export_gate")
    .describe(&["licensing"], "Evaluate and record a licensed export")
    .handler(LICENSING, "handle_export_gate"),
    v4(
        "GET",
        "/api/v4/licensing/ledger",
        Require(&["capabilities"]),
    )
    .operation("licensing_ledger")
    .describe(&["licensing"], "Read the deliverable ledger")
    .handler(LICENSING, "handle_ledger"),
    v4(
        "GET",
        "/api/v4/licensing/status",
        Require(&["capabilities"]),
    )
    .operation("licensing_status")
    .describe(&["licensing"], "Read the current license")
    .handler(LICENSING, "handle_status"),
    v4(
        "GET",
        "/api/v4/licensing/workflows",
        Require(&["capabilities"]),
    )
    .operation("licensing_workflows")
    .describe(&["licensing"], "Read the current subscriber workflows")
    .handler(LICENSING, "handle_workflows"),
    v4("GET", "/api/v4/model-routing", Require(&["providers"]))
        .operation("api_v1_providers_v4_get_model_routing_0_get")
        .describe(&["providers"], "Get the owner model-routing v2 authority")
        .handler(PROVIDERS, "get_model_routing"),
    v4("PUT", "/api/v4/model-routing", Require(&["providers"]))
        .operation("api_v1_providers_v4_put_model_routing_1_put")
        .describe(
            &["providers"],
            "CAS replace the owner model-routing v2 authority",
        )
        .handler(PROVIDERS, "put_model_routing"),
    v4(
        "GET",
        "/api/v4/model-routing/catalog/status",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_model_catalog_status_get")
    .describe(
        &["providers"],
        "Inspect active cloud model catalog hot-update status",
    )
    .handler(
        MODEL_CATALOG_SYNC_WITH_MODEL_ROUTING,
        "get_model_catalog_status",
    ),
    v4(
        "POST",
        "/api/v4/model-routing/catalog/sync",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_model_catalog_sync_post")
    .describe(
        &["providers"],
        "Hot-update signed cloud model catalog and reconcile owner routing",
    )
    .handler(
        MODEL_CATALOG_SYNC_WITH_PROVIDERS_EXT,
        "post_model_catalog_sync",
    ),
    v4(
        "PUT",
        "/api/v4/model-routing/credentials/<credential_id>/secret",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_replace_credential_secret_16_put")
    .openapi_path("/api/v4/model-routing/credentials/{credential_id}/secret")
    .describe(&["providers"], "Replace one encrypted credential secret")
    .handler(PROVIDERS, "replace_credential_secret"),
    v4(
        "POST",
        "/api/v4/model-routing/credentials/<credential_id>/secret/reveal",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_reveal_credential_secret_17_post")
    .openapi_path("/api/v4/model-routing/credentials/{credential_id}/secret/reveal")
    .describe(
        &["providers"],
        "Reveal one credential secret plaintext (audited)",
    )
    .handler(PROVIDERS, "reveal_credential_secret"),
    v4(
        "POST",
        "/api/v4/model-routing/migration/commit",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_migration_commit_route_19_post")
    .describe(
        &["providers"],
        "Validate and atomically activate model-routing v2",
    )
    .handler(PROVIDERS, "migration_commit_route"),
    v4(
        "POST",
        "/api/v4/model-routing/migration/plan",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_migration_plan_route_18_post")
    .describe(
        &["providers"],
        "Build a redacted one-way model-routing migration plan",
    )
    .handler(PROVIDERS, "migration_plan_route"),
    v4("GET", "/api/v4/oauth/accounts", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_accounts_inventory_13_get")
        .describe(&["capabilities"], "List one subscription’s accounts")
        .handler(
            OAUTH_ACCOUNTS,
            "register_accounts.<locals>.oauth_accounts_inventory",
        ),
    v4(
        "POST",
        "/api/v4/oauth/accounts/commands",
        Require(&["admin"]),
    )
    .operation("api_v1_oauth_v4_oauth_accounts_command_16_post")
    .describe(
        &["capabilities"],
        "Manage a subscription account or authorization flow",
    )
    .handler(
        OAUTH_ACCOUNTS,
        "register_accounts.<locals>.oauth_accounts_command",
    ),
    v4(
        "GET",
        "/api/v4/oauth/accounts/flows/<flow_id>",
        Require(&["admin"]),
    )
    .operation("api_v1_oauth_v4_oauth_accounts_flow_17_get")
    .openapi_path("/api/v4/oauth/accounts/flows/{flow_id}")
    .describe(
        &["capabilities"],
        "Read an exact subscription authorization flow",
    )
    .handler(
        OAUTH_ACCOUNTS,
        "register_accounts.<locals>.oauth_accounts_flow",
    ),
    v4("GET", "/api/v4/oauth/antigravity", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_antigravity_status_6_get")
        .describe(&["capabilities"], "Check the local Antigravity CLI session")
        .handler(OAUTH, "oauth_antigravity_status"),
    v4("POST", "/api/v4/oauth/antigravity", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_antigravity_prompt_7_post")
        .describe(
            &["capabilities"],
            "Send a text prompt to the local Antigravity agent",
        )
        .handler(OAUTH, "oauth_antigravity_prompt"),
    v4(
        "POST",
        "/api/v4/oauth/antigravity/install",
        Require(&["admin"]),
    )
    .operation("api_v1_oauth_v4_oauth_antigravity_install_11_post")
    .describe(
        &["capabilities"],
        "Install the official Antigravity CLI on the Tofu host",
    )
    .handler(OAUTH, "oauth_antigravity_install"),
    v4("GET", "/api/v4/oauth/opencode", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_opencode_status_get")
        .describe(
            &["capabilities"],
            "Check the local OpenCode CLI and its ACP model catalog",
        )
        .handler(OAUTH, "oauth_opencode_status"),
    v4(
        "POST",
        "/api/v4/oauth/opencode/install",
        Require(&["admin"]),
    )
    .operation("api_v1_oauth_v4_oauth_opencode_install_post")
    .describe(
        &["capabilities"],
        "Install the official OpenCode CLI on the Tofu host",
    )
    .handler(OAUTH, "oauth_opencode_install"),
    v4("GET", "/api/v4/oauth/external-clis", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_external_clis_get")
        .describe(
            &["capabilities"],
            "List all registered local coding CLIs, install status, and cached model catalogs",
        )
        .handler(OAUTH, "oauth_external_clis_status"),
    v4(
        "POST",
        "/api/v4/oauth/external-clis/probe",
        Require(&["admin"]),
    )
    .operation("api_v1_oauth_v4_oauth_external_clis_probe_post")
    .describe(
        &["capabilities"],
        "Probe a registered local coding CLI and sync its model catalog into model routing",
    )
    .handler(OAUTH, "oauth_external_clis_probe"),
    v4(
        "POST",
        "/api/v4/oauth/antigravity/login",
        Require(&["admin"]),
    )
    .operation("api_v1_oauth_v4_oauth_antigravity_login_10_post")
    .describe(
        &["capabilities"],
        "Start personal Google sign-in through the local Antigravity CLI",
    )
    .handler(OAUTH, "oauth_antigravity_login"),
    v4(
        "POST",
        "/api/v4/oauth/antigravity/logout",
        Require(&["admin"]),
    )
    .operation("api_v1_oauth_v4_oauth_antigravity_logout_9_post")
    .describe(
        &["subscriptions"],
        "Sign out of the local Antigravity account",
    )
    .handler(OAUTH, "oauth_antigravity_logout"),
    v4(
        "POST",
        "/api/v4/oauth/antigravity/verify",
        Require(&["admin"]),
    )
    .operation("api_v1_oauth_v4_oauth_antigravity_verify_8_post")
    .describe(
        &["subscriptions"],
        "Verify and record the Antigravity subscription account",
    )
    .handler(OAUTH, "oauth_antigravity_verify"),
    v4("GET", "/api/v4/oauth/device-login", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_device_login_2_get")
        .describe(
            &["capabilities"],
            "Start a device-authorization login flow (Codex, Kimi Code)",
        )
        .handler(OAUTH, "oauth_device_login"),
    v4("POST", "/api/v4/oauth/device-login", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_device_login_2_post")
        .describe(
            &["capabilities"],
            "Start a device-authorization login flow (Codex, Kimi Code)",
        )
        .handler(OAUTH, "oauth_device_login"),
    v4("GET", "/api/v4/oauth/egress-agent", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_egress_agent_get_4_get")
        .describe(&["capabilities"], "Egress agent pin state + online agents")
        .handler(OAUTH, "oauth_egress_agent_get"),
    v4("POST", "/api/v4/oauth/egress-agent", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_egress_agent_set_5_post")
        .describe(
            &["capabilities"],
            "Pin the desktop egress agent for this user",
        )
        .handler(OAUTH, "oauth_egress_agent_set"),
    v4(
        "POST",
        "/api/v4/oauth/reset-offer/consume",
        Require(&["admin"]),
    )
    .operation("api_v1_oauth_v4_oauth_reset_offer_consume_3_post")
    .describe(
        &["capabilities"],
        "Redeem one earned Codex usage-limit reset",
    )
    .handler(OAUTH, "oauth_reset_offer_consume"),
    v4("GET", "/api/v4/oauth/status", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_status_0_get")
        .describe(&["capabilities"], "OAuth login status (per provider)")
        .handler(OAUTH, "oauth_status"),
    v4("GET", "/api/v4/oauth/subscriptions", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_subscription_directory_12_get")
        .describe(
            &["capabilities"],
            "List every subscription with account and connection status",
        )
        .handler(
            OAUTH_ACCOUNTS,
            "register_accounts.<locals>.oauth_subscription_directory",
        ),
    v4("GET", "/api/v4/oauth/test", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_test_1_get")
        .describe(
            &["capabilities"],
            "Test server-side OAuth endpoint reachability (admin)",
        )
        .handler(OAUTH, "oauth_test"),
    v4("GET", "/api/v4/oauth/usage", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_subscription_usage_14_get")
        .describe(
            &["capabilities"],
            "Local subscription usage record per login",
        )
        .handler(
            OAUTH_ACCOUNTS,
            "register_accounts.<locals>.oauth_subscription_usage",
        ),
    v4("GET", "/api/v4/oauth/usage/quotas", Require(&["admin"]))
        .operation("api_v1_oauth_v4_oauth_subscription_plan_quotas_15_get")
        .describe(&["capabilities"], "Provider-reported plan quota meters")
        .handler(
            OAUTH_ACCOUNTS,
            "register_accounts.<locals>.oauth_subscription_plan_quotas",
        ),
    v4("GET", "/api/v4/pricing", Require(&["usage"]))
        .operation("api_v1_common_v4_pricing_data_2_get")
        .describe(&["v4"], "api_v1_common_v4.pricing_data_2")
        .undocumented()
        .handler(PAGES, "pricing_data"),
    v4("GET", "/api/v4/pricing/data", Require(&["usage"]))
        .operation("api_v1_common_v4_pricing_data_1_get")
        .describe(&["v4"], "api_v1_common_v4.pricing_data_1")
        .undocumented()
        .handler(PAGES, "pricing_data"),
    v4("POST", "/api/v4/pricing/refresh", Require(&["admin"]))
        .operation("api_v1_common_v4_pricing_refresh_3_post")
        .describe(&["v4"], "api_v1_common_v4.pricing_refresh_3")
        .undocumented()
        .handler(PAGES, "pricing_refresh"),
    v4("GET", "/api/v4/providers", Require(&["providers"]))
        .operation("api_v1_providers_v4_list_providers_route_2_get")
        .describe(
            &["providers"],
            "List service providers and owner access pools",
        )
        .handler(PROVIDERS, "list_providers_route"),
    v4("POST", "/api/v4/providers", Require(&["providers"]))
        .operation("api_v1_providers_v4_create_provider_route_11_post")
        .describe(&["providers"], "Create one ProviderAccess aggregate")
        .handler(PROVIDERS, "create_provider_route"),
    v4(
        "DELETE",
        "/api/v4/providers/<provider_id>",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_delete_provider_route_14_delete")
    .openapi_path("/api/v4/providers/{provider_id}")
    .describe(&["providers"], "Delete one ProviderAccess aggregate")
    .handler(PROVIDERS, "delete_provider_route"),
    v4(
        "GET",
        "/api/v4/providers/<provider_id>",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_get_provider_route_12_get")
    .openapi_path("/api/v4/providers/{provider_id}")
    .describe(&["providers"], "Get one ProviderAccess aggregate")
    .handler(PROVIDERS, "get_provider_route"),
    v4(
        "PATCH",
        "/api/v4/providers/<provider_id>",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_update_provider_route_13_patch")
    .openapi_path("/api/v4/providers/{provider_id}")
    .describe(&["providers"], "CAS replace one ProviderAccess aggregate")
    .handler(PROVIDERS, "update_provider_route"),
    v4(
        "POST",
        "/api/v4/providers/<provider_id>/listed-models/import",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_import_listed_provider_models_route_15_post")
    .openapi_path("/api/v4/providers/{provider_id}/listed-models/import")
    .describe(
        &["providers"],
        "Add every model the provider's authenticated /models lists",
    )
    .handler(PROVIDERS, "import_listed_provider_models_route"),
    v4(
        "POST",
        "/api/v4/providers/<provider_id>/probe-cells/start",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_probe_provider_cells_start_6_post")
    .openapi_path("/api/v4/providers/{provider_id}/probe-cells/start")
    .describe(
        &["providers"],
        "Start or resume a per-(credential × wire id) reachability probe",
    )
    .handler(PROVIDERS, "probe_provider_cells_start"),
    v4(
        "GET",
        "/api/v4/providers/<provider_id>/probe-cells/status",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_probe_provider_cells_status_7_get")
    .openapi_path("/api/v4/providers/{provider_id}/probe-cells/status")
    .describe(
        &["providers"],
        "Poll a provider's access-matrix probe progress",
    )
    .handler(PROVIDERS, "probe_provider_cells_status"),
    v4(
        "GET",
        "/api/v4/providers/catpaw/local-import",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_catpaw_local_import_status_8_get")
    .describe(
        &["providers"],
        "CatPaw local-import availability (no secret returned)",
    )
    .handler(PROVIDERS, "catpaw_local_import_status"),
    v4(
        "POST",
        "/api/v4/providers/catpaw/local-import",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_catpaw_local_import_apply_10_post")
    .describe(
        &["providers"],
        "Import the local CatPaw CLI credential into model routing",
    )
    .handler(PROVIDERS, "catpaw_local_import_apply"),
    v4(
        "POST",
        "/api/v4/providers/catpaw/local-import/login",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_catpaw_local_import_login_9_post")
    .describe(
        &["providers"],
        "Kick the CatPaw CLI interactive login and return its SSO link",
    )
    .handler(PROVIDERS, "catpaw_local_import_login"),
    v4("POST", "/api/v4/providers/probe", Require(&["providers"]))
        .operation("api_v1_providers_v4_probe_provider_route_5_post")
        .describe(
            &["providers"],
            "Probe an OpenAI-compatible endpoint and compile a v2 ProviderAccess draft",
        )
        .handler(PROVIDERS, "probe_provider_route"),
    v4(
        "GET",
        "/api/v4/providers/templates",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_list_provider_templates_route_3_get")
    .describe(&["providers"], "List provider onboarding recipes")
    .handler(PROVIDERS, "list_provider_templates_route"),
    v4(
        "POST",
        "/api/v4/providers/templates/compile",
        Require(&["providers"]),
    )
    .operation("api_v1_providers_v4_compile_provider_template_route_4_post")
    .describe(
        &["providers"],
        "Compile a provider recipe into a v2 access draft",
    )
    .handler(PROVIDERS, "compile_provider_template_route"),
];
