//! The restart trigger must not silently discard live work.
//!
//! A `POST /restart` is what stops the serving worker, and the worker's shutdown
//! is what decides the fate of every in-flight Turn. These tests drive the
//! trigger's hold decision against a scripted worker observation, so they prove
//! the three behaviours that matter without starting a worker:
//!
//! 1. a registered live attempt makes the trigger wait instead of firing,
//! 2. the wait is bounded — a busy worker is released at the deadline and the
//!    restart still happens (with the drain settling the remainder under the
//!    explicit `planned_restart` cause), and
//! 3. every outcome is named in the restart record: cause, actor, in-flight
//!    counts, waited time and the settlement cause are never silent.

use std::cell::RefCell;
use std::time::{Duration, Instant};
use tofu_manager::http::{
    await_restart_quiescence, RestartTriggerObservation, RESTART_QUIESCE_MAX_WAIT_ENV,
};

fn observation(quiet: bool, in_flight: usize) -> RestartTriggerObservation {
    // What the gate used to read: the front door only, nothing from the engine.
    RestartTriggerObservation::combine(Some((quiet, Some(in_flight))), None)
}

/// The front door's answer and the engine's own count, side by side: the two
/// sources `observe_worker_live_attempts` combines into one observation.
fn sources(
    front_door_quiet: bool,
    front_door_in_flight: usize,
    engine_in_flight: Option<usize>,
) -> RestartTriggerObservation {
    RestartTriggerObservation::combine(
        Some((front_door_quiet, Some(front_door_in_flight))),
        engine_in_flight,
    )
}

/// (1) A live in-flight attempt is not discarded: the trigger holds until the
/// worker reports it settled, then releases the restart.
#[test]
fn a_live_attempt_makes_the_restart_trigger_wait_until_it_settles() {
    let calls = RefCell::new(0usize);
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        10.0,
        Duration::from_millis(10),
        || {
            let mut calls = calls.borrow_mut();
            *calls += 1;
            // Two attempts in flight, settling on the fourth observation.
            if *calls < 4 {
                Some(observation(false, 2))
            } else {
                Some(observation(true, 0))
            }
        },
    );
    let elapsed = started.elapsed();

    assert_eq!(decision.outcome, "quiet", "{decision:?}");
    assert!(decision.deferred, "the trigger had to wait: {decision:?}");
    assert_eq!(decision.cause, "release-server");
    assert_eq!(decision.actor, "release-server");
    assert_eq!(decision.in_flight_at_start, Some(2), "{decision:?}");
    assert_eq!(decision.in_flight_at_release, Some(0), "{decision:?}");
    assert_eq!(decision.probes, 4, "{decision:?}");
    assert!(elapsed >= Duration::from_millis(25), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    // The restart still happens: a held trigger is a delayed trigger, never a
    // cancelled one.
    assert!(decision.proceeds(), "{decision:?}");

    let record = decision.to_json();
    assert_eq!(record["outcome"], "quiet");
    assert_eq!(record["cause"], "release-server");
    assert_eq!(record["actor"], "release-server");
    assert_eq!(record["inFlightAtStart"], 2);
    assert_eq!(record["settlement"], "planned_restart");
}

/// (2) The hold is bounded: a worker that never goes quiet is released at the
/// deadline, the restart proceeds, and the record says the release was forced.
#[test]
fn a_worker_that_never_settles_is_released_at_the_deadline_and_the_restart_proceeds() {
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.2,
        Duration::from_millis(20),
        || Some(observation(false, 3)),
    );
    let elapsed = started.elapsed();

    assert_eq!(decision.outcome, "deadline", "{decision:?}");
    assert!(!decision.deferred, "{decision:?}");
    assert!(decision.proceeds(), "a forced restart must still restart");
    assert_eq!(decision.in_flight_at_start, Some(3), "{decision:?}");
    assert_eq!(decision.in_flight_at_release, Some(3), "{decision:?}");
    assert!(decision.probes > 1, "{decision:?}");
    assert!(elapsed >= Duration::from_millis(180), "{elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(5),
        "the hold must never exceed its budget: {elapsed:?}"
    );

    // Nothing is silent: the operator sees how much work was released.
    let line = decision.log_line();
    assert!(line.contains("outcome=deadline"), "{line}");
    assert!(line.contains("cause=release-server"), "{line}");
    assert!(line.contains("inFlightAtRelease=3"), "{line}");
    assert!(line.contains("settlement=planned_restart"), "{line}");
}

/// (3a) A worker that cannot be observed (not serving, probe failed, an older
/// build without the endpoint) never holds the restart.
#[test]
fn an_unobservable_worker_never_holds_the_restart() {
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        60.0,
        Duration::from_millis(10),
        || None,
    );

    assert_eq!(decision.outcome, "cannot-observe", "{decision:?}");
    assert!(!decision.deferred, "{decision:?}");
    assert!(decision.proceeds(), "{decision:?}");
    assert_eq!(decision.in_flight_at_start, None, "{decision:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "no hold");
    assert_eq!(decision.probes, 1, "{decision:?}");
}

/// (3b) An idle worker costs exactly one observation and no wait.
#[test]
fn an_idle_worker_restarts_with_a_single_observation() {
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        60.0,
        Duration::from_millis(10),
        || Some(observation(true, 0)),
    );

    assert_eq!(decision.outcome, "quiet-now", "{decision:?}");
    assert!(!decision.deferred, "{decision:?}");
    assert_eq!(decision.probes, 1, "{decision:?}");
    assert!(decision.waited_s < 0.05, "{decision:?}");
    assert!(decision.log_line().contains("inFlightAtStart=0"));
}

/// (4) The gate must read the engine, not the front door. The front door's
/// `GET /health/quiescence` reported `quiet` with `inFlight: 0` while the engine
/// held its attempts (manager journal 16:13: `outcome=quiet-now
/// inFlightAtStart=0 inFlightAtRelease=0 waitedS=0.1` next to the engine's
/// `runningAtStart=8`), so the restart fired 0.1 s after the request and SIGTERMed
/// the engine mid-Turn. A front door that claims quiet is never enough on its
/// own: while the engine reports live attempts the trigger holds, and only a zero
/// from the engine releases it.
#[test]
fn a_blind_front_door_cannot_release_a_restart_the_engine_is_still_working() {
    let calls = RefCell::new(0usize);
    let started = Instant::now();
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        10.0,
        Duration::from_millis(20),
        || {
            let mut calls = calls.borrow_mut();
            *calls += 1;
            // The front door lies for the whole hold; the engine settles on the
            // fourth observation.
            let engine = if *calls < 4 { Some(8) } else { Some(0) };
            Some(sources(true, 0, engine))
        },
    );
    let elapsed = started.elapsed();

    assert_eq!(decision.outcome, "quiet", "{decision:?}");
    assert!(
        decision.deferred,
        "the engine's attempts held it: {decision:?}"
    );
    assert_eq!(
        decision.in_flight_at_start,
        Some(8),
        "the engine's count, not the front door's zero: {decision:?}"
    );
    assert_eq!(decision.front_door_at_start, Some(0), "{decision:?}");
    assert_eq!(decision.engine_at_start, Some(8), "{decision:?}");
    assert_eq!(decision.engine_at_release, Some(0), "{decision:?}");
    assert_eq!(decision.probes, 4, "{decision:?}");
    assert!(elapsed >= Duration::from_millis(45), "{elapsed:?}");
    assert!(decision.proceeds(), "a held restart still restarts");

    // The record names which source said what, so the next audit does not have to
    // infer it from a journal line.
    let record = decision.to_json();
    assert_eq!(record["frontDoorAtStart"], 0);
    assert_eq!(record["engineAtStart"], 8);
    let line = decision.log_line();
    assert!(line.contains("frontDoor=0"), "{line}");
    assert!(line.contains("engine=8"), "{line}");
    assert!(line.contains("inFlightAtStart=8"), "{line}");
    assert!(line.contains("settlement=planned_restart"), "{line}");
}

/// (5) Fail closed at the deadline too: the front door's quiet never turns an
/// engine that is still working into a clean release — the trigger reports
/// `deadline` with the engine's count, and the restart proceeds.
#[test]
fn a_deadline_release_reports_the_engine_count_not_the_front_door_zero() {
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.15,
        Duration::from_millis(20),
        || Some(sources(true, 0, Some(3))),
    );

    assert_eq!(decision.outcome, "deadline", "{decision:?}");
    assert_eq!(decision.in_flight_at_release, Some(3), "{decision:?}");
    assert_eq!(decision.front_door_at_release, Some(0), "{decision:?}");
    assert_eq!(decision.engine_at_release, Some(3), "{decision:?}");
    assert!(decision.proceeds(), "{decision:?}");
    let line = decision.log_line();
    assert!(line.contains("engineAtRelease=3"), "{line}");
    assert!(line.contains("inFlightAtRelease=3"), "{line}");
}

/// (3c) The owner override restores the unconditional restart exactly.
#[test]
fn a_zero_budget_disables_the_hold_without_touching_the_restart() {
    let calls = RefCell::new(0usize);
    let decision = await_restart_quiescence(
        "release-server",
        "release-server",
        0.0,
        Duration::from_millis(10),
        || {
            *calls.borrow_mut() += 1;
            Some(observation(false, 4))
        },
    );

    assert_eq!(*calls.borrow(), 0, "a disabled hold never observes");
    assert_eq!(decision.outcome, "disabled", "{decision:?}");
    assert!(decision.proceeds(), "{decision:?}");
    assert!(decision.log_line().contains("outcome=disabled"));
}

/// The override is a real, documented environment variable name.
#[test]
fn the_hold_budget_is_owner_overridable_by_name() {
    assert_eq!(
        RESTART_QUIESCE_MAX_WAIT_ENV,
        "TOFU_SUPERVISOR_RESTART_QUIESCE_MAX_WAIT_S"
    );
}
