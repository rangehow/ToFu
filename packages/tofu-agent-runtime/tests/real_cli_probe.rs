//! Opt-in probes against installed vendor CLIs. No model turn is sent.
//!
//! Run with `cargo test -p tofu-agent-runtime --test real_cli_probe -- --ignored`.
//! They prove real handshake/model-catalog parsing. They do not prove account
//! entitlement, quota or a completed provider turn.

#![cfg(unix)]
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use tofu_agent_runtime::acp::AcpRuntime;
use tofu_agent_runtime::codex::CodexRuntime;
use tofu_agent_runtime::contracts::RuntimeBinding;

fn find(name: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").ok()?;
    for directory in path.split(':') {
        if directory.is_empty() {
            continue;
        }
        let candidate = Path::new(directory).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[test]
#[ignore = "requires installed opencode CLI; opens a scratch session, sends no prompt"]
fn real_opencode_acp_handshake_and_session_operations() {
    let executable = find("opencode").unwrap_or_else(|| {
        panic!("opencode CLI must be installed on PATH when running --ignored real_cli_probe")
    });
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    let cache = tmp.path().join("cache");
    for directory in [&home, &workspace, &config, &data, &cache] {
        fs::create_dir_all(directory).unwrap();
    }
    let binding = RuntimeBinding {
        runtime_instance_id: "opencode-real".to_string(),
        driver: "opencode_acp".to_string(),
        environment_id: "local".to_string(),
        executable: executable.to_string_lossy().to_string(),
        cwd: workspace.to_string_lossy().to_string(),
        model_provider: String::new(),
        options: BTreeMap::from([
            ("home".to_string(), json!(home.to_string_lossy())),
            (
                "env".to_string(),
                json!({
                    "XDG_CONFIG_HOME": config.to_string_lossy(),
                    "XDG_DATA_HOME": data.to_string_lossy(),
                    "XDG_CACHE_HOME": cache.to_string_lossy(),
                }),
            ),
        ]),
    };
    let mut runtime = AcpRuntime::new(binding).unwrap();
    let probe = runtime.probe();
    assert_eq!(probe.state, "ready", "probe issue: {}", probe.issue);
    assert!(!probe.models.is_empty());
    assert!(probe.capabilities.unwrap().supports_native_resume);
    let session = runtime
        .open_session("real-probe", &workspace.to_string_lossy(), &BTreeMap::new())
        .unwrap();
    let listed = runtime.list_sessions().unwrap();
    assert!(listed["sessions"].is_array());
    runtime.delete_session(&session).unwrap();
    runtime.close_session(&session).unwrap();
    runtime.close();
}

#[test]
#[ignore = "requires installed codex CLI; scratch CODEX_HOME, no login or turn"]
fn real_codex_app_server_handshake_and_model_catalog() {
    let executable = find("codex").unwrap_or_else(|| {
        panic!("codex CLI must be installed on PATH when running --ignored real_cli_probe")
    });
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = tmp.path().join("codex-home");
    let workspace = tmp.path().join("workspace");
    for directory in [&home, &codex_home, &workspace] {
        fs::create_dir_all(directory).unwrap();
    }
    let binding = RuntimeBinding {
        runtime_instance_id: "codex-real".to_string(),
        driver: "codex_app_server".to_string(),
        environment_id: "local".to_string(),
        executable: executable.to_string_lossy().to_string(),
        cwd: workspace.to_string_lossy().to_string(),
        model_provider: String::new(),
        options: BTreeMap::from([
            ("home".to_string(), json!(home.to_string_lossy())),
            (
                "codex_home".to_string(),
                json!(codex_home.to_string_lossy()),
            ),
        ]),
    };
    let runtime = CodexRuntime::new(binding).unwrap();
    let probe = runtime.probe();
    assert_eq!(probe.state, "ready", "probe issue: {}", probe.issue);
    assert!(!probe.models.is_empty());
    runtime.close();
}

#[test]
#[ignore = "requires installed agy CLI; handshake only, no login or turn"]
fn real_antigravity_acp_handshake() {
    let executable = find("agy").unwrap_or_else(|| {
        panic!("agy CLI must be installed on PATH when running --ignored real_cli_probe")
    });
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let workspace = tmp.path().join("workspace");
    for directory in [&home, &workspace] {
        fs::create_dir_all(directory).unwrap();
    }
    let binding = RuntimeBinding {
        runtime_instance_id: "antigravity-real".to_string(),
        driver: "acp".to_string(),
        environment_id: "local".to_string(),
        executable: executable.to_string_lossy().to_string(),
        cwd: workspace.to_string_lossy().to_string(),
        model_provider: String::new(),
        options: BTreeMap::from([("home".to_string(), json!(home.to_string_lossy()))]),
    };
    let mut runtime = AcpRuntime::new(binding).unwrap();
    let probe = runtime.probe();
    assert!(
        probe.state == "ready" || probe.state == "login_required",
        "probe issue: {}",
        probe.issue
    );
    let capabilities = probe.capabilities.expect("handshake capabilities");
    assert!(capabilities.supports_system_prompt);
    assert!(capabilities.supports_native_resume);
    runtime.close();
}
