//! Pure-Rust verifier-loop policy and state machine (`loop_policy.py` + `loop_runtime.py`).

use serde_json::{json, Map, Value};

pub use tofu_contracts::orchestration_passive_loop::{
    DEFAULT_EXECUTOR_MAX_ITERATIONS, DEFAULT_MAX_ITERATIONS,
};
pub const MAX_EXECUTOR_MAX_ITERATIONS: i64 = 64;
pub const MAX_REPLANS: i64 = 3;
pub const MAX_ZERO_DELIVERABLE_TURNS: i64 = 2;

pub const BUDGET_POLICY_BOUNDED: &str = "bounded";
pub const BUDGET_POLICY_CHECKPOINT_EXTEND: &str = "checkpoint_extend";
pub const GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS: usize = 80;

pub const ZERO_DELIVERABLE_DIRECTIVE: &str = concat!(
    "Your last attempts produced no durable deliverable. Reassess the next ",
    "step: if the exploration already answered the important questions, move ",
    "to a concrete deliverable now. If more read-only investigation is ",
    "genuinely required, state the specific unanswered question and inspect ",
    "new evidence that can answer it. Do not mutate state merely to satisfy ",
    "this guard.",
);

pub const REPEATED_FEEDBACK_DIRECTIVE: &str = concat!(
    "The reviewer feedback is worded similarly to an earlier turn. This is ",
    "only a strategy-change hint, not proof that the work is stuck. Compare ",
    "the feedback with the latest attempt: verify whether the issue still ",
    "exists, then either address the concrete remaining gap with a different ",
    "approach or show the reviewer the evidence that it is resolved.",
);

pub const DIMINISHING_RETURNS_DIRECTIVE: &str = concat!(
    "Recent turns edited overlapping targets without increasing the ",
    "reviewer-reported count of resolved criteria. This can still be valid ",
    "incremental work, so it is not a stop condition. Reassess the approach: ",
    "verify whether the edits are converging, choose a different strategy if ",
    "they are not, and keep the structured progress line accurate.",
);

pub const GOAL_COMPLETION_EVIDENCE_DIRECTIVE: &str = concat!(
    "Do not declare the objective complete without the required machine ",
    "evidence line. Verify the acceptance criteria, then end the reply with ",
    "[PROGRESS: resolved=X remaining=Y]. TASK_DONE is accepted only when ",
    "remaining=0.",
);

pub const GOAL_REMAINING_DIRECTIVE: &str = concat!(
    "You declared the objective complete, but your own progress line says ",
    "remaining={remaining}. Completion requires remaining=0: drive the ",
    "remaining acceptance criteria to done (or explicitly justify why each ",
    "is out of scope), then re-issue your verdict with an updated ",
    "[PROGRESS: resolved=X remaining=0] line.",
);

pub const GOAL_STOP_VERIFY_CHALLENGE_DIRECTIVE: &str = concat!(
    "You declared the objective complete without verifying anything ",
    "yourself this run \u{2014} the assistant changed real state, and an owner ",
    "sign-off requires independent evidence, not the assistant's ",
    "self-report. Before declaring completion again, use your tools to ",
    "check the most consequential claims (read the changed files, run or ",
    "inspect the tests/build), then re-issue your verdict with the ",
    "[PROGRESS: resolved=X remaining=Y] line. If verification exposes a ",
    "gap, give the assistant the gap instead of declaring completion.",
);

pub const GOAL_STOP_VACUOUS_CHALLENGE_DIRECTIVE: &str = concat!(
    "You declared the objective complete with resolved=0 and zero ",
    "state-changing work anywhere in this run \u{2014} an empty close-out. Either ",
    "the objective genuinely needs no tool work (a subjective/advisory ",
    "question already answered): then restate completion with a one-line ",
    "justification of WHY no work was needed; or work remains: then name ",
    "the concrete next step. End with the [PROGRESS: resolved=X ",
    "remaining=Y] line.",
);

pub const GOAL_BUDGET_CHECKPOINT_DIRECTIVE: &str = concat!(
    "The iteration budget window closed and was extended automatically ",
    "because the work is still advancing \u{2014} budget is never a reason to ",
    "stop, rush, or shrink the objective. Continue with the same standard: ",
    "the full original scope, verified. If genuinely every remaining item ",
    "is blocked on the human or an unreachable external system, state that ",
    "blocking condition and its evidence explicitly in your reply so the ",
    "reviewer can judge it.",
);

pub const GOAL_BLOCKED_REMAINING_DIRECTIVE: &str = concat!(
    "You declared the work blocked, but your own progress line says ",
    "remaining=0 \u{2014} with nothing remaining that is a completion claim, not ",
    "a blockage. Either verify the acceptance criteria and issue ",
    "[VU: TASK_DONE], or name the concrete remaining blocker and re-issue ",
    "with an accurate [PROGRESS: resolved=X remaining=Y] line.",
);

pub const GOAL_BLOCKED_JUSTIFICATION_DIRECTIVE: &str = concat!(
    "Your blocked claim carried no concrete justification. A blocked ",
    "verdict requires the specific blocking condition, the evidence that ",
    "it is genuine and has repeated across consecutive turns, and exactly ",
    "what is needed to unblock. Re-issue with that evidence, or continue ",
    "the work.",
);

pub const GOAL_BLOCKED_CHALLENGE_DIRECTIVE: &str = concat!(
    "Your blocked claim was challenged. Declare [VERDICT: BLOCKED] again ",
    "only if the same genuine blocker persisted across consecutive turns ",
    "and no safe action remains: restate the blocking condition, why no ",
    "agent-reachable step can resolve it, and what the human must provide. ",
    "Otherwise continue the work toward the objective.",
);

pub fn loop_constants() -> Value {
    json!({
        "DEFAULT_MAX_ITERATIONS": DEFAULT_MAX_ITERATIONS,
        "DEFAULT_EXECUTOR_MAX_ITERATIONS": DEFAULT_EXECUTOR_MAX_ITERATIONS,
        "MAX_EXECUTOR_MAX_ITERATIONS": MAX_EXECUTOR_MAX_ITERATIONS,
        "MAX_REPLANS": MAX_REPLANS,
        "MAX_ZERO_DELIVERABLE_TURNS": MAX_ZERO_DELIVERABLE_TURNS,
        "BUDGET_POLICY_BOUNDED": BUDGET_POLICY_BOUNDED,
        "BUDGET_POLICY_CHECKPOINT_EXTEND": BUDGET_POLICY_CHECKPOINT_EXTEND,
        "GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS": GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS,
        "ZERO_DELIVERABLE_DIRECTIVE": ZERO_DELIVERABLE_DIRECTIVE,
        "REPEATED_FEEDBACK_DIRECTIVE": REPEATED_FEEDBACK_DIRECTIVE,
        "DIMINISHING_RETURNS_DIRECTIVE": DIMINISHING_RETURNS_DIRECTIVE,
        "GOAL_COMPLETION_EVIDENCE_DIRECTIVE": GOAL_COMPLETION_EVIDENCE_DIRECTIVE,
        "GOAL_REMAINING_DIRECTIVE": GOAL_REMAINING_DIRECTIVE,
        "GOAL_STOP_VERIFY_CHALLENGE_DIRECTIVE": GOAL_STOP_VERIFY_CHALLENGE_DIRECTIVE,
        "GOAL_STOP_VACUOUS_CHALLENGE_DIRECTIVE": GOAL_STOP_VACUOUS_CHALLENGE_DIRECTIVE,
        "GOAL_BUDGET_CHECKPOINT_DIRECTIVE": GOAL_BUDGET_CHECKPOINT_DIRECTIVE,
        "GOAL_BLOCKED_REMAINING_DIRECTIVE": GOAL_BLOCKED_REMAINING_DIRECTIVE,
        "GOAL_BLOCKED_JUSTIFICATION_DIRECTIVE": GOAL_BLOCKED_JUSTIFICATION_DIRECTIVE,
        "GOAL_BLOCKED_CHALLENGE_DIRECTIVE": GOAL_BLOCKED_CHALLENGE_DIRECTIVE,
    })
}

pub fn bounded_executor_iterations(value: &Value, default: i64) -> i64 {
    let candidate = match value {
        Value::Null => default,
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f as i64
                } else {
                    default
                }
            } else {
                default
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                default
            } else {
                trimmed.parse::<i64>().unwrap_or(default)
            }
        }
        _ => default,
    };
    candidate.clamp(1, MAX_EXECUTOR_MAX_ITERATIONS)
}

pub fn advance_zero_deliverable_streak(current: i64, reported: bool, state_changing: i64) -> i64 {
    if !reported {
        return 0;
    }
    if state_changing <= 0 {
        current.max(0) + 1
    } else {
        0
    }
}

pub fn should_inject_zero_deliverable(streak: i64) -> bool {
    streak >= MAX_ZERO_DELIVERABLE_TURNS
}

pub fn validate_budget_policy(policy: &str) -> Result<(), String> {
    if policy == BUDGET_POLICY_BOUNDED || policy == BUDGET_POLICY_CHECKPOINT_EXTEND {
        Ok(())
    } else {
        Err(format!("unsupported loop budget policy: '{policy}'"))
    }
}

fn opt_i64(val: Option<&Value>) -> Option<i64> {
    match val {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub fn init_loop_state(
    loop_id: &str,
    planner_id: Option<&str>,
    max_iterations: i64,
    configured_cap: i64,
    budget_policy: &str,
) -> Result<Value, String> {
    validate_budget_policy(budget_policy)?;
    let window = max_iterations.min(configured_cap).max(1);
    let state = json!({
        "loop_id": loop_id,
        "planner_id": planner_id,
        "budget_policy": budget_policy,
        "window": window,
        "cap": window,
        "iteration": 0,
        "completed_iterations": 0,
        "zero_streak": 0,
        "replans": 0,
        "exit_reason": "max_iterations",
        "replan_exhausted": false,
        "producer_sc_total": 0,
        "stop_challenged": false,
        "blocked_challenged": false,
        "strategy_nudged": false,
        "checkpoints": 0,
        "checkpoint_sc_mark": 0,
        "checkpoint_resolved_mark": Value::Null,
    });
    let start_event = json!({
        "type": "loop_start",
        "node_id": loop_id,
        "max_iterations": window,
        "planner": planner_id,
    });
    Ok(json!({
        "state": state,
        "start_event": start_event,
    }))
}

/// Evaluate the post-verdict decision phase of one Python-path verifier-loop iteration.
///
/// Mirrors `OrchestrationLoopRuntime._run_python` lines 344-697 byte-for-byte.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_iteration(
    state_val: &Value,
    verifier_role: &str,
    phase_in: &str,
    defect: Option<&str>,
    remaining: Option<i64>,
    cum_resolved: Option<i64>,
    latest_cum_resolved: Option<i64>,
    vu_tool_rounds: i64,
    justification_chars: usize,
    stuck_detected: bool,
    no_progress_window: i64,
) -> Result<Value, String> {
    let mut state: Map<String, Value> = state_val
        .as_object()
        .cloned()
        .ok_or_else(|| "loop state must be an object".to_string())?;

    let loop_id = state
        .get("loop_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let planner_id = state
        .get("planner_id")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let budget_policy = state
        .get("budget_policy")
        .and_then(Value::as_str)
        .unwrap_or(BUDGET_POLICY_BOUNDED)
        .to_string();
    let window = state.get("window").and_then(Value::as_i64).unwrap_or(1);
    let mut cap = state.get("cap").and_then(Value::as_i64).unwrap_or(window);
    let iteration = state.get("iteration").and_then(Value::as_i64).unwrap_or(1);
    let mut replans = state.get("replans").and_then(Value::as_i64).unwrap_or(0);
    let mut exit_reason = state
        .get("exit_reason")
        .and_then(Value::as_str)
        .unwrap_or("max_iterations")
        .to_string();
    let mut replan_exhausted = state
        .get("replan_exhausted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let producer_sc_total = state
        .get("producer_sc_total")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut stop_challenged = state
        .get("stop_challenged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut blocked_challenged = state
        .get("blocked_challenged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut strategy_nudged = state
        .get("strategy_nudged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut checkpoints = state
        .get("checkpoints")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut checkpoint_sc_mark = state
        .get("checkpoint_sc_mark")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut checkpoint_resolved_mark = opt_i64(state.get("checkpoint_resolved_mark"));

    let mut phase = phase_in.to_string();
    let mut directives: Vec<String> = Vec::new();
    let mut events: Vec<Value> = Vec::new();
    let mut action = "continue".to_string();
    let mut replan_num: i64 = 0;

    if verifier_role == "virtual_user" {
        if phase == "stop" {
            if remaining.is_none() {
                phase = "worker".to_string();
                directives.push(GOAL_COMPLETION_EVIDENCE_DIRECTIVE.to_string());
                events.push(json!({
                    "type": "goal_completion_evidence_missing",
                    "node_id": loop_id,
                    "iteration": iteration,
                }));
            } else if let Some(rem) = remaining.filter(|&r| r > 0) {
                phase = "worker".to_string();
                directives.push(GOAL_REMAINING_DIRECTIVE.replace("{remaining}", &rem.to_string()));
                events.push(json!({
                    "type": "goal_stop_rejected",
                    "node_id": loop_id,
                    "iteration": iteration,
                    "reason": "remaining",
                    "remaining": rem,
                }));
            } else if !stop_challenged && producer_sc_total > 0 && vu_tool_rounds == 0 {
                stop_challenged = true;
                phase = "worker".to_string();
                directives.push(GOAL_STOP_VERIFY_CHALLENGE_DIRECTIVE.to_string());
                events.push(json!({
                    "type": "goal_stop_rejected",
                    "node_id": loop_id,
                    "iteration": iteration,
                    "reason": "unverified",
                }));
            } else if !stop_challenged
                && cum_resolved.unwrap_or(0) == 0
                && producer_sc_total == 0
                && vu_tool_rounds == 0
            {
                stop_challenged = true;
                phase = "worker".to_string();
                directives.push(GOAL_STOP_VACUOUS_CHALLENGE_DIRECTIVE.to_string());
                events.push(json!({
                    "type": "goal_stop_rejected",
                    "node_id": loop_id,
                    "iteration": iteration,
                    "reason": "vacuous",
                }));
            }
        } else if phase == "blocked" {
            if remaining.is_none() {
                phase = "worker".to_string();
                directives.push(GOAL_COMPLETION_EVIDENCE_DIRECTIVE.to_string());
                events.push(json!({
                    "type": "goal_blocked_rejected",
                    "node_id": loop_id,
                    "iteration": iteration,
                    "reason": "evidence_missing",
                }));
            } else if remaining.is_some_and(|r| r <= 0) {
                phase = "worker".to_string();
                directives.push(GOAL_BLOCKED_REMAINING_DIRECTIVE.to_string());
                events.push(json!({
                    "type": "goal_blocked_rejected",
                    "node_id": loop_id,
                    "iteration": iteration,
                    "reason": "remaining_zero",
                }));
            } else if justification_chars < GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS {
                phase = "worker".to_string();
                directives.push(GOAL_BLOCKED_JUSTIFICATION_DIRECTIVE.to_string());
                events.push(json!({
                    "type": "goal_blocked_rejected",
                    "node_id": loop_id,
                    "iteration": iteration,
                    "reason": "vacuous",
                }));
            } else if !blocked_challenged {
                blocked_challenged = true;
                phase = "worker".to_string();
                directives.push(GOAL_BLOCKED_CHALLENGE_DIRECTIVE.to_string());
                events.push(json!({
                    "type": "goal_blocked_rejected",
                    "node_id": loop_id,
                    "iteration": iteration,
                    "reason": "challenged",
                }));
            } else {
                exit_reason = "vu_blocked".to_string();
            }
        }
    }

    if phase == "stop" {
        exit_reason = "stop".to_string();
        action = "break".to_string();
    } else if exit_reason == "vu_blocked" {
        action = "break".to_string();
    } else {
        if stuck_detected && !strategy_nudged && iteration < cap {
            strategy_nudged = true;
            directives.push(REPEATED_FEEDBACK_DIRECTIVE.to_string());
            events.push(json!({
                "type": "stuck_detected",
                "node_id": loop_id,
                "iteration": iteration,
                "action": "strategy_nudge",
            }));
        }

        if verifier_role == "virtual_user"
            && !strategy_nudged
            && iteration < cap
            && no_progress_window > 0
        {
            strategy_nudged = true;
            directives.push(DIMINISHING_RETURNS_DIRECTIVE.to_string());
            events.push(json!({
                "type": "no_progress",
                "node_id": loop_id,
                "iteration": iteration,
                "window": no_progress_window,
                "action": "strategy_nudge",
            }));
        }

        if phase == "planner" && planner_id.is_some() && replans < MAX_REPLANS && iteration < cap {
            replans += 1;
            replan_num = replans;
            let defect_preview: String = defect.unwrap_or("").chars().take(200).collect();
            events.push(json!({
                "type": "replan",
                "node_id": loop_id,
                "planner": planner_id,
                "replan": replans,
                "defect": defect_preview,
            }));
            action = "replan".to_string();
        } else {
            if phase == "planner" && replans >= MAX_REPLANS {
                replan_exhausted = true;
            }

            if budget_policy == BUDGET_POLICY_CHECKPOINT_EXTEND && iteration == cap {
                let sc_delta = producer_sc_total - checkpoint_sc_mark;
                let resolved_delta =
                    latest_cum_resolved.map(|r| r - checkpoint_resolved_mark.unwrap_or(0));
                if sc_delta > 0 || resolved_delta.unwrap_or(0) > 0 {
                    checkpoints += 1;
                    checkpoint_sc_mark = producer_sc_total;
                    if let Some(resolved_now) = latest_cum_resolved {
                        checkpoint_resolved_mark =
                            Some(checkpoint_resolved_mark.unwrap_or(0).max(resolved_now));
                    }
                    cap += window;
                    directives.push(GOAL_BUDGET_CHECKPOINT_DIRECTIVE.to_string());
                    events.push(json!({
                        "type": "goal_budget_checkpoint",
                        "node_id": loop_id,
                        "iteration": iteration,
                        "action": "extend",
                        "window": window,
                        "new_max": cap,
                        "state_changing_delta": sc_delta,
                        "resolved_delta": resolved_delta,
                        "checkpoint": checkpoints,
                    }));
                } else {
                    events.push(json!({
                        "type": "goal_budget_checkpoint",
                        "node_id": loop_id,
                        "iteration": iteration,
                        "action": "stalled",
                        "window": window,
                        "state_changing_delta": sc_delta,
                        "resolved_delta": resolved_delta,
                    }));
                    exit_reason = "stalled".to_string();
                    action = "break".to_string();
                }
            }
        }
    }

    state.insert("cap".into(), json!(cap));
    state.insert("replans".into(), json!(replans));
    state.insert("exit_reason".into(), json!(exit_reason));
    state.insert("replan_exhausted".into(), json!(replan_exhausted));
    state.insert("stop_challenged".into(), json!(stop_challenged));
    state.insert("blocked_challenged".into(), json!(blocked_challenged));
    state.insert("strategy_nudged".into(), json!(strategy_nudged));
    state.insert("checkpoints".into(), json!(checkpoints));
    state.insert("checkpoint_sc_mark".into(), json!(checkpoint_sc_mark));
    state.insert(
        "checkpoint_resolved_mark".into(),
        match checkpoint_resolved_mark {
            Some(v) => json!(v),
            None => Value::Null,
        },
    );

    Ok(json!({
        "state": Value::Object(state),
        "action": action,
        "directives": directives,
        "events": events,
        "replan": replan_num,
        "exit_reason": exit_reason,
    }))
}

pub fn finalize_exit_reason(state: &Value) -> String {
    let reason = state
        .get("exit_reason")
        .and_then(Value::as_str)
        .unwrap_or("max_iterations");
    let replan_exhausted = state
        .get("replan_exhausted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if reason == "max_iterations" && replan_exhausted {
        "replan_exhausted".to_string()
    } else {
        reason.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_iterations_clamps_and_defaults() {
        assert_eq!(bounded_executor_iterations(&Value::Null, 12), 12);
        assert_eq!(bounded_executor_iterations(&json!(""), 12), 12);
        assert_eq!(bounded_executor_iterations(&json!(0), 12), 1);
        assert_eq!(bounded_executor_iterations(&json!(999), 12), 64);
        assert_eq!(bounded_executor_iterations(&json!("15"), 12), 15);
        assert_eq!(bounded_executor_iterations(&json!("bad"), 12), 12);
    }

    #[test]
    fn zero_streak_resets_when_unreported_or_positive() {
        assert_eq!(advance_zero_deliverable_streak(1, false, 0), 0);
        assert_eq!(advance_zero_deliverable_streak(1, true, 0), 2);
        assert!(should_inject_zero_deliverable(2));
        assert_eq!(advance_zero_deliverable_streak(2, true, 1), 0);
    }

    #[test]
    fn checkpoint_extend_extends_on_progress_and_stalls_on_zero() {
        let mut init =
            init_loop_state("loop", None, 2, 2, BUDGET_POLICY_CHECKPOINT_EXTEND).expect("init");
        let st = init.get_mut("state").unwrap().as_object_mut().unwrap();
        st.insert("iteration".into(), json!(2));
        st.insert("producer_sc_total".into(), json!(1));
        let res = evaluate_iteration(
            &Value::Object(st.clone()),
            "virtual_user",
            "worker",
            None,
            Some(1),
            Some(1),
            Some(1),
            0,
            0,
            false,
            0,
        )
        .expect("eval");
        assert_eq!(res["action"], "continue");
        assert_eq!(res["state"]["cap"], 4);
        assert_eq!(res["events"][0]["action"], "extend");

        let mut st2 = res["state"].as_object().unwrap().clone();
        st2.insert("iteration".into(), json!(4));
        let res2 = evaluate_iteration(
            &Value::Object(st2),
            "virtual_user",
            "worker",
            None,
            Some(1),
            Some(1),
            Some(1),
            0,
            0,
            false,
            0,
        )
        .expect("eval2");
        assert_eq!(res2["action"], "break");
        assert_eq!(res2["exit_reason"], "stalled");
    }

    #[test]
    fn vu_stop_and_blocked_challenges_enforce_evidence() {
        let mut init = init_loop_state("l", None, 5, 5, BUDGET_POLICY_BOUNDED).unwrap();
        let st = init.get_mut("state").unwrap().as_object_mut().unwrap();
        st.insert("iteration".into(), json!(1));
        st.insert("producer_sc_total".into(), json!(2));

        let missing = evaluate_iteration(
            &Value::Object(st.clone()),
            "virtual_user",
            "stop",
            None,
            None,
            None,
            None,
            0,
            0,
            false,
            0,
        )
        .unwrap();
        assert_eq!(missing["action"], "continue");
        assert_eq!(
            missing["events"][0]["type"],
            "goal_completion_evidence_missing"
        );

        let unverified = evaluate_iteration(
            &missing["state"],
            "virtual_user",
            "stop",
            None,
            Some(0),
            Some(1),
            Some(1),
            0,
            0,
            false,
            0,
        )
        .unwrap();
        assert_eq!(unverified["events"][0]["reason"], "unverified");
        assert_eq!(unverified["state"]["stop_challenged"], true);

        let accepted = evaluate_iteration(
            &unverified["state"],
            "virtual_user",
            "stop",
            None,
            Some(0),
            Some(1),
            Some(1),
            0,
            0,
            false,
            0,
        )
        .unwrap();
        assert_eq!(accepted["action"], "break");
        assert_eq!(accepted["exit_reason"], "stop");
    }
}
