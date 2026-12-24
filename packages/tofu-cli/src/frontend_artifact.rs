//! Native validation of the published Vite artifact and its authoring digest.
//!
//! Replaces `packages/tofu-xtask/src`: the lifecycle preflight must
//! reject a missing, incomplete or stale graph before replacing a serving
//! process, without a Python interpreter. The graph rules mirror
//! `scripts/vite_asset_manifest.mjs` and the authoring digest mirrors
//! `readViteAuthoringDigest` in `scripts/build_frontend.mjs`, which stamps the
//! digest onto the main manifest entry.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path};

pub const INPUTS_RELATIVE: &str = "frontend/authoring-inputs.json";
pub const LIVE_DIR: &str = "static/vite";
const AUTHORING_PREFIX: &[u8] = b"tofu-vite-authoring-v1\0";
const DIGEST_FIELD: &str = "tofuAuthoringSha256";

struct Authoring {
    config_paths: Vec<String>,
    suffixes: BTreeSet<String>,
    required_entries: Vec<String>,
    main_entry: String,
}

fn load(root: &Path) -> Result<Authoring, String> {
    let path = tofu_manager::win32::join_posix_rel(root, INPUTS_RELATIVE);
    let text = fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let document: Value =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    let config_paths = document
        .get("configPaths")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{}: configPaths must be an array", path.display()))?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let suffixes = document
        .get("sourceSuffixes")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{}: sourceSuffixes must be an array", path.display()))?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_ascii_lowercase)
        .collect();
    let entries = document
        .get("entries")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{}: entries must be an object", path.display()))?;
    let required_entries = entries
        .values()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let main_entry = entries
        .get("main")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{}: entries.main is missing", path.display()))?
        .to_owned();
    Ok(Authoring {
        config_paths,
        suffixes,
        required_entries,
        main_entry,
    })
}

/// Validate the live graph and, when requested, that it matches the current
/// authoring inputs. `require_fresh` is the lifecycle rule; runtime recovery
/// may accept a complete published graph whose sources moved on. Packaged
/// release bundles ship only the built `static/vite/` graph without authoring
/// sources (`frontend/authoring-inputs.json` absent), in which case every
/// entry and asset referenced by `manifest.json` is still validated strictly.
pub fn validate(root: &Path, require_fresh: bool) -> Result<(), String> {
    let root = tofu_manager::win32::normalize_path(root.to_path_buf());
    let live = tofu_manager::win32::join_posix_rel(&root, LIVE_DIR);
    let manifest_path = live.join("manifest.json");
    let manifest: Value = serde_json::from_str(
        &fs::read_to_string(&manifest_path)
            .map_err(|error| format!("{}: {error}", manifest_path.display()))?,
    )
    .map_err(|error| format!("{}: {error}", manifest_path.display()))?;
    let rows = manifest
        .as_object()
        .ok_or_else(|| "Vite manifest root must be an object".to_owned())?;
    if rows.is_empty() {
        return Err("Vite manifest has no entries".to_owned());
    }

    let authoring_exists = tofu_manager::win32::join_posix_rel(&root, INPUTS_RELATIVE).is_file();
    if !authoring_exists {
        let mut seen = BTreeSet::new();
        for key in rows.keys() {
            visit(rows, key, &live, &mut seen)?;
        }
        return Ok(());
    }

    let authoring = load(&root)?;
    let mut seen = BTreeSet::new();
    for entry in &authoring.required_entries {
        let row = rows
            .get(entry)
            .and_then(Value::as_object)
            .ok_or_else(|| format!("Vite manifest has no entry: {entry}"))?;
        if row.get("isEntry").and_then(Value::as_bool) != Some(true) {
            return Err(format!("Vite manifest has no entry: {entry}"));
        }
        visit(rows, entry, &live, &mut seen)?;
    }
    // URL workers and other declared assets also belong to the complete graph.
    for key in rows.keys() {
        visit(rows, key, &live, &mut seen)?;
    }

    if require_fresh {
        let digest = authoring_digest(&root)?;
        let recorded = rows
            .get(&authoring.main_entry)
            .and_then(|row| row.get(DIGEST_FIELD))
            .and_then(Value::as_str)
            .unwrap_or("");
        if recorded != digest {
            return Err(format!(
                "Vite artifact is stale: published authoring digest {recorded:?} != current {digest:?}"
            ));
        }
    }
    Ok(())
}

fn visit(
    rows: &Map<String, Value>,
    key: &str,
    live: &Path,
    seen: &mut BTreeSet<String>,
) -> Result<(), String> {
    if !seen.insert(key.to_owned()) {
        return Ok(());
    }
    let row = rows
        .get(key)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("Vite manifest reference is missing: {key}"))?;
    if let Some(file) = row.get("file").and_then(Value::as_str) {
        require_asset(live, file)?;
    }
    for field in ["css", "assets"] {
        let Some(values) = row.get(field) else {
            continue;
        };
        let values = values
            .as_array()
            .ok_or_else(|| format!("Vite manifest {field} must be an array: {key}"))?;
        for value in values {
            let asset = value
                .as_str()
                .ok_or_else(|| format!("Vite manifest {field} must be strings: {key}"))?;
            require_asset(live, asset)?;
        }
    }
    for field in ["imports", "dynamicImports"] {
        let Some(values) = row.get(field) else {
            continue;
        };
        let values = values
            .as_array()
            .ok_or_else(|| format!("Vite manifest {field} must be an array: {key}"))?;
        for value in values {
            let reference = value
                .as_str()
                .ok_or_else(|| format!("Vite manifest {field} must be strings: {key}"))?;
            visit(rows, reference, live, seen)?;
        }
    }
    Ok(())
}

fn require_asset(live: &Path, value: &str) -> Result<(), String> {
    if !value.starts_with("assets/")
        || value.contains('\\')
        || Path::new(value)
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return Err(format!("Unsafe Vite asset path: {value}"));
    }
    let path = tofu_manager::win32::join_posix_rel(live, value);
    if !path.is_file() {
        return Err(format!("Vite asset is not a file: {value}"));
    }
    Ok(())
}

/// The deterministic digest of every build input, with the same framing as
/// `readViteAuthoringDigest`.
pub fn authoring_digest(root: &Path) -> Result<String, String> {
    let root = tofu_manager::win32::normalize_path(root.to_path_buf());
    let authoring = load(&root)?;
    let mut inputs: Vec<String> = authoring
        .config_paths
        .iter()
        .filter(|relative| tofu_manager::win32::join_posix_rel(&root, relative).is_file())
        .cloned()
        .collect();
    collect_sources(
        &tofu_manager::win32::join_posix_rel(&root, "frontend/src"),
        "frontend/src",
        &authoring.suffixes,
        &mut inputs,
    )?;
    inputs.sort();
    let mut digest = Sha256::new();
    digest.update(AUTHORING_PREFIX);
    for relative in inputs {
        let path = tofu_manager::win32::join_posix_rel(&root, &relative);
        let bytes = fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        digest.update(relative.as_bytes());
        digest.update([0]);
        digest.update(bytes);
        digest.update([0]);
    }
    Ok(hex::encode(digest.finalize()))
}

fn collect_sources(
    directory: &Path,
    prefix: &str,
    suffixes: &BTreeSet<String>,
    output: &mut Vec<String>,
) -> Result<(), String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("{}: {error}", directory.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", directory.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let relative = format!("{prefix}/{name}");
        let file_type = entry
            .file_type()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if file_type.is_dir() {
            collect_sources(&path, &relative, suffixes, output)?;
        } else if file_type.is_file() {
            let suffix = Path::new(&name)
                .extension()
                .map(|value| format!(".{}", value.to_string_lossy().to_ascii_lowercase()))
                .unwrap_or_default();
            if suffixes.contains(&suffix) && !is_test_source(&name) {
                output.push(relative);
            }
        }
    }
    Ok(())
}

/// Test and spec files never enter the Vite module graph. Excluding them from
/// the authoring digest keeps test-only commits from forcing a full rebuild.
fn is_test_source(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains(".test.") || lower.contains(".spec.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sources_do_not_invalidate_the_vite_graph() {
        let root = std::env::temp_dir().join(format!(
            "tofu-frontend-artifact-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("frontend/src")).unwrap();
        fs::write(
            root.join(INPUTS_RELATIVE),
            r#"{"configPaths":[],"sourceSuffixes":[".ts"],"entries":{"main":"frontend/src/main.ts"}}"#,
        )
        .unwrap();
        fs::write(root.join("frontend/src/main.ts"), "export {};\n").unwrap();
        fs::write(root.join("frontend/src/main.test.ts"), "test\n").unwrap();
        let before = authoring_digest(&root).unwrap();
        fs::write(root.join("frontend/src/main.test.ts"), "changed test\n").unwrap();
        assert_eq!(authoring_digest(&root).unwrap(), before);
        fs::write(
            root.join("frontend/src/main.ts"),
            "export const value = 1;\n",
        )
        .unwrap();
        assert_ne!(authoring_digest(&root).unwrap(), before);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_authoring_digest_frames_paths_and_contents() {
        let root = std::env::temp_dir().join(format!(
            "tofu-frontend-artifact-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("frontend/src/nested")).unwrap();
        fs::write(
            root.join(INPUTS_RELATIVE),
            r#"{"configPaths":["package.json","missing.json"],"sourceSuffixes":[".ts"],"entries":{"main":"frontend/src/main.ts"}}"#,
        )
        .unwrap();
        fs::write(root.join("package.json"), "{}").unwrap();
        fs::write(root.join("frontend/src/main.ts"), "export {};\n").unwrap();
        fs::write(root.join("frontend/src/nested/ignored.css"), "x").unwrap();
        // sha256("tofu-vite-authoring-v1\0" + "frontend/src/main.ts\0export {};\n\0"
        //        + "package.json\0{}\0"), sorted by path.
        let expected = "e0fdcf6c1b471d72276437f6706c0415d0af22f4bde3693db542850197da25c6";
        assert_eq!(authoring_digest(&root).unwrap(), expected);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn packaged_bundle_validation_checks_assets_without_authoring_inputs() {
        let root = std::env::temp_dir().join(format!(
            "tofu-frontend-packaged-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let assets = root.join("static").join("vite").join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("main-123.js"), "console.log('ok');\n").unwrap();
        fs::write(assets.join("main-123.css"), "body{}\n").unwrap();
        fs::write(
            root.join("static").join("vite").join("manifest.json"),
            r#"{"frontend/src/main.ts":{"file":"assets/main-123.js","css":["assets/main-123.css"],"isEntry":true}}"#,
        )
        .unwrap();
        validate(&root, true).expect("complete packaged Vite graph must pass");
        fs::remove_file(assets.join("main-123.css")).unwrap();
        let err = validate(&root, false).expect_err("missing CSS asset must fail");
        assert!(err.contains("assets/main-123.css"), "unexpected err: {err}");
        fs::remove_dir_all(&root).unwrap();
    }
}
