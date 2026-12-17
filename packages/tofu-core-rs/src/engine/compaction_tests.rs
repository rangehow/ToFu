use super::*;
use crate::engine::types::ToolCall;

fn completed(text: &str, finish: &str) -> ProviderOutcome {
    ProviderOutcome::Completed {
        text: text.into(),
        tool_calls: vec![],
        finish_reason: finish.into(),
        usage: json!({}),

        reasoning_blocks: Vec::new(),
    }
}

fn measured(total: u64, tools: u64) -> PromptMeasurement {
    PromptMeasurement {
        total_tokens: total,
        tool_schema_tokens: tools,
    }
}

/// Row "an overfull prompt is refused, never head-truncated"
/// (CONTEXT_COMPACTION.md "Complete summaries without a wall-clock
/// deadline"); pins `packages/tofu-compaction/tests`
/// and `packages/tofu-server/tests::
/// test_required_checklist_overflow_refuses_instead_of_dispatching_partial_state`.
#[test]
fn an_overfull_prompt_is_refused_never_head_truncated() {
    let budget = AdmissionBudget::resolve(200_000, 32_000);
    assert_eq!(
        admit(measured(budget.hard_ceiling, 1_000), &budget),
        Admission::Admit
    );
    let over = measured(budget.hard_ceiling + 50_000, 2_000);
    assert!(matches!(
        admit(over, &budget),
        Admission::CompactionRequired { .. }
    ));
    assert!(matches!(
        admit_after_compaction(over, &budget, &CompactionResult::Kept { failure: None }),
        Admission::Refuse(Refusal::StillOverCeiling { .. })
    ));
    assert!(matches!(
        admit_after_compaction(over, &budget, &CompactionResult::Adopted),
        Admission::Refuse(Refusal::StillOverCeiling { .. })
    ));
    assert!(matches!(
        admit(
            measured(budget.hard_ceiling + 1, budget.hard_ceiling),
            &budget
        ),
        Admission::Refuse(Refusal::ToolSchemaFloor { .. })
    ));
}

/// Pins `test_summary_completion_policy::
/// test_first_round_and_economic_target_do_not_reduce_route_capacity`:
/// the ceiling is route capacity (window safety bounded by output room).
#[test]
fn capacity_is_physical_route_capacity() {
    assert_eq!(usable_context(1_000_000), 864_000);
    assert_eq!(window_safety(1_000_000), 777_600);
    assert_eq!(usable_context(100_000), 70_000);
    let budget = AdmissionBudget::resolve(1_050_000, 64_000);
    assert_eq!(budget.hard_ceiling, window_safety(1_050_000));
    let tight = AdmissionBudget::resolve(200_000, 150_000);
    assert_eq!(tight.hard_ceiling, 50_000);
    let Admission::CompactionRequired {
        preserve_budget_tokens,
        ..
    } = admit(measured(900_000, 1_000), &budget)
    else {
        panic!()
    };
    assert_eq!(preserve_budget_tokens, MAX_SUMMARY_PRESERVE_TOKENS);
}

/// Row "only verified complete outputs qualify"; pins
/// `test_summary_completion_policy::
/// test_planned_summary_allowance_reaches_transport_without_accepting_truncation`
/// and `test_nonstream_incomplete_output_is_rejected_and_charged`
/// (finishes length, max_tokens, content_filter, tool_calls, '').
#[test]
fn only_a_verified_complete_summary_qualifies() {
    for finish in ["stop", "end_turn", "stop_sequence", "completed", "STOP"] {
        assert_eq!(
            summary_verdict(&completed("## Objective", finish)).as_deref(),
            Ok("## Objective")
        );
    }
    for finish in ["length", "max_tokens", "content_filter", "tool_calls", ""] {
        assert_eq!(
            summary_verdict(&completed("## Objective", finish)),
            Err(SummaryFailure::Incomplete)
        );
    }
    assert_eq!(
        summary_verdict(&completed("  \n", "stop")),
        Err(SummaryFailure::Empty)
    );
    let dropped = ProviderOutcome::Dropped {
        partial_text: "## Obj".into(),
        detail: "eof".into(),
    };
    assert_eq!(summary_verdict(&dropped), Err(SummaryFailure::Incomplete));
    let with_call = ProviderOutcome::Completed {
        text: "x".into(),
        tool_calls: vec![ToolCall {
            id: "c".into(),
            name: "n".into(),
            arguments: "{}".into(),
        }],
        finish_reason: "stop".into(),
        usage: json!({}),

        reasoning_blocks: Vec::new(),
    };
    assert_eq!(summary_verdict(&with_call), Err(SummaryFailure::Incomplete));
}

#[test]
fn auth_refusals_are_typed_and_refuse_with_their_cause() {
    for status in [401u16, 403] {
        let refused = ProviderOutcome::HttpError {
            status,
            detail: "unauthorized".into(),
            partial_text: String::new(),
        };
        assert_eq!(
            summary_verdict(&refused),
            Err(SummaryFailure::PermissionDenied)
        );
        assert_eq!(
            SummaryFailure::PermissionDenied.code(),
            "summary_permission_denied"
        );
    }
    for status in [400u16, 404, 429, 500, 503] {
        let failed = ProviderOutcome::HttpError {
            status,
            detail: "boom".into(),
            partial_text: String::new(),
        };
        assert_eq!(
            summary_verdict(&failed),
            Err(SummaryFailure::DispatchFailed),
            "status {status}"
        );
    }
    // Over the ceiling, the typed cause survives into the refusal
    // instead of collapsing to a generic compaction failure.
    let budget = AdmissionBudget::resolve(200_000, 32_000);
    let kept = CompactionResult::Kept {
        failure: Some(SummaryFailure::PermissionDenied.code().to_owned()),
    };
    assert_eq!(
        admit_after_compaction(measured(budget.hard_ceiling + 1, 0), &budget, &kept),
        Admission::Refuse(Refusal::CompactionFailed {
            reason: "summary_permission_denied".into(),
            total_tokens: budget.hard_ceiling + 1,
        })
    );
}

fn history() -> Vec<Message> {
    vec![
        Message::text(Role::User, "original request"),
        Message::text(Role::Assistant, "long evidence ".repeat(50)),
        Message::text(Role::User, "follow-up"),
        Message::text(Role::Assistant, "recent tail"),
    ]
}

fn candidate() -> CompactionCandidate {
    let source = history();
    let mut l1 = source.clone();
    l1[1] = Message::text(Role::Assistant, "[preview]");
    CompactionCandidate {
        source,
        l1_projection: l1,
        summarized: (0, 2),
        source_units: (0, 2),
    }
}

/// Row "L1 and L2 planned jointly on a detached candidate, adopted
/// durably"; pins `packages/tofu-compaction/tests::
/// test_joint_candidate_cleans_retained_images_and_keeps_original_archive`
/// (the summary reads original observations, not L1 previews) and
/// `test_joint_failure_keeps_source_and_has_no_l1_side_effects`.
#[test]
fn joint_candidate_is_detached_and_adopted_only_after_a_durable_ack() {
    let candidate = candidate();
    assert_eq!(candidate.summary_input(), &history()[0..2]);
    let mut live: Vec<std::sync::Arc<Message>> =
        history().into_iter().map(std::sync::Arc::new).collect();
    for failure in [
        SummaryFailure::Empty,
        SummaryFailure::Incomplete,
        SummaryFailure::Cancelled,
    ] {
        assert_eq!(candidate.adoption(Err(failure), None).unwrap_err(), failure);
    }
    let pending = candidate.adoption(Ok("summary".into()), None).unwrap();
    assert_eq!(pending.archive["summary"]["complete"], true);
    assert_eq!(
        pending
            .clone()
            .commit(Err::<(), _>("storage down"), true, &mut live),
        CompactionResult::Kept { failure: None }
    );
    assert_eq!(
        pending.clone().commit(Ok::<(), ()>(()), false, &mut live),
        CompactionResult::Kept { failure: None }
    );
    assert_eq!(
        live.iter().map(|m| (**m).clone()).collect::<Vec<_>>(),
        history(),
        "failure keeps the sources"
    );
    assert_eq!(
        pending.commit(Ok::<(), ()>(()), true, &mut live),
        CompactionResult::Adopted
    );
    assert_eq!(live.len(), 3);
    assert_eq!(live[0].content, "summary");
    assert_eq!(candidate.source, history());
}

/// Row "Credential outages retry within the documented bound and settle
/// failed attempts authentically"; pins
/// `packages/tofu-compaction/tests::
/// test_route_reselection_is_bounded_and_request_lifecycle_not_reset` and
/// `test_unsafe_or_owner_stopped_failure_never_reselects`.
#[test]
fn credential_outage_retries_at_most_three_times_within_thirty_seconds() {
    let outage = CredentialFailure {
        transient: true,
        provider_reached: false,
    };
    assert_eq!(
        credential_retry(1, Duration::ZERO, outage, true),
        CredentialRetry::RetryAfter(Duration::from_secs(1))
    );
    assert_eq!(
        credential_retry(2, Duration::from_secs(29), outage, true),
        CredentialRetry::RetryAfter(Duration::from_secs(1))
    );
    assert_eq!(
        credential_retry(2, Duration::from_millis(29_500), outage, true),
        CredentialRetry::RetryAfter(Duration::from_millis(500))
    );
    assert_eq!(
        credential_retry(3, Duration::ZERO, outage, true),
        CredentialRetry::GiveUp
    );
    assert_eq!(
        credential_retry(1, Duration::from_secs(30), outage, true),
        CredentialRetry::GiveUp
    );
    assert!(!credential_retry_after_wait(Duration::from_secs(30)));
    let reached = CredentialFailure {
        transient: true,
        provider_reached: true,
    };
    let permanent = CredentialFailure {
        transient: false,
        provider_reached: false,
    };
    assert_eq!(
        credential_retry(1, Duration::ZERO, reached, true),
        CredentialRetry::GiveUp
    );
    assert_eq!(
        credential_retry(1, Duration::ZERO, permanent, true),
        CredentialRetry::GiveUp
    );
    assert_eq!(
        credential_retry(1, Duration::ZERO, outage, false),
        CredentialRetry::GiveUp
    );
    let receipt = failed_attempt_receipt("working_set", SummaryFailure::CredentialsUnavailable);
    assert_eq!(receipt["status"], "failed");
    assert_eq!(receipt["outcomeReason"], "summary_credentials_unavailable");
}

/// A credential outage that leaves the prompt over the ceiling refuses
/// with the typed cause (`refuse_summary_credentials`); a failed summary
/// whose prompt still physically fits proceeds uncompacted.
#[test]
fn a_credential_outage_over_the_ceiling_refuses_with_its_cause() {
    let budget = AdmissionBudget::resolve(200_000, 32_000);
    let failed = CompactionResult::Kept {
        failure: Some("summary_credentials_unavailable".into()),
    };
    assert_eq!(
        admit_after_compaction(measured(budget.hard_ceiling + 1, 0), &budget, &failed),
        Admission::Refuse(Refusal::SummaryCredentialsUnavailable {
            total_tokens: budget.hard_ceiling + 1
        })
    );
    assert_eq!(
        admit_after_compaction(measured(1_000, 0), &budget, &failed),
        Admission::Admit
    );
    let other = CompactionResult::Kept {
        failure: Some("summary_empty".into()),
    };
    assert!(matches!(
        admit_after_compaction(measured(budget.hard_ceiling + 1, 0), &budget, &other),
        Admission::Refuse(Refusal::CompactionFailed { .. })
    ));
}

fn full_checklist() -> ChecklistSnapshot {
    ChecklistSnapshot {
        items: (0..TODO_MAX_ITEMS)
            .map(|i| ChecklistItem {
                content: format!("{i:03}") + &"s".repeat(TODO_MAX_CONTENT_CHARS - 3),
                status: ["pending", "in_progress", "blocked", "completed"][i % 4].into(),
            })
            .collect(),
        explanation: "e".repeat(TODO_MAX_EXPLANATION_CHARS),
    }
}

/// Row "The full active checklist survives final admission and
/// compaction"; pins `packages/tofu-server/tests::
/// test_final_summary_cannot_remove_snapshot_before_the_same_dispatch`,
/// `test_maximum_active_list_is_complete_even_under_tiny_optional_context_budget`
/// and `test_compaction_carries_state_without_emitting_another_intervention`.
#[test]
fn the_full_active_checklist_survives_compaction() {
    let checklist = full_checklist();
    assert!(checklist.within_bounds(false));
    let pending = candidate()
        .adoption(Ok("summary".into()), Some(&checklist))
        .unwrap();
    let carrier = pending.view.last().unwrap();
    assert_eq!(carrier.content, checklist.carrier_text());
    for item in &checklist.items {
        assert!(carrier.content.contains(&item.content));
    }
    assert!(carrier.content.contains(&checklist.explanation));
    assert!(checklist_visible(&pending.view, &checklist));
}

/// Pins `test_checklist_context::test_unchanged_state_preserves_cache_prefix_and_ignores_quoted_headings`,
/// `test_accepted_todo_result_proves_visibility_without_reinjection` and
/// `test_round_zero_admission_restores_snapshot_before_measurement`.
#[test]
fn restoration_appends_only_when_the_current_list_is_not_visible() {
    let checklist = ChecklistSnapshot {
        items: vec![ChecklistItem {
            content: "write tests".into(),
            status: "in_progress".into(),
        }],
        explanation: String::new(),
    };
    let mut messages = vec![Message::text(Role::User, "task")];
    assert!(restore_checklist(&mut messages, Some(&checklist)));
    let sent = messages.clone();
    assert!(!restore_checklist(&mut messages, Some(&checklist)));
    assert_eq!(messages, sent);
    let mut receipt_history = vec![
        Message::text(Role::User, "task"),
        Message {
            retained_user_history: Vec::new(),
            images: Vec::new(),
            videos: Vec::new(),
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "t".into(),
                name: "todo_write".into(),
                arguments: "{}".into(),
            }],
            tool_call_id: None,
            ..Message::default()
        },
        Message::tool_result(
            "t",
            format!(
                "Checklist updated: 0/1 completed.\n{}",
                checklist.render("Explanation")
            ),
        ),
    ];
    assert!(!restore_checklist(&mut receipt_history, Some(&checklist)));
    let empty = ChecklistSnapshot::default();
    assert!(empty
        .carrier_text()
        .contains("The accepted todo list is empty."));
    assert!(!restore_checklist(&mut receipt_history, None));
}

#[test]
fn cost_guards_cap_long_context_price_cliff_and_dispatch_coordinators() {
    // Flat-priced 1M models (no pricing-tier cliff) enjoy their full 1M window.
    let flat_1m = AdmissionBudget::resolve_for_model(
        1_000_000,
        16_000,
        false,
        Some("deepseek-v4.1-flash"),
        None,
    );
    assert!(
        flat_1m.hard_ceiling > 700_000,
        "flat 1M model must not be mis-locked at 272K, got {}",
        flat_1m.hard_ceiling
    );
    // Models with a real 272K pricing-tier jump (`gpt-6.1-terra`) stay guarded below 272K.
    let tiered_1m =
        AdmissionBudget::resolve_for_model(1_000_000, 16_000, false, Some("gpt-6.1-terra"), None);
    assert!(
        tiered_1m.hard_ceiling <= 272_000,
        "tiered 1M model must compact before its 272K pricing cliff, got {}",
        tiered_1m.hard_ceiling
    );
    // Models with a real 200K pricing-tier jump (`muse-ember-1.0`) stay guarded below 200K.
    let tiered_200k =
        AdmissionBudget::resolve_for_model(1_000_000, 16_000, false, Some("muse-ember-1.0"), None);
    assert!(
        tiered_200k.hard_ceiling <= 200_000,
        "200K-cliff model must compact before 200K cliff, got {}",
        tiered_200k.hard_ceiling
    );
    let coord_1m = AdmissionBudget::resolve_with_cost_guards(1_000_000, 16_000, true);
    assert!(
        coord_1m.hard_ceiling <= 180_000,
        "dispatch coordinator must compact at or below 180K history cap, got {}",
        coord_1m.hard_ceiling
    );
    let small = AdmissionBudget::resolve_with_cost_guards(128_000, 8_000, true);
    assert_eq!(
        small,
        AdmissionBudget::resolve(128_000, 8_000),
        "models already below 180K keep their natural physical budget"
    );
    // 1M-window model whose max_output_tokens (384K) exceeds the 180K coordinator
    // cap must NOT collapse hard_ceiling to 1 (ToolSchemaFloor).
    let large_output_coord = AdmissionBudget::resolve_with_cost_guards(1_000_000, 384_000, true);
    assert!(
        large_output_coord.hard_ceiling >= 150_000 && large_output_coord.hard_ceiling <= 180_000,
        "1M model with 384K max_output_tokens must keep healthy prompt ceiling, got {}",
        large_output_coord.hard_ceiling
    );
    // Physical output reservation is still enforced when it is the tighter bound.
    let output_tight = AdmissionBudget::resolve_with_cost_guards(1_000_000, 900_000, false);
    assert_eq!(output_tight.hard_ceiling, 100_000);
}

#[test]
fn degenerate_zero_room_budgets_and_failed_zero_output_are_refused() {
    let cred_failure = CompactionResult::Kept {
        failure: Some(SummaryFailure::CredentialsUnavailable.code().to_owned()),
    };
    let empty_failure = CompactionResult::Kept {
        failure: Some(SummaryFailure::Empty.code().to_owned()),
    };
    for budget in [
        AdmissionBudget::resolve(100, 100),
        AdmissionBudget::resolve(100, 200),
        AdmissionBudget::resolve(0, 0),
        AdmissionBudget::resolve(0, 10),
        AdmissionBudget::resolve(1, 0),
        AdmissionBudget::resolve_with_pricing_cliff(200_000, 32_000, false, Some(1)),
    ] {
        assert_eq!(
            budget.hard_ceiling, 0,
            "expected zero ceiling for {budget:?}"
        );
        for tokens in [0u64, 1] {
            let prompt = measured(tokens, 0);
            assert!(
                matches!(
                    admit(prompt, &budget),
                    Admission::Refuse(Refusal::ToolSchemaFloor { .. })
                ),
                "admit must refuse zero-room budget {budget:?} at {tokens} tokens"
            );
            assert!(
                matches!(
                    admit_after_compaction(prompt, &budget, &CompactionResult::Adopted),
                    Admission::Refuse(Refusal::StillOverCeiling { .. })
                ),
                "Adopted must refuse zero-room budget {budget:?} at {tokens} tokens"
            );
            assert!(
                matches!(
                    admit_after_compaction(
                        prompt,
                        &budget,
                        &CompactionResult::Kept { failure: None }
                    ),
                    Admission::Refuse(Refusal::StillOverCeiling { .. })
                ),
                "Kept(None) must refuse zero-room budget {budget:?} at {tokens} tokens"
            );
            assert_eq!(
                admit_after_compaction(prompt, &budget, &cred_failure),
                Admission::Refuse(Refusal::SummaryCredentialsUnavailable {
                    total_tokens: tokens,
                }),
                "credential failure must stay typed on zero-room budget {budget:?}"
            );
            assert_eq!(
                admit_after_compaction(prompt, &budget, &empty_failure),
                Admission::Refuse(Refusal::CompactionFailed {
                    reason: "summary_empty".into(),
                    total_tokens: tokens,
                }),
                "compaction failure must stay typed on zero-room budget {budget:?}"
            );
        }
    }

    // Even if a caller manually passes a clamped `hard_ceiling: 1` or overflowing `output_tokens`,
    // `admit_after_compaction` must refuse without admitting or wrapping on addition.
    for budget in [
        AdmissionBudget {
            context_window: 100,
            window_safety: 63,
            output_tokens: 100,
            hard_ceiling: 1,
        },
        AdmissionBudget {
            context_window: 100,
            window_safety: 0,
            output_tokens: 10,
            hard_ceiling: 1,
        },
        AdmissionBudget {
            context_window: 100,
            window_safety: 63,
            output_tokens: u64::MAX,
            hard_ceiling: 1,
        },
    ] {
        assert!(matches!(
            admit_after_compaction(measured(1, 0), &budget, &CompactionResult::Adopted),
            Admission::Refuse(Refusal::StillOverCeiling {
                total_tokens: 1,
                ..
            })
        ));
        assert!(matches!(
            admit_after_compaction(measured(1, 0), &budget, &empty_failure),
            Admission::Refuse(Refusal::CompactionFailed {
                total_tokens: 1,
                ..
            })
        ));
    }

    // Zero output reservation cannot defer a failed compaction, though an adopted
    // prompt that fits the positive prompt ceiling still admits.
    let zero_output = AdmissionBudget::resolve(200_000, 0);
    assert_eq!(
        admit_after_compaction(measured(1_000, 0), &zero_output, &CompactionResult::Adopted),
        Admission::Admit
    );
    assert_eq!(
        admit_after_compaction(measured(1_000, 0), &zero_output, &empty_failure),
        Admission::Refuse(Refusal::CompactionFailed {
            reason: "summary_empty".into(),
            total_tokens: 1_000,
        })
    );
}
