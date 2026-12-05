//! Real Git and storage evidence at the browser's integration endpoint.

use super::*;

#[test]
fn project_integration_status_reads_owned_rows_and_git_facts() {
    for sqlite in [false, true] {
        let root = unique_test_dir("project-integration-status");
        let checkout = root.join("project");
        fs::create_dir(&checkout).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&checkout)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "user.name=ToFu fixture",
                    "-c",
                    "user.email=fixture@example.test",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        git(&["commit", "--allow-empty", "-m", "Initial checkpoint"]);
        let head = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/tofu/stable", &head]);
        fs::write(checkout.join("reviewed.txt"), "First candidate\n").unwrap();
        git(&["add", "--", "reviewed.txt"]);
        git(&["commit", "-m", "Candidate checkpoint"]);
        let candidate = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/tofu/candidate", &candidate]);
        let writer = root.join("writer\ncheckout");
        git(&[
            "worktree",
            "add",
            "--detach",
            writer.to_str().unwrap(),
            &head,
        ]);
        fs::write(checkout.join("local-note.txt"), "untracked local work").unwrap();
        fs::write(writer.join("writer-note.txt"), "untracked writer work").unwrap();

        let storage = root.join("storage.json");
        let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
        let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
        let client = if let Some(db) = &db {
            db.write_storage_config(&storage);
            db.client()
        } else {
            sidecar.as_ref().unwrap().client(&storage)
        };
        let seed = |operation: &str, command: &str, body: Value| {
            if let Some(sidecar) = &sidecar {
                sqlite_fixture_command(&sidecar.backend, operation, command, body);
            } else {
                client
                    .command(operation, body.as_object(), Some(command), None)
                    .unwrap();
            }
        };
        let now = now_unix_ms() as f64 / 1000.0;
        let token = "tofu_live_integration_status_fixture";
        seed(
            "credential.create",
            "integration-status-reader",
            json!({
                "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"integration-status-reader","name":"reader",
                "scopes":["chat"],"prefix":"tofu_live_","rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now,
                "secret_hash":format!("{:x}",sha2::Sha256::digest(token)),
            }),
        );
        let http = ComposedHttp::start(&root, &storage);
        let register = "POST";
        let register_path = "/api/v4/project/integration/register";
        let writer_body = json!({"path":checkout,"workId":"work-one","workspacePath":writer,"title":"First workspace"});
        let accepted = http.request(
            register,
            register_path,
            token,
            Some(writer_body.clone()),
            200,
        );
        assert_eq!(accepted["data"]["baseSha"], head);
        assert_eq!(accepted["data"]["state"], "running");
        let mut canonical = writer_body.clone();
        canonical["workId"] = json!("canonical");
        canonical["workspacePath"] = json!(checkout);
        http.request(register, register_path, token, Some(canonical), 400);
        let status_key = json!({"user_id":OWNER_ID,"project_root":checkout,"task_id":"work-one"});
        let previous = client
            .query(
                "integration.workspace.get",
                status_key.as_object(),
                None,
                None,
            )
            .unwrap();
        let checkpoint_path = "/api/v4/project/integration/checkpoint";
        let checkpoint_body = json!({"path":checkout,"workId":"work-one"});
        let captured = http.request(
            "POST",
            checkpoint_path,
            token,
            Some(checkpoint_body.clone()),
            200,
        );
        let checkpoint = captured["data"]["checkpointSha"].as_str().unwrap();
        assert_ne!(checkpoint, head);
        assert_ne!(checkpoint, candidate);
        assert_eq!(captured["data"]["baseSha"], head);
        let mut stale = status_key.as_object().unwrap().clone();
        stale.extend(json!({"base_sha":head,"checkpoint_sha":candidate,"workspace_witness":previous,"now":now})
            .as_object().unwrap().clone());
        let changed = client
            .command(
                "integration.workspace.save_checkpoint",
                Some(&stale),
                Some("stale-checkpoint"),
                None,
            )
            .unwrap_err();
        assert_eq!(changed.code, "database_conflict");
        assert_eq!(
            http.request("POST", checkpoint_path, token, Some(checkpoint_body), 200)["data"],
            captured["data"]
        );
        let marker = format!("{checkpoint}:writer-note.txt");
        assert_eq!(git(&["show", &marker]), "untracked writer work");
        assert_eq!(
            git(&["-C", writer.to_str().unwrap(), "rev-parse", "HEAD"]),
            head
        );
        assert_eq!(
            git(&["-C", writer.to_str().unwrap(), "ls-files", "--stage"]),
            ""
        );
        let forbidden = client
            .query(
                "integration.status",
                json!({
                    "user_id":OWNER_ID + 1,"project_root":checkout,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap_err();
        assert_eq!(forbidden.code, "database_forbidden");
        let replay = http.request(
            register,
            register_path,
            token,
            Some(writer_body.clone()),
            200,
        );
        assert_eq!(replay["data"]["state"], "checkpointed");
        let response = http.request(
            "GET",
            &format!(
                "/api/v4/project/integration/status?path={}",
                checkout.display()
            ),
            token,
            None,
            200,
        );
        let view = &response["data"];
        assert_eq!(view["repo"]["dirty"]["untracked"], 1, "{response}");
        assert_eq!(view["repo"]["canonicalClean"], false);
        assert_eq!(view["repo"]["unregisteredWorktreesCount"], 0);
        assert_eq!(view["refs"]["candidate"], candidate);
        assert_eq!(view["refs"]["stable"], head);
        assert_eq!(view["refs"]["candidateAheadStable"], 1);
        assert_eq!(view["counts"]["checkpointed"], 1);
        assert_eq!(view["workspaces"][0]["workId"], "work-one");
        assert_eq!(view["workspaces"][0]["checkpointSha"], checkpoint);
        assert_eq!(view["workspaces"][0]["dirty"]["untracked"], 1);
        assert_eq!(view["workspaces"][0]["diffstat"]["totalFiles"], 1);
        let discard_path = "/api/v4/project/integration/discard";
        let retire = json!({"path":checkout,"workId":"work-one"});
        let discarded = http.request("POST", discard_path, token, Some(retire.clone()), 200);
        assert_eq!(discarded["data"]["state"], "discarded");
        assert_eq!(
            http.request("POST", discard_path, token, Some(retire), 200)["data"],
            discarded["data"]
        );
        http.request(register, register_path, token, Some(writer_body), 409);
        let missing = root.join("missing");
        let locked = root.join("locked");
        for directory in [&missing, &locked] {
            git(&[
                "worktree",
                "add",
                "--detach",
                directory.to_str().unwrap(),
                &head,
            ]);
        }
        git(&["worktree", "lock", locked.to_str().unwrap()]);
        for directory in [&missing, &locked] {
            fs::remove_dir_all(directory).unwrap();
        }
        let inventory = git(&["worktree", "list", "--porcelain"]);
        assert!(inventory.contains(missing.to_str().unwrap()));
        assert!(inventory.contains(locked.to_str().unwrap()));
        for _ in 0..2 {
            http.request(
                "POST",
                "/api/v4/project/integration/prune",
                token,
                Some(json!({"path":checkout})),
                200,
            );
        }
        let inventory = git(&["worktree", "list", "--porcelain"]);
        assert!(!inventory.contains(missing.to_str().unwrap()));
        assert!(inventory.contains(locked.to_str().unwrap()));
        assert_eq!(git(&["rev-parse", "HEAD"]), candidate);
        assert_eq!(
            fs::read_to_string(writer.join("writer-note.txt")).unwrap(),
            "untracked writer work"
        );
        let create_path = "/api/v4/project/integration/create";
        let fresh = json!({"path":checkout,"workId":"fresh-writer","title":"New workspace"});
        let created = http.request("POST", create_path, token, Some(fresh.clone()), 200);
        let created_path = Path::new(created["data"]["workspacePath"].as_str().unwrap());
        assert!(created_path.starts_with(root.join("data/integration/worktrees")));
        assert_eq!(created["data"]["baseSha"], candidate);
        assert_eq!(created["data"]["managed"], true);
        assert_eq!(
            fs::read_to_string(created_path.join("reviewed.txt")).unwrap(),
            "First candidate\n"
        );
        assert_eq!(
            http.request("POST", create_path, token, Some(fresh), 200)["data"],
            created["data"]
        );

        // Simulate an exit after Git materialized the writer and before storage accepted it.
        let recover_key = format!("{:x}", sha2::Sha256::digest(b"recover-writer"));
        let intent = tofu_project::git_lanes_engine::create_integration_writer(
            &checkout,
            &root.join("data/integration/worktrees"),
            OWNER_ID as i64,
            &format!("recover-writer-{}", &recover_key[..10]),
        )
        .unwrap();
        let recovered_path = intent.checkout.clone();
        fs::write(
            recovered_path.join("preserved.txt"),
            "working bytes before registration",
        )
        .unwrap();
        drop(intent);
        let recovered = http.request(
            "POST",
            create_path,
            token,
            Some(json!({
                "path":checkout,"workId":"recover-writer","title":"Recovered workspace",
            })),
            200,
        );
        assert_eq!(recovered["data"]["workspacePath"], json!(recovered_path));
        assert_eq!(
            fs::read_to_string(recovered_path.join("preserved.txt")).unwrap(),
            "working bytes before registration"
        );
        drop(http);
        drop(client);
        drop(sidecar);
        drop(db);
        fs::remove_dir_all(root).unwrap();
    }
}
