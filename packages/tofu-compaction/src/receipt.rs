//! Bounded compaction receipt builder (`_receipt`).

use serde_json::{json, Map, Value};

use crate::common::{
    char_len, coerce_count, extract_distinct_strings, py_is_truthy, py_round, short_text,
    strict_int, strict_nonneg_finite,
};
use crate::summary_failure::{
    failure_matches_attempts, validate_summary_attempts, validate_summary_failure,
};

pub const COMPACTION_RECEIPT_SCHEMA_VERSION: &str = "tofu.compaction-receipt/v1";
pub const MAX_RECEIPT_RECENT_FILES: usize = 8;

fn duration_ms(v: Option<&Value>) -> i64 {
    let Some(val) = v else {
        return 0;
    };
    let num = match val {
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    if num.is_finite() {
        let r = num.round_ties_even();
        (r as i64).max(0)
    } else {
        0
    }
}

fn parse_float_opt(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    match val {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

pub fn economics_details(economics: Option<&Value>, normalized_cache_read: i64) -> Value {
    let Some(econ) = economics.and_then(Value::as_object) else {
        return json!({});
    };
    let payback_value = parse_float_opt(econ.get("payback_rounds")).unwrap_or(f64::INFINITY);
    let mut details = Map::new();
    details.insert(
        "droppedTokens".into(),
        Value::from(coerce_count(econ.get("dropped_tokens"))),
    );
    details.insert(
        "cacheReadTokens".into(),
        Value::from(normalized_cache_read.max(0)),
    );
    details.insert(
        "cacheRewriteTokens".into(),
        Value::from(coerce_count(econ.get("cache_rewrite_tokens"))),
    );
    let summary_cost_tokens = match econ.get("summary_cost_tokens") {
        Some(v) if !v.is_null() => Value::from(coerce_count(Some(v))),
        _ => Value::Null,
    };
    details.insert("summaryCostTokens".into(), summary_cost_tokens);
    details.insert(
        "paybackRounds".into(),
        if payback_value.is_finite() {
            json!(py_round(payback_value, 3))
        } else {
            Value::Null
        },
    );
    details.insert(
        "pricingSource".into(),
        Value::String(short_text(econ.get("pricing_source"), 80)),
    );

    if let Some(lim) = parse_float_opt(econ.get("payback_limit_rounds")) {
        if lim.is_finite() && lim >= 0.0 {
            details.insert("paybackLimitRounds".into(), json!(py_round(lim, 3)));
        }
    }
    if econ.contains_key("restored_context_reserve_tokens") {
        details.insert(
            "restoredContextReserveTokens".into(),
            Value::from(coerce_count(econ.get("restored_context_reserve_tokens"))),
        );
        details.insert(
            "candidateMeasurementScope".into(),
            Value::String(short_text(econ.get("candidate_measurement_scope"), 80)),
        );
    }
    for (source, target) in [
        ("rewrite_cost_usd", "cacheRewriteCostUsd"),
        ("summary_cost_usd", "summaryCostUsd"),
        ("savings_per_round_usd", "savingsPerRoundUsd"),
        ("total_cost_usd", "totalCostUsd"),
    ] {
        let rounded = parse_float_opt(econ.get(source))
            .filter(|a| a.is_finite() && *a >= 0.0)
            .map(|a| json!(py_round(a, 9)))
            .unwrap_or(Value::Null);
        details.insert(target.into(), rounded);
    }
    details.insert(
        "costBasis".into(),
        Value::String("metered_api_equivalent".into()),
    );
    details.insert(
        "pricingKnown".into(),
        Value::Bool(econ.get("pricing_known").is_some_and(py_is_truthy)),
    );
    let payback_policy = short_text(econ.get("payback_policy"), 80);
    if !payback_policy.is_empty() {
        details.insert("paybackPolicy".into(), Value::String(payback_policy));
    }
    Value::Object(details)
}

pub fn summary_selection_details(value: Option<&Value>) -> Value {
    let Some(obj) = value.and_then(Value::as_object) else {
        return json!({});
    };
    let score = obj.get("score");
    let eligible = obj.get("eligibleRoutes").and_then(strict_int);
    let ranking = obj.get("ranking").and_then(Value::as_str).unwrap_or("");

    if matches!(
        ranking,
        "subscription_resource_tier_then_cost_aa"
            | "authorized_resource_cost_then_aa"
            | "paid_api_then_resource_cost_aa"
    ) {
        let source = obj.get("source").and_then(Value::as_str).unwrap_or("");
        let metric = obj.get("metric").and_then(Value::as_str).unwrap_or("");
        let m = obj.get("match").and_then(Value::as_str).unwrap_or("");
        let valid_evidence = matches!(
            (source, metric, m),
            ("Artificial Analysis", "intelligence", "exact")
                | (
                    "maintained_declared_rule",
                    "declared_capability",
                    "declared"
                )
        );
        let score_is_none = score.is_none() || score == Some(&Value::Null);
        let admission_only = (source, metric, m)
            == ("routing_admission", "text_capability", "confirmed")
            && matches!(
                ranking,
                "authorized_resource_cost_then_aa" | "paid_api_then_resource_cost_aa"
            )
            && score_is_none;
        let score_num = strict_nonneg_finite(score);
        let tier = obj.get("resourceTier").and_then(strict_int);
        let ceiling = obj.get("paidCeilingUsd");
        let ceiling_ok = match ceiling {
            None | Some(Value::Null) => true,
            Some(c) => strict_nonneg_finite(Some(c)).is_some(),
        };
        let Some(elig) = eligible else {
            return json!({});
        };
        let Some(t) = tier else {
            return json!({});
        };
        let score_val = if admission_only {
            Value::Null
        } else if valid_evidence {
            let Some(score_num) = score_num else {
                return json!({});
            };
            json!(score_num)
        } else {
            return json!({});
        };
        if elig < 1 || !(0..=5).contains(&t) || !ceiling_ok {
            return json!({});
        }
        return json!({
            "source": source,
            "metric": metric,
            "match": m,
            "ranking": ranking,
            "score": score_val,
            "eligibleRoutes": elig,
            "resourceTier": t,
            "qualityTier": short_text(obj.get("qualityTier"), 30),
            "paidCeilingUsd": ceiling.cloned().unwrap_or(Value::Null),
        });
    }

    let source = obj.get("source").and_then(Value::as_str).unwrap_or("");
    let metric = obj.get("metric").and_then(Value::as_str).unwrap_or("");
    let m = obj.get("match").and_then(Value::as_str).unwrap_or("");
    let Some(score_num) = strict_nonneg_finite(score) else {
        return json!({});
    };
    let Some(elig) = eligible else {
        return json!({});
    };
    if source != "Artificial Analysis"
        || metric != "intelligence"
        || m != "exact"
        || ranking != "cost_asc_aa_desc"
        || elig < 1
    {
        return json!({});
    }
    let fetched_at = match obj.get("fetchedAt") {
        Some(v) if strict_nonneg_finite(Some(v)).is_some() => v.clone(),
        _ => Value::Null,
    };
    json!({
        "source": "Artificial Analysis",
        "metric": "intelligence",
        "score": score_num,
        "match": "exact",
        "ranking": "cost_asc_aa_desc",
        "eligibleRoutes": elig,
        "fetchedAt": fetched_at,
        "aaSlug": short_text(obj.get("aaSlug"), 200),
    })
}

pub fn recent_files(values: Option<&Value>) -> Vec<String> {
    let Some(arr) = values.and_then(Value::as_array) else {
        return Vec::new();
    };
    extract_distinct_strings(arr, MAX_RECEIPT_RECENT_FILES, 512)
}

/// Build the complete bounded compaction receipt.
pub fn build_compaction_receipt(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let status_s = short_text(get("status"), 32);
    let trigger_s = short_text(get("trigger"), 32);
    let strategy_s = short_text(get("strategy"), 64);
    let impl_s = short_text(get("implementation"), 80);
    let cont_fmt = short_text(get("continuation_format"), 64);

    let mut continuation = Map::new();
    continuation.insert(
        "format".into(),
        Value::String(if cont_fmt.is_empty() {
            "none".into()
        } else {
            cont_fmt
        }),
    );
    let continuity_digest = get("continuity_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !continuity_digest.is_empty() {
        continuation.insert(
            "continuityDigest".into(),
            Value::String(continuity_digest.to_owned()),
        );
    }
    let cont_phase = get("continuation_phase")
        .and_then(Value::as_str)
        .unwrap_or("");
    if cont_phase == "pre_turn" || cont_phase == "mid_turn" {
        continuation.insert("phase".into(), Value::String(cont_phase.to_owned()));
        continuation.insert(
            "placement".into(),
            Value::String(
                if cont_phase == "pre_turn" {
                    "before_latest_human"
                } else {
                    "after_retained_execution"
                }
                .into(),
            ),
        );
    }

    let mut receipt = Map::new();
    receipt.insert(
        "schemaVersion".into(),
        Value::String(COMPACTION_RECEIPT_SCHEMA_VERSION.into()),
    );
    receipt.insert(
        "status".into(),
        Value::String(if status_s.is_empty() {
            "pending".into()
        } else {
            status_s
        }),
    );
    receipt.insert(
        "trigger".into(),
        Value::String(if trigger_s.is_empty() {
            "force".into()
        } else {
            trigger_s
        }),
    );
    receipt.insert(
        "strategy".into(),
        Value::String(if strategy_s.is_empty() {
            "pending".into()
        } else {
            strategy_s
        }),
    );
    receipt.insert(
        "implementation".into(),
        Value::String(if impl_s.is_empty() {
            "pending".into()
        } else {
            impl_s
        }),
    );
    receipt.insert("continuation".into(), Value::Object(continuation));

    let mode = get("mode").and_then(Value::as_str).unwrap_or("");
    if !mode.is_empty() {
        receipt.insert("mode".into(), Value::String(short_text(get("mode"), 64)));
    }
    let outcome_reason = get("outcome_reason").and_then(Value::as_str).unwrap_or("");
    if !outcome_reason.is_empty() {
        receipt.insert(
            "outcomeReason".into(),
            Value::String(short_text(get("outcome_reason"), 200)),
        );
    }

    let summary_generated = get("summary_generated").is_some_and(py_is_truthy);
    let summary_rejected = get("summary_rejected").is_some_and(py_is_truthy);
    let summary_text = match get("summary_text") {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => {
            if py_is_truthy(other) {
                other.to_string()
            } else {
                String::new()
            }
        }
    };
    let usage = get("usage_details").cloned().unwrap_or_else(|| {
        json!({
            "inputTokens": 0,
            "outputTokens": 0,
            "totalTokens": 0,
            "cacheReadTokens": 0,
            "cacheWriteTokens": 0,
        })
    });
    let cost = get("cost_details").cloned().unwrap_or_else(|| {
        json!({
            "costUsd": null,
            "knownCostUsd": null,
            "costBasis": "metered_api_equivalent",
            "calls": [],
            "known": false,
            "callCount": 1,
            "unknownCallCount": 1,
        })
    });

    let mut summary = Map::new();
    summary.insert("generated".into(), Value::Bool(summary_generated));
    summary.insert(
        "accepted".into(),
        Value::Bool(summary_generated && !summary_rejected),
    );
    summary.insert("chars".into(), Value::from(char_len(&summary_text)));
    summary.insert(
        "durationMs".into(),
        Value::from(duration_ms(get("summary_duration_ms"))),
    );
    summary.insert("usage".into(), usage);
    summary.insert(
        "projectedUsageTokens".into(),
        Value::from(coerce_count(get("projected_summary_usage_tokens"))),
    );
    if summary_rejected {
        let rej = short_text(get("summary_rejection_reason"), 160);
        summary.insert(
            "rejectionReason".into(),
            Value::String(if rej.is_empty() {
                "rejected".into()
            } else {
                rej
            }),
        );
    }
    summary.insert("complete".into(), Value::Bool(summary_generated));
    summary.insert("cost".into(), cost);

    if let Some(su) = get("summary_usage").and_then(Value::as_object) {
        let attempts = su
            .get("_summaryAttempts")
            .map(validate_summary_attempts)
            .unwrap_or_default();
        if !attempts.is_empty() {
            summary.insert("attempts".into(), Value::Array(attempts.clone()));
        }
        let failure = su.get("_summaryFailure").and_then(validate_summary_failure);
        if let Some(f) = failure {
            if !summary_generated
                && (!su.contains_key("_summaryAttempts") || !attempts.is_empty())
                && failure_matches_attempts(&f, &attempts)
            {
                summary.insert("failure".into(), f);
            }
        }
        // Python: `route = summary_usage.get('_summaryRoute') or {}` -> always
        // a dict, so the receipt always carries a `route` object (possibly
        // empty) whenever summary usage was reported. A present-but-invalid
        // route value degrades to the same empty object instead of dropping
        // the key, so consumers never branch on key presence.
        let route = su
            .get("_summaryRoute")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut r_out = Map::new();
        for k in ["modelId", "providerId", "policy", "reason", "costBasis"] {
            if let Some(v) = route.get(k) {
                if !v.is_null() {
                    r_out.insert(k.into(), Value::String(short_text(Some(v), 200)));
                }
            }
        }
        let sel = summary_selection_details(route.get("selectionBasis"));
        if sel.as_object().is_some_and(|m| !m.is_empty()) {
            r_out.insert("selectionBasis".into(), sel);
        }
        summary.insert("route".into(), Value::Object(r_out));
    }
    receipt.insert("summary".into(), Value::Object(summary));

    if let Some(cb) = get("context_budget").and_then(Value::as_object) {
        let mut budget = Map::new();
        let keys: &[(&str, Option<&str>)] = &[
            ("routeWindowTokens", Some("contextWindowTokens")),
            ("hardCeilingTokens", None),
            ("economicTargetTokens", None),
            ("renderedPromptTokens", Some("totalTokens")),
            ("messageTokens", None),
            ("toolSchemaTokens", None),
            ("windowSafetyTokens", None),
            ("outputCapTokens", None),
            ("resolvedOutputTokens", None),
            ("outputResolutionInputTokens", None),
        ];
        for &(k, alias) in keys {
            if cb.contains_key(k) {
                budget.insert(k.into(), Value::from(coerce_count(cb.get(k))));
            } else if let Some(a) = alias {
                if cb.contains_key(a) {
                    budget.insert(k.into(), Value::from(coerce_count(cb.get(a))));
                }
            }
        }
        if let Some(req) = cb.get("requestedOutputTokens") {
            budget.insert(
                "requestedOutputTokens".into(),
                if req.is_null() {
                    Value::Null
                } else {
                    Value::from(coerce_count(Some(req)))
                },
            );
        }
        for k in [
            "outputReservationPolicy",
            "outputResolutionSource",
            "outputResolutionInputSource",
        ] {
            if cb.contains_key(k) {
                budget.insert(k.into(), Value::String(short_text(cb.get(k), 80)));
            }
        }
        if let (Some(rw), Some(hc)) = (
            budget.get("routeWindowTokens").and_then(Value::as_i64),
            budget.get("hardCeilingTokens").and_then(Value::as_i64),
        ) {
            budget.insert("reserveTokens".into(), Value::from((rw - hc).max(0)));
        }
        budget.insert(
            "decisionKind".into(),
            Value::String(short_text(cb.get("decisionKind"), 40)),
        );
        budget.insert(
            "contextWindowSource".into(),
            Value::String(short_text(cb.get("contextWindowSource"), 80)),
        );
        receipt.insert("contextBudget".into(), Value::Object(budget));
    }

    receipt.insert(
        "retention".into(),
        json!({
            "summarizedMessages": coerce_count(get("summarized_messages")),
            "preservedTurns": coerce_count(get("preserved_turns")),
            "foldedToolRounds": coerce_count(get("folded_tool_rounds")),
            "objectiveAnchored": get("objective_anchored").is_some_and(py_is_truthy),
            "durableObjectiveApplied": get("durable_objective_applied").is_some_and(py_is_truthy),
            "retainedUserMessages": coerce_count(get("retained_user_messages")),
            "recentFiles": recent_files(get("recent_files")),
            "turnDiffIncluded": get("turn_diff_included").is_some_and(py_is_truthy),
        }),
    );

    if let Some(econ_val) = get("economics") {
        if econ_val.is_object() {
            let norm_cr = coerce_count(get("economics_normalized_cache_read"));
            let ed = economics_details(Some(econ_val), norm_cr);
            if ed.as_object().is_some_and(|m| !m.is_empty()) {
                receipt.insert("economics".into(), ed);
            }
        }
    }

    let retained_count = coerce_count(get("evidence_retained_count"));
    let lost_count = coerce_count(get("evidence_lost_count"));
    if retained_count > 0 || lost_count > 0 {
        receipt.insert(
            "evidence".into(),
            json!({
                "retainedCount": retained_count,
                "lostCount": lost_count,
            }),
        );
    }

    let reconcile_attempts = coerce_count(get("reconcile_attempts"));
    if reconcile_attempts > 0 {
        receipt.insert(
            "execution".into(),
            json!({ "reconcileAttempts": reconcile_attempts }),
        );
    }

    let stripped_images = coerce_count(get("stripped_images"));
    let truncated_chars = coerce_count(get("truncated_chars"));
    let dropped_messages = coerce_count(get("dropped_messages"));
    let wire_bytes_before = coerce_count(get("wire_bytes_before"));
    let wire_bytes_after = coerce_count(get("wire_bytes_after"));
    if stripped_images > 0
        || truncated_chars > 0
        || dropped_messages > 0
        || wire_bytes_before > 0
        || wire_bytes_after > 0
    {
        receipt.insert(
            "recovery".into(),
            json!({
                "strippedImages": stripped_images,
                "truncatedChars": truncated_chars,
                "droppedMessages": dropped_messages,
                "wireBytesBefore": wire_bytes_before,
                "wireBytesAfter": wire_bytes_after,
            }),
        );
    }

    Value::Object(receipt)
}
