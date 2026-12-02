//! Pure-Rust operations for `resident_service`, `native_storage_service`, `native_storage_host`,
//! `engine_certification`, `engine_precertify`, `store_features`, `execution_service`,
//! `execution_host`, `execution_plan`, `application_restart`, and `readiness_liveness`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{OpsError, OpsResult};
use crate::serverctl::common::{
    atomic_write_bytes, bool_field, f64_field, i64_field, is_executable_file, map_io_err,
    opt_str_field, sha256_bytes, sha256_file, str_field, str_map_field, str_vec_field,
    to_sorted_json_string, unix_now_ns, utc_now_iso_secs,
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

pub const OP_NAMES: &[&str] = &[
    // resident_service
    "serverctl_rs_read_record",
    "serverctl_rs_host_cmdline_matches",
    "serverctl_rs_needs_replacement",
    "serverctl_rs_stop_refusal",
    "serverctl_rs_ensure_refusal",
    "serverctl_rs_verify_exit_evidence",
    "serverctl_rs_stop_evaluate",
    "serverctl_rs_ensure_spec",
    // native_storage_service
    "serverctl_nss_serves_web_owner_env",
    "serverctl_nss_sha256_file",
    "serverctl_nss_shared_environment",
    "serverctl_nss_retain_known_good",
    "serverctl_nss_validate_restore",
    "serverctl_nss_lease_parent_matches",
    // native_storage_host
    "serverctl_nsh_plan_identity",
    "serverctl_nsh_published_state",
    // engine_certification
    "serverctl_ec_is_sha256",
    "serverctl_ec_record_directory",
    "serverctl_ec_sha256_file",
    "serverctl_ec_read_record_precheck",
    "serverctl_ec_record_directories",
    "serverctl_ec_find_binary_candidates",
    "serverctl_ec_summary",
    // engine_precertify
    "serverctl_ep_log",
    "serverctl_ep_write_json",
    "serverctl_ep_now",
    "serverctl_ep_read_identity_cache",
    "serverctl_ep_input_tree_key",
    // store_features
    "serverctl_sf_present",
    "serverctl_sf_engine_features_validate",
    "serverctl_sf_check_readable",
    "serverctl_sf_check_engine",
    // execution_service
    "serverctl_es_enabled",
    "serverctl_es_preparation_python",
    "serverctl_es_readiness_error",
    "serverctl_es_recover_plan_check",
    "serverctl_es_recover_record",
    // execution_host
    "serverctl_eh_end_verdict",
    // execution_plan
    "serverctl_eplan_source_only_change",
    "serverctl_eplan_require_plan_match",
    "serverctl_eplan_config_sha256",
    // application_restart
    "serverctl_ar_build_command",
    "serverctl_ar_parse_receipt",
    "serverctl_ar_env_diff",
    // readiness_liveness
    "serverctl_rl_evaluate",
];

const EC_RECORD_FORMAT: &str = "tofu.engine-certification.v1";
const EC_RECORD_FILE: &str = "certification.json";
const EC_BINARY_NAME: &str = "tofu-db";
const EC_LIBRARY_NAME: &str = "libtofu_db.so";
const EC_REQUIRED_CHECKS: &[&str] = &[
    "build",
    "certify",
    "certify-no-online-background",
    "cargo-lib",
    "cargo-fastpath",
    "ff-native",
    "load",
    "rollback",
];

const SF_BLOCK_STORE_ROOTS: &[&str] = &[
    "tofudb-authority",
    "projections/tofudb-search",
    "backups/tofudb/closed",
];

const NSH_TRANSPORT_KEYS: &[&str] = &[
    "TOFU_STORAGE_CONNECTION_FILE",
    "TOFU_STORAGE_PARENT_PID",
    "TOFU_STORAGE_TOKEN",
    "TOFU_STORAGE_SERVICE_ID",
    "TOFU_STORAGE_SERVICE_STATE",
    "TOFU_STORAGE_RETAINED_ENGINE_SHA256",
];
const NSH_AUTHORITY_KEYS: &[&str] = &[
    "TOFU_PROJECT_PATH",
    "TOFU_DATA_DIR",
    "TOFU_DATA_LAYOUT",
    "TOFU_DEPLOYMENT_MODE",
    "TOFU_PROCESS_ROLE",
    "TOFU_PERSONAL_STORAGE_BACKEND",
    "TOFU_POSTGRES_DSN_FILE",
    "TOFU_REDIS_URL_FILE",
    "XDG_DATA_HOME",
    "LOCALAPPDATA",
];
const NSH_PLACEMENT_KEYS: &[&str] = &["TOFU_LOCAL_DIR", "XDG_STATE_HOME"];
const NSH_LIFECYCLE_FILES: &[&str] = &[
    "runtime_guards.py",
    "runtime_path_policy.py",
    "bootstrap_pkg/process_roles.py",
    "bootstrap_pkg/resource_policy_generated.py",
    "serverctl_pkg/native_storage_host.py",
    "serverctl_pkg/native_storage_service.py",
    "serverctl_pkg/resident_service.py",
    "lib/storage/runtime.py",
    "lib/storage/supervisor.py",
    "lib/storage/connection_file.py",
    "lib/storage/admitted_engine.py",
    "lib/storage/native_launch.py",
    "lib/storage/preflight.py",
    "contracts/native_storage_connection_v2.json",
    "lib/storage/native_fastpath_auto.py",
    "serverctl_pkg/local_placement.py",
    "lib/storage/projection_paths.py",
    "lib/storage/startup_budget.py",
    "lib/storage/generated_v2_semantics.py",
];

const EPLAN_FORMAT: &str = "tofu.execution-plan/v1";
const EPLAN_SOURCE_FIELDS: &[&str] = &["sourceSha256", "sourceFiles"];
const EPLAN_FIELDS: &[&str] = &[
    "sourceSha256",
    "sourceFiles",
    "format",
    "python",
    "environmentFingerprint",
    "configurationSha256",
];

const AR_RESULT_PREFIX: &str = "TOFU_RESTART_RESULT ";
const AR_MANAGED_ENV: &[&str] = &["TOFUDB_EXPECTED_SHA256", "TOFUDB_BIN"];

fn sha256_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new("^[0-9a-f]{64}$").expect("sha256_re"))
}

fn is_sha256_str(s: &str) -> bool {
    sha256_re().is_match(s)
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

fn read_resident_record(path: &Path, record_format: &str) -> Value {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return json!({});
    };
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > 65536 {
        return json!({});
    }
    #[cfg(unix)]
    if (meta.mode() & 0o077) != 0 {
        return json!({});
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return json!({});
    };
    let Ok(rec) = serde_json::from_str::<Value>(&raw) else {
        return json!({});
    };
    if rec.get("format").and_then(Value::as_str) == Some(record_format) {
        rec
    } else {
        json!({})
    }
}

fn host_cmdline_matches(pid: i64, host_module: &str, service_id: &str) -> bool {
    if pid <= 0 {
        return false;
    }
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let args: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let Some(idx) = args.iter().position(|&a| a == b"--service-id") else {
        return false;
    };
    let Some(&sid_bytes) = args.get(idx + 1) else {
        return false;
    };
    let Ok(sid) = std::str::from_utf8(sid_bytes) else {
        return false;
    };
    args.contains(&host_module.as_bytes()) && sid == service_id
}

fn source_only_change(expected: &Value, actual: &Value) -> bool {
    let (Some(exp), Some(act)) = (expected.as_object(), actual.as_object()) else {
        return false;
    };
    let expected_keys: BTreeSet<&str> = exp.keys().map(String::as_str).collect();
    let actual_keys: BTreeSet<&str> = act.keys().map(String::as_str).collect();
    let plan_set: BTreeSet<&str> = EPLAN_FIELDS.iter().copied().collect();
    if expected_keys != plan_set
        || actual_keys != plan_set
        || exp.get("format").and_then(Value::as_str) != Some(EPLAN_FORMAT)
    {
        return false;
    }
    let source_set: BTreeSet<&str> = EPLAN_SOURCE_FIELDS.iter().copied().collect();
    let mut changed: BTreeSet<&str> = BTreeSet::new();
    for k in EPLAN_FIELDS {
        if exp.get(*k) != act.get(*k) {
            changed.insert(*k);
        }
    }
    !changed.is_empty() && changed.is_subset(&source_set)
}

fn ec_cert_invalid(msg: impl Into<String>) -> OpsError {
    OpsError::new("CertificationRecordInvalid", msg)
}

fn ec_read_record_precheck(directory: &Path) -> OpsResult<Value> {
    let rec_path = directory.join(EC_RECORD_FILE);
    let raw = match fs::read_to_string(&rec_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ec_cert_invalid(format!("it has no {EC_RECORD_FILE}")));
        }
        Err(e) => {
            return Err(ec_cert_invalid(format!(
                "its {EC_RECORD_FILE} is unreadable: {e}"
            )));
        }
    };
    let doc: Value = serde_json::from_str(&raw)
        .map_err(|e| ec_cert_invalid(format!("its {EC_RECORD_FILE} is unreadable: {e}")))?;
    let Some(obj) = doc.as_object() else {
        return Err(ec_cert_invalid(format!(
            "it is not a {EC_RECORD_FORMAT} record"
        )));
    };
    if obj.get("format").and_then(Value::as_str) != Some(EC_RECORD_FORMAT) {
        return Err(ec_cert_invalid(format!(
            "it is not a {EC_RECORD_FORMAT} record"
        )));
    }
    let source = obj
        .get("source_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let contract = obj
        .get("storage_contract_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let parent_name = directory
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let dir_name = directory.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !is_sha256_str(source)
        || !is_sha256_str(contract)
        || parent_name != source
        || dir_name != contract
    {
        return Err(ec_cert_invalid(
            "its source and storage contract identities do not name its directory",
        ));
    }
    if obj.get("verdict").and_then(Value::as_str) != Some("pass") {
        let verdict_repr = match obj.get("verdict") {
            None | Some(Value::Null) => "None".to_owned(),
            Some(Value::String(s)) => format!("'{s}'"),
            Some(other) => other.to_string(),
        };
        return Err(ec_cert_invalid(format!("its verdict is {verdict_repr}")));
    }
    let mut verdicts: BTreeMap<String, String> = BTreeMap::new();
    if let Some(checks) = obj.get("checks").and_then(Value::as_array) {
        for c in checks {
            if let Some(cm) = c.as_object() {
                if let Some(id) = cm.get("id").and_then(Value::as_str) {
                    let v = cm
                        .get("verdict")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    verdicts.insert(id.to_owned(), v);
                }
            }
        }
    }
    let failed: Vec<&str> = EC_REQUIRED_CHECKS
        .iter()
        .copied()
        .filter(|chk| verdicts.get(*chk).map(String::as_str) != Some("pass"))
        .collect();
    if !failed.is_empty() {
        return Err(ec_cert_invalid(format!(
            "required checks did not pass: {}",
            failed.join(", ")
        )));
    }
    let binary = directory.join(EC_BINARY_NAME);
    let bin_sha = sha256_file(&binary)
        .map_err(|e| ec_cert_invalid(format!("its engine could not be read: {e}")))?;
    if Some(bin_sha.as_str()) != obj.get("binary_sha256").and_then(Value::as_str) {
        return Err(ec_cert_invalid(
            "its engine binary does not match the recorded SHA-256",
        ));
    }
    let library = directory.join(EC_LIBRARY_NAME);
    let library_sha256 = obj.get("library_sha256").and_then(Value::as_str);
    if let Some(expected_lib) = library_sha256 {
        if !library.is_file() {
            return Err(ec_cert_invalid(
                "its embedded library does not match the recorded SHA-256",
            ));
        }
        let actual_lib = sha256_file(&library)
            .map_err(|e| ec_cert_invalid(format!("its engine could not be read: {e}")))?;
        if actual_lib != expected_lib {
            return Err(ec_cert_invalid(
                "its embedded library does not match the recorded SHA-256",
            ));
        }
    } else if library.exists() {
        return Err(ec_cert_invalid(
            "it holds an embedded library the record does not declare",
        ));
    }
    let operator = match obj.get("operator") {
        Some(Value::Object(m)) => m
            .get("user")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    Ok(json!({
        "directory": directory.to_string_lossy().into_owned(),
        "source_sha256": source,
        "binary": binary.to_string_lossy().into_owned(),
        "binary_sha256": bin_sha,
        "library_sha256": library_sha256,
        "storage_contract_sha256": contract,
        "commit": obj.get("commit").and_then(Value::as_str).unwrap_or(""),
        "certified_utc": obj.get("certified_utc").and_then(Value::as_str).unwrap_or(""),
        "operator": operator,
    }))
}

fn ec_record_directories(root: &Path, storage_contract: &str) -> Vec<PathBuf> {
    let cert_root = root.join("packages/tofu-db/target/engine-certifications");
    let Ok(sources) = fs::read_dir(&cert_root) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for s_entry in sources.flatten() {
        let s_name = s_entry.file_name().to_string_lossy().into_owned();
        if !is_sha256_str(&s_name) || !s_entry.path().is_dir() {
            continue;
        }
        if storage_contract == "*" {
            if let Ok(contracts) = fs::read_dir(s_entry.path()) {
                for c_entry in contracts.flatten() {
                    let c_name = c_entry.file_name().to_string_lossy().into_owned();
                    if is_sha256_str(&c_name) && c_entry.path().is_dir() {
                        dirs.push(c_entry.path());
                    }
                }
            }
        } else if is_sha256_str(storage_contract) {
            let p = s_entry.path().join(storage_contract);
            if p.is_dir() {
                dirs.push(p);
            }
        }
    }
    dirs.sort();
    dirs
}

fn nsh_plan_identity(payload: &Value) -> OpsResult<Value> {
    let backend = str_field(payload, "backend")?;
    let env_in = str_map_field(payload, "environment");
    let root = Path::new(str_field(payload, "root")?);
    let extra_sources = str_vec_field(payload, "extra_sources");
    let sql_binary = opt_str_field(payload, "sql_binary").filter(|s| !s.is_empty());
    let overrides = payload.get("file_bytes_b64").and_then(Value::as_object);

    let read_file_bytes = |p: &Path| -> OpsResult<Vec<u8>> {
        let key = p.to_string_lossy().into_owned();
        if let Some(b64) = overrides.and_then(|m| m.get(&key)).and_then(Value::as_str) {
            return base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| OpsError::value_error(format!("bad base64 for {key}: {e}")));
        }
        fs::read(p).map_err(|e| map_io_err(&e))
    };

    let mut filtered = Map::new();
    for (k, v) in &env_in {
        if NSH_TRANSPORT_KEYS.contains(&k.as_str()) {
            continue;
        }
        if NSH_AUTHORITY_KEYS.contains(&k.as_str())
            || NSH_PLACEMENT_KEYS.contains(&k.as_str())
            || k.starts_with("TOFU_STORAGE_")
            || k.starts_with("TOFUDB_")
            || k.starts_with("TOFU_DB_")
        {
            filtered.insert(k.clone(), Value::String(v.clone()));
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(format_python_json(&Value::Object(filtered.clone())).as_bytes());

    if backend != "tofudb" {
        let mut sorted_sources: BTreeSet<PathBuf> =
            extra_sources.into_iter().map(PathBuf::from).collect();
        sorted_sources.insert(root.join("runtime_guards.py"));
        sorted_sources.insert(root.join("runtime_path_policy.py"));
        for src in sorted_sources {
            let rel = src
                .strip_prefix(root)
                .unwrap_or(&src)
                .to_string_lossy()
                .into_owned();
            hasher.update(rel.as_bytes());
            hasher.update(read_file_bytes(&src)?);
        }
        if let Some(bin_str) = sql_binary {
            let bp = Path::new(bin_str);
            if bp.is_file() {
                hasher.update(b"tofu-sql-authority");
                let digest_hex = sha256_file(bp).map_err(|e| map_io_err(&e))?;
                let digest_bytes = hex::decode(&digest_hex).unwrap_or_default();
                hasher.update(&digest_bytes);
            }
        }
        for key in [
            "TOFU_POSTGRES_DSN_FILE",
            "TOFU_REDIS_URL_FILE",
            "TOFU_STORAGE_TEST_POSTGRES_DSN_FILE",
        ] {
            if let Some(p) = filtered
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                hasher.update(read_file_bytes(Path::new(p))?);
            }
        }
    }

    for rel in NSH_LIFECYCLE_FILES {
        hasher.update(rel.as_bytes());
        hasher.update(read_file_bytes(&root.join(rel))?);
    }

    Ok(Value::String(hex::encode(hasher.finalize())))
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        // ── resident_service ─────────────────────────────────────────────
        "serverctl_rs_read_record" => {
            let path = Path::new(str_field(payload, "path")?);
            let fmt = str_field(payload, "record_format")?;
            Ok(read_resident_record(path, fmt))
        }
        "serverctl_rs_host_cmdline_matches" => Ok(Value::Bool(host_cmdline_matches(
            i64_field(payload, "pid", 0),
            str_field(payload, "host_module")?,
            opt_str_field(payload, "service_id").unwrap_or(""),
        ))),
        "serverctl_rs_needs_replacement" => {
            let record = payload.get("record").unwrap_or(&Value::Null);
            let plan = payload.get("plan");
            let reset_failed = bool_field(payload, "reset_failed", false);
            let rec_empty = record.as_object().is_none_or(Map::is_empty);
            if rec_empty {
                return Ok(Value::Bool(false));
            }
            let plan_empty =
                plan.is_none_or(|p| p.is_null() || p.as_object().is_some_and(Map::is_empty));
            let plan_diff = plan != record.get("plan");
            let failed_reset =
                reset_failed && record.get("state").and_then(Value::as_str) == Some("failed");
            Ok(Value::Bool(plan_empty || plan_diff || failed_reset))
        }
        "serverctl_rs_stop_refusal" => {
            let svc = str_field(payload, "service_name")?;
            let hostname = str_field(payload, "hostname")?;
            let my_pid = i64_field(payload, "my_pid", 0);
            let record = payload.get("record").unwrap_or(&Value::Null);
            let host_matched = bool_field(payload, "host_matched", false);
            let manager_alive = bool_field(payload, "manager_alive", false);
            if let Some(h) = record.get("host").and_then(Value::as_str) {
                if h != hostname {
                    return Ok(Value::String(format!(
                        "{svc} service belongs to another host"
                    )));
                }
            }
            if host_matched
                && record.get("managerPid").and_then(Value::as_i64) != Some(my_pid)
                && manager_alive
            {
                return Ok(Value::String(format!(
                    "{svc} service belongs to another live manager"
                )));
            }
            Ok(Value::String(String::new()))
        }
        "serverctl_rs_ensure_refusal" => {
            let svc = str_field(payload, "service_name")?;
            let hostname = str_field(payload, "hostname")?;
            let my_pid = i64_field(payload, "my_pid", 0);
            let record = payload.get("record").unwrap_or(&Value::Null);
            let plan = payload.get("plan").unwrap_or(&Value::Null);
            let host_matched = bool_field(payload, "host_matched", false);
            let manager_alive = bool_field(payload, "manager_alive", false);
            let control_matched = bool_field(payload, "control_matched", true);
            if let Some(h) = record.get("host").and_then(Value::as_str) {
                if h != hostname {
                    return Ok(Value::String(format!(
                        "{svc} service belongs to another host"
                    )));
                }
            }
            if host_matched {
                if record.get("managerPid").and_then(Value::as_i64) != Some(my_pid)
                    || !manager_alive
                    || record.get("plan") != Some(plan)
                    || record.get("state").and_then(Value::as_str) == Some("failed")
                {
                    return Ok(Value::String(format!(
                        "{svc} replacement requires a drained worker"
                    )));
                }
                if record.get("managerControl").is_some_and(|v| !v.is_null()) && !control_matched {
                    return Ok(Value::String(format!(
                        "{svc} manager control was lost; drain the host"
                    )));
                }
                return Ok(Value::String(String::new()));
            }
            if record.get("state").and_then(Value::as_str) == Some("failed") {
                return Ok(Value::String(format!(
                    "{svc} service failed; explicit restart required"
                )));
            }
            Ok(Value::String(String::new()))
        }
        "serverctl_rs_verify_exit_evidence" => {
            let rec = payload.get("record").unwrap_or(&Value::Null);
            let owner = rec.get("processOwner").and_then(Value::as_object);
            let dir = rec
                .get("exitEvidence")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let rec_pid = rec.get("pid").and_then(Value::as_i64);
            let rec_start = rec.get("processStartTime").map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            });
            let valid = match (owner, dir, rec_pid, rec_start) {
                (Some(o), Some(_), Some(rp), Some(rs)) => {
                    o.get("pid").and_then(Value::as_i64) == Some(rp)
                        && o.get("started").and_then(Value::as_str) == Some(rs.as_str())
                }
                _ => false,
            };
            Ok(Value::Bool(valid))
        }
        "serverctl_rs_stop_evaluate" => {
            let svc = str_field(payload, "service_name")?;
            let record = payload.get("record").unwrap_or(&Value::Null);
            let stopped = payload.get("stopped").unwrap_or(&Value::Null);
            let retire = bool_field(payload, "retire_failed_close", false);
            let same_id = stopped.get("serviceId") == record.get("serviceId");
            if same_id && stopped.get("state").and_then(Value::as_str) == Some("stopped") {
                return Ok(json!({"retired": ""}));
            }
            let raw_err = stopped
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("clean close was not confirmed");
            let detail: String = raw_err.chars().take(300).collect();
            if !retire || !same_id {
                return Err(OpsError::runtime_error(format!(
                    "{svc} shutdown failed: {detail}"
                )));
            }
            Ok(json!({"retired": detail}))
        }
        "serverctl_rs_ensure_spec" => {
            let phase = str_field(payload, "phase")?;
            if phase == "argv" {
                let mut argv = vec![str_field(payload, "launch_python")?.to_owned()];
                argv.extend(str_vec_field(payload, "launch_command"));
                argv.extend([
                    "--service-id".to_owned(),
                    str_field(payload, "service_id")?.to_owned(),
                    "--manager-pid".to_owned(),
                    i64_field(payload, "manager_pid", 0).to_string(),
                    "--manager-start".to_owned(),
                    i64_field(payload, "manager_start", 0).to_string(),
                    "--manager-fd".to_owned(),
                    i64_field(payload, "manager_fd", 0).to_string(),
                    "--lease-fd".to_owned(),
                    i64_field(payload, "lease_fd", 0).to_string(),
                    "--state-file".to_owned(),
                    str_field(payload, "state_file")?.to_owned(),
                ]);
                argv.extend(str_vec_field(payload, "extra_args"));
                return Ok(json!(argv));
            }
            let mut rec = Map::new();
            rec.insert(
                "format".into(),
                Value::String(str_field(payload, "record_format")?.to_owned()),
            );
            rec.insert(
                "host".into(),
                Value::String(str_field(payload, "hostname")?.to_owned()),
            );
            rec.insert(
                "projectPath".into(),
                Value::String(str_field(payload, "project")?.to_owned()),
            );
            if let Some(id_map) = payload.get("identity_fields").and_then(Value::as_object) {
                for (k, v) in id_map {
                    rec.insert(k.clone(), v.clone());
                }
            }
            rec.insert(
                "serviceId".into(),
                Value::String(str_field(payload, "service_id")?.to_owned()),
            );
            rec.insert("pid".into(), json!(i64_field(payload, "pid", 0)));
            rec.insert(
                "processStartTime".into(),
                payload.get("process_start").cloned().unwrap_or(Value::Null),
            );
            rec.insert(
                "managerPid".into(),
                json!(i64_field(payload, "manager_pid", 0)),
            );
            rec.insert(
                "managerStartTime".into(),
                json!(i64_field(payload, "manager_start", 0)),
            );
            rec.insert(
                "managerControl".into(),
                json!({
                    "fd": i64_field(payload, "control_fd", 0),
                    "device": i64_field(payload, "control_device", 0),
                    "inode": i64_field(payload, "control_inode", 0),
                }),
            );
            rec.insert(
                "plan".into(),
                payload.get("plan").cloned().unwrap_or(Value::Null),
            );
            rec.insert("state".into(), Value::String("starting".to_owned()));
            Ok(Value::Object(rec))
        }

        // ── native_storage_service ───────────────────────────────────────
        "serverctl_nss_serves_web_owner_env" => {
            let web_pid = i64_field(payload, "web_pid", 0);
            let conn = str_field(payload, "connection_file")?;
            let proj = str_field(payload, "project_path")?;
            if web_pid <= 0 {
                return Ok(Value::Bool(false));
            }
            let Ok(raw) = fs::read(format!("/proc/{web_pid}/environ")) else {
                return Ok(Value::Bool(false));
            };
            let mut env_conn = None;
            let mut env_proj = None;
            for part in raw.split(|&b| b == 0) {
                if let Some(pos) = part.iter().position(|&b| b == b'=') {
                    let k = &part[..pos];
                    let v = &part[pos + 1..];
                    if k == b"TOFU_STORAGE_CONNECTION_FILE" {
                        env_conn = Some(v);
                    } else if k == b"TOFU_PROJECT_PATH" {
                        env_proj = Some(v);
                    }
                }
            }
            Ok(Value::Bool(
                env_conn == Some(conn.as_bytes()) && env_proj == Some(proj.as_bytes()),
            ))
        }
        "serverctl_nss_sha256_file" => {
            let p = Path::new(str_field(payload, "path")?);
            Ok(Value::String(sha256_file(p).map_err(|e| map_io_err(&e))?))
        }
        "serverctl_nss_shared_environment" => {
            let mut env = str_map_field(payload, "environment");
            let cur = env
                .get("TOFUDB_TRANSPORT")
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "auto".to_owned());
            if cur.is_empty() || cur == "auto" {
                env.insert("TOFUDB_TRANSPORT".into(), "daemon".into());
            }
            Ok(json!(env))
        }
        "serverctl_nss_retain_known_good" => {
            let root = Path::new(str_field(payload, "root")?);
            let binary = Path::new(str_field(payload, "binary")?);
            let digest = str_field(payload, "digest")?;
            let contract = str_field(payload, "contract")?;
            let bin_name = binary
                .file_name()
                .ok_or_else(|| OpsError::value_error("binary has no filename"))?;
            let target = root.join(digest);
            let copy = target.join(bin_name);
            if !copy.is_file() {
                fs::create_dir_all(root).map_err(|e| map_io_err(&e))?;
                let staging =
                    root.join(format!(".staging-{}-{}", std::process::id(), unix_now_ns()));
                fs::create_dir_all(&staging).map_err(|e| map_io_err(&e))?;
                let res = (|| -> OpsResult<()> {
                    let staged_bin = staging.join(bin_name);
                    fs::copy(binary, &staged_bin).map_err(|e| map_io_err(&e))?;
                    #[cfg(unix)]
                    if let Ok(meta) = fs::metadata(binary) {
                        let _ = fs::set_permissions(
                            &staged_bin,
                            fs::Permissions::from_mode(meta.mode() & 0o7777),
                        );
                    }
                    if let Some(parent) = binary.parent() {
                        let lib = parent.join("libtofu_db.so");
                        if lib.is_file() {
                            let staged_lib = staging.join("libtofu_db.so");
                            fs::copy(&lib, &staged_lib).map_err(|e| map_io_err(&e))?;
                        }
                    }
                    if sha256_file(&staged_bin).map_err(|e| map_io_err(&e))? != digest {
                        return Err(OpsError::runtime_error(format!(
                            "{} changed while it was copied; not retained",
                            binary.display()
                        )));
                    }
                    let _ = fs::remove_dir_all(&target);
                    fs::rename(&staging, &target).map_err(|e| map_io_err(&e))?;
                    Ok(())
                })();
                if let Err(err) = res {
                    let _ = fs::remove_dir_all(&staging);
                    return Err(err);
                }
            }
            if let Ok(entries) = fs::read_dir(root) {
                for entry in entries.flatten() {
                    if entry.path() != target {
                        let _ = fs::remove_dir_all(entry.path());
                    }
                }
            }
            Ok(json!({
                "binarySha256": digest,
                "binary": binary.to_string_lossy().into_owned(),
                "copy": copy.to_string_lossy().into_owned(),
                "storageContractSha256": contract,
            }))
        }
        "serverctl_nss_validate_restore" => {
            let current = payload.get("current_plan").unwrap_or(&Value::Null);
            let known_good = payload.get("known_good").unwrap_or(&Value::Null);
            let digest = opt_str_field(known_good, "binarySha256").unwrap_or("");
            let current_sha = opt_str_field(current, "binarySha256").unwrap_or("");
            if digest.is_empty() || current_sha.is_empty() || current_sha == digest {
                return Ok(json!({"needed": false}));
            }
            let copy_str = opt_str_field(known_good, "copy").unwrap_or("");
            let copy = Path::new(copy_str);
            if !copy.is_file() || sha256_file(copy).ok().as_deref() != Some(digest) {
                return Err(OpsError::runtime_error(format!(
                    "the known-good engine copy {copy_str} is missing or altered"
                )));
            }
            let current_contract = str_field(payload, "current_contract")?;
            let kg_contract = opt_str_field(known_good, "storageContractSha256").unwrap_or("");
            if kg_contract != current_contract {
                return Err(OpsError::runtime_error(format!(
                    "the known-good engine {} serves storage contract {}; this source needs {}",
                    &digest[..digest.len().min(12)],
                    &kg_contract[..kg_contract.len().min(12)],
                    &current_contract[..current_contract.len().min(12)],
                )));
            }
            let dest = opt_str_field(current, "binary")
                .filter(|s| !s.is_empty())
                .or_else(|| opt_str_field(known_good, "binary"))
                .unwrap_or("");
            let f12 = &current_sha[..current_sha.len().min(12)];
            let d12 = &digest[..digest.len().min(12)];
            Ok(json!({
                "needed": true,
                "copy": copy_str,
                "dest": dest,
                "contract": current_contract,
                "note": format!("automatic rollback from {f12}, whose first start never served"),
                "message": format!("storage engine rolled back from {f12} to the last known-good {d12}"),
            }))
        }
        "serverctl_nss_lease_parent_matches" => {
            let lease_pid = i64_field(payload, "lease_pid", 0);
            let record_pid = i64_field(payload, "record_pid", 0);
            if lease_pid <= 0 || record_pid <= 0 {
                return Ok(Value::Bool(false));
            }
            let Ok(raw) = fs::read_to_string(format!("/proc/{lease_pid}/stat")) else {
                return Ok(Value::Bool(false));
            };
            let parent = raw
                .rfind(')')
                .and_then(|idx| raw.get(idx + 2..))
                .and_then(|rest| rest.split_whitespace().nth(1))
                .and_then(|s| s.parse::<i64>().ok());
            Ok(Value::Bool(parent == Some(record_pid)))
        }

        // ── native_storage_host ──────────────────────────────────────────
        "serverctl_nsh_plan_identity" => nsh_plan_identity(payload),
        "serverctl_nsh_published_state" => {
            let status = payload.get("status").unwrap_or(&Value::Null);
            let errors = payload
                .get("errors")
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            if errors {
                Ok(json!(["failed", false]))
            } else if bool_field(status, "degraded", false) {
                Ok(json!(["failed", true]))
            } else {
                let st = status
                    .get("state")
                    .and_then(Value::as_str)
                    .ok_or_else(|| OpsError::key_error("state"))?;
                Ok(json!([st, false]))
            }
        }

        // ── engine_certification ─────────────────────────────────────────
        "serverctl_ec_is_sha256" => {
            let val = payload.get("value").and_then(Value::as_str);
            Ok(Value::Bool(val.is_some_and(is_sha256_str)))
        }
        "serverctl_ec_record_directory" => {
            let root = Path::new(str_field(payload, "root")?);
            let src = opt_str_field(payload, "source_sha256").unwrap_or("");
            let con = opt_str_field(payload, "storage_contract_sha256").unwrap_or("");
            if !is_sha256_str(src) || !is_sha256_str(con) {
                return Err(OpsError::value_error(
                    "Engine source and storage contract identities are lowercase SHA-256 digests.",
                ));
            }
            let p = root
                .join("packages/tofu-db/target/engine-certifications")
                .join(src)
                .join(con);
            Ok(Value::String(p.to_string_lossy().into_owned()))
        }
        "serverctl_ec_sha256_file" => {
            let p = Path::new(str_field(payload, "path")?);
            Ok(Value::String(sha256_file(p).map_err(|e| map_io_err(&e))?))
        }
        "serverctl_ec_read_record_precheck" => {
            ec_read_record_precheck(Path::new(str_field(payload, "directory")?))
        }
        "serverctl_ec_record_directories" => {
            let root = Path::new(str_field(payload, "root")?);
            let contract = opt_str_field(payload, "storage_contract_sha256").unwrap_or("*");
            let dirs: Vec<String> = ec_record_directories(root, contract)
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            Ok(json!(dirs))
        }
        "serverctl_ec_find_binary_candidates" => {
            let root = Path::new(str_field(payload, "root")?);
            let bin_sha = str_field(payload, "binary_sha256")?;
            let contract = str_field(payload, "storage_contract_sha256")?;
            let mut matched = Vec::new();
            for dir in ec_record_directories(root, contract) {
                let Ok(raw) = fs::read_to_string(dir.join(EC_RECORD_FILE)) else {
                    continue;
                };
                let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if doc.get("binary_sha256").and_then(Value::as_str) == Some(bin_sha) {
                    matched.push(dir.to_string_lossy().into_owned());
                }
            }
            Ok(json!(matched))
        }
        "serverctl_ec_summary" => {
            let src = str_field(payload, "source_sha256")?;
            let commit = opt_str_field(payload, "commit").unwrap_or("");
            let cert_utc = opt_str_field(payload, "certified_utc").unwrap_or("");
            let operator = opt_str_field(payload, "operator").unwrap_or("");
            let s12 = &src[..src.len().min(12)];
            let c10 = if commit.is_empty() {
                "unknown"
            } else {
                &commit[..commit.len().min(10)]
            };
            let utc_str = if cert_utc.is_empty() {
                "at an unknown time"
            } else {
                cert_utc
            };
            let op_str = if operator.is_empty() {
                "an unknown operator"
            } else {
                operator
            };
            Ok(Value::String(format!(
                "certified engine {s12} (commit {c10}, certified {utc_str} by {op_str})"
            )))
        }

        // ── engine_precertify ────────────────────────────────────────────
        "serverctl_ep_log" => {
            let root = Path::new(str_field(payload, "root")?);
            let pid = i64_field(payload, "pid", 0);
            let message = str_field(payload, "message")?;
            let path = root.join("logs/engine-precertify.log");
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|e| map_io_err(&e))?;
            }
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| map_io_err(&e))?;
            writeln!(
                f,
                "{} [engine-precertify pid={pid}] {message}",
                utc_now_iso_secs()
            )
            .map_err(|e| map_io_err(&e))?;
            Ok(Value::Null)
        }
        "serverctl_ep_write_json" => {
            let path = Path::new(str_field(payload, "path")?);
            let doc = payload.get("document").unwrap_or(&Value::Null);
            let encoded = format!("{}\n", to_sorted_json_string(doc, Some(2))?);
            atomic_write_bytes(path, encoded.as_bytes(), None, false)?;
            Ok(Value::Null)
        }
        "serverctl_ep_now" => Ok(Value::String(utc_now_iso_secs())),
        "serverctl_ep_read_identity_cache" => {
            let path = Path::new(str_field(payload, "cache_path")?);
            let val = fs::read_to_string(path)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .filter(|v| {
                    v.get("paths").is_some_and(Value::is_array)
                        && v.get("key").is_some_and(Value::is_string)
                        && v.get("sourceSha256").is_some()
                        && v.get("contractSha256").is_some()
                })
                .unwrap_or(Value::Null);
            Ok(val)
        }
        "serverctl_ep_input_tree_key" => {
            let text = str_field(payload, "ls_tree_output")?;
            Ok(Value::String(sha256_bytes(text.as_bytes())))
        }

        // ── store_features ───────────────────────────────────────────────
        "serverctl_sf_present" => {
            let data_dir = Path::new(str_field(payload, "data_dir")?);
            let features = str_map_field(payload, "features");
            let mut used = Map::new();
            for (feature, marker) in features {
                let mut found: Vec<Value> = Vec::new();
                for store in SF_BLOCK_STORE_ROOTS {
                    let p = data_dir.join(store).join(&marker);
                    if fs::symlink_metadata(&p).is_ok() {
                        found.push(Value::String(p.to_string_lossy().into_owned()));
                    }
                }
                if !found.is_empty() {
                    used.insert(feature, Value::Array(found));
                }
            }
            Ok(Value::Object(used))
        }
        "serverctl_sf_engine_features_validate" => {
            let binary = str_field(payload, "binary")?;
            let info = payload.get("info").unwrap_or(&Value::Null);
            let key = str_field(payload, "key")?;
            match info.get(key) {
                None | Some(Value::Null) => Ok(json!({"listed": Value::Null})),
                Some(Value::Array(arr)) if arr.iter().all(Value::is_string) => {
                    let set: BTreeSet<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect();
                    Ok(json!({"listed": set.into_iter().collect::<Vec<_>>()}))
                }
                _ => Err(OpsError::runtime_error(format!(
                    "Storage engine {binary} reports a malformed store feature list."
                ))
                .with_code("admission_refused")),
            }
        }
        "serverctl_sf_check_readable" => {
            let binary = str_field(payload, "binary")?;
            let data_dir = str_field(payload, "data_dir")?;
            let door = str_field(payload, "door")?;
            let used = payload
                .get("used")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let listed: BTreeSet<String> = payload
                .get("listed")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let mut missing: Vec<String> = used
                .keys()
                .filter(|f| !listed.contains(*f))
                .cloned()
                .collect();
            missing.sort();
            if missing.is_empty() {
                return Ok(json!({"ok": true}));
            }
            let mut markers: Vec<String> = Vec::new();
            for f in &missing {
                if let Some(arr) = used.get(f).and_then(Value::as_array) {
                    for p in arr.iter().filter_map(Value::as_str) {
                        markers.push(p.to_owned());
                    }
                }
            }
            let source = payload
                .get("info")
                .and_then(|i| i.get("source_sha256"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let s12 = &source[..source.len().min(12)];
            let consequence = match door {
                "engine publication" => "nothing was published",
                "restart preparation" => {
                    "the restart was not started and the running server is unchanged"
                }
                "storage start" => "storage was not started on it",
                _ => "nothing was changed",
            };
            let pronoun = if missing.len() == 1 { "it" } else { "them" };
            let message = format!(
                "Storage engine {binary} (source {s12}) cannot read this store, so the {door} refused it: the store uses {} ({}), and the engine's --build-info does not list {pronoun}. That engine would read those blocks as missing data. Use an engine that lists every store feature in use (R3 with e26491c665 or later) and never roll the storage engine back below it; {consequence}.",
                missing.join(", "),
                markers.join("; "),
            );
            let decision = json!({
                "decision": "refused-store-features",
                "door": door,
                "binary": binary,
                "sourceSha256": source,
                "missing": missing,
                "markers": markers,
                "dataDir": data_dir,
                "message": message,
            });
            Ok(json!({
                "ok": false,
                "message": message,
                "decision": decision,
                "source_sha256": source,
                "missing": decision["missing"],
                "markers": decision["markers"],
            }))
        }
        "serverctl_sf_check_engine" => {
            let binary = str_field(payload, "binary")?;
            let key = str_field(payload, "key")?;
            let mut needed = str_vec_field(payload, "declared");
            needed.sort();
            match payload.get("listed") {
                None | Some(Value::Null) => {
                    let decl_str = if needed.is_empty() {
                        "none".to_owned()
                    } else {
                        needed.join(", ")
                    };
                    Ok(json!([format!(
                        "{binary} --build-info has no {key} list; the guard must ship with an engine that reports its store features (this release declares: {decl_str})"
                    )]))
                }
                Some(Value::Array(arr)) => {
                    let listed: BTreeSet<&str> = arr.iter().filter_map(Value::as_str).collect();
                    let probs: Vec<String> = needed
                        .iter()
                        .filter(|f| !listed.contains(f.as_str()))
                        .map(|f| {
                            format!(
                                "{binary} --build-info does not list store feature {f}, which this release declares"
                            )
                        })
                        .collect();
                    Ok(json!(probs))
                }
                _ => Ok(json!([])),
            }
        }

        // ── execution_service ────────────────────────────────────────────
        "serverctl_es_enabled" => {
            let project = Path::new(str_field(payload, "project")?);
            let env = str_map_field(payload, "environment");
            let platform = opt_str_field(payload, "platform").unwrap_or("linux");
            let mode = env
                .get("TOFU_DEPLOYMENT_MODE")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "personal".to_owned());
            let role = env
                .get("TOFU_PROCESS_ROLE")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "all".to_owned());
            let transport = env
                .get("TOFUDB_TRANSPORT")
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            Ok(Value::Bool(
                platform.starts_with("linux")
                    && project
                        .join("contracts/worker_job_lifecycle_v1.json")
                        .is_file()
                    && mode == "personal"
                    && role == "all"
                    && transport != "embedded",
            ))
        }
        "serverctl_es_preparation_python" => {
            let project = Path::new(str_field(payload, "project")?);
            let default_py = str_field(payload, "default_python")?;
            let cand = fs::read_to_string(project.join(".tofu_env.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| {
                    v.as_object()
                        .and_then(|m| m.get("python"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && is_executable_file(Path::new(s)))
                        .map(ToOwned::to_owned)
                });
            Ok(Value::String(cand.unwrap_or_else(|| default_py.to_owned())))
        }
        "serverctl_es_readiness_error" => {
            let record = payload.get("record").unwrap_or(&Value::Null);
            let recovery = payload.get("recovery").unwrap_or(&Value::Null);
            let host_matched = bool_field(payload, "host_matched", false);
            let rec_empty = record.as_object().is_none_or(Map::is_empty);
            if rec_empty
                || (record.get("state").and_then(Value::as_str) == Some("ready") && host_matched)
            {
                return Ok(Value::String(String::new()));
            }
            let err = opt_str_field(recovery, "error")
                .filter(|s| !s.is_empty())
                .or_else(|| opt_str_field(record, "error").filter(|s| !s.is_empty()))
                .unwrap_or("execution service is not ready");
            Ok(Value::String(err.to_owned()))
        }
        "serverctl_es_recover_plan_check" => {
            let record = payload.get("record").unwrap_or(&Value::Null);
            let plan = payload.get("plan").unwrap_or(&Value::Null);
            let original = record
                .get("plan")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let unentered = record.get("state").and_then(Value::as_str) == Some("failed")
                && record.get("failureKind").and_then(Value::as_str)
                    == Some("source_changed_before_boot")
                && source_only_change(&original, plan);
            if original != *plan && !unentered {
                let mut keys = BTreeSet::new();
                if let Some(m) = original.as_object() {
                    keys.extend(m.keys().cloned());
                }
                if let Some(m) = plan.as_object() {
                    keys.extend(m.keys().cloned());
                }
                let changed: Vec<String> = keys
                    .into_iter()
                    .filter(|k| original.get(k) != plan.get(k))
                    .collect();
                return Err(OpsError::runtime_error(format!(
                    "execution configuration or code changed; explicit restart required (changed fields: {})",
                    changed.join(", ")
                )));
            }
            Ok(json!({"unentered_source_change": unentered}))
        }
        "serverctl_es_recover_record" => {
            let sid = payload.get("service_id").cloned().unwrap_or(Value::Null);
            let now = f64_field(payload, "now", 0.0);
            let delay = f64_field(payload, "delay", 0.0);
            let recent = i64_field(payload, "recent", 0);
            let max_failures = i64_field(payload, "max_failures", 1);
            let exhausted = recent >= max_failures;
            let err = if exhausted {
                "execution recovery paused; explicit restart required"
            } else {
                "execution service exited; waiting for recovery"
            };
            Ok(json!({
                "serviceId": sid,
                "retryAt": now + delay,
                "requiresRestart": exhausted,
                "error": err,
            }))
        }

        // ── execution_host ───────────────────────────────────────────────
        "serverctl_eh_end_verdict" => {
            let has_app = bool_field(payload, "has_app", false);
            let has_errors = bool_field(payload, "has_shutdown_errors", false);
            let status = opt_str_field(payload, "lifecycle_status");
            if has_app && (has_errors || status.is_some_and(|s| s != "stopped")) {
                Ok(json!({
                    "state": "failed",
                    "error": "shutdown did not stop every owner cleanly",
                    "exit_code": 1,
                    "try_lifespan_exit": false,
                }))
            } else {
                Ok(json!({
                    "state": "stopped",
                    "error": "",
                    "exit_code": 0,
                    "try_lifespan_exit": has_app,
                }))
            }
        }

        // ── execution_plan ───────────────────────────────────────────────
        "serverctl_eplan_source_only_change" => Ok(Value::Bool(source_only_change(
            payload.get("expected").unwrap_or(&Value::Null),
            payload.get("actual").unwrap_or(&Value::Null),
        ))),
        "serverctl_eplan_require_plan_match" => {
            let expected = payload.get("expected").unwrap_or(&Value::Null);
            let actual = payload.get("actual").unwrap_or(&Value::Null);
            let stage = str_field(payload, "stage")?;
            if expected == actual {
                return Ok(Value::Null);
            }
            let mut keys = BTreeSet::new();
            if let Some(m) = expected.as_object() {
                keys.extend(m.keys().cloned());
            }
            if let Some(m) = actual.as_object() {
                keys.extend(m.keys().cloned());
            }
            let changed: Vec<String> = keys
                .into_iter()
                .filter(|k| expected.get(k) != actual.get(k))
                .collect();
            let msg = format!(
                "Execution generation changed {stage}: {}",
                changed.join(", ")
            );
            if source_only_change(expected, actual) {
                Err(OpsError::new("ExecutionSourceChanged", msg))
            } else {
                Err(OpsError::runtime_error(msg))
            }
        }
        "serverctl_eplan_config_sha256" => {
            let env = payload.get("environment").unwrap_or(&Value::Null);
            let compact = to_sorted_json_string(env, None)?;
            Ok(Value::String(sha256_bytes(compact.as_bytes())))
        }

        // ── application_restart ──────────────────────────────────────────
        "serverctl_ar_build_command" => {
            let interp = str_field(payload, "interpreter")?;
            let stage = str_field(payload, "stage")?;
            if !matches!(stage, "prepare" | "prepare-storage-engine" | "delegate") {
                return Err(OpsError::value_error(format!(
                    "Unknown application restart stage: {stage}"
                )));
            }
            let reason = opt_str_field(payload, "reason").unwrap_or("update");
            let mut cmd = vec![
                interp.to_owned(),
                "-m".to_owned(),
                "serverctl_pkg.application_restart".to_owned(),
                "--stage".to_owned(),
                stage.to_owned(),
                "--reason".to_owned(),
                reason.to_owned(),
            ];
            if let Some(req_at) = payload.get("requested_at").and_then(Value::as_f64) {
                cmd.push("--requested-at".to_owned());
                cmd.push(req_at.to_string());
            }
            let del_timeout = f64_field(payload, "delegation_timeout", 45.0);
            let prep_timeout = f64_field(payload, "preparation_timeout", 1800.0);
            if stage == "delegate" {
                let now = f64_field(payload, "now", 0.0);
                cmd.push("--deadline-at".to_owned());
                cmd.push((now + del_timeout).to_string());
            }
            Ok(json!({
                "command": cmd,
                "timeout": if stage == "delegate" { del_timeout } else { prep_timeout },
                "progress": if stage == "delegate" { Value::Null } else { Value::String("Preparing application restart".into()) },
                "failure_subject": format!("Application restart {stage}"),
            }))
        }
        "serverctl_ar_parse_receipt" => {
            let stage = str_field(payload, "stage")?;
            let output = opt_str_field(payload, "output").unwrap_or("");
            let current_env = str_map_field(payload, "current_env");
            let last_line = output.lines().last().unwrap_or("");
            let Some(json_part) = last_line.strip_prefix(AR_RESULT_PREFIX) else {
                return Err(OpsError::runtime_error(format!(
                    "Application restart {stage} returned no receipt."
                )));
            };
            let result: Value = serde_json::from_str(json_part).map_err(|_| {
                OpsError::runtime_error("Application restart returned an invalid receipt.")
            })?;
            let Some(obj) = result.as_object() else {
                return Err(OpsError::runtime_error(format!(
                    "Application restart {stage} was not acknowledged."
                )));
            };
            if obj.get("ok") != Some(&Value::Bool(true)) {
                return Err(OpsError::runtime_error(format!(
                    "Application restart {stage} was not acknowledged."
                )));
            }
            let mut env_updates = Map::new();
            if let Some(changes_val) = obj.get("environmentChanges") {
                let Some(changes) = changes_val.as_object() else {
                    return Err(OpsError::runtime_error(
                        "Application restart returned invalid environment changes.",
                    ));
                };
                for (k, v) in changes {
                    if !AR_MANAGED_ENV.contains(&k.as_str()) {
                        continue;
                    }
                    if let Some(change) = v.as_object() {
                        if let Some(after) = change.get("after").and_then(Value::as_str) {
                            let before = change.get("before").and_then(Value::as_str);
                            let cur = current_env.get(k).map(String::as_str);
                            if cur == before {
                                env_updates.insert(k.clone(), Value::String(after.to_owned()));
                            }
                        }
                    }
                }
            }
            Ok(json!({
                "result": result,
                "env_updates": Value::Object(env_updates),
            }))
        }
        "serverctl_ar_env_diff" => {
            let before = payload
                .get("before")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let after = payload
                .get("after")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut diff = Map::new();
            for key in AR_MANAGED_ENV {
                let b = before.get(*key).cloned().unwrap_or(Value::Null);
                let a = after.get(*key).cloned().unwrap_or(Value::Null);
                if !a.is_null() && a != b {
                    diff.insert((*key).to_owned(), json!({"before": b, "after": a}));
                }
            }
            Ok(Value::Object(diff))
        }

        // ── readiness_liveness ───────────────────────────────────────────
        "serverctl_rl_evaluate" => {
            let prev = i64_field(payload, "previous_run", 0);
            let outcome = str_field(payload, "outcome")?;
            let run = if outcome == "timeout" { prev + 1 } else { 0 };
            let verdict = if outcome == "answered" {
                "up"
            } else if outcome == "timeout" && run < 3 {
                "slow"
            } else {
                "down"
            };
            Ok(json!({"run": run, "verdict": verdict}))
        }

        _ => Err(OpsError::value_error(format!(
            "unknown service_ops op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_liveness_contract_matches() {
        let r1 = dispatch(
            "serverctl_rl_evaluate",
            &json!({"previous_run": 0, "outcome": "timeout"}),
        )
        .unwrap();
        assert_eq!(r1, json!({"run": 1, "verdict": "slow"}));
        let r3 = dispatch(
            "serverctl_rl_evaluate",
            &json!({"previous_run": 2, "outcome": "timeout"}),
        )
        .unwrap();
        assert_eq!(r3, json!({"run": 3, "verdict": "down"}));
        let ok = dispatch(
            "serverctl_rl_evaluate",
            &json!({"previous_run": 2, "outcome": "answered"}),
        )
        .unwrap();
        assert_eq!(ok, json!({"run": 0, "verdict": "up"}));
    }

    #[test]
    fn execution_plan_source_only_change_detects_policy_drift() {
        let base = json!({
            "format": "tofu.execution-plan/v1",
            "python": "/usr/bin/python3",
            "environmentFingerprint": "fp1",
            "configurationSha256": "cfg1",
            "sourceSha256": "src1",
            "sourceFiles": 10,
        });
        let mut src_only = base.clone();
        src_only["sourceSha256"] = json!("src2");
        assert!(source_only_change(&base, &src_only));

        let mut cfg_chg = src_only.clone();
        cfg_chg["configurationSha256"] = json!("cfg2");
        assert!(!source_only_change(&base, &cfg_chg));
    }
}
