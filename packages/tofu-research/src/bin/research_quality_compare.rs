//! Offline paired research-quality comparison runner.
//!
//! Reads externally audited pair receipts (control vs treatment arms with
//! frozen task/corpus/model/budget identities), runs the shared
//! `quality_eval::compare_quality` authority, checks planned-task coverage
//! against a frozen manifest, and atomically publishes a reconstructible
//! report. It collects no measurements, calls no models, and never writes
//! application state.
//!
//! Exit codes: 0 = every supplied pair analyzed with full planned coverage
//! (and complete efficiency receipts when `--require-efficiency` is set);
//! 3 = incomplete diagnostics published (exclusions, missing planned tasks,
//! or missing/invalid efficiency under `--require-efficiency`);
//! 1 = malformed input or publication failure (no report written).
//! Exit 0 means successful analysis, not scientific superiority.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tofu_research::json_util::canonical_digest;

const MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;
const RUNNER: &str = "tofu-research-quality-compare/1";

struct Options {
    pairs_path: PathBuf,
    manifest_path: Option<PathBuf>,
    output_path: PathBuf,
    require_efficiency: bool,
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut pairs: Option<PathBuf> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut require_efficiency = false;
    let mut iter = args.iter().skip(1).peekable();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--manifest" => {
                let value = iter.next().ok_or("--manifest requires a path")?;
                manifest = Some(PathBuf::from(value));
            }
            "--output" => {
                let value = iter.next().ok_or("--output requires a path")?;
                output = Some(PathBuf::from(value));
            }
            "--require-efficiency" => require_efficiency = true,
            other if other.starts_with("--") => {
                return Err(format!("unknown flag {other}"));
            }
            other if pairs.is_none() => pairs = Some(PathBuf::from(other)),
            other => return Err(format!("unexpected argument {other}")),
        }
    }
    Ok(Options {
        pairs_path: pairs.ok_or("pairs.json path is required")?,
        manifest_path: manifest,
        output_path: output.ok_or("--output is required")?,
        require_efficiency,
    })
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!("input {} is not a regular file", path.display()));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("input {} is not a regular file", path.display()));
    }
    if meta.len() > MAX_INPUT_BYTES as u64 {
        return Err(format!("input {} exceeds the 8 MiB bound", path.display()));
    }
    let mut bytes = Vec::new();
    let mut limited = file.take((MAX_INPUT_BYTES + 1) as u64);
    limited
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(format!("input {} exceeds the 8 MiB bound", path.display()));
    }
    Ok(bytes)
}

fn planned_ids(manifest: &Value) -> Vec<String> {
    if let Some(ids) = manifest["planned_pair_ids"].as_array() {
        return ids
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    if let Some(tasks) = manifest["tasks"].as_array() {
        return tasks
            .iter()
            .filter_map(|task| task["pair_id"].as_str().map(str::to_owned))
            .collect();
    }
    if let Some(pairs) = manifest["pairs"].as_array() {
        return pairs
            .iter()
            .filter_map(|pair| pair["pair_id"].as_str().map(str::to_owned))
            .collect();
    }
    Vec::new()
}

/// Identity mismatches against a version-1 manifest whose `pairs` entries
/// freeze task/corpus/model/budget digests per planned pair.
fn identity_mismatches(manifest: Option<&Value>, pairs: &Value) -> Vec<String> {
    let Some(planned_pairs) = manifest.and_then(|m| m["pairs"].as_array()) else {
        return Vec::new();
    };
    let Some(submitted) = pairs.as_array() else {
        return Vec::new();
    };
    let mut mismatches = Vec::new();
    for planned in planned_pairs {
        let Some(pair_id) = planned["pair_id"].as_str() else {
            continue;
        };
        let Some(submitted_pair) = submitted
            .iter()
            .find(|row| row["pair_id"].as_str() == Some(pair_id))
        else {
            continue;
        };
        for field in ["task_digest", "corpus_digest", "model", "budget_digest"] {
            let expected = planned[field].as_str().unwrap_or("");
            if expected.is_empty() {
                continue;
            }
            for arm in ["control", "treatment"] {
                if submitted_pair[arm][field].as_str() != Some(expected) {
                    mismatches.push(format!("{pair_id}:{arm}:{field}"));
                }
            }
        }
    }
    mismatches
}

/// Pure evaluation core: (report, exit code). Exit 1 is reserved for
/// malformed inputs handled by the caller before this point.
fn evaluate(pairs: &Value, manifest: Option<&Value>, require_efficiency: bool) -> (Value, i32) {
    let compared = tofu_research::research::quality_eval::compare_quality(pairs);
    let (mut report, mut exit) = match compared {
        Ok(report) => (report, 0i32),
        Err(error) => {
            return (
                json!({"runner":RUNNER,"status":"malformed_input","error":error.to_string()}),
                1,
            );
        }
    };
    if report["excluded_pair_count"].as_u64().unwrap_or(0) > 0 {
        exit = 3;
    }
    let planned: Vec<String> = manifest.map(planned_ids).unwrap_or_default();
    let submitted: HashSet<String> = pairs
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row["pair_id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let missing: Vec<String> = planned
        .iter()
        .filter(|id| !submitted.contains(id.as_str()))
        .cloned()
        .collect();
    let mismatches = identity_mismatches(manifest, pairs);
    let coverage_complete = missing.is_empty() && mismatches.is_empty();
    if !coverage_complete {
        exit = 3;
    }
    let efficiency_status = report["efficiency"]["status"]
        .as_str()
        .unwrap_or("unavailable")
        .to_string();
    if require_efficiency && efficiency_status != "descriptive_only" {
        exit = 3;
    }
    if let Some(object) = report.as_object_mut() {
        object.insert("runner".to_string(), json!(RUNNER));
        object.insert(
            "coverage".to_string(),
            json!({
                "planned_pair_count": planned.len(),
                "missing_pair_ids": missing,
                "identity_mismatches": mismatches,
                "complete": coverage_complete,
            }),
        );
        object.insert(
            "efficiency_requirement".to_string(),
            json!({"required": require_efficiency, "status": efficiency_status}),
        );
        object.insert(
            "input_digest".to_string(),
            json!(canonical_digest(
                &json!({"pairs":pairs,"manifest":manifest})
            )),
        );
    }
    (report, exit)
}

fn publish_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let mut body = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    body.push(b'\n');
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(
        ".{}-tmp-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    {
        let mut file = std::fs::File::create(&tmp)
            .map_err(|error| format!("cannot create {}: {error}", tmp.display()))?;
        file.write_all(&body).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot publish {}: {error}", path.display())
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let options = match parse_args(&args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("research-quality-compare: {error}");
            std::process::exit(1);
        }
    };
    let pairs_bytes = match read_bounded(&options.pairs_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("research-quality-compare: {error}");
            std::process::exit(1);
        }
    };
    let pairs: Value = match serde_json::from_slice::<Value>(&pairs_bytes) {
        Ok(value) if value.is_array() => value,
        _ => {
            eprintln!("research-quality-compare: pairs input must be a JSON array");
            std::process::exit(1);
        }
    };
    let manifest = match &options.manifest_path {
        Some(path) => match read_bounded(path).and_then(|bytes| {
            serde_json::from_slice::<Value>(&bytes).map_err(|error| error.to_string())
        }) {
            Ok(value) if value.is_object() => Some(value),
            _ => {
                eprintln!("research-quality-compare: manifest must be a JSON object");
                std::process::exit(1);
            }
        },
        None => None,
    };
    let (report, exit) = evaluate(&pairs, manifest.as_ref(), options.require_efficiency);
    if exit == 1 {
        eprintln!("research-quality-compare: {}", report["error"]);
        std::process::exit(1);
    }
    if let Err(error) = publish_atomic(&options.output_path, &report) {
        eprintln!("research-quality-compare: {error}");
        std::process::exit(1);
    }
    std::process::exit(exit);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(id: &str, valid: bool) -> Value {
        let metrics = |base: f64| {
            json!({
                "supported_claim_precision": base,
                "counterevidence_recall": base,
                "useful_hypothesis_rate": base,
                "reproduction_success_rate": base
            })
        };
        let arm = |score: f64| {
            json!({
                "task_digest":"a".repeat(64),"corpus_digest":"c".repeat(64),"model":"fixture-model",
                "budget_digest":"b".repeat(64),"metrics":metrics(score),
                "adjudication_kind":"independent_evidence_audit",
                "evidence_refs":["external-audit-1"],
                "actual_cost":10.0,"cost_ceiling":100.0
            })
        };
        let mut value =
            json!({"pair_id":id,"control":arm(0.5),"treatment":arm(if valid {0.75} else {0.5})});
        if !valid {
            value["treatment"]["task_digest"] = json!("d".repeat(64));
        }
        value
    }

    #[test]
    fn complete_coverage_exits_zero_and_missing_planned_exits_three() {
        let pairs = json!([pair("p1", true)]);
        let manifest = json!({"planned_pair_ids":["p1"]});
        let (report, exit) = evaluate(&pairs, Some(&manifest), false);
        assert_eq!(exit, 0, "{report}");
        let manifest = json!({"planned_pair_ids":["p1","p2"]});
        let (report, exit) = evaluate(&pairs, Some(&manifest), false);
        assert_eq!(exit, 3);
        assert_eq!(report["coverage"]["missing_pair_ids"], json!(["p2"]));
    }

    #[test]
    fn require_efficiency_without_receipts_is_incomplete() {
        let pairs = json!([pair("p1", true)]);
        let (_, exit) = evaluate(&pairs, None, true);
        assert_eq!(exit, 3);
        let (_, exit) = evaluate(&pairs, None, false);
        assert_eq!(exit, 0);
    }

    #[test]
    fn excluded_pairs_are_incomplete_not_malformed() {
        let pairs = json!([pair("p1", false)]);
        let (report, exit) = evaluate(&pairs, None, false);
        assert_eq!(exit, 3);
        assert_eq!(report["excluded_pair_count"], 1);
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "tofu-research-quality-compare-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn read_bounded_refuses_non_regular_and_oversized_inputs() {
        let root = TempDirGuard::new("read-bounded");
        let target = root.0.join("input.json");
        std::fs::write(&target, b"[]").unwrap();
        assert_eq!(read_bounded(&target).unwrap(), b"[]");

        let err = read_bounded(&root.0).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");

        let oversized = root.0.join("oversized.json");
        let file = std::fs::File::create(&oversized).unwrap();
        file.set_len((MAX_INPUT_BYTES + 1) as u64).unwrap();
        let err = read_bounded(&oversized).unwrap_err();
        assert!(err.contains("8 MiB bound"), "{err}");

        #[cfg(unix)]
        {
            let linked = root.0.join("linked.json");
            std::os::unix::fs::symlink(&target, &linked).unwrap();
            let err = read_bounded(&linked).unwrap_err();
            assert!(err.contains("not a regular file"), "{err}");
        }
    }
}
