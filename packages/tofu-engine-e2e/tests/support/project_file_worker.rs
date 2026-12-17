//! Exercise file grants through composed HTTP, the resident kernel, and Git.

use super::*;
use tofu_contracts::project_dispatch::result_revision;

#[test]
fn native_file_grant_runs_only_approved_tools_and_publishes_after_review() {
    let cases = [
        (true, ProjectSetup::Ordinary),
        (true, ProjectSetup::Plain),
        (true, ProjectSetup::Unborn),
        (true, ProjectSetup::Managed),
        (false, ProjectSetup::Ordinary),
        (false, ProjectSetup::Plain),
        (false, ProjectSetup::Unborn),
        (false, ProjectSetup::Managed),
    ];
    std::thread::scope(|scope| {
        let handles: Vec<_> = cases
            .into_iter()
            .map(|(sqlite, setup)| scope.spawn(move || exercise_file_grant(sqlite, setup)))
            .collect();
        for handle in handles {
            if let Err(payload) = handle.join() {
                std::panic::resume_unwind(payload);
            }
        }
    });
}

enum ProjectSetup {
    Ordinary,
    Plain,
    Unborn,
    Managed,
}

fn exercise_file_grant(sqlite: bool, setup: ProjectSetup) {
    const BRIEF: &str = "Write and deliver the approved file";
    const DOWNSTREAM: &str = "Read the delivered prerequisite result";
    const CONTENT: &str = "Native file-grant delivery\n";
    const REFERENCE: &str = "Source marked as a shared reference\n";
    const NEW_REFERENCE: &str = "Source discovered by the next preflight\n";
    const UPDATED_INPUT: &str = "User changes captured by the next file grant\n";
    const TOKEN: &str = "tofu_live_native_file_grant_fixture";
    const ENDPOINT: &str = "/api/v4/project/coordination/assignments";

    let root = unique_test_dir("native-file-grant");
    let project = root.join("project");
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
    };
    fs::write(project.join("readme.txt"), "Base\n").unwrap();
    let prepare = !matches!(setup, ProjectSetup::Ordinary);
    let already_managed = matches!(setup, ProjectSetup::Managed);
    let (read_path, read_text) = if already_managed {
        ("new-reference/note.txt", NEW_REFERENCE)
    } else {
        ("reference/note.txt", REFERENCE)
    };
    let file_rounds = if prepare { 3 } else { 2 };
    let file_calls = file_rounds - 1;
    if prepare {
        fs::write(project.join(".gitignore"), "reference/\n").unwrap();
        fs::create_dir(project.join("reference")).unwrap();
        fs::write(project.join("reference/note.txt"), REFERENCE).unwrap();
    }
    if !prepare {
        git(&["init", "-b", "main"]);
        git(&["config", "--local", "tofu.linearCheckpoint", "false"]);
        git(&["add", "--", "readme.txt"]);
        git(&["commit", "-m", "Base"]);
    }
    if matches!(setup, ProjectSetup::Unborn) {
        git(&["init", "-b", "personal"]);
        git(&["config", "--local", "user.name", "Fixture Owner"]);
    }
    if already_managed {
        use tofu_project::git_lanes_engine::{prepare_managed_folder, ManagedFolderOptions};
        prepare_managed_folder(
            &project,
            &ManagedFolderOptions {
                apply: true,
                ..Default::default()
            },
            || Ok(()),
        )
        .unwrap();
        fs::write(project.join("readme.txt"), UPDATED_INPUT).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(project.join(".git/info/exclude"))
            .unwrap()
            .write_all(b"new-reference/\n")
            .unwrap();
        fs::create_dir(project.join("new-reference")).unwrap();
        fs::write(project.join(read_path), read_text).unwrap();
    }

    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let command = |operation: &str, key: &str, value: Value| {
        client
            .command(operation, value.as_object(), Some(key), None)
            .unwrap_or_else(|error| panic!("{operation}: {} {}", error.code, error.message))
    };
    let now = now_unix_ms() as f64 / 1000.0;
    let credential = json!({"owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"file-grant-owner",
        "name":"owner","scopes":["chat"],"prefix":"tofu_live_","rate_limit_rpm":0,"rate_limit_tpd":0,
        "created_at":now,"secret_hash":format!("{:x}",sha2::Sha256::digest(TOKEN))});
    let key = format!(
        "{OWNER_ID}:{:x}",
        sha2::Sha256::digest(project.to_str().unwrap().as_bytes())
    );
    let binding = json!({
        "namespace":"project.coordination.binding.v1","key":key,"expected_version":0,
        "value":{"projectPath":project,"conversationId":"lead","revision":1,"availability":"available"}
    });
    if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "file-grant-owner",
            credential,
        );
        sqlite_fixture_command(
            &sidecar.backend,
            "record.put",
            "file-grant-binding",
            binding,
        );
    } else {
        command("credential.create", "file-grant-owner", credential);
        command("record.put", "file-grant-binding", binding);
    }
    for id in ["lead", "recipient", "downstream"] {
        command(
            "conversation.create",
            &format!("conv:{id}"),
            json!({
                "conv_id":id,"user_id":OWNER_ID,"settings":{"projectPath":project}
            }),
        );
    }
    let source = command(
        "turn.append_settled",
        "human-file-grant",
        json!({
            "conversation_id":"lead","user_id":OWNER_ID,"command_id":"human-file-grant",
            "actor":"human","kind":"input","projection":{"content":"Approve the file assignment"},"turn_id":"source"
        }),
    );

    let observed = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&observed);
    let provider = MockHttpServer::start(move |mut socket| {
        let input = read_http_post_json(&mut socket);
        let call = calls.fetch_add(1, Ordering::SeqCst);
        let messages = input["messages"].as_array().unwrap();
        let (chunk, finish) =
            if call == file_rounds {
                assert_eq!(messages[0], json!({"role":"user","content":DOWNSTREAM}));
                assert!(input["tools"].is_null() || input["tools"] == json!([]));
                (sse_text("Prerequisite received"), "stop")
            } else {
                assert_eq!(messages[0], json!({"role":"user","content":BRIEF}));
                let tools = input["tools"].as_array().unwrap();
                assert_eq!(tools.len(), file_calls);
                assert!(tools
                    .iter()
                    .any(|tool| tool["function"]["name"] == "write_file"));
                if prepare && call == 0 {
                    assert!(tools
                        .iter()
                        .any(|tool| tool["function"]["name"] == "read_files"));
                    let args = json!({"path":read_path}).to_string();
                    (
                        sse_tool_call("file-read", "read_files", &args),
                        "tool_calls",
                    )
                } else if call + 1 == file_rounds - 1 {
                    if prepare {
                        let numbered = format!("   1\t{read_text}[Showing lines 1-1 of 1]");
                        assert!(messages.iter().any(|message| message["role"] == "tool"
                            && message["tool_call_id"] == "file-read"
                            && message["content"] == numbered));
                    } else {
                        assert_eq!(messages.len(), 1);
                    }
                    let args = json!({"path":"deliver.txt","content":CONTENT}).to_string();
                    (
                        sse_tool_call("file-write", "write_file", &args),
                        "tool_calls",
                    )
                } else {
                    assert_eq!(call, file_rounds - 1);
                    assert!(messages.iter().any(|message| message["role"] == "tool"
                        && message["tool_call_id"] == "file-write"));
                    (sse_text("The approved file is ready"), "stop")
                }
            };
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &chunk).unwrap();
        sse_chunk(&mut socket, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n").unwrap();
        sse_chunk(&mut socket, &(sse_finish(finish) + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let provider_url = provider.base_url();
    let override_url = if let Some(sidecar) = &sidecar {
        seed_sql_fixture_model_route(&sidecar.backend, &root.join("data"), &provider_url);
        ""
    } else {
        &provider_url
    };
    let state = root.join("resident-state.json");
    let log = root.join("resident.stderr");
    let _child = ResidentChild::spawn_with_state(
        &storage,
        &root.join("data"),
        &root.join("control.json"),
        override_url,
        "file-grant-resident",
        log.clone(),
        Some(&state),
    );
    let http = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
    let grant = json!({
        "projectPath":project,"coordinatorId":"lead","recipientId":"recipient","brief":BRIEF,"model":"gpt-4.1",
        "authorizationSource":{"conversationId":"lead","turnId":"source",
            "projectionRevision":source["turn"]["projectionRevision"]},
        "budget":{"maxTokens":8192,"maxModelRequests":file_rounds,"deadline":now_unix_ms() as f64 / 1000.0 + 180.0},
        "profile":{"mode":"files","tools":if prepare { json!(["read_files","write_file"]) } else { json!(["write_file"]) },
            "readPaths":if prepare { json!(["deliver.txt",read_path]) } else { json!(["deliver.txt"]) },
            "writePaths":["deliver.txt"],"maxToolCalls":file_calls,"mcpServers":[]}
    });
    let response = http.request_with_auth(
        "POST",
        ENDPOINT,
        &format!("Authorization: Bearer {TOKEN}\r\nIdempotency-Key: file-grant"),
        Some(grant),
        &[200],
    );
    assert_eq!(response["data"]["dispatch"], "accepted", "{response}");
    let id = response["data"]["assignmentId"].as_str().unwrap();
    let attempt = response["data"]["execution"]["attemptId"].as_str().unwrap();
    let turn = response["data"]["execution"]["turnId"].as_str().unwrap();
    let task = format!("conversation-attempt:{attempt}");
    let terminal = wait_until("resident file assignment to settle", || {
        let job = read_worker_job(&client, &task);
        matches!(
            job["status"].as_str(),
            Some("failed" | "cancelled" | "succeeded")
        )
        .then_some(job)
    });
    assert_eq!(
        terminal["status"],
        "succeeded",
        "sqlite={sqlite} {terminal}\n{}",
        fs::read_to_string(log).unwrap_or_default()
    );
    assert_eq!(observed.load(Ordering::SeqCst), file_rounds);
    let storage_id = format!("{:x}", sha2::Sha256::digest(id));
    let grant_key = json!({"user_id":OWNER_ID,"project_path":project,
        "collection":"assignments","id":storage_id});
    let grant = client
        .query("project.dispatch.get", grant_key.as_object(), None, None)
        .unwrap();
    let row = &grant["value"]["record"];
    let model = row["modelAttempts"].as_array().unwrap();
    assert_eq!(model.len(), file_rounds);
    assert!(model.iter().all(|entry| entry["root_task_id"] == task
        && entry["phase"] == "settled"
        && entry["reported_tokens"] == 16));
    let tools = row["toolAttempts"].as_array().unwrap();
    assert_eq!(tools.len(), file_calls);
    assert!(tools
        .iter()
        .any(|entry| entry["tool_call_id"] == "file-write"));
    assert!(tools
        .iter()
        .all(|entry| entry["phase"] == "executor_returned"));
    if prepare {
        assert!(tools
            .iter()
            .any(|entry| entry["tool_call_id"] == "file-read"));
    }
    let result =
        result_revision(&read_turn_record(&client, OWNER_ID, "recipient", turn).unwrap()).unwrap();
    let workspace_key = json!({"user_id":OWNER_ID,"project_root":project,"task_id":task});
    let workspace = || {
        client
            .query(
                "integration.workspace.get",
                workspace_key.as_object(),
                None,
                None,
            )
            .unwrap()
    };
    let staged = workspace();
    assert_eq!(
        staged["origin"]["delivery"]["taskOutcome"], "completed",
        "{staged}"
    );
    let unbound_checkpoint = json!({"user_id":OWNER_ID,"project_root":project,"task_id":task,
        "base_sha":staged["base_sha"],"checkpoint_sha":staged["base_sha"],"workspace_witness":staged,
        "now":now_unix_ms() as f64 / 1000.0});
    let rejected = client
        .command(
            "integration.workspace.save_checkpoint",
            unbound_checkpoint.as_object(),
            Some("fixture-unbound-file-checkpoint"),
            None,
        )
        .unwrap_err();
    assert_eq!(rejected.code, "database_conflict");
    assert_eq!(workspace(), staged);
    let checkout = Path::new(staged["workspace_path"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(checkout.join("deliver.txt")).unwrap(),
        CONTENT
    );
    assert!(!project.join("deliver.txt").exists());
    if prepare {
        let manifest: Value =
            serde_json::from_slice(&fs::read(project.join(".git/tofu-managed.json")).unwrap())
                .unwrap();
        if already_managed {
            assert_ne!(manifest["baseline"], staged["base_sha"]);
            git(&[
                "merge-base",
                "--is-ancestor",
                manifest["baseline"].as_str().unwrap(),
                staged["base_sha"].as_str().unwrap(),
            ]);
            git(&[
                "diff",
                "--exit-code",
                staged["base_sha"].as_str().unwrap(),
                "--",
                "readme.txt",
            ]);
            assert_eq!(manifest["shared"], json!(["new-reference", "reference"]));
        } else {
            assert_eq!(manifest["baseline"], staged["base_sha"]);
            assert_eq!(manifest["shared"], json!(["reference"]));
        }
        assert!(project.join("AGENTS.md").is_file());
        assert_eq!(
            fs::read_to_string(project.join("readme.txt")).unwrap(),
            if already_managed {
                UPDATED_INPUT
            } else {
                "Base\n"
            },
        );
    }

    let downstream_request = json!({
        "projectPath":project,"coordinatorId":"lead","recipientId":"downstream",
        "brief":DOWNSTREAM,"model":"gpt-4.1",
        "authorizationSource":{"conversationId":"lead","turnId":"source",
            "projectionRevision":source["turn"]["projectionRevision"]},
        "budget":{"maxTokens":128,"maxModelRequests":1,"deadline":now_unix_ms() as f64 / 1000.0 + 180.0},
        "dependencies":[{"assignmentId":id,"grantRevision":1,"resultRevision":result,
            "checkpointSha":staged["checkpoint_sha"]}],
    });
    let grant_downstream = |key: &str, body: Value, status| {
        http.request_with_auth(
            "POST",
            ENDPOINT,
            &format!("Authorization: Bearer {TOKEN}\r\nIdempotency-Key: {key}"),
            Some(body),
            &[status],
        )
    };
    let downstream = grant_downstream("downstream", downstream_request.clone(), 200);
    assert_eq!(downstream["data"]["dispatch"], "deferred", "{downstream}");
    assert_eq!(
        downstream["data"]["dependencyStates"][0]["status"],
        "waiting_review"
    );
    let downstream_id = downstream["data"]["assignmentId"].as_str().unwrap();
    let dispatch_downstream = || {
        http.dispatch(
            TOKEN,
            project.to_str().unwrap(),
            "assignments",
            downstream_id,
            200,
        )
    };

    let publish_url = format!("{ENDPOINT}/publish");
    let publish = json!({"projectPath":project,"assignmentId":id,"expectedRevision":1,
        "resultRevision":result,"expectedCheckpointSha":staged["checkpoint_sha"]});
    http.request("POST", &publish_url, TOKEN, Some(publish.clone()), 409);
    http.request(
        "POST",
        &format!("{ENDPOINT}/review"),
        TOKEN,
        Some(json!({
            "projectPath":project,"assignmentId":id,"expectedRevision":1,
            "resultRevision":result,"decision":"accept","note":"Reviewed the isolated file"
        })),
        200,
    );
    let waiting = dispatch_downstream();
    assert_eq!(waiting["data"]["dispatch"], "deferred", "{waiting}");
    assert_eq!(
        waiting["data"]["dependencyStates"][0]["status"],
        "waiting_delivery"
    );
    assert_eq!(observed.load(Ordering::SeqCst), file_rounds);
    http.request("POST", &publish_url, TOKEN, Some(publish.clone()), 200);
    wait_until("reviewed file publication", || {
        let row = workspace();
        (row["origin"][tofu_contracts::assignment_publication::WORKSPACE_PUBLICATION_FIELD]
            ["phase"]
            == "delivered")
            .then_some(row)
    });
    assert_eq!(
        fs::read_to_string(project.join("deliver.txt")).unwrap(),
        CONTENT
    );
    let mut stale = downstream_request;
    stale["dependencies"][0]["checkpointSha"] = json!("0".repeat(40));
    let refused = grant_downstream("wrong-file-checkpoint", stale, 409);
    assert_eq!(refused["code"], "project_dispatch_refused");
    let admitted = dispatch_downstream();
    assert_eq!(admitted["data"]["dispatch"], "accepted", "{admitted}");
    assert_eq!(admitted["data"]["dependencyStates"][0]["status"], "ready");
    let child_attempt = admitted["data"]["execution"]["attemptId"].as_str().unwrap();
    let child_task = format!("conversation-attempt:{child_attempt}");
    let child_terminal = wait_until("dependent assignment to settle", || {
        let job = read_worker_job(&client, &child_task);
        matches!(
            job["status"].as_str(),
            Some("failed" | "cancelled" | "succeeded")
        )
        .then_some(job)
    });
    assert_eq!(child_terminal["status"], "succeeded", "{child_terminal}");
    http.request("POST", &publish_url, TOKEN, Some(publish), 200);
    assert_eq!(observed.load(Ordering::SeqCst), file_rounds + 1);
}
