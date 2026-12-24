//! Snapshot, board, redline, effect replay, and coalesced CAS tests.

use super::*;

#[test]
fn active_nodes_follow_the_head_pointer_not_the_whole_history() {
    let snapshot = snapshot_with(vec![node("a", 0), node("b", 0)], 2);
    let mut retired = snapshot.clone();
    retired.nodes.insert("old".into(), node("old", 0));
    assert_eq!(retired.active_nodes().len(), 2);
    assert!(!retired.active_nodes().contains_key("old"));
}

#[test]
fn board_projection_reports_full_saturation_and_isolated_worktrees() {
    let mut snapshot = snapshot_with(vec![node("a", 0), node("b", 1)], 1);
    for node in snapshot.nodes.values_mut() {
        node.state = TaskNodeState::Running {
            worker_conv_id: "conv".into(),
            attempt_id: "attempt".into(),
            isolation: WriteIsolationMode::IsolatedTaskWorktree {
                lane_branch: "lane".into(),
            },
            started_at_ms: 0,
            lease_expires_at_ms: 10,
            step_count: 0,
            last_tool_name: None,
            touched_files_count: 0,
            last_progress_at_ms: 0,
            progress_units: 0,
        };
    }
    let board = board_value(&snapshot);
    assert_eq!(board["saturation"]["saturationPct"], json!(100));
    assert_eq!(board["saturation"]["isolatedWorktreesActive"], json!(2));
    assert_eq!(board["waves"].as_array().unwrap().len(), 2);
}

#[test]
fn live_decisions_drop_expired_stale_and_terminal_cards() {
    let mut snapshot = snapshot_with(vec![node("a", 0), node("b", 0)], 2);
    let context = project_context_sha256(&snapshot);
    let other_context = format!("{context}-moved");
    let decision = |id: &str, revision: u64, expires: i64, node_id: &str, ctx: &str| {
        let record: StoredRedlineDecision = serde_json::from_value(json!({
            "decisionId": id,
            "ownerId": 1,
            "projectPath": "/p",
            "coordinatorConvId": "c",
            "taskNodeId": node_id,
            "category": "destructive_data_delete",
            "redlineEvidence": "DROP COLUMN x (irreversible)",
            "questionTitle": "Drop?",
            "options": [
                {"optionId": "keep", "label": "Keep", "impactSummary": "safe"},
                {"optionId": "drop", "label": "Drop", "impactSummary": "frees"}
            ],
            "timeoutFallback": {"mode": "skip_as_safe_noop", "fallback_note": "kept"},
            "expectedDagRevision": revision,
            "contextSha256": ctx,
            "createdAtMs": 0,
            "state": {"state": "pending_owner", "expires_at_ms": expires,
                      "presenter_surface": "studio_unified_inbox"}
        }))
        .unwrap();
        record
    };
    snapshot.decisions.insert(
        "dec:live".into(),
        decision("dec:live", 2, 5_000, "a", &context),
    );
    snapshot.decisions.insert(
        "dec:expired".into(),
        decision("dec:expired", 2, 1_000, "a", &context),
    );
    snapshot.decisions.insert(
        "dec:stale".into(),
        decision("dec:stale", 1, 5_000, "a", &context),
    );
    snapshot.decisions.insert(
        "dec:ctx".into(),
        decision("dec:ctx", 2, 5_000, "a", &other_context),
    );
    snapshot.nodes.get_mut("b").unwrap().state = TaskNodeState::Succeeded {
        worker_conv_id: "c".into(),
        landed_sha: None,
        completed_at_ms: 1,
        note: None,
    };
    snapshot.decisions.insert(
        "dec:terminal".into(),
        decision("dec:terminal", 2, 5_000, "b", &context),
    );

    let live = live_redline_decisions(&snapshot, 2_000);
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].decision_id, "dec:live");
    assert_eq!(live_redline_decisions(&snapshot, 5_000).len(), 0);
}

#[test]
fn dispatch_identity_validation_rejects_path_shaped_ids() {
    assert!(is_dispatch_identity("dir:0123456789abcdef0123456789abcdef"));
    assert!(is_dispatch_identity("rev:00000001"));
    assert!(is_dispatch_identity("w1-ts-a"));
    assert!(!is_dispatch_identity("a/b"));
    assert!(!is_dispatch_identity(""));
    assert!(!is_dispatch_identity("a b"));
}

#[test]
fn compiled_nodes_keep_their_exact_write_scopes_into_the_snapshot() {
    let nodes = compile_dag_plan(
        1,
        Some("dir:1".into()),
        vec![NodeInputSpec {
            node_id: "n1".into(),
            title: "n1".into(),
            prompt_spec: "p".into(),
            depends_on: vec![],
            read_scopes: vec![],
            write_scopes: vec!["./frontend/src/studio/".into()],
            model: Some("worker-model".into()),
            allow_repo_wide_write: false,
            allow_barrier_dep: false,
            acceptance_checks: vec![],
            max_retries: 1,
        }],
    )
    .unwrap();
    assert_eq!(
        nodes["n1"].write_scopes,
        vec!["frontend/src/studio".to_string()]
    );
}

#[tokio::test]
async fn replay_effects_never_respawns_deleted_nodes_and_retires_permanent_wake_faults() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let project = "/work/demo";
    let owner = 7i64;
    // Bind project coordinator so `coordinator_conversation_id` resolves.
    let digest = sha256_hex(crate::routes::normalize_project_path(project).as_bytes());
    store.records.lock().unwrap().insert(
        (
            "project.coordination.binding.v1".into(),
            format!("{owner}:{digest}"),
        ),
        (
            1,
            json!({
                "user_id": owner,
                "conversationId": "coord-demo",
                "projectPath": project
            }),
        ),
    );
    store.conversations.lock().unwrap().insert(
        "coord-demo".into(),
        json!({"metadata": {"settings": {"projectPath": project}}}),
    );

    let effect_id = "effects:test-stale-and-fault";
    let effects = TransitionEffects {
        spawn_commands: vec![SpawnWorkerCommand {
            spawn_idempotency_key: "spw:0123456789abcdef0123456789abcdef".into(),
            node_id: "deleted-node".into(),
            dag_revision: 1,
            wave_index: 0,
            isolation: WriteIsolationMode::ReadOnly,
            frozen_task_prompt: "should never run".into(),
            read_scopes: vec![],
            write_scopes: vec![],
            acceptance_checks: vec![],
            model: Some("m".into()),
        }],
        abort_commands: vec![],
        coordinator_wake: Some(CoordinatorWakeSignal::DagAllTerminal {
            dag_revision: 1,
            succeeded_count: 1,
            failed_count: 0,
            cancelled_count: 0,
        }),
    };
    let mut head_state = Map::new();
    head_state.insert(
        "dagPump".into(),
        json!({"dagRevision": 1, "maxParallelSlots": 2, "nodeIds": ["live-node"], "needsSweep": true}),
    );
    head_state.insert("pendingDispatchEffects".into(), json!([effect_id]));
    {
        let mut docs = store.docs.lock().unwrap();
        docs.insert(
            (project.into(), "head".into(), "root".into()),
            (
                1,
                json!({"owner": owner, "projectPath": project, "state": head_state}),
            ),
        );
        docs.insert(
            (project.into(), "dispatch_effects".into(), effect_id.into()),
            (1, serde_json::to_value(&effects).unwrap()),
        );
    }

    let routes = NativeRoutes::with_store(store.clone());
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: Some("Project coordinator has no selected model".into()),
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });
    let snapshot = load_snapshot(&routes, owner, project).await.unwrap();
    let report =
        runtime::replay_effects(&routes, Some(port.clone()), owner, project, &snapshot).await;

    // Deleted node MUST NOT be respawned (regression test for `.is_none_or` -> `.is_some_and`).
    assert!(port.spawned.lock().unwrap().is_empty());
    // Permanent missing-model coordinator_wake fault MUST be surfaced AND retired from pendingDispatchEffects.
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("retired") && e.contains("no selected model")),
        "{:?}",
        report.errors
    );
    assert!(!report.has_retryable_errors);
    let (_, _, updated_head) = read_head(&routes, owner, project).await.unwrap();
    assert_eq!(updated_head["pendingDispatchEffects"], json!([]));
    assert!(updated_head["lastCoordinatorWakeFault"]["error"]
        .as_str()
        .unwrap_or("")
        .contains("no selected model"));
}

#[tokio::test]
async fn load_snapshot_eliminates_n_plus_1_rpc_storm_and_matches_reference() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tofu_channels_router::router::decision_gate::{
        DecisionOption, MemoStatus, PresenterSurface, RedlineCategory,
    };
    use tofu_channels_router::router::scoped_directive::DirectiveOriginKind;

    struct CountingDispatchStore {
        heads: std::sync::Mutex<BTreeMap<(i64, String), (i64, Value)>>,
        docs: std::sync::Mutex<BTreeMap<String, (i64, Value)>>,
        rpc_calls: AtomicUsize,
        get_calls: AtomicUsize,
        list_calls: AtomicUsize,
        query_many_calls: AtomicUsize,
        honor_include_value: AtomicBool,
    }

    impl CountingDispatchStore {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                heads: Default::default(),
                docs: Default::default(),
                rpc_calls: AtomicUsize::new(0),
                get_calls: AtomicUsize::new(0),
                list_calls: AtomicUsize::new(0),
                query_many_calls: AtomicUsize::new(0),
                honor_include_value: AtomicBool::new(true),
            })
        }

        fn reset_counts(&self) {
            self.rpc_calls.store(0, Ordering::SeqCst);
            self.get_calls.store(0, Ordering::SeqCst);
            self.list_calls.store(0, Ordering::SeqCst);
            self.query_many_calls.store(0, Ordering::SeqCst);
        }

        fn eval_one(&self, operation: &str, payload: &Map<String, Value>) -> Value {
            let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
            let project = payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            match operation {
                "project.dispatch.get" => {
                    let col = payload
                        .get("collection")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
                    if col == "head" {
                        return match self.heads.lock().unwrap().get(&(owner, project.to_owned())) {
                            Some((ver, val)) => json!({"version": ver, "value": val}),
                            None => Value::Null,
                        };
                    }
                    let full_key = format!("{}{}", document_key_prefix(owner, project, col), id);
                    match self.docs.lock().unwrap().get(&full_key) {
                        Some((ver, val)) => json!({"version": ver, "value": val}),
                        None => Value::Null,
                    }
                }
                "project.dispatch.list" => {
                    let col = payload
                        .get("collection")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let prefix_arg = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let after = payload
                        .get("after_key")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let limit = payload
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(PAGE_ROWS as u64) as usize;
                    let include_value = self.honor_include_value.load(Ordering::SeqCst)
                        && payload
                            .get("include_value")
                            .and_then(Value::as_bool)
                            .unwrap_or(col == "indexes");
                    let full_prefix =
                        format!("{}{}", document_key_prefix(owner, project, col), prefix_arg);
                    let rows: Vec<Value> = self
                        .docs
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(k, _)| {
                            k.starts_with(&full_prefix) && (after.is_empty() || k.as_str() > after)
                        })
                        .take(limit)
                        .map(|(k, (ver, val))| {
                            if include_value {
                                json!({"key": k, "version": ver, "value": val, "updated_at_ms": 1})
                            } else {
                                json!({"key": k, "version": ver, "updated_at_ms": 1})
                            }
                        })
                        .collect();
                    Value::Array(rows)
                }
                _ => Value::Null,
            }
        }
    }

    impl crate::routes::ApiStoragePort for CountingDispatchStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            self.rpc_calls.fetch_add(1, Ordering::SeqCst);
            if operation == "project.dispatch.get" {
                self.get_calls.fetch_add(1, Ordering::SeqCst);
            } else if operation == "project.dispatch.list" {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
            }
            Ok(self.eval_one(operation, payload))
        }

        fn query_many(
            &self,
            operation: &str,
            payloads: Vec<Map<String, Value>>,
        ) -> Result<Vec<Value>, RouteStorageError> {
            self.rpc_calls.fetch_add(1, Ordering::SeqCst);
            self.query_many_calls.fetch_add(1, Ordering::SeqCst);
            Ok(payloads
                .iter()
                .map(|p| self.eval_one(operation, p))
                .collect())
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({"ok": true}))
        }
    }

    let owner = 7i64;
    let project = "/work/rpc-storm-bench";
    let store = CountingDispatchStore::new();

    // Seed 20 task_nodes + 5 decisions + 5 memos + 5 directives = 35 child docs.
    let mut expected_nodes = BTreeMap::new();
    let mut node_ids = Vec::new();
    for i in 0..20 {
        let id = format!("node-{i:02}");
        node_ids.push(id.clone());
        let node = DagTaskNode {
            node_id: id.clone(),
            dag_revision: 3,
            spec_fingerprint: format!("fp-{i:02}"),
            source_directive_id: Some("dir:00000000000000000000000000000000".to_owned()),
            title: format!("Task {i}"),
            prompt_spec: format!("Execute step {i}"),
            depends_on: Vec::new(),
            unmet_deps_count: 0,
            wave_index: 0,
            critical_path_weight: 1,
            read_scopes: Vec::new(),
            write_scopes: vec![format!("src/mod_{i}")],
            model: None,
            allow_repo_wide_write: false,
            allow_barrier_dep: false,
            acceptance_checks: Vec::new(),
            resolved_decision_notes: Vec::new(),
            max_retries: 1,
            retry_count: 0,
            state: TaskNodeState::Succeeded {
                worker_conv_id: format!("worker-{i:02}"),
                landed_sha: None,
                completed_at_ms: 1_000 + i as i64,
                note: None,
            },
        };
        store.docs.lock().unwrap().insert(
            format!(
                "{}{}",
                document_key_prefix(owner, project, "task_nodes"),
                id
            ),
            (i as i64 + 1, serde_json::to_value(&node).unwrap()),
        );
        expected_nodes.insert(id, node);
    }

    let mut expected_decisions = BTreeMap::new();
    for i in 0..5 {
        let id = format!("dec:{i:032x}");
        let dec = StoredRedlineDecision {
            decision_id: id.clone(),
            owner_id: owner,
            project_path: project.to_owned(),
            coordinator_conv_id: "coord-1".to_owned(),
            task_node_id: format!("node-{i:02}"),
            category: RedlineCategory::PublicReleaseOrPush,
            redline_evidence: "Publish release artifacts to registry".to_owned(),
            question_title: format!("Approve release {i}?"),
            options: vec![DecisionOption {
                option_id: "approve".to_owned(),
                label: "Approve".to_owned(),
                impact_summary: "Proceed".to_owned(),
            }],
            timeout_fallback: TimeoutFallbackAction::SkipAsSafeNoop {
                fallback_note: "skip".to_owned(),
            },
            expected_dag_revision: 3,
            context_sha256: "abc".to_owned(),
            created_at_ms: 2_000 + i as i64,
            state: DecisionLifecycleState::PendingOwner {
                expires_at_ms: 9_000_000,
                presenter_surface: PresenterSurface::StudioUnifiedInbox,
            },
        };
        store.docs.lock().unwrap().insert(
            format!("{}{}", document_key_prefix(owner, project, "decisions"), id),
            (2, serde_json::to_value(&dec).unwrap()),
        );
        expected_decisions.insert(id, dec);
    }

    let mut expected_memos = BTreeMap::new();
    for i in 0..5 {
        let id = format!("memo:{i:024x}");
        let memo = OptimisticDecisionMemo {
            memo_id: id.clone(),
            owner_id: owner,
            project_path: project.to_owned(),
            dag_revision: 3,
            task_node_id: format!("node-{i:02}"),
            title: format!("Default choice {i}"),
            applied_default_option: "opt-a".to_owned(),
            alternative_options: Vec::new(),
            rework_objective_template: "Rework".to_owned(),
            created_at_ms: 3_000 + i as i64,
            status: MemoStatus::ActiveDefaultApplied,
        };
        store.docs.lock().unwrap().insert(
            format!(
                "{}{}",
                document_key_prefix(owner, project, "decision_memos"),
                id
            ),
            (3, serde_json::to_value(&memo).unwrap()),
        );
        expected_memos.insert(id, memo);
    }

    let mut expected_directives = BTreeMap::new();
    for i in 0..5 {
        let id = format!("dir:{i:032x}");
        let dir = ScopedDirective {
            directive_id: id.clone(),
            owner_id: owner,
            source_router_conv_id: "router-1".to_owned(),
            source_turn_id: format!("turn-{i}"),
            target_project_path: project.to_owned(),
            clean_objective: format!("Directive {i}"),
            constraints: Vec::new(),
            origin_kind: DirectiveOriginKind::DirectProjectChat,
            created_at_ms: 4_000 + i as i64,
            revoked_at_ms: None,
            revoke_reason: None,
        };
        store.docs.lock().unwrap().insert(
            format!(
                "{}{}",
                document_key_prefix(owner, project, "scoped_directives"),
                id
            ),
            (4, serde_json::to_value(&dir).unwrap()),
        );
        expected_directives.insert(id, dir);
    }

    store.heads.lock().unwrap().insert(
        (owner, project.to_owned()),
        (
            9,
            json!({
                "owner": owner,
                "projectPath": project,
                "state": {
                    DAG_STATE_KEY: {
                        "dagRevision": 3,
                        "maxParallelSlots": 4,
                        "nodeIds": node_ids,
                    }
                }
            }),
        ),
    );

    let routes = NativeRoutes::with_store(store.clone());

    // Case A: active_node_ids populated -> 1 head get + 1 query_many(get) + 1 query_many(list) = 3 RPCs!
    store.reset_counts();
    let snap = load_snapshot(&routes, owner, project).await.unwrap();
    let rpcs_with_node_ids = store.rpc_calls.load(Ordering::SeqCst);
    assert!(
        rpcs_with_node_ids <= 6,
        "expected <= 6 RPCs for 35-doc snapshot, got {rpcs_with_node_ids}"
    );
    assert_eq!(rpcs_with_node_ids, 3);
    assert_eq!(snap.head_revision, 9);
    assert_eq!(snap.dag_revision, 3);
    assert_eq!(snap.nodes, expected_nodes);
    assert_eq!(snap.decisions, expected_decisions);
    assert_eq!(snap.memos, expected_memos);
    assert_eq!(snap.directives, expected_directives);
    assert_eq!(snap.node_versions.get("node-19"), Some(&20));
    assert_eq!(snap.decision_versions.len(), 5);
    assert_eq!(snap.memo_versions.len(), 5);
    assert_eq!(snap.directive_versions.len(), 5);

    // Case B: empty active_node_ids -> 1 head get + 1 query_many(list include_value=true) = 2 RPCs!
    store.heads.lock().unwrap().insert(
        (owner, project.to_owned()),
        (
            10,
            json!({
                "owner": owner,
                "projectPath": project,
                "state": {
                    DAG_STATE_KEY: {
                        "dagRevision": 3,
                        "maxParallelSlots": 4,
                        "nodeIds": [],
                    }
                }
            }),
        ),
    );
    store.reset_counts();
    let snap_full_scan = load_snapshot(&routes, owner, project).await.unwrap();
    let rpcs_full_scan = store.rpc_calls.load(Ordering::SeqCst);
    assert_eq!(rpcs_full_scan, 2);
    assert_eq!(snap_full_scan.nodes, expected_nodes);
    assert_eq!(snap_full_scan.decisions, expected_decisions);
    assert_eq!(snap_full_scan.memos, expected_memos);
    assert_eq!(snap_full_scan.directives, expected_directives);

    // Case C: legacy server/mock that omits `value` in list -> falls back cleanly via batched query_many.
    store.honor_include_value.store(false, Ordering::SeqCst);
    store.reset_counts();
    let snap_fallback = load_snapshot(&routes, owner, project).await.unwrap();
    assert_eq!(snap_fallback.nodes, expected_nodes);
    assert_eq!(snap_fallback.decisions, expected_decisions);
    assert_eq!(snap_fallback.memos, expected_memos);
    assert_eq!(snap_fallback.directives, expected_directives);
    // 1 head + 1 query_many(list) + 4 fallback query_many(get) = 6 RPCs (zero N+1!)
    assert_eq!(store.rpc_calls.load(Ordering::SeqCst), 6);

    // Case D: pagination > PAGE_ROWS (70 directives) with include_value=true.
    store.honor_include_value.store(true, Ordering::SeqCst);
    for i in 5..70 {
        let id = format!("dir:{i:032x}");
        let dir = ScopedDirective {
            directive_id: id.clone(),
            owner_id: owner,
            source_router_conv_id: "router-1".to_owned(),
            source_turn_id: format!("turn-{i}"),
            target_project_path: project.to_owned(),
            clean_objective: format!("Directive {i}"),
            constraints: Vec::new(),
            origin_kind: DirectiveOriginKind::DirectProjectChat,
            created_at_ms: 4_000 + i as i64,
            revoked_at_ms: None,
            revoke_reason: None,
        };
        store.docs.lock().unwrap().insert(
            format!(
                "{}{}",
                document_key_prefix(owner, project, "scoped_directives"),
                id
            ),
            (4, serde_json::to_value(&dir).unwrap()),
        );
        expected_directives.insert(id, dir);
    }
    store.reset_counts();
    let snap_paginated = load_snapshot(&routes, owner, project).await.unwrap();
    assert_eq!(snap_paginated.directives, expected_directives);
    // 1 head + 1 query_many(list first pages) + 1 follow-up list page for directives = 3 RPCs!
    assert_eq!(store.rpc_calls.load(Ordering::SeqCst), 3);
}

/// Strict optimistic-CAS in-memory project dispatch store used to benchmark
/// and verify contention-free coalesced commits and multi-owner sweeps.
struct CasBenchStore {
    heads: StdMutex<HashMap<(i64, String), (i64, Value)>>,
    docs: StdMutex<BTreeMap<String, (i64, Value)>>,
    commit_attempts: std::sync::atomic::AtomicUsize,
    commit_successes: std::sync::atomic::AtomicUsize,
    cas_conflicts: std::sync::atomic::AtomicUsize,
    head_reads: std::sync::atomic::AtomicUsize,
    external_head_bumps_remaining: std::sync::atomic::AtomicUsize,
    simulate_read_delay_us: u64,
}

impl CasBenchStore {
    fn new(simulate_read_delay_us: u64) -> Self {
        Self {
            heads: StdMutex::new(HashMap::new()),
            docs: StdMutex::new(BTreeMap::new()),
            commit_attempts: std::sync::atomic::AtomicUsize::new(0),
            commit_successes: std::sync::atomic::AtomicUsize::new(0),
            cas_conflicts: std::sync::atomic::AtomicUsize::new(0),
            head_reads: std::sync::atomic::AtomicUsize::new(0),
            external_head_bumps_remaining: std::sync::atomic::AtomicUsize::new(0),
            simulate_read_delay_us,
        }
    }

    fn seed_running_nodes(&self, owner: i64, project: &str, count: usize) {
        let mut node_ids = Vec::with_capacity(count);
        for i in 0..count {
            let id = format!("node-{i:02}");
            node_ids.push(id.clone());
            let mut n = node(&id, 0);
            n.state = TaskNodeState::Running {
                worker_conv_id: format!("worker-{owner}-{i:02}"),
                attempt_id: format!("att-{i:02}"),
                isolation: WriteIsolationMode::ReadOnly,
                started_at_ms: 1_000,
                lease_expires_at_ms: 180_000,
                step_count: 0,
                last_tool_name: None,
                touched_files_count: 0,
                last_progress_at_ms: 1_000,
                progress_units: 0,
            };
            self.docs.lock().unwrap().insert(
                format!(
                    "{}{}",
                    document_key_prefix(owner, project, "task_nodes"),
                    id
                ),
                (1, serde_json::to_value(&n).unwrap()),
            );
        }
        self.heads.lock().unwrap().insert(
            (owner, project.to_owned()),
            (
                1,
                json!({
                    "owner": owner,
                    "projectPath": project,
                    "state": {
                        DAG_STATE_KEY: {
                            "dagRevision": 1,
                            "maxParallelSlots": count,
                            "nodeIds": node_ids,
                            "updatedAtMs": 1_000,
                            "needsSweep": true,
                        }
                    }
                }),
            ),
        );
    }
}

impl crate::routes::ApiStoragePort for CasBenchStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        use std::sync::atomic::Ordering;
        let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
        let project = payload
            .get("project_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        match operation {
            "project.dispatch.get" => {
                let collection = payload
                    .get("collection")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
                if collection == HEAD_COLLECTION && id == HEADS_ROOT_ID {
                    self.head_reads.fetch_add(1, Ordering::SeqCst);
                    if self.simulate_read_delay_us > 0 {
                        std::thread::sleep(Duration::from_micros(self.simulate_read_delay_us));
                    }
                    let heads = self.heads.lock().unwrap();
                    return Ok(match heads.get(&(owner, project.to_owned())) {
                        Some((ver, val)) => {
                            json!({"value": val, "version": ver, "updated_at_ms": 0})
                        }
                        None => Value::Null,
                    });
                }
                let key = format!("{}{}", document_key_prefix(owner, project, collection), id);
                let docs = self.docs.lock().unwrap();
                Ok(match docs.get(&key) {
                    Some((ver, val)) => {
                        json!({"value": val, "version": ver, "updated_at_ms": 0})
                    }
                    None => Value::Null,
                })
            }
            "project.dispatch.list" => {
                let collection = payload
                    .get("collection")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = document_key_prefix(owner, project, collection);
                let after = payload
                    .get("after_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(64) as usize;
                let docs = self.docs.lock().unwrap();
                let rows: Vec<Value> = docs
                    .iter()
                    .filter(|(k, _)| k.starts_with(&prefix) && k.as_str() > after)
                    .take(limit)
                    .map(|(k, (ver, val))| {
                        json!({"key": k, "version": ver, "value": val, "updated_at_ms": 0})
                    })
                    .collect();
                Ok(Value::Array(rows))
            }
            "project.dispatch.projects" => {
                let heads = self.heads.lock().unwrap();
                let rows: Vec<Value> = heads
                    .iter()
                    .filter(|((row_owner, _), _)| *row_owner == owner)
                    .map(|((_, proj), (ver, val))| {
                        json!({
                            "key": format!("{owner}:{proj}:head:root"),
                            "value": val,
                            "version": ver,
                            "updated_at_ms": 0
                        })
                    })
                    .collect();
                Ok(Value::Array(rows))
            }
            _ => Ok(Value::Null),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        use std::sync::atomic::Ordering;
        if operation != "project.dispatch.commit" {
            return Ok(json!({}));
        }
        self.commit_attempts.fetch_add(1, Ordering::SeqCst);
        let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
        let project = payload
            .get("project_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let expected = payload
            .get("expected_revision")
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        let head_state = payload.get("head").cloned().unwrap_or(Value::Null);
        let changes = payload
            .get("changes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut heads = self.heads.lock().unwrap();
        let mut docs = self.docs.lock().unwrap();

        // Optional fault injection: simulate an external replica advancing
        // the head concurrently right before our commit arrives.
        if self
            .external_head_bumps_remaining
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                if v > 0 {
                    Some(v - 1)
                } else {
                    None
                }
            })
            .is_ok()
        {
            if let Some((ver, _)) = heads.get_mut(&(owner, project.to_owned())) {
                *ver += 1;
            }
        }

        let current = heads
            .get(&(owner, project.to_owned()))
            .map(|(v, _)| *v)
            .unwrap_or(0);
        if current != expected {
            self.cas_conflicts.fetch_add(1, Ordering::SeqCst);
            return Err(RouteStorageError::new(
                "database_conflict",
                format!("head version conflict: expected {expected}, actual {current}"),
                false,
                None,
                None,
            ));
        }

        let mut staged = Vec::with_capacity(changes.len());
        for change in &changes {
            let col = change["collection"].as_str().unwrap_or("");
            let id = change["id"].as_str().unwrap_or("");
            let exp_ver = change["expected_version"].as_i64().unwrap_or(-1);
            let val = change["value"].clone();
            let key = format!("{}{}", document_key_prefix(owner, project, col), id);
            let cur_ver = docs.get(&key).map(|(v, _)| *v).unwrap_or(0);
            if cur_ver != exp_ver {
                self.cas_conflicts.fetch_add(1, Ordering::SeqCst);
                return Err(RouteStorageError::new(
                    "database_conflict",
                    format!("doc conflict on {col}/{id}"),
                    false,
                    None,
                    None,
                ));
            }
            staged.push((key, cur_ver + 1, val));
        }

        for (key, next_ver, val) in staged {
            docs.insert(key, (next_ver, val));
        }
        let next_head = current + 1;
        heads.insert(
            (owner, project.to_owned()),
            (
                next_head,
                json!({
                    "owner": owner,
                    "projectPath": project,
                    "state": head_state,
                }),
            ),
        );
        self.commit_successes.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"version": next_head}))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_32_way_dag_updates_coalesce_with_zero_cas_conflicts_and_zero_starvation() {
    use std::sync::atomic::Ordering;

    const WORKERS: usize = 32;
    const OWNER: i64 = 7;
    const PROJECT: &str = "/workspace/proj-32way-bench";

    // 1. Baseline: simulate the legacy uncoordinated 8-retry blind CAS loop
    //    against the exact same 32-way concurrent arrival burst.
    let legacy_store = Arc::new(CasBenchStore::new(500));
    legacy_store.seed_running_nodes(OWNER, PROJECT, WORKERS);
    let legacy_routes = NativeRoutes::with_store(
        Arc::clone(&legacy_store) as Arc<dyn crate::routes::ApiStoragePort>
    );
    let barrier = Arc::new(tokio::sync::Barrier::new(WORKERS));
    let mut legacy_jobs = tokio::task::JoinSet::new();
    for i in 0..WORKERS {
        let routes = Arc::clone(&legacy_routes);
        let barrier = Arc::clone(&barrier);
        legacy_jobs.spawn(async move {
            barrier.wait().await;
            let node_id = format!("node-{i:02}");
            for attempt in 1..=MAX_HEAD_CAS_RETRIES {
                let snap = load_snapshot(&routes, OWNER, PROJECT).await.unwrap();
                let mut next = snap.clone();
                if let Some(n) = next.nodes.get_mut(&node_id) {
                    n.state = TaskNodeState::Succeeded {
                        worker_conv_id: format!("worker-{OWNER}-{i:02}"),
                        completed_at_ms: 2_000,
                        landed_sha: Some(format!("sha-{i:02}")),
                        note: None,
                    };
                }
                let changes =
                    collect_changes("task_nodes", &snap.nodes, &next.nodes, &snap.node_versions)
                        .unwrap();
                let mut payload = owner_payload(OWNER, PROJECT);
                payload.insert("expected_revision".into(), Value::from(snap.head_revision));
                payload.insert("head".into(), json!(next.head_state));
                payload.insert("changes".into(), Value::Array(changes));
                match routes
                    .command("project.dispatch.commit", payload, None)
                    .await
                {
                    Ok(_) => return true,
                    Err(err)
                        if err.code == "database_conflict" && attempt < MAX_HEAD_CAS_RETRIES =>
                    {
                        tokio::time::sleep(Duration::from_millis(3 * attempt as u64)).await;
                    }
                    Err(_) => return false,
                }
            }
            false
        });
    }
    let mut legacy_ok = 0usize;
    while let Some(res) = legacy_jobs.join_next().await {
        if res.unwrap() {
            legacy_ok += 1;
        }
    }
    let legacy_conflicts = legacy_store.cas_conflicts.load(Ordering::SeqCst);
    let legacy_commits = legacy_store.commit_successes.load(Ordering::SeqCst);

    // 2. Coalesced coordinator: 32 concurrent async tasks updating distinct
    //    DAG nodes on the same project simultaneously via `commit_dag_transition_with_cas`.
    let coalesced_store = Arc::new(CasBenchStore::new(500));
    coalesced_store.seed_running_nodes(OWNER, PROJECT, WORKERS);
    let routes = NativeRoutes::with_store(
        Arc::clone(&coalesced_store) as Arc<dyn crate::routes::ApiStoragePort>
    );
    let barrier = Arc::new(tokio::sync::Barrier::new(WORKERS));
    let start = std::time::Instant::now();
    let mut jobs = tokio::task::JoinSet::new();
    for i in 0..WORKERS {
        let routes = Arc::clone(&routes);
        let barrier = Arc::clone(&barrier);
        jobs.spawn(async move {
            barrier.wait().await;
            let node_id = format!("node-{i:02}");
            commit_dag_transition_with_cas(
                &routes,
                OWNER,
                PROJECT,
                |snapshot| {
                    let node = snapshot
                        .nodes
                        .get_mut(&node_id)
                        .ok_or_else(|| DispatchError::NotFound(format!("missing {node_id}")))?;
                    node.state = TaskNodeState::Succeeded {
                        worker_conv_id: format!("worker-{OWNER}-{i:02}"),
                        completed_at_ms: 2_000,
                        landed_sha: Some(format!("sha-{i:02}")),
                        note: None,
                    };
                    Ok(i)
                },
                None,
            )
            .await
        });
    }
    let mut succeeded = 0usize;
    while let Some(res) = jobs.join_next().await {
        assert!(
            res.unwrap().is_ok(),
            "every concurrent DAG update must succeed with zero CAS starvation"
        );
        succeeded += 1;
    }
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    let coalesced_conflicts = coalesced_store.cas_conflicts.load(Ordering::SeqCst);
    let coalesced_commits = coalesced_store.commit_successes.load(Ordering::SeqCst);
    let coalesced_attempts = coalesced_store.commit_attempts.load(Ordering::SeqCst);

    eprintln!(
        "[BENCH] 32-way DAG dispatch contention: BEFORE(legacy blind CAS) ok={legacy_ok}/{WORKERS} conflicts={legacy_conflicts} commits={legacy_commits} | AFTER(coalesced coordinator) ok={succeeded}/{WORKERS} conflicts={coalesced_conflicts} commits={coalesced_commits} attempts={coalesced_attempts} elapsed={elapsed_ms:.2}ms"
    );

    assert_eq!(
        succeeded, WORKERS,
        "100% (32/32) concurrent updates must succeed"
    );
    assert_eq!(coalesced_conflicts, 0, "zero in-process CAS conflicts");
    assert_eq!(coalesced_attempts, coalesced_commits);
    assert!(
        coalesced_commits < WORKERS,
        "expected coalesced head commits (< {WORKERS}), got {coalesced_commits}"
    );

    // Verify ALL 32 distinct node transitions persisted with zero lost updates.
    let final_snap = load_snapshot(&routes, OWNER, PROJECT).await.unwrap();
    assert_eq!(final_snap.nodes.len(), WORKERS);
    for i in 0..WORKERS {
        let id = format!("node-{i:02}");
        assert!(
            matches!(
                final_snap.nodes[&id].state,
                TaskNodeState::Succeeded { ref landed_sha, .. } if landed_sha.as_deref() == Some(&format!("sha-{i:02}"))
            ),
            "node {id} lost its committed state: {:?}",
            final_snap.nodes[&id].state
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coalesced_batch_isolates_per_caller_business_errors_from_siblings() {
    use std::sync::atomic::Ordering;

    let store = Arc::new(CasBenchStore::new(500));
    store.seed_running_nodes(7, "/workspace/proj-err-iso", 8);
    let routes =
        NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>);
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let mut jobs = tokio::task::JoinSet::new();
    for i in 0..8usize {
        let routes = Arc::clone(&routes);
        let barrier = Arc::clone(&barrier);
        jobs.spawn(async move {
            barrier.wait().await;
            let node_id = format!("node-{i:02}");
            let result = commit_dag_transition_with_cas(
                &routes,
                7,
                "/workspace/proj-err-iso",
                |snapshot| {
                    if i == 0 || i == 3 {
                        // Even if a failing caller mutates candidate before
                        // returning Err, its mutation must be rolled back.
                        snapshot.nodes.clear();
                        return Err(DispatchError::Invalid(format!("rejected-{i}")));
                    }
                    let n = snapshot.nodes.get_mut(&node_id).unwrap();
                    n.state = TaskNodeState::Succeeded {
                        worker_conv_id: format!("worker-7-{i:02}"),
                        completed_at_ms: 3_000,
                        landed_sha: Some(format!("ok-{i:02}")),
                        note: None,
                    };
                    Ok(i)
                },
                None,
            )
            .await;
            (i, result.is_ok())
        });
    }
    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    while let Some(res) = jobs.join_next().await {
        let (idx, is_ok) = res.unwrap();
        if idx == 0 || idx == 3 {
            assert!(
                !is_ok,
                "caller {idx} should fail with its own business error"
            );
            err_count += 1;
        } else {
            assert!(is_ok, "sibling caller {idx} must commit cleanly");
            ok_count += 1;
        }
    }
    assert_eq!(ok_count, 6);
    assert_eq!(err_count, 2);
    assert_eq!(store.cas_conflicts.load(Ordering::SeqCst), 0);
    let final_snap = load_snapshot(&routes, 7, "/workspace/proj-err-iso")
        .await
        .unwrap();
    assert_eq!(final_snap.nodes.len(), 8);
    assert!(matches!(
        final_snap.nodes["node-00"].state,
        TaskNodeState::Running { .. }
    ));
    assert!(matches!(
        final_snap.nodes["node-01"].state,
        TaskNodeState::Succeeded { .. }
    ));
}

#[tokio::test]
async fn cross_process_head_progress_converges_beyond_max_head_cas_retries() {
    use std::sync::atomic::Ordering;

    let store = Arc::new(CasBenchStore::new(0));
    store.seed_running_nodes(7, "/workspace/proj-xproc", 1);
    // Inject 12 genuine cross-process head advances (> MAX_HEAD_CAS_RETRIES = 8).
    store
        .external_head_bumps_remaining
        .store(MAX_HEAD_CAS_RETRIES + 4, Ordering::SeqCst);
    let routes =
        NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>);

    let (_, _) = commit_dag_transition_with_cas(
        &routes,
        7,
        "/workspace/proj-xproc",
        |snapshot| {
            snapshot.nodes.get_mut("node-00").unwrap().state = TaskNodeState::Succeeded {
                worker_conv_id: "worker-7-00".into(),
                completed_at_ms: 4_000,
                landed_sha: Some("xproc-sha".into()),
                note: None,
            };
            Ok(())
        },
        None,
    )
    .await
    .expect("genuine cross-process progress must converge without retry-cap starvation");

    assert_eq!(
        store.cas_conflicts.load(Ordering::SeqCst),
        MAX_HEAD_CAS_RETRIES + 4
    );
    assert_eq!(store.commit_successes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sweep_active_projects_for_owners_isolates_multiple_owners() {
    struct NoopPort;
    impl DispatchEffectPort for NoopPort {
        fn abort_worker(
            &self,
            _owner_user_id: i64,
            _project_path: &str,
            _command: &AbortWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }
        fn spawn_worker(
            &self,
            _owner_user_id: i64,
            _project_path: &str,
            _command: &SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    let store = Arc::new(CasBenchStore::new(0));
    store.seed_running_nodes(7, "/workspace/owner-7", 1);
    store.seed_running_nodes(9, "/workspace/owner-9", 1);
    let routes =
        NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>);
    let port: Arc<dyn DispatchEffectPort> = Arc::new(NoopPort);

    let outcomes = sweep_active_projects_for_owners(&routes, &[7, 9], Some(port), 5_000).await;
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].0, 7);
    assert!(outcomes[0].1.is_ok());
    assert_eq!(outcomes[1].0, 9);
    assert!(outcomes[1].1.is_ok());
}
