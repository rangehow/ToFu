//! Direct installer links for desktop status, backed by the attested download manifest.

use super::{load_desktop_dist_manifest, resolve_dist_artifact};
use crate::routes::percent_encode_component;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;
use tofu_core_utils::self_update::parse_semver;

pub(super) const RUNTIME_KIND_RUST_NATIVE: &str = "rust-native";

/// Recognize scripts/build_desktop_bundle.sh output. Status and direct
/// downloads must still run validate_manifest_artifact against the bytes.
pub(super) fn builder_attestation(path: &Path, bundle: &str) -> Option<Value> {
    let raw = super::desktop_release::read_bounded_dist_json(path).ok()?;
    let entry: Value = serde_json::from_slice(&raw).ok()?;
    check_builder_entry(&entry, bundle)?;
    Some(entry)
}

// An explicit manifest can pin a digest, but cannot turn an old EXE into
// a native setup program by adding only a runtime_kind field.
fn check_builder_entry(entry: &Value, bundle: &str) -> Option<()> {
    let version = entry["version"].as_str()?;
    parse_semver(version)?;
    let os = entry["os"].as_str()?;
    let arch = entry["arch"].as_str()?;
    let format = entry["format"].as_str()?;
    let commit = entry["server_commit"].as_str()?;
    let prefix = format!("rust-native:{version}:{}:", commit.get(..12)?);
    let tree = entry["build_fingerprint"].as_str()?.strip_prefix(&prefix)?;
    (entry["filename"] == bundle
        && entry["source"] == "built"
        && entry["kind"] == "full"
        && entry["runtime_kind"] == RUNTIME_KIND_RUST_NATIVE
        && entry["size"].as_u64()? > 0
        && commit.bytes().all(|b| b.is_ascii_hexdigit())
        && tree.len() == 12
        && tree.bytes().all(|b| b.is_ascii_hexdigit())
        && bundle == format!("Tofu-{version}-{os}-{arch}.{format}"))
    .then_some(())
}

#[derive(Clone, Debug)]
pub(super) struct ValidatedArtifact {
    pub(super) path: PathBuf,
    pub(super) size: u64,
    pub(super) os: &'static str,
    pub(super) arch: &'static str,
    pub(super) format: &'static str,
    pub(super) sha256: String,
    pub(super) server_commit: Option<String>,
    pub(super) build_fingerprint: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ArtifactRejection {
    pub(super) code: &'static str,
    pub(super) legacy: bool,
}

#[derive(Clone, Debug)]
pub(super) struct DownloadsInspection {
    pub(super) downloads: Vec<Value>,
    pub(super) rejected_downloads: Vec<Value>,
    pub(super) distribution_status: &'static str,
}

#[derive(Default)]
struct BoundedSha256Cache {
    next_seq: u64,
    entries: HashMap<PathBuf, (u64, u64, u128, String)>,
}

fn sha256_cache() -> &'static Mutex<BoundedSha256Cache> {
    static CACHE: OnceLock<Mutex<BoundedSha256Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BoundedSha256Cache::default()))
}

fn normalize_arch(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "arm64" | "aarch64" => Some("arm64"),
        "x86_64" | "amd64" | "x64" => Some("x86_64"),
        _ => None,
    }
}

fn normalize_os(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "windows" => Some("windows"),
        "macos" | "darwin" => Some("macos"),
        "linux" => Some("linux"),
        _ => None,
    }
}

fn infer_supported_format(filename: &str) -> Option<&'static str> {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") {
        Some("tar.gz")
    } else if lower.ends_with(".exe") {
        Some("exe")
    } else if lower.ends_with(".zip") {
        Some("zip")
    } else if lower.ends_with(".dmg") {
        Some("dmg")
    } else if lower.ends_with(".deb") {
        Some("deb")
    } else {
        None
    }
}

fn format_allowed_for_os(os: &str, format: &str) -> bool {
    matches!(
        (os, format),
        ("windows", "exe" | "zip") | ("macos", "dmg") | ("linux", "tar.gz" | "deb")
    )
}

fn normalize_sha256(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn validate_archive_magic(path: &Path, format: &str, size: u64) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; 8];
    let read_len = file.read(&mut header).unwrap_or(0);
    match format {
        "exe" if header.starts_with(b"MZ") => {
            // IMAGE_DOS_HEADER.e_lfanew locates the PE signature. The setup
            // loader can be PE32 even when the installed payload is PE32+.
            let mut offset = [0; 4];
            if file.seek(SeekFrom::Start(0x3c)).is_err() || file.read_exact(&mut offset).is_err() {
                return false;
            }
            let pe = u64::from(u32::from_le_bytes(offset));
            let mut coff = [0; 26];
            if pe < 0x40
                || file.seek(SeekFrom::Start(pe)).is_err()
                || file.read_exact(&mut coff).is_err()
            {
                return false;
            }
            let optional_size = u16::from_le_bytes([coff[20], coff[21]]);
            let flags = u16::from_le_bytes([coff[22], coff[23]]);
            &coff[..4] == b"PE\0\0"
                && flags & 0x2002 == 0x0002 // executable, not a DLL
                && optional_size >= 2 && pe + 24 + u64::from(optional_size) <= size
                && matches!(u16::from_le_bytes([coff[24], coff[25]]), 0x10b | 0x20b)
        }
        "zip" => read_len >= 4 && (&header[..4] == b"PK\x03\x04" || &header[..4] == b"PK\x05\x06"),
        "tar.gz" => read_len >= 2 && header[0] == 0x1f && header[1] == 0x8b,
        "deb" => read_len >= 8 && &header[..8] == b"!<arch>\n",
        "dmg" => {
            if size >= 512 && file.seek(SeekFrom::End(-512)).is_ok() {
                let mut koly = [0u8; 4];
                if file.read_exact(&mut koly).is_ok() && &koly == b"koly" {
                    return true;
                }
            }
            // UDIF / compressed DMG headers (zlib, bzip2, xz, lzfse)
            let is_zlib = read_len >= 2
                && header[0] == 0x78
                && matches!(header[1], 0x01 | 0x5e | 0x9c | 0xda);
            let is_bz2 = read_len >= 3 && &header[..3] == b"BZh";
            let is_xz = read_len >= 6 && &header[..6] == b"\xfd7zXZ\x00";
            let is_lzfse = read_len >= 3 && &header[..3] == b"bvx";
            is_zlib || is_bz2 || is_xz || is_lzfse
        }
        _ => false,
    }
}

fn file_sha256_cached(path: &Path, size: u64) -> Option<String> {
    let mtime_nanos = fs::symlink_metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let key = path.to_path_buf();
    {
        let mut guard = sha256_cache().lock().unwrap_or_else(|p| p.into_inner());
        let next_seq = guard.next_seq.wrapping_add(1);
        if let Some((seq, cached_size, cached_mtime, digest)) = guard.entries.get_mut(&key) {
            if *cached_size == size && *cached_mtime == mtime_nanos {
                *seq = next_seq;
                let hit = digest.clone();
                guard.next_seq = next_seq;
                return Some(hit);
            }
        }
    }
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hex::encode(hasher.finalize());
    {
        let mut guard = sha256_cache().lock().unwrap_or_else(|p| p.into_inner());
        if !guard.entries.contains_key(&key) {
            while guard.entries.len()
                >= crate::routes::project_workspace::GITIGNORE_REGISTRY_MAX_BASES
            {
                let Some(evict_key) = guard
                    .entries
                    .iter()
                    .min_by_key(|(_, (seq, _, _, _))| *seq)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                guard.entries.remove(&evict_key);
            }
        }
        guard.next_seq = guard.next_seq.wrapping_add(1);
        let seq = guard.next_seq;
        guard
            .entries
            .insert(key, (seq, size, mtime_nanos, digest.clone()));
    }
    Some(digest)
}

pub(super) fn validate_manifest_artifact(
    dir: &Path,
    filename: &str,
    entry: &Value,
) -> Result<ValidatedArtifact, ArtifactRejection> {
    if entry["filename"].as_str() != Some(filename)
        || entry["kind"].as_str().unwrap_or("full") != "full"
    {
        return Err(ArtifactRejection {
            code: "invalid_manifest_entry",
            legacy: false,
        });
    }
    let Some(os) = entry["os"].as_str().and_then(normalize_os) else {
        return Err(ArtifactRejection {
            code: "unsupported_os",
            legacy: false,
        });
    };
    let Some(arch) = entry["arch"].as_str().and_then(normalize_arch) else {
        return Err(ArtifactRejection {
            code: "unsupported_arch",
            legacy: false,
        });
    };

    let lower_name = filename.to_ascii_lowercase();
    if lower_name.ends_with(".exe") && check_builder_entry(entry, filename).is_none() {
        return Err(ArtifactRejection {
            code: "legacy_pre_rust_installer",
            legacy: true,
        });
    }
    if entry["runtime_kind"].as_str().map(str::trim) != Some(RUNTIME_KIND_RUST_NATIVE) {
        return Err(ArtifactRejection {
            code: "unattested_runtime",
            legacy: true,
        });
    }

    let Some(inferred_format) = infer_supported_format(filename) else {
        return Err(ArtifactRejection {
            code: "unsupported_format",
            legacy: false,
        });
    };
    if let Some(declared_format) = entry.get("format").and_then(Value::as_str) {
        if declared_format.trim().to_ascii_lowercase() != inferred_format {
            return Err(ArtifactRejection {
                code: "format_mismatch",
                legacy: false,
            });
        }
    }
    if !format_allowed_for_os(os, inferred_format) {
        return Err(ArtifactRejection {
            code: "unsupported_os_format",
            legacy: false,
        });
    }

    let Some(expected_sha256) = entry
        .get("sha256")
        .and_then(Value::as_str)
        .and_then(normalize_sha256)
    else {
        return Err(ArtifactRejection {
            code: "missing_or_invalid_sha256",
            legacy: false,
        });
    };
    if let Some(release_sha) = entry.get("release_sha256").and_then(Value::as_str) {
        let Some(norm_release) = normalize_sha256(release_sha) else {
            return Err(ArtifactRejection {
                code: "checksum_mismatch",
                legacy: false,
            });
        };
        if norm_release != expected_sha256 {
            return Err(ArtifactRejection {
                code: "checksum_mismatch",
                legacy: false,
            });
        }
    }

    let Some((path, size)) = resolve_dist_artifact(dir, filename) else {
        return Err(ArtifactRejection {
            code: "missing_file",
            legacy: false,
        });
    };
    if size == 0 {
        return Err(ArtifactRejection {
            code: "empty_file",
            legacy: false,
        });
    }
    if let Some(declared_size) = entry.get("size").and_then(Value::as_u64) {
        if declared_size != size {
            return Err(ArtifactRejection {
                code: "size_mismatch",
                legacy: false,
            });
        }
    }
    if !validate_archive_magic(&path, inferred_format, size) {
        return Err(ArtifactRejection {
            code: "corrupt_archive_header",
            legacy: false,
        });
    }
    let Some(actual_sha256) = file_sha256_cached(&path, size) else {
        return Err(ArtifactRejection {
            code: "checksum_unreadable",
            legacy: false,
        });
    };
    if actual_sha256 != expected_sha256 {
        return Err(ArtifactRejection {
            code: "checksum_mismatch",
            legacy: false,
        });
    }

    let server_commit = entry
        .get("server_commit")
        .or_else(|| entry.get("git_sha"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let build_fingerprint = entry
        .get("build_fingerprint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    Ok(ValidatedArtifact {
        path,
        size,
        os,
        arch,
        format: inferred_format,
        sha256: expected_sha256,
        server_commit,
        build_fingerprint,
    })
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

pub(super) fn inspect_downloads(
    dir: &Path,
    os: &str,
    preferred_arch: &str,
    server_url: &str,
    server_version: &str,
) -> DownloadsInspection {
    if os.is_empty() {
        return DownloadsInspection {
            downloads: Vec::new(),
            rejected_downloads: Vec::new(),
            distribution_status: "unavailable",
        };
    }
    let preferred_arch = normalize_arch(preferred_arch).unwrap_or(preferred_arch);
    let manifest = load_desktop_dist_manifest(dir);
    let Some(artifacts) = manifest.get("artifacts").and_then(Value::as_object) else {
        return DownloadsInspection {
            downloads: Vec::new(),
            rejected_downloads: Vec::new(),
            distribution_status: "unavailable",
        };
    };
    let server_version = parse_semver(server_version);
    let mut selections = BTreeMap::new();
    let mut rejected = Vec::new();
    for (filename, entry) in artifacts {
        let Some(target) = entry["os"].as_str().and_then(normalize_os) else {
            continue;
        };
        if (os != "all" && target != os) || entry["kind"].as_str().unwrap_or("full") != "full" {
            continue;
        }
        let validated = match validate_manifest_artifact(dir, filename, entry) {
            Ok(v) => v,
            Err(rej) => {
                // Only report missing files if they weren't merely un-fetched optional mirrors,
                // while always surfacing quarantined legacy or integrity-failed artifacts.
                if rej.code != "missing_file" {
                    rejected.push(json!({
                        "os": target,
                        "filename": filename,
                        "version": entry["version"].as_str().unwrap_or_default(),
                        "source": entry["source"].as_str().unwrap_or("mirrored"),
                        "reason": rej.code,
                        "legacy": rej.legacy,
                    }));
                }
                continue;
            }
        };

        let version = entry["version"].as_str().unwrap_or_default();
        let parsed_version = parse_semver(version);
        let source = entry["source"].as_str().unwrap_or("mirrored");
        let fetched_at = entry["fetched_at"]
            .as_f64()
            .or_else(|| entry["built_at"].as_f64())
            .unwrap_or_default();
        let rank = (parsed_version, source == "built", fetched_at);
        let key = (validated.os, validated.arch, validated.format);
        if selections
            .get(&key)
            .is_some_and(|(current, _)| *current >= rank)
        {
            continue;
        }
        let mut row = json!({
            "os": validated.os,
            "arch": validated.arch,
            "label": entry["label"],
            "filename": filename,
            "url": format!("{server_url}/api/v4/desktop/download/{}", percent_encode_component(filename)),
            "hosted": "server",
            "version": version,
            "older_than_server": parsed_version.zip(server_version).is_some_and(|(asset, server)| asset < server),
            "size": validated.size,
            "source": source,
            "kind": "full",
            "runtime_kind": RUNTIME_KIND_RUST_NATIVE,
            "format": validated.format,
            "sha256": validated.sha256,
        });
        if let Some(commit) = validated.server_commit {
            row["server_commit"] = json!(commit);
        }
        if let Some(fp) = validated.build_fingerprint {
            row["build_fingerprint"] = json!(fp);
        }
        selections.insert(key, (rank, row));
    }
    let has_preferred = os != "all"
        && selections
            .keys()
            .any(|(_, arch, _)| *arch == preferred_arch);
    let downloads: Vec<Value> = selections
        .into_iter()
        .filter(|((_, arch, _), _)| !has_preferred || *arch == preferred_arch)
        .map(|(_, (_, row))| row)
        .collect();

    let distribution_status = if !downloads.is_empty() {
        if downloads
            .iter()
            .any(|row| row["older_than_server"] == false)
        {
            "ready"
        } else {
            "outdated"
        }
    } else if !rejected.is_empty() {
        if rejected.iter().any(|row| row["legacy"] == true) {
            "legacy_quarantined"
        } else {
            "invalid_artifacts"
        }
    } else {
        "unavailable"
    };

    DownloadsInspection {
        downloads,
        rejected_downloads: rejected,
        distribution_status,
    }
}

#[cfg(test)]
pub(super) fn downloads(
    dir: &Path,
    os: &str,
    preferred_arch: &str,
    server_url: &str,
    server_version: &str,
) -> Vec<Value> {
    inspect_downloads(dir, os, preferred_arch, server_url, server_version).downloads
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::guess_mime_type;
    use std::fs;

    fn sha256_of(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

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
    fn builder_sidecar_is_discovered_but_never_overrides_manifest_or_integrity_checks() {
        let dir = tempfile::tempdir().unwrap();
        let name = "Tofu-0.20.0-windows-x86_64.zip";
        let path = dir.path().join(name);
        let sidecar = dir.path().join(format!("{name}.attestation.json"));
        let bytes = b"PK\x03\x04zip-x64";
        let entry = json!({
            "filename": name, "os": "windows", "arch": "x86_64", "version": "0.20.0",
            "kind": "full", "source": "built", "runtime_kind": "rust-native", "format": "zip",
            "size": bytes.len(), "sha256": sha256_of(bytes), "server_commit": "abcdef123456",
            "build_fingerprint": "rust-native:0.20.0:abcdef123456:123456abcdef"
        });
        let inspect = || inspect_downloads(dir.path(), "windows", "", "", "0.20.0");
        fs::write(&path, bytes).unwrap();
        assert!(inspect().downloads.is_empty());
        fs::write(&sidecar, entry.to_string().replace(":123456abcdef", ":")).unwrap();
        assert!(inspect().downloads.is_empty());
        fs::write(&sidecar, entry.to_string()).unwrap();
        assert_eq!(inspect().downloads[0]["filename"], name);
        write_manifest(dir.path(), json!({}));
        assert_eq!(inspect().distribution_status, "ready");
        fs::write(&path, b"PK\x03\x04tampered").unwrap();
        assert_eq!(inspect().distribution_status, "invalid_artifacts");
        fs::write(&path, bytes).unwrap();
        let mut blocked = entry.clone();
        blocked["release_sha256"] = json!("0".repeat(64));
        write_manifest(dir.path(), json!({name: blocked}));
        assert_eq!(
            inspect().rejected_downloads[0]["reason"],
            "checksum_mismatch"
        );
        fs::write(dir.path().join("manifest.json"), "{").unwrap();
        assert!(inspect().downloads.is_empty());
        fs::remove_file(dir.path().join("manifest.json")).unwrap();
        fs::write(&sidecar, entry.to_string().replace("x86_64", "arm64")).unwrap();
        assert!(inspect().downloads.is_empty());
        #[cfg(unix)]
        {
            let other = dir.path().join("other.json");
            fs::write(&other, entry.to_string()).unwrap();
            fs::remove_file(&sidecar).unwrap();
            std::os::unix::fs::symlink(&other, &sidecar).unwrap();
            assert!(inspect().downloads.is_empty());
        }
    }

    #[test]
    fn downloads_accepts_attested_rust_native_zips_and_quarantines_legacy_exe() {
        let dir = tempfile::tempdir().unwrap();
        let x64_zip = "Tofu-0.20.0-windows-x86_64.zip";
        let arm_zip = "Tofu-0.20.0-windows-aarch64.zip";
        let legacy_exe = "Tofu-Setup-0.20.0-win64.exe";
        let x64_bytes = b"PK\x03\x04zip-x64".as_slice();
        let arm_bytes = b"PK\x03\x04zip-arm64".as_slice();
        let exe_bytes = b"MZ\x90\x00NullsoftInst-legacy".as_slice();
        for (name, bytes) in [
            (x64_zip, x64_bytes),
            (arm_zip, arm_bytes),
            (legacy_exe, exe_bytes),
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
                    "kind": "full",
                    "runtime_kind": "rust-native",
                    "format": "zip",
                    "size": x64_bytes.len(),
                    "sha256": sha256_of(x64_bytes),
                    "server_commit": "abcdef123456",
                    "build_fingerprint": "fp-win-x64"
                },
                arm_zip: {
                    "filename": arm_zip,
                    "os": "windows",
                    "arch": "aarch64",
                    "label": "Windows (ARM64) portable ZIP",
                    "version": "0.20.0",
                    "source": "built",
                    "kind": "full",
                    "runtime_kind": "rust-native",
                    "format": "zip",
                    "size": arm_bytes.len(),
                    "sha256": sha256_of(arm_bytes),
                    "server_commit": "abcdef123456"
                },
                legacy_exe: {
                    "filename": legacy_exe,
                    "os": "windows",
                    "arch": "amd64",
                    "label": "Windows installer",
                    "version": "0.20.0",
                    "source": "built",
                    "kind": "full",
                    "size": exe_bytes.len(),
                    "sha256": sha256_of(exe_bytes),
                    "git_sha": "1880948ba7768a67495ce621f5603ff2573113dc"
                }
            }),
        );

        let all = inspect_downloads(dir.path(), "all", "arm64", "", "0.20.0");
        assert_eq!(all.downloads.len(), 2);
        assert_eq!(all.rejected_downloads.len(), 1);
        // ARM64 visitor (via normalized arch or raw aarch64) gets the attested arm64 .zip.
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
            assert_eq!(rows[0]["runtime_kind"], "rust-native");
            assert_eq!(rows[0]["format"], "zip");
            assert_eq!(rows[0]["sha256"], sha256_of(arm_bytes));
            assert_eq!(
                rows[0]["url"],
                format!("https://home.example/api/v4/desktop/download/{arm_zip}")
            );
            assert_eq!(rows[0]["size"], arm_bytes.len());
            assert_eq!(rows[0]["older_than_server"], false);
        }

        // x86_64 visitor receives ONLY the attested portable .zip; legacy .exe is quarantined.
        let x64_inspection = inspect_downloads(
            dir.path(),
            "windows",
            "x86_64",
            "https://home.example",
            "0.20.0",
        );
        assert_eq!(x64_inspection.distribution_status, "ready");
        assert_eq!(x64_inspection.downloads.len(), 1);
        assert_eq!(x64_inspection.downloads[0]["filename"], x64_zip);
        assert_eq!(x64_inspection.downloads[0]["arch"], "x86_64");
        assert_eq!(x64_inspection.downloads[0]["format"], "zip");
        assert_eq!(x64_inspection.downloads[0]["runtime_kind"], "rust-native");
        assert_eq!(
            x64_inspection.downloads[0]["build_fingerprint"],
            "fp-win-x64"
        );
        assert_eq!(x64_inspection.downloads[0]["older_than_server"], false);
        assert_eq!(x64_inspection.rejected_downloads.len(), 1);
        assert_eq!(x64_inspection.rejected_downloads[0]["filename"], legacy_exe);
        assert_eq!(
            x64_inspection.rejected_downloads[0]["reason"],
            "legacy_pre_rust_installer"
        );
        assert_eq!(x64_inspection.rejected_downloads[0]["legacy"], true);

        // Unknown visitor arch receives ONLY the two attested Windows ZIPs (never the legacy .exe).
        let all_rows = downloads(dir.path(), "windows", "", "https://home.example", "0.20.0");
        assert_eq!(all_rows.len(), 2);
        assert_eq!(all_rows[0]["arch"], "arm64");
        assert_eq!(all_rows[0]["filename"], arm_zip);
        assert_eq!(all_rows[1]["arch"], "x86_64");
        assert_eq!(all_rows[1]["filename"], x64_zip);

        // Download MIME types serve portable Windows zips as application/zip.
        assert_eq!(guess_mime_type(x64_zip), "application/zip");
        assert_eq!(guess_mime_type(arm_zip), "application/zip");
    }

    #[test]
    fn unattested_pre_rust_0_19_4_exe_is_quarantined_never_advertised_as_current() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_exe = "Tofu-Setup-0.19.4-win64.exe";
        let exe_bytes = b"MZ\x90\x00NullsoftInst-2026-11-26";
        fs::write(dir.path().join(legacy_exe), exe_bytes).unwrap();
        write_manifest(
            dir.path(),
            json!({
                legacy_exe: {
                    "os": "windows",
                    "arch": "x86_64",
                    "label": "Windows installer",
                    "filename": legacy_exe,
                    "size": exe_bytes.len(),
                    "sha256": sha256_of(exe_bytes),
                    "source": "built",
                    "version": "0.19.4",
                    "kind": "full",
                    "fetched_at": 1795696535.5,
                    "git_sha": "1880948ba7768a67495ce621f5603ff2573113dc"
                }
            }),
        );

        let inspected = inspect_downloads(
            dir.path(),
            "windows",
            "x86_64",
            "http://localhost:15000",
            "0.19.4",
        );
        assert!(inspected.downloads.is_empty());
        assert_eq!(inspected.distribution_status, "legacy_quarantined");
        assert_eq!(inspected.rejected_downloads.len(), 1);
        assert_eq!(inspected.rejected_downloads[0]["filename"], legacy_exe);
        assert_eq!(
            inspected.rejected_downloads[0]["reason"],
            "legacy_pre_rust_installer"
        );
    }

    #[test]
    fn tampered_sha256_or_bad_zip_magic_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let bad_sha = "Tofu-0.19.4-windows-x86_64.zip";
        let bad_magic = "Tofu-0.19.4-windows-aarch64.zip";
        let good_zip_bytes = b"PK\x03\x04valid-zip-header";
        let html_bytes = b"<html>404 not a zip</html>";
        fs::write(dir.path().join(bad_sha), good_zip_bytes).unwrap();
        fs::write(dir.path().join(bad_magic), html_bytes).unwrap();
        write_manifest(
            dir.path(),
            json!({
                bad_sha: {
                    "filename": bad_sha,
                    "os": "windows",
                    "arch": "x86_64",
                    "label": "Windows (x64) portable ZIP",
                    "version": "0.19.4",
                    "source": "built",
                    "kind": "full",
                    "runtime_kind": "rust-native",
                    "format": "zip",
                    "size": good_zip_bytes.len(),
                    "sha256": "0".repeat(64)
                },
                bad_magic: {
                    "filename": bad_magic,
                    "os": "windows",
                    "arch": "aarch64",
                    "label": "Windows (ARM64) portable ZIP",
                    "version": "0.19.4",
                    "source": "built",
                    "kind": "full",
                    "runtime_kind": "rust-native",
                    "format": "zip",
                    "size": html_bytes.len(),
                    "sha256": sha256_of(html_bytes)
                }
            }),
        );

        let inspected =
            inspect_downloads(dir.path(), "windows", "", "https://home.example", "0.19.4");
        assert!(inspected.downloads.is_empty());
        assert_eq!(inspected.distribution_status, "invalid_artifacts");
        let reasons: BTreeMap<&str, &str> = inspected
            .rejected_downloads
            .iter()
            .filter_map(|row| Some((row["filename"].as_str()?, row["reason"].as_str()?)))
            .collect();
        assert_eq!(reasons.get(bad_sha), Some(&"checksum_mismatch"));
        assert_eq!(reasons.get(bad_magic), Some(&"corrupt_archive_header"));
    }

    #[test]
    fn downloads_ranks_newer_zip_over_older_zip_for_same_normalized_arch() {
        let dir = tempfile::tempdir().unwrap();
        let older = "Tofu-0.19.9-windows-arm64.zip";
        let newer = "Tofu-0.20.0-windows-aarch64.zip";
        let old_bytes = b"PK\x03\x04old";
        let new_bytes = b"PK\x03\x04new";
        fs::write(dir.path().join(older), old_bytes).unwrap();
        fs::write(dir.path().join(newer), new_bytes).unwrap();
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
                    "kind": "full",
                    "runtime_kind": "rust-native",
                    "format": "zip",
                    "sha256": sha256_of(old_bytes)
                },
                newer: {
                    "filename": newer,
                    "os": "windows",
                    "arch": "aarch64",
                    "label": "Windows ARM64",
                    "version": "0.20.0",
                    "source": "mirrored",
                    "kind": "full",
                    "runtime_kind": "rust-native",
                    "format": "zip",
                    "sha256": sha256_of(new_bytes)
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

    #[test]
    fn builder_attestation_rejects_symlink_and_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let name = "Tofu-0.20.0-windows-x86_64.zip";
        let sidecar = dir.path().join(format!("{name}.attestation.json"));
        let entry = json!({
            "filename": name, "os": "windows", "arch": "x86_64", "version": "0.20.0",
            "kind": "full", "source": "built", "runtime_kind": "rust-native", "format": "zip",
            "size": 12, "sha256": sha256_of(b"PK\x03\x04zip-x64!"), "server_commit": "abcdef123456",
            "build_fingerprint": "rust-native:0.20.0:abcdef123456:123456abcdef"
        })
        .to_string();

        #[cfg(unix)]
        {
            let target = dir.path().join("other-attestation.json");
            fs::write(&target, &entry).unwrap();
            std::os::unix::fs::symlink(&target, &sidecar).unwrap();
            assert!(builder_attestation(&sidecar, name).is_none());
            fs::remove_file(&sidecar).unwrap();
        }

        let mut oversized = " ".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES);
        oversized.push_str(&entry);
        fs::write(&sidecar, oversized).unwrap();
        assert!(builder_attestation(&sidecar, name).is_none());
    }
}
