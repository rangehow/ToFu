use super::*;

fn history_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tofu-restart-placeholder-{tag}-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_run(dir: &Path, key: &str) -> Value {
    let raw = fs::read_to_string(dir.join(RESTART_HISTORY_FILE)).unwrap();
    let value: Value = serde_json::from_str(&raw).unwrap();
    value.get(key).cloned().unwrap_or(Value::Null)
}

/// A pid that is certainly gone: a child we spawned and reaped.
fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("exit 0")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn throwaway child");
    let pid = child.id();
    child.wait().expect("reap throwaway child");
    pid
}

#[test]
fn a_live_run_is_never_recorded_as_a_crash() {
    let dir = history_dir("live");
    // The engine's own boot marker, written while that engine is alive and
    // serving: it must not carry a verdict for a run that has not ended.
    evaluate_and_record_boot_history(&dir, std::process::id(), 1_700_000_000_000);
    let last = read_run(&dir, "lastRun");
    assert_eq!(last["inFlight"], json!(true), "{last}");
    assert_eq!(last["placeholder"], json!(true), "{last}");
    assert!(
        last.get("verdict").is_none(),
        "a run that has not ended must not carry a verdict (reads as a crash): {last}"
    );
    assert!(
        last.get("reason").is_none(),
        "a run that has not ended must not carry a crash reason: {last}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_successor_settles_a_vanished_placeholder_without_inventing_a_crash_guess() {
    let base = 1_700_000_000_000u64;

    // 1. The previous run's process is gone and left no exit evidence: the
    //    successor closes the record with a specific reason.
    let dead_dir = history_dir("vanished");
    let vanished = dead_pid();
    fs::write(
        dead_dir.join(RESTART_HISTORY_FILE),
        serde_json::to_string(&json!({
            "version": 1,
            "recentStartMs": [base],
            "lastRun": {
                "pid": vanished,
                "startedAtMs": base,
                "inFlight": true,
                "placeholder": true,
            }
        }))
        .unwrap(),
    )
    .unwrap();
    evaluate_and_record_boot_history(&dead_dir, std::process::id(), base + 1_000);
    let closed = read_run(&dead_dir, "previousRun");
    assert_eq!(closed["pid"], json!(vanished), "{closed}");
    assert_eq!(closed["verdict"], json!("crash"), "{closed}");
    assert_eq!(closed["reason"], json!("vanished_no_exit_evidence"));
    assert_ne!(closed["reason"], json!("unclear"));
    assert_eq!(closed["observedBy"], json!("successor"));
    assert!(closed["finishedAtMs"].is_u64(), "{closed}");
    assert!(
        closed.get("inFlight").is_none(),
        "a settled run is not still in flight: {closed}"
    );
    let _ = fs::remove_dir_all(&dead_dir);

    // 2. A planned-restart overlap: the previous engine is still alive and
    //    draining, so its record stays in flight and is never called a crash.
    let live_dir = history_dir("alive");
    let alive = std::process::id();
    fs::write(
        live_dir.join(RESTART_HISTORY_FILE),
        serde_json::to_string(&json!({
            "version": 1,
            "recentStartMs": [base],
            "lastRun": {
                "pid": alive,
                "startedAtMs": base,
                "inFlight": true,
                "placeholder": true,
            }
        }))
        .unwrap(),
    )
    .unwrap();
    evaluate_and_record_boot_history(&live_dir, 4_000_001, base + 1_000);
    let still_running = read_run(&live_dir, "previousRun");
    assert_eq!(still_running["inFlight"], json!(true), "{still_running}");
    assert!(
        still_running.get("verdict").is_none(),
        "a still-running predecessor must not be given a verdict: {still_running}"
    );
    let _ = fs::remove_dir_all(&live_dir);
}

#[test]
fn a_settled_vanished_run_still_counts_toward_the_restart_storm_guard() {
    // Closing a vanished placeholder must not blind the crash-loop guard.
    let dir = history_dir("storm-closed");
    let base = 1_700_000_000_000u64;
    let boots = [dead_pid(), dead_pid(), dead_pid()];
    for (index, pid) in boots.iter().enumerate() {
        assert!(
            evaluate_and_record_boot_history(&dir, *pid, base + 5_000 * index as u64).is_none(),
            "boot {index} stays below the storm threshold"
        );
    }
    let storm = evaluate_and_record_boot_history(&dir, dead_pid(), base + 15_000)
        .expect("4th rapid boot after vanished runs must trip restart_storm");
    assert_eq!(storm["guard"], json!("restart_storm"));
    assert_eq!(
        read_run(&dir, "previousRun")["reason"],
        json!("vanished_no_exit_evidence")
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Seed the restart history the way previous boots left it: `stamps` recent
/// start timestamps plus the predecessor's `lastRun` record.
fn seed_prior_boots(dir: &Path, stamps: &[u64], last_run: Value) {
    fs::write(
        dir.join(RESTART_HISTORY_FILE),
        serde_json::to_string(&json!({
            "version": 1,
            "recentStartMs": stamps,
            "lastRun": last_run,
        }))
        .unwrap(),
    )
    .unwrap();
}

/// A predecessor that stopped cleanly, so the seeded boots below stay below
/// the storm threshold until the run under test supplies the crash.
fn clean_stop_record(pid: u32, started_at_ms: u64) -> Value {
    json!({
        "pid": pid,
        "startedAtMs": started_at_ms,
        "verdict": "clean",
        "reason": "deploy",
    })
}

#[test]
fn a_draining_predecessor_after_sigterm_stays_in_flight_and_never_trips_the_storm() {
    let base = 1_700_000_000_000u64;
    let dir = history_dir("intent-live");
    // This test process stands in for the still-live predecessor: its pid is
    // certainly live, and no server is started.
    let live = std::process::id();
    seed_prior_boots(
        &dir,
        &[base, base + 1_000, base + 2_000],
        clean_stop_record(dead_pid(), base),
    );
    // A 4th boot inside the 120 s window: the storm gate is armed, so any
    // crash verdict from here on stands automatic resume down.
    assert!(
        evaluate_and_record_boot_history(&dir, live, base + 3_000).is_none(),
        "the 4th boot of a still-running predecessor is not a storm"
    );
    // SIGTERM arrives: the process records what it *intends*, then drains.
    restart_forensics::record_shutdown_intent(&dir, live, base + 3_000, "sigterm");
    let intent = read_run(&dir, "lastRun");
    assert_eq!(intent["shuttingDown"], json!(true), "{intent}");
    assert_eq!(intent["intent"], json!("sigterm"), "{intent}");
    assert!(
        intent.get("verdict").is_none(),
        "a draining process must not read as a crash: {intent}"
    );

    // The successor boots while the predecessor is still draining (the
    // common case: the drain window is 5 s by default, up to 30 s).
    let guard = evaluate_and_record_boot_history(&dir, 4_000_003, base + 9_000);
    assert!(
        guard.is_none(),
        "a planned restart must never pause automatic resume: {guard:?}"
    );
    let still_running = read_run(&dir, "previousRun");
    assert_eq!(still_running["inFlight"], json!(true), "{still_running}");
    assert_eq!(
        still_running["shuttingDown"],
        json!(true),
        "{still_running}"
    );
    assert!(
        still_running.get("verdict").is_none(),
        "it is in flight, not a crash: {still_running}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_successor_settles_a_declared_stop_as_clean_instead_of_a_crash_loop() {
    let base = 1_700_000_000_000u64;
    let dir = history_dir("intent-gone");
    let gone = dead_pid();
    seed_prior_boots(
        &dir,
        &[base, base + 1_000, base + 2_000],
        clean_stop_record(dead_pid(), base),
    );
    assert!(
        evaluate_and_record_boot_history(&dir, gone, base + 3_000).is_none(),
        "the 4th boot arms the storm gate without firing it"
    );
    // SIGTERM arrives, the drain starts, and the process is gone before the
    // successor boots. It left no drain record, so the successor settles it as
    // a stop that never reached its quiescent end state — the one hang
    // signature this record can carry — and still never as a crash.
    restart_forensics::record_shutdown_intent(&dir, gone, base + 3_000, "sigterm");
    let guard = evaluate_and_record_boot_history(&dir, 4_000_004, base + 9_000);
    assert!(
        guard.is_none(),
        "a planned stop must never stand automatic resume down: {guard:?}"
    );
    let settled = read_run(&dir, "previousRun");
    assert_eq!(settled["verdict"], json!("clean"), "{settled}");
    assert_eq!(
        settled["reason"],
        json!(restart_forensics::DRAIN_TIMEOUT_REASON),
        "{settled}"
    );
    assert_eq!(settled["intent"], json!("sigterm"), "{settled}");
    assert_eq!(settled["observedBy"], json!("successor"), "{settled}");
    assert!(settled["finishedAtMs"].is_u64(), "{settled}");
    assert!(settled.get("inFlight").is_none(), "{settled}");
    assert!(settled.get("shuttingDown").is_none(), "{settled}");

    // The same shape however long the predecessor took (40 s past the request
    // here): still a planned stop, and still named by the missing drain record
    // rather than by elapsed time.
    let slow_dir = history_dir("intent-timeout");
    let slow = dead_pid();
    seed_prior_boots(
        &slow_dir,
        &[base, base + 1_000, base + 2_000],
        clean_stop_record(dead_pid(), base),
    );
    evaluate_and_record_boot_history(&slow_dir, slow, base + 3_000);
    restart_forensics::record_shutdown_intent(&slow_dir, slow, base + 3_000, "sigterm");
    let mut state: Value =
        serde_json::from_str(&fs::read_to_string(slow_dir.join(RESTART_HISTORY_FILE)).unwrap())
            .unwrap();
    state["lastRun"]["shutdownRequestedAtMs"] = json!(now_unix_ms() - 40_000);
    fs::write(
        slow_dir.join(RESTART_HISTORY_FILE),
        serde_json::to_string(&state).unwrap(),
    )
    .unwrap();
    let slow_guard = evaluate_and_record_boot_history(&slow_dir, 4_000_005, base + 9_000);
    assert!(
        slow_guard.is_none(),
        "a long drain is a planned stop, not a crash loop: {slow_guard:?}"
    );
    let slow_settled = read_run(&slow_dir, "previousRun");
    assert_eq!(slow_settled["verdict"], json!("clean"), "{slow_settled}");
    assert_eq!(
        slow_settled["reason"],
        json!(restart_forensics::DRAIN_TIMEOUT_REASON),
        "{slow_settled}"
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&slow_dir);
}

#[cfg(unix)]
#[test]
fn a_real_crash_after_an_intent_is_still_a_crash_and_still_trips_the_storm() {
    let base = 1_700_000_000_000u64;
    let dir = history_dir("kill-after-intent");
    let mut victim = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("printf 'ready\\n'; exec /bin/sleep 30")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn SIGKILL victim");
    // Deterministic readiness sentinel: wait until the child writes `ready\n`.
    let mut ready_line = String::new();
    let mut stdout = std::io::BufReader::new(victim.stdout.take().expect("piped victim stdout"));
    std::io::BufRead::read_line(&mut stdout, &mut ready_line).expect("read victim ready");
    assert_eq!(ready_line.trim(), "ready");
    let pid = victim.id();
    seed_prior_boots(
        &dir,
        &[base, base + 1_000, base + 2_000],
        clean_stop_record(dead_pid(), base),
    );
    evaluate_and_record_boot_history(&dir, pid, base + 3_000);
    restart_forensics::record_shutdown_intent(&dir, pid, base + 3_000, "sigterm");
    // SAFETY: `kill` with SIGKILL on a child we spawned.
    let killed = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    assert_eq!(killed, 0, "kill(SIGKILL) must reach the child");
    let status = victim.wait().expect("wait SIGKILL victim");
    record_supervised_run_outcome(&dir, pid, base + 3_000, status);
    let crashed = read_run(&dir, "lastRun");
    assert_eq!(crashed["verdict"], json!("crash"), "{crashed}");
    assert_eq!(crashed["reason"], json!("sigkill"), "{crashed}");

    let guard = evaluate_and_record_boot_history(&dir, 4_000_006, base + 9_000);
    let guard = guard.expect("a SIGKILLed engine must still trip the storm guard");
    assert_eq!(guard["guard"], json!("restart_storm"));

    // A panic record is counted the same way.
    let panic_dir = history_dir("panic-after-intent");
    let panicked = dead_pid();
    seed_prior_boots(
        &panic_dir,
        &[base, base + 1_000, base + 2_000],
        clean_stop_record(dead_pid(), base),
    );
    evaluate_and_record_boot_history(&panic_dir, panicked, base + 3_000);
    restart_forensics::record_shutdown_intent(&panic_dir, panicked, base + 3_000, "sigterm");
    restart_forensics::record_exit_evidence(
        &panic_dir,
        panicked,
        base + 3_000,
        &restart_forensics::ExitObservation::from_panic("boom", "src/x.rs:1:1"),
        "self",
    );
    let panic_guard = evaluate_and_record_boot_history(&panic_dir, 4_000_007, base + 9_000)
        .expect("a panic during the drain must still trip the storm guard");
    assert_eq!(panic_guard["guard"], json!("restart_storm"));
    assert_eq!(
        read_run(&panic_dir, "previousRun")["reason"],
        json!("panic")
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&panic_dir);
}

/// Have the run that just booted at `started_at_ms` be asked to stop without
/// finishing the drain.
///
/// The distinguishing evidence is absence, not elapsed time: the run declares
/// the intent and leaves no drain record, so the successor must settle it as
/// `clean` / `shutdown_intent_drain_timeout` whatever wall clock passed. The
/// request stamp is still backdated so this helper cannot accidentally encode a
/// duration dependency.
fn abandon_drain(dir: &Path, pid: u32, started_at_ms: u64) {
    restart_forensics::record_shutdown_intent(dir, pid, started_at_ms, "sigterm");
    let path = dir.join(RESTART_HISTORY_FILE);
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    state["lastRun"]["shutdownRequestedAtMs"] = json!(now_unix_ms() - 40_000);
    fs::write(&path, serde_json::to_string(&state).unwrap()).unwrap();
}

/// Record the drain a stopping engine reached the end of, the way
/// `record_clean_shutdown_history` writes it: the evidence a successor reads to
/// tell a completed stop from one that vanished mid-drain.
fn record_completed_drain(dir: &Path) {
    let path = dir.join(RESTART_HISTORY_FILE);
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    state["lastRun"]["drain"] = json!({
        "verdict": "planned",
        "resumableAtBoundary": [],
        "forceSettledAttempts": [],
        "forceSettled": 0,
        "stillRunning": 0,
    });
    fs::write(&path, serde_json::to_string(&state).unwrap()).unwrap();
}

/// Boot, then abandon the drain: one iteration of the hang signature.
fn boot_abandoning_drain(dir: &Path, pid: u32, started_at_ms: u64) -> Option<Value> {
    let guard = evaluate_and_record_boot_history(dir, pid, started_at_ms);
    abandon_drain(dir, pid, started_at_ms);
    guard
}

#[test]
fn repeated_unfinished_drains_arm_their_own_guard_and_never_the_crash_gate() {
    let base = 1_700_000_000_000u64;
    let dir = history_dir("drain-repeat");

    // Three consecutive boots are each asked to stop (SIGTERM) and never
    // finish draining; the boot that follows each one is the first witness.
    for index in 0..3u64 {
        let settled = boot_abandoning_drain(&dir, dead_pid(), base + 5_000 * index);
        assert!(
            settled.is_none(),
            "boot {index} has seen too few unfinished stops to pause: {settled:?}"
        );
        assert_eq!(
            read_run(&dir, "recentRuns").as_array().map(Vec::len),
            Some(index as usize),
            "the unfinished stop of boot {index} is only known to its successor"
        );
    }

    // The 4th boot settles the 3rd unfinished drain: that is 3 of the last N
    // runs `clean` / `shutdown_intent_drain_timeout` inside the window.
    let guard = evaluate_and_record_boot_history(&dir, dead_pid(), base + 15_000)
        .expect("three unfinished drains in a row must stand automatic resume down");
    assert_eq!(
        guard["guard"],
        json!("drain_timeout_repeat"),
        "the hang signature gets its own name: {guard}"
    );
    let reason = guard["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("asked to stop") && reason.contains("draining"),
        "the reason must say what actually happened: {reason}"
    );
    for forbidden in ["crash", "crash loop"] {
        assert!(
            !reason.to_lowercase().contains(forbidden),
            "a stop that did not finish draining is not a crash, so the reason must not say {forbidden:?}: {reason}"
        );
    }

    // The crash gate stays silent: every one of those stops was `clean`, and
    // the new guard must not be implemented by loosening that exclusion.
    let settled = read_run(&dir, "previousRun");
    assert_eq!(settled["verdict"], json!("clean"), "{settled}");
    assert_eq!(
        settled["reason"],
        json!("shutdown_intent_drain_timeout"),
        "{settled}"
    );
    let outcomes = read_run(&dir, "recentRuns");
    let entries = outcomes.as_array().expect("recentRuns is an array");
    assert_eq!(entries.len(), 3, "{outcomes}");
    assert!(
        entries
            .iter()
            .all(|entry| entry["verdict"] == json!("clean")
                && entry["reason"] == json!("shutdown_intent_drain_timeout")),
        "the history records the honest reason of each stop: {outcomes}"
    );

    // Bounded: the array never grows past its cap, however long the loop runs.
    for index in 4..16u64 {
        boot_abandoning_drain(&dir, dead_pid(), base + 5_000 * index);
    }
    let capped = read_run(&dir, "recentRuns");
    assert_eq!(
        capped.as_array().map(Vec::len),
        Some(MAX_RECENT_RUN_OUTCOMES),
        "the outcome history must stay bounded: {capped}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn three_completed_planned_stops_arm_no_guard_at_all() {
    let base = 1_700_000_000_000u64;
    let dir = history_dir("drain-complete");

    // The legitimate planned restart from tonight's incident: the process is
    // asked to stop, reaches the drain's quiescent end state (which it records),
    // and exits — a plain `clean` / `stopped_for_restart` stop.
    for index in 0..3u64 {
        let started = base + 5_000 * index;
        let pid = dead_pid();
        let settled = evaluate_and_record_boot_history(&dir, pid, started);
        assert!(
            settled.is_none(),
            "boot {index} pauses nothing: {settled:?}"
        );
        restart_forensics::record_shutdown_intent(&dir, pid, started, "sigterm");
        record_completed_drain(&dir);
    }

    let guard = evaluate_and_record_boot_history(&dir, dead_pid(), base + 15_000);
    assert!(
        guard.is_none(),
        "a stop that finishes draining is not a hang and arms nothing: {guard:?}"
    );
    let settled = read_run(&dir, "previousRun");
    assert_eq!(settled["verdict"], json!("clean"), "{settled}");
    assert_eq!(settled["reason"], json!("stopped_for_restart"), "{settled}");
    let outcomes = read_run(&dir, "recentRuns");
    let entries = outcomes.as_array().expect("recentRuns is an array");
    assert_eq!(entries.len(), 3, "{outcomes}");
    assert!(
        entries
            .iter()
            .all(|entry| entry["reason"] == json!("stopped_for_restart")),
        "a stop that reached the drain's end state is never the hang signature: \
         {outcomes}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_real_sigkill_trio_arms_the_crash_gate_and_not_the_drain_guard() {
    let base = 1_700_000_000_000u64;
    let dir = history_dir("sigkill-trio");

    // Three real SIGKILLs mid-drain: each leaves exit evidence, so each run
    // ends `crash` / `sigkill` and none of them is an unfinished drain.
    for index in 0..3u64 {
        let started = base + 5_000 * index;
        let mut victim = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn SIGKILL victim");
        let pid = victim.id();
        let settled = evaluate_and_record_boot_history(&dir, pid, started);
        assert!(
            settled.is_none(),
            "boot {index} pauses nothing: {settled:?}"
        );
        restart_forensics::record_shutdown_intent(&dir, pid, started, "sigterm");
        // SAFETY: `kill` with SIGKILL on a child we spawned.
        let killed = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        assert_eq!(killed, 0, "kill(SIGKILL) must reach the child");
        let status = victim.wait().expect("wait SIGKILL victim");
        record_supervised_run_outcome(&dir, pid, started, status);
        assert_eq!(
            read_run(&dir, "lastRun")["reason"],
            json!("sigkill"),
            "a kill is a crash, not an unfinished stop"
        );
    }

    let guard = evaluate_and_record_boot_history(&dir, dead_pid(), base + 15_000)
        .expect("three SIGKILLed engines in a row must trip the crash gate");
    assert_eq!(
        guard["guard"],
        json!("restart_storm"),
        "a real crash loop is still the crash gate's business: {guard}"
    );
    let reason = guard["reason"].as_str().unwrap_or_default();
    assert!(
        !reason.contains("draining"),
        "a SIGKILL is not an unfinished drain: {reason}"
    );
    let outcomes = read_run(&dir, "recentRuns");
    let entries = outcomes.as_array().expect("recentRuns is an array");
    assert_eq!(entries.len(), 3, "{outcomes}");
    assert!(
        entries
            .iter()
            .all(|entry| entry["verdict"] == json!("crash") && entry["reason"] == json!("sigkill")),
        "the history names the crashes as crashes: {outcomes}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unfinished_drains_outside_the_window_never_arm_the_guard() {
    let base = 1_700_000_000_000u64;

    // The same three unfinished stops, but old enough that the 120 s window
    // has already forgotten them: a slow old hang is not a live loop.
    let seed = |dir: &Path, starts: [u64; 3]| {
        let entries: Vec<Value> = starts
            .iter()
            .map(|started| {
                json!({
                    "startedAtMs": started,
                    "finishedAtMs": started,
                    "verdict": "clean",
                    "reason": restart_forensics::DRAIN_TIMEOUT_REASON,
                })
            })
            .collect();
        fs::write(
            dir.join(RESTART_HISTORY_FILE),
            serde_json::to_string(&json!({
                "version": 1,
                // A clean predecessor that is not a manual stop, so neither
                // the crash gate nor the manual gate can fire.
                "recentStartMs": [base - 2_000],
                "recentRuns": entries,
                "lastRun": {
                    "pid": dead_pid(),
                    "startedAtMs": base - 2_000,
                    "verdict": "clean",
                    "reason": "deploy",
                },
            }))
            .unwrap(),
        )
        .unwrap();
    };

    let stale = RESTART_STORM_WINDOW_MS + 60_000;
    let old_dir = history_dir("drain-stale");
    seed(
        &old_dir,
        [base - stale, base - stale + 1_000, base - stale + 2_000],
    );
    let guard = evaluate_and_record_boot_history(&old_dir, dead_pid(), base);
    assert!(
        guard.is_none(),
        "an unfinished stop from outside the window must not pause anything: {guard:?}"
    );
    let pruned = read_run(&old_dir, "recentRuns");
    let entries = pruned.as_array().expect("recentRuns is an array");
    assert_eq!(
        entries.len(),
        1,
        "only the in-window predecessor survives the prune: {pruned}"
    );
    assert_eq!(entries[0]["reason"], json!("deploy"), "{pruned}");
    let _ = fs::remove_dir_all(&old_dir);

    // The identical three stops inside the window do arm the guard, so it is
    // recency that kept the stale ones quiet, not a broken count.
    let fresh_dir = history_dir("drain-fresh");
    seed(&fresh_dir, [base - 3_000, base - 2_000, base - 1_000]);
    let guard = evaluate_and_record_boot_history(&fresh_dir, dead_pid(), base)
        .expect("three unfinished stops inside the window must pause auto-resume");
    assert_eq!(guard["guard"], json!("drain_timeout_repeat"), "{guard}");
    let _ = fs::remove_dir_all(&fresh_dir);
}

#[test]
fn restart_history_detects_storm_and_manual_shutdown() {
    let dir = std::env::temp_dir().join(format!(
        "tofu-restart-guard-test-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    fs::create_dir_all(&dir).unwrap();

    let base = 1_700_000_000_000u64;
    // Distinct pids that are certainly gone: the storm guard must count a
    // predecessor settled as vanished as a crash (never "still running").
    let (boot_1, boot_2, boot_3, boot_4) = (dead_pid(), dead_pid(), dead_pid(), dead_pid());
    // Boots 1..3 after crash stay below the 4-boot storm threshold.
    assert!(evaluate_and_record_boot_history(&dir, boot_1, base).is_none());
    assert!(evaluate_and_record_boot_history(&dir, boot_2, base + 5_000).is_none());
    assert!(evaluate_and_record_boot_history(&dir, boot_3, base + 10_000).is_none());
    // Boot 4 within 120s trips the restart_storm guard.
    let storm = evaluate_and_record_boot_history(&dir, boot_4, base + 15_000)
        .expect("4th rapid crash must trip restart_storm guard");
    assert_eq!(storm["guard"], "restart_storm");

    // A clean manual shutdown trips manual_shutdown on the next boot and
    // resets the crash counter so a subsequent normal boot resumes cleanly.
    record_clean_shutdown_history(&dir, boot_4, base + 15_000, "manual", None);
    let manual = evaluate_and_record_boot_history(&dir, dead_pid(), base + 20_000)
        .expect("clean manual stop must pause auto-resume");
    assert_eq!(manual["guard"], "manual_shutdown");
    assert!(evaluate_and_record_boot_history(&dir, dead_pid(), base + 25_000).is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn watch_cursor_queue_changed_detects_queue_and_epoch_transitions() {
    let prev = json!({"epoch": "e1", "queue": 10, "cancel": 2});
    assert!(watch_cursor_queue_changed(&Value::Null, &prev));
    assert!(!watch_cursor_queue_changed(
        &prev,
        &json!({"epoch": "e1", "queue": 10, "cancel": 3})
    ));
    assert!(watch_cursor_queue_changed(
        &prev,
        &json!({"epoch": "e1", "queue": 11, "cancel": 2})
    ));
    assert!(watch_cursor_queue_changed(
        &prev,
        &json!({"epoch": "e2", "queue": 0, "cancel": 0})
    ));
}

#[test]
fn background_sweeper_runs_off_thread_coalesces_triggers_and_joins_cleanly() {
    let started = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let started_ref = Arc::clone(&started);
    let release_ref = Arc::clone(&release);
    let runs_ref = Arc::clone(&runs);
    let sweeper = BackgroundSweeper::spawn(move || {
        let count = runs_ref.fetch_add(1, Ordering::SeqCst) + 1;
        if count == 1 {
            {
                let (lock, cvar) = &*started_ref;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            let (lock, cvar) = &*release_ref;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = cvar.wait(guard).unwrap();
            }
        }
    });

    // Trigger returns immediately without blocking on the slow sweep.
    sweeper.trigger();
    {
        let (lock, cvar) = &*started;
        let mut guard = lock.lock().unwrap();
        while !*guard {
            guard = cvar.wait(guard).unwrap();
        }
    }
    // Multiple triggers while busy coalesce into a single follow-up pass.
    sweeper.trigger();
    sweeper.trigger();
    sweeper.trigger();
    {
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while runs.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    sweeper.stop_and_join();
}

#[test]
fn watch_wake_preserves_wake_signal_arriving_before_begin_watch() {
    let wake_state = Arc::new((Mutex::new(0u64), Condvar::new()));
    let shutdown = Arc::new(AtomicBool::new(false));
    let watch_wake = WatchWake::new(wake_state, Arc::clone(&shutdown));
    let gen0 = watch_wake.snapshot_gen();
    watch_wake.wake();
    let token = watch_wake.begin_watch(gen0);
    assert!(
        token.is_cancelled(),
        "wake arriving after snapshot_gen must immediately cancel begin_watch"
    );
    watch_wake.end_watch();
    let gen1 = watch_wake.snapshot_gen();
    let next = watch_wake.begin_watch(gen1);
    assert!(
        !next.is_cancelled(),
        "consumed generation must not poison subsequent watches"
    );
    watch_wake.wake();
    assert!(next.is_cancelled());
    watch_wake.end_watch();

    // Shutdown always cancels begin_watch even when generation did not advance.
    let gen2 = watch_wake.snapshot_gen();
    shutdown.store(true, Ordering::SeqCst);
    let shut_tok = watch_wake.begin_watch(gen2);
    assert!(
        shut_tok.is_cancelled(),
        "shutdown flag must immediately cancel begin_watch without lost wake"
    );
    watch_wake.end_watch();
}

#[test]
fn join_worker_threads_for_shutdown_bounded_detaches_wedged_non_turn_worker_when_still_running_zero(
) {
    use std::sync::mpsc;
    use std::time::Instant;

    let tracker = WorkerCompletionTracker::new();
    let (release_tx, release_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let guard = tracker.enter();
    let wedged = thread::Builder::new()
        .name("wedged-non-turn".to_owned())
        .spawn(move || {
            let _guard = guard;
            let _ = release_rx.recv();
            let _ = done_tx.send(());
        })
        .unwrap();

    let started = Instant::now();
    let summary = join_worker_threads_for_shutdown_bounded(
        vec![wedged],
        &tracker,
        0,
        Duration::from_millis(50),
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "bounded shutdown join must detach wedged non-Turn worker after budget even when still_running == 0"
    );
    assert_eq!(summary.joined, 0);
    assert_eq!(summary.detached, 1);
    assert!(summary.detached_threads[0].contains("wedged-non-turn"));

    release_tx.send(()).unwrap();
    done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(tracker.active(), 0);
}

#[test]
fn postgres_storage_capabilities_advertise_same_durable_job_kinds_as_sqlite() {
    use tofu_storage_client::StorageBackend;

    let pg_caps = StorageBackend::Postgres.capabilities();
    let sqlite_caps = StorageBackend::Sqlite.capabilities();
    assert!(pg_caps.supports_health_probe);
    assert!(pg_caps.supports_native_execution);

    let full_health = json!({
        "ready": true,
        "ownerScopedWorkerClaims": 1,
        "ownerScopedProjectIntegration": 1,
        "ownerScopedAssignmentPublication": 1,
        "ownerScopedOrchestrationRoleExecution": 1,
        "ownerScopedOrchestrationRoleChain": 1,
        "ownerScopedOrchestrationFirstEdgeBranch": 1,
        "ownerScopedOrchestrationChecklistRole": 1,
        "ownerScopedOrchestrationFirstEdgeChecklist": 1,
        tofu_contracts::swarm_native_dispatch::SQLITE_CAPABILITY: 1,
        automation::CAPABILITY: 1,
        tofu_contracts::router_report_notice::CAPABILITY: 1,
        tofu_contracts::coordinator_deadline::CAPABILITY: 1,
    });

    let pg_kinds = advertised_durable_job_kinds(pg_caps, &full_health, true);
    let sqlite_kinds = advertised_durable_job_kinds(sqlite_caps, &full_health, true);
    assert_eq!(pg_kinds, sqlite_kinds);
    assert!(pg_kinds.contains(&orchestration_text_role::KIND));
    assert!(pg_kinds.contains(&orchestration_text_role::CHAIN_KIND));
    assert!(pg_kinds.contains(&tofu_contracts::swarm_native_dispatch::WORKER_JOB_KIND));
    assert!(pg_kinds.contains(&automation::RUN_KIND));
    assert!(pg_kinds.contains(&tofu_contracts::integration_execution::JOB_KIND));
    assert!(pg_kinds.contains(&tofu_contracts::assignment_publication::JOB_KIND));

    // Read-only / missing health capabilities still fail closed on Postgres.
    let minimal = advertised_durable_job_kinds(pg_caps, &json!({"ready": true}), false);
    assert_eq!(minimal, vec![CONVERSATION_JOB_KIND, PLANNER_JOB_KIND]);
}

#[test]
fn shutdown_state_confirmation_matches_unix_and_windows_manager_contracts() {
    // Unix: confirm `stopped` only when manager prepublished `managerControl` and did not EOF.
    assert!(should_confirm_stopped_state(true, false, false, true));
    assert!(!should_confirm_stopped_state(true, true, false, true));
    assert!(!should_confirm_stopped_state(false, false, false, false));

    // Windows: `tofu-manager.exe` stops `tofu-engine.exe` by closing piped stdin (EOF)
    // without a Unix `managerControl` object, and asserts `"state": "stopped"` after exit.
    assert!(should_confirm_stopped_state(false, true, true, true));
    assert!(should_confirm_stopped_state(false, false, true, true));
    assert!(!should_confirm_stopped_state(false, true, true, false));
    assert!(!should_confirm_stopped_state(false, false, true, false));
}

#[test]
fn join_worker_threads_for_shutdown_detaches_wedged_when_still_running() {
    use std::sync::mpsc;
    use std::time::Instant;

    // 1. `still_running > 0`: join finished threads and detach wedged ones immediately.
    let finished_ran = Arc::new(AtomicBool::new(false));
    let finished_flag = Arc::clone(&finished_ran);
    let finished = thread::spawn(move || {
        finished_flag.store(true, Ordering::SeqCst);
    });
    let wait_finished = Instant::now() + Duration::from_secs(2);
    while !finished.is_finished() {
        assert!(
            Instant::now() < wait_finished,
            "finished worker did not exit"
        );
        thread::sleep(Duration::from_millis(1));
    }

    let (release_tx, release_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let wedged = thread::Builder::new()
        .name("wedged-worker".to_owned())
        .spawn(move || {
            let _ = release_rx.recv();
            let _ = done_tx.send(());
        })
        .unwrap();

    let started = Instant::now();
    let summary = join_worker_threads_for_shutdown(vec![finished, wedged], 1);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "shutdown must not block on wedged worker when still_running > 0"
    );
    assert_eq!(summary.joined, 1);
    assert_eq!(summary.detached, 1);
    assert_eq!(summary.detached_threads.len(), 1);
    assert!(
        summary.detached_threads[0].contains("wedged-worker"),
        "{:?}",
        summary.detached_threads
    );
    assert!(finished_ran.load(Ordering::SeqCst));

    // Release the detached thread so the test leaves no thread behind.
    release_tx.send(()).unwrap();
    done_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // 2. `still_running == 0`: join still-running worker to completion.
    let completed = Arc::new(AtomicBool::new(false));
    let completed_flag = Arc::clone(&completed);
    let (go_tx, go_rx) = mpsc::channel();
    let active = thread::spawn(move || {
        let _ = go_rx.recv();
        completed_flag.store(true, Ordering::SeqCst);
    });
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        let _ = go_tx.send(());
    });
    let clean = join_worker_threads_for_shutdown(vec![active], 0);
    releaser.join().unwrap();
    assert_eq!(clean.joined, 1);
    assert_eq!(clean.detached, 0);
    assert!(clean.detached_threads.is_empty());
    assert!(completed.load(Ordering::SeqCst));
}

#[test]
fn quota_exhausted_observer_skips_zero_owner_and_persists_exact_owner() {
    let now_ms = 1_800_000_000_000u64;
    let reset_a = now_ms + 3_600_000;
    let reset_b = now_ms + 7_200_000;
    let cb =
        ProviderCircuitBreaker::with_clock(3, Duration::from_secs(30), Arc::new(move || now_ms));
    let persisted = Arc::new(Mutex::new(Vec::<(u64, String, String, Option<i64>)>::new()));
    let sink = Arc::clone(&persisted);
    cb.set_quota_observer(Some(quota_exhausted_observer_with(
        move |owner_user_id, supply_id, detail, exact_reset_at_ms, _now_ms| {
            sink.lock().unwrap().push((
                owner_user_id,
                supply_id.to_owned(),
                detail.to_owned(),
                exact_reset_at_ms,
            ));
        },
    )));

    let target_a = WireEndpointTarget {
        provider_id: "openai".into(),
        credential_id: "cred-1".into(),
        account_id: "acct-1".into(),
        ..WireEndpointTarget::default()
    };
    let target_b = WireEndpointTarget {
        provider_id: "anthropic".into(),
        credential_id: "cred-2".into(),
        account_id: String::new(),
        ..WireEndpointTarget::default()
    };

    // Unattributed owner (0) and empty credential scope are skipped.
    cb.record_quota_exhausted(0, &target_a, Some(reset_a), "ignored zero owner", None);
    cb.record_quota_exhausted(
        42,
        &WireEndpointTarget::default(),
        Some(reset_a),
        "ignored empty scope",
        None,
    );
    assert!(persisted.lock().unwrap().is_empty());

    // Distinct non-zero owners persist under their exact owner_user_id.
    cb.record_quota_exhausted(42, &target_a, Some(reset_a), "quota gone a", None);
    cb.record_quota_exhausted(99, &target_b, Some(reset_b), "quota gone b", None);

    assert_eq!(
        *persisted.lock().unwrap(),
        vec![
            (
                42,
                "cred:openai:cred-1:acct-1".to_owned(),
                "quota gone a".to_owned(),
                Some(reset_a as i64),
            ),
            (
                99,
                "cred:anthropic:cred-2:".to_owned(),
                "quota gone b".to_owned(),
                Some(reset_b as i64),
            ),
        ]
    );
}

#[test]
fn cancel_runtime_subsystems_closes_blocking_subsystems_on_escalation() {
    use super::super::resident::SwarmSessionRegistry;
    use super::super::restart_drain::{drain_for_stop_with_grace_and_hook, StopKind};
    use super::super::stop_attribution::RestartLookup;
    use super::super::tools::DomainKind;
    use super::super::types::ToolRun;
    use tofu_core_utils::network_auth::route_service::RouteServiceError;

    let tmp = tempfile::tempdir().unwrap();
    let network = OwnerProviderNetwork::new(7, tmp.path().to_path_buf()).unwrap();
    let domain_cli = DomainCliPool::new();
    let browser = tofu_browser::bridge::BrowserBridge::new(tmp.path().to_path_buf());
    let swarms = SwarmSessionRegistry::new();
    let shutdown_cancel = CancelToken::new();
    let channel_stop = CancelToken::new();
    let compaction_pool = std::sync::OnceLock::new();
    let targets = EngineShutdownSubsystems {
        shutdown_cancel: &shutdown_cancel,
        swarms: &swarms,
        channel_stop: &channel_stop,
        browser: &browser,
        domain_cli: &domain_cli,
        engine_route_service: Some(&network.routes),
        compaction_pool: &compaction_pool,
        mcp_client: None,
    };
    let shutdown = RuntimeSubsystemShutdown::default();

    let grace = Duration::from_millis(super::super::tools::command::REAP_GRACE_MS);

    // Cooperative drain must not trigger `cancel_runtime_subsystems` while turns mark resumable.
    {
        let coop_registry = ActiveTurnRegistry::new();
        let coop_cancel = CancelToken::new();
        let coop_guard = coop_registry
            .register(ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "task-coop".into(),
                conversation_id: "conv-coop".into(),
                turn_id: "turn-coop".into(),
                attempt_id: "attempt-coop".into(),
                status: "running".into(),
                cancel: coop_cancel,
                pid: None,
            })
            .unwrap();
        let coop_reg_bg = Arc::clone(&coop_registry);
        let coop_worker = thread::spawn(move || {
            while !coop_reg_bg.is_quiescing() {
                thread::sleep(Duration::from_millis(2));
            }
            assert!(coop_reg_bg.mark_resumable_boundary("task-coop", "attempt-coop"));
            drop(coop_guard);
        });
        let coop_report = drain_for_stop_with_grace_and_hook(
            &coop_registry,
            StopKind::PlannedRestart,
            RestartLookup::RecordMissing,
            Duration::from_secs(1),
            Duration::from_secs(1),
            || shutdown.cancel_runtime_subsystems("planned_restart", &targets, grace),
        );
        coop_worker.join().unwrap();
        assert_eq!(coop_report.still_running, 0);
        assert!(!shutdown.triggered.load(Ordering::SeqCst));
        assert!(!shutdown_cancel.is_cancelled());
    }

    let registry = ActiveTurnRegistry::new();
    #[cfg(unix)]
    let (handoff_handle, handoff_stdin) = {
        use super::super::resident::BackgroundCommandHandle;
        use std::process::{Command, Stdio};

        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let handle = BackgroundCommandHandle::spawn_tracker(
            7,
            "task-escalate".into(),
            "conv-escalate".into(),
            "handoff-bg".into(),
            "cat".into(),
            child.id(),
            child,
            None,
            None,
            None,
            None,
        );
        registry.register_background_command(Arc::clone(&handle));
        (handle, input)
    };
    let turn_cancel = CancelToken::new();
    let guard = registry
        .register(ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "task-escalate".into(),
            conversation_id: "conv-escalate".into(),
            turn_id: "turn-escalate".into(),
            attempt_id: "attempt-escalate".into(),
            status: "running".into(),
            cancel: turn_cancel,
            pid: None,
        })
        .unwrap();
    let domain_cli_bg = Arc::clone(&domain_cli);
    let routes_bg = Arc::clone(&network.routes);
    let stop_bg = Arc::new(AtomicBool::new(false));
    let stop_bg_flag = Arc::clone(&stop_bg);
    let worker = thread::spawn(move || {
        let fresh_cancel = CancelToken::new();
        while !stop_bg_flag.load(Ordering::SeqCst) {
            let domain_closed = matches!(
                domain_cli_bg.run_tool(DomainKind::Project, "__probe__", &json!({}), &fresh_cancel),
                ToolRun::Cancelled { .. }
            );
            let route_closed = matches!(
                routes_bg.dispatch(7, "network.recovery_delay", &json!({})),
                Err(RouteServiceError::Unavailable)
            );
            if domain_closed && route_closed {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        drop(guard);
    });

    let report = drain_for_stop_with_grace_and_hook(
        &registry,
        StopKind::PlannedRestart,
        RestartLookup::RecordMissing,
        Duration::from_millis(20),
        Duration::from_secs(2),
        || shutdown.cancel_runtime_subsystems("planned_restart", &targets, grace),
    );
    stop_bg.store(true, Ordering::SeqCst);
    worker.join().unwrap();

    assert_eq!(
        report.still_running, 0,
        "escalation must close domain_cli and route_service before unwind_wait ends: {report:?}"
    );
    assert_eq!(shutdown_cancel.reason().as_deref(), Some("planned_restart"));
    assert_eq!(channel_stop.reason().as_deref(), Some("planned_restart"));
    // Repeat call after drain is an idempotent no-op.
    shutdown.cancel_runtime_subsystems("planned_restart", &targets, grace);
    assert!(shutdown.finish(grace).is_empty());

    // Background command tracked in the registry must survive escalation and reap only in final teardown.
    #[cfg(unix)]
    {
        assert!(
            handoff_handle.is_running() && registry.list_background_commands_owned(7).len() == 1,
            "escalation must preserve tracked background commands until final teardown"
        );
        drop(handoff_stdin);
        registry.shutdown_background_commands();
        assert!(!handoff_handle.is_running());
        assert!(registry.list_background_commands_owned(7).is_empty());
    }
}

#[test]
fn runtime_subsystem_shutdown_is_idempotent_and_never_stalls() {
    use super::super::restart_drain::{RestartDrainReport, StopKind};
    use super::super::stop_attribution::RestartLookup;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    let shutdown = RuntimeSubsystemShutdown::default();
    let fast_calls = Arc::new(AtomicUsize::new(0));
    let sibling_calls = Arc::new(AtomicUsize::new(0));
    let (release_tx, release_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    let fast_a = Arc::clone(&fast_calls);
    let sibling_a = Arc::clone(&sibling_calls);
    let started = Instant::now();
    shutdown.trigger(
        || {
            fast_a.fetch_add(1, Ordering::SeqCst);
            vec![
                (
                    "stalled",
                    Box::new(move || {
                        let _ = release_rx.recv();
                        let _ = done_tx.send(());
                    }) as Box<dyn FnOnce() + Send>,
                ),
                (
                    "sibling",
                    Box::new(move || {
                        sibling_a.fetch_add(1, Ordering::SeqCst);
                    }) as Box<dyn FnOnce() + Send>,
                ),
            ]
        },
        Duration::from_millis(40),
    );
    let trigger_elapsed = started.elapsed();
    assert!(
        trigger_elapsed < Duration::from_secs(1),
        "trigger stalled on blocked close for {trigger_elapsed:?}"
    );
    assert_eq!(fast_calls.load(Ordering::SeqCst), 1);
    assert_eq!(sibling_calls.load(Ordering::SeqCst), 1);

    // Second call is strictly idempotent.
    let fast_b = Arc::clone(&fast_calls);
    shutdown.trigger(
        || {
            fast_b.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        },
        Duration::from_millis(40),
    );
    assert_eq!(fast_calls.load(Ordering::SeqCst), 1);
    assert_eq!(sibling_calls.load(Ordering::SeqCst), 1);

    let finish_started = Instant::now();
    let detached = shutdown.finish(Duration::from_millis(30));
    assert!(
        finish_started.elapsed() < Duration::from_secs(1),
        "finish stalled on blocked close for {:?}",
        finish_started.elapsed()
    );
    assert_eq!(detached, vec!["stalled"]);
    assert!(shutdown.finish(Duration::from_millis(10)).is_empty());

    let _ = release_tx.send(());
    done_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let base_report = |still_running, force_settled, unwind_ms| RestartDrainReport {
        stop: StopKind::PlannedRestart,
        restart: RestartLookup::RecordMissing,
        reason: "planned_restart".into(),
        quiesced: true,
        running_at_start: still_running,
        settled_quietly: 0,
        resumable: Vec::new(),
        force_settled,
        force_settled_attempts: Vec::new(),
        still_running,
        still_running_attempts: Vec::new(),
        requester: None,
        requester_preserved: Vec::new(),
        cooperative_ms: 0,
        unwind_ms,
        waited_ms: unwind_ms,
    };
    assert_eq!(
        subsystem_teardown_grace(&base_report(1, 1, 50)),
        Duration::from_millis(super::super::tools::command::REAP_GRACE_MS)
    );
    assert_eq!(
        subsystem_teardown_grace(&base_report(1, 0, WORKER_LEASE_MS)),
        Duration::from_millis(super::super::tools::command::REAP_GRACE_MS)
    );
    assert_eq!(
        subsystem_teardown_grace(&base_report(0, 0, 0)),
        Duration::from_millis(HEARTBEAT_INTERVAL_MS)
    );
    assert_eq!(
        subsystem_teardown_grace(&base_report(1, 0, 0)),
        Duration::from_millis(HEARTBEAT_INTERVAL_MS)
    );
}

#[test]
fn hydrate_boot_supply_health_scopes_exhaustion_to_owner() {
    use super::super::provider_wire::CircuitState;
    use tofu_resource_fabric::supply::{
        SupplyHealthLedger, SupplyHealthRecord, SupplyHealthStatus,
    };

    let now_ms = 1_800_000_000_000u64;
    let until_ms = now_ms + 3_600_000;
    let cb =
        ProviderCircuitBreaker::with_clock(3, Duration::from_secs(30), Arc::new(move || now_ms));
    let supply_id = "cred:openai:cred-1:acct-1".to_owned();
    let mut ledger = SupplyHealthLedger::default();
    ledger.entries.insert(
        supply_id.clone(),
        SupplyHealthRecord {
            supply_id,
            status: SupplyHealthStatus::Exhausted,
            failure_class: None,
            detail: Some("quota exhausted".into()),
            consecutive_failures: 1,
            cooled_until_ms: Some(until_ms as i64),
            last_failure_at_ms: Some(now_ms as i64),
            last_success_at_ms: None,
            updated_at_ms: now_ms as i64,
        },
    );
    let stale = hydrate_boot_supply_health(&cb, 42, &ledger);
    assert!(stale.is_empty());

    let target = WireEndpointTarget {
        provider_id: "openai".into(),
        credential_id: "cred-1".into(),
        account_id: "acct-1".into(),
        ..WireEndpointTarget::default()
    };
    assert_eq!(
        cb.state_for_target_for_owner(42, &target),
        CircuitState::Open
    );
    assert_eq!(
        cb.state_for_target_for_owner(99, &target),
        CircuitState::Closed
    );
    assert_eq!(
        cb.state_for_target_for_owner(0, &target),
        CircuitState::Closed
    );
}

#[test]
fn hydrate_boot_supply_health_skips_and_reports_stale_temporary_rate_limit_rows() {
    use super::super::provider_wire::CircuitState;
    use tofu_resource_fabric::supply::{
        SupplyHealthLedger, SupplyHealthRecord, SupplyHealthStatus,
    };

    let now_ms = 1_797_951_900_000u64;
    let until_ms = now_ms + 32_000_000;
    let cb =
        ProviderCircuitBreaker::with_clock(3, Duration::from_secs(30), Arc::new(move || now_ms));
    let stale_id = "cred:sub_credit_antigravity:cred_95322c8b435cc8783eff664cd0ca5eef:".to_owned();
    let real_id = "cred:sub_credit_codex:cred_986782070dc838e06de8cb2d9e99e101:".to_owned();
    let mut ledger = SupplyHealthLedger::default();
    ledger.entries.insert(
        stale_id.clone(),
        SupplyHealthRecord {
            supply_id: stale_id.clone(),
            status: SupplyHealthStatus::Exhausted,
            failure_class: None,
            detail: Some("Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying.".into()),
            consecutive_failures: 1,
            cooled_until_ms: Some(until_ms as i64),
            last_failure_at_ms: Some(now_ms as i64),
            last_success_at_ms: None,
            updated_at_ms: now_ms as i64,
        },
    );
    ledger.entries.insert(
        real_id.clone(),
        SupplyHealthRecord {
            supply_id: real_id,
            status: SupplyHealthStatus::Exhausted,
            failure_class: None,
            detail: Some("credit_balance_exhausted: You have no credits remaining.".into()),
            consecutive_failures: 1,
            cooled_until_ms: Some(until_ms as i64),
            last_failure_at_ms: Some(now_ms as i64),
            last_success_at_ms: None,
            updated_at_ms: now_ms as i64,
        },
    );
    let stale = hydrate_boot_supply_health(&cb, 1, &ledger);
    assert_eq!(stale, vec![stale_id]);

    let google_target = WireEndpointTarget {
        provider_id: "sub_credit_antigravity".into(),
        credential_id: "cred_95322c8b435cc8783eff664cd0ca5eef".into(),
        ..WireEndpointTarget::default()
    };
    let codex_target = WireEndpointTarget {
        provider_id: "sub_credit_codex".into(),
        credential_id: "cred_986782070dc838e06de8cb2d9e99e101".into(),
        ..WireEndpointTarget::default()
    };
    assert_eq!(
        cb.state_for_target_for_owner(1, &google_target),
        CircuitState::Closed
    );
    assert_eq!(
        cb.state_for_target_for_owner(1, &codex_target),
        CircuitState::Open
    );
}
