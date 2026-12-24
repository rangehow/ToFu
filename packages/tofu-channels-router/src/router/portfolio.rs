//! Deterministic portfolio ranking, ledger, view, capacity evaluation, registry transitions,
//! and review shaping.
//!
//! Ported from `packages/tofu-channels-router/src/router/portfolio/{ranking,view,capacity,registry,review}.py`.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};

use serde_json::{json, Map, Value};

use crate::error::RpcError;
use crate::router::digest_messages::{copy_str, messages_for};
use crate::util::{
    canonical_json_sorted, fmt_commas, fmt_py_3g, fmt_py_g, format_template, local_mmdd_hhmm,
    parse_iso_to_ms, py_int_or_zero, sha256_hex, truncate_chars,
};

pub const RESOURCES: &[&str] = &["gpuHours", "modelCny", "wallHours"];
pub const VALUE_UNITS: &[&str] = &[
    "cny_per_day",
    "hours_per_week",
    "failures_per_week",
    "claims_settled",
];
pub const TERMINAL: &[&str] = &["delivered", "negative", "dropped"];
pub const FROZEN: &[&str] = &[
    "projectPath",
    "title",
    "problem",
    "kind",
    "source",
    "evidence",
    "value",
    "validation",
    "approval",
    "dependencies",
    "killCondition",
    "deadline",
    "instructionId",
];

fn as_f64(val: Option<&Value>) -> f64 {
    val.and_then(|v| v.as_f64().or_else(|| v.as_i64().map(|i| i as f64)))
        .unwrap_or(0.0)
}

fn cmp_f64(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}

fn tie_key(candidate: &Value) -> (f64, i64, String) {
    let deadline = match candidate.get("deadline") {
        Some(Value::Number(n)) => n
            .as_f64()
            .or_else(|| n.as_i64().map(|i| i as f64))
            .unwrap_or(f64::INFINITY),
        _ => f64::INFINITY,
    };
    let created = py_int_or_zero(candidate.get("createdAt"));
    let oid = candidate
        .get("opportunityId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (deadline, created, oid)
}

fn cmp_tie(a: &Value, b: &Value) -> Ordering {
    let (da, ca, ida) = tie_key(a);
    let (db, cb, idb) = tie_key(b);
    cmp_f64(da, db)
        .then_with(|| ca.cmp(&cb))
        .then_with(|| ida.cmp(&idb))
}

pub fn rank(candidates: &[Value]) -> Vec<Value> {
    let proposed: Vec<&Value> = candidates
        .iter()
        .filter(|c| c.get("state").and_then(Value::as_str) == Some("proposed"))
        .collect();
    if proposed.is_empty() {
        return Vec::new();
    }

    let mut value_totals: HashMap<&str, f64> = VALUE_UNITS.iter().map(|&u| (u, 0.0)).collect();
    let mut cost_totals: HashMap<&str, f64> = RESOURCES.iter().map(|&r| (r, 0.0)).collect();

    for c in &proposed {
        let unit = c
            .pointer("/value/unit")
            .and_then(Value::as_str)
            .unwrap_or("");
        let ev = as_f64(c.pointer("/value/amount")) * as_f64(c.pointer("/value/probability"));
        if let Some(slot) = value_totals.get_mut(unit) {
            *slot += ev;
        }
        for &r in RESOURCES {
            let cost = as_f64(c.pointer(&format!("/validation/cost/{r}")));
            if let Some(slot) = cost_totals.get_mut(r) {
                *slot += cost;
            }
        }
    }

    let mut free: Vec<(&Value, f64)> = Vec::new();
    let mut priced: Vec<(&Value, f64, f64)> = Vec::new();

    for &c in &proposed {
        let unit = c
            .pointer("/value/unit")
            .and_then(Value::as_str)
            .unwrap_or("");
        let vtotal = value_totals.get(unit).copied().unwrap_or(0.0);
        let share = if vtotal > 0.0 {
            as_f64(c.pointer("/value/amount")) * as_f64(c.pointer("/value/probability")) / vtotal
        } else {
            0.0
        };
        let mut demand = 0.0f64;
        for &r in RESOURCES {
            let ctotal = cost_totals.get(r).copied().unwrap_or(0.0);
            let rshare = if ctotal > 0.0 {
                as_f64(c.pointer(&format!("/validation/cost/{r}"))) / ctotal
            } else {
                0.0
            };
            if rshare > demand {
                demand = rshare;
            }
        }
        if demand == 0.0 {
            free.push((c, share));
        } else {
            priced.push((c, share, demand));
        }
    }

    free.sort_by(|a, b| cmp_f64(-a.1, -b.1).then_with(|| cmp_tie(a.0, b.0)));
    priced.sort_by(|a, b| {
        cmp_f64(-a.1 / a.2, -b.1 / b.2)
            .then_with(|| cmp_f64(-a.1, -b.1))
            .then_with(|| cmp_tie(a.0, b.0))
    });

    let mut result = Vec::with_capacity(proposed.len());
    for (c, share) in free {
        result.push(json!({
            "opportunity": c,
            "score": Value::Null,
            "valueShare": share,
            "dominantResourceShare": 0.0,
        }));
    }
    for (c, share, demand) in priced {
        result.push(json!({
            "opportunity": c,
            "score": share / demand,
            "valueShare": share,
            "dominantResourceShare": demand,
        }));
    }
    result
}

pub fn work_identity(opportunity: &Value) -> (String, String) {
    let path = opportunity
        .get("projectPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let problem = opportunity
        .get("problem")
        .and_then(Value::as_str)
        .unwrap_or("");
    let collapsed = problem
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    (path, collapsed)
}

pub fn start_blockers(
    candidate: &Value,
    instruction: Option<&Value>,
    router_conversation_id: &str,
    dependency_states: &Map<String, Value>,
    active: &[Value],
    ahead: &[Value],
) -> Vec<String> {
    let mut blockers = Vec::new();
    let required = candidate
        .pointer("/approval/required")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let granted_turn = candidate
        .pointer("/approval/grantedTurnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    if required && granted_turn.is_none() {
        blockers.push("owner_approval".to_string());
    }

    if granted_turn.is_none() {
        let instr_id = candidate.get("instructionId").and_then(Value::as_str);
        if instr_id.is_none() {
            blockers.push("no_authority".to_string());
        } else if let Some(instr) = instruction.filter(|v| !v.is_null()) {
            let state = instr.get("state").and_then(Value::as_str).unwrap_or("");
            if state != "active" {
                blockers.push(if state == "paused" {
                    "authority_paused".to_string()
                } else {
                    "authority_cancelled".to_string()
                });
            } else if instr.get("routerConversationId").and_then(Value::as_str)
                != Some(router_conversation_id)
            {
                blockers.push("authority_replaced_router".to_string());
            } else {
                let instr_proj = instr.get("projectPath").and_then(Value::as_str);
                let cand_proj = candidate.get("projectPath").and_then(Value::as_str);
                if instr_proj.is_some() && instr_proj != cand_proj {
                    blockers.push("authority_other_project".to_string());
                }
            }
        } else {
            blockers.push("unknown_authority".to_string());
        }
    }

    if let Some(deps) = candidate.get("dependencies").and_then(Value::as_array) {
        for dep in deps {
            let dep_id = dep.as_str().unwrap_or("");
            let state = dependency_states.get(dep_id).and_then(Value::as_str);
            if state != Some("delivered") {
                blockers.push(format!("dependency:{dep_id}"));
            }
        }
    }

    let identity = work_identity(candidate);
    let cand_id = candidate
        .get("opportunityId")
        .and_then(Value::as_str)
        .unwrap_or("");
    for other in active.iter().chain(ahead.iter()) {
        let other_id = other
            .get("opportunityId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if other_id != cand_id && work_identity(other) == identity {
            blockers.push(format!("duplicate:{other_id}"));
            break;
        }
    }

    blockers
}

pub fn ledger(opportunities: &[Value]) -> Vec<Value> {
    let mut rows = Vec::new();
    for &unit in VALUE_UNITS {
        let started: Vec<&Value> = opportunities
            .iter()
            .filter(|v| {
                v.get("initiative").is_some_and(|i| !i.is_null())
                    && v.pointer("/initiative/promise/unit")
                        .and_then(Value::as_str)
                        == Some(unit)
            })
            .collect();
        if started.is_empty() {
            continue;
        }
        let delivered: Vec<&Value> = started
            .iter()
            .copied()
            .filter(|v| v.get("state").and_then(Value::as_str) == Some("delivered"))
            .collect();
        let negative_count = started
            .iter()
            .filter(|v| v.get("state").and_then(Value::as_str) == Some("negative"))
            .count();
        let running_count = started
            .iter()
            .filter(|v| v.get("state").and_then(Value::as_str) == Some("started"))
            .count();
        let promised: f64 = started
            .iter()
            .map(|v| {
                as_f64(v.pointer("/initiative/promise/amount"))
                    * as_f64(v.pointer("/initiative/promise/probability"))
            })
            .sum();
        let measured: f64 = delivered
            .iter()
            .map(|v| as_f64(v.pointer("/outcome/amount")))
            .sum();
        rows.push(json!({
            "unit": unit,
            "initiatives": started.len(),
            "running": running_count,
            "delivered": delivered.len(),
            "negative": negative_count,
            "promised": promised,
            "measured": measured,
        }));
    }
    rows
}

pub fn counts(opportunities: &[Value]) -> Value {
    let mut map = Map::new();
    for state in ["proposed", "started", "delivered", "negative", "dropped"] {
        let n = opportunities
            .iter()
            .filter(|v| v.get("state").and_then(Value::as_str) == Some(state))
            .count();
        map.insert(state.to_string(), json!(n));
    }
    let awaiting = opportunities
        .iter()
        .filter(|v| {
            v.get("state").and_then(Value::as_str) == Some("proposed")
                && v.pointer("/approval/required")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                && v.pointer("/approval/grantedTurnId")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
        })
        .count();
    map.insert("awaitingOwner".to_string(), json!(awaiting));
    Value::Object(map)
}

pub fn why_line(opportunity: &Value, copy: &Map<String, Value>) -> String {
    let admission = opportunity.pointer("/initiative/admission");
    let authority = admission.and_then(|a| a.get("authority"));
    let score = match admission.and_then(|a| a.get("score")) {
        Some(Value::Number(n)) => {
            let v = n
                .as_f64()
                .or_else(|| n.as_i64().map(|i| i as f64))
                .unwrap_or(0.0);
            format!("{} {}", copy_str(copy, "portfolio_score"), fmt_py_3g(v))
        }
        _ => copy_str(copy, "portfolio_unmeasured").to_string(),
    };
    let rank_n = py_int_or_zero(admission.and_then(|a| a.get("rank")));
    let ranked_n = py_int_or_zero(admission.and_then(|a| a.get("ranked")));
    let basis = format!(
        "{} {rank_n}/{ranked_n} ({score})",
        copy_str(copy, "portfolio_rank")
    );
    let auth_kind = authority
        .and_then(|a| a.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let auth_label = if auth_kind == "instruction" {
        copy_str(copy, "portfolio_instruction")
    } else {
        copy_str(copy, "portfolio_owner_approval")
    };
    let auth_id = authority
        .and_then(|a| a.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let resources = admission.and_then(|a| a.get("resources"));
    let model = resources
        .and_then(|r| r.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut measured = format!("{}: {model}", copy_str(copy, "portfolio_route"));
    if let Some(gpu_q) = resources
        .and_then(|r| r.get("gpuQueue"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        measured.push_str(&format!(", {}: {gpu_q}", copy_str(copy, "portfolio_gpu")));
    }
    format!(
        "{basis}; {}: {auth_label} {auth_id}; {measured}",
        copy_str(copy, "portfolio_authorized")
    )
}

pub fn cost_line(usage: Option<&Value>, opportunity: &Value, copy: &Map<String, Value>) -> String {
    let model_cny = fmt_py_g(as_f64(opportunity.pointer("/validation/cost/modelCny")));
    let gpu_hours = fmt_py_g(as_f64(opportunity.pointer("/validation/cost/gpuHours")));
    let wall_hours = fmt_py_g(as_f64(opportunity.pointer("/validation/cost/wallHours")));
    let estimated = format!(
        "{}: ¥{model_cny} {}, {gpu_hours} GPU h, {wall_hours} h",
        copy_str(copy, "portfolio_estimate"),
        copy_str(copy, "portfolio_model_cost")
    );
    let Some(u) = usage.filter(|v| v.is_object()) else {
        let disp = opportunity
            .pointer("/initiative/disposition")
            .and_then(Value::as_str)
            .unwrap_or("");
        let label = if disp == "queued" {
            copy_str(copy, "portfolio_queued")
        } else {
            copy_str(copy, "portfolio_usage_missing")
        };
        return format!("{label} ({estimated})");
    };
    let tokens = py_int_or_zero(u.get("tokens"));
    let reqs = py_int_or_zero(u.get("modelRequests"));
    let mut spent = format!(
        "{} tokens / {reqs} {}",
        fmt_commas(tokens),
        copy_str(copy, "portfolio_requests")
    );
    if !u
        .get("usageComplete")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        spent.push_str(&format!(" ({})", copy_str(copy, "portfolio_incomplete")));
    }
    format!("{spent} ({estimated})")
}

fn is_ascii_python_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn deferral_detail(deferral: &Value, opportunity: &Value, copy: &Map<String, Value>) -> String {
    let reason = deferral.get("reason").and_then(Value::as_str).unwrap_or("");
    let Some(detail) = deferral.get("detail").and_then(Value::as_str) else {
        return String::new();
    };
    let Some(observed) = deferral.get("observed").and_then(Value::as_object) else {
        return detail.to_string();
    };
    if detail.chars().count() >= 2000 {
        return detail.to_string();
    }

    if reason == "model_route_unavailable" {
        if let Some(model) = observed.get("model").and_then(Value::as_str) {
            if observed
                .get("holds")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
            {
                let expected = format!(
                    "No admissible route serves {model} (missing route, billing stop or exclusion)."
                );
                if detail == expected {
                    return format_template(
                        copy_str(copy, "portfolio_detail_model"),
                        &[("model", model)],
                    );
                }
            }
        }
    }

    if reason == "provider_rate_limited" {
        if let (Some(model), Some(holds)) = (
            observed.get("model").and_then(Value::as_str),
            observed.get("holds").and_then(Value::as_array),
        ) {
            if !holds.is_empty()
                && holds.iter().all(|h| {
                    h.is_object()
                        && h.get("reason").is_some_and(Value::is_string)
                        && h.get("providerNamed").is_some_and(Value::is_boolean)
                })
            {
                let mut causes_set: BTreeSet<&str> = BTreeSet::new();
                let mut all_named = true;
                for h in holds {
                    causes_set.insert(h.get("reason").and_then(Value::as_str).unwrap_or(""));
                    if !h
                        .get("providerNamed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        all_named = false;
                    }
                }
                let causes: Vec<&str> = causes_set.into_iter().collect();
                let suffix = if all_named {
                    " The provider named its reset."
                } else {
                    " No provider reset was named; the next review checks again."
                };
                let expected = format!(
                    "Every route of {model} is held by its provider ({}).{suffix}",
                    causes.join(", ")
                );
                if detail == expected {
                    let translated = causes
                        .iter()
                        .map(|c| {
                            let k = format!("portfolio_cause_{c}");
                            copy.get(&k).and_then(Value::as_str).unwrap_or(*c)
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let ending = copy_str(
                        copy,
                        if all_named {
                            "portfolio_detail_named"
                        } else {
                            "portfolio_detail_unnamed"
                        },
                    );
                    let head = format_template(
                        copy_str(copy, "portfolio_detail_provider"),
                        &[("model", model), ("causes", &translated)],
                    );
                    return format!("{head} {ending}");
                }
            }
        }
    }

    if matches!(reason, "gpu_queue_full" | "gpu_queue_unreadable") {
        if let Some(queue) = opportunity
            .pointer("/validation/gpuQueue")
            .and_then(Value::as_object)
        {
            if let Some(name) = queue.get("queue").and_then(Value::as_str) {
                if observed.get("queue").and_then(Value::as_str) == Some(name) {
                    if reason == "gpu_queue_full" {
                        let count = queue.get("gpuCount").and_then(Value::as_i64);
                        let obs_count = observed.get("gpuCount").and_then(Value::as_i64);
                        let gpu_type = queue
                            .get("gpuType")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("GPU");
                        if let Some(c) = count {
                            let expected =
                                format!("{name} has fewer than {c} available {gpu_type}(s) now.");
                            if obs_count == Some(c) && detail == expected {
                                let c_str = c.to_string();
                                return format_template(
                                    copy_str(copy, "portfolio_detail_gpu_full"),
                                    &[("queue", name), ("count", &c_str), ("gpu_type", gpu_type)],
                                );
                            }
                        }
                    } else if let Some(connection) = queue.get("connection").and_then(Value::as_str)
                    {
                        let prefix = format!("{name} via {connection}: ");
                        if let Some(err) = detail.strip_prefix(&prefix) {
                            if let Some((err_type, _)) = err.split_once(": ") {
                                if is_ascii_python_identifier(err_type) {
                                    return format_template(
                                        copy_str(copy, "portfolio_detail_gpu_unreadable"),
                                        &[
                                            ("queue", name),
                                            ("connection", connection),
                                            ("error", err),
                                        ],
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if reason == "start_failed" {
        if let Some(disp) = observed.get("disposition").and_then(Value::as_str) {
            if matches!(disp, "busy" | "target_missing" | "start_failed") {
                let expected = format!(
                    "The Project Router did not accept the forwarded request ({disp}); retry with the same arguments"
                );
                if detail == expected {
                    let k = format!("portfolio_disposition_{disp}");
                    let label = copy_str(copy, &k);
                    return format_template(
                        copy_str(copy, "portfolio_detail_start_failed"),
                        &[("disposition", label)],
                    );
                }
            }
        }
    }

    detail.to_string()
}

fn render_portfolio_digest(payload: &Value) -> Value {
    let view = payload.get("view").unwrap_or(&Value::Null);
    let usages = payload.get("usages").and_then(Value::as_object);
    let lang = payload.get("language").and_then(Value::as_str);
    let copy = payload
        .get("copy")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| messages_for(lang).clone());

    let cutoff = payload
        .get("since")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(parse_iso_to_ms)
        .unwrap_or(0);

    let open = view
        .get("open")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let closed_all = view
        .get("closed")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let running_all = view
        .get("running")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut lines: Vec<String> = Vec::new();

    let awaiting: Vec<&Value> = open
        .iter()
        .filter(|row| {
            row.get("startBlockers")
                .and_then(Value::as_array)
                .is_some_and(|b| b.iter().any(|x| x.as_str() == Some("owner_approval")))
        })
        .collect();
    if !awaiting.is_empty() {
        lines.push(format!(
            "{}: {}",
            copy_str(&copy, "portfolio_approval"),
            awaiting.len()
        ));
        for row in &awaiting {
            let opp = row.get("opportunity").unwrap_or(&Value::Null);
            let title = opp.get("title").and_then(Value::as_str).unwrap_or("");
            let ev = fmt_py_g(
                as_f64(opp.pointer("/value/amount")) * as_f64(opp.pointer("/value/probability")),
            );
            let unit = opp
                .pointer("/value/unit")
                .and_then(Value::as_str)
                .unwrap_or("");
            let model_cny = fmt_py_g(as_f64(opp.pointer("/validation/cost/modelCny")));
            let gpu_h = fmt_py_g(as_f64(opp.pointer("/validation/cost/gpuHours")));
            let wall_h = fmt_py_g(as_f64(opp.pointer("/validation/cost/wallHours")));
            let approval_reason = opp
                .pointer("/approval/reason")
                .and_then(Value::as_str)
                .unwrap_or("");
            lines.push(format!(
                "- {title} — {} {ev} {unit}; {}: {model_cny} CNY {}, {gpu_h} GPU h, {wall_h} h",
                copy_str(&copy, "portfolio_expected"),
                copy_str(&copy, "portfolio_validation"),
                copy_str(&copy, "portfolio_model_cost")
            ));
            lines.push(format!(
                "  {}: {approval_reason}",
                copy_str(&copy, "portfolio_why_owner")
            ));
        }
    }

    let closed: Vec<&Value> = closed_all
        .iter()
        .filter(|v| {
            v.get("outcome").is_some_and(|o| !o.is_null())
                && py_int_or_zero(v.pointer("/outcome/closedAt")) >= cutoff
        })
        .collect();
    let delivered: Vec<&Value> = closed
        .iter()
        .copied()
        .filter(|v| v.get("state").and_then(Value::as_str) == Some("delivered"))
        .collect();
    let negative: Vec<&Value> = closed
        .iter()
        .copied()
        .filter(|v| v.get("state").and_then(Value::as_str) == Some("negative"))
        .collect();
    let started: Vec<&Value> = running_all
        .iter()
        .filter(|v| py_int_or_zero(v.pointer("/initiative/startedAt")) >= cutoff)
        .collect();

    if !started.is_empty() {
        lines.push(format!("{}:", copy_str(&copy, "portfolio_started")));
        for v in &started {
            let title = v.get("title").and_then(Value::as_str).unwrap_or("");
            let path = v.get("projectPath").and_then(Value::as_str).unwrap_or("");
            let oid = v.get("opportunityId").and_then(Value::as_str).unwrap_or("");
            let amount = fmt_py_g(as_f64(v.pointer("/initiative/promise/amount")));
            let unit = v
                .pointer("/initiative/promise/unit")
                .and_then(Value::as_str)
                .unwrap_or("");
            let prob = fmt_py_g(as_f64(v.pointer("/initiative/promise/probability")));
            let due = local_mmdd_hhmm(py_int_or_zero(v.pointer("/initiative/promise/dueAt")));
            let usage = usages.and_then(|m| m.get(oid));
            lines.push(format!("- {title} ({path})"));
            lines.push(format!(
                "  {}: {amount} {unit} (p={prob}), {} {due}",
                copy_str(&copy, "portfolio_promise"),
                copy_str(&copy, "portfolio_measured_by")
            ));
            lines.push(format!(
                "  {}: {}",
                copy_str(&copy, "portfolio_why"),
                why_line(v, &copy)
            ));
            lines.push(format!(
                "  {}: {}",
                copy_str(&copy, "portfolio_cost_so_far"),
                cost_line(usage, v, &copy)
            ));
        }
    }

    if !delivered.is_empty() || !negative.is_empty() {
        lines.push(format!("{}:", copy_str(&copy, "portfolio_value")));
        for v in &delivered {
            let title = v.get("title").and_then(Value::as_str).unwrap_or("");
            let measured = fmt_py_g(as_f64(v.pointer("/outcome/amount")));
            let unit = v
                .pointer("/initiative/promise/unit")
                .and_then(Value::as_str)
                .unwrap_or("");
            let promised = fmt_py_g(as_f64(v.pointer("/initiative/promise/amount")));
            lines.push(format!(
                "- {title}: {} {measured} {unit} ({} {promised})",
                copy_str(&copy, "portfolio_measured"),
                copy_str(&copy, "portfolio_promised")
            ));
        }
        for v in &negative {
            let title = v.get("title").and_then(Value::as_str).unwrap_or("");
            let reason = v
                .pointer("/outcome/reason")
                .and_then(Value::as_str)
                .unwrap_or("");
            lines.push(format!(
                "- {}: {title} — {reason}",
                copy_str(&copy, "portfolio_negative")
            ));
        }
    }

    let deferred: Vec<&Value> = open
        .iter()
        .filter(|row| {
            row.get("deferral").is_some_and(|d| !d.is_null())
                && py_int_or_zero(row.pointer("/deferral/observedAt")) >= cutoff
        })
        .collect();
    if !deferred.is_empty() {
        lines.push(format!("{}:", copy_str(&copy, "portfolio_deferred")));
        for row in &deferred {
            let def = row.get("deferral").unwrap_or(&Value::Null);
            let opp = row.get("opportunity").unwrap_or(&Value::Null);
            let retry_at = py_int_or_zero(def.get("retryAt"));
            let retry = if retry_at != 0 {
                format!(
                    "; {}: {}",
                    copy_str(&copy, "portfolio_retry"),
                    local_mmdd_hhmm(retry_at)
                )
            } else {
                String::new()
            };
            let raw_reason = def.get("reason").and_then(Value::as_str).unwrap_or("");
            let reason_key = format!("portfolio_reason_{raw_reason}");
            let reason = copy
                .get(&reason_key)
                .and_then(Value::as_str)
                .unwrap_or(raw_reason);
            let detail = deferral_detail(def, opp, &copy);
            let title = opp.get("title").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("- {title}: {reason} — {detail}{retry}"));
        }
    }

    if lines.is_empty() {
        return json!({ "section": Value::Null, "counts": {} });
    }

    json!({
        "section": lines.join("\n"),
        "counts": {
            "awaiting_owner": awaiting.len(),
            "started": started.len(),
            "delivered": delivered.len(),
            "negative": negative.len(),
            "running": running_all.len(),
            "deferred": deferred.len(),
        }
    })
}

fn make_deferral(
    reason: &str,
    detail: &str,
    observed_at: i64,
    retry_at: Option<i64>,
    observed: Value,
) -> Value {
    json!({
        "reason": reason,
        "detail": truncate_chars(detail, 2000),
        "observedAt": observed_at,
        "retryAt": retry_at,
        "observed": observed,
    })
}

fn provider_deferral(route: &Value, now: i64) -> Option<Value> {
    if route
        .get("admissible")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let model = route.get("model").and_then(Value::as_str).unwrap_or("");
    let raw_holds = route
        .get("holds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let holds: Vec<Value> = raw_holds
        .iter()
        .map(|h| {
            let until_ms = (as_f64(h.get("until")) * 1000.0) as i64;
            json!({
                "key": h.get("key").cloned().unwrap_or(Value::Null),
                "model": h.get("model").cloned().unwrap_or(Value::Null),
                "reason": h.get("reason").cloned().unwrap_or(Value::Null),
                "untilMs": until_ms,
                "providerNamed": h.get("providerNamed").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect();
    if holds.is_empty() {
        return Some(make_deferral(
            "model_route_unavailable",
            &format!(
                "No admissible route serves {model} (missing route, billing stop or exclusion)."
            ),
            now,
            None,
            json!({ "model": model, "holds": [] }),
        ));
    }
    let named = holds.iter().all(|h| {
        h.get("providerNamed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    let retry_at = if named {
        holds
            .iter()
            .filter_map(|h| h.get("untilMs").and_then(Value::as_i64))
            .min()
    } else {
        None
    };
    let causes: Vec<&str> = holds
        .iter()
        .filter_map(|h| h.get("reason").and_then(Value::as_str))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let suffix = if named {
        " The provider named its reset."
    } else {
        " No provider reset was named; the next review checks again."
    };
    Some(make_deferral(
        "provider_rate_limited",
        &format!(
            "Every route of {model} is held by its provider ({}).{suffix}",
            causes.join(", ")
        ),
        now,
        retry_at,
        json!({ "model": model, "holds": holds }),
    ))
}

fn gpu_deferral(
    opportunity: &Value,
    rows: Option<&[Value]>,
    error: Option<&str>,
    now: i64,
) -> Option<Value> {
    let gpu_hours = as_f64(opportunity.pointer("/validation/cost/gpuHours"));
    if gpu_hours <= 0.0 {
        return None;
    }
    let queue = opportunity.pointer("/validation/gpuQueue")?;
    if queue.is_null() {
        return None;
    }
    let qname = queue.get("queue").and_then(Value::as_str).unwrap_or("");
    let conn = queue
        .get("connection")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(err) = error {
        return Some(make_deferral(
            "gpu_queue_unreadable",
            &format!("{qname} via {conn}: {err}"),
            now,
            None,
            json!({ "queue": qname }),
        ));
    }
    let rows = rows.unwrap_or(&[]);
    let gpu_type = queue.get("gpuType").and_then(Value::as_str);
    let gpu_count = as_f64(queue.get("gpuCount"));
    let gpus: Vec<&Value> = rows
        .iter()
        .filter(|r| {
            r.get("kind").and_then(Value::as_str) == Some("gpu")
                && (gpu_type.is_none() || r.get("name").and_then(Value::as_str) == gpu_type)
        })
        .collect();
    let observed_rows: Vec<Value> = gpus
        .iter()
        .map(|r| {
            json!({
                "name": r.get("name").cloned().unwrap_or(Value::Null),
                "total": r.get("total").cloned().unwrap_or(Value::Null),
                "allocated": r.get("allocated").cloned().unwrap_or(Value::Null),
                "available": r.get("available").cloned().unwrap_or(Value::Null),
                "pending": r.get("pending").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let observed = json!({
        "queue": qname,
        "gpuCount": queue.get("gpuCount").cloned().unwrap_or(Value::Null),
        "rows": observed_rows,
    });
    let sufficient = gpus.iter().any(|r| {
        r.get("available")
            .and_then(|v| {
                if v.is_boolean() {
                    None
                } else {
                    v.as_f64().or_else(|| v.as_i64().map(|i| i as f64))
                }
            })
            .is_some_and(|avail| avail >= gpu_count)
    });
    if sufficient {
        return None;
    }
    let display_type = gpu_type.filter(|s| !s.is_empty()).unwrap_or("GPU");
    let count_str = queue
        .get("gpuCount")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "0".to_string());
    Some(make_deferral(
        "gpu_queue_full",
        &format!("{qname} has fewer than {count_str} available {display_type}(s) now."),
        now,
        None,
        observed,
    ))
}

pub fn kill_triggered(condition: &Value, metric_value: Option<&Value>) -> Result<bool, RpcError> {
    let Some(val) = metric_value.filter(|v| !v.is_null()) else {
        return Ok(false);
    };
    let metric = val
        .as_f64()
        .or_else(|| val.as_i64().map(|i| i as f64))
        .ok_or_else(|| RpcError::value("metric_value must be numeric"))?;
    let threshold = as_f64(condition.get("threshold"));
    let comp = condition
        .get("comparator")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value("killCondition comparator required"))?;
    match comp {
        "<" => Ok(metric < threshold),
        "<=" => Ok(metric <= threshold),
        ">" => Ok(metric > threshold),
        ">=" => Ok(metric >= threshold),
        "==" => Ok(metric == threshold),
        other => Err(RpcError::value(format!("Unknown comparator {other}"))),
    }
}

fn build_opportunity(payload: &Value) -> Result<Value, RpcError> {
    let arguments = payload
        .get("arguments")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("arguments required"))?;
    let project_path = payload
        .get("project_path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value("project_path required"))?;

    let deadline: Option<i64> = match arguments.get("deadline") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => {
            let ms = parse_iso_to_ms(s)
                .ok_or_else(|| RpcError::value("deadline must be an ISO date-time"))?;
            Some(ms)
        }
        _ => return Err(RpcError::value("deadline must be an ISO date-time")),
    };

    let validation = arguments
        .get("validation")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("validation required"))?;
    let gpu_hours = as_f64(validation.get("gpu_hours"));
    let gpu_queue = validation.get("gpu_queue").filter(|v| !v.is_null());
    if gpu_hours > 0.0 && gpu_queue.is_none() {
        return Err(RpcError::value(
            "A validation that needs GPU hours names its gpu_queue (connection, queue, gpu_count): its start waits for that queue\u{2019}s measured capacity",
        ));
    }
    let gpu_queue_norm = match gpu_queue.and_then(Value::as_object) {
        None => Value::Null,
        Some(q) => json!({
            "connection": q.get("connection").cloned().unwrap_or(Value::Null),
            "queue": q.get("queue").cloned().unwrap_or(Value::Null),
            "gpuType": q.get("gpu_type").cloned().unwrap_or(Value::Null),
            "gpuCount": q.get("gpu_count").cloned().unwrap_or(Value::Null),
        }),
    };

    let kill = arguments
        .get("kill_condition")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("kill_condition required"))?;

    Ok(json!({
        "projectPath": project_path,
        "title": arguments.get("title").cloned().unwrap_or(Value::Null),
        "problem": arguments.get("problem").cloned().unwrap_or(Value::Null),
        "kind": arguments.get("kind").cloned().unwrap_or_else(|| json!("project")),
        "source": arguments.get("source").cloned().unwrap_or(Value::Null),
        "evidence": arguments.get("evidence").cloned().unwrap_or_else(|| json!([])),
        "value": arguments.get("value").cloned().unwrap_or_else(|| json!({})),
        "validation": {
            "step": validation.get("step").cloned().unwrap_or(Value::Null),
            "cost": {
                "gpuHours": validation.get("gpu_hours").cloned().unwrap_or(json!(0)),
                "modelCny": validation.get("model_cny").cloned().unwrap_or(json!(0)),
                "wallHours": validation.get("wall_hours").cloned().unwrap_or(json!(0)),
            },
            "gpuQueue": gpu_queue_norm,
        },
        "approval": {
            "required": arguments.get("approval_required").and_then(Value::as_bool).unwrap_or(false),
            "reason": arguments.get("approval_reason").cloned().unwrap_or(Value::Null),
            "grantedTurnId": Value::Null,
            "grantedAt": Value::Null,
        },
        "dependencies": arguments.get("dependencies").filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([])),
        "killCondition": {
            "metric": kill.get("metric").cloned().unwrap_or(Value::Null),
            "comparator": kill.get("comparator").cloned().unwrap_or(Value::Null),
            "threshold": kill.get("threshold").cloned().unwrap_or(Value::Null),
            "withinHours": kill.get("within_hours").cloned().unwrap_or(Value::Null),
        },
        "deadline": deadline,
        "instructionId": arguments.get("instruction_id").cloned().unwrap_or(Value::Null),
    }))
}

fn apply_transition(payload: &Value) -> Result<Value, RpcError> {
    let op = payload
        .get("transition")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value("transition required"))?;
    let current = payload
        .get("current")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("current record required"))?;
    let now = py_int_or_zero(payload.get("now_ms"));
    let state = current.get("state").and_then(Value::as_str).unwrap_or("");
    let oid = current
        .get("opportunityId")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut next = current.clone();
    match op {
        "approve" => {
            if state != "proposed" {
                return Err(RpcError::value(
                    "Only a proposed opportunity can be approved",
                ));
            }
            let turn_id = payload
                .get("turn_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::value("The approving message has no Turn ID"))?;
            let mut approval = current
                .get("approval")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            approval.insert("grantedTurnId".to_string(), json!(turn_id));
            approval.insert("grantedAt".to_string(), json!(now));
            next.insert("approval".to_string(), Value::Object(approval));
        }
        "begin" => {
            let started_by = payload
                .get("started_by")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !matches!(started_by, "review" | "router") {
                return Err(RpcError::value("started_by must be review or router"));
            }
            if state != "proposed" {
                return Err(RpcError::value(format!(
                    "Opportunity {oid} is {state}; closed or started work is never restarted"
                )));
            }
            let val_obj = current
                .get("value")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("value missing"))?;
            let kill_obj = current
                .get("killCondition")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("killCondition missing"))?;
            let within_h = as_f64(kill_obj.get("withinHours"));
            let due_at = now + (within_h * 3_600_000.0) as i64;
            let start_attempt = py_int_or_zero(current.get("startAttempt"));
            let trigger = format!("portfolio:{oid}:{start_attempt}");
            let initiative = json!({
                "startedAt": now,
                "startedBy": started_by,
                "reviewId": payload.get("review_id").cloned().unwrap_or(Value::Null),
                "promise": {
                    "amount": val_obj.get("amount").cloned().unwrap_or(Value::Null),
                    "unit": val_obj.get("unit").cloned().unwrap_or(Value::Null),
                    "probability": val_obj.get("probability").cloned().unwrap_or(Value::Null),
                    "metric": kill_obj.get("metric").cloned().unwrap_or(Value::Null),
                    "dueAt": due_at,
                },
                "trigger": trigger,
                "admission": payload.get("admission").cloned().unwrap_or(Value::Null),
                "commandId": Value::Null,
                "disposition": Value::Null,
                "dispatchedAt": Value::Null,
                "request": Value::Null,
            });
            next.insert("state".to_string(), json!("started"));
            next.insert("initiative".to_string(), initiative);
            next.insert("deferral".to_string(), Value::Null);
        }
        "dispatched" => {
            let disposition = payload
                .get("disposition")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !matches!(disposition, "started" | "steered" | "queued") {
                return Err(RpcError::value("Invalid dispatch disposition"));
            }
            let Some(mut init) = current
                .get("initiative")
                .and_then(Value::as_object)
                .cloned()
            else {
                return Err(RpcError::value(
                    "Only a started initiative records its dispatch",
                ));
            };
            if state != "started" {
                return Err(RpcError::value(
                    "Only a started initiative records its dispatch",
                ));
            }
            init.insert(
                "commandId".to_string(),
                payload.get("command_id").cloned().unwrap_or(Value::Null),
            );
            init.insert("disposition".to_string(), json!(disposition));
            init.insert("dispatchedAt".to_string(), json!(now));
            init.insert(
                "request".to_string(),
                payload.get("request").cloned().unwrap_or(Value::Null),
            );
            next.insert("initiative".to_string(), Value::Object(init));
        }
        "release" => {
            let disp_is_none = current
                .get("initiative")
                .and_then(Value::as_object)
                .and_then(|i| i.get("disposition"))
                .is_none_or(Value::is_null);
            if state != "started" || !disp_is_none {
                return Err(RpcError::value(
                    "Only an unaccepted start returns to proposed",
                ));
            }
            let start_attempt = py_int_or_zero(current.get("startAttempt"));
            next.insert("state".to_string(), json!("proposed"));
            next.insert("initiative".to_string(), Value::Null);
            next.insert(
                "deferral".to_string(),
                payload.get("deferral").cloned().unwrap_or(Value::Null),
            );
            next.insert("startAttempt".to_string(), json!(start_attempt + 1));
        }
        "defer" => {
            if state != "proposed" {
                return Err(RpcError::value("Only a proposal is deferred"));
            }
            next.insert(
                "deferral".to_string(),
                payload.get("deferral").cloned().unwrap_or(Value::Null),
            );
        }
        "settle" => {
            if state != "started" || current.get("initiative").is_none_or(Value::is_null) {
                return Err(RpcError::value(
                    "Only a started initiative can settle; record a proposal with propose, or drop it",
                ));
            }
            let outcome = payload
                .get("outcome")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("outcome required"))?;
            let kill = current
                .get("killCondition")
                .ok_or_else(|| RpcError::value("killCondition missing"))?;
            let killed = kill_triggered(kill, outcome.get("metric_value"))?;
            let verdict = if killed { "negative" } else { "delivered" };
            let reason = if killed { "kill_condition" } else { "measured" };
            let measured = json!({
                "verdict": verdict,
                "reason": reason,
                "amount": outcome.get("amount").cloned().unwrap_or(Value::Null),
                "metricValue": outcome.get("metric_value").cloned().unwrap_or(Value::Null),
                "evidence": outcome.get("evidence").cloned().unwrap_or_else(|| json!([])),
                "note": outcome.get("note").and_then(Value::as_str).unwrap_or(""),
                "closedAt": now,
            });
            next.insert("state".to_string(), json!(verdict));
            next.insert("outcome".to_string(), measured);
        }
        "close" => {
            let verdict = payload.get("verdict").and_then(Value::as_str).unwrap_or("");
            if !matches!(verdict, "negative" | "dropped") {
                return Err(RpcError::value(
                    "An unmeasured close is negative or dropped; a measured one uses settle",
                ));
            }
            if TERMINAL.contains(&state) {
                return Ok(json!({ "noop": true, "value": Value::Object(current.clone()) }));
            }
            let closed = json!({
                "verdict": verdict,
                "reason": payload.get("reason").cloned().unwrap_or(Value::Null),
                "amount": Value::Null,
                "metricValue": Value::Null,
                "evidence": payload.get("evidence").filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([])),
                "note": payload.get("note").and_then(Value::as_str).unwrap_or(""),
                "closedAt": now,
            });
            next.insert("state".to_string(), json!(verdict));
            next.insert("outcome".to_string(), closed);
        }
        other => {
            return Err(RpcError::value(format!(
                "Unknown portfolio transition {other}"
            )))
        }
    }
    Ok(json!({ "noop": false, "value": Value::Object(next) }))
}

fn start_note(opportunity: &Value) -> Result<String, RpcError> {
    let initiative = opportunity
        .get("initiative")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("initiative required"))?;
    let promise = initiative
        .get("promise")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("promise required"))?;
    let admission = initiative
        .get("admission")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("admission required"))?;
    let rank_n = py_int_or_zero(admission.get("rank"));
    let ranked_n = py_int_or_zero(admission.get("ranked"));
    let doc = json!({
        "initiative": "This opportunity was started by the owner-authorized portfolio review (docs/ROUTER.md R10); the owner request above is the authority and this note is evidence.",
        "opportunityId": opportunity.get("opportunityId").cloned().unwrap_or(Value::Null),
        "problem": opportunity.get("problem").cloned().unwrap_or(Value::Null),
        "evidence": opportunity.get("evidence").cloned().unwrap_or(Value::Null),
        "whyNow": {
            "rank": format!("{rank_n} of {ranked_n} by expected value per unit of cost"),
            "resources": admission.get("resources").cloned().unwrap_or(Value::Null),
        },
        "cheapestValidation": {
            "step": opportunity.pointer("/validation/step").cloned().unwrap_or(Value::Null),
            "expectedCost": opportunity.pointer("/validation/cost").cloned().unwrap_or(Value::Null),
        },
        "expectedOutcome": {
            "amount": promise.get("amount").cloned().unwrap_or(Value::Null),
            "unit": promise.get("unit").cloned().unwrap_or(Value::Null),
            "probability": promise.get("probability").cloned().unwrap_or(Value::Null),
            "dueAtMs": promise.get("dueAt").cloned().unwrap_or(Value::Null),
        },
        "killCondition": opportunity.get("killCondition").cloned().unwrap_or(Value::Null),
        "settle": "When the validation is measured, report the measured amount and the kill-condition metric with evidence paths. The Global Router records the outcome with router_portfolio(operation=settle, opportunity_id=...). Do not expand scope: a new external or irreversible action, a quality or cost trade-off or a production restart still needs the owner.",
    });
    serde_json::to_string_pretty(&doc).map_err(|e| RpcError::value(e.to_string()))
}

pub fn dispatch(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
    match sub_op {
        "rank" => {
            let candidates = payload
                .get("candidates")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!({ "ranked": rank(candidates) }))
        }
        "work_identity" => {
            let opp = payload.get("opportunity").unwrap_or(&Value::Null);
            let (p, prob) = work_identity(opp);
            Ok(json!({ "project_path": p, "problem": prob }))
        }
        "start_blockers" => {
            let candidate = payload.get("candidate").unwrap_or(&Value::Null);
            let instruction = payload.get("instruction");
            let router_id = payload
                .get("router_conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let empty_map = Map::new();
            let dep_states = payload
                .get("dependency_states")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let active = payload
                .get("active")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let ahead = payload
                .get("ahead")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!({
                "blockers": start_blockers(candidate, instruction, router_id, dep_states, active, ahead)
            }))
        }
        "ledger" => {
            let opps = payload
                .get("opportunities")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!({ "rows": ledger(opps) }))
        }
        "counts" => {
            let opps = payload
                .get("opportunities")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!({ "counts": counts(opps) }))
        }
        "why" => {
            let opp = payload.get("opportunity").unwrap_or(&Value::Null);
            let copy = payload
                .get("copy")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| {
                    messages_for(payload.get("language").and_then(Value::as_str)).clone()
                });
            Ok(json!({ "text": why_line(opp, &copy) }))
        }
        "cost" => {
            let opp = payload.get("opportunity").unwrap_or(&Value::Null);
            let usage = payload.get("usage");
            let copy = payload
                .get("copy")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| {
                    messages_for(payload.get("language").and_then(Value::as_str)).clone()
                });
            Ok(json!({ "text": cost_line(usage, opp, &copy) }))
        }
        "deferral_detail" => {
            let def = payload.get("deferral").unwrap_or(&Value::Null);
            let opp = payload.get("opportunity").unwrap_or(&Value::Null);
            let copy = payload
                .get("copy")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| {
                    messages_for(payload.get("language").and_then(Value::as_str)).clone()
                });
            Ok(json!({ "detail": deferral_detail(def, opp, &copy) }))
        }
        "render_digest" => Ok(render_portfolio_digest(payload)),
        "provider_deferral" => {
            let route = payload.get("route").unwrap_or(&Value::Null);
            let now = py_int_or_zero(payload.get("now_ms"));
            Ok(json!({ "deferral": provider_deferral(route, now) }))
        }
        "gpu_deferral" => {
            let opp = payload.get("opportunity").unwrap_or(&Value::Null);
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            let error = payload.get("error").and_then(Value::as_str);
            let now = py_int_or_zero(payload.get("now_ms"));
            Ok(json!({ "deferral": gpu_deferral(opp, rows, error, now) }))
        }
        "digest" => {
            let val = payload.get("value").unwrap_or(&Value::Null);
            Ok(json!({ "digest": sha256_hex(&canonical_json_sorted(val)) }))
        }
        "kill_triggered" => {
            let cond = payload.get("condition").unwrap_or(&Value::Null);
            let metric = payload.get("metric_value");
            Ok(json!({ "triggered": kill_triggered(cond, metric)? }))
        }
        "build_opportunity" => Ok(json!({ "opportunity": build_opportunity(payload)? })),
        "check_frozen_match" => {
            let existing = payload
                .get("existing")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("existing required"))?;
            let candidate = payload
                .get("candidate")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("candidate required"))?;
            let matches = FROZEN.iter().all(|&f| existing.get(f) == candidate.get(f));
            Ok(json!({ "matches": matches }))
        }
        "transition" => apply_transition(payload),
        "select_expired" => {
            let opps = payload
                .get("opportunities")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let now = py_int_or_zero(payload.get("now_ms"));
            let mut actions = Vec::new();
            for v in opps {
                let state = v.get("state").and_then(Value::as_str).unwrap_or("");
                let oid = v.get("opportunityId").and_then(Value::as_str).unwrap_or("");
                if state == "proposed" {
                    if let Some(dl) = v.get("deadline").and_then(Value::as_i64) {
                        if dl <= now {
                            actions.push(json!({
                                "opportunity_id": oid,
                                "verdict": "dropped",
                                "reason": "expired",
                                "note": "The opportunity deadline passed before it was started.",
                            }));
                        }
                    }
                } else if state == "started" {
                    if let Some(due) = v
                        .pointer("/initiative/promise/dueAt")
                        .and_then(Value::as_i64)
                    {
                        if due <= now {
                            actions.push(json!({
                                "opportunity_id": oid,
                                "verdict": "negative",
                                "reason": "no_outcome_by_due",
                                "note": "No measured outcome by the promised due time; the kill condition closes this initiative instead of letting it run on.",
                            }));
                        }
                    }
                }
            }
            Ok(json!({ "actions": actions }))
        }
        "start_note" => {
            let opp = payload.get("opportunity").unwrap_or(&Value::Null);
            Ok(json!({ "note": start_note(opp)? }))
        }
        "build_admission" => {
            let opp = payload.get("opportunity").unwrap_or(&Value::Null);
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            let position = py_int_or_zero(payload.get("position"));
            let ranked_len = py_int_or_zero(payload.get("ranked_len"));
            let resources = payload.get("resources").cloned().unwrap_or(json!({}));
            let granted = opp
                .pointer("/approval/grantedTurnId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let authority = if let Some(tid) = granted {
                json!({ "kind": "approval", "id": tid })
            } else {
                json!({
                    "kind": "instruction",
                    "id": opp.get("instructionId").cloned().unwrap_or(Value::Null),
                })
            };
            Ok(json!({
                "admission": {
                    "rank": position + 1,
                    "ranked": ranked_len,
                    "score": entry.get("score").cloned().unwrap_or(Value::Null),
                    "valueShare": entry.get("valueShare").cloned().unwrap_or(json!(0.0)),
                    "dominantResourceShare": entry.get("dominantResourceShare").cloned().unwrap_or(json!(0.0)),
                    "authority": authority,
                    "resources": resources,
                }
            }))
        }
        _ => Err(RpcError::unknown_op(format!("router.portfolio.{sub_op}"))),
    }
}
