//! Direct installer links for desktop status, backed by the download manifest.

use super::{load_desktop_dist_manifest, resolve_dist_artifact};
use crate::routes::percent_encode_component;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use tofu_core_utils::self_update::parse_semver;

pub(super) fn visitor_arch(user_agent: &str, hint: &str) -> &'static str {
    match hint.trim().trim_matches('"').to_ascii_lowercase().as_str() {
        "arm" | "arm64" | "aarch64" => return "arm64",
        "x86" | "x86_64" | "amd64" | "x64" => return "x86_64",
        _ => {}
    }
    let ua = user_agent.to_ascii_lowercase();
    if ua.contains("arm64") || ua.contains("aarch64") {
        "arm64"
    } else if ["x86_64", "win64", "x64", "amd64"]
        .iter()
        .any(|arch| ua.contains(arch))
    {
        "x86_64"
    } else {
        ""
    }
}

pub(super) fn downloads(
    dir: &Path,
    os: &str,
    preferred_arch: &str,
    server_url: &str,
    server_version: &str,
) -> Vec<Value> {
    if os.is_empty() {
        return Vec::new();
    }
    let manifest = load_desktop_dist_manifest(dir);
    let Some(artifacts) = manifest.get("artifacts").and_then(Value::as_object) else {
        return Vec::new();
    };
    let server_version = parse_semver(server_version);
    let mut selections = BTreeMap::new();
    for (filename, entry) in artifacts {
        if entry["os"].as_str() != Some(os)
            || entry["filename"].as_str() != Some(filename)
            || entry["kind"].as_str().unwrap_or("full") != "full"
        {
            continue;
        }
        let Some(arch @ ("arm64" | "x86_64")) = entry["arch"].as_str() else {
            continue;
        };
        let Some((_, extension)) = filename.rsplit_once('.') else {
            continue;
        };
        let Some((_, size)) = resolve_dist_artifact(dir, filename) else {
            continue;
        };
        let version = entry["version"].as_str().unwrap_or_default();
        let parsed_version = parse_semver(version);
        let source = entry["source"].as_str().unwrap_or("mirrored");
        let fetched_at = entry["fetched_at"].as_f64().unwrap_or_default();
        let rank = (parsed_version, source == "built", fetched_at);
        let key = (arch, extension);
        if selections
            .get(&key)
            .is_some_and(|(current, _)| *current >= rank)
        {
            continue;
        }
        let row = json!({
            "os": os,
            "arch": arch,
            "label": entry["label"],
            "filename": filename,
            "url": format!("{server_url}/api/v4/desktop/download/{}", percent_encode_component(filename)),
            "hosted": "server",
            "version": version,
            "older_than_server": parsed_version.zip(server_version).is_some_and(|(asset, server)| asset < server),
            "size": size,
            "source": source,
            "kind": "full",
        });
        selections.insert(key, (rank, row));
    }
    let has_preferred = selections.keys().any(|(arch, _)| *arch == preferred_arch);
    selections
        .into_iter()
        .filter(|((arch, _), _)| !has_preferred || *arch == preferred_arch)
        .map(|(_, (_, row))| row)
        .collect()
}
