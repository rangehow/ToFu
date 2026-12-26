use super::*;
use serde_json::json;

fn opencode_worker_config(extra: Value) -> Map<String, Value> {
    let mut config = Map::new();
    config.insert("model".into(), json!("opencode/minimax-m2.5-free"));
    config.insert("sessionRole".into(), json!("task_worker_l2"));
    config.insert(
        "externalRuntime".into(),
        json!({"runtime": "opencode_acp", "subscription": "opencode"}),
    );
    config.insert(
        "_delegatedWorkerScope".into(),
        json!({
            "owner": 1,
            "assignmentId": "asgn-test",
            "parentConversationId": "parent-conv",
            "readOnly": false,
        }),
    );
    if let Some(obj) = extra.as_object() {
        for (k, v) in obj {
            config.insert(k.clone(), v.clone());
        }
    }
    config
}

#[test]
fn unadmitted_opencode_selection_fails_over_to_admitted_native_route_without_admission_terminal() {
    let config = opencode_worker_config(json!({
        "nativeFallbackModel": "deepseek-v4.1-flash-1214",
        "workClass": "standard_coding",
        "autoFallbackOnFreeFailure": true,
    }));
    let config_value = Value::Object(config.clone());
    assert!(
        antigravity::selected(&config_value),
        "fixture must select OpenCode ACP"
    );

    let outcome = external_runtime_admission_failover(&config, false, |_| true);
    assert_eq!(
        outcome.terminal_error_code(),
        None,
        "admission failure with an available native candidate must not settle external_runtime_admission_required"
    );
    let ExternalAdmissionFailover::ContinueNative { model, trail } = outcome else {
        panic!("expected ContinueNative failover, got {outcome:?}");
    };
    assert_eq!(model, "deepseek-v4.1-flash-1214");
    assert!(trail
        .iter()
        .any(|entry| entry["code"] == json!("external_runtime_admission_required")));

    let mut attempt_config = config;
    let chosen = apply_native_supply_failover(&mut attempt_config, model, trail, "");
    let rewritten = Value::Object(attempt_config);
    assert_eq!(chosen, "deepseek-v4.1-flash-1214");
    assert_eq!(rewritten["model"], json!("deepseek-v4.1-flash-1214"));
    assert!(
        rewritten.get("externalRuntime").is_none(),
        "native continuation must clear externalRuntime: {rewritten}"
    );
    assert!(
        !antigravity::selected(&rewritten),
        "rewritten config must execute through the native route, not the unadmitted external runtime"
    );
    assert_eq!(
        rewritten["_freeSupplyFailover"]["trail"][0]["code"],
        json!("external_runtime_admission_required")
    );
}

#[test]
fn unadmitted_external_runtime_skips_cooled_native_fallback_candidate() {
    let config = opencode_worker_config(json!({
        "nativeFallbackModel": "cooled-model",
        "nativeFallbackModels": ["cooled-model", "healthy-model"],
    }));
    let outcome = external_runtime_admission_failover(&config, false, |m| m != "cooled-model");
    let ExternalAdmissionFailover::ContinueNative { model, trail } = outcome else {
        panic!("expected ContinueNative, got {outcome:?}");
    };
    assert_eq!(
        model, "healthy-model",
        "must not fall over to a cooled/rate-limited model"
    );
    assert!(trail
        .iter()
        .any(|entry| entry["code"] == json!("external_runtime_admission_required")));
}

#[test]
fn unadmitted_opencode_selection_without_native_candidate_fails_explicitly() {
    let config = opencode_worker_config(json!({}));
    let outcome = external_runtime_admission_failover(&config, false, |_| true);
    assert_eq!(
        outcome,
        ExternalAdmissionFailover::Refused {
            error_code: "external_runtime_admission_required"
        }
    );
    assert_eq!(
        outcome.terminal_error_code(),
        Some("external_runtime_admission_required")
    );
}

#[test]
fn admitted_external_runtime_is_left_unchanged() {
    let config = opencode_worker_config(json!({
        "nativeFallbackModel": "deepseek-v4.1-flash-1214",
    }));
    assert_eq!(
        external_runtime_admission_failover(&config, true, |_| true),
        ExternalAdmissionFailover::Admitted
    );
}

#[cfg(unix)]
#[test]
fn personal_tofudb_tenant_partition_admits_worker_external_runtime() {
    use crate::engine::serve::execute_job::settlement_and_queue_tests::test_serve_context;
    use std::sync::atomic::AtomicUsize;
    use tofu_storage_client::ClientConfig;

    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
    let root = std::env::temp_dir().join(format!(
        "tofu-admit-personal-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    std::fs::create_dir_all(root.join("config")).expect("config dir");
    std::fs::write(
        root.join("config/auth.json"),
        json!({"mode": "open"}).to_string(),
    )
    .expect("auth mode");
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, SECRET, 1, Some(1)))
            .expect("storage client"),
    );
    let ctx = test_serve_context(
        client,
        root.clone(),
        1,
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let config = Value::Object(opencode_worker_config(json!({})));
    let identity = StorageIdentity {
        owner_user_id: 1,
        conversation_id: "worker-personal-tofudb".into(),
        task_id: "task".into(),
        turn_id: "turn".into(),
        attempt_id: "attempt".into(),
    };
    let principal = json!({
        "kind": "user",
        "subject_id": "user:1",
        "owner_user_id": 1,
        "tenant_id": null,
        "scopes": [],
    });
    assert!(
        antigravity::admitted(&ctx, &identity, &config, &principal),
        "personal TofuDB worker (tenant partition Some(1), principal tenant null) must be admitted"
    );
    let foreign = json!({
        "kind": "user",
        "subject_id": "user:1",
        "owner_user_id": 1,
        "tenant_id": "2",
        "scopes": [],
    });
    assert!(
        !antigravity::admitted(&ctx, &identity, &config, &foreign),
        "foreign tenant must stay refused"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn missing_worker_worktree_auto_recreates_or_fails_fast() {
    let root = std::env::temp_dir().join(format!(
        "tofu-worker-wt-test-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let canonical = root.join("canonical");
    std::fs::create_dir_all(&canonical).unwrap();

    let git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    git(&canonical, &["init"]);
    git(&canonical, &["config", "user.email", "test@tofu.local"]);
    git(&canonical, &["config", "user.name", "Tofu Test"]);
    std::fs::write(canonical.join("README.md"), "hello\n").unwrap();
    git(&canonical, &["add", "README.md"]);
    git(&canonical, &["commit", "-m", "init"]);
    let base_sha = git(&canonical, &["rev-parse", "HEAD"]);
    git(&canonical, &["branch", "tofu/worker-recreate"]);

    // 1. Existing directory -> Present.
    let mut cfg_present = Map::new();
    assert_eq!(
        ensure_or_recreate_worker_workspace(&canonical, &cfg_present).unwrap(),
        WorkerWorkspaceStatus::Present
    );

    // 2. Missing worktree with existing branch -> Recreated cleanly.
    let wt_from_branch = root.join("worktrees/w1");
    assert!(!wt_from_branch.exists());
    cfg_present.insert(
        crate::engine::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY.into(),
        json!({
            "canonicalProjectPath": canonical.to_string_lossy(),
            "branch": "tofu/worker-recreate",
            "baseCommit": base_sha,
        }),
    );
    assert_eq!(
        ensure_or_recreate_worker_workspace(&wt_from_branch, &cfg_present).unwrap(),
        WorkerWorkspaceStatus::Recreated
    );
    assert!(wt_from_branch.join("README.md").is_file());

    // 3. Missing worktree with fresh branch name + valid baseCommit -> Recreated cleanly.
    let wt_from_base = root.join("worktrees/w2");
    let mut cfg_base = Map::new();
    cfg_base.insert(
        crate::engine::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY.into(),
        json!({
            "canonicalProjectPath": canonical.to_string_lossy(),
            "branch": "tofu/worker-from-base",
            "baseCommit": base_sha,
        }),
    );
    assert_eq!(
        ensure_or_recreate_worker_workspace(&wt_from_base, &cfg_base).unwrap(),
        WorkerWorkspaceStatus::Recreated
    );
    assert!(wt_from_base.join("README.md").is_file());

    // 4. Missing worktree with missing canonical repo -> fail-fast Err!
    let wt_missing = root.join("worktrees/w-missing");
    let err = ensure_or_recreate_worker_workspace(&wt_missing, &Map::new())
        .expect_err("missing worktree without canonicalProjectPath must fail fast");
    assert!(err.contains("does not exist on disk"), "{err}");

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn sweep_compacts_busy_lane_watch_queue_and_wakes_idle_unread_lead_inbox() {
    use crate::engine::serve::execute_job::settlement_and_queue_tests::test_serve_context;
    use std::io::BufRead;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;
    use tofu_contracts::lead_inbox::{LeadInboxItem, LeadInboxKind, LEAD_INBOX_STATE_UNREAD};
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
    let owner = 19u64;
    let root_path = std::env::temp_dir().join(format!(
        "tofu-sweep-inbox-compact-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    std::fs::create_dir_all(&root_path).unwrap();
    let db_dir = root_path.join("tofudb");
    drop(Engine::initialize(&db_dir).unwrap());
    let config = DaemonConfig::new(&db_dir, owner, Some(1), &mut SECRET.to_vec()).unwrap();
    let (lease, reader) = UnixStream::pair().unwrap();
    let (ready, mut writer) = UnixStream::pair().unwrap();
    let worker = std::thread::spawn(move || {
        serve_supervised(config, reader, &mut writer).unwrap();
    });
    let mut line = String::new();
    std::io::BufReader::new(ready).read_line(&mut line).unwrap();
    let readiness: Value = serde_json::from_str(&line).unwrap();
    let port = readiness["port"].as_u64().unwrap() as u16;
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, owner, Some(1))).unwrap(),
    );
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let wake_hits = Arc::new(AtomicUsize::new(0));
    let outbox_hits = Arc::new(AtomicUsize::new(0));
    let ctx = test_serve_context(
        Arc::clone(&client),
        root_path.clone(),
        owner,
        Arc::clone(&wake_hits),
        Arc::clone(&outbox_hits),
    );

    let busy_lead = "conv-lead-busy";
    let idle_lead = "conv-lead-idle";
    for cid in [busy_lead, idle_lead] {
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": cid,
                    "user_id": owner,
                    "settings": {
                        "_globalRouter": true,
                        "model": "test-model",
                    },
                })
                .as_object(),
                Some(&format!("create-{cid}")),
                None,
            )
            .unwrap();
    }

    // Make `busy_lead` active with a dispatched worker job, and stuff its
    // queue with legacy completed + duplicate failed watch rows.
    client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": busy_lead,
                "user_id": owner,
                "command_id": "busy-turn",
                "input_actor": "virtual_user",
                "input_projection": {"role": "user", "content": "busy"},
                "dispatch_worker": true,
                "config": {"model": "test-model"},
            })
            .as_object(),
            Some("busy-pair"),
            None,
        )
        .unwrap();
    let ts = now_unix_ms();
    for i in 0..3_u64 {
        client
            .command(
                "queue.enqueue",
                json!({
                    "conv_id": busy_lead,
                    "user_id": owner,
                    "queue_id": format!("q-busy-comp-{i}"),
                    "kind": "peer_msg",
                    "priority": 60,
                    "message": {
                        "text": "completed",
                        "_user_msg": {
                            "_watchEvent": {
                                "watch_id": "cw-1",
                                "conv_id": format!("w-{i}"),
                                "event": "completed",
                            }
                        }
                    },
                    "config": {},
                    "created_at_ms": ts + i,
                })
                .as_object(),
                Some(&format!("enq-busy-comp-{i}")),
                None,
            )
            .unwrap();
    }
    for i in 0..3_u64 {
        client
            .command(
                "queue.enqueue",
                json!({
                    "conv_id": busy_lead,
                    "user_id": owner,
                    "queue_id": format!("q-busy-fail-{i}"),
                    "kind": "peer_msg",
                    "priority": 60,
                    "message": {
                        "text": "failed",
                        "_user_msg": {
                            "_watchEvent": {
                                "watch_id": "cw-1",
                                "conv_id": "w-fail",
                                "event": "failed",
                            }
                        }
                    },
                    "config": {},
                    "created_at_ms": ts + 100 + i,
                })
                .as_object(),
                Some(&format!("enq-busy-fail-{i}")),
                None,
            )
            .unwrap();
    }

    // Put an unread Lead Inbox item on `idle_lead` (with NO queue items yet!).
    crate::engine::tools::lead_inbox::upsert_lead_inbox_item(
        &client,
        LeadInboxItem {
            owner_user_id: owner as i64,
            target_conv_id: idle_lead.into(),
            semantic_key: "worker:w-9:settled".into(),
            kind: LeadInboxKind::WorkerSettled,
            priority: LeadInboxKind::WorkerSettled.default_priority(),
            source_conv_id: Some("w-9".into()),
            subject_id: "w-9".into(),
            title: "Worker 9 completed".into(),
            summary: "All tests green".into(),
            payload: json!({}),
            coalesced_count: 1,
            first_seen_ms: ts as i64,
            last_seen_ms: ts as i64,
            state: LEAD_INBOX_STATE_UNREAD.into(),
            consumed_by_turn_id: None,
            consumed_at_ms: None,
        },
    )
    .unwrap();

    let dispatched = sweep_idle_queues_and_dispatchables(&ctx);
    assert_eq!(
        dispatched, 1,
        "idle Lead with unread lead.inbox.v1 item must be woken & dispatched"
    );

    // Busy lane's queue MUST have been compacted even though it remained busy!
    let busy_q = client
        .query(
            "queue.list",
            json!({"user_id": owner, "conv_id": busy_lead, "mode": "full"}).as_object(),
            None,
            None,
        )
        .unwrap();
    let busy_qids: Vec<&str> = busy_q
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["queueId"].as_str())
        .collect();
    assert_eq!(
        busy_qids,
        vec!["q-busy-fail-2"],
        "busy lane must drop all 3 completed and 2 older duplicate failed watch wakes"
    );

    // Idle lead now has an active job dispatched from the coalesced wake!
    let active_idle = client
        .query(
            "worker_job.active.list",
            json!({"user_id": owner, "task_kinds": ["conversation-attempt"]}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(
        active_idle
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["conversationId"] == idle_lead),
        "idle_lead must now have an active dispatched conversation-attempt job: {active_idle}"
    );

    drop(lease);
    let _ = worker.join();
    let _ = std::fs::remove_dir_all(&root_path);
}

#[test]
fn supply_recovery_defer_respects_reset_protocol_bound_and_wakes_early_on_config_or_reset() {
    use tofu_model_routing::resilience::{
        FailureClass, ObservationSource, OutageHorizon, SupplyHealthAuthority, SupplyObservation,
        SupplyScope, DEFAULT_TENANT_ID,
    };

    let auth = SupplyHealthAuthority::new();
    let now_ms: u64 = 1_900_000_000_000;
    let reset_at_ms = now_ms + 3_600_000;
    auth.ingest_observation(
        DEFAULT_TENANT_ID,
        1,
        SupplyObservation::Failure {
            scope: SupplyScope::Credential {
                provider_id: "codex".into(),
                credential_id: "c1".into(),
                account_id: "a1".into(),
            },
            class: FailureClass::QuotaExhausted,
            horizon: OutageHorizon::KnownResetAt {
                reset_at_ms,
                is_quota_window: true,
            },
            source: ObservationSource::OauthPlanQuotaApi,
            upstream_code: Some("429".into()),
            detail: Some("5h window exhausted".into()),
            persist_durable: true,
            observed_at_ms: now_ms,
        },
    );

    let cfg = json!({
        SUPPLY_RESUME_AFTER_MS_KEY: reset_at_ms,
        SUPPLY_RESUME_ROUTING_REVISION_KEY: 0,
    });
    assert_eq!(
        compute_supply_resume_defer_until_ms(&auth, 1, &cfg, now_ms),
        Some(reset_at_ms)
    );
    // Past deadline runs immediately.
    assert_eq!(
        compute_supply_resume_defer_until_ms(&auth, 1, &cfg, reset_at_ms),
        None
    );
    // Multi-day reset clamps to TofuDB's single-step 24h protocol ceiling.
    let far_cfg = json!({
        SUPPLY_RESUME_AFTER_MS_KEY: now_ms + 3 * MAX_SUPPLY_DEFER_STEP_MS,
        SUPPLY_RESUME_ROUTING_REVISION_KEY: 0,
    });
    assert_eq!(
        compute_supply_resume_defer_until_ms(&auth, 1, &far_cfg, now_ms),
        Some(now_ms + MAX_SUPPLY_DEFER_STEP_MS)
    );
    // Advancing routing config wakes deferred recovery immediately.
    auth.ingest_observation(
        DEFAULT_TENANT_ID,
        1,
        SupplyObservation::ConfigRevisionAdvanced {
            new_revision: 1,
            observed_at_ms: now_ms + 1_000,
        },
    );
    assert_eq!(
        compute_supply_resume_defer_until_ms(&auth, 1, &cfg, now_ms + 1_000),
        None
    );
}

#[test]
fn background_supply_resume_eligibility_gates_interactive_turns_and_same_reset_loops() {
    let attempt = json!({"operation": "send"});
    let empty_cfg = Map::new();
    assert!(!is_background_supply_resume_eligible(
        &attempt,
        &empty_cfg,
        Some("human"),
        2_000
    ));
    assert!(is_background_supply_resume_eligible(
        &attempt,
        &empty_cfg,
        Some("automation"),
        2_000
    ));

    let mut goal_cfg = Map::new();
    goal_cfg.insert("goalRunId".into(), json!("goal-1"));
    assert!(is_background_supply_resume_eligible(
        &attempt,
        &goal_cfg,
        Some("human"),
        2_000
    ));
    // Same wake_at_ms must refuse to loop; a newer reset timestamp is allowed.
    goal_cfg.insert(SUPPLY_RESUME_AFTER_MS_KEY.into(), json!(2_000));
    assert!(!is_background_supply_resume_eligible(
        &attempt,
        &goal_cfg,
        Some("human"),
        2_000
    ));
    assert!(is_background_supply_resume_eligible(
        &attempt,
        &goal_cfg,
        Some("human"),
        5_000
    ));
}

#[test]
fn unattended_regenerate_never_adopts_checkpoint_even_with_resume_source() {
    assert!(!should_adopt_unattended_checkpoint(
        &json!({"operation": "regenerate"}),
        true
    ));
    assert!(!should_adopt_unattended_checkpoint(
        &json!({"operation": "generate"}),
        true
    ));
    assert!(!should_adopt_unattended_checkpoint(
        &json!({"operation": "continue"}),
        false
    ));
    assert!(should_adopt_unattended_checkpoint(
        &json!({"operation": "continue"}),
        true
    ));
    assert!(should_adopt_unattended_checkpoint(
        &json!({"operation": "checkpoint_resume"}),
        true
    ));
}

#[test]
fn checkpoint_refusal_settlement_always_offers_regenerate() {
    assert_eq!(
        refusal_resume_options("checkpoint_refused", "checkpoint_not_found"),
        json!([{"operation": "regenerate", "anchor": {}}])
    );
    assert_eq!(
        refusal_resume_options("checkpoint_not_found", "checkpoint_not_found"),
        json!([{"operation": "regenerate", "anchor": {"type": "turn_start"}}])
    );
    assert_eq!(
        refusal_resume_options("uncertain_tool_effect", "uncertain_tool_effect"),
        json!([{"operation": "regenerate", "anchor": {"type": "turn_start"}}])
    );
    assert_eq!(
        refusal_resume_options("budget_exceeded", "budget_exceeded"),
        json!([])
    );
}

#[test]
fn swarm_attempt_cleanup_guard_cancels_on_failure_and_preserves_on_disarm() {
    let failed_cancel = CancelToken::new();
    {
        let _guard = SwarmAttemptCleanupGuard::new(failed_cancel.clone());
        assert!(!failed_cancel.is_cancelled());
    }
    assert!(failed_cancel.is_cancelled());
    assert_eq!(
        failed_cancel.reason().as_deref(),
        Some("parent_attempt_failed")
    );

    let ok_cancel = CancelToken::new();
    {
        let mut guard = SwarmAttemptCleanupGuard::new(ok_cancel.clone());
        guard.disarm();
    }
    assert!(!ok_cancel.is_cancelled());
}
