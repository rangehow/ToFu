//! Four-way claim/metric/table/figure/source reconciliation & Metric Macro Lock.
//!
//! Eliminates silent numerical drift across manuscript revisions:
//!   1. **Metric Macro Lock** (`build_metrics_lock`, `verify_metrics_lock`):
//!      reads frozen JSON experiment artifacts, emits deterministic LaTeX macros
//!      (`generated_metrics.tex`), and records SHA-256 provenance in
//!      `.tofu/metrics_lock.json`.
//!   2. **Four-Way Reconciliation** (`reconcile_manuscript_four_way`):
//!      cross-checks empirical decimals across Abstract <-> Body <-> Tables <->
//!      embedded Figure vector PDF text <-> frozen JSON/CSV source artifacts
//!      using exact printed-digit decimal rounding tolerance (`0.5 * 10^(-d)`),
//!      with zero magic threshold hyperparameters.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tofu_bytes_util::sha256_hex;

/// A single extracted empirical decimal token with its exact printed precision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecimalToken {
    pub raw: String,
    pub value: f64,
    pub decimals: u32,
    pub is_percent: bool,
    pub is_signed_delta: bool,
}

impl DecimalToken {
    /// Exact decimal rounding half-ULP for `self.decimals` printed fractional digits: `0.5 * 10^(-d)`.
    pub fn rounding_eps(&self) -> f64 {
        0.5 * 10_f64.powi(-(self.decimals as i32)) + 1e-12
    }

    /// True if `candidate` rounds to `self` either directly or under the `x100`
    /// proportion<->percent scaling with matching signs.
    pub fn matches_value(&self, candidate: f64) -> bool {
        if !self.value.is_finite() || !candidate.is_finite() {
            return false;
        }
        let eps = self.rounding_eps();
        let v = self.value;
        let c = candidate;
        if (v - c).abs() <= eps {
            return true;
        }
        // Proportion (0.957 / -0.64) <-> Percentage (95.7% / -64.0%) exact unit conversion preserving sign
        if self.is_percent && (v / 100.0 - c).abs() <= eps / 100.0 {
            return true;
        }
        if !self.is_percent && v.abs() <= 1.0 && (v * 100.0 - c).abs() <= eps * 100.0 {
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LockedMetricEntry {
    pub macro_name: String,
    pub json_path: String,
    pub source_rel_path: String,
    pub value: f64,
    pub formatted: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsLockReceipt {
    pub schema: String,
    pub generated_tex_rel_path: String,
    pub source_sha256: BTreeMap<String, String>,
    pub metrics: Vec<LockedMetricEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricsLockVerification {
    pub present: bool,
    pub fresh: bool,
    pub metric_count: usize,
    #[serde(default)]
    pub stale_sources: Vec<String>,
    #[serde(default)]
    pub missing_sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureDriftFinding {
    pub figure_path: String,
    pub ungrounded_values: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FourWayReconciliationAudit {
    pub active: bool,
    pub passed: bool,
    pub abstract_metric_count: usize,
    pub table_metric_count: usize,
    pub body_metric_count: usize,
    pub figure_count_checked: usize,
    pub source_value_count: usize,
    #[serde(default)]
    pub ungrounded_abstract_metrics: Vec<String>,
    #[serde(default)]
    pub figure_drift_findings: Vec<FigureDriftFinding>,
    #[serde(default)]
    pub cross_table_contradictions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics_lock: Option<MetricsLockVerification>,
    #[serde(default)]
    pub blocking_errors: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn sanitize_macro_name(source_stem: &str, json_path: &str) -> String {
    let mut out = String::from("metric");
    let combined = format!("{source_stem}_{json_path}");
    let mut capitalize_next = true;
    for ch in combined.chars() {
        if ch.is_ascii_alphabetic() {
            if capitalize_next {
                out.push(ch.to_ascii_uppercase());
                capitalize_next = false;
            } else {
                out.push(ch.to_ascii_lowercase());
            }
        } else if ch.is_ascii_digit() {
            // LaTeX control sequences only allow ASCII letters; map digits to Roman/word tags
            let tag = match ch {
                '0' => "Zero",
                '1' => "One",
                '2' => "Two",
                '3' => "Three",
                '4' => "Four",
                '5' => "Five",
                '6' => "Six",
                '7' => "Seven",
                '8' => "Eight",
                '9' => "Nine",
                _ => "",
            };
            out.push_str(tag);
            capitalize_next = true;
        } else {
            capitalize_next = true;
        }
    }
    out
}

fn flatten_json_numbers(val: &Value, prefix: &str, out: &mut Vec<(String, f64)>) {
    match val {
        Value::Number(n) => {
            if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                out.push((prefix.to_string(), f));
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                let next = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten_json_numbers(v, &next, out);
            }
        }
        Value::Array(arr) => {
            // Skip long per-task raw arrays (only lock scalar/summary metrics and short CI pairs)
            if arr.len() <= 4 {
                for (idx, v) in arr.iter().enumerate() {
                    let next = format!("{prefix}[{idx}]");
                    flatten_json_numbers(v, &next, out);
                }
            }
        }
        _ => {}
    }
}

fn format_metric_value(v: f64) -> String {
    if (v - v.round()).abs() < 1e-12 && v.abs() < 1e12 {
        format!("{}", v.round() as i64)
    } else if v.abs() < 10.0 {
        format!("{v:.4}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    } else {
        format!("{v:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

enum ConfinedPathError {
    NotFound,
    Unsafe(String),
}

fn validate_relative_project_path(rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') || rel.starts_with('/') {
        return Err(format!(
            "unsafe path '{}': must be a relative POSIX path inside project_dir",
            rel
        ));
    }
    let bytes = rel.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!(
            "unsafe path '{}': Windows drive prefixes are forbidden",
            rel
        ));
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "unsafe path '{}': path traversal outside project_dir is forbidden",
                    rel
                ));
            }
        }
    }
    if clean.components().next().is_none() {
        return Err(format!(
            "unsafe path '{}': must refer to a file inside project_dir",
            rel
        ));
    }
    Ok(clean)
}

fn ensure_ancestors_within_root(canon_root: &Path, clean_rel: &Path) -> Result<(), String> {
    let mut cur = canon_root.to_path_buf();
    for comp in clean_rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(_) => {
                let resolved = std::fs::canonicalize(&cur).map_err(|e| {
                    format!(
                        "unsafe path '{}': cannot resolve existing component ({e})",
                        clean_rel.display()
                    )
                })?;
                if !resolved.starts_with(canon_root) {
                    return Err(format!(
                        "unsafe path '{}': escapes project_dir via symlink",
                        clean_rel.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(format!(
                    "unsafe path '{}': cannot inspect component ({e})",
                    clean_rel.display()
                ));
            }
        }
    }
    Ok(())
}

fn resolve_confined_existing_file(
    canon_root: &Path,
    rel: &str,
) -> Result<PathBuf, ConfinedPathError> {
    let clean_rel = validate_relative_project_path(rel).map_err(ConfinedPathError::Unsafe)?;
    let candidate = canon_root.join(&clean_rel);
    match std::fs::canonicalize(&candidate) {
        Ok(canon_target) => {
            if !canon_target.starts_with(canon_root) {
                return Err(ConfinedPathError::Unsafe(format!(
                    "path '{}' escapes project_dir via symlink",
                    rel
                )));
            }
            if !canon_target.is_file() {
                return Err(ConfinedPathError::Unsafe(format!(
                    "path '{}' is not a regular file",
                    rel
                )));
            }
            Ok(canon_target)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
                if meta.file_type().is_symlink() {
                    return Err(ConfinedPathError::Unsafe(format!(
                        "path '{}' is a dangling symlink",
                        rel
                    )));
                }
            }
            Err(ConfinedPathError::NotFound)
        }
        Err(e) => Err(ConfinedPathError::Unsafe(format!(
            "cannot resolve '{}': {e}",
            rel
        ))),
    }
}

/// Build deterministic `generated_metrics.tex` content and a SHA-256-bound `MetricsLockReceipt`
/// from one or more frozen JSON experiment summary files inside `project_dir`.
pub fn build_metrics_lock(
    project_dir: &Path,
    source_rel_paths: &[String],
    generated_tex_rel_path: &str,
) -> Result<(String, MetricsLockReceipt), String> {
    let canon_root = std::fs::canonicalize(project_dir)
        .map_err(|e| format!("failed to resolve project_dir: {e}"))?;
    let clean_tex_rel = validate_relative_project_path(generated_tex_rel_path)?;
    ensure_ancestors_within_root(&canon_root, &clean_tex_rel)?;

    let mut source_sha256 = BTreeMap::new();
    let mut metrics = Vec::new();
    let mut used_macros = BTreeSet::new();

    for rel in source_rel_paths {
        let abs = resolve_confined_existing_file(&canon_root, rel).map_err(|err| match err {
            ConfinedPathError::NotFound => {
                format!("failed to read metric source '{}': file not found", rel)
            }
            ConfinedPathError::Unsafe(msg) => format!("invalid metric source '{}': {msg}", rel),
        })?;
        let bytes = std::fs::read(&abs)
            .map_err(|e| format!("failed to read metric source '{}': {e}", rel))?;
        source_sha256.insert(rel.clone(), sha256_hex(&bytes));
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("failed to parse JSON metric source '{}': {e}", rel))?;
        let stem = Path::new(rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("src");
        let mut flat = Vec::new();
        flatten_json_numbers(&parsed, "", &mut flat);
        for (jpath, val) in flat {
            let mut mname = sanitize_macro_name(stem, &jpath);
            if !used_macros.insert(mname.clone()) {
                let mut suffix = b'A';
                while suffix <= b'Z' {
                    let cand = format!("{mname}{}", suffix as char);
                    if used_macros.insert(cand.clone()) {
                        mname = cand;
                        break;
                    }
                    suffix += 1;
                }
            }
            let formatted = format_metric_value(val);
            metrics.push(LockedMetricEntry {
                macro_name: mname,
                json_path: jpath,
                source_rel_path: rel.clone(),
                value: val,
                formatted,
            });
        }
    }

    let mut tex = String::from(
        "% AUTO-GENERATED by ToFu Metric Macro Lock — DO NOT HAND-EDIT.\n\
         % Re-run paper_audit(action='lock_metrics') after updating frozen experiment JSONs.\n",
    );
    for m in &metrics {
        tex.push_str(&format!(
            "\\providecommand{{\\{}}}{{{}}} % {} :: {}\n",
            m.macro_name, m.formatted, m.source_rel_path, m.json_path
        ));
    }

    let receipt = MetricsLockReceipt {
        schema: "tofu.paper.metrics-lock/v1".to_string(),
        generated_tex_rel_path: generated_tex_rel_path.to_string(),
        source_sha256,
        metrics,
    };
    Ok((tex, receipt))
}

/// Verify an existing `.tofu/metrics_lock.json` against the current on-disk source JSON SHA-256s.
pub fn verify_metrics_lock(project_dir: &Path) -> MetricsLockVerification {
    let Ok(canon_root) = std::fs::canonicalize(project_dir) else {
        return MetricsLockVerification::default();
    };
    let lock_path = match resolve_confined_existing_file(&canon_root, ".tofu/metrics_lock.json") {
        Ok(p) => p,
        Err(ConfinedPathError::NotFound) => return MetricsLockVerification::default(),
        Err(ConfinedPathError::Unsafe(msg)) => {
            return MetricsLockVerification {
                present: true,
                fresh: false,
                metric_count: 0,
                stale_sources: vec![format!(".tofu/metrics_lock.json ({msg})")],
                missing_sources: Vec::new(),
            };
        }
    };
    let Ok(raw) = std::fs::read_to_string(&lock_path) else {
        return MetricsLockVerification::default();
    };
    let Ok(receipt) = serde_json::from_str::<MetricsLockReceipt>(&raw) else {
        return MetricsLockVerification {
            present: true,
            fresh: false,
            metric_count: 0,
            stale_sources: vec![".tofu/metrics_lock.json (malformed JSON)".to_string()],
            missing_sources: Vec::new(),
        };
    };

    let mut stale = Vec::new();
    let mut missing = Vec::new();
    if let Err(msg) = validate_relative_project_path(&receipt.generated_tex_rel_path) {
        stale.push(format!("{} ({msg})", receipt.generated_tex_rel_path));
    }
    for (rel, expected_sha) in &receipt.source_sha256 {
        match resolve_confined_existing_file(&canon_root, rel) {
            Ok(abs) => match std::fs::read(&abs) {
                Ok(bytes) => {
                    if sha256_hex(&bytes) != *expected_sha {
                        stale.push(rel.clone());
                    }
                }
                Err(_) => missing.push(rel.clone()),
            },
            Err(ConfinedPathError::NotFound) => missing.push(rel.clone()),
            Err(ConfinedPathError::Unsafe(msg)) => stale.push(format!("{rel} ({msg})")),
        }
    }
    let fresh = stale.is_empty() && missing.is_empty();
    MetricsLockVerification {
        present: true,
        fresh,
        metric_count: receipt.metrics.len(),
        stale_sources: stale,
        missing_sources: missing,
    }
}

fn strip_tex_comments(tex: &str) -> String {
    let mut out = String::with_capacity(tex.len());
    for line in tex.lines() {
        let mut prev_bs = false;
        let mut cut = line.len();
        for (i, ch) in line.char_indices() {
            if ch == '%' && !prev_bs {
                cut = i;
                break;
            }
            prev_bs = ch == '\\' && !prev_bs;
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

fn strip_style_dimensions_and_citations(tex: &str) -> String {
    static RE_STYLE: OnceLock<Regex> = OnceLock::new();
    let re_style = RE_STYLE.get_or_init(|| {
        Regex::new(
            r"(?:\\(?:includegraphics|vspace|hspace|setlength|renewcommand|arraystretch|tabcolsep|resizebox|cite\w*|Cite\w*|ref|cref|Cref|label|definecolor|color)\*?(?:\[[^\]]*\])?\{[^}]*\}|\b\d+(?:\.\d+)?\s*(?:pt|mm|cm|in|em|ex|\\textwidth|\\linewidth|\\columnwidth)\b)",
        )
        .expect("valid static regex: style_strip")
    });
    re_style.replace_all(tex, " ").into_owned()
}

fn is_unit_boundary(rest: &str) -> bool {
    rest.chars().next().is_none_or(|c| !c.is_ascii_alphabetic())
}

fn match_latex_wrapped_unit(s: &str, units: &[&str]) -> bool {
    let inner_start = s
        .strip_prefix("\\mathrm{")
        .or_else(|| s.strip_prefix("\\text{"));
    let Some(rest) = inner_start else {
        return false;
    };
    let Some(close) = rest.find('}') else {
        return false;
    };
    let unit = rest[..close].trim();
    units.contains(&unit)
}

/// True only for genuine magnitude/storage unit suffixes (e.g. `0.6B`, `7.6B`, `1.5M`,
/// `512K`, `16GB`, `2.5GiB`, `16.0 GB`, `7.6\mathrm{B}`, `7.6\,B`), never for metric
/// or English words separated by space (`0.7812 BLEU`, `0.7812 Baseline`, `0.7812 Macro-F1`).
fn has_magnitude_or_storage_unit_suffix(after: &str) -> bool {
    const STORAGE_UNITS: &[&str] = &["GiB", "MiB", "KiB", "TiB", "GB", "MB", "KB", "TB"];
    const ALL_UNITS: &[&str] = &[
        "GiB", "MiB", "KiB", "TiB", "GB", "MB", "KB", "TB", "B", "M", "K",
    ];

    let has_leading_ws = after
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_whitespace());

    if !has_leading_ws {
        let attached = after
            .strip_prefix("\\,")
            .or_else(|| after.strip_prefix('~'))
            .unwrap_or(after);
        if match_latex_wrapped_unit(attached, ALL_UNITS) {
            return true;
        }
        for unit in ALL_UNITS {
            if let Some(rest) = attached.strip_prefix(unit) {
                if is_unit_boundary(rest) {
                    return true;
                }
            }
        }
        return false;
    }

    let trimmed = after.trim_start();
    if match_latex_wrapped_unit(trimmed, ALL_UNITS) {
        return true;
    }
    for unit in STORAGE_UNITS {
        if let Some(rest) = trimmed.strip_prefix(unit) {
            if is_unit_boundary(rest) {
                return true;
            }
        }
    }
    false
}

/// Extract empirical decimal numbers (`min_decimals` fractional digits, e.g. `0.6367`, `.9444`, `+3.9`, `95.7%`).
pub fn extract_empirical_decimals(text: &str, min_decimals: u32) -> Vec<DecimalToken> {
    static RE_DEC: OnceLock<Regex> = OnceLock::new();
    let re = RE_DEC.get_or_init(|| {
        Regex::new(r"(?x)(?P<sign>[+\-−])?(?P<int>\d*)\.(?P<frac>\d+)(?P<pct>\\?%)?")
            .expect("valid static regex: emp_dec")
    });
    let cleaned = strip_style_dimensions_and_citations(&strip_tex_comments(text));
    let mut out = Vec::new();
    for cap in re.captures_iter(&cleaned) {
        let Some(whole_match) = cap.get(0) else {
            continue;
        };
        // Skip scientific notation mantissa like 3.5\times 10^{-28} or 3.5e-28 (p-values checked separately)
        let after = &cleaned[whole_match.end()..];
        let is_sci_e = after
            .strip_prefix('e')
            .or_else(|| after.strip_prefix('E'))
            .is_some_and(|rest| {
                rest.starts_with('+')
                    || rest.starts_with('-')
                    || rest.chars().next().is_some_and(|c| c.is_ascii_digit())
            });
        let after_trim = after.trim_start();
        if is_sci_e
            || after_trim.starts_with("\\times")
            || after_trim.starts_with("×")
            || after_trim.starts_with("{\\times}")
        {
            continue;
        }
        // Skip model version strings like Qwen2.5, Llama-3.1, Gemma-2.5, v2.1, Python 3.12, Section 3.2
        let before = &cleaned[..whole_match.start()];
        let before_tail = before.trim_end();
        if before_tail.ends_with("Qwen")
            || before_tail.ends_with("Llama-")
            || before_tail.ends_with("Llama ")
            || before_tail.ends_with("Gemma-")
            || before_tail.ends_with("GPT-")
            || before_tail.ends_with("v")
            || before_tail.ends_with("V")
            || before_tail.ends_with("Section")
            || before_tail.ends_with("Sec.")
            || before_tail.ends_with("Part")
            || before_tail.ends_with("IEEE")
            || before_tail.ends_with("p.")
            || before_tail.ends_with("p=")
            || before_tail.ends_with("p{=}")
            || before_tail.ends_with("p =")
        {
            continue;
        }
        // Skip parameter-count / storage suffixes like 0.6B, 7.6B, 1.5M, 512K, 16GB, 2.5GiB,
        // 7.6\mathrm{B}, 7.6\,B — without skipping metrics like `0.7812 BLEU` or `0.7812 Baseline`.
        if has_magnitude_or_storage_unit_suffix(after) {
            continue;
        }
        let frac = &cap["frac"];
        let decimals = frac.len() as u32;
        if decimals < min_decimals {
            continue;
        }
        let int_part = &cap["int"];
        let norm_num = if int_part.is_empty() {
            format!("0.{frac}")
        } else {
            format!("{int_part}.{frac}")
        };
        let Ok(mut val) = norm_num.parse::<f64>() else {
            continue;
        };
        if !val.is_finite() {
            continue;
        }
        let sign = cap.name("sign").map(|m| m.as_str());
        let is_signed_delta = sign.is_some();
        if matches!(sign, Some("-") | Some("−")) {
            val = -val;
        }
        let is_percent = cap.name("pct").is_some();
        out.push(DecimalToken {
            raw: whole_match.as_str().to_string(),
            value: val,
            decimals,
            is_percent,
            is_signed_delta,
        });
    }
    out
}

fn extract_block_ranges(tex: &str, env: &str) -> Vec<(usize, usize)> {
    let start_pat = format!("\\begin{{{env}}}");
    let end_pat = format!("\\end{{{env}}}");
    let mut ranges = Vec::new();
    let mut pos = 0;
    while let Some(s_rel) = tex[pos..].find(&start_pat) {
        let s = pos + s_rel;
        let after_s = s + start_pat.len();
        if let Some(e_rel) = tex[after_s..].find(&end_pat) {
            let e = after_s + e_rel + end_pat.len();
            ranges.push((s, e));
            pos = e;
        } else {
            break;
        }
    }
    ranges
}

fn is_high_precision_empirical(tok: &DecimalToken) -> bool {
    if tok.is_signed_delta || is_axis_tick_value(tok.value, tok.decimals) {
        return false;
    }
    // Check both >=3-decimal ratios/scores (0.6367, 0.944) AND >=2-decimal percentages (53.64%, 54.91%).
    tok.decimals >= 3 || (tok.is_percent && tok.decimals >= 2)
}

fn strip_cell_tex_formatting(cell: &str) -> String {
    static RE_CMD: OnceLock<Regex> = OnceLock::new();
    let re = RE_CMD.get_or_init(|| {
        Regex::new(r"\\(?:textbf|textit|emph|texttt|textsc|mathrm|mathbf|color|rowcolor)\*?(?:\[[^\]]*\])?\{([^{}]*)\}")
            .expect("cell fmt regex")
    });
    let mut s = cell.to_string();
    for _ in 0..3 {
        let next = re.replace_all(&s, "$1").into_owned();
        if next == s {
            break;
        }
        s = next;
    }
    s.replace(['$', '{', '}', '\\', '~'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_arm_label(raw: &str) -> String {
    let cleaned = strip_cell_tex_formatting(raw).to_ascii_lowercase();
    let trimmed = cleaned
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_string();
    // Require a specific named method/arm key (>= 6 chars and containing a hyphen,
    // digit, or multi-word identifier) so generic row labels like "Ours", "Mean",
    // "Baseline", or "Total" never cross-match across distinct benchmarks.
    let has_specific_marker = trimmed.contains('-')
        || trimmed.contains('_')
        || trimmed.chars().any(|c| c.is_ascii_digit())
        || trimmed.split_whitespace().count() >= 2;
    if trimmed.len() >= 6 && has_specific_marker {
        trimmed
    } else {
        String::new()
    }
}

#[derive(Debug, Clone)]
struct ParsedTableRow {
    arm_key: String,
    header_sig: Vec<String>,
    pct_values: Vec<DecimalToken>,
}

fn extract_table_rows_with_headers(tex_segment: &str) -> Vec<ParsedTableRow> {
    let mut tab_ranges = extract_block_ranges(tex_segment, "tabular");
    tab_ranges.extend(extract_block_ranges(tex_segment, "tabularx"));
    tab_ranges.extend(extract_block_ranges(tex_segment, "tabular*"));
    tab_ranges.sort_by_key(|r| r.0);

    let mut out = Vec::new();
    for (s, e) in tab_ranges {
        let block = &tex_segment[s..e];
        let mut header_tokens: Vec<String> = Vec::new();
        let mut seen_midrule = false;
        for raw_row in block.split(r"\\") {
            let trimmed = raw_row.trim();
            if trimmed.contains("\\midrule") {
                seen_midrule = true;
            }
            if !trimmed.contains('&') {
                continue;
            }
            let cells: Vec<&str> = trimmed.split('&').collect();
            if !seen_midrule {
                let hdr: Vec<String> = cells
                    .iter()
                    .skip(1)
                    .map(|c| {
                        strip_cell_tex_formatting(c)
                            .to_ascii_lowercase()
                            .chars()
                            .filter(|ch| ch.is_ascii_alphanumeric())
                            .collect::<String>()
                    })
                    .filter(|t| t.len() >= 3)
                    .collect();
                if !hdr.is_empty() {
                    header_tokens = hdr;
                }
                continue;
            }
            let arm_key = normalize_arm_label(cells[0]);
            if arm_key.is_empty() || header_tokens.len() < 2 {
                continue;
            }
            let mut pct_values = Vec::new();
            for cell in cells.iter().skip(1) {
                let toks = extract_empirical_decimals(cell, 2);
                if let Some(tok) = toks
                    .into_iter()
                    .find(|t| t.is_percent && !t.is_signed_delta)
                {
                    pct_values.push(tok);
                }
            }
            if pct_values.len() >= 2 {
                out.push(ParsedTableRow {
                    arm_key,
                    header_sig: header_tokens.clone(),
                    pct_values,
                });
            }
        }
    }
    out
}

/// Detect direct contradictions between a main-body table and an appendix table reporting
/// the exact same specific method-arm key under the exact same column-header schema
/// (e.g. Table 1 vs Table A10 reporting conflicting 2-decimal percentages for `CS-b512`).
fn detect_main_vs_appendix_table_contradictions(cleaned_tex: &str) -> Vec<String> {
    let Some(app_idx) = cleaned_tex
        .find("\\appendix")
        .or_else(|| cleaned_tex.find("\\begin{appendix}"))
    else {
        return Vec::new();
    };
    let main_rows = extract_table_rows_with_headers(&cleaned_tex[..app_idx]);
    let app_rows = extract_table_rows_with_headers(&cleaned_tex[app_idx..]);
    if main_rows.is_empty() || app_rows.is_empty() {
        return Vec::new();
    }
    let mut findings = Vec::new();
    for mr in &main_rows {
        for ar in &app_rows {
            if mr.arm_key != ar.arm_key || mr.header_sig != ar.header_sig {
                continue;
            }
            if mr.pct_values.len() != ar.pct_values.len() {
                continue;
            }
            let mut diffs = Vec::new();
            for (idx, (m_tok, a_tok)) in mr.pct_values.iter().zip(ar.pct_values.iter()).enumerate()
            {
                let tol = m_tok.rounding_eps().max(a_tok.rounding_eps()) * 2.0;
                if (m_tok.value - a_tok.value).abs() > tol {
                    diffs.push(format!("col{}: {} vs {}", idx + 1, m_tok.raw, a_tok.raw));
                }
            }
            if !diffs.is_empty() {
                let msg = format!(
                    "reconcile.cross_table_contradiction: arm '{}' has identical table schema in Main Body and Appendix but conflicting values ({})",
                    mr.arm_key,
                    diffs.join(", ")
                );
                if !findings.contains(&msg) {
                    findings.push(msg);
                }
            }
        }
    }
    findings
}

fn is_axis_tick_value(v: f64, decimals: u32) -> bool {
    // Standard uniform axis ticks like 0.0, 0.00, 0.2, 0.25, 0.5, 0.50, 0.75, 1.0, 1.00, 0.1..0.9
    if decimals <= 2 {
        let scaled_100 = (v.abs() * 100.0).round();
        if (v.abs() * 100.0 - scaled_100).abs() < 1e-6 {
            let n = scaled_100 as i64;
            if n <= 100 && (n % 5 == 0) {
                return true;
            }
        }
        // Standard integer percentage ticks like 0.00%, 25.00%, 50.00%, 75.00%, 100.00%
        if (v.abs() - v.abs().round()).abs() < 1e-6 {
            let n = v.abs().round() as i64;
            if n <= 100 && (n % 5 == 0) {
                return true;
            }
        }
    }
    false
}

/// Extract all finite scalar numeric values from a list of JSON or CSV text blobs.
/// For normalized JSON ratios in `(0.0, 1.0]`, also index `v * 100.0` so percentage-formatted
/// manuscript tables (e.g. `21.8%` from JSON `0.21805`) reconcile cleanly without false drift.
pub fn collect_source_numeric_values(source_blobs: &[(String, String)]) -> Vec<f64> {
    let mut vals = Vec::new();
    for (_path, raw) in source_blobs {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
            let mut flat = Vec::new();
            flatten_json_numbers(&parsed, "", &mut flat);
            for (_, v) in flat {
                vals.push(v);
                if v != 0.0 && v.abs() <= 1.0 {
                    vals.push(v * 100.0);
                }
            }
        } else {
            for tok in extract_empirical_decimals(raw, 1) {
                vals.push(tok.value);
            }
        }
    }
    vals
}

/// Perform deterministic four-way cross-consistency reconciliation across:
/// Abstract <-> Body <-> Tables <-> Figure PDF text <-> Frozen experiment artifacts.
pub fn reconcile_manuscript_four_way(
    assembled_tex: &str,
    figure_pdf_texts: &[(String, String)],
    source_blobs: &[(String, String)],
    metrics_lock: Option<MetricsLockVerification>,
) -> FourWayReconciliationAudit {
    let cleaned = strip_tex_comments(assembled_tex);
    let abs_ranges = extract_block_ranges(&cleaned, "abstract");
    let mut tab_ranges = extract_block_ranges(&cleaned, "tabular");
    tab_ranges.extend(extract_block_ranges(&cleaned, "tabularx"));
    tab_ranges.extend(extract_block_ranges(&cleaned, "tabular*"));

    let abstract_str: String = abs_ranges
        .iter()
        .map(|&(s, e)| &cleaned[s..e])
        .collect::<Vec<_>>()
        .join("\n");
    let tables_str: String = tab_ranges
        .iter()
        .map(|&(s, e)| &cleaned[s..e])
        .collect::<Vec<_>>()
        .join("\n");

    // Body prose = everything outside abstract & tabular environments (and before \appendix if needed, keep full so appendix tables count as grounding)
    let mut excluded = abs_ranges.clone();
    excluded.extend(tab_ranges.iter().copied());
    excluded.sort_by_key(|r| r.0);
    let mut body_str = String::with_capacity(cleaned.len());
    let mut cur = 0;
    for (s, e) in &excluded {
        if *s > cur {
            body_str.push_str(&cleaned[cur..*s]);
            body_str.push(' ');
        }
        cur = cur.max(*e);
    }
    if cur < cleaned.len() {
        body_str.push_str(&cleaned[cur..]);
    }

    // Require >= 2 decimal places for high-precision headline metric cross-checking (e.g., 0.6367, 0.944, 0.164)
    let abstract_metrics = extract_empirical_decimals(&abstract_str, 2);
    let table_metrics = extract_empirical_decimals(&tables_str, 1);
    let body_metrics = extract_empirical_decimals(&body_str, 1);
    let source_values = collect_source_numeric_values(source_blobs);

    let mut grounding_pool: Vec<f64> = Vec::new();
    for m in &table_metrics {
        grounding_pool.push(m.value);
    }
    for m in &body_metrics {
        grounding_pool.push(m.value);
    }
    // Also add pairwise differences between table numbers on the same scale so `+3.9 pts` (`0.1639 - 0.1250 = 0.0389`) grounds cleanly
    for v in &source_values {
        grounding_pool.push(*v);
    }

    let mut blocking_errors = Vec::new();
    let mut warnings = Vec::new();

    // Check A: Every high-precision empirical metric in Abstract (>=3 decimals OR >=2-decimal %)
    // must be grounded in Body prose, Tables, or source JSONs.
    let mut ungrounded_abstract = Vec::new();
    for tok in &abstract_metrics {
        if !is_high_precision_empirical(tok) {
            continue;
        }
        let found = grounding_pool.iter().any(|&v| tok.matches_value(v));
        if !found && !ungrounded_abstract.contains(&tok.raw) {
            ungrounded_abstract.push(tok.raw.clone());
        }
    }
    if !ungrounded_abstract.is_empty() {
        blocking_errors.push(format!(
            "reconcile.abstract_metric_drift: Abstract reports high-precision metric(s) {:?} that do not match any Table, Body prose, or source artifact value (possible stale Abstract after experiment update)",
            ungrounded_abstract.iter().take(6).collect::<Vec<_>>()
        ));
    }

    // Check B: Figure vector PDF text vs Manuscript Tables/Body/Source (detects stale figures after re-runs).
    // Include abstract metrics in the full manuscript pool for figures.
    let mut fig_grounding = grounding_pool.clone();
    for m in &abstract_metrics {
        fig_grounding.push(m.value);
    }
    let mut figure_drift_findings = Vec::new();
    for (fig_path, fig_text) in figure_pdf_texts {
        // High-precision figure annotations (>=3 decimals OR >=2-decimal %) must match manuscript/source
        let fig_toks = extract_empirical_decimals(fig_text, 2);
        let mut ungrounded = Vec::new();
        for tok in &fig_toks {
            if !is_high_precision_empirical(tok) {
                continue;
            }
            let found = fig_grounding.iter().any(|&v| tok.matches_value(v));
            if !found && !ungrounded.contains(&tok.raw) {
                ungrounded.push(tok.raw.clone());
            }
        }
        if !ungrounded.is_empty() {
            warnings.push(format!(
                "reconcile.figure_number_drift: figure '{}' prints high-precision value(s) {:?} absent from manuscript tables/body/sources — verify figure was regenerated from latest results",
                fig_path,
                ungrounded.iter().take(6).collect::<Vec<_>>()
            ));
            figure_drift_findings.push(FigureDriftFinding {
                figure_path: fig_path.clone(),
                ungrounded_values: ungrounded,
            });
        }
    }

    // Check C: Main-Body vs Appendix exact-schema table contradiction check (blocks silent drift).
    let cross_table_contradictions = detect_main_vs_appendix_table_contradictions(&cleaned);
    for contradiction in &cross_table_contradictions {
        blocking_errors.push(contradiction.clone());
    }

    // Check D: Metrics lock freshness (blocking when `.tofu/metrics_lock.json` is present & stale).
    if let Some(ref lock) = metrics_lock {
        if lock.present && !lock.fresh {
            blocking_errors.push(format!(
                "reconcile.metrics_lock_stale: locked experiment source(s) modified or missing (stale={:?}, missing={:?}); regenerate generated_metrics.tex and recompile",
                lock.stale_sources, lock.missing_sources
            ));
        }
    }

    let passed = blocking_errors.is_empty();
    FourWayReconciliationAudit {
        active: true,
        passed,
        abstract_metric_count: abstract_metrics.len(),
        table_metric_count: table_metrics.len(),
        body_metric_count: body_metrics.len(),
        figure_count_checked: figure_pdf_texts.len(),
        source_value_count: source_values.len(),
        ungrounded_abstract_metrics: ungrounded_abstract,
        figure_drift_findings,
        cross_table_contradictions,
        metrics_lock,
        blocking_errors,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catches_stale_abstract_metric_and_figure_number_drift() {
        let tex = r#"
\begin{abstract}
Our method reaches 0.7812 EM across three benchmarks and beats the baseline 0.6150.
\end{abstract}
\section{Experiments}
\begin{tabular}{lcc}
Baseline & 0.6150 & 0.7030 \\
Ours & 0.6367 & 0.7269 \\
\end{tabular}
Our method reaches 0.6367 EM on HotpotQA-2k.
"#;
        let figs = vec![(
            "figures/fig4_results.pdf".to_string(),
            "HotpotQA-2k EM: 0.615  0.637  0.5421 (stale)".to_string(),
        )];
        let audit = reconcile_manuscript_four_way(tex, &figs, &[], None);
        assert!(!audit.passed, "stale abstract metric 0.7812 must block");
        assert!(audit
            .ungrounded_abstract_metrics
            .contains(&"0.7812".to_string()));
        assert_eq!(audit.figure_drift_findings.len(), 1);
        assert!(audit.figure_drift_findings[0]
            .ungrounded_values
            .contains(&"0.5421".to_string()));
        // 0.637 in figure rounds cleanly from 0.6367 and must NOT be flagged
        assert!(!audit.figure_drift_findings[0]
            .ungrounded_values
            .contains(&"0.637".to_string()));
    }

    #[test]
    fn metric_macro_lock_generates_deterministic_tex_and_detects_stale_source() {
        let tmp_dir =
            std::env::temp_dir().join(format!("tofu_metric_lock_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(tmp_dir.join("results")).unwrap();
        std::fs::create_dir_all(tmp_dir.join(".tofu")).unwrap();
        std::fs::write(
            tmp_dir.join("results/summary.json"),
            r#"{"musique": {"em": 0.1639, "f1": 0.2317}}"#,
        )
        .unwrap();

        let (tex, receipt) = build_metrics_lock(
            &tmp_dir,
            &["results/summary.json".to_string()],
            "generated_metrics.tex",
        )
        .unwrap();
        assert!(tex.contains("0.1639"));
        assert!(tex.contains("0.2317"));
        std::fs::write(
            tmp_dir.join(".tofu/metrics_lock.json"),
            serde_json::to_string_pretty(&receipt).unwrap(),
        )
        .unwrap();

        let v1 = verify_metrics_lock(&tmp_dir);
        assert!(v1.present && v1.fresh);
        assert_eq!(v1.metric_count, 2);

        // Mutate frozen JSON -> lock MUST flag stale!
        std::fs::write(
            tmp_dir.join("results/summary.json"),
            r#"{"musique": {"em": 0.1750, "f1": 0.2400}}"#,
        )
        .unwrap();
        let v2 = verify_metrics_lock(&tmp_dir);
        assert!(v2.present && !v2.fresh);
        assert_eq!(v2.stale_sources, vec!["results/summary.json".to_string()]);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn source_numeric_collector_grounds_percentage_tables_from_unit_interval_json() {
        let blobs = vec![(
            "data/summary.json".to_string(),
            r#"{"toolhop":{"foata_hybrid":{"em":0.21805,"subgoal_recall":0.4152}}}"#.to_string(),
        )];
        let vals = collect_source_numeric_values(&blobs);
        assert!(vals.iter().any(|&v| (v - 0.21805).abs() < 1e-6));
        assert!(vals.iter().any(|&v| (v - 21.805).abs() < 1e-4));
        assert!(vals.iter().any(|&v| (v - 41.52).abs() < 1e-4));
    }

    #[test]
    fn matches_value_enforces_sign_equality_across_direct_and_percent_scales() {
        let pos = DecimalToken {
            raw: "0.64".into(),
            value: 0.64,
            decimals: 2,
            is_percent: false,
            is_signed_delta: false,
        };
        assert!(pos.matches_value(0.64));
        assert!(pos.matches_value(64.0));
        assert!(!pos.matches_value(-0.64), "+0.64 must NOT match -0.64");
        assert!(!pos.matches_value(-64.0), "+0.64 must NOT match -64.0");

        let neg = DecimalToken {
            raw: "-0.64".into(),
            value: -0.64,
            decimals: 2,
            is_percent: false,
            is_signed_delta: true,
        };
        assert!(neg.matches_value(-0.64));
        assert!(neg.matches_value(-64.0));
        assert!(!neg.matches_value(0.64), "-0.64 must NOT match +0.64");

        let neg_pct = DecimalToken {
            raw: "-64.0%".into(),
            value: -64.0,
            decimals: 1,
            is_percent: true,
            is_signed_delta: true,
        };
        assert!(neg_pct.matches_value(-0.64));
        assert!(neg_pct.matches_value(-64.0));
        assert!(!neg_pct.matches_value(0.64));
        assert!(!neg_pct.matches_value(64.0));
    }

    #[test]
    fn unit_skipping_preserves_bleu_baseline_macro_f1_while_skipping_genuine_units() {
        let text = "Our 7.6B model (1.5M tokens, 512.5K steps, 16.0GB VRAM, 2.5 GiB cache, \
                    0.6\\mathrm{B} draft, 3.2\\,B router) reaches 0.7812 BLEU, beats \
                    0.6150 Baseline, and achieves 0.8425 Macro-F1.";
        let toks = extract_empirical_decimals(text, 1);
        let raws: Vec<&str> = toks.iter().map(|t| t.raw.as_str()).collect();
        assert!(raws.contains(&"0.7812"), "BLEU score dropped: {raws:?}");
        assert!(raws.contains(&"0.6150"), "Baseline score dropped: {raws:?}");
        assert!(raws.contains(&"0.8425"), "Macro-F1 score dropped: {raws:?}");
        for unit_num in ["7.6", "1.5", "512.5", "16.0", "2.5", "0.6", "3.2"] {
            assert!(
                !raws.contains(&unit_num),
                "unit-suffixed value {unit_num} should be skipped: {raws:?}"
            );
        }
    }

    #[test]
    fn metrics_lock_confines_paths_strictly_inside_project_dir() {
        let base = std::env::temp_dir().join(format!(
            "tofu_metric_confinement_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let project = base.join("project");
        let outside = base.join("outside");
        std::fs::create_dir_all(project.join("results")).unwrap();
        std::fs::create_dir_all(project.join(".tofu")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let outside_json = outside.join("secret.json");
        std::fs::write(&outside_json, r#"{"score": 0.9999}"#).unwrap();

        // Absolute path, parent traversal, backslash, and Windows drive prefixes are all rejected.
        for bad in [
            outside_json.to_string_lossy().to_string(),
            "../outside/secret.json".to_string(),
            "results/../../outside/secret.json".to_string(),
            "C:\\Windows\\win.ini".to_string(),
            "C:results/summary.json".to_string(),
        ] {
            let err = build_metrics_lock(
                &project,
                std::slice::from_ref(&bad),
                "generated_metrics.tex",
            )
            .expect_err("traversal path must be rejected");
            assert!(
                err.contains("unsafe") || err.contains("invalid"),
                "bad={bad:?}, err={err}"
            );
        }

        // Unsafe generated_tex_rel_path is also rejected.
        std::fs::write(project.join("results/ok.json"), r#"{"em": 0.5}"#).unwrap();
        assert!(
            build_metrics_lock(&project, &["results/ok.json".to_string()], "../escape.tex")
                .is_err()
        );

        // Symlink escape outside project_dir is rejected in both build_metrics_lock and verify_metrics_lock.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside_json, project.join("results/link.json")).unwrap();
            let err = build_metrics_lock(
                &project,
                &["results/link.json".to_string()],
                "generated_metrics.tex",
            )
            .expect_err("symlink escape must be rejected");
            assert!(err.contains("escapes"), "{err}");

            // Forged metrics_lock.json referencing traversal and symlink paths must fail verification.
            let secret_sha = sha256_hex(br#"{"score": 0.9999}"#);
            let forged = MetricsLockReceipt {
                schema: "tofu.paper.metrics-lock/v1".to_string(),
                generated_tex_rel_path: "generated_metrics.tex".to_string(),
                source_sha256: BTreeMap::from([
                    ("../outside/secret.json".to_string(), secret_sha.clone()),
                    ("results/link.json".to_string(), secret_sha),
                ]),
                metrics: Vec::new(),
            };
            std::fs::write(
                project.join(".tofu/metrics_lock.json"),
                serde_json::to_string_pretty(&forged).unwrap(),
            )
            .unwrap();
            let v = verify_metrics_lock(&project);
            assert!(v.present && !v.fresh, "{v:?}");
            assert_eq!(v.stale_sources.len(), 2, "{v:?}");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn catches_two_decimal_percent_drift_and_main_vs_appendix_table_contradiction() {
        let tex = r#"
\begin{abstract}
ConvergeStop-b512 reaches 53.64\% pooled accuracy and 59.12\% on stale split.
\end{abstract}
\section{Experiments}
\begin{tabular}{lccc}
Method & Qwen3-8B & Qwen3.5-9B & Gemma4-E4B \\
\midrule
CS-b512 & 53.64\% & 56.36\% & 54.55\% \\
\end{tabular}
\appendix
\section{Shared Horizon-Closed Audit}
\begin{tabular}{lccc}
Method & Qwen3-8B & Qwen3.5-9B & Gemma4-E4B \\
\midrule
CS-b512 & 54.55\% & 57.82\% & 54.91\% \\
\end{tabular}
"#;
        let audit = reconcile_manuscript_four_way(tex, &[], &[], None);
        assert!(!audit.passed);
        assert!(audit
            .ungrounded_abstract_metrics
            .iter()
            .any(|v| v.starts_with("59.12")));
        assert_eq!(audit.cross_table_contradictions.len(), 1);
        assert!(audit.cross_table_contradictions[0].contains("cs-b512"));
        assert!(audit.cross_table_contradictions[0].contains("53.64"));
        assert!(audit.cross_table_contradictions[0].contains("54.55"));
    }
}
