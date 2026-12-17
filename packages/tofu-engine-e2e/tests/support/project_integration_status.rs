//! Real Git and storage evidence at the browser's integration endpoint.

use super::*;

const WRITER_TOKEN: &str = "tofu_live_integration_writer_fixture";
const READER_TOKEN: &str = "tofu_live_integration_status_fixture";

fn seed_integration_credentials(client: &StorageV2Client, sidecar: Option<&SqlSidecar>) {
    for (id, token, scope) in [
        ("integration-writer", WRITER_TOKEN, "chat"),
        ("integration-status-reader", READER_TOKEN, "conversations"),
    ] {
        let credential = json!({
            "owner_user_id": OWNER_ID, "tenant_id": "", "credential_id": id, "name": id,
            "scopes": [scope], "prefix": "tofu_live_", "rate_limit_rpm": 0, "rate_limit_tpd": 0,
            "created_at": now_unix_ms() as f64 / 1000.0,
            "secret_hash": format!("{:x}", sha2::Sha256::digest(token)),
        });
        if let Some(sidecar) = sidecar {
            sqlite_fixture_command(&sidecar.backend, "credential.create", id, credential);
        } else {
            client
                .command("credential.create", credential.as_object(), Some(id), None)
                .unwrap();
        }
    }
}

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
        let now = now_unix_ms() as f64 / 1000.0;
        seed_integration_credentials(&client, sidecar.as_ref());
        let http = ComposedHttp::start(&root, &storage);
        let register = "POST";
        let register_path = "/api/v4/project/integration/register";
        let writer_body = json!({"path":checkout,"workId":"work-one","workspacePath":writer,"title":"First workspace"});
        let denied = http.request(
            register,
            register_path,
            READER_TOKEN,
            Some(writer_body.clone()),
            403,
        );
        assert_eq!(denied["code"], "permission_denied");
        assert_eq!(denied["detail"], "Missing required scope: chat");
        let accepted = http.request(
            register,
            register_path,
            WRITER_TOKEN,
            Some(writer_body.clone()),
            200,
        );
        assert_eq!(accepted["data"]["baseSha"], head);
        assert_eq!(accepted["data"]["state"], "running");
        let mut canonical = writer_body.clone();
        canonical["workId"] = json!("canonical");
        canonical["workspacePath"] = json!(checkout);
        http.request(register, register_path, WRITER_TOKEN, Some(canonical), 400);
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
            WRITER_TOKEN,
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
            http.request(
                "POST",
                checkpoint_path,
                WRITER_TOKEN,
                Some(checkpoint_body),
                200
            )["data"],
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
            WRITER_TOKEN,
            Some(writer_body.clone()),
            200,
        );
        assert_eq!(replay["data"]["state"], "checkpointed");
        let status_path = format!(
            "/api/v4/project/integration/status?path={}",
            checkout.display()
        );
        let denied = http.request("GET", &status_path, WRITER_TOKEN, None, 403);
        assert_eq!(denied["code"], "permission_denied");
        assert_eq!(denied["detail"], "Missing required scope: conversations");
        let response = http.request("GET", &status_path, READER_TOKEN, None, 200);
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
        let discarded = http.request(
            "POST",
            discard_path,
            WRITER_TOKEN,
            Some(retire.clone()),
            200,
        );
        assert_eq!(discarded["data"]["state"], "discarded");
        assert_eq!(
            http.request("POST", discard_path, WRITER_TOKEN, Some(retire), 200)["data"],
            discarded["data"]
        );
        http.request(
            register,
            register_path,
            WRITER_TOKEN,
            Some(writer_body),
            409,
        );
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
                WRITER_TOKEN,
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
        let created = http.request("POST", create_path, WRITER_TOKEN, Some(fresh.clone()), 200);
        let created_path = Path::new(created["data"]["workspacePath"].as_str().unwrap());
        assert!(created_path.starts_with(root.join("data/integration/worktrees")));
        assert_eq!(created["data"]["baseSha"], candidate);
        assert_eq!(created["data"]["managed"], true);
        assert_eq!(
            fs::read_to_string(created_path.join("reviewed.txt")).unwrap(),
            "First candidate\n"
        );
        assert_eq!(
            http.request("POST", create_path, WRITER_TOKEN, Some(fresh), 200)["data"],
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
            WRITER_TOKEN,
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

#[test]
fn project_integration_submits_and_retries_real_verified_candidates() {
    for sqlite in [false, true] {
        let root = unique_test_dir("project-integration-queue");
        let source = root.join("project");
        let writer = root.join("writer");
        fs::create_dir(&source).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&source)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        git(&["commit", "--allow-empty", "-m", "Initial"]);
        let head = git(&["rev-parse", "HEAD"]);
        git(&[
            "worktree",
            "add",
            "--detach",
            writer.to_str().unwrap(),
            &head,
        ]);
        git(&[
            "config",
            "--local",
            "tofu.integrationTestCommand",
            "grep -qx 'pub const VALUE: i32 = 42;' '{workspace}/candidate.rs'",
        ]);
        fs::write(writer.join("candidate.rs"), "pub const VALUE: i32 = 42;\n").unwrap();

        let storage = root.join("storage.json");
        let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
        let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
        let client = if let Some(db) = &db {
            db.write_storage_config(&storage);
            db.client()
        } else {
            sidecar.as_ref().unwrap().client(&storage)
        };
        seed_integration_credentials(&client, sidecar.as_ref());
        let state = root.join("resident.json");
        let http = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
        let register_checker = |version: u64, argv: Value| {
            http.request(
                "POST",
                "/api/v4/project/brain/checkers/register",
                WRITER_TOKEN,
                Some(json!({"path":source,"definition":{
                    "checkerId":"candidate-policy","version":version,"label":"Candidate policy",
                    "argv":argv,"cwd":".","pathGlobs":["*"],"timeoutMs":5000,"enabled":true,
                }})),
                200,
            );
        };
        register_checker(1, json!(["false"]));
        http.request(
            "POST",
            "/api/v4/project/integration/register",
            WRITER_TOKEN,
            Some(json!({"path":source,"workId":"writer-1","workspacePath":writer})),
            200,
        );
        let workspace = json!({"path":source,"workId":"writer-1"});
        let scope = json!({"user_id":OWNER_ID,"project_root":source,"task_id":"writer-1"});
        let send = |action: &str, key: &str| {
            http.request_with_auth(
                "POST",
                &format!("/api/v4/project/integration/{action}"),
                &format!("Authorization: Bearer {WRITER_TOKEN}\r\nIdempotency-Key: {key}"),
                Some(workspace.clone()),
                &[200],
            )["data"]
                .clone()
        };
        let queued = send("submit", "fixture-submit");
        let checkpoint = queued["checkpointSha"].clone();
        assert_ne!(checkpoint, head);
        assert_eq!(queued["state"], "ready");
        assert_eq!(send("submit", "fixture-submit"), queued);
        assert_eq!(git(&["for-each-ref", "refs/tofu/candidate"]), "");
        let resident_log = root.join("resident.log");
        let resident = ResidentChild::spawn_with_state(
            &storage,
            &root.join("data"),
            &root.join("control.json"),
            "",
            "integration-queue",
            resident_log.clone(),
            Some(&state),
        );
        let row_at = |expected| {
            wait_until(expected, || {
                let row = client
                    .query("integration.workspace.get", scope.as_object(), None, None)
                    .unwrap();
                (row["state"] == expected).then_some(row)
            })
        };
        let refused = row_at("quarantined");
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("Registered project checkers failed: Candidate policy"),
            "{refused}"
        );
        assert_eq!(git(&["for-each-ref", "refs/tofu/candidate"]), "");
        assert_eq!(send("submit", "fixture-submit")["state"], "quarantined");
        let read_candidate = json!(["grep", "-qx", "pub const VALUE: i32 = 42;", "candidate.rs"]);
        register_checker(2, read_candidate.clone());
        let retried = send("retry", "fixture-retry");
        assert_ne!(retried["jobId"], queued["jobId"]);
        assert_eq!(send("retry", "fixture-retry")["jobId"], retried["jobId"]);
        let integrated = row_at("merged");
        let target = git(&["rev-parse", "refs/tofu/candidate"]);
        assert_eq!(integrated["candidate_sha"], target);
        assert_eq!(
            git(&["show", "refs/tofu/candidate:candidate.rs"]),
            "pub const VALUE: i32 = 42;"
        );
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
        assert_eq!(git(&["rev-parse", "refs/tofu/stable"]), head);
        assert!(!source.join("candidate.rs").exists());
        let receipt = &integrated["origin"]["acceptanceRecord"];
        assert_eq!(receipt["checkpointRevision"], checkpoint);
        assert_eq!(receipt["targetRevision"], target);
        assert_eq!(receipt["outcome"], "passed");
        assert_eq!(receipt["checks"][1]["outcome"], "passed");
        let status = http.request(
            "GET",
            &format!(
                "/api/v4/project/integration/status?path={}",
                source.display()
            ),
            READER_TOKEN,
            None,
            200,
        );
        assert_eq!(
            status["data"]["workspaces"][0]["acceptance"]["status"], "verified",
            "{status}"
        );
        assert_eq!(
            status["data"]["autorun"],
            true,
            "{}",
            fs::read_to_string(resident_log).unwrap()
        );
        assert_eq!(send("retry", "fixture-retry")["state"], "merged");
        let promote = |acknowledge, status| {
            http.request(
                "POST",
                "/api/v4/project/integration/promote",
                WRITER_TOKEN,
                Some(json!({"path":source,"acknowledgeHeadDivergence":acknowledge})),
                status,
            )
        };
        git(&[
            "config",
            "--local",
            "tofu.integrationStableTestCommand",
            "false",
        ]);
        promote(false, 409);
        assert_eq!(git(&["rev-parse", "refs/tofu/stable"]), head);
        git(&[
            "config",
            "--local",
            "tofu.integrationStableTestCommand",
            "true",
        ]);
        register_checker(
            3,
            json!(["git", "update-index", "--assume-unchanged", "candidate.rs"]),
        );
        let hidden = promote(false, 409);
        assert!(
            hidden
                .to_string()
                .contains("changed tracked candidate sources"),
            "{hidden}"
        );
        assert_eq!(git(&["rev-parse", "refs/tofu/stable"]), head);
        register_checker(4, read_candidate);
        fs::write(
            source.join("canonical.txt"),
            "independent canonical commit\n",
        )
        .unwrap();
        git(&["add", "--", "canonical.txt"]);
        git(&["commit", "-m", "Advance canonical HEAD independently"]);
        let canonical = git(&["rev-parse", "HEAD"]);
        promote(false, 409);
        assert_eq!(git(&["rev-parse", "refs/tofu/stable"]), head);
        let promoted = promote(true, 200);
        assert_eq!(promoted["data"]["headDiverged"], true);
        assert_eq!(promoted["data"]["stableSha"], target);
        assert_eq!(git(&["rev-parse", "HEAD"]), canonical);
        let reconcile = |status| {
            http.request(
                "POST",
                "/api/v4/project/integration/reconcile-head",
                WRITER_TOKEN,
                Some(json!({"path":source})),
                status,
            )
        };
        fs::write(source.join("untouched.txt"), "uncommitted canonical edit\n").unwrap();
        reconcile(409);
        assert_eq!(git(&["rev-parse", "refs/tofu/candidate"]), target);
        assert_eq!(
            fs::read_to_string(source.join("untouched.txt")).unwrap(),
            "uncommitted canonical edit\n"
        );
        fs::remove_file(source.join("untouched.txt")).unwrap();
        let reconciled = reconcile(200);
        assert_eq!(reconciled["data"]["changed"], true);
        assert_eq!(reconciled["data"]["mergeCommit"], true);
        let reconciled_sha = git(&["rev-parse", "refs/tofu/candidate"]);
        assert_eq!(reconciled["data"]["candidateSha"], reconciled_sha);
        assert_eq!(git(&["rev-parse", "refs/tofu/candidate^1"]), target);
        assert_eq!(git(&["rev-parse", "refs/tofu/candidate^2"]), canonical);
        assert_eq!(git(&["rev-parse", "refs/tofu/stable"]), target);
        assert_eq!(git(&["rev-parse", "HEAD"]), canonical);
        assert_eq!(reconcile(200)["data"]["headAlreadyContained"], true);
        assert_eq!(promote(false, 200)["data"]["stableSha"], reconciled_sha);
        assert_eq!(promote(false, 200)["data"]["changed"], false);
        assert_eq!(git(&["rev-parse", "HEAD"]), canonical);
        let proof: Value = serde_json::from_str(&git(&[
            "cat-file",
            "blob",
            "refs/tofu/integration-evidence/stable",
        ]))
        .unwrap();
        assert_eq!(proof["targetRevision"], reconciled_sha);
        assert_eq!(proof["checks"][1]["outcome"], "passed");
        resident.terminate_and_expect_clean_exit();
        assert_eq!(git(&["for-each-ref", "refs/tofu/integration-intents/"]), "");
        drop(http);
        drop(client);
        drop(sidecar);
        drop(db);
        fs::remove_dir_all(root).unwrap();
    }
}
