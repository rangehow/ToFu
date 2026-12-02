//! The `tofu-storage-policy` example replays the committed oracle case table.
//!
//! The Python parity suite compares every decision against the actual Python
//! owners; this test keeps the driver itself runnable under plain `cargo test`.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn fixture_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/storage_policy_cases.json")
}

fn decisions() -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_tofu-storage-policy"))
        .arg(fixture_path())
        .output()
        .expect("run the policy example");
    assert!(
        output.status.success(),
        "policy example failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("policy example prints JSON")
}

fn case<'a>(section: &'a Value, name: &str) -> &'a Value {
    section
        .as_array()
        .expect("section array")
        .iter()
        .find(|case| case["name"] == name)
        .unwrap_or_else(|| panic!("missing fixture case {name}"))
}

#[test]
fn the_policy_example_replays_every_section() {
    let fixture: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture_path()).expect("read the policy fixture"),
    )
    .expect("fixture JSON");
    let decisions = decisions();
    for section in ["classic_retry", "transient_retry", "v2_retry", "deadline"] {
        assert_eq!(
            decisions[section].as_array().expect("decision array").len(),
            fixture[section].as_array().expect("fixture array").len(),
            "{section} case count"
        );
    }
}

#[test]
fn the_policy_example_keeps_the_classification_and_budget_decisions() {
    let decisions = decisions();
    let classic = &decisions["classic_retry"];

    let retried = case(classic, "read_retries_transient_then_succeeds");
    assert_eq!(retried["attempts"], serde_json::json!([0, 1]));
    assert_eq!(retried["slept"], serde_json::json!([0.025]));
    assert_eq!(retried["outcome"], "ok");

    let ambiguous = case(classic, "ambiguous_command_is_never_replayed");
    assert_eq!(ambiguous["attempts"], serde_json::json!([0]));
    assert_eq!(ambiguous["slept"], serde_json::json!([]));
    assert_eq!(ambiguous["outcome"], "error");

    let budget = case(classic, "remaining_budget_stops_without_another_wait");
    assert_eq!(budget["attempts"], serde_json::json!([0, 1]));
    assert_eq!(budget["slept"], serde_json::json!([18.0]));
    assert_eq!(budget["outcome"], "error");

    let cancelled = case(classic, "cancellation_stops_before_classification");
    assert_eq!(cancelled["attempts"], serde_json::json!([0]));
    assert_eq!(cancelled["slept"], serde_json::json!([]));
}

#[test]
fn the_policy_example_keeps_the_transient_schedule() {
    let decisions = decisions();
    let transient = &decisions["transient_retry"];
    let exhausted = case(transient, "budget_exhaustion_reraises_the_last_error");
    assert_eq!(exhausted["attempts"], 4);
    assert_eq!(exhausted["slept"], serde_json::json!([1.0, 2.0, 4.0]));
    assert_eq!(exhausted["outcome"], "error");

    let aborted = case(transient, "abort_during_backoff_stops_at_once");
    assert_eq!(aborted["attempts"], 1);
    assert_eq!(aborted["slept"], serde_json::json!([]));
}

#[test]
fn the_policy_example_keeps_the_v2_replay_growth() {
    let decisions = decisions();
    let v2 = &decisions["v2_retry"];

    let busy = case(v2, "busy_command_uses_its_sixteen_attempt_growth");
    assert_eq!(busy["attempts"], serde_json::json!([0, 1, 2, 3, 4, 5]));
    assert_eq!(
        busy["slept"],
        serde_json::json!([0.002, 0.004, 0.008, 0.016, 0.032])
    );

    let timeout = case(v2, "query_retries_a_nonretryable_deadline");
    assert_eq!(timeout["attempts"], serde_json::json!([0, 1]));
    assert_eq!(timeout["slept"], serde_json::json!([0.025]));
    assert_eq!(timeout["outcome"], "ok");

    let closed = case(v2, "connection_closed_command_replays_on_its_receipt");
    assert_eq!(closed["attempts"], serde_json::json!([0, 1]));
    assert_eq!(closed["slept"], serde_json::json!([0.05]));
    assert_eq!(closed["outcome"], "ok");
}

#[test]
fn the_policy_example_keeps_the_observed_service_deadline() {
    let decisions = decisions();
    let deadline = &decisions["deadline"];

    let cold = case(deadline, "cold_operation_answers_the_floor");
    assert_eq!(cold["queries"][0]["estimate"], Value::Null);
    assert_eq!(cold["queries"][0]["deadline"], 1.0);

    let pooled = case(deadline, "cold_operation_inherits_pooled_service_time");
    assert_eq!(pooled["queries"][0]["estimate"], 0.5);
    assert_eq!(pooled["queries"][0]["deadline"], 2.0);

    let cardinality = case(deadline, "operation_cardinality_is_bounded");
    assert_eq!(cardinality["queries"][0]["estimate"], 0.01);
    assert_eq!(cardinality["queries"][0]["deadline"], 1.0);
}
