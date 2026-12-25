//! Paper/code goal-gap wake gating and Track C4 verification tests.

use super::*;

const GOAL_GAP_GREEN_TEX: &str = r#"\documentclass[10pt,twocolumn]{article}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{hyperref}
\usepackage{icml2026}
\title{Deterministic Submission Readiness}
\author{Anonymous}
\begin{document}
\maketitle
\begin{abstract}
We present a deterministic submission readiness projection for research manuscripts with hyperparameter reporting.
\end{abstract}
\section{Introduction}
This paper evaluates readiness using reproducible batch size and random seed reporting.
Figure~\ref{fig:overview} summarizes the deterministic readiness pipeline.
\begin{figure}[t]
\begin{tikzpicture}
\node[font=\small] {Encoder};
\end{tikzpicture}
\caption{Deterministic readiness overview.}
\label{fig:overview}
\end{figure}
\label{tofu-pipeline-body-end}
\bibliography{refs}
\end{document}
"#;

fn write_goal_gap_paper(project_dir: &std::path::Path, tex: &str) {
    std::fs::create_dir_all(project_dir).expect("mkdir paper project");
    std::fs::write(project_dir.join("main.tex"), tex).expect("write main.tex");
    std::fs::write(project_dir.join("refs.bib"), "").expect("write refs.bib");
    std::fs::create_dir_all(project_dir.join(".tofu")).expect("mkdir .tofu");
    std::fs::write(
        project_dir.join(".tofu_paper_meta.json"),
        r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#,
    )
    .expect("write meta");
}

fn goal_gap_red_tex() -> String {
    GOAL_GAP_GREEN_TEX.replace("\\begin{document}", "\\linespread{0.9}\n\\begin{document}")
}

fn goal_gap_amber_tex() -> String {
    GOAL_GAP_GREEN_TEX.replace("\\usepackage{microtype}\n", "")
}

fn seed_watchdog_review_environment(
    store: &Arc<InMemoryDispatchStore>,
    owner: i64,
    data_dir: &std::path::Path,
    project_bindings: &[(&str, &str)],
) -> (std::path::PathBuf, std::path::PathBuf) {
    let router_home =
        crate::routes::resolve_realpath_lexical(&data_dir.join("router").join(owner.to_string()));
    let watchdog_home =
        crate::routes::resolve_realpath_lexical(&router_home.join(".tofu-watchdog"));
    let router_digest = crate::routes::sha256_hex(
        crate::routes::normalize_project_path(&router_home.to_string_lossy()).as_bytes(),
    );
    let wd_digest = crate::routes::sha256_hex(
        crate::routes::normalize_project_path(&watchdog_home.to_string_lossy()).as_bytes(),
    );
    {
        let mut recs = store.records.lock().unwrap();
        recs.insert(
            (
                "project.coordination.binding.v1".into(),
                format!("{owner}:{router_digest}"),
            ),
            (
                1,
                json!({
                    "conversationId": "coordinator-global",
                    "projectPath": router_home.to_string_lossy(),
                }),
            ),
        );
        recs.insert(
            (
                "project.coordination.binding.v1".into(),
                format!("{owner}:{wd_digest}"),
            ),
            (
                1,
                json!({
                    "conversationId": "coordinator-watchdog",
                    "projectPath": watchdog_home.to_string_lossy(),
                }),
            ),
        );
        for (project, conversation_id) in project_bindings {
            let project = crate::routes::normalize_project_path(project);
            let binding_key = format!("{owner}:{}", crate::routes::sha256_hex(project.as_bytes()));
            recs.insert(
                ("project.coordination.binding.v1".into(), binding_key),
                (
                    1,
                    json!({
                        "user_id": owner,
                        "projectPath": project,
                        "conversationId": conversation_id,
                        "availability": "available",
                    }),
                ),
            );
        }
    }
    *store.tasks.lock().unwrap() = vec![json!({
        "id": format!("system-{owner}-router-watchdog-review"),
        "user_id": owner,
        "system_key": "router-watchdog-review",
        "name": "Watchdog review",
        "schedule": "* * * * *",
        "task_type": "router_watchdog_review",
        "command": "Periodic Router Watchdog review",
        "enabled": true,
    })];
    (router_home, watchdog_home)
}

fn stored_watchdog_review_fingerprint(
    store: &Arc<InMemoryDispatchStore>,
    owner: i64,
) -> Option<String> {
    store
        .records
        .lock()
        .unwrap()
        .get(&("watchdog.meta.v1".into(), format!("{owner}:review_state")))
        .and_then(|(_, value)| value["fingerprint"].as_str().map(str::to_owned))
}

fn clear_watchdog_review_fingerprint(store: &Arc<InMemoryDispatchStore>, owner: i64) {
    store
        .records
        .lock()
        .unwrap()
        .remove(&("watchdog.meta.v1".into(), format!("{owner}:review_state")));
}

#[tokio::test]
async fn goal_gap_wakes_once_for_completed_board_red_paper_and_rewakes_only_on_state_change() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
    let owner = 9i64;
    let project_dir = data_dir.join("paper_project");
    write_goal_gap_paper(&project_dir, &goal_gap_red_tex());
    let project = crate::routes::normalize_project_path(
        &std::fs::canonicalize(&project_dir)
            .expect("canonical project")
            .to_string_lossy(),
    );
    seed_watchdog_review_environment(&store, owner, &data_dir, &[(project.as_str(), "coord-red")]);
    let progress_key = tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, &project);
    store.records.lock().unwrap().insert(
        (
            "project.coordinator.progress.v1".into(),
            progress_key.clone(),
        ),
        (
            1,
            json!({
                "taskKeys": ["k1"],
                "board": {
                    "revision": 7,
                    "updatedAt": 1_796_897_350_000i64,
                    "summary": "Completed work",
                    "tasks": [{
                        "title": "Draft the manuscript",
                        "status": "completed",
                        "evidence": "verified: draft complete"
                    }]
                }
            }),
        ),
    );
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });
    let goal_wakes = || {
        port.wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(project_arg, conv, brief)| {
                project_arg == &project && conv == "coord-red" && brief.contains("[Paper goal gap]")
            })
            .count()
    };

    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:11:00",
        1_796_897_460_000,
    )
    .await
    .unwrap();
    assert_eq!(
        goal_wakes(),
        1,
        "completed board + red paper must wake the project Coordinator once"
    );
    {
        let wakes = port.wakes.lock().unwrap();
        let (_, conv, brief) = wakes.last().expect("goal-gap wake");
        assert_eq!(conv, "coord-red");
        assert!(brief.contains("verdict is red"), "brief: {brief}");
        assert!(brief.contains("blocking_gaps:"), "brief: {brief}");
        assert!(brief.contains("next_actions:"), "brief: {brief}");
        assert!(brief.contains(&project), "brief: {brief}");
    }
    let digest_red = stored_watchdog_review_fingerprint(&store, owner).expect("fingerprint");
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let review = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "watchdog.review")
        .expect("goal-gap watchdog review record");
    assert_eq!(review["action_kind"], json!("goal_gap"));
    assert_eq!(review["severity"], json!("attention"));
    assert_eq!(review["goalVerdict"], json!("red"));
    assert!(review["goalBlockingGaps"]
        .as_array()
        .is_some_and(|gaps| !gaps.is_empty()));
    assert!(review["goalNextActions"]
        .as_array()
        .is_some_and(|actions| !actions.is_empty()));
    assert_eq!(review["stateDigest"], json!(digest_red));
    let wake_record = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "coordinator.wake")
        .expect("coordinator wake record");
    assert_eq!(wake_record["reason"], json!("goal_gap"));
    assert_eq!(wake_record["targetConv"], json!("coord-red"));

    // Same red state on the second periodic evaluation must not re-wake.
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:12:00",
        1_796_897_520_000,
    )
    .await
    .unwrap();
    assert_eq!(goal_wakes(), 1, "unchanged goal state must never re-wake");
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let skipped = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .expect("skipped scheduler record");
    assert_eq!(skipped["reasonCode"], json!("watchdog_state_unchanged"));

    // A real readiness state change (red -> amber) produces a new digest and wakes.
    write_goal_gap_paper(&project_dir, &goal_gap_amber_tex());
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:13:00",
        1_796_897_580_000,
    )
    .await
    .unwrap();
    assert_eq!(goal_wakes(), 2, "changed blocker state must wake");
    {
        let wakes = port.wakes.lock().unwrap();
        let (_, conv, brief) = wakes.last().expect("amber goal-gap wake");
        assert_eq!(conv, "coord-red");
        assert!(brief.contains("verdict is amber"), "brief: {brief}");
    }
    let digest_amber = stored_watchdog_review_fingerprint(&store, owner).expect("fingerprint");
    assert_ne!(digest_red, digest_amber);

    // Green verdict means the objective is met: no goal-gap wake.
    write_goal_gap_paper(&project_dir, GOAL_GAP_GREEN_TEX);
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:14:00",
        1_796_897_640_000,
    )
    .await
    .unwrap();
    assert_eq!(goal_wakes(), 2, "green verdict must not wake");
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let skipped = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .expect("green scheduler record");
    assert_eq!(skipped["reasonCode"], json!("watchdog_no_attention"));
}

#[tokio::test]
async fn goal_gap_wakes_empty_board_and_skips_live_conversation_and_owner_only_waits() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
    let owner = 9i64;
    let project_dir = data_dir.join("empty_board_paper");
    write_goal_gap_paper(&project_dir, &goal_gap_red_tex());
    let project = crate::routes::normalize_project_path(
        &std::fs::canonicalize(&project_dir)
            .expect("canonical project")
            .to_string_lossy(),
    );
    seed_watchdog_review_environment(
        &store,
        owner,
        &data_dir,
        &[(project.as_str(), "coord-empty")],
    );
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });
    let goal_wakes = || {
        port.wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(project_arg, conv, brief)| {
                project_arg == &project
                    && conv == "coord-empty"
                    && brief.contains("[Paper goal gap]")
            })
            .count()
    };

    // Empty board (no progress record at all) + red paper wakes once.
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T11:11:00",
        1_796_901_060_000,
    )
    .await
    .unwrap();
    assert_eq!(goal_wakes(), 1, "empty board + red paper must wake once");

    // A live Conversation for the bound project suppresses the goal-gap wake.
    store.active_jobs.lock().unwrap().push(json!({
        "taskId": "conversation-attempt:goal-gap-live-1",
        "taskKind": "conversation-attempt",
        "status": "running",
        "payload": {"conversationId": "coord-empty"},
    }));
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T11:12:00",
        1_796_901_120_000,
    )
    .await
    .unwrap();
    assert_eq!(
        goal_wakes(),
        1,
        "live active Conversation must suppress the goal-gap wake"
    );
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let skipped = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .expect("live skip scheduler record");
    assert_eq!(skipped["reasonCode"], json!("watchdog_no_attention"));

    // Once the live work ends, the same unchanged red goal wakes again because
    // the previous observation stored no goal-gap attention.
    store.active_jobs.lock().unwrap().clear();
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T11:13:00",
        1_796_901_180_000,
    )
    .await
    .unwrap();
    assert_eq!(
        goal_wakes(),
        2,
        "idle project re-wakes after live work ends"
    );

    // A pending owner-only wait owns the project's attention: no goal-gap wake.
    let progress_key = tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, &project);
    store.records.lock().unwrap().insert(
        ("project.coordinator.progress.v1".into(), progress_key),
        (
            1,
            json!({
                "taskKeys": ["owner-wait"],
                "board": {
                    "revision": 3,
                    "updatedAt": 1_796_901_200_000i64,
                    "summary": "Waiting for the owner's choice",
                    "tasks": [{
                        "title": "Owner chooses arming flag",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_external_resource",
                            "resource": "Owner choice",
                            "check": "owner 在本对话的答复",
                            "ownerAction": "在本对话回答：选 A 还是 B"
                        }
                    }]
                }
            }),
        ),
    );
    clear_watchdog_review_fingerprint(&store, owner);
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T11:14:00",
        1_796_901_240_000,
    )
    .await
    .unwrap();
    assert_eq!(
        goal_wakes(),
        2,
        "owner-only pending blocker must suppress the goal-gap wake"
    );
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let skipped = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .expect("owner-only skip scheduler record");
    assert_eq!(skipped["reasonCode"], json!("watchdog_no_attention"));
}

#[tokio::test]
async fn track_c4_once_last_run_dependency_evidence_code_goal_gap_and_stalled_attention() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
    let owner = 19i64;
    let router_home =
        crate::routes::resolve_realpath_lexical(&data_dir.join("router").join(owner.to_string()));
    let watchdog_home =
        crate::routes::resolve_realpath_lexical(&router_home.join(".tofu-watchdog"));
    let router_digest = crate::routes::sha256_hex(
        crate::routes::normalize_project_path(&router_home.to_string_lossy()).as_bytes(),
    );
    let wd_digest = crate::routes::sha256_hex(
        crate::routes::normalize_project_path(&watchdog_home.to_string_lossy()).as_bytes(),
    );

    // 1. `@once:` task with non-empty `last_run` must NOT re-enter due_items or emit claim_not_granted!
    *store.tasks.lock().unwrap() = vec![json!({
        "id": "once-already-claimed",
        "user_id": owner,
        "name": "Watchdog recheck once",
        "schedule": "@once:1796897000000",
        "task_type": "agent",
        "command": "noop",
        "enabled": true,
        "run_count": 0,
        "last_run": "2026-12-10T10:10:00Z"
    })];
    store
        .claim_refused
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });
    let ran = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:11:00",
        1_796_897_460_000,
    )
    .await
    .unwrap();
    assert_eq!(ran, 0, "claimed @once: task with last_run must not re-fire");
    let audit = read_dispatch_lead_audit_records(&logs_dir);
    assert!(
        !audit
            .iter()
            .any(|r| r["reasonCode"] == json!("claim_not_granted")),
        "claimed @once: task must not spam claim_not_granted: {audit:?}"
    );
    store
        .claim_refused
        .store(false, std::sync::atomic::Ordering::SeqCst);

    // 2. Real evidence_rows + dependency_phases in inspect_board_revival_attention:
    //    blocked_by_dependency whose upstream assignment completed promotes to ready_to_dispatch,
    //    and unlinked in_progress surfaces as unverified_in_progress!
    let dep_proj = tmp.path().join("dep-proj");
    std::fs::create_dir_all(&dep_proj).unwrap();
    let dep_proj_str = crate::routes::normalize_project_path(&dep_proj.to_string_lossy());
    let dep_bind_key = format!(
        "{owner}:{}",
        crate::routes::sha256_hex(dep_proj_str.as_bytes())
    );
    let dep_board_key =
        tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, &dep_proj_str);

    // 3. Code-repo goal gap detection: idle code repo with empty/terminal board,
    //    0 live workers, and 1 unreviewed completed worker + 1 ahead integration ref!
    let code_proj = tmp.path().join("code-repo");
    std::fs::create_dir_all(&code_proj).unwrap();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&code_proj)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["config", "user.email", "test@example.test"]);
    std::fs::write(code_proj.join("lib.rs"), "pub fn a() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "base"]);
    run_git(&["checkout", "-b", "worker/asgn-code-1"]);
    std::fs::write(code_proj.join("feat.rs"), "pub fn b() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "feat"]);
    run_git(&["checkout", "main"]);
    let int_land = tofu_project::git_landing_engine::land_to_integration_ref(
        &code_proj,
        "worker/asgn-code-1",
        "",
    )
    .unwrap();
    assert_eq!(int_land["status"], json!("landed_integration"));
    let code_proj_str = crate::routes::normalize_project_path(&code_proj.to_string_lossy());
    let code_bind_key = format!(
        "{owner}:{}",
        crate::routes::sha256_hex(code_proj_str.as_bytes())
    );
    let code_board_key =
        tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, &code_proj_str);

    {
        let mut recs = store.records.lock().unwrap();
        recs.insert(
            ("project.coordination.binding.v1".into(), format!("{owner}:{router_digest}")),
            (1, json!({"conversationId": "coord-router", "projectPath": router_home.to_string_lossy()})),
        );
        recs.insert(
            ("project.coordination.binding.v1".into(), format!("{owner}:{wd_digest}")),
            (1, json!({"conversationId": "coord-wd", "projectPath": watchdog_home.to_string_lossy()})),
        );
        recs.insert(
            ("project.coordination.binding.v1".into(), dep_bind_key),
            (1, json!({"user_id": owner, "projectPath": dep_proj_str, "conversationId": "coord-dep", "availability": "available"})),
        );
        recs.insert(
            ("project.coordinator.progress.v1".into(), dep_board_key),
            (
                1,
                json!({
                    "taskKeys": ["kd1", "kd2"],
                    "board": {
                        "revision": 1,
                        "tasks": [
                            {
                                "title": "Downstream after done dep",
                                "status": "pending",
                                "blocker": {
                                    "kind": "blocked_by_dependency",
                                    "assignmentId": "asgn-up-complete",
                                    "grantRevision": 1
                                }
                            },
                            {
                                "title": "Bare unlinked in progress",
                                "status": "in_progress"
                            }
                        ]
                    }
                }),
            ),
        );
        recs.insert(
            (
                tofu_contracts::worker_assignment::NAMESPACE.into(),
                format!("{owner}:asgn-up-complete"),
            ),
            (
                1,
                json!({
                    "owner": owner,
                    "assignment_id": "asgn-up-complete",
                    "parent_conversation_id": "coord-dep",
                    "project_path": dep_proj_str,
                    "status": "completed",
                    "review_status": "accepted"
                }),
            ),
        );
        recs.insert(
            ("project.coordination.binding.v1".into(), code_bind_key),
            (1, json!({"user_id": owner, "projectPath": code_proj_str, "conversationId": "coord-code", "availability": "available"})),
        );
        recs.insert(
            ("project.coordinator.progress.v1".into(), code_board_key),
            (
                1,
                json!({"taskKeys": [], "board": {"revision": 1, "tasks": []}}),
            ),
        );
        recs.insert(
            (
                tofu_contracts::worker_assignment::NAMESPACE.into(),
                format!("{owner}:asgn-code-1"),
            ),
            (
                1,
                json!({
                    "owner": owner,
                    "assignment_id": "asgn-code-1",
                    "parent_conversation_id": "coord-code",
                    "project_path": code_proj_str,
                    "status": "completed",
                    "review_status": Value::Null
                }),
            ),
        );
    }

    let attention = inspect_board_revival_attention(
        &routes,
        owner,
        &router_home.to_string_lossy(),
        &watchdog_home.to_string_lossy(),
        &HashSet::new(),
    )
    .await;
    let dep_item = attention
        .projects
        .iter()
        .find(|p| p.conversation_id == "coord-dep")
        .expect("coord-dep must be flagged");
    assert_eq!(dep_item.ready_to_dispatch, 1, "{dep_item:?}");
    assert_eq!(dep_item.unverified_in_progress, 1, "{dep_item:?}");

    let code_item = attention
        .projects
        .iter()
        .find(|p| p.conversation_id == "coord-code")
        .expect("coord-code must surface code_goal_gap");
    let code_gap = code_item.code_goal_gap.as_ref().expect("code_goal_gap");
    assert_eq!(
        code_gap.unreviewed_completed_workers,
        vec!["asgn-code-1".to_owned()]
    );
    assert!(
        code_gap
            .unlanded_integration_refs
            .iter()
            .any(|r| r.contains("refs/heads/tofu/integration/main")),
        "{code_gap:?}"
    );

    // 4. When watchdog_state_unchanged suppresses a repeat review of an actively
    //    stuck board, a durable `router.owner.attention.v1` record is emitted!
    *store.tasks.lock().unwrap() = vec![json!({
        "id": "system-19-router-watchdog-review",
        "user_id": owner,
        "system_key": "router-watchdog-review",
        "name": "Watchdog review",
        "schedule": "* * * * *",
        "task_type": "router_watchdog_review",
        "command": "Periodic Router Watchdog review",
        "enabled": true
    })];
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:12:00",
        1_796_897_520_000,
    )
    .await
    .unwrap();
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:13:00",
        1_796_897_580_000,
    )
    .await
    .unwrap();
    let owner_attn_ns = tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE;
    let stalled_records: Vec<Value> = store
        .records
        .lock()
        .unwrap()
        .iter()
        .filter(|((ns, _), _)| ns == owner_attn_ns)
        .map(|(_, (_, v))| v.clone())
        .collect();
    assert_eq!(
        stalled_records.len(),
        1,
        "watchdog_state_unchanged on stuck board must ensure durable owner attention record: {stalled_records:?}"
    );
    assert_eq!(
        stalled_records[0]["kind"],
        json!("coordinator_board_stalled")
    );
    assert_eq!(stalled_records[0]["status"], json!("open"));
}

fn goal_gap_titled_tex(base: &str, title: &str) -> String {
    base.replace("Deterministic Submission Readiness", title)
}

fn goal_gap_green_tex_titled(title: &str) -> String {
    goal_gap_titled_tex(GOAL_GAP_GREEN_TEX, title)
}

fn goal_gap_red_tex_titled(title: &str) -> String {
    goal_gap_titled_tex(&goal_gap_red_tex(), title)
}

fn goal_gap_missing_measurements_tex() -> String {
    "\\documentclass{article}\n\\title{Second Draft Without Measurements}\n\\begin{document}\\maketitle\\section{Introduction}Hi\\end{document}\n"
        .to_owned()
}

fn goal_gap_long_draft_without_appendix_tex(title: &str) -> String {
    let filler =
        "We report reproducible experiments with fixed seeds and measured ablations. ".repeat(90);
    goal_gap_green_tex_titled(title).replace(
        "\\section{Introduction}\nThis paper evaluates readiness using reproducible batch size and random seed reporting.",
        &format!(
            "\\section{{Introduction}}\n{filler}\nThis paper evaluates readiness using reproducible batch size and random seed reporting."
        ),
    )
}

fn canonical_paper_project_path(dir: &std::path::Path) -> String {
    crate::routes::normalize_project_path(
        &std::fs::canonicalize(dir)
            .expect("canonical project")
            .to_string_lossy(),
    )
}

fn multi_project_goal_wakes(port: &Arc<RecordingPort>, project: &str, conv: &str) -> Vec<String> {
    port.wakes
        .lock()
        .unwrap()
        .iter()
        .filter(|(project_arg, conv_arg, brief)| {
            project_arg == project && conv_arg == conv && brief.contains("[Paper goal gap]")
        })
        .map(|(_, _, brief)| brief.clone())
        .collect()
}

#[tokio::test]
async fn goal_gap_wakes_all_projects_and_every_unmet_manuscript_without_skipping_non_primary() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
    let owner = 9i64;

    // Project 1: single red manuscript.
    let red_dir = data_dir.join("project_red");
    write_goal_gap_paper(&red_dir, &goal_gap_red_tex_titled("Red Project Paper"));
    // Project 2: only a green manuscript -> no wake ever.
    let green_dir = data_dir.join("project_green");
    write_goal_gap_paper(
        &green_dir,
        &goal_gap_green_tex_titled("Green Project Paper"),
    );
    // Project 3: primary green + secondary missing all measurements.
    let multi_dir = data_dir.join("project_multi");
    write_goal_gap_paper(
        &multi_dir.join("paper_a_primary"),
        &goal_gap_green_tex_titled("Multi Primary Green Paper"),
    );
    write_goal_gap_paper(
        &multi_dir.join("paper_b_second"),
        &goal_gap_missing_measurements_tex(),
    );

    let red_project = canonical_paper_project_path(&red_dir);
    let green_project = canonical_paper_project_path(&green_dir);
    let multi_project = canonical_paper_project_path(&multi_dir);
    seed_watchdog_review_environment(
        &store,
        owner,
        &data_dir,
        &[
            (red_project.as_str(), "coord-red"),
            (green_project.as_str(), "coord-green"),
            (multi_project.as_str(), "coord-multi"),
        ],
    );
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });

    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T12:11:00",
        1_796_904_660_000,
    )
    .await
    .unwrap();

    let red_wakes = multi_project_goal_wakes(&port, &red_project, "coord-red");
    assert_eq!(
        red_wakes.len(),
        1,
        "red project must wake once: {red_wakes:?}"
    );
    assert!(red_wakes[0].contains("verdict is red"), "{}", red_wakes[0]);

    let green_wakes = multi_project_goal_wakes(&port, &green_project, "coord-green");
    assert!(
        green_wakes.is_empty(),
        "green project must not wake: {green_wakes:?}"
    );

    let multi_wakes = multi_project_goal_wakes(&port, &multi_project, "coord-multi");
    assert_eq!(
        multi_wakes.len(),
        1,
        "primary green + secondary missing measurements must wake: {multi_wakes:?}"
    );
    let brief = &multi_wakes[0];
    assert!(
        brief.contains("verdict is red"),
        "aggregated verdict must be red: {brief}"
    );
    assert!(
        brief.contains("paper_b_second/main.tex"),
        "brief must name the unmet non-primary manuscript: {brief}"
    );
    assert!(
        brief.contains("figure_quality_unverified"),
        "brief must carry the secondary manuscript's measured blocking gap: {brief}"
    );

    let records = read_dispatch_lead_audit_records(&logs_dir);
    let multi_review = records
        .iter()
        .rev()
        .find(|r| {
            r["kind"] == "watchdog.review"
                && r["projectPath"] == json!(multi_project)
                && r["action_kind"] == json!("goal_gap")
        })
        .expect("multi-manuscript goal-gap watchdog record");
    assert_eq!(multi_review["goalVerdict"], json!("red"));
    assert!(multi_review["goalBlockingGaps"]
        .as_array()
        .is_some_and(|gaps| gaps.iter().any(|g| g
            .as_str()
            .is_some_and(|s| s.contains("paper_b_second/main.tex")
                && s.contains("figure_quality_unverified")))));

    // Same state on the next sweep must not re-wake any project.
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T12:12:00",
        1_796_904_720_000,
    )
    .await
    .unwrap();
    assert_eq!(
        multi_project_goal_wakes(&port, &red_project, "coord-red").len(),
        1
    );
    assert_eq!(
        multi_project_goal_wakes(&port, &multi_project, "coord-multi").len(),
        1
    );

    // Fixing the secondary manuscript makes the whole project green -> no new wake.
    write_goal_gap_paper(
        &multi_dir.join("paper_b_second"),
        &goal_gap_green_tex_titled("Multi Secondary Green Paper"),
    );
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T12:13:00",
        1_796_904_780_000,
    )
    .await
    .unwrap();
    assert_eq!(
        multi_project_goal_wakes(&port, &multi_project, "coord-multi").len(),
        1,
        "all-green multi-manuscript project must not wake again"
    );
}

#[tokio::test]
async fn goal_gap_brief_surfaces_non_primary_appendix_and_experiment_evidence_gaps() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
    let owner = 9i64;
    let project_dir = data_dir.join("project_multi_appendix");
    write_goal_gap_paper(
        &project_dir.join("paper_a_primary"),
        &goal_gap_green_tex_titled("Appendix Audit Primary Paper"),
    );
    write_goal_gap_paper(
        &project_dir.join("paper_b_second"),
        &goal_gap_long_draft_without_appendix_tex("Appendix Missing Secondary Paper"),
    );
    let project = canonical_paper_project_path(&project_dir);
    seed_watchdog_review_environment(
        &store,
        owner,
        &data_dir,
        &[(project.as_str(), "coord-appendix")],
    );
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });

    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T13:11:00",
        1_796_908_260_000,
    )
    .await
    .unwrap();

    let wakes = multi_project_goal_wakes(&port, &project, "coord-appendix");
    assert_eq!(wakes.len(), 1, "missing appendix secondary must wake");
    let brief = &wakes[0];
    assert!(
        brief.contains("paper_b_second/main.tex"),
        "brief must name the secondary manuscript: {brief}"
    );
    assert!(
        brief.contains("completeness.appendix_missing"),
        "brief must include the missing appendix gap: {brief}"
    );
    assert!(
        brief.contains("extended per-seed/ablation tables"),
        "brief must include the appendix experiment-evidence requirement: {brief}"
    );
    assert!(
        brief.contains("completeness.section_experiments_thin"),
        "brief must include the thin experiments/evidence gap: {brief}"
    );
}

#[test]
fn paper_goal_gap_unknown_secondary_never_passes_and_green_multi_is_none() {
    let tmp = tempfile::tempdir().expect("tempdir");
    write_goal_gap_paper(
        &tmp.path().join("paper_a_primary"),
        &goal_gap_green_tex_titled("Unknown Secondary Primary Paper"),
    );
    write_goal_gap_paper(
        &tmp.path().join("paper_b_second"),
        &goal_gap_green_tex_titled("Unknown Secondary Second Paper"),
    );
    let canon = std::fs::canonicalize(tmp.path()).expect("canon");
    let input = tofu_paper::project_overview::PaperOverviewInput {
        project_id: "goal-gap-unknown".to_owned(),
        project_path: canon,
        project_name: "goal-gap-unknown".to_owned(),
        asset_url_prefix: String::new(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 0,
    };
    let mut overview = tofu_paper::project_overview::analyze_paper_project(&input);
    assert_eq!(overview.manuscripts.len(), 2);
    assert!(
        overview
            .manuscripts
            .iter()
            .all(|m| m.submission_readiness.verdict == "green"),
        "fixture must start all-green: {:#?}",
        overview
            .manuscripts
            .iter()
            .map(|m| &m.submission_readiness.verdict)
            .collect::<Vec<_>>()
    );
    assert!(paper_goal_gap_from_overview(&overview).is_none());

    // Unknown/missing measurement verdict on a non-primary manuscript never passes.
    let second = overview
        .manuscripts
        .iter_mut()
        .find(|m| m.main_tex_path.as_deref() == Some("paper_b_second/main.tex"))
        .expect("second manuscript");
    second.submission_readiness.verdict = "unknown".to_owned();
    second.submission_readiness.blocking_gaps.clear();
    second.submission_readiness.next_actions.clear();
    second.submission_readiness.reasons.clear();
    let gap =
        paper_goal_gap_from_overview(&overview).expect("unknown secondary must be a goal gap");
    assert_eq!(gap.verdict, "unknown");
    assert!(gap
        .blocking_gaps
        .iter()
        .any(|g| g.contains("paper_b_second/main.tex") && g.contains("unknown")));

    // Empty/unrecognized verdict also maps to unknown, never green.
    let second = overview
        .manuscripts
        .iter_mut()
        .find(|m| m.main_tex_path.as_deref() == Some("paper_b_second/main.tex"))
        .expect("second manuscript");
    second.submission_readiness.verdict = String::new();
    let gap = paper_goal_gap_from_overview(&overview).expect("empty verdict must be a goal gap");
    assert_eq!(gap.verdict, "unknown");

    // A green claim that still carries blocking gaps is downgraded to amber.
    let second = overview
        .manuscripts
        .iter_mut()
        .find(|m| m.main_tex_path.as_deref() == Some("paper_b_second/main.tex"))
        .expect("second manuscript");
    second.submission_readiness.verdict = "green".to_owned();
    second
        .submission_readiness
        .blocking_gaps
        .push("completeness.appendix_missing".to_owned());
    let gap = paper_goal_gap_from_overview(&overview).expect("green with gaps must be a goal gap");
    assert_eq!(gap.verdict, "amber");
    assert!(gap
        .blocking_gaps
        .iter()
        .any(|g| g.contains("paper_b_second/main.tex")
            && g.contains("completeness.appendix_missing")));
}
