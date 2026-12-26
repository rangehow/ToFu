use super::*;
use crate::engine::stop_attribution::{RestartIdentity, RestartLookup, StopAttribution};
use std::sync::Barrier;

fn make_reg(owner: u64, task: &str, conv: &str, cancel: &CancelToken) -> ActiveTurnRegistration {
    ActiveTurnRegistration {
        owner_user_id: owner,
        task_id: task.into(),
        conversation_id: conv.into(),
        turn_id: format!("turn-{task}"),
        attempt_id: format!("att-{task}"),
        status: "running".into(),
        cancel: cancel.clone(),
        pid: None,
    }
}

#[test]
fn admission_enforces_positive_owner_unique_task_quiesce_and_concurrent_exclusivity() {
    let registry = ActiveTurnRegistry::new();
    let cancel = CancelToken::new();

    assert_eq!(
        registry
            .register(make_reg(0, "t-zero", "c1", &cancel))
            .err(),
        Some("active turn registration requires positive owner_user_id and non-empty task_id")
    );
    assert_eq!(
        registry.register(make_reg(7, "", "c1", &cancel)).err(),
        Some("active turn registration requires positive owner_user_id and non-empty task_id")
    );

    // Concurrent admission race on the exact same `task_id`: strictly one wins.
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let reg = Arc::clone(&registry);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let c = CancelToken::new();
            b.wait();
            match reg.register(make_reg(7, "t-race", "c1", &c)) {
                Ok(guard) => {
                    assert_eq!(guard.task_id(), "t-race");
                    Ok(guard)
                }
                Err(msg) => Err(msg),
            }
        }));
    }
    let mut winners = Vec::new();
    let mut losers = Vec::new();
    for h in handles {
        match h.join().unwrap() {
            Ok(guard) => winners.push(guard),
            Err(msg) => losers.push(msg),
        }
    }
    assert_eq!(
        winners.len(),
        1,
        "exactly one concurrent registrant must win"
    );
    assert_eq!(
        losers,
        vec!["task_id is already registered as an active turn"; 3]
    );
    assert_eq!(registry.active_count(), 1);
    drop(winners);
    assert_eq!(registry.active_count(), 0);

    // Settled task is evicted when the same `task_id` re-registers cleanly.
    assert_eq!(registry.list_tasks_owned(7, true).len(), 1);
    assert_eq!(
        registry.list_tasks_owned(7, true)[0]["settled"],
        json!(true)
    );
    let re_guard = registry
        .register(make_reg(7, "t-race", "c1", &CancelToken::new()))
        .unwrap();
    let tasks = registry.list_tasks_owned(7, true);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["active"], json!(true));
    assert_eq!(tasks[0]["settled"], json!(false));
    drop(re_guard);

    // Quiesce closes admission permanently and idempotently.
    assert!(!registry.is_quiescing());
    registry.begin_quiesce();
    registry.begin_quiesce();
    assert!(registry.is_quiescing());
    assert_eq!(
        registry
            .register(make_reg(7, "t-after-quiesce", "c1", &CancelToken::new()))
            .err(),
        Some(REFUSED_BY_PLANNED_RESTART)
    );
}

#[test]
fn owner_scoped_listing_views_and_settled_eviction_never_leak_foreign_tasks() {
    let registry = ActiveTurnRegistry::new();
    let c7 = CancelToken::new();
    let c8 = CancelToken::new();
    let g7 = registry.register(make_reg(7, "t-7", "c-7", &c7)).unwrap();
    let g8 = registry.register(make_reg(8, "t-8", "c-8", &c8)).unwrap();
    registry.set_work_unit("t-7", Some(json!({"kind": "plan"})));

    assert_eq!(registry.list_owned(7).len(), 1);
    assert_eq!(registry.list_owned(7)[0]["id"], "t-7");
    assert_eq!(registry.list_owned(8).len(), 1);
    assert_eq!(registry.list_owned(8)[0]["id"], "t-8");
    assert!(registry.list_owned(99).is_empty());

    let view7 = registry
        .task_view_owned(7, "t-7")
        .expect("owner 7 sees t-7");
    assert_eq!(view7["task"]["id"], "t-7");
    assert_eq!(view7["workUnit"], json!({"kind": "plan"}));
    assert_eq!(registry.task_view_owned(8, "t-7"), None);
    assert_eq!(registry.task_view_owned(7, "t-8"), None);

    // Active task removal refuses for owner, hides existence for foreign owner.
    assert_eq!(
        registry.remove_settled_task_owned(7, "t-7"),
        Some(json!({"removed": false, "reason": "task_still_active", "taskId": "t-7"}))
    );
    assert_eq!(registry.remove_settled_task_owned(8, "t-7"), None);

    // Dropping guard transitions to settled; foreign owner still sees None.
    drop(g7);
    assert_eq!(registry.list_tasks_owned(7, false).len(), 0);
    let with_settled = registry.list_tasks_owned(7, true);
    assert_eq!(with_settled.len(), 1);
    assert_eq!(with_settled[0]["settled"], json!(true));
    assert_eq!(with_settled[0]["workUnit"], json!({"kind": "plan"}));
    assert_eq!(registry.remove_settled_task_owned(8, "t-7"), None);

    // Owner removes settled task once; second removal returns None.
    assert_eq!(
        registry.remove_settled_task_owned(7, "t-7"),
        Some(json!({"removed": true, "taskId": "t-7"}))
    );
    assert_eq!(registry.remove_settled_task_owned(7, "t-7"), None);
    assert!(registry.list_tasks_owned(7, true).is_empty());

    // Unregistering unknown task returns false cleanly.
    assert!(!registry.unregister("does-not-exist"));
    drop(g8);
}

#[test]
fn abort_interrupt_foreground_handoff_and_lock_free_cancel_hooks() {
    let registry = ActiveTurnRegistry::new();
    let turn_cancel = CancelToken::new();
    let _guard = registry
        .register(make_reg(7, "t-fg", "c-fg", &turn_cancel))
        .unwrap();

    // Hook re-entering registry during `cancel_task`/`cancel_all` MUST NOT deadlock.
    let reg_in_hook = Arc::clone(&registry);
    let hook_count = Arc::new(AtomicUsize::new(999));
    let hook_count_bg = Arc::clone(&hook_count);
    let c_hook = CancelToken::new();
    let _g_hook = registry
        .register(make_reg(7, "t-hook", "c-hook", &c_hook))
        .unwrap();
    let _cancel_guard = c_hook.on_cancel(move || {
        hook_count_bg.store(reg_in_hook.active_count(), Ordering::SeqCst);
    });
    assert!(registry.cancel_task("t-hook", "storage_cancel"));
    assert_eq!(hook_count.load(Ordering::SeqCst), 2);
    assert!(!registry.cancel_task("t-hook", "second_cancel"));
    assert!(!registry.cancel_task("t-missing", "no_such_task"));

    // Interrupt before any foreground command reports `no_active_command`.
    assert_eq!(
        registry.interrupt_owned(7, "t-fg", "user_abort"),
        Some(json!({"interrupted": false, "reason": "no_active_command"}))
    );
    assert_eq!(registry.interrupt_owned(8, "t-fg", "user_abort"), None);

    // Register a foreground command bound to round 2; `interrupt_owned` cancels
    // ONLY the command token, leaving the Turn's CancelToken untouched!
    let cmd_interrupt = CancelToken::new();
    let round_guard = registry.bind_command_round("t-fg", "call-1", 2).unwrap();
    let handoff: BackgroundHandoffFn = Arc::new(|_deadline| Some("bg_handoff_1".into()));
    registry.register_foreground_command(
        "t-fg",
        "call-1",
        4242,
        cmd_interrupt.clone(),
        Arc::clone(&handoff),
    );
    assert!(registry.task_has_live_commands("t-fg"));

    // Wrong round/call reports `no_active_command`; exact round confirms handoff.
    assert_eq!(
        registry.background_command(7, "t-fg", 99, "call-1"),
        Some(json!({"backgrounded": false, "reason": "no_active_command"}))
    );
    assert_eq!(
        registry.background_command(7, "t-fg", 2, "call-1"),
        Some(json!({"backgrounded": true, "commandId": "bg_handoff_1"}))
    );
    // Expired deadline yields `handoff_timeout` without calling handoff.
    assert_eq!(
        registry.background_owned(7, "t-fg", 2, "call-1", 1),
        Some(json!({"backgrounded": false, "reason": "handoff_timeout"}))
    );
    assert_eq!(registry.background_command(8, "t-fg", 2, "call-1"), None);

    // Interrupting cancels only the foreground command slot.
    assert_eq!(
        registry.interrupt_owned(7, "t-fg", "user_abort"),
        Some(json!({"interrupted": true, "pid": 4242}))
    );
    assert!(cmd_interrupt.is_cancelled());
    assert!(!turn_cancel.is_cancelled());

    // `claim_background_command` rejects cancelled foreground command.
    assert!(registry
        .claim_background_command(7, "t-fg", 4242, None)
        .is_none());

    // Register a fresh un-cancelled command and claim it atomically once.
    let fresh_int = CancelToken::new();
    registry.register_foreground_command("t-fg", "call-1", 4343, fresh_int, handoff);
    let claimed = registry
        .claim_background_command(
            7,
            "t-fg",
            4343,
            Some(Instant::now() + Duration::from_secs(5)),
        )
        .expect("live command claim must succeed");
    assert_eq!(claimed.1, "c-fg");
    assert!(registry
        .claim_background_command(7, "t-fg", 4343, None)
        .is_none());
    registry.clear_foreground_command("t-fg", 4242);
    assert!(!registry.task_has_live_commands("t-fg"));
    drop(round_guard);

    // Non-running status refuses interrupt & background.
    registry.set_status("t-fg", "paused");
    assert_eq!(
        registry.interrupt_owned(7, "t-fg", "user_abort"),
        Some(json!({"interrupted": false, "reason": "task_not_running"}))
    );
    assert_eq!(
        registry.background_command(7, "t-fg", 2, "call-1"),
        Some(json!({"backgrounded": false, "reason": "task_not_running"}))
    );

    // Owner abort fires turn CancelToken; foreign abort returns None.
    assert_eq!(registry.abort_owned(8, "t-fg", "foreign"), None);
    assert_eq!(
        registry.abort_owned(7, "t-fg", "user_abort"),
        Some(json!({"aborting": true, "alreadyCancelled": false, "status": "paused"}))
    );
    assert_eq!(turn_cancel.reason().as_deref(), Some("user_abort"));
}

#[test]
fn client_tool_resolution_stdin_guidance_steers_compaction_retry_and_stop_attribution() {
    let registry = ActiveTurnRegistry::new();
    let cancel = CancelToken::new();
    let guard = registry
        .register(make_reg(7, "t-io", "conv-io", &cancel))
        .unwrap();

    // 1. Client tool waiter: owner-scoped, single-resolution, unblocks waiter deterministically.
    assert!(registry
        .open_client_tool(8, "t-io", "call-1".into())
        .is_none());
    let waiter = registry
        .open_client_tool(7, "t-io", "call-1".into())
        .expect("owner opens client tool waiter");
    assert!(
        registry
            .open_client_tool(7, "t-io", "call-1".into())
            .is_none(),
        "duplicate open for same call_id must refuse"
    );
    let params = ActiveTurnRegistry::client_tool_callback_params(
        "t-io",
        &json!({"call_id": "call-1", "content": "client-ok"}),
    )
    .expect("valid client callback params");
    assert!(!registry.resolve_client_tool(8, "t-io", &params));
    let reg_bg = Arc::clone(&registry);
    let params_bg = params.clone();
    let resolver = thread::spawn(move || reg_bg.resolve_client_tool(7, "t-io", &params_bg));
    let outcome = waiter.wait(Duration::from_secs(5));
    assert!(resolver.join().unwrap());
    match outcome {
        ClientToolOutcome::Answered(reply) => {
            assert_eq!(reply.content, "client-ok");
            assert!(!reply.is_error);
        }
        ClientToolOutcome::Cancelled => panic!("expected Answered, got Cancelled"),
        ClientToolOutcome::TimedOut => panic!("expected Answered, got TimedOut"),
    }
    // Second delivery is rejected; dropping waiter unregisters slot.
    assert!(!registry.resolve_client_tool(7, "t-io", &params));
    drop(waiter);

    // 2. Stdin response returns false when no waiter registered.
    assert!(!registry.respond_to_command_stdin(7, "no-such-stdin", Some("yes\n")));
    assert!(!registry.respond_to_command_stdin(7, "no-such-stdin", None));

    // 3. Guidance answers and steers preserve FIFO order and owner isolation.
    assert_eq!(registry.resolve_guidance_owned(8, "t-io", "no"), None);
    assert_eq!(
        registry.resolve_guidance_owned(7, "t-io", "first"),
        Some(json!({"resolved": true}))
    );
    assert_eq!(
        registry.resolve_guidance_owned(7, "t-io", "second"),
        Some(json!({"resolved": true}))
    );
    assert_eq!(
        registry.drain_guidance_answers("t-io"),
        vec!["first".to_owned(), "second".to_owned()]
    );
    assert!(registry.drain_guidance_answers("t-io").is_empty());

    assert_eq!(registry.enqueue_steer(7, "t-io", json!({"n": 1})), Ok(1));
    assert_eq!(registry.enqueue_steer(7, "t-io", json!({"n": 2})), Ok(2));
    assert_eq!(
        registry.drain_steers("t-io"),
        vec![json!({"n": 1}), json!({"n": 2})]
    );
    assert!(registry.drain_steers("missing").is_empty());

    // 4. Compaction retry attachment enforces unique candidate, verifier, and single request_id.
    let identity = StorageIdentity {
        owner_user_id: 7,
        conversation_id: "conv-io".into(),
        task_id: "t-io".into(),
        turn_id: "turn-t-io".into(),
        attempt_id: "att-t-io".into(),
    };
    let worker = WorkerClaim {
        worker_id: "w-1".into(),
        fencing_token: 3,
    };
    registry.begin_compaction_retry(&identity, &worker, "tenant-a", 12);
    // Failed verifier refuses.
    assert_eq!(
        registry.attach_scheduled_compaction(7, "tenant-a", "conv-io", "req-1", |_, _, _| false),
        None
    );
    // Wrong tenant refuses.
    assert_eq!(
        registry.attach_scheduled_compaction(7, "tenant-b", "conv-io", "req-1", |_, _, _| true),
        None
    );
    // Valid attachment succeeds and is idempotent for same `request_id`, refuses different one.
    assert_eq!(
        registry.attach_scheduled_compaction(
            7,
            "tenant-a",
            "conv-io",
            "req-1",
            |id, claim, rev| id.attempt_id == "att-t-io" && claim.fencing_token == 3 && rev == 12
        ),
        Some("att-t-io".into())
    );
    assert_eq!(
        registry.attach_scheduled_compaction(7, "tenant-a", "conv-io", "req-1", |_, _, _| true),
        Some("att-t-io".into())
    );
    assert_eq!(
        registry.attach_scheduled_compaction(7, "tenant-a", "conv-io", "req-2", |_, _, _| true),
        None
    );
    assert_eq!(
        registry.end_compaction_retry("t-io", "att-t-io"),
        Some("req-1".into())
    );

    // 5. Stop attribution stamps live attempts and falls back after unregister only on matching cause.
    let restart = RestartIdentity::from_supervisor_record(
        &json!({"managerPid": 99u64, "lastRestart": {"restartId": "r-9", "source": "restart", "cause": "restart"}}),
        Some(99),
    )
    .unwrap();
    let attr =
        StopAttribution::new("planned_restart", RestartLookup::Named(restart), true).unwrap();
    assert_eq!(registry.cancel_all_for_stop(&attr), 1);
    assert_eq!(
        registry.stop_attribution_for("t-io", "planned_restart"),
        Some(attr.clone())
    );
    assert_eq!(registry.stop_attribution_for("t-io", "user_abort"), None);
    drop(guard);
    assert_eq!(
        registry.stop_attribution_for("t-io", "planned_restart"),
        Some(attr)
    );
    assert_eq!(registry.active_count(), 0);
}

#[test]
fn interrupt_owned_drops_lock_before_cancel_hook_and_abort_reports_already_cancelled() {
    let registry = ActiveTurnRegistry::new();
    let turn_cancel = CancelToken::new();
    let _guard = registry
        .register(ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "t-lock".into(),
            conversation_id: "c-lock".into(),
            turn_id: "turn-lock".into(),
            attempt_id: "att-lock".into(),
            status: "running".into(),
            cancel: turn_cancel.clone(),
            pid: None,
        })
        .unwrap();

    // Register a foreground command whose cancel hook re-enters ActiveTurnRegistry.
    let cmd_cancel = CancelToken::new();
    let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_ran_c = Arc::clone(&hook_ran);
    let reg_c = Arc::clone(&registry);
    let _hook = cmd_cancel.on_cancel(move || {
        // Would self-deadlock if `interrupt_owned` held `self.turns` across `.cancel()`.
        let listed = reg_c.list_owned(7);
        assert_eq!(listed.len(), 1);
        hook_ran_c.store(true, Ordering::SeqCst);
    });
    registry.register_foreground_command(
        "t-lock",
        "call-lock",
        12345,
        cmd_cancel,
        Arc::new(|_| None),
    );
    let res = registry
        .interrupt_owned(7, "t-lock", "user_abort")
        .expect("interrupt_owned must succeed");
    assert_eq!(res["interrupted"], true);
    assert!(hook_ran.load(Ordering::SeqCst));

    // `abort_owned` emits `alreadyCancelled: false` first, then `true`.
    let first = registry.abort_owned(7, "t-lock", "user_abort").unwrap();
    assert_eq!(first["aborting"], true);
    assert_eq!(first["alreadyCancelled"], false);
    let second = registry.abort_owned(7, "t-lock", "user_abort").unwrap();
    assert_eq!(second["aborting"], true);
    assert_eq!(second["alreadyCancelled"], true);
}

#[test]
fn settled_turns_prunes_expired_entries_under_retention_policy() {
    let registry = ActiveTurnRegistry::new();
    {
        let mut settled = registry.settled_turns.lock().unwrap();
        settled.insert(
            "t-old".into(),
            SettledTaskEntry {
                owner_user_id: 7,
                started_at_ms: 1,
                finished_at_ms: 1,
                task_id: "t-old".into(),
                snapshot: json!({"id": "t-old", "active": false, "settled": true}),
            },
        );
    }
    let listed = registry.list_tasks_owned(7, true);
    assert!(
        listed.is_empty(),
        "expired settled_turns entry must be pruned on listing: {listed:?}"
    );
}
