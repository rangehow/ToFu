//! Recover an accepted file assignment from real Turn, Git and queue evidence.

use super::*;

#[test]
fn owner_publication_delivers_an_exact_reviewed_file_checkpoint() {
    use tofu_contracts::assignment_publication::{
        DeliveryMode, Progress, WorktreeReceipt, JOB_KIND, PROGRESS_FIELD,
        WORKSPACE_PUBLICATION_FIELD,
    };
    use tofu_contracts::integration_execution::IntegrationLease;
    use tofu_contracts::project_dispatch::result_revision;
    use tofu_core_rs::engine::events::Emitter;
    use tofu_core_rs::engine::storage_v2::complete_worker_job;

    for (sqlite, committed) in [(false, false), (false, true), (true, false), (true, true)] {
        let root = unique_test_dir("native-assignment-publication");
        let project = root.join("project");
        let writer = root.join("writer");
        fs::create_dir(&project).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&project)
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
        git(&[
            "config",
            "--local",
            "tofu.linearCheckpoint",
            if committed { "true" } else { "false" },
        ]);
        fs::write(project.join("readme.txt"), "Initial\n").unwrap();
        git(&["add", "--", "readme.txt"]);
        git(&["commit", "-m", "Initial"]);
        let base = git(&["rev-parse", "HEAD"]);
        let writer_path = writer.to_str().unwrap();
        git(&["worktree", "add", "--detach", writer_path, &base]);
        fs::write(writer.join("deliver.txt"), "Authorized file bytes\n").unwrap();
        git(&["-C", writer_path, "add", "--", "deliver.txt"]);
        git(&["-C", writer_path, "commit", "-m", "Reviewed changes"]);
        let checkpoint = git(&["-C", writer_path, "rev-parse", "HEAD"]);
        fs::write(project.join("readme.txt"), "Staged owner edit\n").unwrap();
        git(&["add", "--", "readme.txt"]);
        let index = fs::read(project.join(".git/index")).unwrap();

        let storage = root.join("storage.json");
        let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
        let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
        let client = if let Some(db) = &db {
            db.write_storage_config(&storage);
            db.client()
        } else {
            sidecar.as_ref().unwrap().client(&storage)
        };
        let command = |operation: &str, key: &str, payload: Value| {
            client
                .command(operation, payload.as_object(), Some(key), None)
                .unwrap_or_else(|error| panic!("{operation}: {} {}", error.code, error.message))
        };
        let token = "tofu_live_exact_assignment_publication";
        let now = now_unix_ms() as f64 / 1000.0;
        let credential = json!({"owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"publication-owner",
            "name":"owner","scopes":["chat"],"prefix":"tofu_live_","rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now,"secret_hash":format!("{:x}",sha2::Sha256::digest(token))});
        if let Some(sidecar) = &sidecar {
            sqlite_fixture_command(
                &sidecar.backend,
                "credential.create",
                "publication-owner",
                credential,
            );
        } else {
            command("credential.create", "publication-owner", credential);
        }
        let assignment = "file-assignment";
        let recipient = "file-recipient";
        let grant_revision = 1;
        let binding = json!({"version":1,"assignmentId":assignment,"owner":OWNER_ID,"projectPath":project,
            "recipientId":recipient,"revision":grant_revision,"tenant":null});
        let (turn, attempt, task) = enqueue_turn(
            &client,
            recipient,
            "Deliver a scoped file",
            json!({"model":"gpt-4.1","_projectDispatchAdmission":binding}),
            "file-executor",
        );
        let worker = "fixture-publication-executor";
        let job = claim_next_worker_job(
            &client,
            worker,
            &["conversation-attempt"],
            now_unix_ms(),
            60_000,
            "fixture-file-executor-claim",
        )
        .unwrap();
        assert_eq!(job["taskId"], task);
        let claim = WorkerClaim::from_job_document(&job, worker).unwrap();
        start_attempt(
            &client,
            OWNER_ID,
            &attempt,
            &task,
            &claim,
            None,
            "fixture-file-executor-start",
        )
        .unwrap();
        let running = read_turn_record(&client, OWNER_ID, recipient, &turn).unwrap();
        let base_revision = running["projectionRevision"].as_u64().unwrap();
        let mut emitter = Emitter::new(&task, &attempt);
        let done = emitter
            .emit("done", json!({"finishReason":"stop"}))
            .unwrap();
        command(
            "turn.event.record",
            "fixture-file-executor-finish",
            json!({
                "attempt_id":attempt,"task_id":task,"user_id":OWNER_ID,"worker_claim":claim.to_json(),
                "terminal":true,"status":"completed","event_type":"terminal_settlement","error":null,"now":now_unix_ms(),
                "settlement":{"outcome":"completed","cause":"provider_finished","resumeOptions":[]},
                "projection_patch":{"version":1,"baseRevision":base_revision,"targetRevision":base_revision+1,
                    "operations":[{"op":"set","path":[],"value":{"content":"Scoped file ready"}}]},
                "task_event":{"task_id":task,"sequence":1,"event":done,"user_id":OWNER_ID},
            }),
        );
        complete_worker_job(
            &client,
            &task,
            &claim,
            "succeeded",
            &task,
            json!({}),
            now_unix_ms(),
            "fixture-file-executor-finish-job",
        )
        .unwrap();
        let completed = read_turn_record(&client, OWNER_ID, recipient, &turn).unwrap();
        let result = result_revision(&completed).unwrap();

        command(
            "integration.workspace.register",
            "fixture-register-assignment-workspace",
            json!({
                "user_id":OWNER_ID,"project_root":project,"task_id":task,"title":"File delivery",
                "workspace_path":writer,"managed":false,"base_sha":base,"now":now,
                "origin_json":json!({"_projectDispatchAdmission":binding,"executionMode":"isolated-task",
                    "delivery":{"state":"blocked","taskOutcome":"completed","checkpointSha":checkpoint,
                        "executorTaskId":task,"reason":"project_publication_authority_missing"}}).to_string(),
            }),
        );
        command(
            "integration.workspace.save_checkpoint",
            "fixture-save-assignment-checkpoint",
            json!({
                "user_id":OWNER_ID,"project_root":project,"task_id":task,"checkpoint_sha":checkpoint,
                "base_sha":base,"now":now,
            }),
        );
        command(
            "project.dispatch.commit",
            "fixture-file-grant",
            json!({
                "user_id":OWNER_ID,"project_path":project,"head":{},"expected_revision":0,
                "changes":[{"collection":"assignments","id":assignment,"expected_version":0,"value":{
                    "id":assignment,"execution":{"attemptId":attempt,"turnId":turn,"taskId":task},
                    "modelAttempts":[],"toolAttempts":[],"review":null,"publication":null,
                    "grant":{"owner":OWNER_ID,"tenant":null,"subject":format!("user:{OWNER_ID}"),"revoked":false,
                        "revision":grant_revision,"bindingRevision":1,"createdAt":now,"lifecycleVersion":1},
                    "request":{"projectPath":project,"coordinatorId":"file-lead","recipientId":recipient,
                        "brief":"Deliver a scoped file","model":"gpt-4.1","profile":{"mode":"files",
                            "tools":["write_file"],"readPaths":["deliver.txt"],"writePaths":["deliver.txt"],
                            "maxToolCalls":1,"mcpServers":[]}}
                }}],
            }),
        );
        let http = ComposedHttp::start(&root, &storage);
        let url = "/api/v4/project/coordination/assignments/publish";
        let request = json!({"projectPath":project,"assignmentId":assignment,"expectedRevision":grant_revision,
            "resultRevision":result,"expectedCheckpointSha":checkpoint});
        http.request("POST", url, token, Some(request.clone()), 409);
        http.request(
            "POST",
            "/api/v4/project/coordination/assignments/review",
            token,
            Some(json!({
                "projectPath":project,"assignmentId":assignment,"expectedRevision":grant_revision,
                "resultRevision":result,"decision":"accept","note":"Exact reviewed checkpoint",
            })),
            200,
        );
        http.request("POST", url, token, Some(request.clone()), 200);
        assert!(!project.join("deliver.txt").exists());
        http.request("POST", url, token, Some(request.clone()), 200);
        let scope = json!({"user_id":OWNER_ID,"project_root":project,"task_id":task});
        let leased = claim_next_worker_job(
            &client,
            "stopped-publication-worker",
            &[JOB_KIND],
            now_unix_ms(),
            10_000,
            "fixture-publication-first-lease",
        )
        .unwrap();
        let stopped =
            WorkerClaim::from_job_document(&leased, "stopped-publication-worker").unwrap();
        let job_id = leased["taskId"].as_str().unwrap();
        let lease = IntegrationLease {
            job_id: job_id.to_owned(),
            worker_id: stopped.worker_id,
            token: stopped.fencing_token,
        };
        let phase = command(
            "integration.workspace.claim_next",
            "fixture-publication-begin",
            json!({
                "user_id":OWNER_ID,"now":now_unix_ms() as f64 / 1000.0,
                (PROGRESS_FIELD):Progress {lease:lease.clone(),receipt:None},
            }),
        );
        assert_eq!(
            phase["origin"][WORKSPACE_PUBLICATION_FIELD]["phase"],
            "applying"
        );
        http.request(
            "POST",
            "/api/v4/project/integration/discard",
            token,
            Some(json!({"path":project,"workId":task})),
            409,
        );
        let reference = job_id.split_once(':').unwrap().1;
        use tofu_project::git_landing_engine::publication::{
            deliver_assignment_delta, AssignmentDelta,
        };
        let effect = deliver_assignment_delta(
            &project,
            AssignmentDelta {
                base: &base,
                checkpoint: &checkpoint,
                delivery_id: reference,
                workspace: &phase,
            },
            |path| path == "deliver.txt",
            &Default::default(),
        )
        .unwrap();
        assert_eq!(effect["status"], "delivered", "{effect}");
        let mode = if committed {
            DeliveryMode::Committed
        } else {
            DeliveryMode::WorkingTree
        };
        assert_eq!(effect["mode"], json!(mode));
        let receipt_id = effect["commit"].as_str().unwrap();
        git(&[
            "config",
            "--local",
            "tofu.linearCheckpoint",
            if committed { "false" } else { "true" },
        ]);
        let before_receipt = client
            .query("integration.workspace.get", scope.as_object(), None, None)
            .unwrap();
        assert_eq!(
            before_receipt["origin"][WORKSPACE_PUBLICATION_FIELD]["phase"],
            "applying"
        );
        // The first lease ends after applying files and before acknowledging storage.
        let worker = ResidentChild::spawn(
            &storage,
            &root.join("data"),
            &root.join("control.json"),
            "",
            "file-publication-worker",
            root.join("resident.log"),
        );
        let settled = wait_until(
            "native file publication reaches the canonical checkout",
            || {
                let row = client
                    .query("integration.workspace.get", scope.as_object(), None, None)
                    .unwrap();
                (row["origin"][WORKSPACE_PUBLICATION_FIELD]["phase"] == "delivered").then_some(row)
            },
        );
        assert_eq!(
            settled["origin"][WORKSPACE_PUBLICATION_FIELD]["receipt"]["checkpoint"],
            checkpoint
        );
        assert_eq!(
            settled["origin"][WORKSPACE_PUBLICATION_FIELD]["receipt"]["commit"],
            receipt_id
        );
        let stale = json!({"user_id":OWNER_ID,"now":now_unix_ms() as f64 / 1000.0,
        (PROGRESS_FIELD):Progress{lease,receipt:Some(WorktreeReceipt {
            commit:receipt_id.to_owned(),head:base.clone(),checkpoint:checkpoint.clone(),mode,
        })}});
        let refusal = client
            .command(
                "integration.workspace.claim_next",
                stale.as_object(),
                Some("fixture-publication-stale-worker"),
                None,
            )
            .unwrap_err();
        assert_eq!(refusal.code, "database_conflict");
        eprintln!(
            "Assignment delivery Git witness uncompressed bytes: {}",
            git(&["cat-file", "-s", receipt_id])
        );
        assert_eq!(
            fs::read_to_string(project.join("deliver.txt")).unwrap(),
            "Authorized file bytes\n"
        );
        assert_eq!(git(&["show", ":readme.txt"]), "Staged owner edit");
        if committed {
            assert_eq!(
                settled["origin"]["delivery"]["publicationMode"],
                "committed"
            );
            assert_eq!(git(&["rev-parse", "HEAD"]), receipt_id);
            assert_eq!(git(&["show", "HEAD:deliver.txt"]), "Authorized file bytes");
            assert_eq!(git(&["diff", "--cached", "--name-only"]), "readme.txt");
            assert!(git(&["log", "-1", "--format=%B"]).contains("Tofu-Assignment: file-assignment"));
        } else {
            assert_eq!(
                settled["origin"]["delivery"]["publicationMode"],
                "working_tree"
            );
            assert_eq!(fs::read(project.join(".git/index")).unwrap(), index);
            assert_eq!(git(&["rev-parse", "HEAD"]), base);
        }
        fs::write(
            project.join("deliver.txt"),
            "Owner changed bytes after publication\n",
        )
        .unwrap();
        http.request("POST", url, token, Some(request), 200);
        assert_eq!(
            fs::read_to_string(project.join("deliver.txt")).unwrap(),
            "Owner changed bytes after publication\n"
        );
        worker.terminate_and_expect_clean_exit();
        drop(http);
        drop(client);
        drop(sidecar);
        drop(db);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn owner_revokes_unstarted_file_grant_tofudb() {
    owner_revokes_unstarted_file_grant(false);
}

#[test]
fn owner_revokes_unstarted_file_grant_sqlite() {
    owner_revokes_unstarted_file_grant(true);
}

fn owner_revokes_unstarted_file_grant(sqlite: bool) {
    const OWNER_TOKEN: &str = "tofu_live_unstarted_file_grant_owner";
    const TENANT_TOKEN: &str = "tofu_live_unstarted_file_grant_other_tenant";
    const REVOKE: &str = "/api/v4/project/coordination/assignments/revoke";
    let root = unique_test_dir("unstarted-file-grant-revoke");
    let project = root.join("project");
    fs::create_dir(&project).unwrap();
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
    for (name, tenant, token) in [
        ("unstarted-file-grant-owner", "", OWNER_TOKEN),
        ("unstarted-file-grant-tenant", "other-tenant", TENANT_TOKEN),
    ] {
        let payload = json!({
            "owner_user_id": OWNER_ID, "tenant_id": tenant, "credential_id": name,
            "name": name, "scopes": ["chat"], "prefix": "tofu_live_",
            "rate_limit_rpm": 0, "rate_limit_tpd": 0, "created_at": now,
            "secret_hash": format!("{:x}", sha2::Sha256::digest(token)),
        });
        if let Some(sidecar) = &sidecar {
            sqlite_fixture_command(&sidecar.backend, "credential.create", name, payload);
        } else {
            client
                .command("credential.create", payload.as_object(), Some(name), None)
                .unwrap();
        }
    }
    let id = "unstarted-file-grant";
    let assignment = json!({
        "id": id, "execution": null, "review": null, "publication": null,
        "modelAttempts": [], "toolAttempts": [],
        "grant": {
            "owner": OWNER_ID, "tenant": null, "subject": format!("user:{OWNER_ID}"),
            "revoked": false, "revision": 1, "bindingRevision": 1, "createdAt": now,
            "lifecycleVersion": 1,
        },
        "request": {
            "projectPath": project, "coordinatorId": "file-lead", "recipientId": "file-writer",
            "brief": "Deliver the approved, scoped file.", "model": "gpt-4.1",
            "profile": {
                "mode": "files", "tools": ["write_file"], "readPaths": ["deliver.txt"],
                "writePaths": ["deliver.txt"], "maxToolCalls": 1, "mcpServers": [],
            },
        },
    });
    let linked_effect_id = "file-grant-with-effect";
    let mut linked_effect = assignment.clone();
    linked_effect["id"] = json!(linked_effect_id);
    linked_effect["toolAttempts"] = json!([{"phase": "intent"}]);
    let seed = json!({
        "user_id": OWNER_ID, "project_path": project, "head": {}, "expected_revision": 0,
        "changes": [
            {"collection": "assignments", "id": id, "expected_version": 0, "value": assignment},
            {"collection": "assignments", "id": linked_effect_id, "expected_version": 0, "value": linked_effect},
        ],
    });
    client
        .command(
            "project.dispatch.commit",
            seed.as_object(),
            Some("seed-file-grant"),
            None,
        )
        .unwrap();
    let key = json!({
        "user_id": OWNER_ID, "project_path": project, "collection": "assignments", "id": id,
    });
    let read = || {
        client
            .query("project.dispatch.get", key.as_object(), None, None)
            .unwrap()
    };
    assert_eq!(read()["version"], 1);

    let app = ComposedHttp::start(&root, &storage);
    let request = json!({"projectPath": project, "assignmentId": id, "expectedRevision": 1});
    app.request("POST", REVOKE, TENANT_TOKEN, Some(request.clone()), 403);
    assert_eq!(read()["value"]["grant"]["revoked"], false);

    let existing_effect = json!({
        "projectPath": project, "assignmentId": linked_effect_id, "expectedRevision": 1,
    });
    app.request("POST", REVOKE, OWNER_TOKEN, Some(existing_effect), 501);
    let confirm_revoked = |response: Value| {
        assert_eq!(response["data"]["grantRevision"], 2);
        assert_eq!(response["data"]["revoked"], true);
        assert!(response["data"]["execution"].is_null());
    };
    thread::scope(|scope| {
        let concurrent =
            scope.spawn(|| app.request("POST", REVOKE, OWNER_TOKEN, Some(request.clone()), 200));
        confirm_revoked(app.request("POST", REVOKE, OWNER_TOKEN, Some(request.clone()), 200));
        confirm_revoked(concurrent.join().unwrap());
    });
    let revoked = read();
    assert_eq!(revoked["version"], 2);
    assert_eq!(revoked["value"]["grant"]["revoked"], true);
    assert_eq!(revoked["value"]["grant"]["revision"], 2);
    assert!(revoked["value"]["execution"].is_null());
    assert!(revoked["value"]["publication"].is_null());
    assert_eq!(revoked["value"]["request"], assignment["request"]);

    let wrong_revision = json!({"projectPath": project, "assignmentId": id, "expectedRevision": 2});
    app.request("POST", REVOKE, OWNER_TOKEN, Some(wrong_revision), 409);
    drop(app);
    let reopened = ComposedHttp::start(&root, &storage);
    confirm_revoked(reopened.request("POST", REVOKE, OWNER_TOKEN, Some(request), 200));
    assert_eq!(read(), revoked);

    drop(reopened);
    drop(client);
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}
