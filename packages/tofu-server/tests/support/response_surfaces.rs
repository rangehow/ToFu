//! Resource-panel reads exercise the real server and selected storage authority.

use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const PROVIDERS: &str = "/api/response-surfaces/providers";
const RESOURCES: &str = "/api/response-surfaces/resources";

#[test]
fn enforces_resource_surface_scope_with_sqlite() {
    let root = scratch("resource-surface-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed_other(|op, body, id| sidecar.seed(op, body, id));
    let owner = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut foreign = owner.clone();
    foreign["ownerId"] = json!(2);
    verify_routes(root, owner, foreign);
}

#[test]
fn enforces_resource_surface_scope_with_tofu_db() {
    let root = scratch("resource-surface-tofu-db");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let owner = authority_with_database(Some(database.clone()));
    let foreign = authority_with_owner(Some(database), 2);
    let connection = |port, owner| {
        json!({
            "host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":owner,"tenantId":1,
        })
    };
    let owner = connection(owner.port, 1);
    let foreign = connection(foreign.port, 2);
    let config = root.join("foreign-storage.json");
    std::fs::write(&config, foreign.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    seed_other(|op, body, id| {
        client
            .command(op, body.as_object(), Some(id), None)
            .unwrap()
    });
    verify_routes(root, owner, foreign);
}

fn verify_routes(root: PathBuf, owner: Value, foreign: Value) {
    let server = start_server_at_connection(root.clone(), owner, |_, _| {});
    let foreign_server =
        start_server_at_connection(scratch("foreign-resource-surface"), foreign, |_, cmd| {
            cmd.env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        });
    let submit = |conversation: &str, command_id: &str| {
        let response = request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/conversations/{conversation}/turns"),
            None,
            &json!({
                "commandId":command_id,
                "message":"A resource launcher can open for this turn.",
                "conversation":{"allowCreate":true},
                "config":{"model":"gpt-4.1"},
            })
            .to_string(),
        );
        let result = json_response(&response, 200);
        result["data"]["turn"]["turnId"]
            .as_str()
            .unwrap_or_else(|| panic!("{result}"))
            .to_owned()
    };
    let conversation = "surface-conversation";
    let turn = submit(conversation, "surface-turn");
    let other_turn = submit("separate-surface-conversation", "other-surface-turn");
    let scope = format!("conversationId={conversation}&turnId={turn}");
    let providers = format!("{PROVIDERS}?{scope}");
    let resources = format!("{RESOURCES}?{scope}&provider=test");
    let get_status = |path: &str, status| {
        let response = get(server.address, path);
        assert!(
            response.contains("cache-control: private, no-store"),
            "{response}"
        );
        assert!(
            response.contains("x-content-type-options: nosniff"),
            "{response}"
        );
        json_response(&response, status)
    };
    assert_eq!(get_status(&providers, 200), json!({"providers": []}));
    assert_eq!(get_status(&resources, 503)["error"], "resource_unavailable");
    for path in [
        PROVIDERS.to_owned(),
        format!("{providers}&%74urnId={turn}"),
        format!("{providers}&owner=2"),
        format!("{PROVIDERS}?runId={turn}"),
        format!("{resources}&queue=short"),
        format!("{RESOURCES}?{scope}&provider=bad%2Fname"),
    ] {
        assert_eq!(get_status(&path, 400)["error"], "invalid_surface_query");
    }
    assert_eq!(
        get_status(
            &format!("{PROVIDERS}?conversationId={conversation}&turnId={other_turn}"),
            404
        )["error"],
        "not_found"
    );
    assert_eq!(
        get_status(
            &format!("{RESOURCES}?conversationId=missing&turnId={turn}&provider=test"),
            404
        )["error"],
        "not_found"
    );
    for path in [&providers, &resources] {
        json_response(&get(foreign_server.address, path), 401);
        json_response(
            &request_with_token(foreign_server.address, "GET", path, Some(OTHER_KEY)),
            404,
        );
    }
    let head = request(server.address, "HEAD", &providers);
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");

    let config = root.join("data/config/mcp_servers");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("2.json"), r#"{"compute":{"enabled":true}}"#).unwrap();
    assert_eq!(get_status(&providers, 200), json!({"providers": []}));
    std::fs::write(config.join("1.json"), r#"{"compute":{"enabled":true}}"#).unwrap();
    assert_eq!(get_status(&providers, 503)["error"], "resource_unavailable");
    assert_eq!(
        get_status(&format!("{resources}&connection=compute&queue=short"), 503)["error"],
        "resource_unavailable"
    );
    std::fs::write(config.join("1.json"), r#"{"compute":{"enabled":false}}"#).unwrap();
    assert_eq!(get_status(&providers, 200), json!({"providers": []}));
}
