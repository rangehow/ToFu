//! Development toolchain discovery (`RuntimeFacts` in `node_manifest_v1.schema.json`).
//!
//! Checks `PATH` and reads `--version` strings only. Never inspects tool login
//! files, token caches or user credentials.

use serde_json::{json, Map, Value};
use std::process::Command;
use tofu_resource_fabric::toolchain_discovery::{find_program, TOOLCHAINS};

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
    let binary = candidates.iter().find_map(|bin| find_program(bin, None))?;
    let mut cmd = Command::new(binary);
    cmd.args(args);
    let version = crate::util::run_short_probe(cmd)
        .ok()
        .filter(|out| out.success())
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
    for (name, candidates, args) in TOOLCHAINS {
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
