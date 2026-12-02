//! Development toolchain discovery (`RuntimeFacts` in `node_manifest_v1.schema.json`).
//!
//! Checks `PATH` and reads `--version` strings only. Never inspects tool login
//! files, token caches or user credentials.

use serde_json::{json, Map, Value};
use std::process::Command;

const TOOL_PROBES: &[(&str, &[&str], &[&str])] = &[
    ("python", &["python3", "python"], &["--version"]),
    ("uv", &["uv"], &["--version"]),
    ("node", &["node"], &["--version"]),
    ("npm", &["npm"], &["--version"]),
    ("git", &["git"], &["--version"]),
    ("cargo", &["cargo"], &["--version"]),
    ("rustc", &["rustc"], &["--version"]),
    ("java", &["java"], &["-version"]),
    ("docker", &["docker"], &["--version"]),
    ("cuda", &["nvcc"], &["--version"]),
];

fn binary_on_path(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let suffixes: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ""]
    } else {
        &[""]
    };
    std::env::split_paths(&path).any(|dir| {
        suffixes
            .iter()
            .any(|suffix| dir.join(format!("{program}{suffix}")).is_file())
    })
}

fn parse_version_token(raw: &str) -> Option<String> {
    for token in raw.split_whitespace() {
        let cleaned = token
            .trim_start_matches('v')
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-');
        if cleaned.chars().next().is_some_and(|c| c.is_ascii_digit()) && cleaned.contains('.') {
            return Some(crate::util::truncate_chars(cleaned, 64));
        }
    }
    None
}

fn probe_toolchain(candidates: &[&str], args: &[&str]) -> Option<Value> {
    let binary = candidates.iter().copied().find(|bin| binary_on_path(bin))?;
    let version = Command::new(binary)
        .args(args)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            parse_version_token(&stdout).or_else(|| parse_version_token(&stderr))
        });
    let mut fact = Map::new();
    fact.insert("available".into(), json!(true));
    if let Some(ver) = version {
        fact.insert("version".into(), json!(ver));
    }
    Some(Value::Object(fact))
}

pub fn runtime_facts() -> Value {
    let mut toolchains = Map::new();
    for (name, candidates, args) in TOOL_PROBES {
        if let Some(fact) = probe_toolchain(candidates, args) {
            toolchains.insert((*name).into(), fact);
        }
    }
    let shells: Vec<String> = crate::poll::system_facts()
        .and_then(|sys| {
            sys.get("shells")?.get("available")?.as_array().map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
        })
        .unwrap_or_else(|| vec!["sh".into()]);
    json!({
        "toolchains": Value::Object(toolchains),
        "shells": shells,
    })
}
