//! Pure-Rust stage logic for `lib/longform/documents/pipeline.py`.
//!
//! Owns intake gate/finalization, dossier loading & hashing, evidence/novelty/outline/draft/
//! critique/revise/render/blind/deliver prompt builders, deterministic gates, edit checks,
//! provenance auditing, manifest assembly, and checkpoint input-version hashing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{
    canonical_digest, py_repr_str, py_repr_str_list, py_repr_value, python_json_dumps_default,
    sha256_hex,
};
use crate::longform::{
    appendix, existing_draft, pipeline_recipe, provenance, types_rules, venue,
};

pub const STAGE_NAMES: &[&str] = &[
    "intake", "dossier", "evidence", "novelty", "outline", "draft", "critique", "revise",
    "render", "blind", "deliver",
];

const USABLE_STATUSES: &[&str] = &["confirmed", "sourced"];
const SUPPORTED_STRENGTHS: &[&str] = &["strong", "moderate"];
const NOVELTY_YEARS: &[i64] = &[2025, 2026];
const TEXT_SOURCE_SUFFIXES: &[&str] = &[
    ".csv", ".json", ".jsonl", ".md", ".txt", ".tex", ".log", ".tsv", ".yaml", ".yml",
];
const BIBLIOGRAPHY_SUFFIXES: &[&str] = &[".bib", ".bbl", ".bst"];
const BRIEF_FIELDS: &[&str] = &[
    "type",
    "title",
    "audience",
    "goal",
    "voice",
    "lang",
    "judge_model",
    "output_dir",
];
const PAPER_FIELDS: &[&str] = &["venue", "project_lead", "topic"];
const COPY_EDIT_ROLES: &[&str] = &["final", "camera_ready"];

fn role_stage(role: &str) -> &'static str {
    match role {
        "rebuttal" => "rebuttal",
        "camera_ready" => "camera_ready",
        _ => "submission",
    }
}

fn paper_section_craft(sid: &str) -> &'static str {
    match sid {
        "abstract" => {
            "Section craft (Abstract): 150-220 words in one tight paragraph. Move cleanly \
             from problem -> specific mechanism -> exact quantitative outcomes (attributing \
             each metric strictly to the exact variant that achieved it, never blending \
             distinct variants) -> tested scope."
        }
        "introduction" => {
            "Section craft (Introduction): Paragraph 1 MUST state the problem, why current \
             approaches fall short, and our concrete mechanism/contribution. Name the closest \
             prior works explicitly by author/method with \\citep{...} and state the exact \
             delta. End with concise numbered contributions pointing to exact sections/figures/\
             tables. Do not repeat the same numerical result verbatim across adjacent sentences."
        }
        "related_work" => {
            "Section craft (Related Work): Group works thematically into 2-3 subsections or \
             bold paragraph headers. For every positioned recent work, name its authors/method \
             with \\citep{...}, state what it does, and contrast cleanly with our mechanism \
             without repeating the full results table."
        }
        "method" => {
            "Section craft (Method): Introduce notation before first use and keep symbols \
             consistent with the outline notation ledger. Present the mathematical update rule \
             or algorithmic criterion cleanly (with numbered equations where appropriate), \
             derive the memory/compute accounting strictly from verified facts, and never \
             invent unverified hyperparameters or complexity claims."
        }
        "experiments" => {
            "Section craft (Experiments): State setup and baselines clearly, include a compact \
             booktabs main results table (\\toprule, \\midrule, \\bottomrule) whose \\caption \
             states the key quantitative takeaway rather than merely listing column names, \
             interpret every placed figure explicitly via Figure~\\ref{...}, and attribute \
             each metric accurately to the exact method variant tested."
        }
        "conclusion" => {
            "Section craft (Conclusion): Synthesize the mechanism, empirical takeaway, and \
             implications in 1-2 tight paragraphs without copy-pasting the abstract verbatim \
             or conflating baseline and proposed-method metrics."
        }
        "limitations" => {
            "Section craft (Limitations): State concrete scientific boundaries (model scales, \
             datasets, tasks, or precision regimes not yet evaluated) in direct scholarly prose."
        }
        _ => "",
    }
}

fn checklist_section_hints(rule: &str) -> &'static [&'static str] {
    match rule {
        "paper.story" => &["introduction"],
        "paper.real-novelty" => &["introduction", "related_work"],
        "paper.style.intro-findings-first-person" => &["introduction"],
        "paper.style.caption-takeaway" => &["experiments"],
        "paper.style.concrete-title" => &["abstract", "introduction"],
        _ => &[],
    }
}

fn has_suffix(rel: &str, suffixes: &[&str]) -> bool {
    let lower = Path::new(rel)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    suffixes.iter().any(|s| *s == lower)
}

fn has_exact_suffix(rel: &str, suffixes: &[&str]) -> bool {
    let ext = Path::new(rel)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    suffixes.iter().any(|s| *s == ext)
}

fn val_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn str_display_opt(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => py_repr_value(other),
    }
}

fn feedback_block(errors: &[String]) -> String {
    if errors.is_empty() {
        return String::new();
    }
    let mut out =
        String::from("\n\nYour previous attempt was rejected by the gate. Fix every item:\n");
    for (idx, item) in errors.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("- ");
        out.push_str(item);
    }
    out
}

fn usable_facts_from_dossier(dossier: &Value) -> Vec<&Value> {
    dossier
        .get("facts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|f| {
                    let st = str_field(f, "status");
                    USABLE_STATUSES.contains(&st)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn expand_reading(text: &str, draft_mode: bool, draft_macros: Option<&Value>) -> String {
    if !draft_mode {
        return text.to_string();
    }
    match draft_macros {
        Some(m) => existing_draft::expand_macros(text, m),
        None => text.to_string(),
    }
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = fs::read_dir(dir) {
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                collect_files_recursive(&p, out);
            } else if p.is_file() {
                out.push(p);
            }
        }
    }
}

fn file_sha256(path: &Path) -> ResearchResult<String> {
    let bytes = fs::read(path)
        .map_err(|e| ResearchError::runtime_error(format!("failed to read {}: {e}", path.display())))?;
    Ok(sha256_hex(&bytes))
}

fn nonword_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\W+").unwrap())
}

fn usepackage_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\usepackage(?:\[[^\]]*\])?\{([^}]*)\}").unwrap())
}

fn cite_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\cite[a-z]*\*?(?:\[[^\]]*\])*\{([^}]*)\}").unwrap())
}

// ── 1. Intake ───────────────────────────────────────────────────────────────

pub fn copy_non_venue_kit(
    paper_dir: &Path,
    kit_dir: &Path,
    brief: &Value,
    fetched_at: f64,
) -> ResearchResult<Value> {
    let template_dir = str_field(brief, "template_dir");
    let source = paper_dir.join(template_dir);
    fs::create_dir_all(kit_dir)
        .map_err(|e| ResearchError::runtime_error(format!("mkdir kit_dir failed: {e}")))?;
    let mut files = Map::new();
    if source.is_dir() {
        if let Ok(rd) = fs::read_dir(&source) {
            let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
            entries.sort();
            for path in entries {
                if path.is_file() {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        let data = fs::read(&path).map_err(|e| {
                            ResearchError::runtime_error(format!("read template file failed: {e}"))
                        })?;
                        fs::write(kit_dir.join(name), &data).map_err(|e| {
                            ResearchError::runtime_error(format!("copy template file failed: {e}"))
                        })?;
                        files.insert(name.to_string(), Value::String(sha256_hex(&data)));
                    }
                }
            }
        }
    }
    let engine = brief
        .get("engine")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("xelatex");
    Ok(json!({
        "source_url": source.to_string_lossy().to_string(),
        "files": Value::Object(files),
        "engine": engine,
        "fetched_at": fetched_at,
        "preamble": "",
        "bibstyle": "",
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn intake_finalize(
    brief: &Value,
    kit: &Value,
    owner_directives: &Value,
    portfolio: &Value,
    run_started: f64,
    draft: Option<&Value>,
    doc_type_name: &str,
    data_rules: Option<&Value>,
) -> ResearchResult<Value> {
    let rules_vec = types_rules::rules_for_type(doc_type_name, data_rules)?;
    let rule_ids: Vec<Value> = rules_vec
        .iter()
        .filter_map(|r| r.get("id").cloned())
        .collect();
    let artifact = json!({
        "brief": brief,
        "kit": kit,
        "owner_directives": owner_directives,
        "portfolio": portfolio,
        "rules": rule_ids,
        "run_started": run_started,
        "draft": draft.cloned().unwrap_or(Value::Null),
    });

    let draft_label_suffix = match kit.get("draft_label").and_then(Value::as_str) {
        Some(lbl) if !lbl.is_empty() => format!(" **{lbl}**"),
        _ => String::new(),
    };
    let writer_str = brief
        .get("writer_model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("routing default");
    let judge_str = str_display_opt(brief.get("judge_model"));
    let draft_line = match draft {
        Some(d) if !d.is_null() => {
            let main = str_display_opt(d.get("main"));
            let file_count = d.get("files").and_then(Value::as_object).map_or(0, |m| m.len());
            let stale = d
                .get("stale_template_files")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .map(|a| {
                    let s: Vec<String> = a
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect();
                    py_repr_str_list(&s)
                })
                .unwrap_or_else(|| "none".to_string());
            format!(
                "- existing draft: {main} ({file_count} files; outdated template files replaced in the build: {stale})"
            )
        }
        _ => "- mode: write from the dossier".to_string(),
    };
    let dir_items_len = owner_directives
        .get("items")
        .and_then(Value::as_array)
        .map_or(0, |a| a.len());
    let dir_reason = str_field(owner_directives, "reason");
    let dir_suffix = if !dir_reason.is_empty() {
        format!(" ({dir_reason})")
    } else {
        String::new()
    };

    let md_lines = [
        "# Intake".to_string(),
        String::new(),
        format!("- type: {}", str_display_opt(brief.get("type"))),
        format!(
            "- template: {}{} {} sha256 {} (page limit {}, {}){}",
            str_field(kit, "refused"),
            str_field(kit, "conference"),
            str_display_opt(kit.get("source_url")),
            str_field(kit, "archive_sha256"),
            str_display_opt(kit.get("page_limit")),
            str_field(kit, "anonymity"),
            draft_label_suffix
        ),
        format!("- writer: {writer_str}; judge: {judge_str}"),
        draft_line,
        format!("- owner directives applied: {dir_items_len}{dir_suffix}"),
    ];
    let markdown = format!("{}\n", md_lines.join("\n"));
    Ok(json!({ "artifact": artifact, "markdown": markdown }))
}

pub fn gate_intake(
    paper_dir: &Path,
    workdir: &Path,
    art: &Value,
    catalogue: &Value,
) -> Vec<String> {
    let brief = art.get("brief").unwrap_or(&Value::Null);
    let mut errors: Vec<String> = Vec::new();
    for field in BRIEF_FIELDS {
        let missing = match brief.get(*field) {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.is_empty(),
            _ => false,
        };
        if missing {
            errors.push(format!("brief field {} is missing", py_repr_str(field)));
        }
    }
    let type_name = str_field(brief, "type");
    let doc_type = match types_rules::get_document_type(type_name) {
        Ok(dt) => dt,
        Err(exc) => {
            errors.push(exc.message);
            return errors;
        }
    };
    let needs_venue = doc_type
        .get("needs_venue")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let doc_name = str_field(&doc_type, "name");

    if val_truthy(brief.get("writer_model")) && brief.get("writer_model") == brief.get("judge_model")
    {
        errors.push("the judge must be a different model from the writer".to_string());
    }
    let kit = art.get("kit").unwrap_or(&Value::Null);
    let kit_limit = kit.get("page_limit").and_then(Value::as_i64);
    let brief_limit_val = brief.get("page_limit");
    if let Some(lim) = brief_limit_val.filter(|v| !v.is_null()) {
        let valid_int = match lim {
            Value::Number(n) => n.as_i64().filter(|i| *i >= 1),
            Value::Bool(b) => if *b { Some(1) } else { None },
            _ => None,
        };
        match valid_int {
            None => errors.push("page_limit must be a positive integer".to_string()),
            Some(l) => {
                if let Some(kl) = kit_limit.filter(|kl| *kl > 0) {
                    if l > kl {
                        errors.push(format!(
                            "page_limit {} exceeds the venue's body limit {} ({})",
                            l,
                            kl,
                            str_display_opt(kit.get("page_limit_source"))
                        ));
                    }
                }
            }
        }
    } else if !kit_limit.is_some_and(|kl| kl > 0) {
        errors.push("page_limit is missing and the template declares none".to_string());
    }

    let draft = art.get("draft").filter(|v| val_truthy(Some(*v)));
    if let Some(d) = draft {
        let main = str_field(d, "main");
        if main.contains('/') {
            errors.push(format!(
                "draft main {} must sit at the top of the paper directory; run the pipeline on the directory that holds it",
                py_repr_str(main)
            ));
        } else if !workdir.join("source").join(main).is_file() {
            errors.push(format!(
                "existing draft main file {} not found",
                py_repr_str(main)
            ));
        }
        let pdf = str_field(d, "pdf");
        if !pdf.is_empty() && !paper_dir.join(pdf).is_file() {
            errors.push(format!("previous version {} not found", py_repr_str(pdf)));
        }
    } else {
        let prev_spec = str_field(brief, "previous_pdf");
        if prev_spec != "initial_draft" {
            let previous = paper_dir.join(prev_spec);
            if prev_spec.is_empty() || !previous.is_file() {
                errors.push(format!(
                    "previous version {} not found; the blind A/B needs it",
                    py_repr_value(brief.get("previous_pdf").unwrap_or(&Value::Null))
                ));
            }
        }
    }

    if needs_venue && val_truthy(kit.get("refused")) {
        for field in PAPER_FIELDS {
            if !val_truthy(brief.get(*field)) {
                errors.push(format!(
                    "paper brief field {} is missing",
                    py_repr_str(field)
                ));
            }
        }
        errors.push(format!(
            "paper.official-template: {}",
            str_display_opt(kit.get("refused"))
        ));
        return errors;
    }

    if needs_venue {
        for field in PAPER_FIELDS {
            if !val_truthy(brief.get(*field)) {
                errors.push(format!(
                    "paper brief field {} is missing",
                    py_repr_str(field)
                ));
            }
        }
        if let Some(fails) = art
            .get("portfolio")
            .and_then(|p| p.get("failures"))
            .and_then(Value::as_array)
        {
            for item in fails {
                if let Some(s) = item.as_str() {
                    errors.push(s.to_string());
                }
            }
        }
        errors.extend(pipeline_recipe::freshness_errors(kit));
        let role = str_field(brief, "role");
        if val_truthy(kit.get("draft_label")) && COPY_EDIT_ROLES.contains(&role) {
            errors.push(format!(
                "paper.official-template: role={} finishes a paper for submission, but {}",
                role,
                str_display_opt(kit.get("draft_label"))
            ));
        }
        if !val_truthy(kit.get("archive_sha256")) || !val_truthy(kit.get("source_url")) {
            errors.push(
                "paper.official-template: kit provenance lacks the official archive URL or its hash"
                    .to_string(),
            );
        }
        let fetched_at = kit.get("fetched_at").and_then(Value::as_f64).unwrap_or(0.0);
        let run_started = art.get("run_started").and_then(Value::as_f64).unwrap_or(0.0);
        if fetched_at < run_started {
            errors.push(
                "paper.official-template: the kit was not fetched in this run".to_string(),
            );
        }
        let venue_name = str_field(brief, "venue");
        let stage_role = brief
            .get("role")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("revise");
        let venue_res = venue::venue_terms(
            venue_name,
            brief.get("venue_year").filter(|v| !v.is_null()),
            brief.get("paper_type").and_then(Value::as_str),
            brief.get("track").and_then(Value::as_str),
            role_stage(stage_role),
            brief.get("template_draft_on").and_then(Value::as_str),
            catalogue,
        );
        if let Err(exc) = venue_res {
            errors.push(exc.message);
        }
    } else if !val_truthy(kit.get("files")) {
        errors.push("template_dir holds no template files".to_string());
    }

    if !needs_venue && !val_truthy(brief.get("main_template")) {
        errors.push(
            "brief field 'main_template' (with a %%BODY%% marker) is missing".to_string(),
        );
    }
    if doc_name == "resume" {
        let variant = str_field(brief, "variant");
        if variant != "one-page" && variant != "multi-page" {
            errors.push("resume brief variant must be one-page or multi-page".to_string());
        }
    }
    errors.extend(pipeline_recipe::brief_schema_errors(paper_dir, brief, draft));
    errors
}

// ── 2. Dossier ──────────────────────────────────────────────────────────────

pub fn run_dossier(
    paper_dir: &Path,
    workdir: &Path,
    draft: Option<&Value>,
    draft_mode: bool,
) -> ResearchResult<Value> {
    let dossier_path = paper_dir.join("dossier.json");
    let raw: Value = if !dossier_path.is_file() && draft_mode {
        json!({})
    } else {
        let content = fs::read_to_string(&dossier_path).map_err(|e| {
            ResearchError::runtime_error(format!(
                "failed to read {}: {e}",
                dossier_path.display()
            ))
        })?;
        serde_json::from_str(&content)
            .map_err(|e| ResearchError::value_error(format!("invalid dossier.json: {e}")))?
    };

    let facts: Vec<Value> = raw
        .get("facts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut figures: Vec<Value> = raw
        .get("figures")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(d) = draft.filter(|v| !v.is_null()) {
        let expanded = existing_draft::expand_tex(&workdir.join("source"), str_field(d, "main"))?;
        figures = existing_draft::figures(&expanded);
    }

    let raw_bib = raw.get("bib").and_then(Value::as_str).filter(|s| !s.is_empty());
    let bib_rel = raw_bib.unwrap_or("references.bib");
    let bib_path = paper_dir.join(bib_rel);
    let mut bib = if bib_path.is_file() {
        fs::read_to_string(&bib_path).unwrap_or_default()
    } else {
        String::new()
    };
    if draft.is_some_and(|v| !v.is_null()) && raw_bib.is_none() {
        let mut bib_files = Vec::new();
        collect_files_recursive(&workdir.join("source"), &mut bib_files);
        let parts: Vec<String> = bib_files
            .into_iter()
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("bib"))
            .map(|p| {
                fs::read(&p)
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default()
            })
            .collect();
        bib = parts.join("\n");
    }

    let mut number_gaps = Map::new();
    for fact in &facts {
        let paths = pipeline_recipe::source_paths(fact);
        if !paths
            .iter()
            .any(|rel| has_exact_suffix(rel, TEXT_SOURCE_SUFFIXES))
        {
            continue;
        }
        let mut src_chunks = Vec::new();
        for rel in &paths {
            let p = paper_dir.join(rel);
            if p.is_file() && has_exact_suffix(rel, TEXT_SOURCE_SUFFIXES) {
                if let Ok(bytes) = fs::read(&p) {
                    src_chunks.push(String::from_utf8_lossy(&bytes).into_owned());
                }
            }
        }
        let src_text = src_chunks.join("\n");
        let stated: BTreeSet<String> =
            types_rules::stated_numbers(str_field(fact, "text"))
                .into_iter()
                .collect();
        let present: HashSet<String> = types_rules::numbers_in(&src_text).into_iter().collect();
        let missing: Vec<Value> = stated
            .into_iter()
            .filter(|n| !present.contains(n))
            .map(Value::String)
            .collect();
        if !missing.is_empty() {
            let fid = fact
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("None")
                .to_string();
            number_gaps.insert(fid, Value::Array(missing));
        }
    }

    let appendix_path = paper_dir.join("appendix_plan.json");
    let appendix_plan: Value = if appendix_path.is_file() {
        match fs::read_to_string(&appendix_path) {
            Ok(txt) => match serde_json::from_str::<Value>(&txt) {
                Ok(v) => v,
                Err(exc) => json!({
                    "schema": "",
                    "sections": [],
                    "_error": format!("appendix_plan.json is not JSON: {exc}"),
                }),
            },
            Err(exc) => json!({
                "schema": "",
                "sections": [],
                "_error": format!("appendix_plan.json is not JSON: {exc}"),
            }),
        }
    } else {
        Value::Null
    };

    let bib_keys: Vec<Value> = pipeline_recipe::bib_keys_in_text(&bib)
        .into_iter()
        .map(Value::String)
        .collect();
    let awaiting_owner: Vec<Value> = facts
        .iter()
        .filter(|f| str_field(f, "status") == "unconfirmed")
        .map(|f| f.get("id").cloned().unwrap_or(Value::Null))
        .collect();

    let mut figure_bytes = Map::new();
    for f in &figures {
        if let Some(rel) = f.get("file").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let p = paper_dir.join(rel);
            if p.is_file() {
                if let Ok(bytes) = fs::read(&p) {
                    figure_bytes.insert(rel.to_string(), Value::String(sha256_hex(&bytes)));
                }
            }
        }
    }

    let digest_payload = json!({
        "facts": facts,
        "figures": figures,
        "bib": bib,
        "appendix": appendix_plan,
        "draft_files": draft.and_then(|d| d.get("files")).cloned().unwrap_or(Value::Null),
        "figure_bytes": Value::Object(figure_bytes),
    });
    let digest = canonical_digest(&digest_payload);

    let artifact = json!({
        "facts": facts,
        "figures": figures,
        "bib": bib,
        "bib_keys": bib_keys,
        "number_gaps": Value::Object(number_gaps),
        "awaiting_owner": awaiting_owner,
        "appendix": appendix_plan,
        "digest": digest,
    });

    let mut md = vec![
        "# Dossier".to_string(),
        String::new(),
        "| id | status | kind | fact | source |".to_string(),
        "|---|---|---|---|---|".to_string(),
    ];
    for fact in artifact["facts"].as_array().into_iter().flatten() {
        let src = fact.get("source").and_then(Value::as_object);
        let src_val = src
            .and_then(|s| s.get("path").filter(|v| val_truthy(Some(*v))))
            .or_else(|| src.and_then(|s| s.get("url").filter(|v| val_truthy(Some(*v)))))
            .or_else(|| src.and_then(|s| s.get("owner").filter(|v| val_truthy(Some(*v)))))
            .map(|v| str_display_opt(Some(v)))
            .unwrap_or_default();
        md.push(format!(
            "| {} | {} | {} | {} | {} |",
            str_display_opt(fact.get("id")),
            str_display_opt(fact.get("status")),
            str_display_opt(fact.get("kind")),
            str_display_opt(fact.get("text")),
            src_val
        ));
    }
    if let Some(awaiting) = artifact["awaiting_owner"].as_array().filter(|a| !a.is_empty()) {
        md.push(String::new());
        md.push("## Awaiting owner confirmation (not written)".to_string());
        md.push(String::new());
        for fid in awaiting {
            md.push(format!("- {}", str_display_opt(Some(fid))));
        }
    }
    if !artifact["appendix"].is_null() {
        md.push(String::new());
        md.push("## Appendix plan".to_string());
        md.push(String::new());
        match artifact["appendix"].as_object() {
            None => md.push("- invalid: appendix_plan.json must be a JSON object".to_string()),
            Some(plan) => {
                if let Some(err) = plan.get("_error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    md.push(format!("- invalid: {err}"));
                } else if !val_truthy(plan.get("sections")) {
                    md.push(format!(
                        "- no appendix; reason: {}",
                        str_field(&artifact["appendix"], "absent_reason")
                    ));
                } else if let Some(secs) = plan.get("sections").and_then(Value::as_array) {
                    for row in secs {
                        let ev_len = row
                            .get("evidence")
                            .and_then(Value::as_array)
                            .map_or(0, |a| a.len());
                        let nm = if val_truthy(row.get("not_measured")) {
                            format!(
                                "; NOT MEASURED: {}",
                                str_display_opt(row.get("not_measured"))
                            )
                        } else {
                            String::new()
                        };
                        md.push(format!(
                            "- {}: {} artifact(s){}",
                            str_display_opt(row.get("id")),
                            ev_len,
                            nm
                        ));
                    }
                }
            }
        }
    }

    Ok(json!({ "artifact": artifact, "markdown": format!("{}\n", md.join("\n")) }))
}

// ── 3. Evidence ─────────────────────────────────────────────────────────────

pub fn evidence_material(paper_dir: &Path, dossier: &Value, refs: &[Value]) -> Vec<Value> {
    let mut facts: HashMap<&str, &Value> = HashMap::new();
    for fact in dossier.get("facts").and_then(Value::as_array).into_iter().flatten() {
        if let Some(id) = fact.get("id").and_then(Value::as_str) {
            facts.insert(id, fact);
        }
    }
    let mut figures: HashMap<&str, &Value> = HashMap::new();
    for fig in dossier.get("figures").and_then(Value::as_array).into_iter().flatten() {
        if let Some(label) = fig.get("label").and_then(Value::as_str) {
            figures.insert(label, fig);
        }
    }
    let mut out = Vec::with_capacity(refs.len());
    for r in refs {
        let key = r.as_str().unwrap_or("");
        if let Some(fig) = figures.get(key) {
            out.push(json!({
                "ref": r,
                "kind": "figure",
                "caption": fig.get("caption").cloned().unwrap_or(Value::Null),
                "supports": fig.get("supports").and_then(Value::as_array).cloned().unwrap_or_default(),
            }));
        } else if let Some(fact) = facts.get(key) {
            out.push(json!({
                "ref": r,
                "kind": fact.get("kind").cloned().unwrap_or(Value::Null),
                "text": fact.get("text").cloned().unwrap_or(Value::Null),
                "source_excerpt": pipeline_recipe::source_excerpt(paper_dir, fact),
            }));
        } else {
            out.push(json!({ "ref": r, "kind": "unresolved" }));
        }
    }
    out
}

pub fn prepare_evidence(
    paper_dir: &Path,
    dossier: &Value,
    feedback: &[String],
    draft_mode: bool,
    draft_reading: &str,
) -> Value {
    let usable = usable_facts_from_dossier(dossier);
    let mut to_judge = Vec::new();
    for fact in usable {
        let kind = str_field(fact, "kind");
        if kind != "claim" && kind != "contribution" {
            continue;
        }
        let refs = fact
            .get("evidence")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mat = evidence_material(paper_dir, dossier, &refs);
        to_judge.push(json!({
            "claim_id": fact.get("id").cloned().unwrap_or(Value::Null),
            "claim": fact.get("text").cloned().unwrap_or(Value::Null),
            "evidence": mat,
        }));
    }
    let fb = feedback_block(feedback);
    let prompt = if to_judge.is_empty() {
        String::new()
    } else {
        format!(
            "You audit a paper's evidence before it is written. For each claim, \
             judge how strongly the cited evidence supports it: strong (direct, \
             controlled, quantitative), moderate (supports it with a gap a \
             reviewer would accept), weak (suggestive only) or none. For weak or \
             none, state the experiment that would settle it (setup, baseline, \
             metric, expected outcome). Reply ONLY JSON: [{{\"claim_id\":\"...\",\
             \"strength\":\"strong|moderate|weak|none\",\"rationale\":\"...\",\
             \"needed_experiment\":\"...\"}}].\n\nClaims:\n{}{}",
            python_json_dumps_default(&Value::Array(to_judge.clone())),
            fb
        )
    };
    let draft_prompt = if draft_mode {
        format!(
            "You audit an existing paper draft. List every claim it makes about its \
             contributions and results. For each give: a verbatim quote of the claim \
             (copied exactly, at most two sentences), the section, the labels of the \
             figures, tables or equations the draft offers as evidence, and how \
             strongly that evidence (as shown in the draft, including its tables and \
             number macros) supports the claim: strong (direct, controlled, \
             quantitative), moderate (a gap a reviewer would accept), weak (suggestive) \
             or none. For weak or none, state the experiment that would settle it. \
             Reply ONLY JSON: [{{\"quote\":\"...\",\"section\":\"...\",\"evidence\":[\"label\"],\
             \"strength\":\"...\",\"rationale\":\"...\",\"needed_experiment\":\"...\"}}].\n\nDraft:\n{}{}",
            draft_reading, fb
        )
    } else {
        String::new()
    };
    json!({
        "to_judge": to_judge,
        "prompt": prompt,
        "draft_prompt": draft_prompt,
    })
}

pub fn finalize_evidence(
    to_judge: &[Value],
    judged_reply: Option<&Value>,
    draft_reply: Option<&Value>,
    lead: &str,
) -> Value {
    let mut judged: HashMap<String, &Value> = HashMap::new();
    if let Some(arr) = judged_reply.and_then(Value::as_array) {
        for row in arr {
            if let Some(cid) = row.get("claim_id").and_then(Value::as_str) {
                judged.insert(cid.to_string(), row);
            }
        }
    }
    let mut rows: Vec<Value> = Vec::new();
    for item in to_judge {
        let cid = str_field(item, "claim_id");
        let row = judged.get(cid).copied();
        let refs: Vec<Value> = item
            .get("evidence")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|m| m.get("ref").cloned()).collect())
            .unwrap_or_default();
        let strength = if refs.is_empty() {
            Value::String("none".to_string())
        } else {
            row.and_then(|r| r.get("strength"))
                .cloned()
                .unwrap_or(Value::Null)
        };
        let rationale = row
            .and_then(|r| r.get("rationale"))
            .filter(|v| val_truthy(Some(*v)))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let needed = row
            .and_then(|r| r.get("needed_experiment"))
            .filter(|v| val_truthy(Some(*v)))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        rows.push(json!({
            "claim_id": item.get("claim_id").cloned().unwrap_or(Value::Null),
            "claim": item.get("claim").cloned().unwrap_or(Value::Null),
            "evidence": refs,
            "strength": strength,
            "rationale": rationale,
            "needed_experiment": needed,
        }));
    }
    if let Some(arr) = draft_reply.and_then(Value::as_array) {
        for (idx, row) in arr.iter().enumerate() {
            let refs: Vec<Value> = row
                .get("evidence")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|r| str_display_opt(Some(r)))
                        .filter(|s| !s.trim().is_empty())
                        .map(Value::String)
                        .collect()
                })
                .unwrap_or_default();
            let strength = if refs.is_empty() {
                Value::String("none".to_string())
            } else {
                row.get("strength").cloned().unwrap_or(Value::Null)
            };
            let rationale = row
                .get("rationale")
                .filter(|v| val_truthy(Some(*v)))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let needed = row
                .get("needed_experiment")
                .filter(|v| val_truthy(Some(*v)))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            rows.push(json!({
                "claim_id": format!("draft-{}", idx + 1),
                "claim": str_field(row, "quote"),
                "section": str_field(row, "section"),
                "evidence": refs,
                "strength": strength,
                "rationale": rationale,
                "needed_experiment": needed,
                "source": "draft",
            }));
        }
    }

    let mut requests = Vec::new();
    for row in &rows {
        let strength = str_field(row, "strength");
        if strength == "weak" || strength == "none" {
            let cid = str_field(row, "claim_id");
            let claim = str_field(row, "claim");
            let needed_str = str_field(row, "needed_experiment");
            let needed = if !needed_str.is_empty() {
                needed_str.to_string()
            } else {
                format!("Design and run an experiment that directly tests: {claim}")
            };
            requests.push(json!({
                "id": format!("exp-{cid}"),
                "to": lead,
                "claim_id": cid,
                "claim": claim,
                "current_strength": strength,
                "needed_experiment": needed,
                "why": row.get("rationale").cloned().unwrap_or_else(|| Value::String(String::new())),
                "acceptance": "the result is added to the dossier as a sourced fact and cited as this claim's evidence",
            }));
        }
    }

    let artifact = json!({
        "applies": true,
        "rows": rows,
        "requests": requests,
        "project_lead": lead,
    });

    let mut md = vec![
        "# Evidence audit".to_string(),
        String::new(),
        "| claim | evidence | strength | rationale |".to_string(),
        "|---|---|---|---|".to_string(),
    ];
    for row in artifact["rows"].as_array().into_iter().flatten() {
        let evs: Vec<String> = row
            .get("evidence")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| str_display_opt(Some(v))).collect())
            .unwrap_or_default();
        let ev_str = if evs.is_empty() {
            "—".to_string()
        } else {
            evs.join(", ")
        };
        md.push(format!(
            "| {}: {} | {} | {} | {} |",
            str_display_opt(row.get("claim_id")),
            str_display_opt(row.get("claim")),
            ev_str,
            str_display_opt(row.get("strength")),
            str_display_opt(row.get("rationale")),
        ));
    }
    if let Some(reqs) = artifact["requests"].as_array().filter(|a| !a.is_empty()) {
        md.push(String::new());
        md.push(format!("## Experiment requests to {lead}"));
        md.push(String::new());
        for req in reqs {
            md.push(format!(
                "- **{}** ({}): {}\n  - needed: {}\n  - why: {}",
                str_display_opt(req.get("id")),
                str_display_opt(req.get("current_strength")),
                str_display_opt(req.get("claim")),
                str_display_opt(req.get("needed_experiment")),
                str_display_opt(req.get("why")),
            ));
        }
    }

    json!({
        "artifact": artifact,
        "markdown": format!("{}\n", md.join("\n")),
        "experiment_requests": { "to": lead, "requests": artifact["requests"] },
    })
}

// ── 4. Novelty ──────────────────────────────────────────────────────────────

pub fn prepare_novelty(
    brief: &Value,
    search_results: &[Value],
    usable_facts: &[Value],
    evidence_rows: &[Value],
    strengths: &Map<String, Value>,
    feedback: &[String],
) -> Value {
    let mut candidates: Vec<Value> = Vec::new();
    let mut statuses: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for entry in search_results {
        statuses.push(json!({
            "query": entry.get("query").cloned().unwrap_or(Value::Null),
            "sources": entry.get("sources").cloned().unwrap_or_else(|| json!([])),
        }));
        for record in entry.get("rows").and_then(Value::as_array).into_iter().flatten() {
            let raw_title = str_field(record, "title");
            let norm_title = nonword_re()
                .replace_all(raw_title, " ")
                .trim()
                .to_lowercase();
            let year = pipeline_recipe::record_year(record);
            if norm_title.is_empty()
                || seen.contains(&norm_title)
                || !year.is_some_and(|y| NOVELTY_YEARS.contains(&y))
            {
                continue;
            }
            seen.insert(norm_title);
            let mut obj = record.as_object().cloned().unwrap_or_default();
            obj.insert("year".into(), json!(year.unwrap()));
            obj.insert("cid".into(), Value::String(format!("c{}", candidates.len() + 1)));
            candidates.push(Value::Object(obj));
        }
    }

    let mut contributions: Vec<Value> = Vec::new();
    for fact in usable_facts {
        let kind = str_field(fact, "kind");
        if kind == "claim" || kind == "contribution" {
            let id = str_field(fact, "id");
            contributions.push(json!({
                "id": fact.get("id").cloned().unwrap_or(Value::Null),
                "text": fact.get("text").cloned().unwrap_or(Value::Null),
                "strength": strengths.get(id).cloned().unwrap_or(Value::Null),
            }));
        }
    }
    for row in evidence_rows {
        if str_field(row, "source") == "draft" {
            contributions.push(json!({
                "id": row.get("claim_id").cloned().unwrap_or(Value::Null),
                "text": row.get("claim").cloned().unwrap_or(Value::Null),
                "strength": row.get("strength").cloned().unwrap_or(Value::Null),
            }));
        }
    }

    let digest: Vec<Value> = candidates
        .iter()
        .map(|c| {
            let authors: Vec<Value> = pipeline_recipe::record_authors_list(c)
                .into_iter()
                .take(4)
                .map(Value::String)
                .collect();
            let abs_raw = c
                .get("abstract")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| c.get("summary").and_then(Value::as_str))
                .unwrap_or("")
                .trim();
            let abstract_clip: String = abs_raw.chars().take(1200).collect();
            json!({
                "cid": c.get("cid").cloned().unwrap_or(Value::Null),
                "title": c.get("title").cloned().unwrap_or(Value::Null),
                "year": c.get("year").cloned().unwrap_or(Value::Null),
                "authors": authors,
                "venue": c.get("venue").and_then(Value::as_str).unwrap_or(""),
                "abstract": abstract_clip,
            })
        })
        .collect();

    let prompt = if candidates.is_empty() {
        String::new()
    } else {
        format!(
            "You position a paper against the closest recent work. From the \
             candidates, pick every one that is genuinely close to this paper's \
             contributions. For each: what it does, what this paper adds beyond \
             it, which contribution ids prove that delta, and whether the delta is \
             clear (a reviewer would agree it is new). Reply ONLY JSON: \
             [{{\"cid\":\"c1\",\"what_they_do\":\"...\",\"what_we_add\":\"...\",\
             \"evidence\":[\"<contribution id>\"],\"delta_clear\":true}}].\n\n\
             Paper: {}\nTopic: {}\nContributions:\n{}\n\nCandidates:\n{}{}",
            str_display_opt(brief.get("title")),
            str_display_opt(brief.get("topic")),
            python_json_dumps_default(&Value::Array(contributions)),
            python_json_dumps_default(&Value::Array(digest.clone())),
            feedback_block(feedback),
        )
    };

    json!({
        "statuses": statuses,
        "candidates": candidates,
        "digest": digest,
        "prompt": prompt,
    })
}

pub fn finalize_novelty(
    statuses: &[Value],
    candidates: &[Value],
    digest: &[Value],
    reply: Option<&Value>,
    used_bib_keys: &[String],
) -> Value {
    let mut by_cid: HashMap<String, &Value> = HashMap::new();
    for c in candidates {
        if let Some(cid) = c.get("cid").and_then(Value::as_str) {
            by_cid.insert(cid.to_string(), c);
        }
    }
    let mut used: HashSet<String> = used_bib_keys.iter().cloned().collect();
    let mut rows: Vec<Value> = Vec::new();
    let mut bib = String::new();
    if let Some(arr) = reply.and_then(Value::as_array) {
        for row in arr {
            let cid = str_field(row, "cid");
            let record = by_cid.get(cid).copied();
            let bib_key = pipeline_recipe::canonical_bib_key(record, &mut used, cid);
            let mut obj = row.as_object().cloned().unwrap_or_default();
            obj.insert(
                "title".into(),
                record
                    .and_then(|r| r.get("title"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            let authors: Vec<Value> = record
                .map(|r| {
                    pipeline_recipe::record_authors_list(r)
                        .into_iter()
                        .take(4)
                        .map(Value::String)
                        .collect()
                })
                .unwrap_or_default();
            obj.insert("authors".into(), Value::Array(authors));
            obj.insert(
                "year".into(),
                record
                    .and_then(|r| r.get("year"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            let url = record
                .and_then(|r| r.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()))
                .map(str::to_owned)
                .or_else(|| {
                    record
                        .and_then(|r| {
                            r.get("arxiv_id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                        })
                        .map(|aid| format!("https://arxiv.org/abs/{aid}"))
                })
                .unwrap_or_default();
            obj.insert("url".into(), Value::String(url));
            obj.insert("bib_key".into(), Value::String(bib_key.clone()));
            if let Some(rec) = record {
                bib.push_str(&pipeline_recipe::bib_entry(&bib_key, rec));
            }
            rows.push(Value::Object(obj));
        }
    }

    let artifact = json!({
        "applies": true,
        "queries": statuses,
        "candidates": digest,
        "rows": rows,
        "bib": bib,
    });

    let mut md = vec![
        "# Novelty positioning".to_string(),
        String::new(),
        "| closest work | year | what they do | what we add | evidence | delta clear |"
            .to_string(),
        "|---|---|---|---|---|---|".to_string(),
    ];
    for row in artifact["rows"].as_array().into_iter().flatten() {
        let evs: Vec<String> = row
            .get("evidence")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| str_display_opt(Some(v))).collect())
            .unwrap_or_default();
        md.push(format!(
            "| [{}]({}) \\cite{{{}}} | {} | {} | {} | {} | {} |",
            str_display_opt(row.get("title")),
            str_display_opt(row.get("url")),
            str_display_opt(row.get("bib_key")),
            str_display_opt(row.get("year")),
            str_display_opt(row.get("what_they_do")),
            str_display_opt(row.get("what_we_add")),
            evs.join(", "),
            str_display_opt(row.get("delta_clear")),
        ));
    }

    json!({ "artifact": artifact, "markdown": format!("{}\n", md.join("\n")) })
}

// ── 5. Outline ──────────────────────────────────────────────────────────────

pub fn outline_prompt(
    draft_mode: bool,
    doc_type_name: &str,
    writer_context: &str,
    draft_text: &str,
    draft_reading: &str,
    feedback: &[String],
) -> ResearchResult<Value> {
    let fb = feedback_block(feedback);
    if draft_mode {
        let rows = existing_draft::sections(draft_text);
        let ids: Vec<&str> = rows.iter().map(|r| str_field(r, "id")).collect();
        let prompt = format!(
            "You read an existing paper draft. For each section, state the ONE takeaway \
             a reader must leave with, in one sentence. Reply ONLY JSON: \
             {{\"sections\":[{{\"id\":\"...\",\"takeaway\":\"...\"}}]}}. Section ids: {}\n\nDraft:\n{}{}",
            ids.join(", "),
            draft_reading,
            fb
        );
        return Ok(json!({ "prompt": prompt, "existing_rows": rows }));
    }
    let dt = types_rules::get_document_type(doc_type_name)?;
    let sections_spec: Vec<String> = dt
        .get("sections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|pair| {
                    let a = pair.as_array()?;
                    Some(format!(
                        "{} (\"{}\")",
                        a.first()?.as_str()?,
                        a.get(1)?.as_str()?
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let extra = if doc_type_name == "paper" {
        " Give each quantitative result fact a primary home section (typically \
         experiments) so sections do not dump identical numbers verbatim across \
         four places; abstract/introduction/conclusion may cite only headline \
         numbers that match their takeaway. Also include a shared \"notation\" map \
         (symbol -> definition) and realistic \"target_words\" per section."
    } else {
        ""
    };
    let prompt = format!(
        "{}\n\nPlan the document. Use exactly these section ids, in this order: {}. \
         For each section give its title, the ONE takeaway a reader must leave with, \
         the fact ids it uses and the figure labels placed in it (each figure in exactly one \
         section).{} Reply ONLY JSON: {{\"sections\":[{{\"id\":\"...\",\"title\":\"...\",\
         \"takeaway\":\"...\",\"facts\":[\"...\"],\"figures\":[\"fig:...\"],\"target_words\":350}}],\
         \"notation\":{{\"symbol\":\"meaning\"}}}}{}",
        writer_context,
        sections_spec.join(", "),
        extra,
        fb
    );
    Ok(json!({ "prompt": prompt, "existing_rows": [] }))
}

pub fn finalize_outline(
    draft_mode: bool,
    existing_rows: &[Value],
    reply: &Value,
) -> Value {
    if draft_mode {
        let mut takeaways: HashMap<String, String> = HashMap::new();
        for row in reply.get("sections").and_then(Value::as_array).into_iter().flatten() {
            if let Some(id) = row.get("id").and_then(Value::as_str) {
                takeaways.insert(
                    id.to_string(),
                    row.get("takeaway")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                );
            }
        }
        let sections: Vec<Value> = existing_rows
            .iter()
            .map(|r| {
                let id = str_field(r, "id");
                json!({
                    "id": id,
                    "title": r.get("title").cloned().unwrap_or(Value::Null),
                    "takeaway": takeaways.get(id).cloned().unwrap_or_default(),
                    "facts": [],
                    "figures": [],
                })
            })
            .collect();
        let mut md = vec!["# Outline of the existing draft".to_string(), String::new()];
        for row in &sections {
            md.push(format!(
                "## {} (`{}`)\n\n**Takeaway:** {}\n",
                str_display_opt(row.get("title")),
                str_display_opt(row.get("id")),
                str_display_opt(row.get("takeaway")),
            ));
        }
        return json!({
            "artifact": { "sections": sections, "existing": true },
            "markdown": md.join("\n"),
        });
    }

    let sections: Vec<Value> = reply
        .get("sections")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut art_map = Map::new();
    art_map.insert("sections".into(), Value::Array(sections.clone()));
    let mut notation_map: Option<Map<String, Value>> = None;
    if let Some(not) = reply.get("notation").and_then(Value::as_object) {
        if !not.is_empty() {
            let mut clean = Map::new();
            for (k, v) in not {
                clean.insert(k.clone(), Value::String(str_display_opt(Some(v))));
            }
            art_map.insert("notation".into(), Value::Object(clean.clone()));
            notation_map = Some(clean);
        }
    }
    let mut md = vec!["# Outline".to_string(), String::new()];
    for row in &sections {
        let facts_str: Vec<String> = row
            .get("facts")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| str_display_opt(Some(v))).collect())
            .unwrap_or_default();
        let figs_str: Vec<String> = row
            .get("figures")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| str_display_opt(Some(v))).collect())
            .unwrap_or_default();
        let tw = if val_truthy(row.get("target_words")) {
            format!("; target words: {}", str_display_opt(row.get("target_words")))
        } else {
            String::new()
        };
        md.push(format!(
            "## {} (`{}`)\n\n**Takeaway:** {}\n\nFacts: {}; figures: {}{}\n",
            str_display_opt(row.get("title")),
            str_display_opt(row.get("id")),
            str_display_opt(row.get("takeaway")),
            facts_str.join(", "),
            figs_str.join(", "),
            tw
        ));
    }
    if let Some(not) = notation_map {
        md.push(String::new());
        md.push("## Shared notation".to_string());
        md.push(String::new());
        for (sym, desc) in not {
            md.push(format!("- `{sym}`: {}", str_display_opt(Some(&desc))));
        }
    }
    json!({
        "artifact": Value::Object(art_map),
        "markdown": md.join("\n"),
    })
}

// ── 6. Draft / Provenance / References / Packages ───────────────────────────

pub fn provenance_sources(
    paper_dir: &Path,
    draft_mode: bool,
    draft_files: Option<&Map<String, Value>>,
    draft_text: &str,
    dossier: &Value,
) -> Map<String, Value> {
    let mut sources = Map::new();
    if draft_mode {
        if let Some(files) = draft_files {
            for (rel, val) in files {
                if has_suffix(rel, BIBLIOGRAPHY_SUFFIXES) {
                    continue;
                }
                let txt = val.as_str().unwrap_or("");
                sources.insert(
                    format!("draft:{rel}"),
                    Value::String(pipeline_recipe::without_bibliography(txt)),
                );
            }
        }
        sources.insert(
            "draft (expanded)".to_string(),
            Value::String(pipeline_recipe::without_bibliography(draft_text)),
        );
    }
    for fact in usable_facts_from_dossier(dossier) {
        let fid = str_display_opt(fact.get("id"));
        sources.insert(
            format!("dossier fact {fid}"),
            Value::String(str_field(fact, "text").to_string()),
        );
        for rel in pipeline_recipe::source_paths(fact) {
            let p = paper_dir.join(&rel);
            if p.is_file() && has_exact_suffix(&rel, TEXT_SOURCE_SUFFIXES) {
                if let Ok(bytes) = fs::read(&p) {
                    sources.insert(rel, Value::String(String::from_utf8_lossy(&bytes).into_owned()));
                }
            }
        }
    }
    for fig in dossier.get("figures").and_then(Value::as_array).into_iter().flatten() {
        let lbl = str_display_opt(fig.get("label"));
        sources.insert(
            format!("figure {lbl}"),
            Value::String(str_field(fig, "caption").to_string()),
        );
    }
    sources
}

pub fn defined_labels(
    sections: &Map<String, Value>,
    figures: &[Value],
    draft_mode: bool,
    draft_text: &str,
) -> HashSet<String> {
    let mut defined: HashSet<String> = HashSet::new();
    for sid in sections.keys() {
        defined.insert(format!("sec:{sid}"));
    }
    for fig in figures {
        if let Some(lbl) = fig.get("label").and_then(Value::as_str) {
            defined.insert(lbl.to_string());
        }
    }
    if draft_mode {
        for lbl in pipeline_recipe::labels_in_text(draft_text) {
            defined.insert(lbl);
        }
    }
    for val in sections.values() {
        if let Some(txt) = val.as_str() {
            for lbl in pipeline_recipe::labels_in_text(txt) {
                defined.insert(lbl);
            }
        }
    }
    defined
}

pub fn reference_check(
    sections: &Map<String, Value>,
    figures: &[Value],
    draft_mode: bool,
    draft_text: &str,
) -> Vec<String> {
    let defined = defined_labels(sections, figures, draft_mode, draft_text);
    let mut errors = Vec::new();
    for (sid, val) in sections {
        let txt = val.as_str().unwrap_or("");
        let missing: Vec<String> = pipeline_recipe::refs_in_text(txt)
            .into_iter()
            .filter(|r| !defined.contains(r))
            .collect();
        if !missing.is_empty() {
            errors.push(format!(
                "section {} references undefined labels {}",
                py_repr_str(sid),
                py_repr_str_list(&missing)
            ));
        }
    }
    errors
}

pub fn packages_summary(
    draft_mode: bool,
    draft_text: &str,
    needs_venue: bool,
    venue_name: &str,
    kit: &Value,
) -> ResearchResult<String> {
    let preamble = if draft_mode {
        draft_text
            .split("\\begin{document}")
            .next()
            .unwrap_or("")
            .to_string()
    } else if needs_venue {
        let family = kit
            .get("family")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(venue_name);
        venue::frame_main_tex(family, kit, "", "", "", "", "")?
    } else {
        String::new()
    };
    let pkgs: Vec<String> = usepackage_re()
        .captures_iter(&preamble)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect();
    if pkgs.is_empty() {
        Ok("those of the document template".to_string())
    } else {
        Ok(pkgs.join(", "))
    }
}

pub fn draft_prompt(
    doc_type_name: &str,
    prefix: &str,
    outline: &Value,
    row: &Value,
    packages: &str,
    page_limit: i64,
    own_feedback: &[String],
) -> String {
    let sid = str_field(row, "id");
    let title = str_display_opt(row.get("title"));
    let takeaway = str_display_opt(row.get("takeaway"));
    let craft = if doc_type_name == "paper" {
        paper_section_craft(sid)
    } else {
        ""
    };
    let word_hint = if val_truthy(row.get("target_words")) {
        format!(
            " Target length for this section: roughly {} words.",
            str_display_opt(row.get("target_words"))
        )
    } else {
        String::new()
    };
    let notation_hint = match outline.get("notation").filter(|v| val_truthy(Some(*v))) {
        Some(not) => format!(
            "\nShared notation (use consistently): {}",
            python_json_dumps_default(not)
        ),
        None => String::new(),
    };
    let outline_sections = outline
        .get("sections")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let mut prompt = format!(
        "{prefix}\n\nOutline:\n{}{notation_hint}\n\nWrite ONLY the body of section \"{sid}\" ({title}); \
         its takeaway: {takeaway}.{word_hint}{} The pipeline adds the \\section heading and figure floats. \
         Available LaTeX packages (use nothing else): {packages}. \
         The body must fit {page_limit} pages in total, so write tightly \
         and avoid repeating verbatim sentences from other sections. \
         Always escape percent signs as \\% (never bare 61.5%) and underscores in \
         prose as \\_. Use LaTeX (\\subsection, booktabs tables, math), \
         non-breaking spaces before \\citep/\\ref (~), and refer to other sections \
         with \\ref{{sec:<id>}}. Reply with the body inside <latex>...</latex>.",
        python_json_dumps_default(&outline_sections),
        if craft.is_empty() {
            String::new()
        } else {
            format!("\n{craft}")
        }
    );
    if !own_feedback.is_empty() {
        prompt.push_str("\n\nYour previous version was rejected:\n");
        for (i, item) in own_feedback.iter().enumerate() {
            if i > 0 {
                prompt.push('\n');
            }
            prompt.push_str("- ");
            prompt.push_str(item);
        }
    }
    prompt
}

pub fn draft_fix_prompt(
    prefix: &str,
    sid: &str,
    title: &str,
    body: &str,
    problems: &[String],
) -> String {
    let bullets = problems
        .iter()
        .map(|p| format!("- {p}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{prefix}\n\nYou just drafted section \"{sid}\" ({title}):\n\
         <latex>\n{body}\n</latex>\n\n\
         Fix ONLY these deterministic gate errors while preserving all valid \
         prose and numbers (do NOT emit any \\section{{...}} heading):\n\
         {bullets}\n\nReply with the corrected full section body inside <latex>...</latex>."
    )
}

pub fn run_draft_existing(
    workdir: &Path,
    doc_type_name: &str,
    data_rules: Option<&Value>,
    draft_text: &str,
) -> ResearchResult<Value> {
    let sec_rows = existing_draft::sections(draft_text);
    let mut sections = Map::new();
    let mut section_keys = Vec::new();
    for row in &sec_rows {
        let sid = str_field(row, "id").to_string();
        let text = str_field(row, "text").to_string();
        section_keys.push(sid.clone());
        sections.insert(sid, Value::String(text));
    }
    let rules = types_rules::rules_for_type(doc_type_name, data_rules)?;
    let mut lint = Map::new();
    let mut lint_bullets = Vec::new();
    for (sid, val) in &sections {
        let findings = types_rules::lint_text(&rules, sid, val.as_str().unwrap_or(""))?;
        if !findings.is_empty() {
            for f in &findings {
                lint_bullets.push(format!("- [{sid}] {f}"));
            }
            lint.insert(
                sid.clone(),
                Value::Array(findings.into_iter().map(Value::String).collect()),
            );
        }
    }
    let source_dir = workdir.join("source");
    let mut all_files = Vec::new();
    collect_files_recursive(&source_dir, &mut all_files);
    let mut tex_files = Map::new();
    for path in all_files {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "tex" || ext == "ltx" || ext == "bib" {
            if let Ok(rel) = path.strip_prefix(&source_dir) {
                if let Ok(bytes) = fs::read(&path) {
                    tex_files.insert(
                        rel.to_string_lossy().replace('\\', "/"),
                        Value::String(String::from_utf8_lossy(&bytes).into_owned()),
                    );
                }
            }
        }
    }
    let artifact = json!({
        "existing": true,
        "sections": Value::Object(sections),
        "files": Value::Object(tex_files),
        "lint": Value::Object(lint),
    });
    let mut md = vec![
        "# Existing draft imported".to_string(),
        String::new(),
        format!("Sections: {}", py_repr_str_list(&section_keys)),
        String::new(),
        "## Rule findings in the existing text (revision targets)".to_string(),
        String::new(),
    ];
    if lint_bullets.is_empty() {
        md.push("- none".to_string());
    } else {
        md.extend(lint_bullets);
    }
    Ok(json!({
        "artifact": artifact,
        "markdown": format!("{}\n", md.join("\n")),
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn sections_errors(
    pool: &provenance::SourcePool,
    doc_type_name: &str,
    data_rules: Option<&Value>,
    sections: &Map<String, Value>,
    bib_keys: &[String],
    dossier_fact_ids: &[String],
    figures: &[Value],
    draft_mode: bool,
    draft_text: &str,
) -> ResearchResult<Vec<String>> {
    let mut errors = Vec::new();
    for (sid, val) in sections {
        let text = val.as_str().unwrap_or("");
        if text.trim().is_empty() {
            errors.push(format!("section {} is empty", py_repr_str(sid)));
        }
        errors.extend(pipeline_recipe::section_check(
            doc_type_name,
            data_rules,
            sid,
            text,
            pool,
            bib_keys,
            dossier_fact_ids,
            false,
        )?);
    }
    errors.extend(reference_check(sections, figures, draft_mode, draft_text));
    Ok(errors)
}

// ── 7. Critique / Submission Text ───────────────────────────────────────────

pub fn submission_text(
    title: &str,
    outline_sections: &[Value],
    figures: &[Value],
    sections: &Map<String, Value>,
    draft_mode: bool,
    draft_macros: Option<&Value>,
    bib_entries: &[Value],
) -> String {
    let mut row_map: HashMap<&str, &Value> = HashMap::new();
    for row in outline_sections {
        if let Some(id) = row.get("id").and_then(Value::as_str) {
            row_map.insert(id, row);
        }
    }
    let mut fig_map: HashMap<&str, &Value> = HashMap::new();
    for fig in figures {
        if let Some(lbl) = fig.get("label").and_then(Value::as_str) {
            fig_map.insert(lbl, fig);
        }
    }

    let mut sec_blocks = Vec::new();
    let mut cited_set: BTreeSet<String> = BTreeSet::new();
    for (sid, val) in sections {
        let text = val.as_str().unwrap_or("");
        for cap in cite_re().captures_iter(text) {
            if let Some(m) = cap.get(1) {
                for key in m.as_str().split(',') {
                    let k = key.trim();
                    if !k.is_empty() {
                        cited_set.insert(k.to_string());
                    }
                }
            }
        }
        let sec_title = row_map
            .get(sid.as_str())
            .and_then(|r| r.get("title").and_then(Value::as_str))
            .unwrap_or(sid.as_str());
        let mut floats = String::new();
        if let Some(row) = row_map.get(sid.as_str()) {
            for lbl in row.get("figures").and_then(Value::as_array).into_iter().flatten() {
                if let Some(l) = lbl.as_str() {
                    if let Some(fig) = fig_map.get(l) {
                        floats.push_str(&format!(
                            "[Figure \\ref{{{l}}} is placed here: {}]\n",
                            str_display_opt(fig.get("caption"))
                        ));
                    }
                }
            }
        }
        let read_txt = expand_reading(text, draft_mode, draft_macros);
        sec_blocks.push(format!("### [{sid}] {sec_title}\n{floats}{read_txt}"));
    }

    let mut body = format!("Title: {title}\n\n{}", sec_blocks.join("\n\n"));

    if !bib_entries.is_empty() && !cited_set.is_empty() {
        let mut entry_map: HashMap<&str, &Value> = HashMap::new();
        for e in bib_entries {
            if let Some(k) = e.get("key").and_then(Value::as_str) {
                entry_map.insert(k, e);
            }
        }
        let mut ref_lines = Vec::new();
        for key in &cited_set {
            if let Some(entry) = entry_map.get(key.as_str()) {
                let authors: Vec<String> = match entry.get("authors").and_then(Value::as_array) {
                    Some(arr) if !arr.is_empty() => arr
                        .iter()
                        .map(|a| str_display_opt(Some(a)))
                        .collect(),
                    _ => match entry.get("author").filter(|v| val_truthy(Some(*v))) {
                        Some(a) => vec![str_display_opt(Some(a))],
                        None => Vec::new(),
                    },
                };
                let mut who = authors.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
                if authors.len() > 3 {
                    who.push_str(" et al.");
                }
                let year = entry
                    .get("year")
                    .filter(|v| val_truthy(Some(*v)))
                    .map(|v| str_display_opt(Some(v)))
                    .unwrap_or_default();
                let etitle = str_field(entry, "title").trim().to_string();
                let venue_str = entry
                    .get("venue")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        entry
                            .get("journal")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| {
                        entry
                            .get("booktitle")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mut parts = Vec::new();
                if !who.is_empty() {
                    parts.push(who);
                }
                if !year.is_empty() {
                    parts.push(format!("({year})"));
                }
                if !etitle.is_empty() {
                    parts.push(format!("{etitle}."));
                }
                if !venue_str.is_empty() {
                    parts.push(venue_str);
                }
                if !parts.is_empty() {
                    ref_lines.push(format!("- [{key}] {}", parts.join(" ")));
                }
            }
        }
        if !ref_lines.is_empty() {
            body.push_str("\n\n### References\n");
            body.push_str(&ref_lines.join("\n"));
        }
    }
    body
}

pub fn critique_markdown(judge_model: &str, review: &Value, verdict: &Value) -> String {
    let mut md = vec![
        "# Independent review".to_string(),
        String::new(),
        format!("Judge: {judge_model}"),
        String::new(),
        "| criterion | score |".to_string(),
        "|---|---|".to_string(),
    ];
    if let Some(scores) = review.get("scores").and_then(Value::as_object) {
        for (k, v) in scores {
            md.push(format!("| {k} | {} |", str_display_opt(Some(v))));
        }
    }
    md.push(format!("| overall | {} |", str_display_opt(review.get("overall"))));
    md.push(String::new());
    md.push(format!(
        "Calibrated verdict: {}",
        python_json_dumps_default(verdict)
    ));
    md.push(String::new());
    md.push("## Checklist".to_string());
    md.push(String::new());
    for row in review.get("checklist").and_then(Value::as_array).into_iter().flatten() {
        let st = if val_truthy(row.get("pass")) {
            "PASS"
        } else {
            "FAIL"
        };
        md.push(format!(
            "- {st} {}: {}",
            str_display_opt(row.get("rule")),
            str_display_opt(row.get("quote")),
        ));
    }
    md.push(String::new());
    md.push("## Findings".to_string());
    md.push(String::new());
    for row in review.get("findings").and_then(Value::as_array).into_iter().flatten() {
        md.push(format!(
            "- [{}] {} → {}",
            str_display_opt(row.get("section")),
            str_display_opt(row.get("issue")),
            str_display_opt(row.get("fix")),
        ));
    }
    format!("{}\n", md.join("\n"))
}

// ── 8. Revise & Judge Helpers ───────────────────────────────────────────────

pub fn judge_instruction(doc_type_name: &str, brief: &Value, page_limit: i64) -> ResearchResult<Value> {
    let dt = types_rules::get_document_type(doc_type_name)?;
    let needs_venue = dt.get("needs_venue").and_then(Value::as_bool).unwrap_or(false);
    let reviewer = str_field(&dt, "reviewer");
    let rubric = dt.get("rubric").and_then(Value::as_array).cloned().unwrap_or_default();
    let venue_part = if needs_venue {
        let mut s = format!(" Venue: {}", str_display_opt(brief.get("venue")));
        for key in ["paper_type", "track", "role"] {
            if val_truthy(brief.get(key)) {
                s.push_str(&format!(", {key} {}", str_display_opt(brief.get(key))));
            }
        }
        if page_limit > 0 {
            s.push_str(&format!(", at most {page_limit} body pages"));
        }
        s.push('.');
        s
    } else {
        String::new()
    };
    let mut keys = Vec::new();
    let mut rubric_parts = Vec::new();
    for pair in &rubric {
        if let Some(arr) = pair.as_array() {
            if arr.len() >= 2 {
                let name = arr[0].as_str().unwrap_or("");
                let meaning = arr[1].as_str().unwrap_or("");
                keys.push(Value::String(name.to_string()));
                rubric_parts.push(format!("{name} ({meaning})"));
            }
        }
    }
    let instruction = format!(
        "{reviewer} Task: {}. Audience: {}. Goal: {}.{venue_part} \
         Two anonymous versions of the same {doc_type_name} follow. Select \
         the stronger one. Judge: {}.",
        str_display_opt(brief.get("title")),
        str_display_opt(brief.get("audience")),
        str_display_opt(brief.get("goal")),
        rubric_parts.join("; "),
    );
    Ok(json!({ "instruction": instruction, "keys": keys }))
}

pub fn edit_prompt(
    writer_context: &str,
    sid: &str,
    text: &str,
    problems: &[String],
    is_final: bool,
) -> String {
    let final_note = if is_final {
        " The paper is final (role=final): make copy edits only (typos, grammar, \
         punctuation); never reword a claim or change a number, a citation or a \
         reference."
    } else {
        ""
    };
    let bullets = problems
        .iter()
        .map(|p| format!("- {p}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{writer_context}\n\nYou revise an EXISTING paper by targeted edits; never \
         rewrite it from scratch, never add a result, number or citation the draft does \
         not already contain, never delete a result the evidence supports, and never \
         touch figures.{final_note} Section \"{sid}\":\n<latex>\n{text}\n</latex>\n\n\
         Problems to fix:\n{bullets}\n\nReply ONLY JSON: [{{\"old\":\"exact text copied from the section\",\
         \"new\":\"replacement\",\"fixes\":\"which problem\"}}]. Each \"old\" must be copied \
         verbatim (a sentence or clause, unique in the paper); keep edits minimal."
    )
}

#[allow(clippy::too_many_arguments)]
pub fn apply_checked_edits(
    pool: &provenance::SourcePool,
    doc_type_name: &str,
    data_rules: Option<&Value>,
    bib_keys: &[String],
    dossier_fact_ids: &[String],
    figures: &[Value],
    evidence_rows: &[Value],
    draft_mode: bool,
    draft_text: &str,
    draft_macros: Option<&Value>,
    files: &Map<String, Value>,
    proposals: &[Value],
    copy_edit: bool,
) -> ResearchResult<Value> {
    let mut kept: HashSet<String> = HashSet::new();
    for row in evidence_rows {
        if SUPPORTED_STRENGTHS.contains(&str_field(row, "strength")) {
            let stripped = types_rules::strip_latex_arguments(str_field(row, "claim"));
            for n in types_rules::stated_numbers(&stripped) {
                kept.insert(n);
            }
        }
    }
    let empty_secs = Map::new();
    let defined = defined_labels(&empty_secs, figures, draft_mode, draft_text);
    let mut accepted: Vec<Value> = Vec::new();
    let mut rejected: Vec<Value> = Vec::new();

    for pair in proposals {
        let arr = match pair.as_array() {
            Some(a) if a.len() == 2 => a,
            _ => continue,
        };
        let sid = arr[0].as_str().unwrap_or("");
        let edit = &arr[1];
        let old = str_field(edit, "old");
        let new = str_field(edit, "new");

        let mut problems = pipeline_recipe::section_check(
            doc_type_name,
            data_rules,
            sid,
            new,
            pool,
            bib_keys,
            dossier_fact_ids,
            true,
        )?;

        let old_read = expand_reading(old, draft_mode, draft_macros);
        let new_read = expand_reading(new, draft_mode, draft_macros);
        let old_nums: BTreeSet<String> =
            types_rules::stated_numbers(&types_rules::strip_latex_arguments(&old_read))
                .into_iter()
                .filter(|n| kept.contains(n))
                .collect();
        let new_nums: HashSet<String> =
            types_rules::stated_numbers(&types_rules::strip_latex_arguments(&new_read))
                .into_iter()
                .collect();
        let dropped: Vec<String> = old_nums
            .into_iter()
            .filter(|n| !new_nums.contains(n))
            .collect();
        if !dropped.is_empty() {
            problems.push(format!(
                "draft.keep-supported-results: the edit drops supported result numbers {}; rephrase around them instead",
                py_repr_str_list(&dropped)
            ));
        }

        let new_labels: HashSet<String> = pipeline_recipe::labels_in_text(new).into_iter().collect();
        let undefined: Vec<String> = pipeline_recipe::refs_in_text(new)
            .into_iter()
            .filter(|r| !defined.contains(r) && !new_labels.contains(r))
            .collect();
        if !undefined.is_empty() {
            problems.push(format!(
                "the edit references undefined labels {}",
                py_repr_str_list(&undefined)
            ));
        }

        if copy_edit && pipeline_recipe::anchors(old, &old_read) != pipeline_recipe::anchors(new, &new_read) {
            problems.push(
                "role=final: a copy edit never changes a number, a citation or a reference"
                    .to_string(),
            );
        }
        if copy_edit
            && pipeline_recipe::sentence_count(&old_read) != pipeline_recipe::sentence_count(&new_read)
        {
            problems.push("role=final: a copy edit never adds or removes a sentence".to_string());
        }

        let mut row_obj = edit.as_object().cloned().unwrap_or_default();
        row_obj.insert("section".into(), Value::String(sid.to_string()));
        if !problems.is_empty() {
            row_obj.insert("reason".into(), Value::String(problems.join("; ")));
            rejected.push(Value::Object(row_obj));
        } else {
            accepted.push(Value::Object(row_obj));
        }
    }

    let res = existing_draft::apply_edits(files, &accepted);
    let out_files = res.get("files").cloned().unwrap_or_else(|| Value::Object(files.clone()));
    let applied = res.get("applied").cloned().unwrap_or_else(|| json!([]));
    if let Some(refused) = res.get("refused").and_then(Value::as_array) {
        rejected.extend(refused.iter().cloned());
    }
    Ok(json!({ "files": out_files, "applied": applied, "rejected": rejected }))
}

pub fn revise_existing_problems(review: &Value, draft: &Value, is_final: bool) -> Value {
    let findings = review
        .get("findings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let deferred = if is_final { findings.clone() } else { Vec::new() };
    let mut problems: Map<String, Value> = Map::new();
    if !is_final {
        for row in &findings {
            let sid = row
                .get("section")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let entry = format!(
                "{} → fix: {}",
                str_display_opt(row.get("issue")),
                str_display_opt(row.get("fix"))
            );
            problems
                .entry(sid)
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .unwrap()
                .push(Value::String(entry));
        }
    }
    if let Some(lint) = draft.get("lint").and_then(Value::as_object) {
        for (sid, rows) in lint {
            if let Some(arr) = rows.as_array() {
                let target = problems
                    .entry(sid.clone())
                    .or_insert_with(|| Value::Array(Vec::new()))
                    .as_array_mut()
                    .unwrap();
                for item in arr {
                    target.push(item.clone());
                }
            }
        }
    }
    json!({ "problems": Value::Object(problems), "deferred": deferred })
}

#[allow(clippy::too_many_arguments)]
pub fn finalize_revise_existing(
    doc_type_name: &str,
    data_rules: Option<&Value>,
    draft_files: &Map<String, Value>,
    final_files: &Map<String, Value>,
    final_sections: &Map<String, Value>,
    applied: &[Value],
    rejected: &[Value],
    comparison: Option<&Value>,
    adopted: bool,
    dropped: Option<&Value>,
    deferred: &[Value],
    is_final: bool,
) -> ResearchResult<Value> {
    let rules = types_rules::rules_for_type(doc_type_name, data_rules)?;
    let mut remaining = Map::new();
    for (sid, val) in final_sections {
        let found = types_rules::lint_text(&rules, sid, val.as_str().unwrap_or(""))?;
        if !found.is_empty() {
            remaining.insert(
                sid.clone(),
                Value::Array(found.into_iter().map(Value::String).collect()),
            );
        }
    }
    let changed_sections: BTreeSet<String> = applied
        .iter()
        .filter_map(|e| e.get("section").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut changed_files = Map::new();
    for (rel, val) in final_files {
        if draft_files.get(rel) != Some(val) {
            changed_files.insert(rel.clone(), val.clone());
        }
    }
    let patch = existing_draft::unified_patch(draft_files, final_files);
    let artifact = json!({
        "existing": true,
        "applied_edits": applied,
        "rejected_edits": rejected,
        "comparison": comparison.cloned().unwrap_or(Value::Null),
        "adopted": adopted,
        "dropped": dropped.cloned().unwrap_or(Value::Null),
        "deferred_findings": deferred,
        "changed_sections": changed_sections.into_iter().collect::<Vec<_>>(),
        "sections": Value::Object(final_sections.clone()),
        "files": Value::Object(changed_files),
        "patch": patch,
        "remaining_lint": Value::Object(remaining.clone()),
    });
    let adopt_line = pipeline_recipe::adoption_line(comparison, adopted, dropped, applied.len());
    let rem_str = if remaining.is_empty() {
        "none".to_string()
    } else {
        py_repr_value(&Value::Object(remaining))
    };
    let mut md = vec![
        "# Targeted revision of the existing draft".to_string(),
        String::new(),
        format!("Edits applied: {}; refused: {}", applied.len(), rejected.len()),
        adopt_line,
        String::new(),
        format!("Remaining rule findings: {rem_str}"),
        String::new(),
    ];
    if is_final {
        md.push(format!(
            "Reviewer findings not applied (role=final): {}",
            deferred.len()
        ));
        md.push(String::new());
        for row in deferred {
            md.push(format!(
                "- [{}] {} → {}",
                str_display_opt(row.get("section")),
                str_display_opt(row.get("issue")),
                str_display_opt(row.get("fix")),
            ));
        }
        if !deferred.is_empty() {
            md.push(String::new());
        }
    }
    md.push("## Refused edits".to_string());
    md.push(String::new());
    if rejected.is_empty() {
        md.push("- none".to_string());
    } else {
        for row in rejected {
            let old_s = str_display_opt(row.get("old"));
            let old_clip: String = old_s.chars().take(120).collect();
            md.push(format!(
                "- [{}] {}: {}",
                str_display_opt(row.get("section")),
                str_display_opt(row.get("reason")),
                py_repr_str(&old_clip),
            ));
        }
    }
    md.push(String::new());
    md.push("## Patch".to_string());
    md.push(String::new());
    md.push("```diff".to_string());
    md.push(patch);
    md.push("```".to_string());
    Ok(json!({
        "artifact": artifact,
        "markdown": format!("{}\n", md.join("\n")),
    }))
}

pub fn revise_section_prompt(
    prefix: &str,
    sid: &str,
    current_text: &str,
    rows: &[Value],
    failed_items: &[Value],
) -> String {
    let findings_text = if rows.is_empty() {
        "- Address the failed checklist item(s) affecting this section below.".to_string()
    } else {
        rows.iter()
            .map(|r| {
                format!(
                    "- {} → fix: {}",
                    str_display_opt(r.get("issue")),
                    str_display_opt(r.get("fix"))
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let checklist_text = if failed_items.is_empty() {
        String::new()
    } else {
        let items = failed_items
            .iter()
            .map(|r| {
                format!(
                    "- {}: {}",
                    str_display_opt(r.get("rule")),
                    str_display_opt(r.get("quote"))
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("\nFailed checklist items:\n{items}")
    };
    format!(
        "{prefix}\n\nCurrent section \"{sid}\":\n<latex>\n{current_text}\n</latex>\n\n\
         An independent reviewer found:\n{findings_text}{checklist_text}\n\n\
         Revise ONLY what the findings require; keep everything else valid. \
         Do NOT include a \\section{{...}} heading (the pipeline wraps sections automatically). \
         Always escape percent signs as \\% and prose underscores as \\_. \
         Reply with the full revised body inside <latex>...</latex>."
    )
}

pub fn revise_fix_prompt(prefix: &str, sid: &str, candidate: &str, problems: &[String]) -> String {
    let bullets = problems
        .iter()
        .map(|p| format!("- {p}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{prefix}\n\nYour revised section \"{sid}\" failed deterministic gate checks:\n\
         <latex>\n{candidate}\n</latex>\n\nFix ONLY these errors (keep all improvements \
         and do NOT emit any \\section{{...}} heading):\n{bullets}\n\n\
         Reply with the corrected full section body inside <latex>...</latex>."
    )
}

pub fn revise_targets(current: &Map<String, Value>, review: &Value) -> Value {
    let mut findings: Map<String, Value> = Map::new();
    for row in review.get("findings").and_then(Value::as_array).into_iter().flatten() {
        if let Some(sec) = row.get("section").and_then(Value::as_str) {
            if current.contains_key(sec) {
                findings
                    .entry(sec.to_string())
                    .or_insert_with(|| Value::Array(Vec::new()))
                    .as_array_mut()
                    .unwrap()
                    .push(row.clone());
            }
        }
    }
    let failed_items: Vec<Value> = review
        .get("checklist")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| r.get("pass") == Some(&Value::Bool(false)))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    for item in &failed_items {
        for hint_sec in checklist_section_hints(str_field(item, "rule")) {
            if current.contains_key(*hint_sec) && !findings.contains_key(*hint_sec) {
                findings.insert((*hint_sec).to_string(), Value::Array(Vec::new()));
            }
        }
    }
    let target_sids: Vec<Value> = current
        .keys()
        .filter(|sid| findings.contains_key(sid.as_str()))
        .cloned()
        .map(Value::String)
        .collect();
    json!({
        "findings": Value::Object(findings),
        "failed_items": failed_items,
        "target_sids": target_sids,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn finalize_revise(
    draft: &Map<String, Value>,
    current: &Map<String, Value>,
    all_rejected: &Map<String, Value>,
    final_comparison: Option<&Value>,
    any_adopted: bool,
    last_dropped: Option<&Value>,
    rounds: &[Value],
    current_review: &Value,
    current_verdict: &Value,
) -> Value {
    let mut changed: Vec<String> = current
        .iter()
        .filter(|(sid, val)| draft.get(*sid) != Some(*val))
        .map(|(sid, _)| sid.clone())
        .collect();
    changed.sort();
    let dropped_val = if any_adopted { None } else { last_dropped };
    let artifact = json!({
        "changed_sections": changed,
        "rejected_rewrites": Value::Object(all_rejected.clone()),
        "comparison": final_comparison.cloned().unwrap_or(Value::Null),
        "adopted": any_adopted,
        "dropped": dropped_val.cloned().unwrap_or(Value::Null),
        "sections": Value::Object(current.clone()),
        "rounds": rounds,
        "final_review": current_review,
        "final_verdict": current_verdict,
    });
    let changed_disp = if changed.is_empty() {
        "none".to_string()
    } else {
        py_repr_str_list(&changed)
    };
    let rejected_disp = if all_rejected.is_empty() {
        "none".to_string()
    } else {
        py_repr_value(&Value::Object(all_rejected.clone()))
    };
    let adopt_line =
        pipeline_recipe::adoption_line(final_comparison, any_adopted, dropped_val, changed.len());
    let mut md = vec![
        "# Targeted revision".to_string(),
        String::new(),
        format!("Convergence rounds executed: {}", rounds.len()),
        format!("Rewritten sections: {changed_disp}"),
        format!("Rewrites refused by the lint gate: {rejected_disp}"),
        adopt_line,
        String::new(),
        "## Round progression".to_string(),
        String::new(),
        "| round | changed | adopted | overall (before → after) | failed checklist (before → after) |".to_string(),
        "|---|---|---|---|---|".to_string(),
    ];
    for r in rounds {
        let ch: Vec<String> = r
            .get("changed_sections")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| str_display_opt(Some(v))).collect())
            .unwrap_or_default();
        let ch_s = if ch.is_empty() {
            "none".to_string()
        } else {
            ch.join(", ")
        };
        let after_overall = r
            .get("after_overall")
            .map(|v| str_display_opt(Some(v)))
            .unwrap_or_else(|| "-".to_string());
        let after_failed = r
            .get("after_failed_checklist")
            .map(|v| str_display_opt(Some(v)))
            .unwrap_or_else(|| "-".to_string());
        md.push(format!(
            "| {} | {} | {} | {} → {} | {} → {} |",
            str_display_opt(r.get("round")),
            ch_s,
            str_display_opt(r.get("adopted")),
            str_display_opt(r.get("before_overall")),
            after_overall,
            str_display_opt(r.get("before_failed_checklist")),
            after_failed,
        ));
    }
    json!({
        "artifact": artifact,
        "markdown": format!("{}\n", md.join("\n")),
    })
}

// ── 9. Render & Blind ───────────────────────────────────────────────────────

pub fn repair_sections_prompt(
    writer_context: &str,
    sections: &Map<String, Value>,
    failures: &[String],
    packages: &str,
    page_limit: i64,
) -> String {
    let bullets = failures
        .iter()
        .map(|f| format!("- {f}"))
        .collect::<Vec<_>>()
        .join("\n");
    let secs = sections
        .iter()
        .map(|(sid, v)| format!("<latex id=\"{sid}\">\n{}\n</latex>", v.as_str().unwrap_or("")))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{writer_context}\n\nThe compiled document failed render QA:\n{bullets}\n\
         Page limit for the body: {page_limit}. Available LaTeX packages (do not use anything else): {packages}.\n\n\
         Sections:\n{secs}\n\nFix every failure with the smallest edits (tighten prose to fit the \
         page limit, rephrase or break long tokens, resize or split tables that \
         overflow). Reply with ONLY the changed sections, each as \
         <latex id=\"<section id>\">...</latex>."
    )
}

pub fn repair_edits_prompt(
    writer_context: &str,
    sections: &Map<String, Value>,
    failures: &[String],
    packages: &str,
    page_limit: i64,
    is_final: bool,
) -> String {
    let bullets = failures
        .iter()
        .map(|f| format!("- {f}"))
        .collect::<Vec<_>>()
        .join("\n");
    let secs = sections
        .iter()
        .map(|(sid, v)| format!("### [{sid}]\n{}", v.as_str().unwrap_or("")))
        .collect::<Vec<_>>()
        .join("\n\n");
    let how = if is_final {
        "The paper is final (role=final): fix only references, floats and layout (add \
         a \\cref to an unreferenced float, float placement, table width, breaks in long \
         tokens); never reword prose and never cut text to fit."
    } else {
        "Fix every failure with minimal targeted edits (tighten prose, break long \
         tokens, resize tables); never remove a result or a figure."
    };
    format!(
        "{writer_context}\n\nThe compiled paper failed render QA:\n{bullets}\n\
         Body page limit: {page_limit}. Packages loaded: {packages}.\n\n\
         Paper (expanded):\n{secs}\n\n{how} Reply ONLY JSON: \
         [{{\"section\":\"<id>\",\"old\":\"exact text\",\"new\":\"replacement\"}}]."
    )
}

pub fn filter_final_repair_edits(
    proposals: &[Value],
    draft_mode: bool,
    draft_macros: Option<&Value>,
) -> Value {
    let mut layout = Vec::new();
    let mut rewrites = Vec::new();
    for pair in proposals {
        let arr = match pair.as_array() {
            Some(a) if a.len() == 2 => a,
            _ => continue,
        };
        let sid = arr[0].as_str().unwrap_or("");
        let edit = &arr[1];
        let old_read = expand_reading(str_field(edit, "old"), draft_mode, draft_macros);
        let new_read = expand_reading(str_field(edit, "new"), draft_mode, draft_macros);
        if pipeline_recipe::prose_words(&old_read) == pipeline_recipe::prose_words(&new_read) {
            layout.push(pair.clone());
        } else {
            let mut obj = edit.as_object().cloned().unwrap_or_default();
            obj.insert("section".into(), Value::String(sid.to_string()));
            obj.insert(
                "reason".into(),
                Value::String(
                    "role=final: render repair may only fix references, floats and layout; this edit rewords prose"
                        .to_string(),
                ),
            );
            rewrites.push(Value::Object(obj));
        }
    }
    json!({ "layout": layout, "rewrites": rewrites })
}

#[allow(clippy::too_many_arguments)]
pub fn finalize_render(
    report: &Map<String, Value>,
    repaired: &[String],
    build: &str,
    main_name: &str,
    baseline_pdf: &str,
    conformance: Option<&Value>,
    appendix_report: Option<&Value>,
    existing: bool,
    doc: &Map<String, Value>,
    original: &Map<String, Value>,
    repair_log: &[Value],
    stale_template_files: &[String],
    page_limit: i64,
) -> Value {
    let mut artifact = report.clone();
    artifact.insert(
        "repaired_sections".into(),
        Value::Array(repaired.iter().cloned().map(Value::String).collect()),
    );
    artifact.insert("build".into(), Value::String(build.to_string()));
    artifact.insert("main".into(), Value::String(main_name.to_string()));
    artifact.insert(
        "baseline_pdf".into(),
        Value::String(baseline_pdf.to_string()),
    );
    artifact.insert(
        "conformance".into(),
        conformance.cloned().unwrap_or(Value::Null),
    );
    artifact.insert(
        "appendix".into(),
        appendix_report.cloned().unwrap_or(Value::Null),
    );
    if existing {
        let mut diff_files = Map::new();
        for (rel, val) in doc {
            if original.get(rel) != Some(val) {
                diff_files.insert(rel.clone(), val.clone());
            }
        }
        artifact.insert("files".into(), Value::Object(diff_files));
        artifact.insert("repair_edits".into(), Value::Array(repair_log.to_vec()));
        artifact.insert(
            "replaced_template_files".into(),
            Value::Array(
                stale_template_files
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
    } else {
        artifact.insert("sections".into(), Value::Object(doc.clone()));
    }

    let overfull_len = report
        .get("overfull")
        .and_then(Value::as_array)
        .map_or(0, |a| a.len());
    let undef_str = report
        .get("undefined")
        .filter(|v| val_truthy(Some(*v)))
        .map(py_repr_value)
        .unwrap_or_else(|| "none".to_string());
    let rep_str = if repaired.is_empty() {
        "none".to_string()
    } else {
        py_repr_str_list(repaired)
    };
    let mut md = vec![
        "# Render QA".to_string(),
        String::new(),
        format!("- compile: {}", str_display_opt(report.get("compile_status"))),
        format!(
            "- pages: {} (body {} / limit {})",
            str_display_opt(report.get("pages")),
            str_display_opt(report.get("body_pages")),
            page_limit
        ),
        format!("- overfull boxes: {overfull_len}"),
        format!("- undefined refs/cites: {undef_str}"),
        format!("- repaired sections: {rep_str}"),
        String::new(),
        "## Failures".to_string(),
        String::new(),
    ];
    let failures: Vec<&Value> = report
        .get("failures")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    if failures.is_empty() {
        md.push("- none".to_string());
    } else {
        for f in failures {
            md.push(format!("- {}", str_display_opt(Some(f))));
        }
    }
    if let Some(app) = appendix_report.filter(|v| !v.is_null()) {
        let secs_len = app
            .get("sections")
            .and_then(Value::as_array)
            .map_or(0, |a| a.len());
        md.push(String::new());
        md.push(format!("## Appendix evidence ({secs_len} planned section(s))"));
        md.push(String::new());
        let rows = app
            .get("rows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if rows.is_empty() {
            md.push("- no appendix".to_string());
        } else {
            for r in rows {
                let st = if val_truthy(r.get("ok")) {
                    "pass"
                } else {
                    "FAIL"
                };
                md.push(format!(
                    "- {}: {st} — {}",
                    str_display_opt(r.get("check")),
                    str_display_opt(r.get("detail")),
                ));
            }
        }
    }
    if existing {
        let mut refused: Vec<&Value> = Vec::new();
        for log in repair_log {
            for r in log.get("refused").and_then(Value::as_array).into_iter().flatten() {
                refused.push(r);
            }
        }
        md.push(String::new());
        md.push(format!("## Refused repair edits ({})", refused.len()));
        md.push(String::new());
        if refused.is_empty() {
            md.push("- none".to_string());
        } else {
            for r in refused {
                let old_clip: String = str_display_opt(r.get("old")).chars().take(160).collect();
                let new_clip: String = str_display_opt(r.get("new")).chars().take(160).collect();
                md.push(format!(
                    "- [{}] {}: {} → {}",
                    str_display_opt(r.get("section")),
                    str_display_opt(r.get("reason")),
                    py_repr_str(&old_clip),
                    py_repr_str(&new_clip),
                ));
            }
        }
    }
    json!({
        "artifact": Value::Object(artifact),
        "markdown": format!("{}\n", md.join("\n")),
    })
}

pub fn blind_markdown(judge_model: &str, result: &Value) -> String {
    let preferred = val_truthy(result.get("preferred"));
    let expl = if !preferred {
        format!(" ({})", pipeline_recipe::blind_explanation(result))
    } else {
        String::new()
    };
    let totals = result.get("totals").unwrap_or(&Value::Null);
    let mut md = vec![
        "# Blind A/B against the previous version".to_string(),
        String::new(),
        format!(
            "Judge: {judge_model}; verdict: **{}**{expl}",
            str_display_opt(result.get("verdict"))
        ),
        String::new(),
        format!(
            "Rubric totals over both orders: new {}, previous {}",
            str_display_opt(totals.get("candidate")),
            str_display_opt(totals.get("baseline")),
        ),
        String::new(),
        "| order | new version at | winner | new scores | previous scores | reason |".to_string(),
        "|---|---|---|---|---|---|".to_string(),
    ];
    for (idx, row) in result
        .get("rounds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        md.push(format!(
            "| {} | {} | {} | {} | {} | {} |",
            idx + 1,
            str_display_opt(row.get("candidate_position")),
            str_display_opt(row.get("winner_position")),
            py_repr_value(row.get("candidate_scores").unwrap_or(&Value::Null)),
            py_repr_value(row.get("baseline_scores").unwrap_or(&Value::Null)),
            str_display_opt(row.get("reason")),
        ));
    }
    format!("{}\n", md.join("\n"))
}

pub fn gate_blind(art: &Value) -> Vec<String> {
    if val_truthy(art.get("preferred")) {
        return Vec::new();
    }
    let scores: Vec<String> = art
        .get("rounds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(idx, row)| {
            format!(
                "order {} (new at position {}): new {}, previous {}",
                idx + 1,
                str_display_opt(row.get("candidate_position")),
                py_repr_value(row.get("candidate_scores").unwrap_or(&Value::Null)),
                py_repr_value(row.get("baseline_scores").unwrap_or(&Value::Null)),
            )
        })
        .collect();
    vec![format!(
        "paper.blind-ab: {} ({}); the new version is delivered only when preferred in both orders. Scores: {}",
        str_display_opt(art.get("verdict")),
        pipeline_recipe::blind_explanation(art),
        scores.join("; ")
    )]
}

// ── 10. Deliver, Audit Provenance & Input Version ───────────────────────────

pub fn audit_provenance(workdir: &Path, paper_dir: &Path) -> ResearchResult<Value> {
    let folder = workdir.join("artifacts");
    let mut artifacts = Map::new();
    for (idx, name) in STAGE_NAMES.iter().enumerate() {
        let p = folder.join(format!("{:02}-{name}.json", idx + 1));
        if p.is_file() {
            let txt = fs::read_to_string(&p).map_err(|e| {
                ResearchError::runtime_error(format!("failed reading {}: {e}", p.display()))
            })?;
            let val: Value = serde_json::from_str(&txt)
                .map_err(|e| ResearchError::value_error(format!("invalid JSON {}: {e}", p.display())))?;
            artifacts.insert((*name).to_string(), val);
        }
    }
    let intake = artifacts
        .get("intake")
        .ok_or_else(|| ResearchError::key_error("intake"))?;
    let brief = intake
        .get("brief")
        .ok_or_else(|| ResearchError::key_error("brief"))?;
    let draft_mode = val_truthy(brief.get("draft"));
    let draft_text = if draft_mode {
        let source_dir = workdir.join("source");
        if source_dir.is_dir() {
            let main = intake
                .get("draft")
                .and_then(|d| d.get("main"))
                .and_then(Value::as_str)
                .unwrap_or("main.tex");
            existing_draft::expand_tex(&source_dir, main)?
        } else {
            artifacts
                .get("draft")
                .and_then(|d| d.get("files"))
                .and_then(Value::as_object)
                .map(|m| {
                    m.values()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        }
    } else {
        String::new()
    };

    let dossier = artifacts.get("dossier").unwrap_or(&Value::Null);
    let novelty = artifacts.get("novelty").unwrap_or(&Value::Null);
    let mut bib_keys_set: BTreeSet<String> = dossier
        .get("bib_keys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    if !draft_mode {
        for row in novelty.get("rows").and_then(Value::as_array).into_iter().flatten() {
            if let Some(k) = row.get("bib_key").and_then(Value::as_str) {
                bib_keys_set.insert(k.to_string());
            }
        }
    }
    let bib_keys: Vec<String> = bib_keys_set.into_iter().collect();

    let mut outputs = Map::new();
    if draft_mode {
        if let Some(rev_edits) = artifacts
            .get("revise")
            .and_then(|r| r.get("applied_edits"))
            .and_then(Value::as_array)
        {
            for (idx, edit) in rev_edits.iter().enumerate() {
                outputs.insert(
                    format!("revise edit {} [{}]", idx + 1, str_display_opt(edit.get("section"))),
                    Value::String(str_field(edit, "new").to_string()),
                );
            }
        }
        let mut render_edits = Vec::new();
        for log in artifacts
            .get("render")
            .and_then(|r| r.get("repair_edits"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            for row in log.get("applied").and_then(Value::as_array).into_iter().flatten() {
                render_edits.push(row);
            }
        }
        for (idx, edit) in render_edits.iter().enumerate() {
            outputs.insert(
                format!("render edit {} [{}]", idx + 1, str_display_opt(edit.get("section"))),
                Value::String(str_field(edit, "new").to_string()),
            );
        }
        for stage in ["revise", "render"] {
            if let Some(files) = artifacts
                .get(stage)
                .and_then(|s| s.get("files"))
                .and_then(Value::as_object)
            {
                for (rel, txt) in files {
                    outputs.insert(format!("{stage} file {rel}"), txt.clone());
                }
            }
        }
    } else {
        for stage in ["draft", "revise", "render"] {
            if let Some(secs) = artifacts
                .get(stage)
                .and_then(|s| s.get("sections"))
                .and_then(Value::as_object)
            {
                for (sid, txt) in secs {
                    outputs.insert(format!("{stage} section {sid}"), txt.clone());
                }
            }
        }
    }

    let report = if outputs.is_empty() {
        json!({
            "unsourced": [],
            "rounded": [],
            "checked": { "numbers": 0, "citations": 0 },
        })
    } else {
        let draft_files = artifacts
            .get("draft")
            .and_then(|d| d.get("files"))
            .and_then(Value::as_object);
        let sources = provenance_sources(paper_dir, draft_mode, draft_files, &draft_text, dossier);
        let pool = provenance::SourcePool::new(&sources, &bib_keys);
        provenance::check_with_pool(&outputs, &pool, true)
    };

    let mut stage_keys: Vec<String> = artifacts.keys().cloned().collect();
    stage_keys.sort();
    let mut output_keys: Vec<String> = outputs.keys().cloned().collect();
    output_keys.sort();

    let mut out = report.as_object().cloned().unwrap_or_default();
    out.insert(
        "workdir".into(),
        Value::String(workdir.to_string_lossy().to_string()),
    );
    out.insert(
        "stages".into(),
        Value::Array(stage_keys.into_iter().map(Value::String).collect()),
    );
    out.insert(
        "outputs".into(),
        Value::Array(output_keys.into_iter().map(Value::String).collect()),
    );
    Ok(Value::Object(out))
}

pub fn delivery_pdf_errors(
    pdf_path: &Path,
    pdf_sha256_override: Option<&str>,
    render: &Value,
    needs_venue: bool,
) -> Vec<String> {
    if !pdf_path.is_file() {
        return vec!["delivered PDF is missing".to_string()];
    }
    let digest = match pdf_sha256_override {
        Some(h) if !h.is_empty() => h.to_string(),
        _ => match file_sha256(pdf_path) {
            Ok(h) => h,
            Err(_) => return vec!["delivered PDF is missing".to_string()],
        },
    };
    if digest != str_field(render, "pdf_sha256") {
        return vec!["delivered PDF differs from the render-QA PDF".to_string()];
    }
    let conformance = render.get("conformance").filter(|v| !v.is_null());
    let required = needs_venue || conformance.is_some();
    let inspected_hash = conformance
        .and_then(|c| c.get("pdf_sha256"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if required && inspected_hash.is_empty() {
        return vec!["template-conformance PDF hash is missing".to_string()];
    }
    if !inspected_hash.is_empty() && digest != inspected_hash {
        return vec!["delivered PDF differs from the template-conformance PDF".to_string()];
    }
    Vec::new()
}

#[allow(clippy::too_many_arguments)]
pub fn build_delivery_manifest(
    brief: &Value,
    pdf_name: &str,
    pdf_sha256: &str,
    intake: &Value,
    dossier: &Value,
    evidence: Option<&Value>,
    critique: &Value,
    revise: &Value,
    render: &Value,
    blind: &Value,
    provenance_report: &Value,
    references_report: &Value,
    models_by_call: &Value,
    delivered_at: f64,
) -> Value {
    let kit = intake.get("kit").unwrap_or(&Value::Null);
    let mut template_obj = Map::new();
    for key in [
        "edition",
        "target_edition",
        "conference",
        "landing_page",
        "source_url",
        "upstream_commit",
        "archive_sha256",
        "pinned_archive_sha256",
        "pinned_on",
        "kit",
        "year",
        "page_limit",
        "page_limit_source",
        "anonymity",
        "submission_ready",
        "draft_label",
    ] {
        template_obj.insert(key.to_string(), kit.get(key).cloned().unwrap_or(Value::Null));
    }
    let conf = render.get("conformance").unwrap_or(&Value::Null);
    let mut conf_obj = Map::new();
    for key in [
        "edition",
        "stage",
        "passed",
        "submission_ready",
        "draft_label",
        "rows",
        "portfolio",
        "limitations",
        "policy_conflicts",
        "pdf_sha256",
        "manual_review",
    ] {
        conf_obj.insert(key.to_string(), conf.get(key).cloned().unwrap_or(Value::Null));
    }
    let draft = intake.get("draft").filter(|v| val_truthy(Some(*v)));
    let final_review = revise
        .get("final_review")
        .filter(|v| val_truthy(Some(*v)))
        .or_else(|| critique.get("review"))
        .unwrap_or(&Value::Null);
    let final_verdict = revise
        .get("final_verdict")
        .filter(|v| val_truthy(Some(*v)))
        .or_else(|| critique.get("verdict"))
        .unwrap_or(&Value::Null);
    let init_review = critique.get("review").unwrap_or(&Value::Null);

    json!({
        "title": brief.get("title").cloned().unwrap_or(Value::Null),
        "type": brief.get("type").cloned().unwrap_or(Value::Null),
        "pdf": pdf_name,
        "pdf_sha256": pdf_sha256,
        "template": Value::Object(template_obj),
        "conformance": Value::Object(conf_obj),
        "mode": if draft.is_some() { "revised existing draft" } else { "written from the dossier" },
        "replaced_template_files": draft
            .and_then(|d| d.get("stale_template_files"))
            .cloned()
            .unwrap_or_else(|| json!([])),
        "models_by_call": models_by_call,
        "review": {
            "scores": final_review.get("scores").cloned().unwrap_or(Value::Null),
            "overall": final_review.get("overall").cloned().unwrap_or(Value::Null),
            "verdict": final_verdict,
        },
        "initial_review": {
            "scores": init_review.get("scores").cloned().unwrap_or(Value::Null),
            "overall": init_review.get("overall").cloned().unwrap_or(Value::Null),
            "verdict": critique.get("verdict").cloned().unwrap_or(Value::Null),
        },
        "revision_rounds": revise.get("rounds").and_then(Value::as_array).map_or(0, |a| a.len()),
        "blind": {
            "verdict": blind.get("verdict").cloned().unwrap_or(Value::Null),
            "rounds": blind.get("rounds").cloned().unwrap_or(Value::Null),
        },
        "render": {
            "pages": render.get("pages").cloned().unwrap_or(Value::Null),
            "body_pages": render.get("body_pages").cloned().unwrap_or(Value::Null),
            "page_limit": render.get("page_limit").cloned().unwrap_or(Value::Null),
        },
        "experiment_requests": evidence
            .and_then(|e| e.get("requests"))
            .and_then(Value::as_array)
            .map_or(0, |a| a.len()),
        "awaiting_owner": dossier.get("awaiting_owner").cloned().unwrap_or_else(|| json!([])),
        "provenance": {
            "checked": provenance_report.get("checked").cloned().unwrap_or(Value::Null),
            "unsourced": [],
            "rounded": provenance_report.get("rounded").cloned().unwrap_or_else(|| json!([])),
        },
        "references": references_report,
        "delivered_at": delivered_at,
    })
}

pub fn gate_deliver(art: &Value, render: &Value, needs_venue: bool) -> Vec<String> {
    if let Some(fails) = art.get("failures").and_then(Value::as_array).filter(|a| !a.is_empty()) {
        return fails.iter().map(|v| str_display_opt(Some(v))).collect();
    }
    if let Some(unsourced) = art
        .get("provenance")
        .and_then(|p| p.get("unsourced"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        return unsourced.iter().map(provenance::describe).collect();
    }
    let report = match art.get("references").filter(|v| !v.is_null()) {
        Some(r) => r,
        None => {
            return vec![
                "deliver.references: no citation verification report; delivery \
                 requires every cited key verified against the bibliography"
                    .to_string()
            ];
        }
    };
    let refused: Vec<String> = report
        .get("rows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|row| str_field(row, "status") != "verified")
        .map(venue::reference_describe)
        .collect();
    let rep_fails: Vec<String> = report
        .get("failures")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|v| str_display_opt(Some(v)))
        .collect();
    if !refused.is_empty() || !rep_fails.is_empty() {
        return if !rep_fails.is_empty() {
            rep_fails
        } else {
            refused
        };
    }
    delivery_pdf_errors(Path::new(str_field(art, "pdf")), None, render, needs_venue)
}

pub fn input_version(
    package_dir: &Path,
    paper_dir: &Path,
    intake: &Value,
    portfolio_policy: Option<&Value>,
    rules: &[Value],
) -> ResearchResult<String> {
    let mut dossier_inputs: BTreeMap<String, Value> = BTreeMap::new();
    let mut add_file = |p: PathBuf| {
        if p.is_file() {
            if let Ok(h) = file_sha256(&p) {
                dossier_inputs.insert(p.to_string_lossy().to_string(), Value::String(h));
            }
        }
    };
    let dossier_path = paper_dir.join("dossier.json");
    add_file(dossier_path.clone());
    let raw: Value = if dossier_path.is_file() {
        fs::read_to_string(&dossier_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    let bib_rel = raw
        .get("bib")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("references.bib");
    add_file(paper_dir.join(bib_rel));
    let app_path = paper_dir.join("appendix_plan.json");
    add_file(app_path.clone());
    let app_plan: Value = fs::read_to_string(&app_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    for rel in appendix::plan_paths(&app_plan) {
        add_file(paper_dir.join(rel));
    }
    for fact in raw.get("facts").and_then(Value::as_array).into_iter().flatten() {
        for rel in pipeline_recipe::source_paths(fact) {
            add_file(paper_dir.join(rel));
        }
    }
    for fig in raw.get("figures").and_then(Value::as_array).into_iter().flatten() {
        if let Some(rel) = fig.get("file").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            add_file(paper_dir.join(rel));
        }
    }

    let lib_root = package_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(package_dir);
    let mut impl_paths: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = fs::read_dir(package_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() {
                if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                    if ext == "py" || ext == "json" {
                        impl_paths.push(p);
                    }
                }
            }
        }
    }
    if let Ok(rd) = fs::read_dir(package_dir.join("calibration")) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("json") {
                impl_paths.push(p);
            }
        }
    }
    let critic_py = lib_root.join("production").join("critic.py");
    if critic_py.is_file() {
        impl_paths.push(critic_py);
    }
    impl_paths.sort();
    let mut impl_digest = Map::new();
    for p in impl_paths {
        if p.is_file() {
            if let Ok(rel) = p.strip_prefix(lib_root) {
                if let Ok(h) = file_sha256(&p) {
                    impl_digest.insert(rel.to_string_lossy().replace('\\', "/"), Value::String(h));
                }
            }
        }
    }

    let kit = intake.get("kit").unwrap_or(&Value::Null);
    let mut kit_sub = Map::new();
    for k in ["upstream_commit", "archive_sha256", "files"] {
        kit_sub.insert(k.to_string(), kit.get(k).cloned().unwrap_or(Value::Null));
    }
    let mut dossier_obj = Map::new();
    for (k, v) in dossier_inputs {
        dossier_obj.insert(k, v);
    }

    let payload = json!({
        "brief": intake.get("brief").cloned().unwrap_or(Value::Null),
        "owner_directives": intake.get("owner_directives").cloned().unwrap_or(Value::Null),
        "portfolio_policy": portfolio_policy.cloned().unwrap_or(Value::Null),
        "rules": rules,
        "kit": Value::Object(kit_sub),
        "draft": intake.get("draft").cloned().unwrap_or(Value::Null),
        "dossier_inputs": Value::Object(dossier_obj),
        "implementation": Value::Object(impl_digest),
    });
    Ok(canonical_digest(&payload))
}
