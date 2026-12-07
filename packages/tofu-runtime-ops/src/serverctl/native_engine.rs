//! Pure-Rust implementation of `serverctl_pkg/native_engine.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::error::{OpsError, OpsResult};
use crate::serverctl::common::{
    atomic_write_bytes, bool_field, expanduser, f64_field, i64_field, is_executable_file,
    lexical_normalize, map_io_err, opt_str_field, resolve_non_strict, sha256_bytes, sha256_file,
    str_field, str_map_field, str_vec_field, unix_now_ns,
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

pub const OP_NAMES: &[&str] = &[
    "serverctl_ne_parse_override",
    "serverctl_ne_crate_source_paths",
    "serverctl_ne_normalized",
    "serverctl_ne_external_inputs",
    "serverctl_ne_source_layout_plan",
    "serverctl_ne_fingerprint_entries",
    "serverctl_ne_generated_engine_sources",
    "serverctl_ne_failure_output",
    "serverctl_ne_validate_build_info",
    "serverctl_ne_deployment_receipt",
    "serverctl_ne_contract_binding",
    "serverctl_ne_retention_refusal",
    "serverctl_ne_parse_engine_decision",
    "serverctl_ne_uncertified_head_decision",
    "serverctl_ne_inside_live_checkout",
    "serverctl_ne_non_live_work_parent",
    "serverctl_ne_select_certification_fixture",
    "serverctl_ne_verify_library",
    "serverctl_ne_verify_library_source_parse",
    "serverctl_ne_verify_pin",
    "serverctl_ne_reconcile_project_pin",
    "serverctl_ne_prebuilt_plan",
    "serverctl_ne_sync_build_snapshot",
    "serverctl_ne_record_and_retire_build_cache",
    "serverctl_ne_resolve_cargo",
    "serverctl_ne_build_env_plan",
    "serverctl_ne_certification_disabled",
    "serverctl_ne_owner_override",
    "serverctl_ne_check_storage_config",
    "serverctl_ne_managed_destination",
    "serverctl_ne_prepare_isolated_dir",
    "serverctl_ne_record_override",
    "serverctl_ne_classify_run_result",
    "serverctl_ne_resolve_c_compiler",
    "serverctl_ne_sibling_cargo_targets",
    "serverctl_ne_write_cachedir_tag",
    "serverctl_ne_find_cached_candidates",
    "serverctl_ne_prepare_build_context",
    "serverctl_ne_preflight_generation",
    "serverctl_ne_decision_payload",
    "serverctl_ne_source_and_contract_entries",
    "serverctl_ne_manifest_error",
    "serverctl_ne_seed_reflink",
    "serverctl_ne_parse_manifest_output",
    "serverctl_ne_content_digest",
];

const MANAGED_ENGINE_ROOT: &str = "target";
const LEGACY_MANAGED_ENGINE_ROOT: &str = "packages/tofu-db/target";
const ENGINE_GENERATED_SOURCE_ROOT: &str = "packages/tofu-db/src";
const DECISION_PREFIX: &str = "TOFU_ENGINE_DECISION ";
const CARGO_ALWAYS_INCLUDE: &[&str] = &["Cargo.toml", "Cargo.toml.orig", "Cargo.lock"];
const BUILD_CACHE_CHECKOUT: &str = "CHECKOUT";
const RELEASE_CODEGEN_UNITS: &str = "64";

fn managed_engine_root(root: &Path) -> PathBuf {
    let unified = root.join(MANAGED_ENGINE_ROOT);
    let legacy = root.join(LEGACY_MANAGED_ENGINE_ROOT);
    let built = |base: &Path| {
        base.join("release/tofu-db").is_file() || base.join("release/tofu-db.exe").is_file()
    };
    if built(&unified) || !built(&legacy) {
        unified
    } else {
        legacy
    }
}

fn hex32_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new("^[0-9a-f]{32}$").expect("hex32"))
}

fn hex64_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new("^[0-9a-f]{64}$").expect("hex64"))
}

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9][0-9A-Za-z.+-]{0,79}$").expect("version"))
}

fn lib_report_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([0-9a-f]{64}):([0-9]+)$").expect("lib_report"))
}

fn is_sha256(val: Option<&str>) -> bool {
    val.is_some_and(|s| hex64_re().is_match(s))
}

fn parse_override(payload: &Value) -> OpsResult<Value> {
    let raw = payload.get("raw").unwrap_or(&Value::Null);
    let parsed: Value = if let Some(s) = raw.as_str() {
        serde_json::from_str(s).map_err(|e| OpsError::value_error(e.to_string()))?
    } else {
        raw.clone()
    };
    let Some(obj) = parsed.as_object() else {
        return Err(OpsError::value_error(
            "expected an object with decisionId, operator and reason",
        ));
    };
    let fields = [
        ("decision_id", obj.get("decisionId")),
        ("operator", obj.get("operator")),
        ("reason", obj.get("reason")),
    ];
    let mut cleaned: BTreeMap<&str, String> = BTreeMap::new();
    for (name, val) in fields {
        let Some(s) = val.and_then(Value::as_str) else {
            return Err(OpsError::value_error(format!(
                "{name} must be a non-empty single line"
            )));
        };
        if s.trim().is_empty() || s.contains('\n') {
            return Err(OpsError::value_error(format!(
                "{name} must be a non-empty single line"
            )));
        }
        cleaned.insert(name, s.trim().to_owned());
    }
    let decision_id = cleaned.get("decision_id").expect("decision_id");
    if !hex32_re().is_match(decision_id) {
        return Err(OpsError::value_error(
            "decisionId must be 32 lowercase hexadecimal characters",
        ));
    }
    Ok(json!({
        "decision_id": decision_id,
        "operator": cleaned["operator"],
        "reason": cleaned["reason"],
    }))
}

fn normalized_posix(raw: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop();
        } else {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

fn crate_source_paths(crate_dir: &Path, manifest: &Value) -> Vec<PathBuf> {
    let publish_false = manifest.get("package_publish").and_then(Value::as_bool) == Some(false);
    let include_arr = if publish_false {
        None
    } else {
        manifest
            .get("include")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(inc) = include_arr {
        let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
        for pat in inc.iter().filter_map(Value::as_str) {
            let p = crate_dir.join(pat.trim_end_matches('/'));
            if seen.insert(p.clone()) && p.is_file() {
                paths.push(p);
            }
        }
        for name in CARGO_ALWAYS_INCLUDE {
            let p = crate_dir.join(name);
            if seen.insert(p.clone()) && p.is_file() {
                paths.push(p);
            }
        }
    } else {
        for name in ["Cargo.toml", "Cargo.toml.orig", "Cargo.lock", "build.rs"] {
            let p = crate_dir.join(name);
            if p.is_file() {
                paths.push(p);
            }
        }
        let src_dir = crate_dir.join("src");
        if src_dir.is_dir() {
            for entry in WalkDir::new(&src_dir)
                .sort_by_file_name()
                .into_iter()
                .flatten()
            {
                if entry.file_type().is_file()
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|n| n.ends_with(".rs"))
                {
                    paths.push(entry.into_path());
                }
            }
        }
    }
    let cargo_cfg = crate_dir.join(".cargo");
    if cargo_cfg.is_dir() {
        for entry in WalkDir::new(&cargo_cfg)
            .sort_by_file_name()
            .into_iter()
            .flatten()
        {
            if entry.file_type().is_file() {
                paths.push(entry.into_path());
            }
        }
    }
    paths
}

fn validate_safe_external_key(value: &str) -> bool {
    if value.is_empty() || value.starts_with('/') {
        return false;
    }
    let norm = normalized_posix(value);
    if norm != value || value.split('/').any(|p| p == "..") {
        return false;
    }
    value == "VERSION" || value.starts_with("contracts/")
}

fn external_source_inputs(root: &Path, values: &Value) -> OpsResult<Vec<(String, PathBuf)>> {
    let Some(arr) = values.as_array() else {
        return Err(OpsError::runtime_error(
            "External native inputs must be a path list.",
        ));
    };
    let root_resolved = resolve_non_strict(root);
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for v in arr {
        let Some(s) = v.as_str() else {
            return Err(OpsError::runtime_error(
                "External native input must be a relative path.",
            ));
        };
        if !validate_safe_external_key(s) {
            return Err(OpsError::runtime_error(
                "External native input escapes its declared source namespace.",
            ));
        }
        let p = root.join(s);
        let p_resolved = resolve_non_strict(&p);
        if !p.is_file() || p_resolved != root_resolved.join(s) {
            return Err(OpsError::runtime_error(
                "External native input is missing or uses a symlink.",
            ));
        }
        if !seen.insert(s.to_owned()) {
            return Err(OpsError::runtime_error(
                "External native input paths collide.",
            ));
        }
        entries.push((s.to_owned(), p));
    }
    Ok(entries)
}

fn source_layout_plan(payload: &Value) -> OpsResult<Value> {
    let root = PathBuf::from(str_field(payload, "root")?);
    let manifests = payload
        .get("manifests")
        .and_then(Value::as_object)
        .ok_or_else(|| OpsError::value_error("missing manifests map"))?;

    let mut discovered: Vec<(PathBuf, String)> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();

    fn walk(
        crate_dir: &Path,
        relative: &str,
        manifests: &Map<String, Value>,
        discovered: &mut Vec<(PathBuf, String)>,
        seen: &mut BTreeSet<PathBuf>,
    ) -> OpsResult<()> {
        let anchor = resolve_non_strict(crate_dir);
        if !seen.insert(anchor.clone()) {
            return Ok(());
        }
        let manifest_path = anchor.join("Cargo.toml");
        let manifest_key = manifest_path.to_string_lossy().into_owned();
        let manifest = manifests.get(&manifest_key).ok_or_else(|| {
            OpsError::runtime_error(format!("missing parsed manifest for {manifest_key}"))
        })?;
        let pkg = manifest
            .get("package")
            .and_then(Value::as_str)
            .unwrap_or("");
        if pkg.is_empty() {
            return Err(OpsError::runtime_error(format!(
                "The storage engine source manifest {} names no package.",
                manifest_path.display()
            )));
        }
        discovered.push((anchor.clone(), relative.to_owned()));
        let anchor_parent = anchor.parent().unwrap_or_else(|| Path::new("/"));
        if let Some(deps) = manifest.get("dependencies").and_then(Value::as_array) {
            for seg in deps.iter().filter_map(Value::as_str) {
                let dep = resolve_non_strict(&anchor.join(seg));
                if dep.strip_prefix(anchor_parent).is_err() {
                    return Err(OpsError::runtime_error(
                        "The storage engine path dependency escapes its packages directory.",
                    ));
                }
                if !dep.join("Cargo.toml").is_file() {
                    return Err(OpsError::runtime_error(format!(
                        "The storage engine path dependency has no manifest at {}.",
                        dep.display()
                    )));
                }
                let combined = if relative == "." {
                    seg.to_owned()
                } else {
                    format!("{relative}/{seg}")
                };
                let child_rel = normalized_posix(&combined);
                walk(&dep, &child_rel, manifests, discovered, seen)?;
            }
        }
        Ok(())
    }

    let root_crate = root.join("packages/tofu-db");
    walk(&root_crate, ".", manifests, &mut discovered, &mut seen)?;

    let mut layout = Vec::new();
    for (location, rel) in discovered {
        let m_key = location.join("Cargo.toml").to_string_lossy().into_owned();
        let manifest = manifests.get(&m_key).expect("manifest");
        let inherits = !bool_field(manifest, "has_workspace", false)
            && !bool_field(manifest, "package_workspace", false);
        let mut paths = crate_source_paths(&location, manifest);
        paths.sort();
        let path_strs: Vec<String> = paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        layout.push(json!({
            "location": location.to_string_lossy().into_owned(),
            "relative": rel,
            "paths": path_strs,
            "inherits": inherits,
        }));
    }
    Ok(json!({"layout": layout}))
}

#[cfg(unix)]
fn stat_sig(meta: &fs::Metadata) -> (u64, i128, i128) {
    let mt = (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128);
    let ct = (meta.ctime() as i128) * 1_000_000_000 + (meta.ctime_nsec() as i128);
    (meta.len(), mt, ct)
}

#[cfg(not(unix))]
fn stat_sig(meta: &fs::Metadata) -> (u64, i128, i128) {
    (meta.len(), 0, 0)
}

fn fingerprint_entries(payload: &Value) -> OpsResult<Value> {
    let domain = str_field(payload, "domain")?;
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| OpsError::value_error("missing entries"))?;

    let mut pairs: Vec<(String, String)> = Vec::with_capacity(entries.len());
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for item in entries {
        let arr = item
            .as_array()
            .ok_or_else(|| OpsError::value_error("entry must be [key, path]"))?;
        let key = arr
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| OpsError::value_error("entry key must be str"))?;
        let path = arr
            .get(1)
            .and_then(Value::as_str)
            .ok_or_else(|| OpsError::value_error("entry path must be str"))?;
        if !keys.insert(key.to_owned()) {
            return Err(OpsError::runtime_error(
                "The storage engine source identity has colliding paths.",
            ));
        }
        pairs.push((key.to_owned(), path.to_owned()));
    }
    pairs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    let mut buf = vec![0u8; 1024 * 1024];

    for (key, path_str) in pairs {
        let path = Path::new(&path_str);
        let mut file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(OpsError::runtime_error(format!(
                    "Storage source disappeared while fingerprinting {key}."
                ))
                .with_code("source_changed"));
            }
            Err(e) => return Err(map_io_err(&e)),
        };
        let before = file.metadata().map_err(|e| map_io_err(&e))?;
        let before_sig = stat_sig(&before);
        let mut remaining = before.len();
        hasher.update(key.as_bytes());
        hasher.update(b"\0");
        hasher.update(remaining.to_le_bytes());
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            let n = file.read(&mut buf[..to_read]).map_err(|e| map_io_err(&e))?;
            if n == 0 {
                return Err(OpsError::runtime_error(format!(
                    "Storage source changed while fingerprinting {key}."
                ))
                .with_code("source_changed"));
            }
            hasher.update(&buf[..n]);
            remaining -= n as u64;
        }
        let mut extra = [0u8; 1];
        let extra_n = file.read(&mut extra).map_err(|e| map_io_err(&e))?;
        let after = file.metadata().map_err(|e| map_io_err(&e))?;
        if extra_n > 0 || stat_sig(&after) != before_sig {
            return Err(OpsError::runtime_error(format!(
                "Storage source changed while fingerprinting {key}."
            ))
            .with_code("source_changed"));
        }
    }
    Ok(Value::String(hex::encode(hasher.finalize())))
}

fn generated_engine_sources(root: &Path) -> BTreeMap<String, String> {
    let base = root.join(ENGINE_GENERATED_SOURCE_ROOT);
    let mut out = BTreeMap::new();
    if !base.is_dir() {
        return out;
    }
    for entry in WalkDir::new(&base)
        .sort_by_file_name()
        .into_iter()
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        if name.ends_with(".rs")
            && (name.starts_with("generated_") || name.ends_with(".generated.rs"))
        {
            if let Ok(rel) = entry.path().strip_prefix(root) {
                let rel_posix = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(rel_posix, entry.path().to_string_lossy().into_owned());
            }
        }
    }
    out
}

fn failure_output(
    path: &Path,
    size: u64,
    head_bytes: usize,
    tail_bytes: usize,
) -> OpsResult<String> {
    let mut file = File::open(path).map_err(|e| map_io_err(&e))?;
    if size <= (head_bytes + tail_bytes) as u64 {
        let mut raw = Vec::new();
        file.read_to_end(&mut raw).map_err(|e| map_io_err(&e))?;
        return Ok(String::from_utf8_lossy(&raw).trim().to_owned());
    }
    let mut head_buf = vec![0u8; head_bytes];
    let hn = file.read(&mut head_buf).map_err(|e| map_io_err(&e))?;
    head_buf.truncate(hn);
    file.seek(SeekFrom::Start(size - tail_bytes as u64))
        .map_err(|e| map_io_err(&e))?;
    let mut tail_buf = vec![0u8; tail_bytes];
    let tn = file.read(&mut tail_buf).map_err(|e| map_io_err(&e))?;
    tail_buf.truncate(tn);
    let head = String::from_utf8_lossy(&head_buf);
    let tail = String::from_utf8_lossy(&tail_buf);
    let omitted = size - (head_bytes + tail_bytes) as u64;
    Ok(format!(
        "{}\n\u{2026} [log truncated: {omitted} bytes omitted] \u{2026}\n{}",
        head.trim_end(),
        tail.trim_start()
    )
    .trim()
    .to_owned())
}

fn deployment_receipt(binary: &Path) -> Value {
    let Some(parent) = binary.parent() else {
        return json!({});
    };
    let Ok(raw) = fs::read_to_string(parent.join("build.json")) else {
        return json!({});
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(v) if v.is_object() => v,
        _ => json!({}),
    }
}

fn parse_engine_decision(text: &str) -> Option<Value> {
    let mut found = None;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix(DECISION_PREFIX) else {
            continue;
        };
        if let Ok(val) = serde_json::from_str::<Value>(rest) {
            if val
                .as_object()
                .and_then(|m| m.get("decision"))
                .and_then(Value::as_str)
                .is_some()
            {
                found = Some(val);
            }
        }
    }
    found
}

fn commits_text(commits: Option<&[String]>, base: &str) -> String {
    match commits {
        None => {
            if base.is_empty() {
                "engine-input commits unknown (the deployed engine records no source commit)"
                    .to_owned()
            } else {
                format!("engine-input commits since {base} unknown (Git could not list them)")
            }
        }
        Some([]) => {
            format!("no engine-input commits since {base} (uncommitted engine edits)")
        }
        Some(list) => format!("commits {}", list.join(", ")),
    }
}

fn next_steps(root: &str, deployed_commit: &str) -> String {
    let mut steps = vec![
        format!("Next steps (from {root}):"),
        "  certify HEAD with the storage engine gate, then retry (see docs/NATIVE_STORAGE_LIFECYCLE.md)".to_owned(),
    ];
    if !deployed_commit.is_empty() {
        steps.push(format!(
            "  or certify the deployed engine's source so it can be kept: certify commit {deployed_commit} with the same storage engine gate"
        ));
    }
    steps.push(
        "  or deploy HEAD's engine uncertified (interactive terminal, audited): tofu ctl restart --deploy-uncertified-engine \"<reason>\"".to_owned(),
    );
    steps.join("\n")
}

fn uncertified_head_decision(payload: &Value) -> OpsResult<Value> {
    let root = str_field(payload, "root")?;
    let dest = str_field(payload, "dest")?;
    let expected = str_field(payload, "expected")?;
    let contract = str_field(payload, "contract")?;
    let record_problem = opt_str_field(payload, "record_problem").unwrap_or("");

    let mut decision = Map::new();
    decision.insert("decision".into(), Value::String("refused".into()));
    decision.insert("headSourceSha256".into(), Value::String(expected.into()));
    decision.insert(
        "headStorageContractSha256".into(),
        Value::String(contract.into()),
    );
    decision.insert(
        "headRecordProblem".into(),
        Value::String(record_problem.into()),
    );
    decision.insert("deployedEngine".into(), Value::String(dest.into()));

    let commit = opt_str_field(payload, "commit").unwrap_or("");
    let commits_opt: Option<Vec<String>> =
        payload.get("commits").and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        });
    let exp12 = &expected[..expected.len().min(12)];
    let con12 = &contract[..contract.len().min(12)];

    let reason: String;
    if let Some(err_reason) = opt_str_field(payload, "probe_error") {
        reason = err_reason.to_owned();
    } else if let Some(identity) = opt_str_field(payload, "deployed_source_sha256") {
        let bin_sha = opt_str_field(payload, "deployed_binary_sha256").unwrap_or("");
        let deployed_contract = opt_str_field(payload, "deployed_contract");
        let bound_by = opt_str_field(payload, "bound_by").unwrap_or("");
        let certified = bool_field(payload, "deployed_certified", false);
        decision.insert(
            "deployedSourceSha256".into(),
            Value::String(identity.into()),
        );
        decision.insert("deployedBinarySha256".into(), Value::String(bin_sha.into()));
        decision.insert(
            "deployedStorageContractSha256".into(),
            deployed_contract
                .map(|s| Value::String(s.into()))
                .unwrap_or(Value::Null),
        );
        decision.insert(
            "deployedContractRecordedIn".into(),
            Value::String(bound_by.into()),
        );
        decision.insert("deployedCertified".into(), Value::Bool(certified));
        decision.insert("deployedCommit".into(), Value::String(commit.into()));
        decision.insert(
            "commits".into(),
            payload.get("commits").cloned().unwrap_or(Value::Null),
        );
        let id12 = &identity[..identity.len().min(12)];
        let head = format!(
            "engine at HEAD is uncertified: {exp12}, {}",
            commits_text(commits_opt.as_deref(), commit)
        );
        if deployed_contract == Some(contract) {
            decision.insert("decision".into(), Value::String("kept".into()));
            let cert_str = if certified {
                "certified"
            } else {
                "itself uncertified"
            };
            decision.insert(
                "message".into(),
                Value::String(format!(
                    "{head}; kept {id12}. Its storage contract {con12} is unchanged; the kept engine is {cert_str}. Certify HEAD with the storage engine gate to deploy its engine."
                )),
            );
            return Ok(Value::Object(decision));
        }
        reason = match deployed_contract {
            None => format!(
                "the deployed engine {id12} is bound to no storage contract: its deployment receipt records none and no certification record certifies it against HEAD's storage contract {con12}"
            ),
            Some(dep) => format!(
                "the deployed engine {id12} serves storage contract {}; HEAD needs {con12}",
                &dep[..dep.len().min(12)]
            ),
        };
    } else {
        reason = format!("no storage engine is deployed at {dest}");
    }

    let head = format!(
        "engine at HEAD is uncertified: {exp12}, {}",
        commits_text(commits_opt.as_deref(), commit)
    );
    let recertifiable = decision.contains_key("deployedSourceSha256")
        && decision.get("deployedStorageContractSha256") == Some(&Value::Null)
        && !commit.is_empty()
        && !commit.ends_with("-dirty");
    let steps = next_steps(root, if recertifiable { commit } else { "" });
    decision.insert(
        "message".into(),
        Value::String(format!(
            "{head}; refused: {reason}. Nothing was built, replaced or stopped.\n{steps}"
        )),
    );
    Ok(Value::Object(decision))
}

fn inside_live_checkout(path: &Path) -> bool {
    let resolved = resolve_non_strict(path);
    let mut cur = resolved.as_path();
    loop {
        if cur
            .join("data")
            .join("native-storage-connection.json")
            .exists()
        {
            return true;
        }
        match cur.parent() {
            Some(p) if p != cur => cur = p,
            _ => return false,
        }
    }
}

fn non_live_work_parent(fixture: &Path, fixture_dev: u64) -> Option<PathBuf> {
    let resolved = resolve_non_strict(fixture);
    let mut cur = resolved.parent();
    while let Some(cand) = cur {
        #[cfg(unix)]
        {
            let Ok(meta) = fs::metadata(cand) else {
                break;
            };
            if meta.dev() != fixture_dev {
                break;
            }
        }
        #[cfg(not(unix))]
        let _ = fixture_dev;
        if !inside_live_checkout(cand) {
            return Some(cand.to_path_buf());
        }
        cur = cand.parent().filter(|p| *p != cand);
    }
    None
}

fn sync_build_snapshot(payload: &Value) -> OpsResult<Value> {
    let snapshot = PathBuf::from(str_field(payload, "snapshot")?);
    let layout = payload
        .get("layout")
        .and_then(Value::as_array)
        .ok_or_else(|| OpsError::value_error("missing layout"))?;
    let external = payload
        .get("external")
        .and_then(Value::as_array)
        .ok_or_else(|| OpsError::value_error("missing external"))?;

    if fs::symlink_metadata(&snapshot).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(OpsError::runtime_error(
            "The storage build snapshot must not be a symlink.",
        ));
    }
    fs::create_dir_all(&snapshot).map_err(|e| map_io_err(&e))?;

    let snapshot_parent_raw = snapshot
        .parent()
        .ok_or_else(|| OpsError::runtime_error("snapshot has no parent"))?;
    let snapshot_name = snapshot
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tofu-db");

    let mut copies: Vec<(Option<PathBuf>, PathBuf)> = Vec::new();
    let mut target_crates: Vec<PathBuf> = Vec::new();
    let mut member_dirs: Vec<String> = Vec::new();
    let mut needs_workspace = false;

    for item in layout {
        let loc = PathBuf::from(str_field(item, "location")?);
        let rel = str_field(item, "relative")?;
        let inherits = bool_field(item, "inherits", false);
        let target_crate = if rel == "." {
            snapshot.clone()
        } else {
            snapshot_parent_raw.join(rel)
        };
        target_crates.push(target_crate.clone());
        if rel != "." {
            member_dirs.push(rel.to_owned());
            needs_workspace = needs_workspace || inherits;
        }
        if let Some(paths) = item.get("paths").and_then(Value::as_array) {
            for p_str in paths.iter().filter_map(Value::as_str) {
                let src = PathBuf::from(p_str);
                let target = target_crate.join(
                    src.strip_prefix(&loc)
                        .map_err(|_| OpsError::runtime_error("source outside crate location"))?,
                );
                copies.push((Some(src), target));
            }
        }
    }

    let mut workspace_manifest = String::new();
    if needs_workspace {
        let mut sorted_members = member_dirs.clone();
        sorted_members.sort();
        let listing = sorted_members
            .iter()
            .map(|m| format!("\"{m}\""))
            .collect::<Vec<_>>()
            .join(", ");
        workspace_manifest = format!(
            "[workspace]\nresolver = \"2\"\nmembers = [{listing}]\nexclude = [\"{snapshot_name}\"]\n[workspace.package]\nedition = \"2021\"\nrust-version = \"1.85\"\nlicense = \"Apache-2.0\"\n"
        );
        copies.push((None, snapshot_parent_raw.join("Cargo.toml")));
    }

    let external_root = snapshot_parent_raw
        .parent()
        .ok_or_else(|| OpsError::runtime_error("snapshot parent has no parent"))?;
    let ledger = snapshot_parent_raw.join(".external-inputs.json");
    if fs::symlink_metadata(&ledger).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(OpsError::runtime_error(
            "The external input ledger must not be a symlink.",
        ));
    }
    let previous: Vec<String> = if ledger.exists() {
        let raw = fs::read_to_string(&ledger).map_err(|e| map_io_err(&e))?;
        let val: Value = serde_json::from_str(&raw).map_err(|_| {
            OpsError::runtime_error("The external input ledger contains unsafe paths.")
        })?;
        let arr = val.as_array().ok_or_else(|| {
            OpsError::runtime_error("The external input ledger contains unsafe paths.")
        })?;
        let mut out = Vec::with_capacity(arr.len());
        for entry in arr {
            let s = entry.as_str().ok_or_else(|| {
                OpsError::runtime_error("The external input ledger contains unsafe paths.")
            })?;
            if !validate_safe_external_key(s) {
                return Err(OpsError::runtime_error(
                    "The external input ledger contains unsafe paths.",
                ));
            }
            out.push(s.to_owned());
        }
        out
    } else {
        Vec::new()
    };
    let prev_set: BTreeSet<String> = previous.iter().cloned().collect();
    let mut ext_pairs: Vec<(String, PathBuf)> = Vec::new();
    let mut ext_set: BTreeSet<String> = BTreeSet::new();
    for pair in external {
        let arr = pair
            .as_array()
            .ok_or_else(|| OpsError::value_error("external entry must be [key, path]"))?;
        let k = arr
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| OpsError::value_error("external key must be str"))?;
        let p = arr
            .get(1)
            .and_then(Value::as_str)
            .ok_or_else(|| OpsError::value_error("external path must be str"))?;
        ext_set.insert(k.to_owned());
        ext_pairs.push((k.to_owned(), PathBuf::from(p)));
    }
    let ext_root_resolved = resolve_non_strict(external_root);
    for key in prev_set.union(&ext_set) {
        let target = external_root.join(key);
        if resolve_non_strict(&target) != ext_root_resolved.join(key) {
            return Err(OpsError::runtime_error(
                "The external input snapshot contains an unsafe path.",
            ));
        }
    }
    for (key, _) in &ext_pairs {
        let target = external_root.join(key);
        if !prev_set.contains(key) && target.exists() {
            return Err(OpsError::runtime_error(
                "The external input target is not owned by this snapshot.",
            ));
        }
    }
    for (key, src_path) in &ext_pairs {
        let target = external_root.join(key);
        if resolve_non_strict(&target) != ext_root_resolved.join(key) {
            return Err(OpsError::runtime_error(
                "The external input snapshot contains an unsafe path.",
            ));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| map_io_err(&e))?;
        }
        let content = fs::read(src_path).map_err(|e| map_io_err(&e))?;
        let existing_matches =
            target.is_file() && fs::read(&target).ok().as_deref() == Some(content.as_slice());
        if !existing_matches {
            fs::write(&target, &content).map_err(|e| map_io_err(&e))?;
        }
    }
    for key in prev_set.difference(&ext_set) {
        let target = external_root.join(key);
        if resolve_non_strict(&target) != ext_root_resolved.join(key) {
            return Err(OpsError::runtime_error(
                "The external input snapshot contains an unsafe path.",
            ));
        }
        let _ = fs::remove_file(&target);
    }
    let ext_keys: Vec<&String> = ext_pairs.iter().map(|(k, _)| k).collect();
    fs::write(
        &ledger,
        serde_json::to_string(&ext_keys).unwrap_or_else(|_| "[]".to_owned()),
    )
    .map_err(|e| map_io_err(&e))?;

    let snapshot_parent = resolve_non_strict(snapshot_parent_raw);
    let mut watched_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for loc in &target_crates {
        for name in ["src", ".cargo"] {
            watched_dirs.insert(loc.join(name));
        }
    }
    for dir in &watched_dirs {
        let is_sym = fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink());
        if resolve_non_strict(dir)
            .strip_prefix(&snapshot_parent)
            .is_err()
            || is_sym
        {
            return Err(OpsError::runtime_error(
                "The storage build snapshot contains an unsafe path.",
            ));
        }
        fs::create_dir_all(dir).map_err(|e| map_io_err(&e))?;
    }

    let mut retained: BTreeSet<PathBuf> = BTreeSet::new();
    for (maybe_src, target) in &copies {
        let is_sym = fs::symlink_metadata(target).is_ok_and(|m| m.file_type().is_symlink());
        if resolve_non_strict(target)
            .strip_prefix(&snapshot_parent)
            .is_err()
            || is_sym
        {
            return Err(OpsError::runtime_error(
                "The storage build snapshot contains an unsafe path.",
            ));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| map_io_err(&e))?;
        }
        let content = match maybe_src {
            None => workspace_manifest.as_bytes().to_vec(),
            Some(src) => fs::read(src).map_err(|e| map_io_err(&e))?,
        };
        let existing_matches =
            target.is_file() && fs::read(target).ok().as_deref() == Some(content.as_slice());
        if !existing_matches {
            fs::write(target, &content).map_err(|e| map_io_err(&e))?;
        }
        retained.insert(target.clone());
    }
    if needs_workspace {
        retained.insert(snapshot_parent_raw.join("Cargo.toml"));
    }

    let mut owned_roots = target_crates;
    if let Ok(entries) = fs::read_dir(snapshot_parent_raw) {
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if p == snapshot || !ft.is_dir() || ft.is_symlink() {
                continue;
            }
            if p.join("Cargo.toml").is_file() && !owned_roots.contains(&p) {
                owned_roots.push(p);
            }
        }
    }
    let member_set: BTreeSet<String> = member_dirs.into_iter().collect();
    for owned in &owned_roots {
        if !owned.is_dir() {
            continue;
        }
        for entry in WalkDir::new(owned)
            .contents_first(true)
            .into_iter()
            .flatten()
        {
            let p = entry.path();
            if p == owned.as_path() {
                continue;
            }
            let ft = entry.file_type();
            if ft.is_symlink() {
                if p.is_dir() || !retained.contains(p) {
                    return Err(OpsError::runtime_error(
                        "The storage build snapshot contains an unsafe path.",
                    ));
                }
            } else if ft.is_dir() {
                if !watched_dirs.contains(p)
                    && fs::read_dir(p).is_ok_and(|mut it| it.next().is_none())
                {
                    let _ = fs::remove_dir(p);
                }
            } else if !retained.contains(p) {
                fs::remove_file(p).map_err(|e| map_io_err(&e))?;
            }
        }
        let owned_name = owned.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if owned != &snapshot
            && !member_set.contains(owned_name)
            && fs::read_dir(owned).is_ok_and(|mut it| it.next().is_none())
        {
            let _ = fs::remove_dir(owned);
        }
    }

    let stale_root = snapshot_parent_raw.join("Cargo.toml");
    if !needs_workspace && stale_root.is_file() && !retained.contains(&stale_root) {
        let _ = fs::remove_file(&stale_root);
    }

    Ok(Value::Null)
}

fn cache_compiler_path(executable: Option<&str>) -> Option<String> {
    let exe = executable?;
    if exe.is_empty() || !Path::new(exe).is_absolute() || !Path::new(exe).is_file() {
        return Some(exe.to_owned());
    }
    let p = Path::new(exe);
    let parent = resolve_non_strict(p.parent()?);
    let name = p.file_name()?;
    Some(parent.join(name).to_string_lossy().into_owned())
}

fn cache_library_path(value: &str, pathsep: &str) -> String {
    value
        .split(pathsep)
        .map(|entry| {
            let p = Path::new(entry);
            if p.is_absolute() && p.is_dir() {
                resolve_non_strict(p).to_string_lossy().into_owned()
            } else {
                entry.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(pathsep)
}

fn resolve_cargo(payload: &Value) -> OpsResult<Value> {
    let env_map = str_map_field(payload, "environment");
    let declared = str_map_field(payload, "declared");
    let defpath = opt_str_field(payload, "defpath").unwrap_or("/bin:/usr/bin");
    let pathsep = opt_str_field(payload, "pathsep").unwrap_or(":");
    let home = opt_str_field(payload, "home").unwrap_or("");
    let which_cargo_homes = payload.get("which_cargo_homes").and_then(Value::as_object);
    let which_path = opt_str_field(payload, "which_path").filter(|s| !s.is_empty());
    let which_home = opt_str_field(payload, "which_home").filter(|s| !s.is_empty());

    let mut resolved = env_map.clone();
    let mut ignored: Vec<String> = Vec::new();

    let mut existing_decls = |name: &str| -> Vec<(String, String)> {
        let mut found = Vec::new();
        let mut seen = BTreeSet::new();
        for (origin, map) in [
            ("the process environment", &env_map),
            ("the project .env", &declared),
        ] {
            let Some(val) = map.get(name).filter(|s| !s.is_empty()) else {
                continue;
            };
            if !seen.insert(val.clone()) {
                continue;
            }
            if expanduser(val, Some(home)).is_dir() {
                found.push((origin.to_owned(), val.clone()));
            } else {
                ignored.push(format!("{name}={val} from {origin} does not exist"));
            }
        }
        found
    };

    let rustup_homes = existing_decls("RUSTUP_HOME");
    if let Some((_, first)) = rustup_homes.first() {
        resolved.insert("RUSTUP_HOME".into(), first.clone());
    } else {
        resolved.remove("RUSTUP_HOME");
    }
    let cargo_homes = existing_decls("CARGO_HOME");
    if let Some((_, first)) = cargo_homes.first() {
        resolved.insert("CARGO_HOME".into(), first.clone());
    } else {
        resolved.remove("CARGO_HOME");
    }

    let search_path = resolved
        .get("PATH")
        .cloned()
        .unwrap_or_else(|| defpath.to_owned());

    let mut cargo: Option<String> = None;
    let mut source = "not found".to_owned();
    for (origin, val) in &cargo_homes {
        let bin_dir = expanduser(val, Some(home))
            .join("bin")
            .to_string_lossy()
            .into_owned();
        let found = which_cargo_homes
            .and_then(|m| m.get(&bin_dir))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(c) = found {
            cargo = Some(c.to_owned());
            resolved.insert("CARGO_HOME".into(), val.clone());
            source = format!("CARGO_HOME from {origin} ({val})");
            break;
        }
    }
    if cargo.is_none() {
        if let Some(c) = which_path {
            cargo = Some(c.to_owned());
            source = "cargo on PATH".to_owned();
        }
    }
    if cargo.is_none() {
        if let Some(c) = which_home {
            cargo = Some(c.to_owned());
            source = "HOME/.cargo/bin".to_owned();
        }
    }
    if let Some(ref c) = cargo {
        let abs = lexical_normalize(&if Path::new(c).is_absolute() {
            PathBuf::from(c)
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("/"))
                .join(c)
        });
        let abs_str = abs.to_string_lossy().into_owned();
        let parent_str = abs
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        resolved.insert("PATH".into(), format!("{parent_str}{pathsep}{search_path}"));
        cargo = Some(abs_str);
    }
    Ok(json!({
        "cargo": cargo,
        "environment": resolved,
        "source": source,
        "ignored": ignored,
    }))
}

fn build_env_plan(payload: &Value) -> OpsResult<Value> {
    let mut build_env = str_map_field(payload, "build_environment");
    let cargo = str_field(payload, "cargo")?;
    let target_root = PathBuf::from(str_field(payload, "target_root")?);
    let platform_str = opt_str_field(payload, "platform").unwrap_or("");
    let libc_ver = payload
        .get("libc_ver")
        .cloned()
        .unwrap_or_else(|| json!(["", ""]));
    let pathsep = opt_str_field(payload, "pathsep").unwrap_or(":");
    let is_linux = bool_field(payload, "is_linux", true);
    let is_nt = bool_field(payload, "is_nt", false);

    build_env
        .entry("CARGO_PROFILE_RELEASE_CODEGEN_UNITS".into())
        .or_insert_with(|| RELEASE_CODEGEN_UNITS.to_owned());
    build_env
        .entry("CARGO_PROFILE_RELEASE_LTO".into())
        .or_insert_with(|| "false".to_owned());
    build_env
        .entry("CARGO_PROFILE_RELEASE_INCREMENTAL".into())
        .or_insert_with(|| "true".to_owned());

    let mut linker_obj = Map::new();
    for key in [
        "CFLAGS",
        "CXXFLAGS",
        "LD_LIBRARY_PATH",
        "LIBRARY_PATH",
        "RUSTFLAGS",
    ] {
        let raw = build_env.get(key).map(String::as_str).unwrap_or("");
        let val = if key == "LD_LIBRARY_PATH" || key == "LIBRARY_PATH" {
            cache_library_path(raw, pathsep)
        } else {
            raw.to_owned()
        };
        linker_obj.insert(key.into(), Value::String(val));
    }
    let linker_val = Value::Object(linker_obj);
    let cargo_canon = cache_compiler_path(Some(cargo));
    let cc_canon = cache_compiler_path(build_env.get("CC").map(String::as_str));

    let host_obj = json!({
        "cargo": cargo_canon,
        "compiler": cc_canon,
        "libc": libc_ver,
        "linker_environment": linker_val,
        "platform": platform_str,
    });
    // Match Python's `json.dumps(..., sort_keys=True)` which uses `", "` and `": "`.
    let py_dump_sorted = |v: &Value| -> String { format_python_json(v) };
    let host_json = py_dump_sorted(&host_obj);
    let host_key = sha256_bytes(host_json.as_bytes())[..16].to_owned();
    let linker_sha = sha256_bytes(py_dump_sorted(&linker_val).as_bytes());

    let target_dir = target_root.join(format!("update-build-{host_key}"));
    build_env.insert(
        "CARGO_TARGET_DIR".into(),
        target_dir.to_string_lossy().into_owned(),
    );
    let mut command = vec![
        cargo.to_owned(),
        "build".to_owned(),
        "--release".to_owned(),
        "--locked".to_owned(),
    ];
    if is_linux {
        command.push("--features".to_owned());
        command.push("embedded-mimalloc".to_owned());
    }
    let binary_name = if is_nt { "tofu-db.exe" } else { "tofu-db" };
    let binary_path = target_dir.join("release").join(binary_name);
    let progress_identity = format!(
        "Storage engine compiler identity: cargo={}; compiler={}; linkerSha256={linker_sha}",
        cargo_canon.as_deref().unwrap_or("None"),
        cc_canon.as_deref().unwrap_or("None"),
    );

    Ok(json!({
        "build_environment": build_env,
        "host_key": host_key,
        "target_dir": target_dir.to_string_lossy().into_owned(),
        "command": command,
        "binary_path": binary_path.to_string_lossy().into_owned(),
        "progress_identity": progress_identity,
    }))
}

fn format_python_json(v: &Value) -> String {
    match v {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned()),
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(format_python_json).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let mut sorted: BTreeMap<&String, &Value> = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k, val);
            }
            let items: Vec<String> = sorted
                .into_iter()
                .map(|(k, val)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_owned()),
                        format_python_json(val)
                    )
                })
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "serverctl_ne_parse_override" => parse_override(payload),
        "serverctl_ne_crate_source_paths" => {
            let crate_dir = Path::new(str_field(payload, "crate")?);
            let manifest = payload.get("manifest").unwrap_or(&Value::Null);
            let paths: Vec<String> = crate_source_paths(crate_dir, manifest)
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            Ok(json!(paths))
        }
        "serverctl_ne_normalized" => {
            let rel = str_field(payload, "relative")?;
            Ok(Value::String(normalized_posix(rel)))
        }
        "serverctl_ne_external_inputs" => {
            let root = Path::new(str_field(payload, "root")?);
            let values = payload.get("values").unwrap_or(&Value::Null);
            let entries: Vec<Value> = external_source_inputs(root, values)?
                .into_iter()
                .map(|(k, p)| json!([k, p.to_string_lossy().into_owned()]))
                .collect();
            Ok(Value::Array(entries))
        }
        "serverctl_ne_source_layout_plan" => source_layout_plan(payload),
        "serverctl_ne_fingerprint_entries" => fingerprint_entries(payload),
        "serverctl_ne_generated_engine_sources" => {
            let root = Path::new(str_field(payload, "root")?);
            Ok(json!(generated_engine_sources(root)))
        }
        "serverctl_ne_failure_output" => {
            let path = Path::new(str_field(payload, "path")?);
            let size = i64_field(payload, "size", 0).max(0) as u64;
            let head = i64_field(payload, "head_bytes", 4096).max(0) as usize;
            let tail = i64_field(payload, "tail_bytes", 12288).max(0) as usize;
            Ok(Value::String(failure_output(path, size, head, tail)?))
        }
        "serverctl_ne_validate_build_info" => {
            let stdout = str_field(payload, "stdout")?;
            let stderr = opt_str_field(payload, "stderr").unwrap_or("");
            let parsed: Result<Value, _> = serde_json::from_str(stdout);
            if let Ok(info) = parsed {
                let valid = info.get("format").and_then(Value::as_str) == Some("tofu-db-build.v1")
                    && is_sha256(info.get("source_sha256").and_then(Value::as_str));
                if valid {
                    return Ok(info);
                }
            }
            let diag = if stderr.is_empty() {
                String::new()
            } else {
                format!(" Engine stderr: {stderr}")
            };
            Err(OpsError::runtime_error(format!(
                "Storage engine has no verifiable source identity; an engine update is required.{diag}"
            ))
            .with_code("admission_refused"))
        }
        "serverctl_ne_deployment_receipt" => {
            let bin = Path::new(str_field(payload, "binary")?);
            Ok(deployment_receipt(bin))
        }
        "serverctl_ne_contract_binding" => {
            let bin = Path::new(str_field(payload, "binary")?);
            let source_sha = str_field(payload, "source_sha256")?;
            let bin_sha = str_field(payload, "binary_sha256")?;
            let contract = str_field(payload, "contract")?;
            let receipt = deployment_receipt(bin);
            let commit = receipt
                .get("deployment_checkout_head")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if receipt.get("binary_sha256").and_then(Value::as_str) == Some(bin_sha)
                && receipt.get("source_sha256").and_then(Value::as_str) == Some(source_sha)
                && is_sha256(
                    receipt
                        .get("storage_contract_sha256")
                        .and_then(Value::as_str),
                )
                && receipt
                    .get("storage_contract_sha256")
                    .and_then(Value::as_str)
                    == Some(contract)
            {
                let build_json = bin
                    .parent()
                    .map(|p| p.join("build.json").to_string_lossy().into_owned())
                    .unwrap_or_default();
                return Ok(json!({
                    "matched_receipt": true,
                    "bound": contract,
                    "where": build_json,
                    "commit": commit,
                }));
            }
            let recorded = if receipt.get("binary_sha256").and_then(Value::as_str) == Some(bin_sha)
            {
                receipt
                    .get("storage_contract_sha256")
                    .and_then(Value::as_str)
                    .filter(|s| is_sha256(Some(s)))
                    .map(ToOwned::to_owned)
            } else {
                None
            };
            Ok(json!({
                "matched_receipt": false,
                "recorded": recorded,
                "commit": commit,
            }))
        }
        "serverctl_ne_retention_refusal" => {
            let root = resolve_non_strict(Path::new(str_field(payload, "root")?));
            let binary_sha = opt_str_field(payload, "binary_sha256").unwrap_or("");
            let binary_str = opt_str_field(payload, "binary").unwrap_or("");
            let contract = str_field(payload, "contract")?;
            let has_cert_record = bool_field(payload, "has_cert_record", false);

            let mut bound: Option<String> = None;
            let bin = Path::new(binary_str);
            if bin.file_name().is_some() {
                let resolved_bin = resolve_non_strict(bin);
                if resolved_bin
                    .strip_prefix(root.join(MANAGED_ENGINE_ROOT))
                    .is_ok()
                {
                    let receipt = deployment_receipt(&resolved_bin);
                    if receipt.get("binary_sha256").and_then(Value::as_str) == Some(binary_sha) {
                        if let Some(c) = receipt
                            .get("storage_contract_sha256")
                            .and_then(Value::as_str)
                            .filter(|s| is_sha256(Some(s)))
                        {
                            bound = Some(c.to_owned());
                        }
                    }
                }
            }
            if bound.is_none() && has_cert_record {
                bound = Some(contract.to_owned());
            }
            let b12 = &binary_sha[..binary_sha.len().min(12)];
            let c12 = &contract[..contract.len().min(12)];
            let refusal = match bound {
                None => format!(
                    "the retained storage host runs engine {b12}, whose storage contract is not recorded; this source needs storage contract {c12}"
                ),
                Some(ref b) if b != contract => format!(
                    "the retained storage host runs engine {b12} with storage contract {}; this source needs storage contract {c12}",
                    &b[..b.len().min(12)]
                ),
                _ => String::new(),
            };
            Ok(Value::String(refusal))
        }
        "serverctl_ne_parse_engine_decision" => {
            let text = opt_str_field(payload, "text").unwrap_or("");
            Ok(parse_engine_decision(text).unwrap_or(Value::Null))
        }
        "serverctl_ne_uncertified_head_decision" => uncertified_head_decision(payload),
        "serverctl_ne_inside_live_checkout" => {
            let p = Path::new(str_field(payload, "path")?);
            Ok(Value::Bool(inside_live_checkout(p)))
        }
        "serverctl_ne_non_live_work_parent" => {
            let fixture = Path::new(str_field(payload, "fixture")?);
            let dev = payload
                .get("fixture_dev")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Ok(match non_live_work_parent(fixture, dev) {
                Some(p) => Value::String(p.to_string_lossy().into_owned()),
                None => Value::Null,
            })
        }
        "serverctl_ne_select_certification_fixture" => {
            let authority = Path::new(str_field(payload, "authority")?);
            let in_use = bool_field(payload, "in_use", false);
            let record_dirs = str_vec_field(payload, "record_dirs");
            let settled =
                authority.join("CONTROL").is_file() && authority.join("payload-segments").is_dir();
            if settled && !in_use {
                return Ok(json!({"fixture": authority.to_string_lossy().into_owned()}));
            }
            let mut recorded: Vec<(String, PathBuf)> = Vec::new();
            for dir_str in record_dirs {
                let rec_path = Path::new(&dir_str).join("certification.json");
                let Ok(raw) = fs::read_to_string(&rec_path) else {
                    continue;
                };
                let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                let Some(fix_path) = doc
                    .get("fixture")
                    .and_then(|f| f.get("path"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let Some(expected_ctrl) = doc
                    .get("fixture")
                    .and_then(|f| f.get("control_sha256"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let Some(cert_utc) = doc.get("certified_utc").and_then(Value::as_str) else {
                    continue;
                };
                let fixture = PathBuf::from(fix_path);
                if sha256_file(&fixture.join("CONTROL")).ok().as_deref() == Some(expected_ctrl) {
                    recorded.push((cert_utc.to_owned(), fixture));
                }
            }
            if let Some((_, best)) = recorded
                .into_iter()
                .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
            {
                return Ok(json!({"fixture": best.to_string_lossy().into_owned()}));
            }
            let refused =
                "Cannot certify HEAD's storage engine automatically, so nothing was stopped: ";
            let msg = if !in_use {
                format!(
                    "{refused}{} is no TofuDB store and no earlier certification fixture is intact; certify it with the storage engine gate (docs/NATIVE_STORAGE_LIFECYCLE.md), then start again.",
                    authority.display()
                )
            } else {
                format!(
                    "{refused}{} is served by a running storage engine and no earlier certification fixture is intact; stop Tofu (`tofu ctl stop`) and start it again, which certifies against the stopped store.",
                    authority.display()
                )
            };
            Err(OpsError::runtime_error(msg))
        }
        "serverctl_ne_verify_library" => {
            let bin = Path::new(str_field(payload, "binary")?);
            let info = payload
                .get("info")
                .ok_or_else(|| OpsError::value_error("missing info"))?;
            let is_linux = bool_field(payload, "is_linux", true);
            let parent = bin
                .parent()
                .ok_or_else(|| OpsError::runtime_error("The embedded storage engine pair is incomplete or mismatched. Use Update to prepare it.").with_code("admission_refused"))?;
            let ok = (|| -> Option<bool> {
                let raw = fs::read_to_string(parent.join("build.json")).ok()?;
                let rec: Value = serde_json::from_str(&raw).ok()?;
                let expected = rec.get("library_sha256")?.as_str()?;
                let actual = sha256_file(&parent.join("libtofu_db.so")).ok()?;
                let rec_src = rec.get("source_sha256")?.as_str()?;
                let info_src = info.get("source_sha256")?.as_str()?;
                let selected_alloc = if is_linux { "mimalloc" } else { "system" };
                let info_alloc = info.get("embedded_allocator").and_then(Value::as_str);
                Some(
                    actual == expected && rec_src == info_src && info_alloc == Some(selected_alloc),
                )
            })()
            .unwrap_or(false);
            if !ok {
                return Err(OpsError::runtime_error(
                    "The embedded storage engine pair is incomplete or mismatched. Use Update to prepare it.",
                )
                .with_code("admission_refused"));
            }
            Ok(Value::Null)
        }
        "serverctl_ne_verify_library_source_parse" => {
            let reported = str_field(payload, "reported")?;
            let expected = str_field(payload, "expected")?;
            let is_linux = bool_field(payload, "is_linux", true);
            let Some(caps) = lib_report_re().captures(reported) else {
                return Err(OpsError::runtime_error(
                    "The candidate embedded library returned invalid build metadata; publication was cancelled.",
                ));
            };
            let actual_source = &caps[1];
            let allocator = &caps[2];
            if actual_source != expected {
                return Err(OpsError::runtime_error(format!(
                    "The candidate embedded library source identity differs from the binary (expected {expected}, got {actual_source}); publication was cancelled."
                )));
            }
            let selected_alloc = if is_linux { "1" } else { "0" };
            if allocator != selected_alloc {
                return Err(OpsError::runtime_error(format!(
                    "The candidate embedded library allocator is incompatible (expected {selected_alloc}, got {allocator}); publication was cancelled."
                )));
            }
            Ok(Value::Null)
        }
        "serverctl_ne_verify_pin" => {
            let bin = Path::new(str_field(payload, "binary")?);
            let mut pin = opt_str_field(payload, "expected_sha256")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let sidecar_name = format!(
                "{}.sha256",
                bin.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
            let sidecar = bin.with_file_name(sidecar_name);
            if pin.is_empty() && sidecar.exists() {
                let raw = fs::read_to_string(&sidecar).map_err(|e| map_io_err(&e))?;
                pin = raw
                    .split_whitespace()
                    .next()
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_else(|| "invalid".to_owned());
            }
            if !pin.is_empty() {
                let actual = sha256_file(bin).map_err(|e| map_io_err(&e))?;
                if pin != actual {
                    return Err(OpsError::runtime_error(
                        "The storage engine content pin does not match its artifact.",
                    ));
                }
            }
            Ok(Value::Null)
        }
        "serverctl_ne_reconcile_project_pin" => {
            let root = Path::new(str_field(payload, "root")?);
            let project = str_map_field(payload, "project");
            let env_map = str_map_field(payload, "environment");
            let inherited = env_map
                .get("TOFUDB_EXPECTED_SHA256")
                .map(String::as_str)
                .unwrap_or("");
            let current = project
                .get("TOFUDB_EXPECTED_SHA256")
                .map(String::as_str)
                .unwrap_or("");
            if inherited.is_empty() || current.is_empty() || inherited == current {
                return Ok(json!({"changed": false}));
            }
            let bin_raw = env_map
                .get("TOFUDB_BIN")
                .filter(|s| !s.is_empty())
                .map(|s| expanduser(s, None))
                .unwrap_or_else(|| managed_engine_root(root).join("release/tofu-db"));
            let binary = resolve_non_strict(&bin_raw);
            let managed_root = resolve_non_strict(&managed_engine_root(root));
            if binary.strip_prefix(&managed_root).is_err() {
                return Ok(json!({"changed": false}));
            }
            let receipt = deployment_receipt(&binary);
            if receipt
                .get("previous_binary_sha256")
                .and_then(Value::as_str)
                != Some(inherited)
                || receipt.get("binary_sha256").and_then(Value::as_str) != Some(current)
            {
                return Ok(json!({"changed": false}));
            }
            let Ok(actual) = sha256_file(&binary) else {
                return Ok(json!({"changed": false}));
            };
            if actual != current.trim().to_ascii_lowercase() {
                return Ok(json!({"changed": false}));
            }
            Ok(json!({"changed": true, "current": current}))
        }
        "serverctl_ne_prebuilt_plan" => {
            let root = Path::new(str_field(payload, "root")?);
            let env_map = str_map_field(payload, "environment");
            if env_map.get("TOFU_TOFUDB_NO_DOWNLOAD").map(String::as_str) == Some("1") {
                return Ok(Value::Null);
            }
            let raw_machine = opt_str_field(payload, "machine")
                .unwrap_or("")
                .to_ascii_lowercase();
            let machine = match raw_machine.as_str() {
                "amd64" => "x86_64",
                "arm64" => "aarch64",
                other => other,
            };
            if !matches!(machine, "x86_64" | "aarch64") {
                return Ok(Value::Null);
            }
            let system = opt_str_field(payload, "system").unwrap_or("");
            let triple = match system {
                "Linux" => format!("{machine}-unknown-linux-musl"),
                "Darwin" => {
                    let dm = if machine == "aarch64" {
                        "arm64"
                    } else {
                        machine
                    };
                    format!("{dm}-apple-darwin")
                }
                _ => return Ok(Value::Null),
            };
            let version = fs::read_to_string(root.join("VERSION"))
                .map_err(|e| map_io_err(&e))?
                .trim()
                .to_owned();
            if !version_re().is_match(&version) {
                return Err(OpsError::runtime_error(
                    "Invalid application release version.",
                ));
            }
            let name = format!("tofu-db-{version}-{triple}.tar.gz");
            let base = env_map
                .get("TOFU_TOFUDB_PREBUILT_BASE_URL")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    format!("https://github.com/rangehow/ToFu/releases/download/v{version}")
                });
            let base_trimmed = base.trim_end_matches('/');
            Ok(json!({
                "version": version,
                "triple": triple,
                "name": name,
                "archive_url": format!("{base_trimmed}/{name}"),
                "checksum_url": format!("{base_trimmed}/{name}.sha256"),
            }))
        }
        "serverctl_ne_sync_build_snapshot" => sync_build_snapshot(payload),
        "serverctl_ne_record_and_retire_build_cache" => {
            let placement_root = Path::new(str_field(payload, "placement_root")?);
            let selected = Path::new(str_field(payload, "selected")?);
            let root = str_field(payload, "root")?;
            let marker = selected.join(BUILD_CACHE_CHECKOUT);
            if !marker.exists() {
                atomic_write_bytes(&marker, root.as_bytes(), None, false)?;
            }
            let mut removed: Vec<String> = Vec::new();
            if let Ok(entries) = fs::read_dir(placement_root) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if p == selected || !ft.is_dir() || ft.is_symlink() {
                        continue;
                    }
                    let Ok(raw) = fs::read_to_string(p.join(BUILD_CACHE_CHECKOUT)) else {
                        continue;
                    };
                    let checkout = raw.trim();
                    if !checkout.is_empty() && fs::symlink_metadata(checkout).is_err() {
                        let _ = fs::remove_dir_all(&p);
                        removed.push(p.to_string_lossy().into_owned());
                    }
                }
            }
            Ok(json!({"removed": removed}))
        }
        "serverctl_ne_resolve_cargo" => resolve_cargo(payload),
        "serverctl_ne_build_env_plan" => build_env_plan(payload),
        "serverctl_ne_certification_disabled" => {
            let env_map = str_map_field(payload, "environment");
            let val = env_map
                .get("TOFUDB_ENGINE_CERTIFICATION")
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            Ok(Value::Bool(matches!(
                val.as_str(),
                "off" | "0" | "false" | "disabled" | "none"
            )))
        }
        "serverctl_ne_owner_override" => {
            let expected = str_field(payload, "expected")?;
            let digest = sha256_bytes(format!("tofu-owner-engine-rebuild:{expected}").as_bytes())
                [..32]
                .to_owned();
            Ok(json!({
                "decision_id": digest,
                "operator": "owner-policy",
                "reason": "engine certification disabled; rebuild changed engine source",
            }))
        }
        "serverctl_ne_check_storage_config" => {
            let orig = str_map_field(payload, "original");
            let curr = str_map_field(payload, "current");
            let changed = [
                "TOFUDB_BIN",
                "TOFUDB_EXPECTED_SHA256",
                "TOFU_PERSONAL_STORAGE_BACKEND",
                "TOFU_DEPLOYMENT_MODE",
                "TOFUDB_TRANSPORT",
            ]
            .iter()
            .any(|k| orig.get(*k) != curr.get(*k));
            if changed {
                return Err(OpsError::runtime_error(
                    "Storage configuration changed during preparation. Restart was not started and the current server is still running. Review the new configuration, then choose Restart again.",
                ));
            }
            Ok(Value::Null)
        }
        "serverctl_ne_managed_destination" => {
            let root = Path::new(str_field(payload, "root")?);
            let env_map = str_map_field(payload, "environment");
            let is_nt = bool_field(payload, "is_nt", false);
            let name = if is_nt { "tofu-db.exe" } else { "tofu-db" };
            let target = env_map
                .get("TOFUDB_BIN")
                .filter(|s| !s.is_empty())
                .map(|s| expanduser(s, None))
                .unwrap_or_else(|| managed_engine_root(root).join("release").join(name));
            Ok(Value::String(
                resolve_non_strict(&target).to_string_lossy().into_owned(),
            ))
        }
        "serverctl_ne_prepare_isolated_dir" => {
            let root = resolve_non_strict(Path::new(str_field(payload, "root")?));
            let output_raw = Path::new(str_field(payload, "output")?);
            let output_abs = if output_raw.is_absolute() {
                output_raw.to_path_buf()
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("/"))
                    .join(output_raw)
            };
            if resolve_non_strict(&output_abs).strip_prefix(&root).is_ok() {
                return Err(OpsError::runtime_error(
                    "Isolated preparation output must be outside the source checkout.",
                ));
            }
            fs::create_dir(&output_abs).map_err(|e| map_io_err(&e))?;
            #[cfg(unix)]
            fs::set_permissions(&output_abs, fs::Permissions::from_mode(0o700))
                .map_err(|e| map_io_err(&e))?;
            Ok(json!({
                "root": root.to_string_lossy().into_owned(),
                "output": output_abs.to_string_lossy().into_owned(),
            }))
        }
        "serverctl_ne_record_override" => {
            let raw_reason = opt_str_field(payload, "reason").unwrap_or("");
            let reason: String = raw_reason.split_whitespace().collect::<Vec<_>>().join(" ");
            if reason.is_empty() {
                return Err(OpsError::value_error(
                    "Deploying an uncertified storage engine needs a reason.",
                ));
            }
            let pid = i64_field(payload, "pid", 0);
            let ppid = i64_field(payload, "ppid", 0);
            let parent_command = if ppid > 0 {
                fs::read(format!("/proc/{ppid}/cmdline"))
                    .ok()
                    .map(|raw| {
                        let replaced: Vec<u8> = raw
                            .into_iter()
                            .map(|b| if b == 0 { b' ' } else { b })
                            .collect();
                        String::from_utf8_lossy(&replaced).trim().to_owned()
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let seed = format!("{pid}:{ppid}:{}:{reason}", unix_now_ns());
            let decision_id = sha256_bytes(seed.as_bytes())[..32].to_owned();
            Ok(json!({
                "decision_id": decision_id,
                "reason": reason,
                "parent_command": parent_command,
            }))
        }
        "serverctl_ne_classify_run_result" => {
            let stdout_path = Path::new(str_field(payload, "stdout_path")?);
            let stdout_size = i64_field(payload, "stdout_size", 0).max(0) as u64;
            let stderr_path = Path::new(str_field(payload, "stderr_path")?);
            let stderr_size = i64_field(payload, "stderr_size", 0).max(0) as u64;
            let returncode = payload.get("returncode").and_then(Value::as_i64);
            let mut failure = opt_str_field(payload, "failure").unwrap_or("").to_owned();
            let subject =
                opt_str_field(payload, "failure_subject").unwrap_or("Storage engine preparation");
            let max_log_bytes = i64_field(payload, "max_log_bytes", 8 * 1024 * 1024).max(0) as u64;
            if stdout_size + stderr_size > max_log_bytes && failure.is_empty() {
                failure = format!("{subject} exceeded its log budget.");
            }
            let stderr = failure_output(stderr_path, stderr_size, 4096, 12288)?;
            let rc = returncode.unwrap_or(0);
            if !failure.is_empty() || rc != 0 {
                let stdout_rep = failure_output(stdout_path, stdout_size, 4096, 12288)?;
                let mut parts = Vec::new();
                if !stdout_rep.is_empty() {
                    parts.push(stdout_rep);
                }
                if !stderr.is_empty() {
                    parts.push(stderr);
                }
                let report = parts.join("\n");
                if !failure.is_empty() {
                    let msg = if report.is_empty() {
                        failure
                    } else {
                        format!("{failure}\n{report}")
                    };
                    return Ok(json!({"kind": "prep_error", "message": msg}));
                }
                if rc < 0 {
                    return Ok(json!({
                        "kind": "cancelled",
                        "message": format!("{subject} was terminated by signal {}; preparation was cancelled. {report}", -rc),
                    }));
                }
                return Ok(json!({
                    "kind": "cmd_failed",
                    "message": format!("{subject} failed (exit {rc}): {report}"),
                }));
            }
            let raw = fs::read(stdout_path).map_err(|e| map_io_err(&e))?;
            let take = (stdout_size as usize).min(raw.len());
            let stdout = String::from_utf8_lossy(&raw[..take]).trim().to_owned();
            Ok(json!({"kind": "ok", "stdout": stdout, "stderr": stderr}))
        }
        "serverctl_ne_resolve_c_compiler" => {
            let candidates = str_vec_field(payload, "candidates");
            let mut unique: Vec<String> = Vec::new();
            let mut seen = BTreeSet::new();
            for c in candidates {
                if !c.is_empty() && seen.insert(c.clone()) {
                    unique.push(c);
                }
            }
            let probe_in_rust = bool_field(payload, "probe_in_rust", true);
            let failed_external = bool_field(payload, "failed_external", false);
            if !failed_external && !probe_in_rust {
                return Ok(json!({"candidates": unique}));
            }
            if !failed_external && probe_in_rust {
                let env_map = str_map_field(payload, "probe_env");
                let tmp = std::env::temp_dir().join(format!(
                    "tofu-cc-probe-{}-{}",
                    std::process::id(),
                    unix_now_ns()
                ));
                if fs::create_dir_all(&tmp).is_ok() {
                    let src = tmp.join("probe.c");
                    let obj = tmp.join("probe.o");
                    let _ = fs::write(&src, "int main(void) { return 0; }\n");
                    let mut found = None;
                    for comp in &unique {
                        let mut cmd = Command::new(comp);
                        cmd.args(["-Wdate-time", "-c"])
                            .arg(&src)
                            .arg("-o")
                            .arg(&obj);
                        if !env_map.is_empty() {
                            cmd.env_clear().envs(&env_map);
                        }
                        if cmd.output().ok().is_some_and(|o| o.status.success()) {
                            found = Some(comp.clone());
                            break;
                        }
                    }
                    let _ = fs::remove_dir_all(&tmp);
                    if let Some(comp) = found {
                        return Ok(json!({"compiler": comp}));
                    }
                }
            }
            if !unique.is_empty() {
                return Err(OpsError::runtime_error(format!(
                    "Source storage build requires a C compiler that accepts -Wdate-time (cc-rs passes -Wno-error=date-time for libmimalloc-sys), but none of {} does. Install gcc 4.9 or newer, or provide a verified matching engine artifact. The existing server remains running.",
                    unique.join(", ")
                )));
            }
            Err(OpsError::runtime_error(
                "Source storage build requires a C compiler (cc, gcc or clang) on the service PATH; no usable compiler was found. Install a compiler or provide a verified matching engine artifact.",
            ))
        }
        "serverctl_ne_sibling_cargo_targets" => {
            let root = resolve_non_strict(Path::new(str_field(payload, "root")?));
            let name = str_field(payload, "name")?;
            let out = opt_str_field(payload, "worktree_output").unwrap_or("");
            let mut found: Vec<(u128, String)> = Vec::new();
            for line in out.lines() {
                let Some(checkout_str) = line.strip_prefix("worktree ") else {
                    continue;
                };
                let checkout = Path::new(checkout_str);
                let resolved = resolve_non_strict(checkout);
                let cand = checkout.join("packages/tofu-db").join(name);
                if resolved == root || !cand.join("debug").is_dir() {
                    continue;
                }
                if let Ok(meta) = fs::metadata(&cand) {
                    let mt = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    found.push((mt, cand.to_string_lossy().into_owned()));
                }
            }
            found.sort_by_key(|a| std::cmp::Reverse(a.0));
            let res: Vec<String> = found.into_iter().map(|(_, p)| p).collect();
            Ok(json!(res))
        }
        "serverctl_ne_write_cachedir_tag" => {
            let target = Path::new(str_field(payload, "target")?);
            fs::create_dir_all(target).map_err(|e| map_io_err(&e))?;
            #[cfg(unix)]
            let _ = fs::set_permissions(target, fs::Permissions::from_mode(0o700));
            let tag = target.join("CACHEDIR.TAG");
            if !tag.exists() {
                let body = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by Tofu for a Cargo target.\n# For information about cache directory tags see https://bford.info/cachedir/\n";
                atomic_write_bytes(&tag, body.as_bytes(), None, false)?;
            }
            Ok(Value::Null)
        }
        "serverctl_ne_find_cached_candidates" => {
            let root = Path::new(str_field(payload, "root")?);
            let cache_roots = str_vec_field(payload, "cache_roots");
            let name = str_field(payload, "name")?;
            let dest = resolve_non_strict(Path::new(str_field(payload, "dest")?));
            let mut seen_roots = BTreeSet::new();
            let mut ordered: Vec<PathBuf> = Vec::new();
            for cr in cache_roots {
                if !seen_roots.insert(cr.clone()) {
                    continue;
                }
                let base = Path::new(&cr);
                let mut entries: Vec<PathBuf> = Vec::new();
                if let Ok(rd) = fs::read_dir(base) {
                    for ent in rd.flatten() {
                        let fname = ent.file_name().to_string_lossy().into_owned();
                        if fname.starts_with("update-build-") {
                            let cand = ent.path().join("release").join(name);
                            if cand.is_file() {
                                entries.push(cand);
                            }
                        }
                    }
                }
                entries.sort();
                ordered.extend(entries);
            }
            ordered.push(root.join("target/update-build/release").join(name));
            ordered.push(root.join("target/release").join(name));
            ordered.push(
                root.join("packages/tofu-db/target/update-build/release")
                    .join(name),
            );
            ordered.push(root.join("packages/tofu-db/target/release").join(name));
            let mut out = Vec::new();
            for cand in ordered {
                if cand.exists() && resolve_non_strict(&cand) != dest {
                    out.push(cand.to_string_lossy().into_owned());
                }
            }
            Ok(json!(out))
        }
        "serverctl_ne_prepare_build_context" => {
            let mut build_env = str_map_field(payload, "build_environment");
            let has_build_root = bool_field(payload, "has_build_root", false);
            let declared_ld = payload
                .get("declared_ld_library_path")
                .and_then(Value::as_str);
            let cargo = opt_str_field(payload, "cargo");
            let source = opt_str_field(payload, "source").unwrap_or("");
            let ignored = str_vec_field(payload, "ignored");
            let toolchain_env = str_map_field(payload, "toolchain_environment");
            let is_linux = bool_field(payload, "is_linux", true);
            let mut messages: Vec<String> = Vec::new();
            if !has_build_root {
                let inherited = build_env.get("LD_LIBRARY_PATH").cloned();
                match declared_ld {
                    None => {
                        build_env.remove("LD_LIBRARY_PATH");
                    }
                    Some(v) => {
                        build_env.insert("LD_LIBRARY_PATH".to_owned(), v.to_owned());
                    }
                }
                if inherited.as_deref() != declared_ld {
                    messages.push(
                        "Using the project-declared native toolchain loader path instead of the serving runtime path. Set LD_LIBRARY_PATH in project .env to declare a custom linker environment.".to_owned(),
                    );
                }
            }
            let Some(cargo_bin) = cargo.filter(|s| !s.is_empty()) else {
                let ignored_text: String =
                    ignored.iter().map(|n| format!("Ignored {n}. ")).collect();
                return Err(OpsError::runtime_error(format!(
                    "No matching engine download was available and Cargo was not found on the service PATH or in CARGO_HOME/bin (default: HOME/.cargo/bin). Configure CARGO_HOME and, for a relocated rustup installation, RUSTUP_HOME in the project .env, or install a matching release. {ignored_text}The existing server remains running."
                )));
            };
            messages.push(format!("Building with {cargo_bin} ({source})."));
            if let Some(p) = toolchain_env.get("PATH") {
                build_env.insert("PATH".to_owned(), p.clone());
            }
            for k in ["CARGO_HOME", "RUSTUP_HOME"] {
                if let Some(v) = toolchain_env.get(k) {
                    build_env.insert(k.to_owned(), v.clone());
                } else {
                    build_env.remove(k);
                }
            }
            for key in ["CC", "CXX", "HOST_CC", "HOST_CXX"] {
                if let Some(val) = build_env.get(key).cloned() {
                    let p = Path::new(&val);
                    if p.is_absolute() && !is_executable_file(p) {
                        messages.push(format!(
                            "Ignoring unavailable compiler override {key}={val}"
                        ));
                        build_env.remove(key);
                    }
                }
            }
            let need_cc_probe = is_linux && build_env.get("CC").is_none_or(String::is_empty);
            Ok(json!({
                "build_environment": build_env,
                "messages": messages,
                "need_cc_probe": need_cc_probe,
            }))
        }
        "serverctl_ne_preflight_generation" => {
            let root = resolve_non_strict(Path::new(str_field(payload, "root")?));
            let dest = resolve_non_strict(Path::new(str_field(payload, "dest")?));
            let env_map = str_map_field(payload, "environment");
            let proj_env = str_map_field(payload, "project_environment");
            let check_managed = bool_field(payload, "check_managed", true);
            if check_managed && dest.strip_prefix(root.join(MANAGED_ENGINE_ROOT)).is_err() {
                return Err(OpsError::runtime_error(
                    "The explicitly configured external storage engine is incompatible. Select the managed engine in the application configuration before updating.",
                ));
            }
            if check_managed {
                if let Some(ext_pin) = env_map
                    .get("TOFUDB_EXPECTED_SHA256")
                    .filter(|s| !s.is_empty())
                {
                    if proj_env.get("TOFUDB_EXPECTED_SHA256") != Some(ext_pin) {
                        return Err(OpsError::runtime_error(
                            "An external storage engine pin overrides the application configuration. Update that override before preparing a different engine.",
                        ));
                    }
                }
            }
            let transport = env_map
                .get("TOFUDB_TRANSPORT")
                .map(String::as_str)
                .unwrap_or("auto");
            let lib_exists = dest
                .parent()
                .is_some_and(|p| p.join("libtofu_db.so").exists());
            let lib_is_file = dest
                .parent()
                .is_some_and(|p| p.join("libtofu_db.so").is_file());
            Ok(json!({
                "requires_library_exists": transport == "embedded" || (transport == "auto" && lib_exists),
                "requires_library_file": transport == "embedded" || (transport == "auto" && lib_is_file),
            }))
        }
        "serverctl_ne_decision_payload" => {
            let kind = str_field(payload, "kind")?;
            let expected = opt_str_field(payload, "expected").unwrap_or("");
            let e12 = &expected[..expected.len().min(12)];
            match kind {
                "current" => {
                    let certified = bool_field(payload, "certified", false);
                    let summary = opt_str_field(payload, "summary").unwrap_or("");
                    let problem = opt_str_field(payload, "problem").unwrap_or("");
                    let state = if certified {
                        format!("is the {summary}")
                    } else {
                        format!("is uncertified: {problem}")
                    };
                    Ok(json!({
                        "decision": "current",
                        "headSourceSha256": expected,
                        "certified": certified,
                        "message": format!("The deployed storage engine is HEAD's ({e12}) and {state}."),
                    }))
                }
                "deployed-certified" => {
                    let summary = opt_str_field(payload, "summary").unwrap_or("");
                    Ok(json!({
                        "decision": "deployed-certified",
                        "headSourceSha256": expected,
                        "headStorageContractSha256": opt_str_field(payload, "contract").unwrap_or(""),
                        "deployedBinarySha256": opt_str_field(payload, "binary_sha256").unwrap_or(""),
                        "certificationRecord": opt_str_field(payload, "record_dir").unwrap_or(""),
                        "message": format!("Deployed the {summary} for HEAD."),
                    }))
                }
                "deployed-uncertified" => {
                    let decision_id = opt_str_field(payload, "decision_id").unwrap_or("");
                    let operator = opt_str_field(payload, "operator").unwrap_or("");
                    Ok(json!({
                        "decision": "deployed-uncertified",
                        "headSourceSha256": expected,
                        "headStorageContractSha256": opt_str_field(payload, "contract").unwrap_or(""),
                        "deployedBinarySha256": opt_str_field(payload, "binary_sha256").unwrap_or(""),
                        "overrideDecisionId": decision_id,
                        "message": format!("Deployed HEAD's UNCERTIFIED storage engine {e12} by operator override {decision_id} ({operator})."),
                    }))
                }
                _ => Err(OpsError::value_error(format!(
                    "unknown decision kind: {kind}"
                ))),
            }
        }
        "serverctl_ne_source_and_contract_entries" => {
            let kind = str_field(payload, "kind")?;
            let root = Path::new(str_field(payload, "root")?);
            let root_resolved = resolve_non_strict(root);
            let hash_in_rust = bool_field(payload, "hash_in_rust", true);
            let layout = payload
                .get("layout")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let external = payload
                .get("external")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            match kind {
                "input_paths" => {
                    let mut paths = BTreeSet::new();
                    for item in &layout {
                        if let Some(loc) = item.get("location").and_then(Value::as_str) {
                            let loc_r = resolve_non_strict(Path::new(loc));
                            if let Ok(rel) = loc_r.strip_prefix(&root_resolved) {
                                let posix = rel
                                    .components()
                                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                                    .collect::<Vec<_>>()
                                    .join("/");
                                paths.insert(posix);
                            }
                        }
                    }
                    for pair in &external {
                        if let Some(k) = pair
                            .as_array()
                            .and_then(|a| a.first())
                            .and_then(Value::as_str)
                        {
                            paths.insert(k.to_owned());
                        }
                    }
                    for c in [
                        "contracts/storage_v2.json",
                        "contracts/native_storage_connection_v2.json",
                        "contracts/tofudb_ir_v1.json",
                    ] {
                        paths.insert(c.to_owned());
                    }
                    Ok(json!(paths.into_iter().collect::<Vec<_>>()))
                }
                "source" => {
                    let mut entries: Vec<Value> = Vec::new();
                    for item in &layout {
                        let loc =
                            Path::new(item.get("location").and_then(Value::as_str).unwrap_or(""));
                        let rel_str = item.get("relative").and_then(Value::as_str).unwrap_or(".");
                        let prefix = if rel_str == "." { "tofu-db" } else { rel_str };
                        if let Some(ps) = item.get("paths").and_then(Value::as_array) {
                            for pv in ps {
                                if let Some(p_str) = pv.as_str() {
                                    let p = Path::new(p_str);
                                    let sub = p.strip_prefix(loc).unwrap_or(p);
                                    let sub_posix = sub
                                        .components()
                                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                                        .collect::<Vec<_>>()
                                        .join("/");
                                    entries.push(json!([format!("{prefix}/{sub_posix}"), p_str]));
                                }
                            }
                        }
                    }
                    for pair in &external {
                        if let Some(a) = pair.as_array() {
                            if let (Some(k), Some(p)) = (
                                a.first().and_then(Value::as_str),
                                a.get(1).and_then(Value::as_str),
                            ) {
                                entries.push(json!([format!("@external/{k}"), p]));
                            }
                        }
                    }
                    if hash_in_rust {
                        let digest = fingerprint_entries(&json!({
                            "domain": "tofu-db-source-v2\0",
                            "entries": entries,
                        }))?;
                        Ok(json!({"digest": digest}))
                    } else {
                        Ok(json!({"entries": entries}))
                    }
                }
                "contract" => {
                    let mut map: BTreeMap<String, PathBuf> = BTreeMap::new();
                    for c in [
                        "contracts/storage_v2.json",
                        "contracts/native_storage_connection_v2.json",
                        "contracts/tofudb_ir_v1.json",
                    ] {
                        map.insert(c.to_owned(), root.join(c));
                    }
                    for pair in &external {
                        if let Some(a) = pair.as_array() {
                            if let (Some(k), Some(p)) = (
                                a.first().and_then(Value::as_str),
                                a.get(1).and_then(Value::as_str),
                            ) {
                                if k.starts_with("contracts/") {
                                    map.insert(k.to_owned(), PathBuf::from(p));
                                }
                            }
                        }
                    }
                    for (k, p) in generated_engine_sources(root) {
                        map.insert(k, PathBuf::from(p));
                    }
                    let mut entries: Vec<Value> = Vec::new();
                    for (k, p) in map {
                        if !p.is_file() {
                            return Err(OpsError::runtime_error(format!(
                                "The storage contract {k} is missing from {}.",
                                root.display()
                            )));
                        }
                        entries.push(json!([k, p.to_string_lossy().into_owned()]));
                    }
                    if hash_in_rust {
                        let digest = fingerprint_entries(&json!({
                            "domain": "tofu-storage-contract-v1\0",
                            "entries": entries,
                        }))?;
                        Ok(json!({"digest": digest}))
                    } else {
                        Ok(json!({"entries": entries}))
                    }
                }
                _ => Err(OpsError::value_error(format!(
                    "unknown entries kind: {kind}"
                ))),
            }
        }
        "serverctl_ne_manifest_error" => {
            let manifest = str_field(payload, "manifest")?;
            let kind = str_field(payload, "kind")?;
            let reason = match kind {
                "timeout" => {
                    let t = f64_field(payload, "timeout", 0.0);
                    let t_str = if t.fract() == 0.0 {
                        format!("{}", t as i64)
                    } else {
                        format!("{t}")
                    };
                    format!(": isolated parser timed out after {t_str}s.")
                }
                "returncode" => {
                    let rc = i64_field(payload, "returncode", 1);
                    format!(": isolated parser exited with code {rc}.")
                }
                _ => {
                    let et = opt_str_field(payload, "exc_type").unwrap_or("Exception");
                    format!(" ({et}).")
                }
            };
            Ok(Value::String(format!(
                "Cannot read the storage engine source manifest {manifest}{reason}"
            )))
        }
        "serverctl_ne_seed_reflink" => {
            let source = Path::new(str_field(payload, "source")?);
            let target = Path::new(str_field(payload, "target")?);
            let name = str_field(payload, "name")?;
            let staged = target.with_file_name(format!(".{name}.seed-{}", std::process::id()));
            let _ = fs::remove_dir_all(&staged);
            let ok = (|| -> bool {
                if fs::create_dir_all(&staged).is_err() {
                    return false;
                }
                #[cfg(unix)]
                let _ = fs::set_permissions(&staged, fs::Permissions::from_mode(0o700));
                let mut entries: Vec<String> = Vec::new();
                if let Ok(rd) = fs::read_dir(source) {
                    for e in rd.flatten() {
                        let fname = e.file_name().to_string_lossy().into_owned();
                        if fname != "stable" && fname != ".build.lock" {
                            entries.push(e.path().to_string_lossy().into_owned());
                        }
                    }
                }
                if !entries.is_empty() {
                    let mut cmd = Command::new("cp");
                    cmd.args(["-a", "--reflink=always"]);
                    cmd.args(&entries);
                    cmd.arg(&staged);
                    if !cmd.output().ok().is_some_and(|o| o.status.success()) {
                        return false;
                    }
                }
                fs::rename(&staged, target).is_ok()
            })();
            if !ok {
                let _ = fs::remove_dir_all(&staged);
            }
            Ok(Value::Bool(ok))
        }
        "serverctl_ne_parse_manifest_output" => {
            let output = opt_str_field(payload, "output").unwrap_or("");
            let mut parsed: Vec<Value> = Vec::new();
            let parts: Vec<&str> = output.split('\n').collect();
            let slice = if parts.len() > 1 {
                &parts[..parts.len() - 1]
            } else {
                &[]
            };
            for line in slice {
                let row: Value =
                    serde_json::from_str(line).map_err(|e| OpsError::value_error(e.to_string()))?;
                let Some(arr) = row.as_array() else {
                    return Err(OpsError::value_error("manifest line not array"));
                };
                if arr.len() != 3 {
                    return Err(OpsError::value_error("manifest line len != 3"));
                }
                let path_s = arr[0]
                    .as_str()
                    .ok_or_else(|| OpsError::value_error("bad path"))?;
                let latin1 = arr[1]
                    .as_str()
                    .ok_or_else(|| OpsError::value_error("bad bytes"))?;
                let raw_bytes: Vec<u8> = latin1.chars().map(|c| c as u8).collect();
                let digest = sha256_bytes(&raw_bytes);
                parsed.push(json!([path_s, digest, arr[2]]));
            }
            Ok(Value::Array(parsed))
        }
        "serverctl_ne_content_digest" => {
            const TOML_QUERY: &str = concat!(
                "import json,os,sys,tomllib\n",
                "def summarize(p):\n",
                " d=open(p,\"rb\").read();m=tomllib.loads(d.decode());f=[]\n",
                " def v(s):\n",
                "  if isinstance(s,dict):\n",
                "   for _,e in sorted(s.items()):\n",
                "    if isinstance(e,dict) and isinstance(e.get(\"path\"),str):f.append(e[\"path\"])\n",
                " for k in (\"dependencies\",\"build-dependencies\",\"dev-dependencies\"):v(m.get(k))\n",
                " for _,t in sorted(m.get(\"target\",{}).items()):\n",
                "  if isinstance(t,dict):\n",
                "   for k in (\"dependencies\",\"build-dependencies\",\"dev-dependencies\"):v(t.get(k))\n",
                " pk=m.get(\"package\",{});ce={}\n",
                " for n,e in (m.get(\"env\") or {}).items():\n",
                "  if isinstance(e,str):ce[n]=e\n",
                "  elif isinstance(e,dict) and isinstance(e.get(\"value\"),str):ce[n]=e[\"value\"]\n",
                " return d,{\"package\":pk.get(\"name\",\"\"),\"env\":ce,\"has_workspace\":\"workspace\" in m,",
                "\"package_workspace\":isinstance(pk.get(\"workspace\"),str),\"package_publish\":pk.get(\"publish\",True),",
                "\"include\":pk.get(\"include\"),\"exclude\":pk.get(\"exclude\"),",
                "\"external_inputs\":pk.get(\"metadata\",{}).get(\"tofu\",{}).get(\"external-inputs\",[]),\"dependencies\":f}\n",
                "cs=set()\n",
                "def go(c,p):\n",
                " d,s=summarize(p);print(json.dumps([os.path.realpath(p),d.decode(\"latin-1\"),s]),flush=True);ct=os.path.dirname(c)\n",
                " for sg in s[\"dependencies\"]:\n",
                "  dp=os.path.realpath(os.path.join(c,sg));mf=os.path.join(dp,\"Cargo.toml\")\n",
                "  if dp not in cs and os.path.isfile(mf) and os.path.commonpath([dp,ct])==ct:cs.add(dp);go(dp,mf)\n",
                "c=os.path.realpath(os.path.dirname(sys.argv[1]));cs.add(c);go(c,sys.argv[1])\n"
            );
            let p = Path::new(str_field(payload, "path")?);
            let digest = fs::metadata(p)
                .ok()
                .filter(|m| m.file_type().is_file())
                .and_then(|_| sha256_file(p).ok());
            Ok(json!({
                "digest": digest,
                "query_program": TOML_QUERY,
            }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown native_engine op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_matches_build_rs_rules() {
        assert_eq!(normalized_posix("."), ".");
        assert_eq!(normalized_posix("./../dep"), "dep");
        assert_eq!(normalized_posix("a/b/../c"), "a/c");
    }

    #[test]
    fn parses_last_engine_decision() {
        let log = "line1\nTOFU_ENGINE_DECISION {\"decision\":\"kept\"}\nTOFU_ENGINE_DECISION {bad}\nTOFU_ENGINE_DECISION {\"decision\":\"refused\",\"x\":1}\n";
        let d = parse_engine_decision(log).expect("decision");
        assert_eq!(d.get("decision").and_then(Value::as_str), Some("refused"));
    }

    #[test]
    fn override_validation_rejects_bad_id() {
        let err = parse_override(&json!({
            "raw": {"decisionId": "short", "operator": "op", "reason": "why"}
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
