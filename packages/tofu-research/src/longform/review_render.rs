//! Review prompts, review parsing/calibration/PC formatting, and LaTeX render
//! assembly, compile log parsing, pure-vector pgfplots generation, and slide
//! material extraction (ports pure domain logic from
//! `lib/longform/documents/review.py` and `lib/longform/documents/render.py`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{
    as_exact_i64, py_repr_str, py_repr_str_list, py_repr_value, python_json_dumps_ascii_sorted,
    python_json_dumps_default, sha256_hex,
};
use crate::longform::latex_scan::format_py_g;
use crate::longform::venue::frame_main_tex;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

pub const BODY_END_LABEL: &str = "tofu-pipeline-body-end";
const PC_DECISIONS: [&str; 4] = ["accept", "borderline_accept", "borderline_reject", "reject"];

fn re_json_obj() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\{.*\}").unwrap())
}

fn re_fenced_json() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)```(?:json)?\s*(\{.*?\})\s*```").unwrap())
}

fn re_overfull() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^Overfull \\[hv]box \(([\d.]+)pt too \w+\)(.*)$").unwrap())
}

fn re_undefined() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"LaTeX Warning: (?:Reference|Citation) `([^']+)' on page \d+ undefined")
            .unwrap()
    })
}

fn re_natbib_undefined() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"Package natbib Warning: Citation `([^']+)' on page \d+ undefined").unwrap()
    })
}

fn re_body_end_aux() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pat = format!(
            r"\\newlabel\{{{}\}}\{{\{{[^}}]*\}}\{{(\d+)\}}(?:\{{((?:[^{{}}]|\{{[^{{}}]*\}})*)\}}\{{([^}}]*)\}})?",
            regex::escape(BODY_END_LABEL)
        );
        Regex::new(&pat).unwrap()
    })
}

fn re_unnumbered_sec() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:sub){0,2}section\*").unwrap())
}

fn re_bib_error() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^(.*)---line \d+ of file").unwrap())
}

fn re_usepackage() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\usepackage(?:\[[^\]]*\])?\{([^}]*)\}").unwrap())
}

fn re_require_pkg() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\RequirePackage(?:\[[^\]]*\])?\{([^}]*)\}").unwrap())
}

fn re_cite_clean() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\(?:citep|citet|cite)\*?\{([^}]*)\}").unwrap())
}

// ── Review (`lib/longform/documents/review.py`) ─────────────────────────────

pub fn pc_reviewer_roles() -> Value {
    json!([
        {
            "id": "soundness_experiments",
            "title": "Reviewer 1 — Technical Soundness & Experiments",
            "focus": "Audit mathematical correctness, experimental design, baseline fairness, ablation completeness, statistical rigor, and exact attribution of each metric to the exact variant that produced it. Flag any unsupported claim, missing baseline, or accounting inconsistency.",
        },
        {
            "id": "novelty_positioning",
            "title": "Reviewer 2 — Novelty, Significance & Related Work",
            "focus": "Audit originality, scientific significance for a CCF-A venue, honest positioning against 2025-2026 prior art, and whether the claimed delta over closest published methods is genuinely evidenced and non-trivial.",
        },
        {
            "id": "clarity_presentation",
            "title": "Reviewer 3 — Clarity, Story & Visual Presentation",
            "focus": "Audit narrative arc from abstract through conclusion, first-paragraph problem/gap/contribution clarity, table/figure readability and caption takeaways, notation consistency, typography, and formatting hygiene.",
        },
    ])
}

pub fn review_messages(
    doc_type: &Value,
    venue: &str,
    text: &str,
    checklist: &[Value],
    section_ids: &[String],
) -> Vec<Value> {
    let reviewer = doc_type
        .get("reviewer")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rubric = doc_type
        .get("rubric")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.as_array())
                .filter(|p| p.len() >= 2)
                .map(|p| {
                    format!(
                        "- {}: {}",
                        p[0].as_str().unwrap_or(""),
                        p[1].as_str().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let items = checklist
        .iter()
        .map(|r| {
            format!(
                "- {}: {} (origin: {})",
                r.get("id").and_then(Value::as_str).unwrap_or(""),
                r.get("text").and_then(Value::as_str).unwrap_or(""),
                r.get("origin").and_then(Value::as_str).unwrap_or(""),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let sections = if section_ids.is_empty() {
        "any".to_string()
    } else {
        section_ids.join(", ")
    };
    let checklist_part = if items.is_empty() {
        String::new()
    } else {
        format!(
            "Mark each checklist item pass or fail, quoting the text that decides it:\n{items}\n"
        )
    };
    let instruction = format!(
        "{reviewer} Venue: {venue}.\nScore each criterion from 1 (very weak) to 10 (outstanding):\n{rubric}\nThen give \"overall\" from 1 to 10: how likely this submission is to be accepted at the venue as written (1 = certain reject, 10 = certain accept).\n{checklist_part}List concrete findings a revision can fix, each tied to one section id ({sections}).\nReply with ONLY JSON: {{\"scores\":{{\"<criterion>\":0}},\"overall\":0,\"checklist\":[{{\"rule\":\"<id>\",\"pass\":true,\"quote\":\"...\"}}],\"findings\":[{{\"section\":\"<id>\",\"issue\":\"...\",\"fix\":\"...\",\"rule\":\"<id or empty>\"}}],\"summary\":\"...\"}}"
    );
    vec![
        json!({"role": "system", "content": instruction}),
        json!({"role": "user", "content": format!("Submission:\n\n{text}")}),
    ]
}

pub fn prompt_digest(doc_type: &Value, checklist: &[Value]) -> String {
    let msgs = review_messages(
        doc_type,
        "{venue}",
        "{text}",
        checklist,
        &["{sections}".to_string()],
    );
    let dumped = python_json_dumps_ascii_sorted(&Value::Array(msgs));
    sha256_hex(dumped.as_bytes())
}

pub fn parse_review(
    content: &str,
    doc_type: &Value,
    checklist: &[Value],
    section_ids: &[String],
) -> ResearchResult<(Value, Vec<String>)> {
    let Some(m) = re_json_obj().find(content) else {
        return Ok((
            json!({}),
            vec!["review reply has no JSON object".to_string()],
        ));
    };
    let mut review: Value = serde_json::from_str(m.as_str())
        .map_err(|e| ResearchError::value_error(format!("invalid JSON in review reply: {e}")))?;
    let mut errors = Vec::new();
    let scores = review.get("scores").and_then(Value::as_object);
    if let Some(rubric) = doc_type.get("rubric").and_then(Value::as_array) {
        for pair in rubric {
            let name = pair
                .as_array()
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .unwrap_or("");
            let ok = scores
                .and_then(|s| s.get(name))
                .and_then(as_exact_i64)
                .is_some_and(|v| (1..=10).contains(&v));
            if !ok {
                errors.push(format!(
                    "review score {} is not an integer 1..10",
                    py_repr_str(name)
                ));
            }
        }
    }
    let overall_ok = review
        .get("overall")
        .and_then(as_exact_i64)
        .is_some_and(|v| (1..=10).contains(&v));
    if !overall_ok {
        errors.push("review overall is not an integer 1..10".to_string());
    }
    let mut marked: HashSet<String> = HashSet::new();
    if let Some(cl) = review.get("checklist").and_then(Value::as_array) {
        for row in cl {
            if let Some(ro) = row.as_object() {
                if ro.get("pass").is_some_and(Value::is_boolean) {
                    if let Some(r) = ro.get("rule").and_then(Value::as_str) {
                        marked.insert(r.to_string());
                    }
                }
            }
        }
    }
    let missing: Vec<String> = checklist
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str))
        .filter(|id| !marked.contains(*id))
        .map(ToString::to_string)
        .collect();
    if !missing.is_empty() {
        errors.push(format!(
            "review left checklist items unmarked: {}",
            py_repr_str_list(&missing)
        ));
    }
    let findings: Vec<Value> = review
        .get("findings")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter(|v| v.is_object()).cloned().collect())
        .unwrap_or_default();
    if !section_ids.is_empty() {
        let valid: HashSet<&str> = section_ids.iter().map(String::as_str).collect();
        let stray: Vec<Value> = findings
            .iter()
            .filter(|row| {
                !row.get("section")
                    .and_then(Value::as_str)
                    .is_some_and(|s| valid.contains(s))
            })
            .map(|row| row.get("section").cloned().unwrap_or(Value::Null))
            .collect();
        if !stray.is_empty() {
            let stray_s = format!(
                "[{}]",
                stray
                    .iter()
                    .map(py_repr_value)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            errors.push(format!("review findings name unknown sections: {stray_s}"));
        }
    }
    if let Some(ro) = review.as_object_mut() {
        ro.insert("findings".into(), Value::Array(findings));
    }
    Ok((review, errors))
}

pub fn review_verdict(
    overall: i64,
    judge_model: &str,
    digest: &str,
    calibration: Option<&Value>,
) -> Value {
    let Some(cal) = calibration.filter(|v| v.is_object()) else {
        return json!({"calibrated": false, "reason": "no calibration has been run"});
    };
    let cal_model = cal.get("judge_model");
    if cal_model.and_then(Value::as_str) != Some(judge_model) {
        let cm_repr = cal_model
            .map(py_repr_value)
            .unwrap_or_else(|| "None".to_string());
        return json!({
            "calibrated": false,
            "reason": format!("calibrated for judge {cm_repr}, not {}", py_repr_str(judge_model)),
        });
    }
    if cal.get("prompt_digest").and_then(Value::as_str) != Some(digest) {
        return json!({
            "calibrated": false,
            "reason": "the review prompt changed since calibration",
        });
    }
    let lic_ok = cal
        .get("license_verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if cal.get("heldout_partition").and_then(Value::as_str) != Some("conference_year") || !lic_ok {
        return json!({
            "calibrated": false,
            "reason": "time-separated holdout or source license is unverified; historical AUC is diagnostic only",
        });
    }
    let threshold = cal.get("threshold").and_then(Value::as_f64).unwrap_or(0.0);
    let predicted = if (overall as f64) >= threshold {
        "accept"
    } else {
        "reject"
    };
    json!({
        "calibrated": true,
        "threshold": cal.get("threshold").cloned().unwrap_or(Value::Null),
        "predicted": predicted,
        "heldout_auc": cal.get("heldout_auc").cloned().unwrap_or(Value::Null),
        "heldout_balanced_accuracy": cal.get("heldout_balanced_accuracy").cloned().unwrap_or(Value::Null),
        "dataset": cal.get("dataset").cloned().unwrap_or(Value::Null),
    })
}

pub fn pc_reviewer_messages(
    role: &Value,
    venue: &str,
    text: &str,
    rubric: &[Value],
    page_image_b64s: &[String],
) -> Vec<Value> {
    let rid = role.get("id").and_then(Value::as_str).unwrap_or("");
    let title = role.get("title").and_then(Value::as_str).unwrap_or("");
    let focus = role.get("focus").and_then(Value::as_str).unwrap_or("");
    let rubric_lines = rubric
        .iter()
        .filter_map(Value::as_array)
        .filter(|a| a.len() >= 2)
        .map(|a| {
            format!(
                "- {}: {}",
                a[0].as_str().unwrap_or(""),
                a[1].as_str().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let system = format!(
        "You are a strict Program Committee reviewer for {venue} (CCF-A tier), acting in the specialist role: {title}.\nFocus: {focus}\nScore each rubric criterion from 1 (very weak) to 10 (outstanding):\n{rubric_lines}\nGive an overall score 1..10 (1-3 clear reject, 4-5 weak/borderline reject, 6 borderline accept, 7-8 solid accept, 9-10 award/oral) and confidence 1..5.\nReply ONLY JSON: {{\"role\":\"{rid}\",\"scores\":{{\"<criterion>\":0}},\"overall\":0,\"confidence\":0,\"recommendation\":\"accept|borderline_accept|borderline_reject|reject\",\"strengths\":[\"...\"],\"weaknesses\":[\"...\"],\"questions\":[\"...\"],\"actionable_fixes\":[{{\"section\":\"...\",\"issue\":\"...\",\"fix\":\"...\"}}],\"summary\":\"...\"}}"
    );
    let user_text = format!("Submission to review:\n\n{text}");
    let content = if page_image_b64s.is_empty() {
        Value::String(user_text)
    } else {
        let mut parts = vec![json!({
            "type": "text",
            "text": format!("{user_text}\n\nAttached: {} rendered PDF page image(s) for layout/figure/table inspection.", page_image_b64s.len()),
        })];
        for b64 in page_image_b64s {
            parts.push(json!({
                "type": "image_url",
                "image_url": {"url": format!("data:image/png;base64,{b64}")},
            }));
        }
        Value::Array(parts)
    };
    vec![
        json!({"role": "system", "content": system}),
        json!({"role": "user", "content": content}),
    ]
}

fn extract_json_obj(content: &str) -> Option<Value> {
    let mut cands: Vec<&str> = Vec::new();
    if let Some(caps) = re_fenced_json().captures(content) {
        if let Some(m) = caps.get(1) {
            cands.push(m.as_str());
        }
    }
    if let Some(m) = re_json_obj().find(content) {
        cands.push(m.as_str());
    }
    for cand in cands {
        if let Ok(v) = serde_json::from_str::<Value>(cand) {
            if v.is_object() {
                return Some(v);
            }
        }
    }
    None
}

pub fn parse_pc_review(content: &str, role_id: &str, rubric: &[Value]) -> (Value, Vec<String>) {
    let Some(mut obj) = extract_json_obj(content) else {
        return (
            json!({}),
            vec![format!("{role_id}: reply has no valid JSON object")],
        );
    };
    let mut errors = Vec::new();
    let scores = obj.get("scores").and_then(Value::as_object);
    for pair in rubric {
        let name = pair
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .unwrap_or("");
        let ok = scores
            .and_then(|s| s.get(name))
            .and_then(as_exact_i64)
            .is_some_and(|v| (1..=10).contains(&v));
        if !ok {
            errors.push(format!(
                "{role_id}: score {} is not an integer 1..10",
                py_repr_str(name)
            ));
        }
    }
    let overall = obj.get("overall").and_then(as_exact_i64);
    if !overall.is_some_and(|v| (1..=10).contains(&v)) {
        errors.push(format!("{role_id}: overall is not an integer 1..10"));
    }
    let conf_ok = obj
        .get("confidence")
        .and_then(as_exact_i64)
        .is_some_and(|v| (1..=5).contains(&v));
    let mo = obj.as_object_mut().unwrap();
    if !conf_ok {
        mo.insert("confidence".into(), json!(3));
    }
    let rec = mo
        .get("recommendation")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if !PC_DECISIONS.contains(&rec.as_str()) {
        let inferred = match overall {
            Some(v) if v >= 7 => "accept",
            Some(6) => "borderline_accept",
            Some(4 | 5) => "borderline_reject",
            _ => "reject",
        };
        mo.insert("recommendation".into(), json!(inferred));
    }
    mo.insert("role".into(), json!(role_id));
    (obj, errors)
}

pub fn ac_meta_messages(venue: &str, title: &str, reviews: &[Value]) -> Vec<Value> {
    let system = format!(
        "You are a Senior Area Chair for {venue} (CCF-A tier). Read the independent Program Committee reviews and write an impartial meta-review and consensus decision calibrated to real CCF-A acceptance standards. Distinguish genuine fatal flaws from fixable presentation issues.\nReply ONLY JSON: {{\"decision\":\"accept|borderline_accept|borderline_reject|reject\",\"overall\":0,\"confidence\":0,\"consensus_strengths\":[\"...\"],\"consensus_weaknesses\":[\"...\"],\"fatal_flaws\":[\"...\"],\"revision_plan\":[{{\"priority\":\"high|medium|low\",\"section\":\"...\",\"action\":\"...\"}}],\"meta_review\":\"...\"}}"
    );
    let payload = json!({"venue": venue, "title": title, "reviews": reviews});
    let pretty = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
    vec![
        json!({"role": "system", "content": system}),
        json!({"role": "user", "content": pretty}),
    ]
}

pub fn parse_ac_meta(content: &str) -> (Value, Vec<String>) {
    let Some(obj) = extract_json_obj(content) else {
        return (
            json!({}),
            vec!["area_chair: reply has no valid JSON object".to_string()],
        );
    };
    let mut errors = Vec::new();
    let decision = obj
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if !PC_DECISIONS.contains(&decision.as_str()) {
        errors.push(format!(
            "area_chair: invalid decision {}",
            py_repr_str(&decision)
        ));
    }
    let overall_ok = obj
        .get("overall")
        .and_then(as_exact_i64)
        .is_some_and(|v| (1..=10).contains(&v));
    if !overall_ok {
        errors.push("area_chair: overall is not an integer 1..10".to_string());
    }
    (obj, errors)
}

pub fn format_committee_review_md(report: &Value) -> String {
    let ac = report
        .pointer("/area_chair/meta")
        .and_then(Value::as_object);
    let val_disp = |v: Option<&Value>| -> String {
        match v {
            None | Some(Value::Null) => "None".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        }
    };
    let models = report
        .get("models")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let mut lines = vec![
        format!(
            "# Simulated Program Committee Review — {}",
            val_disp(report.get("venue"))
        ),
        String::new(),
        format!("- **Paper:** {}", val_disp(report.get("title"))),
        format!("- **Models:** {models}"),
        format!(
            "- **Visual PDF pages inspected:** {}",
            report
                .get("visual_pages_inspected")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        ),
        format!(
            "- **Consensus decision:** **{}** (Area Chair overall: **{}/10**, reviewer mean: **{}/10**)",
            val_disp(report.get("decision")),
            val_disp(report.get("overall")),
            val_disp(report.get("mean_overall")),
        ),
        String::new(),
        "## Mean rubric scores".to_string(),
        String::new(),
        "| criterion | mean score |".to_string(),
        "|---|---|".to_string(),
    ];
    if let Some(ms) = report.get("mean_scores").and_then(Value::as_object) {
        for (name, val) in ms {
            lines.push(format!("| {name} | {} |", val_disp(Some(val))));
        }
    }
    let meta_review = ac
        .and_then(|a| a.get("meta_review"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("(none)");
    lines.push(String::new());
    lines.push("## Area Chair meta-review".to_string());
    lines.push(String::new());
    lines.push(meta_review.to_string());
    lines.push(String::new());

    for (field, heading) in [
        ("fatal_flaws", "### Fatal flaws"),
        ("consensus_strengths", "### Consensus strengths"),
        ("consensus_weaknesses", "### Consensus weaknesses"),
    ] {
        if let Some(arr) = ac.and_then(|a| a.get(field)).and_then(Value::as_array) {
            if !arr.is_empty() {
                lines.push(heading.to_string());
                lines.push(String::new());
                for x in arr {
                    lines.push(format!("- {}", val_disp(Some(x))));
                }
                lines.push(String::new());
            }
        }
    }
    if let Some(plan) = ac
        .and_then(|a| a.get("revision_plan"))
        .and_then(Value::as_array)
    {
        if !plan.is_empty() {
            lines.push("### Actionable revision plan".to_string());
            lines.push(String::new());
            for item in plan {
                let prio = item
                    .get("priority")
                    .and_then(Value::as_str)
                    .unwrap_or("medium");
                let sec = item
                    .get("section")
                    .and_then(Value::as_str)
                    .unwrap_or("general");
                let act = item.get("action").and_then(Value::as_str).unwrap_or("");
                lines.push(format!("- [{prio}] ({sec}) {act}"));
            }
            lines.push(String::new());
        }
    }
    lines.push("## Individual PC reviewers".to_string());
    lines.push(String::new());
    if let Some(revs) = report.get("reviewers").and_then(Value::as_array) {
        for row in revs {
            let rev = row.get("review").and_then(Value::as_object);
            lines.push(format!(
                "### {} (`{}`)",
                val_disp(row.get("title")),
                val_disp(row.get("reported_model"))
            ));
            lines.push(format!(
                "- Overall: **{}/10** (confidence {}/5) — recommendation: `{}`",
                val_disp(rev.and_then(|r| r.get("overall"))),
                val_disp(rev.and_then(|r| r.get("confidence"))),
                val_disp(rev.and_then(|r| r.get("recommendation"))),
            ));
            let scores_v = rev
                .and_then(|r| r.get("scores"))
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            lines.push(format!(
                "- Scores: `{}`",
                python_json_dumps_default(&scores_v)
            ));
            let sum = rev
                .and_then(|r| r.get("summary"))
                .and_then(Value::as_str)
                .unwrap_or("");
            lines.push(format!("- Summary: {sum}"));
            lines.push(String::new());
        }
    }
    format!("{}\n", lines.join("\n"))
}

// ── Render (`lib/longform/documents/render.py`) ─────────────────────────────

pub fn body_end_location(aux: &str) -> Option<(i64, String, bool)> {
    let caps = re_body_end_aux().captures(aux)?;
    let page = caps[1].parse::<i64>().ok()?;
    let title = caps.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
    let kind = caps.get(3).map(|m| m.as_str()).unwrap_or("");
    let unnumbered = re_unnumbered_sec().is_match(kind);
    Some((page, title, unnumbered))
}

pub fn page_overrun_message(
    aux: &str,
    page_limit: i64,
    exempt: &[String],
) -> ResearchResult<String> {
    let Some((page, title, unnumbered)) = body_end_location(aux) else {
        return Err(ResearchError::type_error(
            "cannot unpack non-iterable NoneType object",
        ));
    };
    let mut msg = format!("body ends on page {page}, over the {page_limit}-page limit");
    if unnumbered && !title.is_empty() {
        msg.push_str(&format!(
            "; the page-limited body ends inside the unnumbered section {}, which this venue does not exempt (exempt headings: {}); if it is one of those statements, use the venue's heading",
            py_repr_str(&title),
            py_repr_str_list(exempt)
        ));
    }
    Ok(msg)
}

pub fn figure_block(figure: &Value) -> String {
    let file = figure.get("file").and_then(Value::as_str).unwrap_or("");
    let caption = figure.get("caption").and_then(Value::as_str).unwrap_or("");
    let label = figure.get("label").and_then(Value::as_str).unwrap_or("");
    format!(
        "\\begin{{figure}}[t]\n\\centering\n\\includegraphics[width=\\linewidth]{{{file}}}\n\\caption{{{caption}}}\n\\label{{{label}}}\n\\end{{figure}}\n"
    )
}

#[allow(clippy::too_many_arguments)]
pub fn assemble_main_tex(
    doc_type: &Value,
    brief: &Value,
    kit: &Value,
    sections: &Value,
    outline: &Value,
    figures: &[Value],
    main_template_text: Option<&str>,
) -> ResearchResult<String> {
    let mut by_label: HashMap<String, &Value> = HashMap::new();
    for f in figures {
        if let Some(l) = f.get("label").and_then(Value::as_str) {
            by_label.insert(l.to_string(), f);
        }
    }
    let outline_secs = outline
        .get("sections")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut titles: HashMap<String, String> = HashMap::new();
    let mut figs_by_sec: HashMap<String, Vec<String>> = HashMap::new();
    for row in outline_secs {
        if let Some(id) = row.get("id").and_then(Value::as_str) {
            titles.insert(
                id.to_string(),
                row.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            );
            let fl: Vec<String> = row
                .get("figures")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            figs_by_sec.insert(id.to_string(), fl);
        }
    }
    let body_end_after = doc_type
        .get("body_end_after")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut parts: Vec<String> = Vec::new();
    if let Some(dt_secs) = doc_type.get("sections").and_then(Value::as_array) {
        for pair in dt_secs {
            let sid = pair
                .as_array()
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .unwrap_or("");
            if sid == "abstract" {
                continue;
            }
            let text = sections.get(sid).and_then(Value::as_str).unwrap_or("");
            let mut floats = String::new();
            if let Some(fl) = figs_by_sec.get(sid) {
                for lbl in fl {
                    if let Some(fig) = by_label.get(lbl) {
                        floats.push_str(&figure_block(fig));
                    }
                }
            }
            let title = titles.get(sid).map(String::as_str).unwrap_or("");
            parts.push(format!(
                "\\section{{{title}}}\n\\label{{sec:{sid}}}\n{floats}{text}\n"
            ));
            if sid == body_end_after {
                parts.push(format!("\\label{{{BODY_END_LABEL}}}\n"));
            }
        }
    }
    let body = parts.join("\n");
    if doc_type
        .get("needs_venue")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let family = kit
            .get("family")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| brief.get("venue").and_then(Value::as_str))
            .unwrap_or("");
        let title = brief.get("title").and_then(Value::as_str).unwrap_or("");
        let authors = brief
            .get("authors")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Anonymous");
        let abstract_ = sections
            .get("abstract")
            .and_then(Value::as_str)
            .unwrap_or("");
        frame_main_tex(family, kit, title, authors, abstract_, &body, "references")
    } else {
        let tmpl = main_template_text.unwrap_or("%%BODY%%");
        Ok(tmpl.replace("%%BODY%%", &body))
    }
}

pub fn forbidden_package_uses_from_text(expanded_text: &str, forbidden: &[String]) -> Vec<String> {
    let forb_set: HashSet<&str> = forbidden.iter().map(String::as_str).collect();
    let mut used: BTreeSet<String> = BTreeSet::new();
    for caps in re_usepackage().captures_iter(expanded_text) {
        for name in caps[1].split(',') {
            let n = name.trim();
            if forb_set.contains(n) {
                used.insert(n.to_string());
            }
        }
    }
    used.into_iter().collect()
}

pub fn extract_required_packages(style_texts: &[String], shipped_stems: &[String]) -> Vec<String> {
    let shipped: HashSet<&str> = shipped_stems.iter().map(String::as_str).collect();
    let mut req: BTreeSet<String> = BTreeSet::new();
    for txt in style_texts {
        for caps in re_require_pkg().captures_iter(txt) {
            for name in caps[1].split(',') {
                let n = name.trim();
                if !n.is_empty() && !shipped.contains(n) {
                    req.insert(n.to_string());
                }
            }
        }
    }
    req.into_iter().collect()
}

pub fn parse_compile_logs(
    log: &str,
    blg: &str,
    aux: &str,
    pages: i64,
    page_limit: i64,
    exempt: &[String],
) -> Value {
    let overfull: Vec<String> = re_overfull()
        .captures_iter(log)
        .map(|c| format!("{}pt{}", &c[1], &c[2]).trim().to_string())
        .collect();
    let mut undef_set: BTreeSet<String> = BTreeSet::new();
    for c in re_undefined().captures_iter(log) {
        undef_set.insert(c[1].to_string());
    }
    for c in re_natbib_undefined().captures_iter(log) {
        undef_set.insert(c[1].to_string());
    }
    let undefined: Vec<String> = undef_set.into_iter().collect();
    let bib_errors: Vec<String> = re_bib_error()
        .captures_iter(blg)
        .map(|c| c[1].to_string())
        .collect();

    let mut failures: Vec<String> = Vec::new();
    if !bib_errors.is_empty() {
        failures.push(format!("BibTeX errors: {}", py_repr_str_list(&bib_errors)));
    }
    if !overfull.is_empty() {
        failures.push(format!(
            "{} overfull box(es): {}",
            overfull.len(),
            py_repr_str_list(&overfull)
        ));
    }
    if !undefined.is_empty() {
        failures.push(format!(
            "undefined references/citations: {}",
            py_repr_str_list(&undefined)
        ));
    }
    let body_loc = body_end_location(aux);
    let body_pages = body_loc.as_ref().map(|(p, _, _)| *p).unwrap_or(pages);
    if body_pages > page_limit {
        let msg = if body_loc.is_some() {
            page_overrun_message(aux, page_limit, exempt).unwrap()
        } else {
            format!("body ends on page {body_pages}, over the {page_limit}-page limit")
        };
        failures.push(msg);
    }
    json!({
        "overfull": overfull,
        "undefined": undefined,
        "bib_errors": bib_errors,
        "body_pages": body_pages,
        "failures": failures,
    })
}

// ── Pure-vector TikZ/pgfplots figure generators ─────────────────────────────

const OKABE_ITO: [(&str, &str); 6] = [
    ("oiBlue", "0072B2"),
    ("oiOrange", "D55E00"),
    ("oiGreen", "009E73"),
    ("oiPurple", "CC79A7"),
    ("oiAmber", "E69F00"),
    ("oiSky", "56B4E9"),
];

fn tex_escape(text: &str) -> String {
    let mut out = text.to_string();
    for (ch, rep) in [
        ("\\", r"\textbackslash{}"),
        ("_", r"\_"),
        ("%", r"\%"),
        ("&", r"\&"),
        ("#", r"\#"),
        ("$", r"\$"),
    ] {
        out = out.replace(ch, rep);
    }
    out
}

pub fn arm_bar_figure_tex(summary: &Value) -> (String, String) {
    let metric = summary
        .get("primary_metric")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("score");
    let mut items: Vec<(String, &Map<String, Value>)> = Vec::new();
    match summary.get("arms") {
        Some(Value::Object(m)) => {
            for (name, row) in m {
                if let Some(ro) = row.as_object() {
                    items.push((name.clone(), ro));
                }
            }
        }
        Some(Value::Array(arr)) => {
            for (i, row) in arr.iter().enumerate() {
                if let Some(ro) = row.as_object() {
                    let name = ro
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("arm_{i}"));
                    items.push((name, ro));
                }
            }
        }
        _ => {}
    }
    if items.is_empty() {
        return (String::new(), String::new());
    }
    let mut labels = Vec::new();
    let mut coords = Vec::new();
    let mut best: Option<(String, f64)> = None;
    for (name, row) in &items {
        let val = row
            .get("mean")
            .and_then(Value::as_f64)
            .or_else(|| row.get(metric).and_then(Value::as_f64));
        let Some(v) = val else {
            continue;
        };
        let err = row
            .get("std")
            .and_then(Value::as_f64)
            .or_else(|| row.get("ci95").and_then(Value::as_f64))
            .unwrap_or(0.0);
        let safe_label = tex_escape(&name.replace('_', " "));
        labels.push(safe_label.clone());
        coords.push(format!(
            "({safe_label},{}) +- (0,{})",
            format_py_g(v, 4),
            format_py_g(err, 4)
        ));
        if best.as_ref().is_none_or(|(_, bv)| v > *bv) {
            best = Some((name.clone(), v));
        }
    }
    if coords.is_empty() {
        return (String::new(), String::new());
    }
    let colors = OKABE_ITO
        .iter()
        .map(|(n, h)| format!("\\definecolor{{{n}}}{{HTML}}{{{h}}}"))
        .collect::<Vec<_>>()
        .join("\n");
    let tex = format!(
        "\\documentclass[border=4pt]{{standalone}}\n\\usepackage{{pgfplots}}\n\\pgfplotsset{{compat=1.18}}\n{colors}\n\\begin{{document}}\n\\begin{{tikzpicture}}\n\\begin{{axis}}[\n  ybar, bar width=18pt, width=10.5cm, height=6.0cm,\n  enlarge x limits=0.22, ymajorgrids=true, grid style={{dashed,gray!35}},\n  ylabel={{{}}},\n  symbolic x coords={{{}}},\n  xtick=data, x tick label style={{font=\\small, rotate=12, anchor=east}},\n  nodes near coords, every node near coord/.append style={{font=\\scriptsize, yshift=3pt}},\n  axis lines*=left, tick align=outside,\n]\n\\addplot+[fill=oiBlue!80, draw=oiBlue, error bars/.cd, y dir=both, y explicit] coordinates {{\n  {}\n}};\n\\end{{axis}}\n\\end{{tikzpicture}}\n\\end{{document}}\n",
        tex_escape(&metric.replace('_', " ")),
        labels.join(","),
        coords.join("\n  ")
    );
    let (best_name, best_val) = best.unwrap();
    let caption = format!(
        "Comparison across experimental arms on {} (highest observed value: {best_name} at {}).",
        metric.replace('_', " "),
        format_py_g(best_val, 4)
    );
    (tex, caption)
}

pub fn csv_curve_figure_tex(csv_text: &str, filename: &str) -> (String, String) {
    let mut lines = csv_text.lines().filter(|l| !l.trim().is_empty());
    let Some(hdr_line) = lines.next() else {
        return (String::new(), String::new());
    };
    let headers: Vec<String> = hdr_line.split(',').map(|s| s.trim().to_string()).collect();
    let rows: Vec<Vec<String>> = lines
        .map(|l| l.split(',').map(|s| s.trim().to_string()).collect())
        .collect();
    if headers.len() < 2 || rows.len() < 2 {
        return (String::new(), String::new());
    }
    let x_col = &headers[0];
    let mut y_cols: Vec<(usize, &String)> = Vec::new();
    for (idx, col) in headers.iter().enumerate().skip(1) {
        if rows[0]
            .get(idx)
            .and_then(|s| s.parse::<f64>().ok())
            .is_some()
        {
            y_cols.push((idx, col));
        }
    }
    if y_cols.is_empty() {
        return (String::new(), String::new());
    }
    let colors = OKABE_ITO
        .iter()
        .map(|(n, h)| format!("\\definecolor{{{n}}}{{HTML}}{{{h}}}"))
        .collect::<Vec<_>>()
        .join("\n");
    let marks = ["*", "square*", "triangle*", "diamond*", "o", "pentagon*"];
    let mut plots = Vec::new();
    for (pidx, &(col_idx, col)) in y_cols.iter().take(OKABE_ITO.len()).enumerate() {
        let cname = OKABE_ITO[pidx].0;
        let mut pts = Vec::new();
        for row in &rows {
            let xv = row.first().and_then(|s| s.parse::<f64>().ok());
            let yv = row.get(col_idx).and_then(|s| s.parse::<f64>().ok());
            if let (Some(x), Some(y)) = (xv, yv) {
                pts.push(format!("({},{})", format_py_g(x, 6), format_py_g(y, 6)));
            }
        }
        if pts.is_empty() {
            continue;
        }
        plots.push(format!(
            "\\addplot[color={cname}, thick, mark={}, mark size=1.6pt] coordinates {{{}}};\n\\addlegendentry{{{}}}",
            marks[pidx],
            pts.join(" "),
            tex_escape(&col.replace('_', " "))
        ));
    }
    if plots.is_empty() {
        return (String::new(), String::new());
    }
    let tex = format!(
        "\\documentclass[border=4pt]{{standalone}}\n\\usepackage{{pgfplots}}\n\\pgfplotsset{{compat=1.18}}\n{colors}\n\\begin{{document}}\n\\begin{{tikzpicture}}\n\\begin{{axis}}[\n  width=10.5cm, height=6.2cm, grid=major, grid style={{dashed,gray!35}},\n  xlabel={{{}}},\n  ylabel={{Value}},\n  legend pos=north east, legend style={{font=\\scriptsize, draw=gray!40}},\n  axis lines*=left, tick align=outside,\n]\n{}\n\\end{{axis}}\n\\end{{tikzpicture}}\n\\end{{document}}\n",
        tex_escape(&x_col.replace('_', " ")),
        plots.join("\n")
    );
    let y_names = y_cols
        .iter()
        .take(OKABE_ITO.len())
        .map(|(_, c)| c.replace('_', " "))
        .collect::<Vec<_>>()
        .join(", ");
    let caption = format!(
        "Progression of {y_names} versus {} from {filename}.",
        x_col.replace('_', " ")
    );
    (tex, caption)
}

pub fn build_slide_material_md(
    title: &str,
    venue: &str,
    goal: &str,
    sec_map: &Map<String, Value>,
    fallback_pdf_text: &str,
    dossier: &Value,
) -> String {
    let mut md = vec![
        format!("# {title}"),
        String::new(),
        format!("- Venue: {venue}"),
    ];
    if !goal.is_empty() {
        md.push(format!("- Core Goal: {goal}"));
    }
    md.push(String::new());
    if !sec_map.is_empty() {
        for (sid, body) in sec_map {
            let heading = sid
                .replace('_', " ")
                .split_whitespace()
                .map(|w| {
                    let mut chars = w.chars();
                    match chars.next() {
                        Some(first) => {
                            format!("{}{}", first.to_uppercase(), chars.as_str().to_lowercase())
                        }
                        None => String::new(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            let raw = body.as_str().unwrap_or("");
            let clean = re_cite_clean()
                .replace_all(raw, "[$1]")
                .replace(r"\%", "%")
                .replace(r"\_", "_")
                .replace('~', " ");
            md.push(format!("## {heading}"));
            md.push(String::new());
            md.push(clean.trim().to_string());
            md.push(String::new());
        }
    } else if !fallback_pdf_text.is_empty() {
        md.push("## Paper Full Text".to_string());
        md.push(String::new());
        md.push(fallback_pdf_text.trim().to_string());
        md.push(String::new());
    }

    if let Some(facts) = dossier.get("facts").and_then(Value::as_array) {
        let usable: Vec<&Value> = facts
            .iter()
            .filter(|f| {
                matches!(
                    f.get("status").and_then(Value::as_str),
                    Some("confirmed" | "sourced")
                )
            })
            .collect();
        if !usable.is_empty() {
            md.push("## Verified Quantitative Facts".to_string());
            md.push(String::new());
            for f in usable {
                let txt = f.get("text").and_then(Value::as_str).unwrap_or("");
                md.push(format!("- {txt}"));
            }
            md.push(String::new());
        }
    }
    if let Some(figs) = dossier.get("figures").and_then(Value::as_array) {
        if !figs.is_empty() {
            md.push("## Paper Figures".to_string());
            md.push(String::new());
            for (idx, fig) in figs.iter().enumerate() {
                let cap = fig.get("caption").and_then(Value::as_str).unwrap_or("");
                md.push(format!("Figure {}: {cap}", idx + 1));
            }
        }
    }
    format!("{}\n", md.join("\n").trim())
}
