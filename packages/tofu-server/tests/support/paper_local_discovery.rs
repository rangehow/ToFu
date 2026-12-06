//! Local paper discovery remains available with MCP settings enabled.
use super::knowledge_batch_upload::json_response;
use super::swarm_dispatch::connect_authority;
use super::*;
use sha2::{Digest, Sha256};

const DISCOVER: &str = "/api/v4/paper/documents/discover";

#[test]
fn sqlite_paper_discovery_keeps_local_paths_with_mcp_enabled() {
    verify(true);
}

#[test]
#[ignore = "requires the standalone TofuDB authority"]
fn tofudb_paper_discovery_keeps_local_paths_with_mcp_enabled() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("paper-local-discovery");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let mut connection = json!({"host":"127.0.0.1","token":TOKEN,"ownerId":1});
    if let Some(sql) = &sql {
        connection["port"] = json!(sql.authority.port);
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["port"] = json!(native.as_ref().unwrap().address.port());
        connection["tenantId"] = json!(1);
    }
    let client = connect_authority(&root, &connection);
    let project = root.join("paper");
    std::fs::create_dir(&project).unwrap();
    let tex = project.join("main.tex");
    let tex_body = br"\documentclass{article}
\begin{document}
Paper discovery fixture.
\end{document}
";
    std::fs::write(&tex, tex_body).unwrap();
    for (id, enabled) in [
        ("paper-mcp-off", Some(false)),
        ("paper-mcp-on", Some(true)),
        ("paper-mcp-default", None),
    ] {
        let mut settings = json!({"projectPath":project});
        if let Some(enabled) = enabled {
            settings["mcpEnabled"] = json!(enabled);
        }
        client
            .command(
                "conversation.create",
                json!({"conv_id":id,"user_id":1,"settings":settings}).as_object(),
                Some(id),
                None,
            )
            .unwrap();
    }
    let bearer = "tofu_live_paper_local_discovery_fixture";
    let foreign_bearer = "tofu_live_paper_same_owner_foreign_tenant";
    let tenant_key = json!({
        "credential_id":"paper-foreign-tenant","owner_user_id":1,"tenant_id":"2",
        "name":"paper-foreign-tenant","prefix":"tofu_live_",
        "secret_hash":format!("{:x}", Sha256::digest(foreign_bearer)),
        "scopes":["tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
    });
    if let Some(sql) = &sql {
        sql.seed("credential.create", tenant_key, "paper-foreign-tenant");
    } else {
        client
            .command(
                "credential.create",
                tenant_key.as_object(),
                Some("paper-foreign-tenant"),
                None,
            )
            .unwrap();
    }
    let credential = json!({
        "credential_id":"paper-local-discovery","owner_user_id":1,"name":"paper-local-discovery",
        "prefix":"tofu_live_","secret_hash":format!("{:x}", Sha256::digest(bearer)),
        "scopes":["tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
    });
    if let Some(sql) = &sql {
        sql.seed("credential.create", credential, "paper-local-discovery");
    } else {
        client
            .command(
                "credential.create",
                credential.as_object(),
                Some("paper-local-discovery"),
                None,
            )
            .unwrap();
    }
    let paper_source = json!({
        "source":"local","project_root":project,"path":"main.tex",
        "main_file":"main.tex","label":"main.tex"
    });
    let register = json!({"user_id":1,"source":paper_source});
    let registered = if let Some(sql) = &sql {
        sql.seed(
            "paper.document.register",
            register,
            "register-paper-fixture",
        )
    } else {
        client
            .command(
                "paper.document.register",
                register.as_object(),
                Some("register-paper-fixture"),
                None,
            )
            .unwrap()
    };
    let document_id = registered["document_id"]
        .as_str()
        .expect("registered paper identity");
    if sqlite {
        let owned = client
            .query(
                "paper.document.resolve",
                json!({"sources":[paper_source]}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(owned, json!([document_id]));
        for payload in [
            json!({"user_id":2,"sources":[paper_source]}),
            json!({"user_id":1,"tenant_id":"2","sources":[paper_source]}),
            json!({"user_id":null,"sources":[paper_source]}),
        ] {
            let denied = client
                .query("paper.document.resolve", payload.as_object(), None, None)
                .unwrap_err();
            assert_eq!(denied.code, "database_forbidden", "{payload}");
        }
    }
    let server = start_server_at_connection(root.clone(), connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_AUTH_MODE", "private")
            .env_remove("TOFU_PROJECT_PATH");
    });
    let discover = |payload: Value| {
        request_with_body(
            server.address,
            "POST",
            DISCOVER,
            Some(bearer),
            &payload.to_string(),
        )
    };
    for id in ["paper-mcp-off", "paper-mcp-on", "paper-mcp-default"] {
        let result = json_response(&discover(json!({"conv_id":id})), 200);
        let data = &result["data"];
        assert_eq!(data["overleaf_servers"], json!([]));
        assert_eq!(data["diagnostics"], json!([]));
        assert_eq!(data["documents"].as_array().unwrap().len(), 1);
        assert_eq!(data["documents"][0]["source"], "local");
        assert_eq!(data["documents"][0]["path"], "main.tex");
        assert_eq!(data["documents"][0]["document_id"], document_id);
        assert_eq!(data["selected"], data["documents"][0]);
    }
    let unrelated = root.join("unrelated");
    std::fs::create_dir(&unrelated).unwrap();
    let outside = discover(json!({"conv_id":"paper-mcp-on","project_root":unrelated}));
    assert_eq!(json_response(&outside, 400)["code"], "project_root");
    assert_eq!(std::fs::read(tex).unwrap(), tex_body);
    let metadata = client
        .query(
            "conversation.get",
            json!({"conv_id":"paper-mcp-on","user_id":1}).as_object(),
            None,
            None,
        )
        .unwrap();
    let settings = metadata
        .get("metadata")
        .unwrap_or(&metadata)
        .get("settings")
        .unwrap();
    assert_eq!(settings["mcpEnabled"], true);
    assert!(settings.get("paperDocument").is_none());
    std::fs::write(project.join("second.tex"), tex_body).unwrap();
    if sqlite {
        let ordinary = json!({
            "source":"local","project_root":project,"path":"second.tex",
            "main_file":"second.tex","label":"second.tex"
        });
        for (key, payload, expected) in [
            (
                "foreign",
                json!({"user_id":2,"source":ordinary}),
                "database_forbidden",
            ),
            (
                "tenant",
                json!({"user_id":1,"tenant_id":"2","source":ordinary}),
                "database_forbidden",
            ),
            (
                "remote",
                json!({"user_id":1,"source":{"source":"overleaf"}}),
                "database_unsupported",
            ),
        ] {
            let denied = client
                .command(
                    "paper.document.register",
                    payload.as_object(),
                    Some(key),
                    None,
                )
                .unwrap_err();
            assert_eq!(denied.code, expected, "{key}");
        }
        let unregistered = client
            .query(
                "paper.document.resolve",
                json!({"sources":[ordinary]}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(unregistered, json!([null]));
    }
    let select = |project_root: &Path, file: &str| {
        request_with_body(
            server.address,
            "POST",
            "/api/v4/paper/documents/select",
            Some(bearer),
            &json!({"conv_id":"paper-mcp-on","project_root":project_root,"path":file}).to_string(),
        )
    };
    let refused = select(&unrelated, "second.tex");
    assert_eq!(json_response(&refused, 400)["code"], "project_root");
    let mut tenant_cases = vec![
        (DISCOVER, json!({"conv_id":"paper-mcp-on"})),
        (
            "/api/v4/paper/documents/select",
            json!({
                "conv_id":"paper-mcp-on","project_root":project,"path":"second.tex"
            }),
        ),
    ];
    if !sqlite {
        tenant_cases.push((
            "/api/v4/paper/documents/open",
            json!({"conv_id":"paper-mcp-on","document_id":document_id}),
        ));
    }
    let rejected: Vec<_> = tenant_cases
        .iter()
        .map(|(route, arguments)| {
            let response = request_with_body(
                server.address,
                "POST",
                route,
                Some(foreign_bearer),
                &arguments.to_string(),
            );
            (route, response)
        })
        .collect();
    for (route, response) in &rejected {
        eprintln!("{route}: {}", response.lines().next().unwrap_or_default());
    }
    for (route, response) in &rejected {
        assert_eq!(
            json_response(response, 404)["code"],
            "document_not_found",
            "{route}"
        );
    }
    let unchanged = client
        .query(
            "conversation.get",
            json!({"conv_id":"paper-mcp-on","user_id":1}).as_object(),
            None,
            None,
        )
        .unwrap();
    let still_unselected = unchanged
        .get("metadata")
        .unwrap_or(&unchanged)
        .get("settings")
        .unwrap();
    assert!(still_unselected.get("paperDocument").is_none());
    let picked = json_response(&select(&project, "second.tex"), 200);
    let selected = &picked["data"]["selected"];
    let selected_id = selected["document_id"]
        .as_str()
        .expect("selected paper identity");
    assert_eq!(selected_id.len(), 64);
    assert_ne!(selected_id, document_id);
    assert_eq!(selected["main_file"], "second.tex");
    let again = json_response(&select(&project, "second.tex"), 200);
    assert_eq!(&again["data"]["selected"], selected);
    let found = json_response(&discover(json!({"conv_id":"paper-mcp-on"})), 200);
    assert_eq!(&found["data"]["selected"], selected);
    assert_eq!(found["data"]["documents"].as_array().unwrap().len(), 2);
    let stored = client
        .query(
            "conversation.get",
            json!({"conv_id":"paper-mcp-on","user_id":1}).as_object(),
            None,
            None,
        )
        .unwrap();
    let settings = stored
        .get("metadata")
        .unwrap_or(&stored)
        .get("settings")
        .unwrap();
    assert_eq!(&settings["paperDocument"], selected);
    assert_eq!(settings["mcpEnabled"], true);
    assert_eq!(settings["projectPath"], json!(project));
}
