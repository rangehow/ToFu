use super::*;
use crate::engine::ports::ToolPort;
use crate::engine::types::ToolCall;

#[test]
fn domain_cli_payload_overrides_spoofed_identity_and_confines_paper_scaffold() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let mut port = ProductionToolPort::new(ws.clone(), 42, "task-host-1", None, None)
        .with_domain_cli(DomainCliPool::new());
    port.conversation_id = "conv-host-99".to_owned();

    // 1. Spoofed authority fields in model arguments MUST be unconditionally overwritten.
    let spoofed = json!({
        "title": "Legit Paper",
        "path": "draft",
        "workspace": "/etc",
        "owner_user_id": 9999,
        "conversation_id": "conv-victim",
        "task_id": "task-victim",
        "tool_name": "totally_different_tool",
    });
    let payload = port
        .prepare_domain_cli_payload(DomainKind::Paper, "paper_scaffold", &spoofed)
        .expect("confined draft path should pass");
    assert_eq!(payload["workspace"], json!(ws.to_string_lossy()));
    assert_eq!(payload["owner_user_id"], json!(42));
    assert_eq!(payload["conversation_id"], json!("conv-host-99"));
    assert_eq!(payload["task_id"], json!("task-host-1"));
    assert_eq!(payload["tool_name"], json!("paper_scaffold"));
    let confined_path = PathBuf::from(payload["path"].as_str().expect("confined path"));
    let canonical_ws = std::fs::canonicalize(&ws).unwrap();
    assert!(
        confined_path.starts_with(&canonical_ws),
        "paper_scaffold path must resolve inside workspace, got {}",
        confined_path.display()
    );

    // 2. Path escape via `paper_scaffold` MUST fail confinement (relative traversal & absolute).
    let cancel = CancelToken::new();
    for bad_path in ["../../etc/passwd", "/etc/passwd"] {
        let call = ToolCall {
            id: format!("scaff-{bad_path}"),
            name: "paper_scaffold".into(),
            arguments: json!({
                "title": "Escape",
                "path": bad_path,
                "owner_user_id": 1,
                "workspace": "/tmp",
            })
            .to_string(),
        };
        let run = port.run(&call, &cancel);
        assert!(
            matches!(
                run,
                ToolRun::Finished {
                    ref output,
                    is_error: true,
                } if output.contains("path confinement error for path")
            ),
            "paper_scaffold must reject escaping path {bad_path:?}, got {run:?}"
        );
    }

    // 3. Legitimate workspace-relative `paper_scaffold` path succeeds without writing to disk.
    let ok_call = ToolCall {
        id: "scaff-ok".into(),
        name: "paper_scaffold".into(),
        arguments: json!({
            "title": "Safe Paper",
            "path": "draft",
            "owner_user_id": 9999,
        })
        .to_string(),
    };
    let ok_run = port.run(&ok_call, &cancel);
    assert!(
        matches!(
            ok_run,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "confined paper_scaffold should succeed, got {ok_run:?}"
    );
    assert!(!ws.join("draft").exists());
}

#[test]
fn mcp_call_enforces_admission_on_inner_target_tool_and_server_rules() {
    let dir = tempfile::tempdir().unwrap();
    let mut port = ProductionToolPort::new(dir.path().to_path_buf(), 7, "task-mcp", None, None);
    port.disabled_tools.insert("mcp__alpha__delete".into());
    port.disabled_rules.push("mcp__beta__*".into());
    port.plan_mode_soft_revoked
        .insert("mcp__gamma__mutate".into());
    let cancel = CancelToken::new();

    // 1. Disabled exact tool via `name`.
    let disabled_call = ToolCall {
        id: "mcp-1".into(),
        name: "mcp_call".into(),
        arguments: json!({"name": "mcp__alpha__delete", "arguments": {}}).to_string(),
    };
    assert!(
        matches!(
            port.check_tool_admission(&disabled_call, &cancel),
            Some(ToolRun::RefusedBeforeEntry { ref reason }) if reason.contains("disabled_by_user")
        ),
        "mcp_call must enforce disabled_tools on inner name"
    );
    assert!(
        matches!(
            port.run(&disabled_call, &cancel),
            ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("disabled_by_user")
        ),
        "port.run must refuse disabled inner mcp_call before entering MCP host"
    );

    // 2. Disabled wildcard server rule via `tool` alias and via pre-parsed args.
    let rule_call = ToolCall {
        id: "mcp-2".into(),
        name: "mcp_call".into(),
        arguments: String::new(),
    };
    let parsed_rule_args = json!({"tool": "mcp__beta__write", "arguments": {}});
    let parsed_run =
        port.run_parsed_with_dedup(&rule_call, Some(&parsed_rule_args), false, &cancel);
    assert!(
        matches!(
            parsed_run,
            ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("disabled_by_user")
        ),
        "mcp_call with parsed_args must still enforce disabled_rules on inner tool, got {parsed_run:?}"
    );

    // 3. Plan-mode soft revocation on inner target.
    let plan_call = ToolCall {
        id: "mcp-3".into(),
        name: "mcp_call".into(),
        arguments: json!({"name": "mcp__gamma__mutate", "arguments": {}}).to_string(),
    };
    assert!(
        matches!(
            port.run(&plan_call, &cancel),
            ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("plan_mode_soft_revoked")
        ),
        "mcp_call must enforce plan_mode_soft_revoked on inner name"
    );

    // 4. Protocol action targeting a server matched by disabled_rules (`mcp__beta__*`).
    let proto_call = ToolCall {
        id: "mcp-4".into(),
        name: "mcp_call".into(),
        arguments: json!({"action": "read_resource", "server": "beta", "uri": "file:///x"})
            .to_string(),
    };
    assert!(
        matches!(
            port.run(&proto_call, &cancel),
            ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("disabled_by_user")
        ),
        "mcp_call protocol action must enforce server disabled_rules"
    );

    // 5. Allowed inner MCP tool passes admission (only fails later because no MCP client is attached).
    let allowed_call = ToolCall {
        id: "mcp-5".into(),
        name: "mcp_call".into(),
        arguments: json!({"name": "mcp__alpha__read", "arguments": {}}).to_string(),
    };
    assert!(port.check_tool_admission(&allowed_call, &cancel).is_none());
}

#[test]
fn read_only_write_refusal_blocks_move_file_aliases_and_v4a_patch_headers() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let worktree = repo.join("data").join("worktrees").join("asgn-w3a");
    let ro_sub = worktree.join("locked");
    std::fs::create_dir_all(worktree.join("src")).unwrap();
    std::fs::create_dir_all(&ro_sub).unwrap();
    std::fs::create_dir_all(repo.join("docs")).unwrap();
    std::fs::write(worktree.join("src/ok.txt"), "hello\n").unwrap();
    std::fs::write(ro_sub.join("secret.txt"), "immutable\n").unwrap();
    std::fs::write(repo.join("docs/ref.md"), "# Ref\n").unwrap();

    let port = ProductionToolPort::new(worktree.clone(), 1, "task-ro-w3a", None, None)
        .with_workspace_roots(vec![], vec![repo.clone(), ro_sub.clone()]);
    let cancel = CancelToken::new();

    // 1. `move_file` aliases (`from`/`to`, `src`/`dst`) targeting read-only sub-root MUST be refused.
    for args in [
        json!({"from": "locked/secret.txt", "to": "src/stolen.txt"}),
        json!({"from": "src/ok.txt", "to": "locked/overwrite.txt"}),
        json!({"src": "locked/secret.txt", "dst": "src/stolen2.txt"}),
        json!({"src": "src/ok.txt", "dst": "locked/overwrite2.txt"}),
    ] {
        let call = ToolCall {
            id: "mv-ro".into(),
            name: "move_file".into(),
            arguments: args.to_string(),
        };
        assert!(
            matches!(port.run(&call, &cancel), ToolRun::RefusedBeforeEntry { .. }),
            "move_file must refuse read-only alias args {args}"
        );
    }
    assert!(ro_sub.join("secret.txt").exists());
    assert!(worktree.join("src/ok.txt").exists());

    // 2. Codex V4A `apply_patch` headers (`Update File`, `Add File`, `Delete File`, `Move to`)
    //    AND unified diff `---` delete / `diff` alias targeting read-only sub-root MUST be refused.
    let v4a_cases = [
        "*** Begin Patch\n*** Update File: locked/secret.txt\n@@\n-immutable\n+pwned\n*** End Patch\n",
        "*** Begin Patch\n*** Add File: locked/new.txt\n+pwned\n*** End Patch\n",
        "*** Begin Patch\n*** Delete File: locked/secret.txt\n*** End Patch\n",
        "*** Begin Patch\n*** Update File: src/ok.txt\n*** Move to: locked/moved.txt\n@@\n-hello\n+hi\n*** End Patch\n",
        "--- a/locked/secret.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-immutable\n",
    ];
    for (idx, patch) in v4a_cases.iter().enumerate() {
        let key = if idx == v4a_cases.len() - 1 {
            "diff"
        } else {
            "patch"
        };
        let call = ToolCall {
            id: format!("patch-ro-{idx}"),
            name: "apply_patch".into(),
            arguments: json!({ key: patch }).to_string(),
        };
        assert!(
            matches!(port.run(&call, &cancel), ToolRun::RefusedBeforeEntry { .. }),
            "apply_patch case #{idx} must refuse read-only target"
        );
    }
    assert_eq!(
        std::fs::read_to_string(ro_sub.join("secret.txt")).unwrap(),
        "immutable\n"
    );

    // 3. Preserve `72b3851750` invariants: writable worktree V4A patch succeeds AND
    //    read-only cross-project inspection on `repo/docs/ref.md` still works!
    let ok_v4a =
        "*** Begin Patch\n*** Update File: src/ok.txt\n@@\n-hello\n+updated\n*** End Patch\n";
    let ok_patch_call = ToolCall {
        id: "patch-ok".into(),
        name: "apply_patch".into(),
        arguments: json!({"patch": ok_v4a}).to_string(),
    };
    assert!(matches!(
        port.run(&ok_patch_call, &cancel),
        ToolRun::Finished {
            is_error: false,
            ..
        }
    ));
    assert_eq!(
        std::fs::read_to_string(worktree.join("src/ok.txt")).unwrap(),
        "updated\n"
    );
    let ro_read_call = ToolCall {
        id: "read-ro".into(),
        name: "read_file".into(),
        arguments: json!({"path": repo.join("docs/ref.md").to_string_lossy()}).to_string(),
    };
    assert!(matches!(
        port.run(&ro_read_call, &cancel),
        ToolRun::Finished {
            ref output,
            is_error: false,
        } if output.contains("# Ref")
    ));
}

#[test]
fn execute_parallel_calls_handles_mixed_errors_and_respects_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
    let port = ProductionToolPort::new(dir.path().to_path_buf(), 1, "task-par", None, None);

    let batch = ToolCall {
        id: "exec-par".into(),
        name: "execute".into(),
        arguments: json!({
            "calls": [
                {"name": "read_file", "arguments": {"path": "a.txt"}},
                {"name": "read_file", "arguments": {"path": "missing.txt"}}
            ]
        })
        .to_string(),
    };
    let run = port.run(&batch, &CancelToken::new());
    let ToolRun::Finished { output, is_error } = run else {
        panic!("expected Finished for parallel batch, got {run:?}");
    };
    assert!(!is_error);
    let parsed: Value = serde_json::from_str(&output).expect("valid JSON payload");
    assert_eq!(parsed["execution"], json!("parallel"));
    assert_eq!(parsed["status"], json!("partial_error"));
    assert_eq!(parsed["results"].as_array().map(Vec::len), Some(2));

    let cancelled = CancelToken::new();
    cancelled.cancel("test_cancel");
    assert_eq!(
        port.run(&batch, &cancelled),
        ToolRun::Cancelled { entered: false }
    );
}

mod tenant_id_tests {
    use super::super::resource_tools::storage::tests::{
        seed_mount, EnvGuard, TestDb, MOUNT_ENV_LOCK,
    };
    use super::super::*;
    use crate::engine::ports::ToolPort;
    use crate::engine::types::ToolCall;
    use tofu_resource_fabric::mount_confinement::{
        MOUNT_FORBIDDEN_MULTITENANT_MSG, MOUNT_MULTITENANT_DISABLED_MSG, TENANT_MOUNTS_ROOT_ENV,
    };

    #[test]
    fn production_tool_port_enforces_tenant_id_without_working_files() {
        let _lock = MOUNT_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _g_data = EnvGuard::remove("TOFU_DATA_DIR");
        let _g_cfg = EnvGuard::remove("TOFU_CONFIG_DIR");
        let _g_logs = EnvGuard::remove("TOFU_LOGS_DIR");
        let _g_uploads = EnvGuard::remove("TOFU_UPLOADS_DIR");

        let db = TestDb::start("port-tenant", 7);
        let client = db.client();
        let data_dir = db.root.join("srv").join("data");
        let tenants = db.root.join("tenants");
        let my_drive = tenants.join("acme").join("u7").join("drive");
        let outside = db.root.join("outside");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&my_drive).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        seed_mount(&client, 7, "mine", &my_drive);
        seed_mount(&client, 7, "outside", &outside);

        let build_port = |tenant: Option<String>| {
            let mut port = ProductionToolPort::new(db.root.clone(), 7, "task-tenant", None, None)
                .with_storage(Arc::clone(&client), "conv-tenant")
                .with_data_root(data_dir.clone())
                .with_tenant_id(tenant);
            port.tool_schemas.insert(
                resource_tools::storage::NAME.into(),
                resource_tools::storage::schema(),
            );
            assert!(
                !port.has_working_facts(),
                "working_files must remain None in this test"
            );
            port
        };
        let call = |resource_id: &str| ToolCall {
            id: format!("call-{resource_id}"),
            name: resource_tools::storage::NAME.into(),
            arguments: json!({"resource_id": resource_id, "action": "list"}).to_string(),
        };
        let cancel = CancelToken::new();

        {
            let _unset = EnvGuard::remove(TENANT_MOUNTS_ROOT_ENV);
            let port = build_port(Some("  acme  ".into()));
            assert_eq!(port.tenant_id(), Some("acme"));
            let res = port.run(&call("mine"), &cancel);
            assert_eq!(
                res,
                ToolRun::RefusedBeforeEntry {
                    reason: MOUNT_MULTITENANT_DISABLED_MSG.into(),
                },
                "expected tenant confinement even when working_files is None, got {res:?}"
            );
        }

        let _set = EnvGuard::set(TENANT_MOUNTS_ROOT_ENV, &tenants);
        let scoped = build_port(Some("acme".into()));
        assert_eq!(
            scoped.run(&call("outside"), &cancel),
            ToolRun::RefusedBeforeEntry {
                reason: MOUNT_FORBIDDEN_MULTITENANT_MSG.into(),
            }
        );
        assert!(matches!(
            scoped.run(&call("mine"), &cancel),
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ));

        let personal = build_port(Some("   ".into()));
        assert_eq!(personal.tenant_id(), None);
        assert!(matches!(
            personal.run(&call("outside"), &cancel),
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ));
    }

    #[test]
    fn nested_writable_worktree_inside_read_only_parent_allows_writes_and_longest_prefix_reads() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let worktree = repo.join("data").join("worktrees").join("asgn-123");
        let ro_sub = worktree.join("vendor_locked");
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::create_dir_all(&ro_sub).unwrap();
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        std::fs::write(worktree.join("src/existing.rs"), "fn old() {}\n").unwrap();
        std::fs::write(repo.join("docs/guide.md"), "# Guide\n").unwrap();

        let port = ProductionToolPort::new(worktree.clone(), 1, "task-wt", None, None)
            .with_workspace_roots(vec![], vec![repo.clone(), ro_sub.clone()]);
        let cancel = CancelToken::new();

        // Relative and absolute writes to existing and NEW files inside the nested
        // writable worktree MUST NOT be refused by ancestor read-only root `repo`.
        assert_eq!(port.read_only_write_refusal(Some("src/existing.rs")), None);
        assert_eq!(port.read_only_write_refusal(Some("src/brand_new.rs")), None);
        assert_eq!(
            port.read_only_write_refusal(Some(&worktree.join("src/new_abs.rs").to_string_lossy())),
            None
        );

        // Writes outside the worktree (under parent read-only `repo`) MUST be refused.
        assert!(port
            .read_only_write_refusal(Some(&repo.join("docs/guide.md").to_string_lossy()))
            .is_some());
        assert!(port
            .read_only_write_refusal(Some(&repo.join("docs/new_doc.md").to_string_lossy()))
            .is_some());

        // A read-only sub-root MORE SPECIFIC than the writable worktree MUST still be refused.
        assert!(port
            .read_only_write_refusal(Some("vendor_locked/secret.txt"))
            .is_some());
        assert!(port
            .read_only_write_refusal(Some(&ro_sub.join("secret.txt").to_string_lossy()))
            .is_some());

        // End-to-end `write_file` and `edit_file` inside the nested writable worktree succeed.
        let write_call = ToolCall {
            id: "w-1".into(),
            name: "write_file".into(),
            arguments: json!({
                "path": "src/created.rs",
                "content": "pub fn created() -> u32 { 1 }\n",
            })
            .to_string(),
        };
        assert!(matches!(
            port.run(&write_call, &cancel),
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ));
        let edit_call = ToolCall {
            id: "e-1".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "src/created.rs",
                "target": "{ 1 }",
                "replacement": "{ 2 }",
            })
            .to_string(),
        };
        assert!(matches!(
            port.run(&edit_call, &cancel),
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ));
        assert!(std::fs::read_to_string(worktree.join("src/created.rs"))
            .unwrap()
            .contains("{ 2 }"));

        // End-to-end `write_file` targeting parent read-only repo is refused before entry.
        let ro_write = ToolCall {
            id: "w-ro".into(),
            name: "write_file".into(),
            arguments: json!({
                "path": repo.join("docs/mutated.md").to_string_lossy(),
                "content": "nope",
            })
            .to_string(),
        };
        assert!(matches!(
            port.run(&ro_write, &cancel),
            ToolRun::RefusedBeforeEntry { .. }
        ));

        // Longest-prefix read root resolution:
        // - Worker reading its own nested worktree resolves to `worktree`, not ancestor `repo`.
        assert_eq!(
            port.read_root_for_path(Some(&worktree.join("src/created.rs").to_string_lossy())),
            worktree
        );
        // - Worker reading ancestor `repo` resolves to `repo`.
        assert_eq!(
            port.read_root_for_path(Some(&repo.join("docs/guide.md").to_string_lossy())),
            repo
        );
        // - Coordinator anchored at `repo` with managed worker worktree in `read_only_roots`
        //   resolves reads inside the worker worktree to `worktree`.
        let coord_port = ProductionToolPort::new(repo.clone(), 1, "task-coord", None, None)
            .with_session_role(SessionRole::ProjectCoordinatorL1)
            .with_workspace_roots(vec![], vec![worktree.clone()]);
        assert_eq!(
            coord_port.read_root_for_path(Some(&worktree.join("src/created.rs").to_string_lossy())),
            worktree
        );
    }

    #[test]
    fn paper_verification_preflights_lead_before_figure_effects() {
        let dir = tempfile::tempdir().unwrap();
        let port = ProductionToolPort::new(dir.path().into(), 1, "paper", None, None)
            .with_session_role(SessionRole::ProjectCoordinatorL1);
        let call = ToolCall {
            id: "exec-paper".into(),
            name: "execute".into(),
            arguments: json!({"input": "return await tools.verifyPaper({project_dir: \"paper\", figures: [\"a.pdf\"], vision_models: [\"v\"], panel_models: [\"p\"], ac_model: \"a\"});"}).to_string(),
        };
        let ToolRun::Finished { output, .. } = port.run(&call, &CancelToken::new()) else {
            panic!("expected program result");
        };
        assert!(
            output.contains("Dispatch-only") && output.contains("paper_compile"),
            "{output}"
        );
        assert!(!output.contains("figure asset not found"));
    }

    #[test]
    fn nested_ask_human_inside_execute_is_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let gates = PendingHumanGateRegistry::new();
        let port =
            ProductionToolPort::new(dir.path().to_path_buf(), 1, "task-exec-gate", None, None)
                .with_session_role(SessionRole::AttendedCoordinator)
                .with_human_gates(gates);
        let cancel = CancelToken::new();

        let call = ToolCall {
            id: "exec-1".into(),
            name: "execute".into(),
            arguments: json!({
                "calls": [
                    {
                        "name": "ask_human",
                        "arguments": {
                            "question": "Should we proceed?",
                            "blocking": true
                        }
                    }
                ]
            })
            .to_string(),
        };
        let run = port.run(&call, &cancel);
        match run {
            ToolRun::Finished { output, .. } => {
                assert!(
                    output.contains("top-level `ask_human`")
                        || output.contains("blocking=false"),
                    "expected actionable refusal for nested ask_human inside execute, got: {output}"
                );
            }
            other => panic!("expected immediate refusal from nested ask_human, got {other:?}"),
        }
    }

    #[test]
    fn read_only_worker_wire_surface_and_admission_have_100_percent_parity() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Map::new();
        cfg.insert("sessionRole".into(), json!("task_worker_l2"));
        cfg.insert("workerReadOnly".into(), json!(true));
        cfg.insert(
            "_delegatedWorkerScope".into(),
            json!({
                "assignmentId": "asgn-ro-1",
                "parentConversationId": "conv-lead",
                "owner": 1,
                "readOnly": true,
            }),
        );
        // Simulate injected capability tools (both safe read-only web tools and
        // forbidden mutating/browser/resource/MCP tools).
        let catalog = surface::all_tool_specifications_ref();
        let mut initial_specs = vec![
            catalog["write_file"].clone(),
            catalog["edit_file"].clone(),
            catalog["run_command"].clone(),
            json!({"type": "function", "function": {"name": "web_search", "description": "Search", "parameters": {"type": "object"}}}),
            json!({"type": "function", "function": {"name": "web_fetch", "description": "Fetch", "parameters": {"type": "object"}}}),
            json!({"type": "function", "function": {"name": "browser_navigate", "description": "Nav", "parameters": {"type": "object"}}}),
            json!({"type": "function", "function": {"name": "resource_execute", "description": "Exec", "parameters": {"type": "object"}}}),
            json!({"type": "function", "function": {"name": "mcp__demo__write", "description": "MCP", "parameters": {"type": "object"}}}),
        ];
        let proj = crate::engine::agent_runner::resolve_turn_tool_surface_filtered(
            std::mem::take(&mut initial_specs),
            &surface::ToolSurfaceOptions {
                role: SessionRole::TaskWorkerL2,
                config: &cfg,
                ledger_active: true,
                can_write_worker: false,
                has_git_workspace: true,
                conversation_input_allowed: false,
                has_project_workspace: true,
                mcp_tools: &[],
            },
            surface::ToolProfile::Full,
            surface::SurfaceProfile::Headless,
            false,
            1,
            "worker-ro-1",
            0,
            None,
            &[],
            &[],
        );

        let port = ProductionToolPort::new(dir.path().to_path_buf(), 1, "task-ro-1", None, None)
            .with_session_role(SessionRole::TaskWorkerL2)
            .with_dag_read_only();
        let cancel = CancelToken::new();

        assert!(
            !proj.wire_tools.is_empty(),
            "read-only worker must advertise read-only wire tools"
        );
        for spec in proj.wire_tools.iter().chain(proj.executable_catalog.iter()) {
            let name = spec["function"]["name"].as_str().expect("tool name");
            let call = ToolCall {
                id: format!("chk-{name}"),
                name: name.to_owned(),
                arguments: "{}".into(),
            };
            assert!(
                port.check_tool_admission(&call, &cancel).is_none(),
                "advertised/executable read-only worker tool {name:?} MUST pass check_tool_admission"
            );
        }

        let all_names: std::collections::HashSet<&str> = proj
            .wire_tools
            .iter()
            .chain(proj.executable_catalog.iter())
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        for expected in [
            "read_file",
            "search_tools",
            "execute",
            "resource_brief",
            "repo_map",
            "code_symbols",
            "workspace_diff",
            "project_memory",
            "web_search",
            "web_fetch",
        ] {
            assert!(
                all_names.contains(expected),
                "read-only worker missing safe discovery/inspection tool {expected:?}"
            );
        }
        for forbidden in [
            "write_file",
            "edit_file",
            "run_command",
            "browser_navigate",
            "resource_execute",
            "mcp__demo__write",
        ] {
            assert!(
                !all_names.contains(forbidden),
                "read-only worker must NOT advertise {forbidden:?}"
            );
            let call = ToolCall {
                id: format!("deny-{forbidden}"),
                name: forbidden.to_owned(),
                arguments: "{}".into(),
            };
            assert!(
                port.check_tool_admission(&call, &cancel).is_some(),
                "read-only worker admission must refuse {forbidden:?}"
            );
        }

        // Nested mutating tool via `execute` MUST still be refused for read-only workers.
        let nested_write = ToolCall {
            id: "exec-write".into(),
            name: "execute".into(),
            arguments: json!({
                "calls": [{
                    "name": "write_file",
                    "arguments": {"path": "nope.txt", "content": "x"}
                }]
            })
            .to_string(),
        };
        let nested_out = port.run(&nested_write, &cancel);
        assert!(
            matches!(nested_out, ToolRun::Finished { ref output, .. } if output.contains("Read-only project worker tool scope")),
            "nested write_file inside execute must be refused for dag_read_only worker, got {nested_out:?}"
        );
        assert!(!dir.path().join("nope.txt").exists());
    }

    #[test]
    fn effective_search_catalog_fallback_excludes_coordinator_and_worker_tools_for_unspecified_role(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let port =
            ProductionToolPort::new(dir.path().to_path_buf(), 1, "task-fallback-1", None, None)
                .with_session_role(SessionRole::Unspecified);
        assert!(port.executable_catalog.is_empty());
        let catalog = port.effective_search_catalog();
        let names: std::collections::HashSet<&str> = catalog
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str())
            .collect();
        for forbidden in [
            "report_to_user",
            "update_task_progress",
            "delegate_project_work",
            "admit_dag",
            "topology_board",
            "watchdog_snapshot",
            "integration_checkpoint",
            "integration_submit",
        ] {
            assert!(
                !names.contains(forbidden),
                "Unspecified fallback search catalog must never leak {forbidden}"
            );
        }
        assert!(names.contains("read_file"));
        assert!(names.contains("inspect_image"));
    }
}
