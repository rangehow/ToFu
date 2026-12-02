//! Experiment source sealing, compute observation validation, experiment plan
//! gating, deterministic cell summarization, and dossier generation
//! (ports pure logic from `lib/longform/documents/experiment_source.py`,
//! `compute_backends.py`, `experiments.py`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{
    as_exact_i64, canonical_json_sorted, decode_strict_json, py_repr_str, py_repr_str_list,
    py_repr_value, sha256_hex, truncate_chars, StrictJsonOptions,
};
use crate::longform::latex_scan::{format_py_g, py_casefold};
use crate::longform::pipeline_recipe::{bib_entry, canonical_bib_key};
use crate::longform::types_rules::{numbers_in, stated_numbers};
use crate::research::observation_audit::{
    fsum, measured_outcome, normalize_decision_rule, paired_statistics, SEED_MAX_ITEMS,
    SEED_MIN_ITEMS,
};
use crate::zip_util::{build_deterministic_zip, ZipEntryOut};
use base64::Engine;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

pub const DIRECTION_FILE: &str = "direction.json";
pub const DIRECTION_SCHEMA: &str = "tofu.research-direction/v1";
pub const PLAN_FILE: &str = "plan.json";
pub const PREREGISTRATION_FILE: &str = "preregistration.json";
const SOURCE_DIR: &str = ".experiment-sources";
const S_IFREG: u32 = 0o100000;

/// URI path safe set matching Python `Path.as_uri()` (RFC 3986 path segment chars).
const PATH_URI_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b':');

fn re_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_]{0,47}$").unwrap())
}

fn re_py_block() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```(?:python)?\s*\n(.*?)```").unwrap())
}

fn re_non_word() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\W+").unwrap())
}

// ── Experiment source sealing (`experiment_source.py`) ──────────────────────

#[allow(clippy::too_many_arguments)]
pub fn bundle_experiment_source(
    actor_scope: &str,
    project_root: &str,
    code: &[u8],
    code_sha256: &str,
    plan: &Value,
    provider: &str,
    cell_name: &str,
    arm: &str,
    seed: &Value,
    attempt: &Value,
) -> ResearchResult<Value> {
    if sha256_hex(code) != code_sha256 {
        return Err(ResearchError::value_error(
            "Supplied code does not match audited code_sha256",
        ));
    }
    if !plan.is_object() {
        return Err(ResearchError::value_error(
            "Scientific plan must be a JSON object",
        ));
    }
    if provider.is_empty() || cell_name.is_empty() || arm.is_empty() {
        return Err(ResearchError::value_error(
            "provider, cell_name and arm must be nonempty strings",
        ));
    }
    let Some(seed_i) = as_exact_i64(seed) else {
        return Err(ResearchError::value_error(
            "seed must be an integer and attempt a positive integer",
        ));
    };
    let Some(attempt_i) = as_exact_i64(attempt).filter(|&a| a >= 1) else {
        return Err(ResearchError::value_error(
            "seed must be an integer and attempt a positive integer",
        ));
    };
    if project_root.is_empty() {
        return Err(ResearchError::value_error(
            "Explicit actor.project_root is required",
        ));
    }
    let root = Path::new(project_root);
    let has_parent_dir = root
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    if !root.is_absolute() || has_parent_dir {
        return Err(ResearchError::value_error(
            "project_root must be absolute without traversal",
        ));
    }
    // Normalized path string matching Python `str(Path(project_root))`
    let root_norm = normalize_posix_path_str(project_root);
    let plan_bytes = canonical_json_sorted(plan).into_bytes();
    let plan_sha = sha256_hex(&plan_bytes);
    let manifest = json!({
        "schema": "tofu.experiment-source/v1",
        "owner_scope": actor_scope,
        "project_root": root_norm,
        "provider": provider,
        "cell": {"name": cell_name, "arm": arm, "seed": seed_i},
        "attempt": attempt_i,
        "code_sha256": code_sha256,
        "scientific_plan_sha256": plan_sha,
    });
    let manifest_bytes = canonical_json_sorted(&manifest).into_bytes();

    let ext_attr = (S_IFREG | 0o444) << 16;
    let payload = build_deterministic_zip(&[
        ZipEntryOut {
            name: "experiment.py".into(),
            data: code.to_vec(),
            compress_deflate: false,
            create_system: 3,
            external_attr: ext_attr,
        },
        ZipEntryOut {
            name: "plan.json".into(),
            data: plan_bytes,
            compress_deflate: false,
            create_system: 3,
            external_attr: ext_attr,
        },
        ZipEntryOut {
            name: "manifest.json".into(),
            data: manifest_bytes,
            compress_deflate: false,
            create_system: 3,
            external_attr: ext_attr,
        },
    ])?;
    let digest = sha256_hex(&payload);
    let zip_path = if root_norm == "/" {
        format!("/{SOURCE_DIR}/{digest}.zip")
    } else {
        format!("{root_norm}/{SOURCE_DIR}/{digest}.zip")
    };
    let uri = format!(
        "file://{}",
        utf8_percent_encode(&zip_path, PATH_URI_ENCODE_SET)
    );
    let b64 = base64::engine::general_purpose::STANDARD.encode(&payload);
    Ok(json!({
        "payload_b64": b64,
        "source": {"uri": uri, "sha256": digest},
        "manifest": manifest,
    }))
}

fn normalize_posix_path_str(raw: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

// ── Compute backend validation (`compute_backends.py`) ──────────────────────

pub fn decode_result_json(payload: &str) -> ResearchResult<Value> {
    decode_strict_json(
        payload,
        StrictJsonOptions {
            reject_duplicate_keys: true,
            reject_nonfinite: true,
            max_depth: 512,
            dup_key_error: "Duplicate result JSON key",
            nonfinite_error: "Nonfinite result JSON value",
            depth_error: "Result JSON nesting depth exceeded",
        },
    )
}

pub fn same_json_value(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => {
            // Python distinguishes `type(1) is int` vs `type(1.0) is float`!
            let a_is_int = a.is_i64() || a.is_u64();
            let b_is_int = b.is_i64() || b.is_u64();
            if a_is_int != b_is_int {
                return false;
            }
            if a_is_int {
                a.as_i64() == b.as_i64() && a.as_u64() == b.as_u64()
            } else {
                a.as_f64() == b.as_f64()
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| same_json_value(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|rv| same_json_value(v, rv)))
        }
        _ => false,
    }
}

pub fn validate_observation(
    data: &Value,
    arm: &str,
    seed: i64,
    metric_names: &[String],
) -> ResearchResult<()> {
    let Some(obj) = data.as_object() else {
        return Err(ResearchError::value_error(
            "Collected arm/seed does not match sealed cell",
        ));
    };
    if obj.get("arm").and_then(Value::as_str) != Some(arm)
        || obj.get("seed").and_then(as_exact_i64) != Some(seed)
    {
        return Err(ResearchError::value_error(
            "Collected arm/seed does not match sealed cell",
        ));
    }
    let Some(metrics) = obj.get("metrics").and_then(Value::as_object) else {
        return Err(ResearchError::value_error(
            "Collected metrics do not match registered plan",
        ));
    };
    for name in metric_names {
        if !metrics.contains_key(name) {
            return Err(ResearchError::value_error(
                "Collected metrics do not match registered plan",
            ));
        }
    }
    for val in metrics.values() {
        let valid_num = match val {
            Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
            _ => false,
        };
        if !valid_num {
            return Err(ResearchError::value_error(
                "Collected metrics do not match registered plan",
            ));
        }
    }
    Ok(())
}

// ── Experiments (`lib/longform/documents/experiments.py`) ───────────────────

pub fn validate_direction(direction: &Value, path_display: &str) -> ResearchResult<Value> {
    let Some(obj) = direction.as_object() else {
        return Err(ResearchError::value_error(format!(
            "{path_display}: direction must be a JSON object"
        )));
    };
    let req = [
        "schema",
        "topic",
        "title",
        "hypothesis",
        "rationale",
        "related_work",
    ];
    let missing: Vec<String> = req
        .iter()
        .filter(|&&f| {
            matches!(obj.get(f), None | Some(Value::Null))
                || obj.get(f).and_then(Value::as_str) == Some("")
                || obj
                    .get(f)
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
        })
        .map(|s| s.to_string())
        .collect();
    if !missing.is_empty() {
        return Err(ResearchError::value_error(format!(
            "{path_display}: required direction fields missing: {}",
            py_repr_str_list(&missing)
        )));
    }
    let schema = obj.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema != DIRECTION_SCHEMA {
        return Err(ResearchError::value_error(format!(
            "{path_display}: schema {} is not {}",
            py_repr_str(schema),
            py_repr_str(DIRECTION_SCHEMA)
        )));
    }
    Ok(direction.clone())
}

#[allow(clippy::too_many_arguments)]
pub fn build_direction_from_research(
    research_payload: &Value,
    venue: &str,
    resolved_year: Option<i64>,
    paper_type: &str,
    idea_index: i64,
    writer_model: &str,
    judge_model: &str,
    project_lead: &str,
) -> ResearchResult<Value> {
    let Some(rp) = research_payload.as_object() else {
        return Err(ResearchError::value_error(
            "research_payload must be a JSON object",
        ));
    };
    let ideate = rp.get("ideate").and_then(Value::as_object);
    let survey = rp.get("survey").and_then(Value::as_object);
    let accepted = ideate
        .and_then(|i| i.get("accepted"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .or_else(|| rp.get("accepted").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    if accepted.is_empty() {
        return Err(ResearchError::value_error(
            "research output contains no accepted ideas",
        ));
    }
    if idea_index < 0 || (idea_index as usize) >= accepted.len() {
        return Err(ResearchError::value_error(format!(
            "idea_index {idea_index} out of range (0..{})",
            accepted.len() - 1
        )));
    }
    let idea = &accepted[idea_index as usize];
    let Some(io) = idea.as_object() else {
        return Err(ResearchError::value_error(
            "selected idea must be a JSON object",
        ));
    };
    let first_nonempty = |vals: &[Option<&Value>]| -> String {
        for v in vals {
            if let Some(s) = v.and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    return s.trim().to_string();
                }
            }
        }
        String::new()
    };
    let topic = first_nonempty(&[
        rp.get("direction"),
        rp.get("topic"),
        io.get("topic"),
        io.get("title"),
    ]);
    let title = first_nonempty(&[io.get("title")]).or_else_str(&topic);
    let hypothesis = first_nonempty(&[
        io.get("hypothesis"),
        io.get("core_hypothesis"),
        io.get("claim"),
        io.get("summary"),
    ]);
    let rationale = first_nonempty(&[
        io.get("rationale"),
        io.get("motivation"),
        io.get("gap"),
        io.get("mechanism"),
    ]);

    let mut raw_papers: Vec<Value> = Vec::new();
    for bucket in [
        io.get("related_work"),
        io.get("citations"),
        survey.and_then(|s| s.get("papers")),
        survey.and_then(|s| s.get("corpus")),
        rp.get("papers"),
        rp.get("corpus"),
    ] {
        if let Some(arr) = bucket.and_then(Value::as_array) {
            for item in arr {
                if item.is_object()
                    && (item
                        .get("title")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                        || item
                            .get("arxiv_id")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty()))
                {
                    raw_papers.push(item.clone());
                } else if let Some(s) = item.as_str() {
                    if !s.trim().is_empty() {
                        raw_papers.push(json!({"title": s.trim(), "year": ""}));
                    }
                }
            }
        }
    }

    let mut used_keys: HashSet<String> = HashSet::new();
    let mut seen_titles: HashSet<String> = HashSet::new();
    let mut related_work: Vec<Value> = Vec::new();
    let mut bib_entries: Vec<String> = Vec::new();
    for (idx, rec) in raw_papers.iter().enumerate() {
        let rec_title = rec.get("title").and_then(Value::as_str).unwrap_or("");
        let norm_title = py_casefold(re_non_word().replace_all(rec_title, " ").trim());
        if !norm_title.is_empty() && !seen_titles.insert(norm_title) {
            continue;
        }
        let key = canonical_bib_key(Some(rec), &mut used_keys, &format!("s{}", idx + 1));
        let entry_meta = json!({
            "bib_key": key,
            "title": rec_title.trim(),
            "authors": rec.get("authors").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!([])),
            "year": rec.get("year").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!("")),
            "arxiv_id": rec.get("arxiv_id").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!("")),
            "venue": rec.get("venue").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!("")),
        });
        if !rec_title.trim().is_empty() {
            bib_entries.push(bib_entry(&key, &entry_meta));
        }
        related_work.push(entry_meta);
    }

    let open_gaps = survey
        .and_then(|s| s.get("open_gaps"))
        .filter(|v| !v.is_null() && !matches!(v, Value::Array(a) if a.is_empty()))
        .or_else(|| rp.get("open_gaps"))
        .cloned()
        .unwrap_or_else(|| json!([]));

    if related_work.is_empty() {
        if let Some(arr) = open_gaps.as_array() {
            for g in arr.iter().take(5) {
                let txt = g
                    .get("title")
                    .or_else(|| g.get("gap"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| match g {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    });
                if !txt.is_empty() {
                    related_work.push(json!({"title": truncate_chars(&txt, 200)}));
                }
            }
        }
        if related_work.is_empty() {
            related_work.push(json!({"title": format!("Survey baseline for {topic}")}));
        }
    }

    if topic.is_empty() || title.is_empty() || hypothesis.is_empty() || rationale.is_empty() {
        return Err(ResearchError::value_error(
            "selected idea is missing one of required direction fields (topic, title, hypothesis, rationale)",
        ));
    }

    let experiment_sketch = io
        .get("experiment_plan")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| io.get("experiments").filter(|v| !v.is_null()))
        .cloned()
        .unwrap_or_else(|| json!(""));

    let direction_doc = json!({
        "schema": DIRECTION_SCHEMA,
        "topic": topic,
        "title": title,
        "hypothesis": hypothesis,
        "rationale": rationale,
        "related_work": related_work,
        "open_gaps": open_gaps,
        "experiment_sketch": experiment_sketch,
        "venue": venue,
        "paper_type": paper_type,
        "source_idea_index": idea_index,
    });

    let survey_md = first_nonempty(&[survey.and_then(|s| s.get("survey_md")), rp.get("survey_md")]);
    let mut gap_queries: Vec<String> = Vec::new();
    if let Some(arr) = open_gaps.as_array() {
        for g in arr.iter().take(3) {
            let txt = g
                .get("title")
                .or_else(|| g.get("gap"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| match g {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                });
            let t = txt.trim();
            if !t.is_empty() {
                gap_queries.push(truncate_chars(t, 160));
            }
        }
    }
    let mut brief = Map::new();
    brief.insert("type".into(), json!("paper"));
    brief.insert("title".into(), json!(title));
    brief.insert("topic".into(), json!(topic));
    brief.insert("venue".into(), json!(venue));
    brief.insert("paper_type".into(), json!(paper_type));
    brief.insert("project_lead".into(), json!(project_lead));
    brief.insert(
        "audience".into(),
        json!(format!(
            "{} reviewers and practitioners",
            venue.to_uppercase()
        )),
    );
    brief.insert(
        "goal".into(),
        json!(format!("Demonstrate and rigorously evaluate: {hypothesis}")),
    );
    brief.insert(
        "voice".into(),
        json!("direct, technical, calibrated; state measured results for tested settings"),
    );
    brief.insert("lang".into(), json!("en"));
    brief.insert("output_dir".into(), json!("delivered"));
    brief.insert("previous_pdf".into(), json!("initial_draft"));
    brief.insert("judge_model".into(), json!(judge_model));
    brief.insert(
        "novelty_queries".into(),
        if gap_queries.is_empty() {
            json!([title])
        } else {
            json!(gap_queries)
        },
    );
    if let Some(yr) = resolved_year {
        brief.insert("venue_year".into(), json!(yr));
    }
    if !writer_model.is_empty() {
        brief.insert("writer_model".into(), json!(writer_model));
    }

    Ok(json!({
        "direction_doc": direction_doc,
        "bib_text": bib_entries.join("\n"),
        "bib_entries": bib_entries.len(),
        "survey_md": survey_md,
        "brief": Value::Object(brief),
        "title": title,
    }))
}

trait StrFallback {
    fn or_else_str(self, fallback: &str) -> String;
}

impl StrFallback for String {
    fn or_else_str(self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.to_string()
        } else {
            self
        }
    }
}

pub fn plan_errors(plan: &Value, budget_seconds: Option<f64>) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(po) = plan.as_object() else {
        return vec!["plan must be a JSON object".to_string()];
    };
    for field in [
        "hypothesis",
        "null_hypothesis",
        "dataset",
        "arms",
        "comparison",
        "primary_metric",
        "seeds",
        "decision_rule",
        "expected_seconds_per_cell",
    ] {
        let missing = match po.get(field) {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.is_empty(),
            Some(Value::Array(a)) => a.is_empty(),
            Some(Value::Object(m)) => m.is_empty(),
            _ => false,
        };
        if missing {
            errors.push(format!("plan field {} is missing", py_repr_str(field)));
        }
    }
    if !errors.is_empty() {
        return errors;
    }

    let raw_arms = po
        .get("arms")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let arms: Vec<&Map<String, Value>> = raw_arms.iter().filter_map(Value::as_object).collect();
    let names: Vec<String> = arms
        .iter()
        .map(|a| {
            a.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        })
        .collect();
    let uniq_names: HashSet<&String> = names.iter().collect();
    if names.len() != raw_arms.len() || uniq_names.len() != names.len() {
        errors.push("arm names must be present and unique".to_string());
    }
    for name in &names {
        if !re_name().is_match(name) {
            errors.push(format!(
                "arm name {} must be an identifier",
                py_repr_str(name)
            ));
        }
    }
    let mut roles: HashMap<String, String> = HashMap::new();
    for a in &arms {
        let n = a
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let r = a
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        roles.insert(n, r);
    }
    let comp = po.get("comparison").and_then(Value::as_object);
    let comp_method = comp
        .and_then(|c| c.get("method"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let comp_base = comp
        .and_then(|c| c.get("baseline"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if roles.get(comp_method).map(String::as_str) != Some("method") {
        errors.push("comparison.method must name an arm whose role is method".to_string());
    }
    if roles.get(comp_base).map(String::as_str) != Some("baseline") {
        errors.push("comparison.baseline must name an arm whose role is baseline".to_string());
    }

    let mut metrics: Vec<&Value> = vec![&po["primary_metric"]];
    if let Some(sec) = po.get("secondary_metrics").and_then(Value::as_array) {
        for m in sec {
            metrics.push(m);
        }
    }
    let metric_names: Vec<String> = metrics
        .iter()
        .filter_map(|m| m.as_object())
        .map(|m| {
            m.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        })
        .collect();
    let uniq_m: HashSet<&String> = metric_names.iter().collect();
    if metric_names.len() != metrics.len() || uniq_m.len() != metric_names.len() {
        errors.push("metric names must be present and unique".to_string());
    }
    for name in &metric_names {
        if !re_name().is_match(name) {
            errors.push(format!(
                "metric name {} must be an identifier",
                py_repr_str(name)
            ));
        }
    }
    for m in &metrics {
        if let Some(mo) = m.as_object() {
            let dir = mo.get("direction").and_then(Value::as_str).unwrap_or("");
            if dir != "higher" && dir != "lower" {
                let mn = mo.get("name").cloned().unwrap_or(Value::Null);
                errors.push(format!(
                    "metric {}: direction must be higher or lower",
                    py_repr_value(&mn)
                ));
            }
        }
    }

    match normalize_decision_rule(&po["decision_rule"]) {
        Ok(rule) => {
            let rdir = rule.get("direction").and_then(Value::as_str);
            let pdir = po["primary_metric"]
                .get("direction")
                .and_then(Value::as_str);
            if rdir != pdir {
                errors.push(
                    "decision_rule.direction must equal the primary metric direction".to_string(),
                );
            }
        }
        Err(_) => {
            errors.push(
                "decision_rule must be exactly {direction, minimum_effect, uncertainty_multiplier} with finite numbers and a positive multiplier".to_string(),
            );
        }
    }

    let seeds = po.get("seeds").and_then(Value::as_array);
    let seeds_ok = seeds.is_some_and(|arr| {
        if !(SEED_MIN_ITEMS..=SEED_MAX_ITEMS).contains(&arr.len()) {
            return false;
        }
        let mut seen = HashSet::new();
        for s in arr {
            let Some(i) = as_exact_i64(s) else {
                return false;
            };
            if !seen.insert(i) {
                return false;
            }
        }
        true
    });
    if !seeds_ok {
        errors.push(format!(
            "seeds must be {SEED_MIN_ITEMS}-{SEED_MAX_ITEMS} distinct integers"
        ));
    }

    let per_cell = po.get("expected_seconds_per_cell").and_then(|v| {
        if v.is_boolean() {
            None
        } else {
            v.as_f64().filter(|f| f.is_finite())
        }
    });
    match per_cell {
        None => errors.push("expected_seconds_per_cell must be a positive number".to_string()),
        Some(pc) if pc <= 0.0 => {
            errors.push("expected_seconds_per_cell must be a positive number".to_string())
        }
        Some(pc) => {
            if let Some(bs) = budget_seconds.filter(|&b| b > 0.0) {
                if pc > bs {
                    let pc_disp = &po["expected_seconds_per_cell"];
                    errors.push(format!(
                        "one cell is expected to take {pc_disp}s, over the {bs:.0}s compute budget"
                    ));
                }
            }
        }
    }

    errors
}

pub fn python_block(content: &str) -> String {
    let body = re_py_block()
        .captures(content)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .unwrap_or(content);
    format!("{}\n", body.trim())
}

fn sig4(value: f64) -> f64 {
    format_py_g(value, 4).parse::<f64>().unwrap_or(value)
}

fn fmt_json_num(v: &Value) -> String {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(f) = n.as_f64() {
                crate::json_util::format_python_float(f)
            } else {
                n.to_string()
            }
        }
        other => other.to_string(),
    }
}

fn cell_name(arm: &str, seed: i64) -> String {
    format!("{arm}__s{seed}")
}

pub fn summarize_cells(plan: &Value, cells: &Map<String, Value>) -> ResearchResult<Value> {
    let po = plan
        .as_object()
        .ok_or_else(|| ResearchError::value_error("plan must be an object"))?;
    let mut metrics: Vec<&Value> = vec![&po["primary_metric"]];
    if let Some(sec) = po.get("secondary_metrics").and_then(Value::as_array) {
        for m in sec {
            metrics.push(m);
        }
    }
    let seeds: Vec<i64> = po
        .get("seeds")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(as_exact_i64).collect())
        .unwrap_or_default();
    let plan_arms = po
        .get("arms")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut arms_out = Map::new();
    for arm in plan_arms {
        let name = arm.get("name").and_then(Value::as_str).unwrap_or("");
        let role = arm.get("role").and_then(Value::as_str).unwrap_or("");
        let desc = arm.get("description").and_then(Value::as_str).unwrap_or("");
        let mut per_metric = Map::new();
        for metric in &metrics {
            let mname = metric.get("name").and_then(Value::as_str).unwrap_or("");
            let values: Vec<f64> = seeds
                .iter()
                .filter_map(|&s| {
                    cells
                        .get(&cell_name(name, s))
                        .and_then(|c| c.pointer(&format!("/metrics/{mname}")))
                        .and_then(Value::as_f64)
                })
                .collect();
            if values.is_empty() {
                continue;
            }
            let mean = fsum(&values).unwrap_or(0.0) / (values.len() as f64);
            let std = if values.len() > 1 {
                let sq: Vec<f64> = values.iter().map(|&v| (v - mean).powi(2)).collect();
                (fsum(&sq).unwrap_or(0.0) / ((values.len() - 1) as f64)).sqrt()
            } else {
                0.0
            };
            let min_v = values.iter().copied().fold(f64::INFINITY, f64::min);
            let max_v = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            per_metric.insert(
                mname.to_string(),
                json!({
                    "mean": sig4(mean),
                    "std": sig4(std),
                    "n": values.len(),
                    "min": sig4(min_v),
                    "max": sig4(max_v),
                }),
            );
        }
        arms_out.insert(
            name.to_string(),
            json!({
                "role": role,
                "description": desc,
                "metrics": per_metric,
            }),
        );
    }

    let method = plan
        .pointer("/comparison/method")
        .and_then(Value::as_str)
        .unwrap_or("");
    let baseline = plan
        .pointer("/comparison/baseline")
        .and_then(Value::as_str)
        .unwrap_or("");
    let primary_metric_name = plan
        .pointer("/primary_metric/name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rule = &po["decision_rule"];
    let rule_dir = rule
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("higher");
    let rule_min_eff = rule
        .get("minimum_effect")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let rule_mult = rule
        .get("uncertainty_multiplier")
        .and_then(Value::as_f64)
        .unwrap_or(2.0);

    let mut comparisons: Vec<Value> = Vec::new();
    for arm in plan_arms {
        let aname = arm.get("name").and_then(Value::as_str).unwrap_or("");
        if aname == method {
            continue;
        }
        for metric in &metrics {
            let mname = metric.get("name").and_then(Value::as_str).unwrap_or("");
            let mdir = metric
                .get("direction")
                .and_then(Value::as_str)
                .unwrap_or("higher");
            let paired_seeds: Vec<i64> = seeds
                .iter()
                .copied()
                .filter(|&s| {
                    cells.contains_key(&cell_name(method, s))
                        && cells.contains_key(&cell_name(aname, s))
                })
                .collect();
            let prereg = aname == baseline && mname == primary_metric_name;
            let mut row = Map::new();
            row.insert("method".into(), json!(method));
            row.insert("baseline".into(), json!(aname));
            row.insert("metric".into(), json!(mname));
            row.insert("direction".into(), json!(mdir));
            row.insert("seeds".into(), json!(paired_seeds));
            row.insert("n".into(), json!(paired_seeds.len()));
            row.insert("preregistered".into(), json!(prereg));

            let m_vals: Vec<f64> = paired_seeds
                .iter()
                .filter_map(|&s| {
                    cells
                        .get(&cell_name(method, s))
                        .and_then(|c| c.pointer(&format!("/metrics/{mname}")))
                        .and_then(Value::as_f64)
                })
                .collect();
            let b_vals: Vec<f64> = paired_seeds
                .iter()
                .filter_map(|&s| {
                    cells
                        .get(&cell_name(aname, s))
                        .and_then(|c| c.pointer(&format!("/metrics/{mname}")))
                        .and_then(Value::as_f64)
                })
                .collect();

            let m_val_json: Vec<Value> = m_vals.iter().map(|&v| json!(v)).collect();
            let b_val_json: Vec<Value> = b_vals.iter().map(|&v| json!(v)).collect();

            match paired_statistics(&m_val_json, &b_val_json) {
                Err(_) => {
                    row.insert("mean_difference".into(), Value::Null);
                    row.insert("standard_error".into(), Value::Null);
                    row.insert("outcome".into(), json!("inconclusive"));
                }
                Ok((mean, se)) => {
                    let diffs: Vec<f64> = m_vals
                        .iter()
                        .zip(b_vals.iter())
                        .map(|(m, b)| m - b)
                        .collect();
                    let sign = if mdir == "higher" { 1.0 } else { -1.0 };
                    let mut ordered = diffs.clone();
                    ordered.sort_by(|a, b| a.total_cmp(b));
                    let mid = ordered.len() / 2;
                    let median = if ordered.len() % 2 == 1 {
                        ordered[mid]
                    } else {
                        (ordered[mid - 1] + ordered[mid]) / 2.0
                    };
                    let mut largest_idx = 0usize;
                    for (i, &d) in diffs.iter().enumerate() {
                        if d.abs() > diffs[largest_idx].abs() {
                            largest_idx = i;
                        }
                    }
                    let largest = diffs[largest_idx];
                    let largest_seed = paired_seeds[largest_idx];
                    let better_seeds = diffs.iter().filter(|&&v| sign * v > 0.0).count();
                    let per_seed: Vec<f64> = diffs.iter().map(|&v| sig4(v)).collect();

                    row.insert("mean_difference".into(), json!(sig4(mean)));
                    row.insert("standard_error".into(), json!(sig4(se)));
                    row.insert("median_difference".into(), json!(sig4(median)));
                    row.insert("largest_seed_difference".into(), json!(sig4(largest)));
                    row.insert("largest_seed".into(), json!(largest_seed));
                    row.insert("per_seed_differences".into(), json!(per_seed));
                    row.insert("method_better_seeds".into(), json!(better_seeds));
                    if prereg {
                        let outcome = measured_outcome(mean, se, rule);
                        row.insert("outcome".into(), json!(outcome));
                    }
                }
            }
            comparisons.push(Value::Object(row));
        }
    }

    let primary = comparisons
        .iter()
        .find(|r| r.get("preregistered").and_then(Value::as_bool) == Some(true))
        .ok_or_else(|| ResearchError::value_error("no preregistered comparison found"))?;
    let p_mean = primary.get("mean_difference").and_then(Value::as_f64);
    let p_se = primary.get("standard_error").and_then(Value::as_f64);
    let oriented = p_mean.map(|md| if rule_dir == "higher" { md } else { -md });
    let decision = json!({
        "outcome": primary.get("outcome").cloned().unwrap_or_else(|| json!("inconclusive")),
        "method": method,
        "baseline": baseline,
        "metric": primary_metric_name,
        "minimum_effect": rule.get("minimum_effect").cloned().unwrap_or_else(|| json!(rule_min_eff)),
        "uncertainty_multiplier": rule.get("uncertainty_multiplier").cloned().unwrap_or_else(|| json!(rule_mult)),
        "direction": rule_dir,
        "n_seeds": primary.get("n").cloned().unwrap_or_else(|| json!(0)),
        "mean_difference": primary.get("mean_difference").cloned().unwrap_or(Value::Null),
        "standard_error": primary.get("standard_error").cloned().unwrap_or(Value::Null),
        "improvement": oriented.map(|o| json!(sig4(o))).unwrap_or(Value::Null),
        "improvement_lower": match (oriented, p_se) {
            (Some(o), Some(se)) => json!(sig4(o - rule_mult * se)),
            _ => Value::Null,
        },
        "improvement_upper": match (oriented, p_se) {
            (Some(o), Some(se)) => json!(sig4(o + rule_mult * se)),
            _ => Value::Null,
        },
    });
    Ok(json!({
        "schema": "tofu.experiment-summary/v1",
        "hypothesis": po["hypothesis"],
        "dataset": po["dataset"],
        "n_seeds": seeds.len(),
        "seeds": po["seeds"],
        "n_arms": plan_arms.len(),
        "arms": arms_out,
        "comparisons": comparisons,
        "decision": decision,
    }))
}

fn words_underscores(name: &str) -> String {
    name.replace('_', " ")
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str().to_lowercase()),
        None => String::new(),
    }
}

pub fn dossier_from_summary(
    plan: &Value,
    summary: &Value,
    summary_path: &str,
    figure: &str,
    bib: &str,
    plan_path: &str,
    prereg_path: &str,
) -> ResearchResult<Value> {
    let src = json!({"path": summary_path});
    let d = summary
        .get("decision")
        .and_then(Value::as_object)
        .ok_or_else(|| ResearchError::key_error("'decision'"))?;
    let primary = d.get("metric").and_then(Value::as_str).unwrap_or("");
    let method = d.get("method").and_then(Value::as_str).unwrap_or("");
    let baseline = d.get("baseline").and_then(Value::as_str).unwrap_or("");
    let outcome = d
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("inconclusive");
    let ds_name = summary
        .pointer("/dataset/name")
        .and_then(Value::as_str)
        .unwrap_or("None");
    let ds_desc = summary
        .pointer("/dataset/description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let arms_map = summary
        .get("arms")
        .and_then(Value::as_object)
        .ok_or_else(|| ResearchError::key_error("'arms'"))?;
    let arm_names_text = arms_map
        .keys()
        .map(|a| words_underscores(a))
        .collect::<Vec<_>>()
        .join(", ");
    let n_seeds = summary.get("n_seeds").and_then(Value::as_i64).unwrap_or(0);

    let mut facts: Vec<Value> = vec![
        json!({
            "id": "setup",
            "kind": "background",
            "status": "sourced",
            "source": src,
            "text": format!(
                "Dataset: {ds_name} ({ds_desc}). Arms compared: {arm_names_text}; {n_seeds} seeds per arm, paired by seed."
            ),
        }),
        json!({
            "id": "preregistration",
            "kind": "background",
            "status": "sourced",
            "source": {"path": [prereg_path, summary_path]},
            "text": format!(
                "The plan and its success criterion were registered, with the plan's SHA-256 digest and time, before the first run: {} is supported over {} when its paired mean improvement in {} minus {} standard errors exceeds {}, and refuted when the improvement plus that margin is below {}.",
                words_underscores(method),
                words_underscores(baseline),
                words_underscores(primary),
                fmt_json_num(&d["uncertainty_multiplier"]),
                fmt_json_num(&d["minimum_effect"]),
                fmt_json_num(&d["minimum_effect"]),
            ),
        }),
    ];

    if let Some(plan_arms) = plan.get("arms").and_then(Value::as_array) {
        for arm in plan_arms {
            let an = arm.get("name").and_then(Value::as_str).unwrap_or("");
            let role = arm.get("role").and_then(Value::as_str).unwrap_or("");
            let desc = arm.get("description").and_then(Value::as_str).unwrap_or("");
            facts.push(json!({
                "id": format!("method-{an}"),
                "kind": "background",
                "status": "sourced",
                "source": {"path": plan_path},
                "text": format!("{} ({role}): {desc}", words_underscores(an)),
            }));
        }
    }

    for (arm, row) in arms_map {
        let role = row.get("role").and_then(Value::as_str).unwrap_or("");
        let stats = row
            .get("metrics")
            .and_then(Value::as_object)
            .map(|mm| {
                mm.iter()
                    .map(|(m, v)| {
                        format!(
                            "{} {} (std {}, n {})",
                            words_underscores(m),
                            fmt_json_num(&v["mean"]),
                            fmt_json_num(&v["std"]),
                            v.get("n").and_then(Value::as_i64).unwrap_or(0)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        facts.push(json!({
            "id": format!("result-{arm}"),
            "kind": "result",
            "status": "sourced",
            "source": src,
            "text": format!("{} ({role}): {stats}.", words_underscores(arm)),
        }));
    }

    let comparisons = summary
        .get("comparisons")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut primary_id: Option<String> = None;
    for (index, row) in comparisons.iter().enumerate() {
        if row.get("mean_difference").is_none_or(Value::is_null) {
            continue;
        }
        let fact_id = format!("comparison-{}", index + 1);
        let prereg = row
            .get("preregistered")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if prereg && primary_id.is_none() {
            primary_id = Some(fact_id.clone());
        }
        let r_method = row.get("method").and_then(Value::as_str).unwrap_or("");
        let r_base = row.get("baseline").and_then(Value::as_str).unwrap_or("");
        let r_metric = row.get("metric").and_then(Value::as_str).unwrap_or("");
        let r_dir = row.get("direction").and_then(Value::as_str).unwrap_or("");
        let r_n = row.get("n").and_then(Value::as_i64).unwrap_or(0);
        let r_lseed = row.get("largest_seed").and_then(Value::as_i64).unwrap_or(0);
        let r_better = row
            .get("method_better_seeds")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let suffix = if prereg {
            " (pre-registered comparison)."
        } else {
            " (exploratory)."
        };
        facts.push(json!({
            "id": fact_id,
            "kind": "result",
            "status": "sourced",
            "source": src,
            "text": format!(
                "{} minus {} in {} ({r_dir} is better), paired over {r_n} seeds: mean difference {}, standard error {}, median {}, largest single-seed difference {} (seed {r_lseed}); {} is better on {r_better} of {r_n} seeds{suffix}",
                words_underscores(r_method),
                words_underscores(r_base),
                words_underscores(r_metric),
                fmt_json_num(&row["mean_difference"]),
                fmt_json_num(&row["standard_error"]),
                fmt_json_num(&row["median_difference"]),
                fmt_json_num(&row["largest_seed_difference"]),
                words_underscores(r_method),
            ),
        }));
    }

    let verdict = match outcome {
        "supported" => format!(
            "The pre-registered hypothesis is supported: {} improves {} over {} by {} (margin {} to {}), above the pre-registered minimum effect {}.",
            words_underscores(method),
            words_underscores(primary),
            words_underscores(baseline),
            fmt_json_num(&d["improvement"]),
            fmt_json_num(&d["improvement_lower"]),
            fmt_json_num(&d["improvement_upper"]),
            fmt_json_num(&d["minimum_effect"]),
        ),
        "refuted" => format!(
            "The pre-registered hypothesis is refuted: {} does not improve {} over {} by the pre-registered minimum effect {}; its improvement is {} (margin {} to {}).",
            words_underscores(method),
            words_underscores(primary),
            words_underscores(baseline),
            fmt_json_num(&d["minimum_effect"]),
            fmt_json_num(&d["improvement"]),
            fmt_json_num(&d["improvement_lower"]),
            fmt_json_num(&d["improvement_upper"]),
        ),
        _ => {
            let tail = if !d.get("improvement").is_none_or(Value::is_null) {
                format!(
                    "is {} (margin {} to {}), which straddles the minimum effect {}.",
                    fmt_json_num(&d["improvement"]),
                    fmt_json_num(&d["improvement_lower"]),
                    fmt_json_num(&d["improvement_upper"]),
                    fmt_json_num(&d["minimum_effect"]),
                )
            } else {
                "could not be measured.".to_string()
            };
            format!(
                "The pre-registered comparison is inconclusive: the improvement of {} over {} in {} {tail}",
                words_underscores(method),
                words_underscores(baseline),
                words_underscores(primary),
            )
        }
    };
    let outcome_ev: Vec<Value> = match &primary_id {
        Some(pid) => vec![json!(pid), json!("fig:main")],
        None => Vec::new(),
    };
    facts.push(json!({
        "id": "outcome",
        "kind": "claim",
        "status": "sourced",
        "source": src,
        "text": verdict,
        "evidence": outcome_ev,
    }));
    let mut contrib_ev = vec![json!("preregistration"), json!("setup")];
    if let Some(pid) = &primary_id {
        contrib_ev.push(json!(pid));
    }
    let hyp = summary
        .get("hypothesis")
        .and_then(Value::as_str)
        .unwrap_or("");
    facts.push(json!({
        "id": "contribution",
        "kind": "contribution",
        "status": "sourced",
        "source": src,
        "text": format!("A pre-registered, seed-paired test of the hypothesis: {hyp} Outcome: {outcome}."),
        "evidence": contrib_ev,
    }));

    let supports: Vec<Value> = primary_id.into_iter().map(Value::String).collect();
    let dir_s = d.get("direction").and_then(Value::as_str).unwrap_or("");
    Ok(json!({
        "bib": bib,
        "facts": facts,
        "figures": [{
            "label": "fig:main",
            "file": figure,
            "caption": format!(
                "{} per arm ({dir_s} is better): circles are means over {n_seeds} seeds with one standard deviation, small dots individual seeds; the two pre-registered arms are in blue.",
                capitalize_first(&words_underscores(primary)),
            ),
            "supports": supports,
        }],
    }))
}

pub fn gate_dossier_checks(run_dir: &Path, dossier: &Value, brief_present: bool) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(facts) = dossier.get("facts").and_then(Value::as_array) {
        for fact in facts {
            let fid = fact.get("id").and_then(Value::as_str).unwrap_or("");
            let text = fact.get("text").and_then(Value::as_str).unwrap_or("");
            let path_val = fact.pointer("/source/path");
            let paths: Vec<String> = match path_val {
                Some(Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect(),
                Some(Value::String(s)) => vec![s.clone()],
                _ => Vec::new(),
            };
            let source_text = paths
                .iter()
                .map(|p| std::fs::read_to_string(run_dir.join(p)).unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n");
            let stated: HashSet<String> = stated_numbers(text).into_iter().collect();
            let in_src: HashSet<String> = numbers_in(&source_text).into_iter().collect();
            let mut missing: Vec<String> = stated.difference(&in_src).cloned().collect();
            missing.sort();
            if !missing.is_empty() {
                errors.push(format!(
                    "fact {fid} states {} absent from {}",
                    py_repr_str_list(&missing),
                    py_repr_str_list(&paths)
                ));
            }
        }
    }
    let bib = dossier.get("bib");
    let bib_str = match bib {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "None".to_string(),
        Some(other) => other.to_string(),
    };
    if !run_dir.join(&bib_str).is_file() {
        let bib_repr = bib.map(py_repr_value).unwrap_or_else(|| "None".to_string());
        errors.push(format!(
            "bibliography {bib_repr} is missing from the run directory"
        ));
    }
    if !brief_present {
        errors.push("document_brief.json is missing (pass brief defaults or write it)".to_string());
    }
    errors
}
