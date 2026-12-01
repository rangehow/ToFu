//! Cross-language contract parity tests pinning every ported Rust owner
//! byte-for-byte against its Python reference implementation.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use tofu_manager::bytecode_cache;
use tofu_manager::local_placement;
use tofu_manager::native_engine;
use tofu_manager::resource_policy::{self, MemoryDiskSnapshot};
use tofu_manager::runtime;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn python_executable(repo: &Path) -> PathBuf {
    let venv = repo.join(".venv/bin/python3");
    if venv.is_file() {
        venv
    } else {
        PathBuf::from("python3")
    }
}

fn run_python_oracle(repo: &Path, script: &str) -> Value {
    let python = python_executable(repo);
    let output = Command::new(&python)
        .args(["-c", script])
        .current_dir(repo)
        .env("PYTHONPATH", repo)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python oracle");
    assert!(
        output.status.success(),
        "python oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("oracle JSON")
}

#[test]
fn describe_constants_match_python_owners_exactly() {
    let repo = repo_root();
    let oracle = run_python_oracle(
        &repo,
        r#"
import json, runtime_guards, server_manager
from serverctl_pkg import python_bytecode_cache
print(json.dumps({
    "serverEnvKeys": sorted(server_manager.SERVER_ENV_KEYS),
    "resourceBudgetKeys": sorted(runtime_guards.RESOURCE_BUDGET_ENV_KEYS),
    "resourceBudgetPolicyVersion": runtime_guards.RESOURCE_BUDGET_POLICY_VERSION,
    "bytecodeSweepIntervalSeconds": python_bytecode_cache.SWEEP_INTERVAL_SECONDS,
    "bytecodeSweepMarkerName": python_bytecode_cache.SWEEP_MARKER_NAME,
}))
"#,
    );

    let py_server_keys: BTreeSet<String> = oracle["serverEnvKeys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    let py_budget_keys: BTreeSet<String> = oracle["resourceBudgetKeys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();

    assert_eq!(resource_policy::server_env_keys(), py_server_keys);
    assert_eq!(resource_policy::resource_budget_keys(), py_budget_keys);
    assert_eq!(
        resource_policy::RESOURCE_BUDGET_POLICY_VERSION,
        oracle["resourceBudgetPolicyVersion"].as_str().unwrap()
    );
    assert_eq!(
        bytecode_cache::SWEEP_INTERVAL_SECONDS,
        oracle["bytecodeSweepIntervalSeconds"].as_f64().unwrap()
    );
    assert_eq!(
        bytecode_cache::SWEEP_MARKER_NAME,
        oracle["bytecodeSweepMarkerName"].as_str().unwrap()
    );
}

#[test]
fn personal_retention_defaults_match_python_across_all_host_shapes() {
    let repo = repo_root();
    let oracle = run_python_oracle(
        &repo,
        r#"
import json, runtime_guards
def host(cap, avail, dtot, dfree):
    return runtime_guards.SystemResourceSnapshot(
        host_cpu_count=4, affinity_cpu_count=4, cgroup_cpu_count=None, effective_cpu_count=4,
        host_memory_total_mb=cap, host_memory_available_mb=avail,
        cgroup_memory_limit_mb=None, cgroup_memory_current_mb=None,
        effective_memory_capacity_mb=cap, effective_memory_available_mb=avail,
        disk_total_mb=dtot, disk_free_mb=dfree,
    )
hosts = {
    "probe_failed": host(None, None, None, None),
    "tiny": host(512, 128, 2000, 1000),
    "laptop": host(8192, 4096, 500 * 1024, 100 * 1024),
    "workstation": host(16384, 12288, 1024 * 1024, 10 * 1024),
    "huge": host(4 * 1024 * 1024, 3 * 1024 * 1024, 10 * 1024 * 1024, 5 * 1024 * 1024),
}
print(json.dumps({k: runtime_guards._personal_resource_defaults(v) for k, v in hosts.items()}))
"#,
    );

    let policy = resource_policy::resource_policy();
    let cases = [
        ("probe_failed", MemoryDiskSnapshot::default()),
        (
            "tiny",
            MemoryDiskSnapshot {
                effective_memory_capacity_mb: Some(512),
                effective_memory_available_mb: Some(128),
                disk_total_mb: Some(2000),
                disk_free_mb: Some(1000),
            },
        ),
        (
            "laptop",
            MemoryDiskSnapshot {
                effective_memory_capacity_mb: Some(8192),
                effective_memory_available_mb: Some(4096),
                disk_total_mb: Some(500 * 1024),
                disk_free_mb: Some(100 * 1024),
            },
        ),
        (
            "workstation",
            MemoryDiskSnapshot {
                effective_memory_capacity_mb: Some(16384),
                effective_memory_available_mb: Some(12288),
                disk_total_mb: Some(1024 * 1024),
                disk_free_mb: Some(10 * 1024),
            },
        ),
        (
            "huge",
            MemoryDiskSnapshot {
                effective_memory_capacity_mb: Some(4 * 1024 * 1024),
                effective_memory_available_mb: Some(3 * 1024 * 1024),
                disk_total_mb: Some(10 * 1024 * 1024),
                disk_free_mb: Some(5 * 1024 * 1024),
            },
        ),
    ];

    for (label, snap) in cases {
        let rust_map =
            resource_policy::personal_retention_defaults(&snap, &policy.personal_fallbacks);
        let py_map: BTreeMap<String, i64> = oracle[label]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_i64().unwrap()))
            .collect();
        assert_eq!(rust_map, py_map, "retention default mismatch for {label}");
    }
}

#[test]
fn native_engine_source_and_contract_identities_match_python_byte_for_byte() {
    let repo = repo_root();
    let oracle = run_python_oracle(
        &repo,
        r#"
import json, pathlib
from serverctl_pkg import native_engine
root = pathlib.Path(".").resolve()
print(json.dumps({
    "source_fingerprint": native_engine.source_fingerprint(root),
    "storage_contract_sha256": native_engine.storage_contract_sha256(root),
    "engine_input_paths": native_engine.engine_input_paths(root),
}))
"#,
    );

    assert_eq!(
        native_engine::source_fingerprint(&repo).unwrap().as_deref(),
        oracle["source_fingerprint"].as_str()
    );
    assert_eq!(
        native_engine::storage_contract_sha256(&repo).unwrap(),
        oracle["storage_contract_sha256"].as_str().unwrap()
    );
    let py_paths: Vec<String> = oracle["engine_input_paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(native_engine::engine_input_paths(&repo).unwrap(), py_paths);
}

#[test]
fn runtime_replica_and_bytecode_namespace_match_python_byte_for_byte() {
    let repo = repo_root();
    let py = python_executable(&repo);
    let oracle = run_python_oracle(
        &repo,
        r#"
import json, os, sys
from serverctl_pkg import python_bytecode_cache, runtime_replica
venv_py = os.path.abspath(sys.executable)
real_py = os.path.realpath(sys.executable)
venv_env = runtime_replica.describe_environment(venv_py)
real_env = runtime_replica.describe_environment(real_py)
print(json.dumps({
    "venv_py": venv_py,
    "real_py": real_py,
    "venv_fp": runtime_replica.fingerprint(venv_env) if venv_env else None,
    "real_fp": runtime_replica.fingerprint(real_env) if real_env else None,
    "ns_venv": python_bytecode_cache._namespace_name(os.getcwd(), venv_py),
    "ns_real": python_bytecode_cache._namespace_name(os.getcwd(), real_py),
    "reg_real": str(runtime_replica.registry_path("/cache", real_env.prefix)) if real_env else None,
}))
"#,
    );

    let venv_py = oracle["venv_py"].as_str().unwrap();
    let real_py = oracle["real_py"].as_str().unwrap();

    if let Some(expected_venv_fp) = oracle["venv_fp"].as_str() {
        let env = runtime::describe_environment(venv_py).expect("describe venv");
        assert_eq!(
            runtime::fingerprint(&env).as_deref(),
            Some(expected_venv_fp)
        );
    }
    if let Some(expected_real_fp) = oracle["real_fp"].as_str() {
        let env = runtime::describe_environment(real_py).expect("describe real");
        assert_eq!(
            runtime::fingerprint(&env).as_deref(),
            Some(expected_real_fp)
        );
        assert_eq!(
            runtime::registry_path(Path::new("/cache"), &env.prefix)
                .to_string_lossy()
                .as_ref(),
            oracle["reg_real"].as_str().unwrap()
        );
    }

    assert_eq!(
        bytecode_cache::namespace_name(&repo, venv_py, None).as_deref(),
        oracle["ns_venv"].as_str()
    );
    assert_eq!(
        bytecode_cache::namespace_name(&repo, real_py, None).as_deref(),
        oracle["ns_real"].as_str()
    );
    let _ = py;
}

#[test]
fn local_placement_volume_classification_matches_python() {
    let repo = repo_root();
    let oracle = run_python_oracle(
        &repo,
        r#"
import json
from serverctl_pkg import local_placement
cases = ["ext4", "xfs", "overlay", "tmpfs", "nfs4", "fuse.bgfuse", "fuse.other", "weirdfs"]
print(json.dumps({fs: local_placement.classify_filesystem(fs) for fs in cases}))
"#,
    );
    for (fs, expected) in oracle.as_object().unwrap() {
        assert_eq!(
            local_placement::classify_filesystem(fs),
            expected.as_str().unwrap(),
            "filesystem {fs}"
        );
    }
}

#[test]
fn manager_bridge_has_been_completely_eliminated() {
    let repo = repo_root();
    assert!(!repo.join("serverctl_pkg/manager_bridge.py").exists());
    assert!(!repo.join("packages/tofu-manager/src/bridge.rs").exists());
}
