use super::*;

fn retry(delay: f64) -> AttemptDecision {
    AttemptDecision::Retry {
        delay_seconds: delay,
        next_attempt: 2,
    }
}

#[test]
fn transient_classification_is_by_code_only() {
    assert!(is_transient_storage_code("database_timeout"));
    assert!(is_transient_storage_code("database_busy"));
    assert!(is_transient_storage_code("database_unavailable"));
    assert!(!is_transient_storage_code("database_conflict"));
    assert!(!is_transient_storage_code("database_resource_exhausted"));
    // The code wins even when a carrier sets the retryable flag.
    assert!(!classic_retry_classified("database_conflict", true));
    assert!(classic_retry_classified("database_busy", true));
    assert!(!classic_retry_classified("database_busy", false));
}

#[test]
fn v2_transient_answer_replays_a_nonretryable_deadline() {
    assert!(transient_answer("database_timeout", false));
    assert!(transient_answer("database_busy", true));
    assert!(!transient_answer("database_conflict", true));
    assert!(!transient_answer("database_resource_exhausted", false));
}

#[test]
fn a_read_retries_a_classified_transient_failure() {
    let failure = AttemptFailure::authority("database_timeout", true, Some(25), false);
    assert_eq!(
        decide_attempt(AttemptKind::Query, failure, 0, 3, 10.0, false),
        retry(0.025)
    );
}

#[test]
fn a_nonretryable_failure_is_raised_at_once() {
    let failure = AttemptFailure::authority("database_conflict", false, None, false);
    assert_eq!(
        decide_attempt(AttemptKind::Query, failure, 0, 3, 10.0, false),
        AttemptDecision::Stop(StopReason::NotTransient)
    );
    // A flag alone cannot widen a non-transient code.
    let failure = AttemptFailure::authority("database_integrity", true, None, false);
    assert_eq!(
        decide_attempt(AttemptKind::Query, failure, 0, 3, 10.0, false),
        AttemptDecision::Stop(StopReason::NotTransient)
    );
}

#[test]
fn an_ambiguous_command_is_never_replayed() {
    let failure = AttemptFailure::authority("database_timeout", true, Some(1), false);
    assert_eq!(
        decide_attempt(AttemptKind::Command, failure, 0, 3, 10.0, false),
        AttemptDecision::Stop(StopReason::NotReplaySafe)
    );
    let failure = AttemptFailure::transport("database_unavailable", true, Some(1));
    assert_eq!(
        decide_attempt(AttemptKind::Command, failure, 0, 3, 10.0, false),
        AttemptDecision::Stop(StopReason::NotReplaySafe)
    );
}

#[test]
fn a_pre_dispatch_command_retries_under_its_unchanged_identity() {
    let failure = AttemptFailure::authority("database_unavailable", true, None, true);
    assert_eq!(
        decide_attempt(AttemptKind::Command, failure, 0, 3, 10.0, false),
        retry(0.05)
    );
}

#[test]
fn a_transport_failure_cannot_claim_a_pre_dispatch_proof() {
    let mut failure = AttemptFailure::transport("database_unavailable", true, None);
    failure.request_not_dispatched = true;
    assert!(!failure.proved_not_dispatched());
    assert_eq!(
        decide_attempt(AttemptKind::Command, failure, 0, 3, 10.0, false),
        AttemptDecision::Stop(StopReason::NotReplaySafe)
    );
}

#[test]
fn maintenance_and_metrics_classification_matches_the_client_table() {
    let failure = AttemptFailure::authority("database_unavailable", true, None, false);
    assert_eq!(
        decide_attempt(AttemptKind::Maintenance, failure, 0, 1, 10.0, false),
        AttemptDecision::Stop(StopReason::NotReplaySafe)
    );
    assert!(AttemptKind::Query.read_replay_safe());
    assert!(AttemptKind::Metrics.read_replay_safe());
    assert!(AttemptKind::Health.read_replay_safe());
    assert!(!AttemptKind::Command.read_replay_safe());
    assert!(!AttemptKind::Maintenance.read_replay_safe());
    assert_eq!(AttemptKind::Query.attempt_limit(3), 3);
    assert_eq!(AttemptKind::Command.attempt_limit(3), 3);
    assert_eq!(AttemptKind::Maintenance.attempt_limit(3), 1);
}

#[test]
fn exhaustion_wins_over_a_remaining_budget() {
    let failure = AttemptFailure::authority("database_timeout", true, Some(25), false);
    assert_eq!(
        decide_attempt(AttemptKind::Query, failure, 1, 2, 10.0, false),
        AttemptDecision::Stop(StopReason::Exhausted)
    );
    assert_eq!(
        decide_attempt(AttemptKind::Query, failure, 2, 2, 10.0, false),
        AttemptDecision::Stop(StopReason::Exhausted)
    );
}

#[test]
fn the_remaining_budget_stops_before_another_wait() {
    let failure = AttemptFailure::authority("database_timeout", true, Some(25), false);
    assert_eq!(
        decide_attempt(AttemptKind::Query, failure, 0, 3, 0.05, false),
        AttemptDecision::Stop(StopReason::RemainingBudget)
    );
    assert_eq!(
        decide_attempt(AttemptKind::Query, failure, 0, 3, -1.0, false),
        AttemptDecision::Stop(StopReason::RemainingBudget)
    );
    // A delay is never longer than the budget that remains.
    assert_eq!(
        decide_attempt(AttemptKind::Query, failure, 0, 3, 0.06, false),
        retry(0.025)
    );
    let slow_hint = AttemptFailure::authority("database_timeout", true, Some(3500), false);
    assert_eq!(
        decide_attempt(AttemptKind::Query, slow_hint, 0, 3, 3.003, false),
        retry(3.003)
    );
}

#[test]
fn cancellation_is_decided_before_any_retry_classification() {
    let failure = AttemptFailure::authority("database_timeout", true, Some(25), false);
    assert_eq!(
        decide_attempt(AttemptKind::Query, failure, 0, 3, 10.0, true),
        AttemptDecision::Stop(StopReason::Cancelled)
    );
}

#[test]
fn a_missing_or_nonpositive_hint_defaults_to_fifty_milliseconds() {
    assert_eq!(classic_retry_delay(None, 10.0), 0.05);
    assert_eq!(classic_retry_delay(Some(0), 10.0), 0.05);
    assert_eq!(classic_retry_delay(Some(-1), 10.0), 0.05);
    assert_eq!(classic_retry_delay(Some(25), 10.0), 0.025);
}

#[test]
fn the_classic_stop_budget_is_one_grace_per_attempt() {
    assert_eq!(classic_stop_budget_seconds(2.0, 3), 9.0);
    assert_eq!(
        classic_stop_budget_seconds(0.001, 3),
        (0.001_f64 + 1.0) * 3.0
    );
}

#[test]
fn the_transient_retry_schedule_is_attempt_bounded() {
    assert_eq!(
        transient_retry_attempt_limit(&DEFAULT_TRANSIENT_DELAYS_S),
        4
    );
    assert_eq!(
        transient_retry_backoff(0, &DEFAULT_TRANSIENT_DELAYS_S, false),
        Some(1.0)
    );
    assert_eq!(
        transient_retry_backoff(2, &DEFAULT_TRANSIENT_DELAYS_S, false),
        Some(4.0)
    );
    assert_eq!(
        transient_retry_backoff(3, &DEFAULT_TRANSIENT_DELAYS_S, false),
        None
    );
}

#[test]
fn an_abort_during_backoff_stops_without_sleeping_out_the_schedule() {
    assert_eq!(
        transient_retry_backoff(0, &DEFAULT_TRANSIENT_DELAYS_S, true),
        None
    );
}

#[test]
fn busy_command_growth_doubles_to_its_cap() {
    assert_eq!(busy_command_delay(0), 0.002);
    assert_eq!(busy_command_delay(1), 0.004);
    assert_eq!(busy_command_delay(7), 0.256_f64.min(0.250));
    assert_eq!(busy_command_delay(16), 0.250);
    assert_eq!(busy_command_delay(100), 0.250);
}

#[test]
fn availability_growth_keeps_the_first_hint_then_escalates() {
    assert_eq!(availability_delay(0, Some(25)), 0.025);
    assert_eq!(availability_delay(0, None), 0.05);
    assert_eq!(availability_delay(0, Some(0)), 0.05);
    assert_eq!(availability_delay(1, Some(25)), 0.5);
    assert_eq!(availability_delay(2, Some(25)), 1.0);
    assert_eq!(availability_delay(5, None), 8.0);
    assert_eq!(availability_delay(100, None), 8.0);
}

#[test]
fn a_pre_dispatch_busy_rejection_uses_the_availability_schedule() {
    assert_eq!(replay_delay_seconds(0, true, false, Some(25)), 0.002);
    assert_eq!(replay_delay_seconds(0, true, true, Some(25)), 0.025);
    assert_eq!(replay_delay_seconds(2, false, false, Some(25)), 1.0);
}

#[test]
fn jitter_is_quarter_of_the_delay_capped_at_one_second() {
    assert_eq!(jittered_pause(0.5, 0.0), 0.5);
    assert_eq!(jittered_pause(0.5, 1.0), 0.625);
    assert_eq!(jittered_pause(8.0, 1.0), 9.0);
}

#[test]
fn nearest_rank_and_wrapped_windows_match_full_sort() {
    let values: Vec<_> = (1..=267).map(|n| ((n * 31) % 109 + 1) as f64).collect();
    for len in 1..=values.len() {
        let mut sorted = values[..len].to_vec();
        sorted.sort_by(f64::total_cmp);
        for q in [0.0, 0.25, 0.5, QUANTILE, 1.0, 1.1] {
            let rank = (q * len as f64).ceil() as usize;
            assert_eq!(
                nearest_rank(&values[..len], q),
                Some(sorted[rank.clamp(1, len) - 1])
            );
        }
    }
    // At 100 samples p99 excludes the maximum. Cover partial and wrapped
    // windows on both sides of that boundary, including the kind fallback.
    for size in [OBSERVATION_WINDOW, 99, 100, 101, 201] {
        let window = StorageServiceObservations::with_limits(size, 1);
        for (i, &value) in values.iter().enumerate() {
            window.observe("query", "a", value);
            let sample = &values[(i + 1).saturating_sub(size)..=i];
            let expected = (sample.len() >= OPERATION_MINIMUM_SAMPLES)
                .then(|| nearest_rank(sample, QUANTILE).unwrap());
            assert_eq!(window.estimate("query", "a"), expected);
            assert_eq!(window.estimate("query", "b"), expected);
        }
    }
}

#[test]
fn nearest_rank_matches_the_python_quantile() {
    assert_eq!(nearest_rank(&[], 0.99), None);
    assert_eq!(nearest_rank(&[3.0], 0.99), Some(3.0));
    let samples: Vec<f64> = (1..=64).map(f64::from).collect();
    assert_eq!(nearest_rank(&samples, 0.99), Some(64.0));
    assert_eq!(nearest_rank(&samples, 0.5), Some(32.0));
    assert_eq!(nearest_rank(&samples, 0.0), Some(1.0));
}

fn observe(observations: &StorageServiceObservations, kind: &str, operation: &str, value: f64) {
    for _ in 0..16 {
        observations.observe(kind, operation, value);
    }
}

#[test]
fn a_cold_operation_answers_the_floor() {
    let observations = StorageServiceObservations::new();
    assert_eq!(
        observations.estimate("command", "task_results.checkpoint"),
        None
    );
    assert_eq!(
        storage_write_deadline(
            &observations,
            "task_results.checkpoint",
            "command",
            None,
            None
        ),
        1.0
    );
}

#[test]
fn observed_service_time_raises_the_budget() {
    let observations = StorageServiceObservations::new();
    observe(&observations, "command", "task_results.checkpoint", 0.5);
    assert_eq!(
        storage_write_deadline(
            &observations,
            "task_results.checkpoint",
            "command",
            None,
            None
        ),
        2.0
    );
}

#[test]
fn a_fast_authority_keeps_the_budget_at_the_floor() {
    let observations = StorageServiceObservations::new();
    observe(&observations, "command", "task_results.checkpoint", 0.01);
    assert_eq!(
        storage_write_deadline(
            &observations,
            "task_results.checkpoint",
            "command",
            None,
            None
        ),
        1.0
    );
}

#[test]
fn the_ceiling_bounds_the_budget() {
    let observations = StorageServiceObservations::new();
    observe(&observations, "command", "task_results.checkpoint", 5.0);
    assert_eq!(
        storage_write_deadline(
            &observations,
            "task_results.checkpoint",
            "command",
            None,
            Some(4.0)
        ),
        4.0
    );
}

#[test]
fn custom_floor_and_ceiling_compose_with_the_factor() {
    let observations = StorageServiceObservations::new();
    observe(&observations, "command", "fast", 0.01);
    assert_eq!(
        storage_write_deadline(&observations, "fast", "command", Some(0.5), None),
        0.5
    );
    let cramped = StorageServiceObservations::new();
    observe(&cramped, "command", "slow", 5.0);
    assert_eq!(
        storage_write_deadline(&cramped, "slow", "command", Some(3.0), Some(2.0)),
        3.0
    );
    assert_eq!(
        storage_write_deadline(&cramped, "slow", "command", Some(0.0001), None),
        20.0
    );
}

#[test]
fn the_window_ages_out_to_the_fast_authority() {
    let observations = StorageServiceObservations::new();
    for _ in 0..16 {
        observations.observe("command", "task_results.checkpoint", 2.0);
    }
    assert_eq!(
        storage_write_deadline(
            &observations,
            "task_results.checkpoint",
            "command",
            None,
            None
        ),
        8.0
    );
    for _ in 0..64 {
        observations.observe("command", "task_results.checkpoint", 0.02);
    }
    assert_eq!(
        observations.estimate("command", "task_results.checkpoint"),
        Some(0.02)
    );
    assert_eq!(
        storage_write_deadline(
            &observations,
            "task_results.checkpoint",
            "command",
            None,
            None
        ),
        1.0
    );
}

#[test]
fn a_cold_operation_inherits_the_pooled_service_time() {
    let observations = StorageServiceObservations::new();
    observe(&observations, "command", "task_results.checkpoint", 0.5);
    assert_eq!(
        observations.estimate("command", "event.append_batch"),
        Some(0.5)
    );
    assert_eq!(
        storage_write_deadline(&observations, "event.append_batch", "command", None, None),
        2.0
    );
}

#[test]
fn a_query_budget_does_not_answer_a_command() {
    let observations = StorageServiceObservations::new();
    observe(&observations, "query", "task_results.replay_get", 0.5);
    assert_eq!(
        storage_write_deadline(
            &observations,
            "task_results.replay_get",
            "query",
            None,
            None
        ),
        2.0
    );
    assert_eq!(
        storage_write_deadline(
            &observations,
            "task_results.checkpoint",
            "command",
            None,
            None
        ),
        1.0
    );
}

#[test]
fn an_operations_own_window_wins_over_the_pooled_window() {
    let observations = StorageServiceObservations::new();
    observe(&observations, "command", "event.append_batch", 0.5);
    observe(&observations, "command", "task_results.checkpoint", 0.01);
    assert_eq!(
        storage_write_deadline(
            &observations,
            "task_results.checkpoint",
            "command",
            None,
            None
        ),
        1.0
    );
    assert_eq!(
        storage_write_deadline(&observations, "event.append_batch", "command", None, None),
        2.0
    );
}

#[test]
fn the_operation_cardinality_is_bounded() {
    let observations = StorageServiceObservations::with_limits(64, 4);
    for _ in 0..16 {
        observations.observe("command", "op-0", 10.0);
    }
    for index in 1..=5 {
        for _ in 0..20 {
            observations.observe("command", &format!("op-{index}"), 0.01);
        }
    }
    // The oldest operation aged out of the per-operation windows, so only
    // the pooled window of the same kind answers for it.
    assert_eq!(observations.estimate("command", "op-0"), Some(0.01));
}

#[test]
fn refusals_are_not_service_time() {
    let observations = StorageServiceObservations::new();
    observations.observe("command", "task_results.checkpoint", 0.0);
    observations.observe("command", "task_results.checkpoint", -1.0);
    assert_eq!(
        observations.estimate("command", "task_results.checkpoint"),
        None
    );
}

#[test]
fn the_operation_minimum_sample_count_is_eight() {
    let observations = StorageServiceObservations::new();
    for _ in 0..7 {
        observations.observe("command", "task_results.checkpoint", 0.5);
    }
    assert_eq!(
        observations.estimate("command", "task_results.checkpoint"),
        None
    );
    observations.observe("command", "task_results.checkpoint", 0.5);
    assert_eq!(
        observations.estimate("command", "task_results.checkpoint"),
        Some(0.5)
    );
}

#[test]
fn reset_drops_every_sample() {
    let observations = StorageServiceObservations::new();
    observe(&observations, "command", "task_results.checkpoint", 0.5);
    observations.reset();
    assert_eq!(
        observations.estimate("command", "task_results.checkpoint"),
        None
    );
}

#[test]
fn the_live_authority_budget_stops_only_the_next_replay() {
    assert!(live_authority_retry_fits(0.0, 599.9));
    assert!(!live_authority_retry_fits(599.9, 0.1));
    assert!(!live_authority_retry_fits(600.0, 0.0));
    assert!(!live_authority_retry_fits(f64::NAN, 0.0));
    assert!(!live_authority_retry_fits(1.0, f64::INFINITY));
}

#[test]
fn a_per_stage_budget_is_the_smaller_of_the_limit_and_the_remaining_deadline() {
    assert_eq!(compose_stage_budget(5.0, 2.0), Some(2.0));
    assert_eq!(compose_stage_budget(2.0, 5.0), Some(2.0));
    assert_eq!(compose_stage_budget(5.0, 0.0), None);
    assert_eq!(compose_stage_budget(5.0, -1.0), None);
    assert_eq!(compose_stage_budget(0.0, 5.0), None);
}
