//! Submission-readiness verdict derivation and gate application
//! (check health, venue policy, figure audit, completeness, PDF layout physics,
//! and verified multi-model CCF-A panel reviews).

use serde_json::Value;
use tofu_research::research::figure_depth_audit::FigureAuditSummary;

use super::{
    normalize_review_decision, panel_receipt_is_coherent, simulated_review_from_health,
    truncate_text, PaperCheckHealth, PaperManuscriptOverview, SubmissionGateSummary,
    SubmissionOverride, SubmissionReadiness, VenueGateSummary,
};

/// Derive the honest per-paper submission verdict from existing check/review/venue/completeness gates.
#[allow(clippy::too_many_arguments)]
pub fn derive_submission_readiness(
    venue: Option<String>,
    year: Option<u32>,
    check_health: &PaperCheckHealth,
    compile_status: &str,
    has_source_checks: bool,
    venue_policy: Option<&VenueGateSummary>,
    figure_audit: &FigureAuditSummary,
    completeness_audit: Option<&tofu_research::research::paper_depth::ManuscriptCompletenessAudit>,
    user_override: Option<SubmissionOverride>,
) -> SubmissionReadiness {
    let blockers = check_health.open_blocker_count;
    let warnings = check_health.warning_count;
    let venue_errors = venue_policy.map_or(0, |gate| gate.errors.len());
    let venue_warnings = venue_policy.map_or(0, |gate| gate.warnings.len());
    let decision = normalize_review_decision(check_health.review_decision.as_deref());
    let simulated_review = simulated_review_from_health(check_health);
    let review_present = simulated_review.is_some();
    let evaluated = has_source_checks || review_present || venue_policy.is_some();
    let review_negative = matches!(decision, Some("reject" | "borderline_reject"));
    let review_score_without_decision =
        check_health.review_score.is_some() && check_health.review_decision.is_none();
    let venue_policy_clean =
        venue_policy.is_some_and(|gate| gate.passed == Some(true) && gate.errors.is_empty());
    let figure_gate_failed =
        !figure_audit.blocking_errors.is_empty() || !figure_audit.passed || !figure_audit.verified;
    let completeness_failed = completeness_audit
        .is_some_and(|c| c.active && (!c.passed || !c.blocking_errors.is_empty()));
    let completeness_warnings = completeness_audit.map_or(0, |c| c.warnings.len());
    let verdict = if !evaluated {
        "unknown"
    } else if blockers > 0
        || compile_status == "error"
        || venue_errors > 0
        || review_negative
        || figure_gate_failed
        || completeness_failed
    {
        "red"
    } else if venue.is_none()
        || venue_policy.is_none()
        || !venue_policy_clean
        || !check_health.passed_checks
        || warnings > 0
        || venue_warnings > 0
        || completeness_warnings > 0
        || decision.is_some_and(|dec| dec != "accept")
        || review_score_without_decision
    {
        "amber"
    } else {
        "green"
    };

    let mut blocking_gaps: Vec<String> = Vec::new();
    for issue in check_health
        .issues
        .iter()
        .filter(|iss| iss.severity == "error")
        .take(8)
        .map(|iss| iss.message.clone())
        .chain(
            venue_policy
                .into_iter()
                .flat_map(|gate| gate.errors.iter().take(8).cloned()),
        )
        .chain(figure_audit.blocking_errors.iter().take(8).cloned())
    {
        let clean = truncate_text(&issue, 240);
        if !clean.is_empty() && !blocking_gaps.contains(&clean) && blocking_gaps.len() < 16 {
            blocking_gaps.push(clean);
        }
    }
    // Completeness gaps (missing appendix / experiment evidence, body fill,
    // section anatomy) must survive even when other gates already filled the
    // general gap budget: they are the measured evidence of an unsubmittable
    // manuscript and can never be dropped from the shared acceptance brief.
    if let Some(comp) = completeness_audit.filter(|c| c.active) {
        for issue in &comp.blocking_errors {
            let clean = truncate_text(issue, 240);
            if !clean.is_empty() && !blocking_gaps.contains(&clean) {
                blocking_gaps.push(clean);
            }
        }
    }

    let mut reasons: Vec<String> = Vec::new();
    reasons.push(format!(
        "{blockers} blocking error(s), {warnings} warning(s) from source/LaTeX/review checks"
    ));
    reasons.push(format!(
        "compile_status={compile_status}; passed_checks={}",
        check_health.passed_checks
    ));
    if let Some(gate) = venue_policy {
        reasons.push(format!(
            "venue policy {} for {}: {} error(s), {} warning(s)",
            if gate.passed == Some(true) {
                "passed"
            } else {
                "failed"
            },
            gate.venue.as_deref().unwrap_or("venue"),
            gate.errors.len(),
            gate.warnings.len()
        ));
    } else if let Some(venue_name) = venue.as_deref() {
        reasons.push(format!(
            "venue policy gate unavailable for {venue_name} (compiled/source input required)"
        ));
    } else {
        reasons.push("no target venue specified; venue policy gate not evaluated".to_owned());
    }
    reasons.push(format!(
        "figure quality audit: status={}, checked={}, unverified={}, blocking_errors={}",
        figure_audit.status,
        figure_audit.checked_figures,
        figure_audit.unverified_figures,
        figure_audit.blocking_errors.len()
    ));
    if let Some(comp) = completeness_audit.filter(|c| c.active) {
        reasons.push(format!(
            "CCF-A completeness & section anatomy: passed={}, body_pages={:?}/{}, body_words={}, limitations={}w ({:.1}%), appendix_pages={:?} ({} secs, {}w), blocking_errors={}",
            comp.passed,
            comp.body_pages,
            comp.page_limit,
            comp.body_words,
            comp.limitations_words,
            comp.limitations_share_pct,
            comp.appendix_pages,
            comp.appendix_sections,
            comp.appendix_words,
            comp.blocking_errors.len()
        ));
    }
    if let Some(review) = &simulated_review {
        let parts = [
            review.venue.clone(),
            review.overall_score.clone(),
            review.decision.clone(),
        ]
        .into_iter()
        .flatten()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        reasons.push(if parts.is_empty() {
            "simulated review present (not a real reviewer verdict)".to_owned()
        } else {
            format!("simulated review (not a real reviewer verdict): {parts}")
        });
    }
    if let Some(user) = &user_override {
        if user.force_submit {
            reasons.push(format!(
                "user override: force_submit=true ({})",
                truncate_text(&user.reason, 160)
            ));
        }
    }

    let mut next_actions: Vec<String> = Vec::new();
    if blockers > 0 {
        let first = check_health
            .issues
            .iter()
            .find(|iss| iss.severity == "error")
            .map(|iss| truncate_text(&iss.message, 160))
            .unwrap_or_default();
        next_actions.push(if first.is_empty() {
            format!("Resolve {blockers} blocking check error(s) and re-run paper_audit.")
        } else {
            format!("Resolve {blockers} blocking check error(s); start with: {first}")
        });
    }
    if let Some(gate) = venue_policy {
        if let Some(first) = gate.errors.first() {
            next_actions.push(format!(
                "Fix venue conformance for {}: {}",
                gate.venue.as_deref().unwrap_or("target venue"),
                truncate_text(first, 160)
            ));
        }
    } else if venue.is_none() {
        next_actions.push(
            "Set the target venue (paper_frame venue or venue_hint) so venue policy gates can run."
                .to_owned(),
        );
    }
    if warnings > 0 || venue_warnings > 0 {
        let count = warnings + venue_warnings;
        next_actions.push(format!(
            "Review {count} warning(s) in Checks & Review and re-run paper_audit."
        ));
    }
    if figure_gate_failed {
        let first = figure_audit
            .blocking_errors
            .first()
            .map(|e| truncate_text(e, 160))
            .unwrap_or_else(|| {
                "Fix or verify the figure quality audit before submission.".to_string()
            });
        next_actions.push(format!("Fix figure quality gate: {first}"));
    }
    if completeness_failed {
        if let Some(comp) = completeness_audit {
            for fb in &comp.actionable_feedback {
                next_actions.push(format!(
                    "Fix CCF-A completeness gate: {}",
                    truncate_text(fb, 180)
                ));
            }
        }
    }
    if let Some(review) = &simulated_review {
        let weakness = review.weaknesses.first().cloned().or_else(|| {
            review
                .revision_plan
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        });
        if let Some(weakness) = weakness {
            next_actions.push(format!(
                "Address simulated review weakness: {}",
                truncate_text(&weakness, 160)
            ));
        }
    }
    if !has_source_checks {
        next_actions.push(
            "Compile a current PDF with readable text and keep the LaTeX source so checks can run."
                .to_owned(),
        );
    }
    if user_override.as_ref().is_some_and(|user| user.force_submit) {
        next_actions.push(format!(
            "User override recorded: force submit while verdict stays {verdict}."
        ));
    }
    if verdict == "green" {
        let venue_label = venue.as_deref().unwrap_or("the target venue");
        next_actions.push(format!(
            "Ready for {venue_label}: run paper_audit once more before submission."
        ));
    }

    SubmissionReadiness {
        venue,
        year,
        verdict: verdict.to_owned(),
        reasons,
        blocking_gaps,
        next_actions,
        gate_summary: SubmissionGateSummary {
            blockers,
            warnings,
            passed_checks: check_health.passed_checks,
            compile_status: compile_status.to_owned(),
            has_source_checks,
            review_decision: check_health.review_decision.clone(),
        },
        venue_policy: venue_policy.cloned(),
        figure_audit: figure_audit.clone(),
        completeness_audit: completeness_audit.cloned(),
        pdf_layout_physics: None,
        simulated_review,
        multi_model_panel: None,
        user_override,
    }
}

/// Apply deterministic physical PDF layout & float-physics findings onto `SubmissionReadiness`.
pub fn apply_pdf_layout_physics_to_readiness(
    readiness: &mut SubmissionReadiness,
    physics: &crate::pdf_layout_physics::PdfLayoutPhysicsAudit,
) {
    if !physics.active {
        return;
    }
    readiness.pdf_layout_physics = Some(physics.clone());
    readiness.reasons.push(format!(
        "PDF physical layout & float physics: passed={}, pages={}, p_end={:?} (L={:.0}%/R={:.0}%), min_table_font={:?}pt, blocking_errors={}",
        physics.passed,
        physics.total_pages,
        physics.final_body_page,
        physics.final_body_left_fill.unwrap_or(0.0) * 100.0,
        physics.final_body_right_fill.unwrap_or(0.0) * 100.0,
        physics.min_table_font_pt,
        physics.blocking_errors.len(),
    ));
    if !physics.blocking_errors.is_empty() {
        for err in &physics.blocking_errors {
            let clean = truncate_text(err, 240);
            if !clean.is_empty() && !readiness.blocking_gaps.contains(&clean) {
                readiness.blocking_gaps.push(clean);
            }
        }
        readiness.verdict = "red".to_owned();
        if let Some(first) = physics.blocking_errors.first() {
            readiness.next_actions.insert(
                0,
                format!(
                    "Fix PDF physical layout defect: {}",
                    truncate_text(first, 180)
                ),
            );
        }
    } else if !physics.warnings.is_empty() && readiness.verdict == "green" {
        readiness.verdict = "amber".to_owned();
    }
}

fn panel_summary_is_coherent(summary: &Value) -> bool {
    let Some(obj) = summary.as_object() else {
        return false;
    };
    if obj.get("schema").and_then(Value::as_str)
        != Some(tofu_research::research::iteration::PANEL_REVIEW_SCHEMA)
    {
        return false;
    }
    if obj
        .get("pdf_sha256")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return false;
    }
    let Some(decision) =
        normalize_review_decision(obj.get("consensus_decision").and_then(Value::as_str))
    else {
        return false;
    };
    let accepted = obj
        .get("accepted_ccfa")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !accepted {
        return true;
    }
    let unbiased = obj
        .get("unbiased_multi_model")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model_count = obj
        .get("independent_model_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let family_count = obj
        .get("distinct_creator_families")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let blocking_empty = obj
        .get("blocking_gaps")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let fatal_empty = obj
        .get("fatal_flaws")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let reject_count = obj
        .get("reject_reviewer_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    matches!(decision, "accept" | "strong_accept")
        && unbiased
        && model_count >= 2
        && family_count >= 2
        && blocking_empty
        && fatal_empty
        && reject_count == 0
}

fn apply_panel_summary_to_readiness(readiness: &mut SubmissionReadiness, summary: &Value) {
    if !panel_summary_is_coherent(summary) {
        return;
    }
    let venue = summary.get("venue").and_then(Value::as_str).unwrap_or("");
    let independent_model_count = summary
        .get("independent_model_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let family_count = summary
        .get("distinct_creator_families")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let consensus_decision = summary
        .get("consensus_decision")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ac_venue_overall = summary
        .get("ac_venue_overall")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mean_venue_overall = summary
        .get("mean_venue_overall")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let scale_max = summary
        .get("scale_max")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let accepted_ccfa = summary
        .get("accepted_ccfa")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reject_reviewer_count = summary
        .get("reject_reviewer_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let rationale = summary
        .get("rationale")
        .and_then(Value::as_str)
        .unwrap_or("");
    let blocking_gaps: Vec<&str> = summary
        .get("blocking_gaps")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let has_fatal_flaws = summary
        .get("fatal_flaws")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());

    readiness.multi_model_panel = Some(summary.clone());
    readiness.gate_summary.review_decision = Some(consensus_decision.to_owned());
    readiness.reasons.push(format!(
        "multi-model CCF-A panel ({venue}, {independent_model_count} independent model(s) across {family_count} creator family(ies)): decision={consensus_decision}, AC={ac_venue_overall:.1}/{scale_max:.0}, mean={mean_venue_overall:.2}/{scale_max:.0}, accepted={accepted_ccfa}",
    ));
    if !accepted_ccfa {
        for gap in &blocking_gaps {
            let clean = truncate_text(gap, 240);
            if !clean.is_empty() && !readiness.blocking_gaps.contains(&clean) {
                readiness.blocking_gaps.push(clean);
            }
        }
        let severe = has_fatal_flaws
            || reject_reviewer_count > 0
            || matches!(
                normalize_review_decision(Some(consensus_decision)),
                Some("reject" | "borderline_reject")
            );
        if severe {
            readiness.verdict = "red".to_owned();
        } else if readiness.verdict == "green" || readiness.verdict == "unknown" {
            readiness.verdict = "amber".to_owned();
        }
        let next_action = summary
            .get("next_action")
            .and_then(|v| {
                serde_json::from_value::<tofu_research::research::iteration::IterationAction>(
                    v.clone(),
                )
                .ok()
                .map(|a| format!("{a:?}"))
                .or_else(|| v.as_str().map(str::to_owned))
            })
            .unwrap_or_else(|| "Revise".to_owned());
        let rollback_stage = summary
            .get("rollback_stage")
            .and_then(|v| {
                serde_json::from_value::<tofu_research::research::iteration::RollbackStage>(
                    v.clone(),
                )
                .ok()
                .map(|s| format!("{s:?}"))
                .or_else(|| v.as_str().map(str::to_owned))
            })
            .unwrap_or_else(|| "Drafting".to_owned());
        let detail = if !rationale.is_empty() {
            truncate_text(rationale, 200)
        } else if let Some(first_gap) = blocking_gaps.first() {
            truncate_text(first_gap, 200)
        } else {
            format!("consensus decision `{consensus_decision}`")
        };
        readiness.next_actions.insert(
            0,
            format!(
                "Multi-model CCF-A panel requires `{next_action}` (rollback stage `{rollback_stage}`): {detail}"
            ),
        );
    }
}

/// Apply a SHA-256-verified multi-model CCF-A panel receipt onto an already-computed
/// `SubmissionReadiness` so panel acceptance, fatal flaws, missing references, and
/// non-linear next actions (`restart_from_scratch`, `upgrade_figures_and_visuals`, etc.)
/// govern the project showcase and Watchdog wakes directly.
pub fn apply_verified_panel_to_readiness(
    readiness: &mut SubmissionReadiness,
    panel: &tofu_research::research::iteration::MultiModelPanelReceipt,
) {
    // Callers already verify content-addressing, version freshness, venue and
    // manuscript binding; an incoherent or unknown-decision receipt never
    // governs acceptance even when passed directly.
    if panel.schema != tofu_research::research::iteration::PANEL_REVIEW_SCHEMA
        || panel.pdf_sha256.trim().is_empty()
        || !panel_receipt_is_coherent(panel)
    {
        return;
    }
    let mut summary = tofu_research::research::iteration::panel_receipt_summary_json(panel);
    if let Some(obj) = summary.as_object_mut() {
        obj.insert(
            "reject_reviewer_count".to_owned(),
            Value::from(panel.reject_reviewer_count),
        );
        obj.insert(
            "rationale".to_owned(),
            Value::String(panel.rationale.clone()),
        );
    }
    apply_panel_summary_to_readiness(readiness, &summary);
}

/// Recompute only the review/check-derived fields while preserving and
/// re-applying the venue policy gate, PDF physical layout physics gate,
/// multi-model panel gate, and recorded user override.
pub fn recompute_submission_readiness(ms: &mut PaperManuscriptOverview) {
    let prev = ms.submission_readiness.clone();
    let mut next = derive_submission_readiness(
        prev.venue,
        prev.year,
        &ms.check_health,
        &ms.compile_status,
        ms.main_tex_path.is_some(),
        prev.venue_policy.as_ref(),
        &prev.figure_audit,
        prev.completeness_audit.as_ref(),
        prev.user_override,
    );
    if let Some(ref phys) = prev.pdf_layout_physics {
        if phys.active {
            apply_pdf_layout_physics_to_readiness(&mut next, phys);
        } else {
            next.pdf_layout_physics = Some(phys.clone());
        }
    }
    if let Some(ref panel) = prev.multi_model_panel {
        apply_panel_summary_to_readiness(&mut next, panel);
        if next.multi_model_panel.is_none() {
            next.multi_model_panel = Some(panel.clone());
        }
    }
    ms.submission_readiness = next;
}
