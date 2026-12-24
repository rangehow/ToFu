//! Database backend-switch refusals through the composed HTTP server and SQLite.

use super::knowledge_batch_upload::json_response;
use super::*;

#[test]
fn unsupported_backend_switch_leaves_the_selected_authority_untouched() {
    let root = scratch("database-backend-switch");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let dotenv = root.join(".env");
    let selection = b"TOFU_PERSONAL_STORAGE_BACKEND=sqlite\n";
    std::fs::write(&dotenv, selection).unwrap();
    let connection = root.join("storage-connection.json");
    let approvals = root.join("data/lifecycle_approvals.json");
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |root, command| {
            command
                .current_dir(root)
                .env("TOFU_PROJECT_PATH", root)
                .env_remove("TOFU_SUPERVISOR_PORT")
                .env("TOFU_DEPLOYMENT_MODE", "personal")
                .env("TOFU_PERSONAL_STORAGE_BACKEND", "sqlite");
        },
    );
    let original_connection = std::fs::read(&connection).unwrap();
    json_response(&get(server.address, "/api/v4/database/status"), 200);
    for (body, status, code) in [
        (json!({"backend":"not-a-backend"}), 400, "invalid_backend"),
        (json!({"backend":"sqlite"}), 409, "already_active"),
        (
            json!({"backend":"tofudb"}),
            409,
            "database_backend_switch_unavailable",
        ),
        (
            json!({"backend":"tofudb", "migrate":true}),
            409,
            "database_backend_switch_unavailable",
        ),
    ] {
        let response = request_with_body(
            server.address,
            "POST",
            "/api/v4/database/backend",
            None,
            &body.to_string(),
        );
        assert_eq!(json_response(&response, status)["code"], code, "{body}");
        assert_eq!(std::fs::read(&dotenv).unwrap(), selection);
        assert_eq!(std::fs::read(&connection).unwrap(), original_connection);
        assert!(!approvals.exists());
    }
    json_response(&get(server.address, "/api/v4/database/status"), 200);
}
