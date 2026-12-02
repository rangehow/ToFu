use crate::common::{py_round, py_str, py_str_or_empty};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

pub const INFRA_CATEGORIES: &[&str] =
    &["env_missing", "aborted", "timeout", "chrome", "infra", "io"];
pub const COMPOSITION_CATEGORIES: &[&str] = &["lint", "unknown", "continuity_failure"];
const TAIL: usize = 1500;
const REPORT_SECTIONS: &[&str] = &["lint", "runtime", "layout"];

fn rendered_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"rendered in ([0-9.]+)s").expect("valid regex"))
}

pub fn is_infra_category(category: &str) -> bool {
    INFRA_CATEGORIES.contains(&category)
}

pub fn classify_failure(category: &str, err: &str, out: &str) -> String {
    if !category.is_empty() {
        return category.to_string();
    }
    let blob = format!("{err}\n{out}").to_ascii_lowercase();
    if blob.contains("ffmpeg not found") || blob.contains("ffprobe not found") {
        return "env_missing".to_string();
    }
    if blob.contains("chrome") || blob.contains("browser") || blob.contains("puppeteer") {
        return "chrome".to_string();
    }
    if blob.contains("cgroup memory")
        || blob.contains("out of memory")
        || blob.split_whitespace().any(|w| w == "oom")
        || blob.contains("enomem")
    {
        return "infra".to_string();
    }
    "unknown".to_string()
}

pub fn collect_findings(data: &Value) -> (Vec<Value>, bool) {
    let Some(obj) = data.as_object() else {
        return (Vec::new(), false);
    };
    let mut findings: Vec<Value> = Vec::new();
    let mut saw = false;
    if let Some(arr) = obj.get("findings").and_then(Value::as_array) {
        findings.extend(arr.iter().cloned());
        saw = true;
    }
    for key in REPORT_SECTIONS {
        if let Some(arr) = obj
            .get(*key)
            .and_then(|s| s.get("findings"))
            .and_then(Value::as_array)
        {
            for f in arr {
                let mut item = f.clone();
                if let Some(m) = item.as_object_mut() {
                    m.entry("_section".to_string())
                        .or_insert_with(|| Value::String((*key).to_string()));
                }
                findings.push(item);
            }
            saw = true;
        }
    }
    (findings, saw)
}

fn tail_chars(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        chars[chars.len() - max..].iter().collect()
    }
}

pub fn evaluate_gate_output(
    subcmd: &str,
    rc: Option<i64>,
    out: &str,
    err: &str,
    elapsed: f64,
    pre_category: &str,
) -> Value {
    evaluate_gate_output_with(subcmd, rc, out, err, elapsed, pre_category, None)
}

pub fn evaluate_gate_output_with(
    subcmd: &str,
    rc: Option<i64>,
    out: &str,
    err: &str,
    elapsed: f64,
    pre_category: &str,
    override_saw_report: Option<bool>,
) -> Value {
    if !pre_category.is_empty() {
        let src = if !err.is_empty() { err } else { out };
        return json!({
            "ok": false,
            "category": pre_category,
            "detail": tail_chars(src, TAIL),
        });
    }
    let mut findings: Vec<Value> = Vec::new();
    let mut parse_note = String::new();
    let mut saw_report = false;
    let mut report_ok: Option<bool> = None;

    match serde_json::from_str::<Value>(out) {
        Ok(data) => {
            let (f, saw) = collect_findings(&data);
            findings = f;
            saw_report = override_saw_report.unwrap_or(saw);
            if saw_report {
                if let Some(b) = data.get("ok").and_then(Value::as_bool) {
                    report_ok = Some(b);
                }
            }
        }
        Err(_) => {
            parse_note = "non-json output; gated on exit code".to_string();
        }
    }

    let mut errors: Vec<Value> = findings
        .iter()
        .filter(|f| f.get("severity").and_then(Value::as_str) == Some("error"))
        .cloned()
        .collect();

    let ok = if report_ok == Some(true) && errors.is_empty() {
        true
    } else {
        rc == Some(0) && errors.is_empty()
    };

    let category = if !ok && errors.is_empty() {
        let detail_src = if !err.is_empty() { err } else { out }.trim();
        let detail_tail = tail_chars(detail_src, TAIL);
        let rc_str = rc
            .map(|v| v.to_string())
            .unwrap_or_else(|| "None".to_string());
        let suffix = if detail_tail.is_empty() {
            String::new()
        } else {
            format!(": {detail_tail}")
        };
        let synth = json!({
            "message": format!("{subcmd} failed (exit {rc_str}) without a machine-readable finding{suffix}"),
            "severity": "error",
        });
        errors.push(synth.clone());
        findings.push(synth);
        if !saw_report && parse_note.is_empty() {
            parse_note = "report carried no recognisable findings section".to_string();
        }
        if subcmd == "lint" {
            "lint".to_string()
        } else {
            classify_failure(pre_category, err, out)
        }
    } else if !ok {
        "lint".to_string()
    } else {
        String::new()
    };

    let error_msgs: Vec<String> = errors
        .iter()
        .map(|f| py_str_or_empty(f.get("message")))
        .collect();
    let warn_msgs: Vec<String> = findings
        .iter()
        .filter(|f| f.get("severity").and_then(Value::as_str) == Some("warning"))
        .map(|f| py_str_or_empty(f.get("message")))
        .collect();
    let fix_hints: Vec<String> = errors
        .iter()
        .filter_map(|f| {
            let h = f.get("fixHint")?;
            let s = py_str(h);
            if s.is_empty() || h.is_null() {
                None
            } else {
                Some(s)
            }
        })
        .collect();
    let detail = if !parse_note.is_empty() {
        parse_note
    } else if !ok {
        tail_chars(err, TAIL)
    } else {
        String::new()
    };
    let report_override_warn = report_ok == Some(true) && errors.is_empty() && rc != Some(0);
    json!({
        "ok": ok,
        "category": category,
        "errors": error_msgs,
        "warnings": warn_msgs,
        "fix_hints": fix_hints,
        "detail": detail,
        "elapsed": py_round(elapsed, 2),
        "report_override_warn": report_override_warn,
    })
}

pub fn parse_render_elapsed(stdout: &str) -> Option<f64> {
    rendered_re()
        .captures(stdout)
        .and_then(|c| c[1].parse::<f64>().ok())
}
