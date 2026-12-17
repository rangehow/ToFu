//! Loader and validator for the project-level declarative delivery manifest
//! (`tofu.delivery.json`), backed by the single-authority contract generated
//! from `contracts/delivery_manifest_v1.schema.json`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tofu_contracts::generated_delivery_manifest::{
    DeliveryManifestV1, PostLandPolicy, CONTRACT_ID, MANIFEST_FILENAME, SCHEMA_VERSION,
};
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

use crate::error::{ProjectError, ProjectResult};
use crate::git_landing_engine::cl_git;

/// Resolve the manifest path for `checkout` (`explicit` if given, otherwise
/// `<checkout>/tofu.delivery.json`).
pub fn resolve_manifest_path(checkout: &Path, explicit: Option<&Path>) -> PathBuf {
    match explicit {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => checkout.join(path),
        None => checkout.join(MANIFEST_FILENAME),
    }
}

/// Parse and strictly validate a `DeliveryManifestV1` JSON document.
pub fn parse_and_validate_manifest(
    raw: &str,
    source_label: &str,
) -> ProjectResult<DeliveryManifestV1> {
    let manifest: DeliveryManifestV1 = serde_json::from_str(raw).map_err(|err| {
        ProjectError::value(format!("invalid delivery manifest {source_label}: {err}"))
    })?;
    validate_manifest(&manifest, source_label)?;
    Ok(manifest)
}

/// Validate semantic invariants of a parsed `DeliveryManifestV1`.
pub fn validate_manifest(manifest: &DeliveryManifestV1, source_label: &str) -> ProjectResult<()> {
    if manifest.schema_version != SCHEMA_VERSION {
        return Err(ProjectError::value(format!(
            "invalid delivery manifest {source_label}: schemaVersion must be {SCHEMA_VERSION}, got {}",
            manifest.schema_version
        )));
    }
    let land_branch = manifest.land_branch.trim();
    if land_branch.is_empty()
        || land_branch != manifest.land_branch
        || land_branch.len() > 256
        || land_branch.starts_with('-')
        || land_branch.chars().any(char::is_whitespace)
    {
        return Err(ProjectError::value(format!(
            "invalid delivery manifest {source_label}: landBranch {:?} is not a valid branch name",
            manifest.land_branch
        )));
    }
    for (idx, cmd) in manifest.generators.iter().enumerate() {
        if cmd.trim().is_empty() {
            return Err(ProjectError::value(format!(
                "invalid delivery manifest {source_label}: generators[{idx}] must not be blank"
            )));
        }
    }
    for (idx, probe) in manifest.probes.iter().enumerate() {
        if probe.trim().is_empty() {
            return Err(ProjectError::value(format!(
                "invalid delivery manifest {source_label}: probes[{idx}] must not be blank"
            )));
        }
    }
    for (field_name, value) in [
        ("verifyCmd", &manifest.verify_cmd),
        ("shipCmd", &manifest.ship_cmd),
        ("toolRebuildCmd", &manifest.tool_rebuild_cmd),
        ("resolverHook", &manifest.resolver_hook),
    ] {
        if let Some(cmd) = value {
            if cmd.trim().is_empty() {
                return Err(ProjectError::value(format!(
                    "invalid delivery manifest {source_label}: {field_name} must be null or a non-empty command"
                )));
            }
        }
    }
    if manifest.post_land_policy == PostLandPolicy::CoalescedShip && manifest.ship_cmd.is_none() {
        return Err(ProjectError::value(format!(
            "invalid delivery manifest {source_label}: postLandPolicy 'coalesced_ship' requires a non-empty shipCmd"
        )));
    }
    Ok(())
}

/// Load and validate `tofu.delivery.json` (or `explicit_path`) for `checkout`.
/// Also validates `landBranch` via `git check-ref-format` when `checkout` is a
/// Git repository.
pub fn load_manifest(
    checkout: &Path,
    explicit_path: Option<&Path>,
    env: &HashMap<String, String>,
) -> ProjectResult<(DeliveryManifestV1, PathBuf)> {
    let path = resolve_manifest_path(checkout, explicit_path);
    let bytes = crate::fs_compat::read_regular_nofollow_bounded(&path, MAX_PAYLOAD_BYTES as u64)
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ProjectError::not_found(format!(
                    "delivery manifest not found at {} (create {} or pass --manifest)",
                    path.display(),
                    MANIFEST_FILENAME
                ))
            } else {
                ProjectError::os(format!(
                    "cannot read delivery manifest {}: {err}",
                    path.display()
                ))
            }
        })?;
    let raw = String::from_utf8(bytes).map_err(|err| {
        ProjectError::os(format!(
            "cannot read delivery manifest {}: {err}",
            path.display()
        ))
    })?;
    let label = path.to_string_lossy().into_owned();
    let manifest = parse_and_validate_manifest(&raw, &label)?;
    let branch_ref = format!("refs/heads/{}", manifest.land_branch);
    if checkout.join(".git").exists() {
        cl_git(
            checkout,
            &["check-ref-format", &branch_ref],
            env,
            &[],
            None,
            true,
        )
        .map_err(|_| {
            ProjectError::value(format!(
                "invalid delivery manifest {label}: landBranch {:?} fails git check-ref-format",
                manifest.land_branch
            ))
        })?;
    }
    Ok((manifest, path))
}

/// CLI validation report for `tofu-project-cli validate-delivery-manifest`.
pub fn validate_manifest_report(
    checkout: &Path,
    explicit_path: Option<&Path>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let (manifest, path) = load_manifest(checkout, explicit_path, env)?;
    Ok(json!({
        "ok": true,
        "contractId": CONTRACT_ID,
        "manifestPath": path,
        "manifest": manifest,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir_guard::TempDirGuard;
    use std::fs;

    fn sample_manifest_json() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "landBranch": "main",
            "generators": [],
            "verifyCmd": "true",
            "shipCmd": "true",
            "postLandPolicy": "coalesced_ship",
            "cleanupWorktree": true,
            "probes": []
        }))
        .expect("serialize sample manifest")
    }

    #[test]
    fn load_manifest_accepts_valid_and_rejects_oversized() {
        let dir = TempDirGuard::new("tofu-dm-size-").expect("tempdir");
        let manifest_path = dir.path().join(MANIFEST_FILENAME);
        let valid = sample_manifest_json();
        fs::write(&manifest_path, &valid).expect("write valid manifest");

        let (loaded, resolved) =
            load_manifest(dir.path(), None, &HashMap::new()).expect("load valid manifest");
        assert_eq!(loaded.land_branch, "main");
        assert_eq!(resolved, manifest_path);

        let mut oversized = valid;
        oversized.resize(MAX_PAYLOAD_BYTES + 1, b' ');
        fs::write(&manifest_path, &oversized).expect("write oversized manifest");
        let err = load_manifest(dir.path(), None, &HashMap::new())
            .expect_err("oversized manifest must be rejected");
        assert!(
            err.to_string().contains("exceeds maximum size"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_manifest_rejects_symlink() {
        let dir = TempDirGuard::new("tofu-dm-sym-").expect("tempdir");
        let target = dir.path().join("real.json");
        fs::write(&target, sample_manifest_json()).expect("write target");
        std::os::unix::fs::symlink(&target, dir.path().join(MANIFEST_FILENAME)).expect("symlink");
        assert!(
            load_manifest(dir.path(), None, &HashMap::new()).is_err(),
            "symlinked manifest must be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_manifest_rejects_fifo_without_blocking() {
        let dir = TempDirGuard::new("tofu-dm-fifo-").expect("tempdir");
        crate::fs_compat::make_fifo(&dir.path().join(MANIFEST_FILENAME));
        assert!(
            load_manifest(dir.path(), None, &HashMap::new()).is_err(),
            "FIFO manifest must be rejected without blocking"
        );
    }
}
