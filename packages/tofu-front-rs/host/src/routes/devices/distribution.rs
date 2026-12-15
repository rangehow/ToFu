//! Direct installer links for desktop status, backed by the download manifest.

use super::{load_desktop_dist_manifest, resolve_dist_artifact};
use crate::routes::percent_encode_component;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use tofu_core_utils::self_update::parse_semver;

fn normalize_arch(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "arm64" | "aarch64" => Some("arm64"),
        "x86_64" | "amd64" | "x64" => Some("x86_64"),
        _ => None,
    }
}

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
    let preferred_arch = normalize_arch(preferred_arch).unwrap_or(preferred_arch);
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
        let Some(arch) = entry["arch"].as_str().and_then(normalize_arch) else {
            continue;
        };
        let Some((_, extension)) = filename.rsplit_once('.') else {
            continue;
        };
        let extension = extension.to_ascii_lowercase();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::guess_mime_type;
    use std::fs;

    fn write_manifest(dir: &Path, artifacts: Value) {
        fs::write(
            dir.join("manifest.json"),
            json!({"artifacts": artifacts}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn normalize_arch_maps_aarch64_and_x64_aliases() {
        assert_eq!(normalize_arch("arm64"), Some("arm64"));
        assert_eq!(normalize_arch("aarch64"), Some("arm64"));
        assert_eq!(normalize_arch(" AARCH64 "), Some("arm64"));
        assert_eq!(normalize_arch("x86_64"), Some("x86_64"));
        assert_eq!(normalize_arch("amd64"), Some("x86_64"));
        assert_eq!(normalize_arch("x64"), Some("x86_64"));
        assert_eq!(normalize_arch("riscv64"), None);
    }

    #[test]
    fn downloads_normalizes_windows_aarch64_zip_and_keeps_legacy_exe() {
        let dir = tempfile::tempdir().unwrap();
        let x64_zip = "Tofu-0.20.0-windows-x86_64.zip";
        let arm_zip = "Tofu-0.20.0-windows-aarch64.zip";
        let legacy_exe = "Tofu-Setup-0.19.10-win64.exe";
        for (name, bytes) in [
            (x64_zip, b"zip-x64".as_slice()),
            (arm_zip, b"zip-arm64".as_slice()),
            (legacy_exe, b"exe-x64".as_slice()),
        ] {
            fs::write(dir.path().join(name), bytes).unwrap();
        }
        write_manifest(
            dir.path(),
            json!({
                x64_zip: {
                    "filename": x64_zip,
                    "os": "windows",
                    "arch": "x86_64",
                    "label": "Windows (x64) portable ZIP",
                    "version": "0.20.0",
                    "source": "built",
                    "kind": "full"
                },
                arm_zip: {
                    "filename": arm_zip,
                    "os": "windows",
                    "arch": "aarch64",
                    "label": "Windows (ARM64) portable ZIP",
                    "version": "0.20.0",
                    "source": "built",
                    "kind": "full"
                },
                legacy_exe: {
                    "filename": legacy_exe,
                    "os": "windows",
                    "arch": "amd64",
                    "label": "Windows installer",
                    "version": "0.19.10",
                    "source": "mirrored",
                    "kind": "full"
                }
            }),
        );

        // ARM64 visitor (via normalized arch or raw aarch64) gets the normalized arm64 .zip.
        for preferred in ["arm64", "aarch64"] {
            let rows = downloads(
                dir.path(),
                "windows",
                preferred,
                "https://home.example",
                "0.20.0",
            );
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["arch"], "arm64");
            assert_eq!(rows[0]["filename"], arm_zip);
            assert_eq!(
                rows[0]["url"],
                format!("https://home.example/api/v4/desktop/download/{arm_zip}")
            );
            assert_eq!(rows[0]["size"], 9);
            assert_eq!(rows[0]["older_than_server"], false);
        }

        // x86_64 visitor receives both the portable .zip and legacy .exe for x86_64.
        let x64_rows = downloads(
            dir.path(),
            "windows",
            "x86_64",
            "https://home.example",
            "0.20.0",
        );
        assert_eq!(x64_rows.len(), 2);
        assert_eq!(x64_rows[0]["filename"], legacy_exe);
        assert_eq!(x64_rows[0]["arch"], "x86_64");
        assert_eq!(x64_rows[0]["older_than_server"], true);
        assert_eq!(x64_rows[1]["filename"], x64_zip);
        assert_eq!(x64_rows[1]["arch"], "x86_64");
        assert_eq!(x64_rows[1]["older_than_server"], false);

        // Unknown visitor arch receives all normalized Windows artifacts.
        let all_rows = downloads(dir.path(), "windows", "", "https://home.example", "0.20.0");
        assert_eq!(all_rows.len(), 3);
        assert_eq!(all_rows[0]["arch"], "arm64");
        assert_eq!(all_rows[0]["filename"], arm_zip);

        // Download MIME types serve portable Windows zips as application/zip.
        assert_eq!(guess_mime_type(x64_zip), "application/zip");
        assert_eq!(guess_mime_type(arm_zip), "application/zip");
        assert_eq!(
            guess_mime_type(legacy_exe),
            "application/vnd.microsoft.portable-executable"
        );
    }

    #[test]
    fn downloads_ranks_newer_zip_over_older_zip_for_same_normalized_arch() {
        let dir = tempfile::tempdir().unwrap();
        let older = "Tofu-0.19.9-windows-arm64.zip";
        let newer = "Tofu-0.20.0-windows-aarch64.zip";
        fs::write(dir.path().join(older), b"old").unwrap();
        fs::write(dir.path().join(newer), b"new").unwrap();
        write_manifest(
            dir.path(),
            json!({
                older: {
                    "filename": older,
                    "os": "windows",
                    "arch": "arm64",
                    "label": "Windows ARM64",
                    "version": "0.19.9",
                    "source": "built",
                    "kind": "full"
                },
                newer: {
                    "filename": newer,
                    "os": "windows",
                    "arch": "aarch64",
                    "label": "Windows ARM64",
                    "version": "0.20.0",
                    "source": "mirrored",
                    "kind": "full"
                }
            }),
        );

        let rows = downloads(
            dir.path(),
            "windows",
            "arm64",
            "https://home.example",
            "0.20.0",
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["filename"], newer);
        assert_eq!(rows[0]["arch"], "arm64");
        assert_eq!(rows[0]["version"], "0.20.0");
    }
}
