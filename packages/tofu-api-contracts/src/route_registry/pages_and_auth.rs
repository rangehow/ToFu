//! Pages, authentication, user accounts, server configuration, and metadata routes.

use super::{route, v4, Access::Public, Access::Require, Owner, RouteRegistration};

const PAGES: Owner = owner!("routes/pages", "routes/non_v4", "routes/meta");
const AUTH_MODE: Owner = owner!("auth_mode");
const META_WITH_OWNER_AUTH: Owner = owner!("routes/meta", "routes/owner_auth");
const CREDENTIALS: Owner = owner!("routes/credentials");
const BOOTSTRAP: Owner = owner!("routes/bootstrap");
const META: Owner = owner!("routes/meta");
const CONFIG_SURFACE: Owner = owner!("routes/config_surface", "routes/server_config");
const UPDATE: Owner = owner!("routes/update", "routes/lifecycle_restart");
const USERS: Owner = owner!("routes/users", "routes/owner_auth");
const META_WITH_NON_V4: Owner = owner!("routes/meta", "routes/non_v4");
const COMPAT_LLM_WITH_SSE: Owner = owner!("routes/compat_llm", "routes/compat_llm/sse");
const COMPAT_LLM: Owner = owner!("routes/compat_llm");

pub(super) const ROUTES: &[RouteRegistration] = &[
    route("GET", "/", Require(&["conversations"]))
        .undocumented()
        .handler(PAGES, "index_page"),
    route("GET", "/admin", Public)
        .operation("common_admin_page_get")
        .describe(&["legacy"], "common.admin_page")
        .raw_success()
        .handler(PAGES, "admin_page"),
    route("GET", "/admin/", Public)
        .operation("common_admin_page_get")
        .describe(&["legacy"], "common.admin_page")
        .raw_success()
        .handler(PAGES, "admin_page"),
    route("GET", "/api/health", Public)
        .operation("common_health_check_get")
        .describe(&["legacy"], "common.health_check")
        .undocumented()
        .handler(PAGES, "health_check"),
    v4("GET", "/api/v4/auth/mode", Public)
        .operation("api_v1_auth_mode_v4_get_auth_mode_0_get")
        .describe(&["auth"], "Get the current auth-gate mode")
        .handler(AUTH_MODE, "get_auth_mode"),
    v4("PUT", "/api/v4/auth/mode", Require(&["admin"]))
        .operation("api_v1_auth_mode_v4_put_auth_mode_1_put")
        .describe(&["auth"], "Change the auth-gate mode")
        .handler(AUTH_MODE, "put_auth_mode"),
    v4(
        "POST",
        "/api/v4/auth/owner-credentials",
        Require(&["admin"]),
    )
    .operation("api_v1_auth_mode_v4_post_owner_credentials_0_post")
    .describe(
        &["auth"],
        "Set or reset the personal owner login email and password",
    )
    .handler(META_WITH_OWNER_AUTH, "post_owner_credentials"),
    v4("GET", "/api/v4/credentials", Require(&["admin"]))
        .operation("api_v1_credentials_v4_list_credentials_0_get")
        .describe(&["capabilities"], "List vault entries (redacted)")
        .handler(CREDENTIALS, "list_credentials"),
    v4("POST", "/api/v4/credentials", Require(&["admin"]))
        .operation("api_v1_credentials_v4_upsert_credential_1_post")
        .describe(&["capabilities"], "Create or update a vault entry")
        .handler(CREDENTIALS, "upsert_credential"),
    v4("DELETE", "/api/v4/credentials/<name>", Require(&["admin"]))
        .operation("api_v1_credentials_v4_delete_credential_3_delete")
        .openapi_path("/api/v4/credentials/{name}")
        .describe(&["capabilities"], "Remove a vault entry")
        .handler(CREDENTIALS, "delete_credential"),
    v4(
        "POST",
        "/api/v4/credentials/<name>/reveal",
        Require(&["admin"]),
    )
    .operation("api_v1_credentials_v4_reveal_credential_2_post")
    .openapi_path("/api/v4/credentials/{name}/reveal")
    .describe(
        &["capabilities"],
        "Reveal a vault entry (plaintext, audited)",
    )
    .handler(CREDENTIALS, "reveal_credential"),
    v4("GET", "/api/v4/bootstrap", Require(&["conversations"]))
        .operation("api_v4_bootstrap_get")
        .describe(
            &["v4"],
            "Read-only aggregated first-screen workspace bootstrap payload",
        )
        .scope(None)
        .handler(BOOTSTRAP, "get_bootstrap"),
    route("GET", "/api/v4/meta", Public)
        .operation("getApiMeta")
        .describe(
            &[],
            "Report the server and minimum compatible client builds",
        )
        .undocumented()
        .handler(META, "api_meta"),
    v4("GET", "/api/v4/server-config", Require(&["chat"]))
        .operation("api_v1_config_v4_get_server_config_0_get")
        .describe(&["v4"], "api_v1_config_v4.get_server_config_0")
        .undocumented()
        .handler(CONFIG_SURFACE, "get_server_config"),
    v4("POST", "/api/v4/server-config", Require(&["admin"]))
        .operation("api_v1_config_v4_save_server_config_5_post")
        .describe(&["v4"], "api_v1_config_v4.save_server_config_5")
        .undocumented()
        .handler(CONFIG_SURFACE, "save_server_config"),
    v4("POST", "/api/v4/update/apply", Require(&["admin"]))
        .operation("api_v1_update_v4_update_apply_1_post")
        .describe(&["system"], "Apply the available update")
        .scope(Some(""))
        .handler(UPDATE, "update_apply"),
    v4("GET", "/api/v4/update/check", Require(&["admin"]))
        .operation("api_v1_update_v4_update_check_0_get")
        .describe(&["system"], "Check for an available update")
        .handler(UPDATE, "update_check"),
    v4(
        "GET",
        "/api/v4/update/lifecycle-approvals",
        Require(&["admin"]),
    )
    .operation("api_v1_update_v4_lifecycle_approvals_list_4_get")
    .describe(&["system"], "List lifecycle approval requests")
    .scope(Some(""))
    .handler(UPDATE, "lifecycle_approvals_list"),
    v4(
        "GET",
        "/api/v4/update/lifecycle-approvals/<approval_id>",
        Require(&["admin"]),
    )
    .operation("api_v1_update_v4_lifecycle_approval_get_5_get")
    .openapi_path("/api/v4/update/lifecycle-approvals/{approval_id}")
    .describe(&["system"], "Get one lifecycle approval request")
    .scope(Some(""))
    .handler(UPDATE, "lifecycle_approval_get"),
    v4(
        "POST",
        "/api/v4/update/lifecycle-approvals/<approval_id>/decide",
        Require(&["admin"]),
    )
    .operation("api_v1_update_v4_lifecycle_approval_decide_6_post")
    .openapi_path("/api/v4/update/lifecycle-approvals/{approval_id}/decide")
    .describe(&["system"], "Approve or deny a lifecycle request (human)")
    .scope(Some(""))
    .handler(UPDATE, "lifecycle_approval_decide"),
    v4("POST", "/api/v4/update/restart", Require(&["admin"]))
        .operation("api_v1_update_v4_update_restart_2_post")
        .describe(&["system"], "Restart the server")
        .scope(Some(""))
        .handler(UPDATE, "update_restart"),
    v4("POST", "/api/v4/update/shutdown", Require(&["admin"]))
        .operation("api_v1_update_v4_update_shutdown_3_post")
        .describe(&["system"], "Shut the server down (manual, graceful)")
        .scope(Some(""))
        .handler(UPDATE, "update_shutdown"),
    v4("GET", "/api/v4/users", Require(&["admin"]))
        .operation("api_v1_users_v4_list_users_route_4_get")
        .describe(&["users"], "Admin: list tenant users")
        .handler(USERS, "list_users_route"),
    v4("POST", "/api/v4/users", Require(&["admin"]))
        .operation("api_v1_users_v4_admin_create_user_route_5_post")
        .describe(&["users"], "Admin: create a tenant user")
        .handler(USERS, "admin_create_user_route"),
    v4("GET", "/api/v4/users/<user_id>", Require(&["admin"]))
        .operation("api_v1_users_v4_get_user_route_6_get")
        .openapi_path("/api/v4/users/{user_id}")
        .describe(&["users"], "Admin: fetch one user")
        .handler(USERS, "get_user_route"),
    v4("PATCH", "/api/v4/users/<user_id>", Require(&["admin"]))
        .operation("api_v1_users_v4_patch_user_route_7_patch")
        .openapi_path("/api/v4/users/{user_id}")
        .describe(&["users"], "Admin: update user role / status")
        .handler(USERS, "patch_user_route"),
    v4("POST", "/api/v4/users/<user_id>/keys", Require(&["admin"]))
        .operation("api_v1_users_v4_mint_user_key_route_8_post")
        .openapi_path("/api/v4/users/{user_id}/keys")
        .describe(&["users"], "Admin: mint a key on behalf of a user")
        .handler(USERS, "mint_user_key_route"),
    v4("POST", "/api/v4/users/login", Public)
        .operation("api_v1_users_v4_login_route_1_post")
        .describe(&["users"], "Login with email + password")
        .handler(USERS, "login_route"),
    v4("POST", "/api/v4/users/logout", Public)
        .operation("api_v1_users_v4_logout_route_2_post")
        .describe(&["users"], "Logout (revoke the session token)")
        .handler(USERS, "logout_route"),
    v4("GET", "/api/v4/users/me", Public)
        .operation("api_v1_users_v4_me_route_3_get")
        .describe(&["users"], "Current tenant user")
        .handler(USERS, "me_route"),
    v4(
        "GET",
        "/api/v4/users/me/ui-language",
        Require(&["conversations"]),
    )
    .operation("api_v1_users_v4_read_ui_language_9_get")
    .describe(&["users"], "Read current owner UI language mirror")
    .handler(USERS, "read_ui_language"),
    v4(
        "POST",
        "/api/v4/users/me/ui-language",
        Require(&["conversations"]),
    )
    .operation("api_v1_users_v4_initialize_ui_language_10_post")
    .describe(&["users"], "Initialize owner UI language mirror")
    .handler(USERS, "initialize_ui_language"),
    v4(
        "PUT",
        "/api/v4/users/me/ui-language",
        Require(&["conversations"]),
    )
    .operation("api_v1_users_v4_set_ui_language_11_put")
    .describe(&["users"], "Set owner UI language mirror")
    .handler(USERS, "set_ui_language"),
    v4("POST", "/api/v4/users/signup", Public)
        .operation("api_v1_users_v4_signup_route_0_post")
        .describe(&["users"], "Create a new tenant user")
        .handler(USERS, "signup_route"),
    route("GET", "/dashboard", Public)
        .operation("common_dashboard_page_get")
        .describe(&["legacy"], "common.dashboard_page")
        .raw_success()
        .handler(PAGES, "dashboard_page"),
    route("GET", "/dashboard/", Public)
        .operation("common_dashboard_page_get")
        .describe(&["legacy"], "common.dashboard_page")
        .raw_success()
        .handler(PAGES, "dashboard_page"),
    route("GET", "/favicon.ico", Public)
        .raw_success()
        .handler(PAGES, "favicon"),
    route("GET", "/favicon.svg", Public)
        .operation("common_favicon_get")
        .describe(&["legacy"], "common.favicon")
        .raw_success()
        .handler(PAGES, "favicon"),
    route("GET", "/health/live", Public)
        .operation("common_liveness_check_get")
        .describe(&["legacy"], "common.liveness_check")
        .undocumented()
        .handler(PAGES, "liveness_check"),
    route("GET", "/health/quiescence", Public)
        .operation("common_quiescence_check_get")
        .describe(&["legacy"], "common.quiescence_check")
        .undocumented()
        .handler(PAGES, "quiescence_check"),
    route("GET", "/health/ready", Public)
        .operation("common_orchestrator_readiness_check_get")
        .describe(&["legacy"], "common.orchestrator_readiness_check")
        .undocumented()
        .handler(PAGES, "orchestrator_readiness_check"),
    route("GET", "/health/startup", Public)
        .operation("common_startup_check_get")
        .describe(&["legacy"], "common.startup_check")
        .undocumented()
        .handler(PAGES, "startup_check"),
    route("GET", "/login", Public)
        .operation("common_login_signup_page_get")
        .describe(&["legacy"], "common.login_signup_page")
        .raw_success()
        .handler(PAGES, "login_signup_page"),
    route("GET", "/login/", Public)
        .operation("common_login_signup_page_get")
        .describe(&["legacy"], "common.login_signup_page")
        .raw_success()
        .handler(PAGES, "login_signup_page"),
    route("GET", "/metrics", Require(&["admin"]))
        .operation("metrics_metrics_get")
        .describe(&["admin"], "Prometheus metrics exposition (admin)")
        .handler(META_WITH_NON_V4, "metrics"),
    route("GET", "/signup", Public)
        .operation("common_login_signup_page_get")
        .describe(&["legacy"], "common.login_signup_page")
        .raw_success()
        .handler(PAGES, "login_signup_page"),
    route("GET", "/signup/", Public)
        .operation("common_login_signup_page_get")
        .describe(&["legacy"], "common.login_signup_page")
        .raw_success()
        .handler(PAGES, "login_signup_page"),
    route("POST", "/v1/chat/completions", Require(&["chat"]))
        .operation("compat_openai_chat_completions_post")
        .describe(&["compat:openai"], "OpenAI-compatible chat completion")
        .handler(COMPAT_LLM_WITH_SSE, "chat_completions"),
    route("POST", "/v1/embeddings", Require(&["chat"]))
        .operation("compat_openai_embeddings_post")
        .describe(&["compat:openai"], "OpenAI-compatible /v1/embeddings")
        .handler(COMPAT_LLM_WITH_SSE, "embeddings"),
    route("POST", "/v1/messages", Require(&["chat"]))
        .operation("compat_anthropic_messages_post")
        .describe(&["compat:anthropic"], "Anthropic-compatible Messages API")
        .handler(COMPAT_LLM, "messages"),
    route("POST", "/v1/messages/count_tokens", Require(&["chat"]))
        .operation("compat_anthropic_count_tokens_post")
        .describe(&["compat:anthropic"], "Anthropic-compatible token counter")
        .handler(COMPAT_LLM, "count_tokens"),
    route("GET", "/v1/models", Require(&["chat"]))
        .operation("compat_openai_models_get")
        .describe(&["compat:openai"], "OpenAI-compatible /v1/models")
        .handler(COMPAT_LLM_WITH_SSE, "models"),
    route("POST", "/v1/responses", Require(&["chat"]))
        .operation("compat_openai_responses_post")
        .describe(&["compat:openai"], "OpenAI-compatible Responses API")
        .handler(COMPAT_LLM_WITH_SSE, "responses"),
    route("GET", "/v1/responses/<response_id>", Require(&["chat"]))
        .operation("compat_openai_responses_get")
        .openapi_path("/v1/responses/{response_id}")
        .describe(
            &["compat:openai"],
            "Retrieve a stored OpenAI-compatible Response object",
        )
        .handler(COMPAT_LLM, "responses_get"),
    route("DELETE", "/v1/responses/<response_id>", Require(&["chat"]))
        .operation("compat_openai_responses_delete")
        .openapi_path("/v1/responses/{response_id}")
        .describe(
            &["compat:openai"],
            "Delete a stored OpenAI-compatible Response object",
        )
        .handler(COMPAT_LLM, "responses_delete"),
];
