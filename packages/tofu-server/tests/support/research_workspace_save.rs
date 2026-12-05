//! Ordinary owner draft admission and revision fencing through the public Research endpoint.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_research::research::records_action::direction_read_candidates;

#[test]
fn sqlite_research_owner_draft_save_has_exact_revision_cas() {
    let root = scratch("sqlite-research-workspace-save");
    let sql = manual_compaction_sql::Sidecar::start(&root);
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |op, payload, id| sql.seed(op, payload, id),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_research_owner_draft_save_has_exact_revision_cas() {
    let root = scratch("tofudb-research-workspace-save");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    let fixture = root.join("workspace-save-authority.json");
    std::fs::write(&fixture, connection.to_string()).unwrap();
    let storage = tofu_front_host::storage_auth::open_storage_client(&fixture, 1).unwrap();
    verify(root, connection, |op, payload, id| {
        storage
            .command(op, payload.as_object(), Some(id), None)
            .unwrap()
    });
}

fn verify(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str) -> Value) {
    let sqlite = connection["backend"] == "sqlite";
    let frozen_hash = &direction_read_candidates("Frozen scope")[0].0;
    seed(
        "research.workspace.put",
        json!({
            "user_id":1,"paper_hash":frozen_hash,"lang":"en","expected_revision":0,"updated_at":1000,
            "workspace":{"hypothesis":"Frozen basis","runs":[{"id":"retained","status":"passed",
                "execution_status":"completed"}]},
        }),
        "existing-frozen-workspace",
    );
    let server = start_server_at_connection(root, connection, |_, _| {});
    let route = "/api/v4/research/workspace";
    let get = || {
        json_response(
            &request(
                server.address,
                "GET",
                &format!("{route}?direction=Draft%20scope"),
            ),
            200,
        )
    };
    let put = |revision: u64, workspace: Value| {
        request_with_body(
            server.address,
            "PUT",
            route,
            None,
            &json!({"direction":"Draft scope","lang":"en","expected_revision":revision,"workspace":workspace})
                .to_string(),
        )
    };

    let empty = get();
    assert_eq!(empty["data"]["workspace"]["revision"], 0);
    let mut draft = empty["data"]["workspace"].clone();
    draft["hypothesis"] = json!("An owned draft hypothesis");
    draft["manuscript"]["abstract"] = json!("A working abstract");
    let saved = json_response(&put(0, draft), 200);
    assert_eq!(saved["data"]["workspace"]["revision"], 1);
    assert_eq!(
        saved["data"]["workspace"]["hypothesis"],
        "An owned draft hypothesis"
    );
    assert_eq!(
        saved["data"]["workspace"]["manuscript"]["abstract"],
        "A working abstract"
    );
    assert!(saved["data"]["readiness"]["gates"].is_array());
    assert_eq!(get()["data"], saved["data"]);
    let stale = json_response(&put(0, json!({"hypothesis":"Stale draft"})), 409);
    assert_eq!(stale["code"], "research_workspace_stale");
    assert_eq!(get()["data"], saved["data"]);

    // Protected artifacts, selection and receipts cannot be introduced via a text save.
    for forged in [
        json!({"selected_idea_id":"forged","selected_idea_source_task_id":"foreign"}),
        json!({"source_files":[{"path":"paper.tex","content":"unadmitted source"}]}),
        json!({"compilation":{"status":"passing","build":{"artifact_ref":"foreign"}}}),
        json!({"runs":[{"id":"fabricated","execution_status":"completed","status":"passed"}]}),
        json!({"history":{"head":"0".repeat(64),"count":1}}),
    ] {
        json_response(&put(1, forged), 400);
        assert_eq!(get()["data"], saved["data"]);
    }

    let (left, right) = thread::scope(|scope| {
        let left = scope.spawn(|| put(1, json!({"hypothesis":"Left revision candidate"})));
        let right = scope.spawn(|| put(1, json!({"hypothesis":"Right revision candidate"})));
        (left.join().unwrap(), right.join().unwrap())
    });
    let (winner, loser) = if left.starts_with("HTTP/1.1 200 ") {
        (left, right)
    } else {
        (right, left)
    };
    let winner = json_response(&winner, 200);
    let loser = json_response(&loser, 409);
    assert_eq!(loser["code"], "research_workspace_stale");
    assert_eq!(winner["data"]["workspace"]["revision"], 2);
    assert_eq!(get()["data"], winner["data"]);

    let frozen_route = format!("{route}?direction=Frozen%20scope");
    let frozen = || json_response(&request(server.address, "GET", &frozen_route), 200);
    let before = frozen()["data"].clone();
    assert_eq!(before["workspace"]["runs"][0]["id"], "retained");
    let frozen_edit = json!({"direction":"Frozen scope","lang":"en","expected_revision":1,
        "workspace":{"hypothesis":"Would replace frozen basis"}});
    let refused = json_response(
        &request_with_body(server.address, "PUT", route, None, &frozen_edit.to_string()),
        501,
    );
    assert_eq!(refused["code"], "research_workspace_workflow_required");
    assert_eq!(frozen()["data"], before);

    if sqlite {
        let config = server
            .data_dir
            .parent()
            .unwrap()
            .join("storage-connection.json");
        let storage = tofu_front_host::storage_auth::open_storage_client(&config, 1).unwrap();
        storage.install_credential_redaction(&server.data_dir);
        let mut next = winner["data"]["workspace"].clone();
        next["revision"] = json!(3);
        next["hypothesis"] = json!("Bypass draft validation");
        let hash = &direction_read_candidates("Draft scope")[0].0;
        let packet = json!({
            "user_id":1,"paper_hash":hash,"lang":"en","expected_revision":2,
            "workspace":next,"updated_at":next["updated_at"],
        });
        let mut settlement = packet.clone();
        settlement["analysis_settlement"] = json!({});
        let mut wrong_owner = packet;
        wrong_owner["user_id"] = json!(2);
        for (id, body) in [
            ("forged-settlement", settlement),
            ("wrong-owner", wrong_owner),
        ] {
            let error = storage
                .command("research.workspace.put", body.as_object(), Some(id), None)
                .unwrap_err();
            assert_eq!(error.code, "database_forbidden");
        }
        assert_eq!(get()["data"], winner["data"]);
    }
}
