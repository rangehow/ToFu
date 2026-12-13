//! "Which frontend am I being served?" — answered by the process itself.
//!
//! Responsibility: measure the Vite graph this process renders the shell from,
//! compare it with the graph the release was *deployed* with, and project one
//! `frontend` document into `/api/health` (liveness) and `/api/ready`
//! (application readiness). Entry points: [`health`], [`expectation`].
//!
//! Why this module exists: `scripts/deploy_local.sh` proves the bundle a deploy
//! measures (`35cb0564a`), and it does that by asking the live server for
//! `static/vite/manifest.json` *after* the restart. Between deploys nothing
//! measured the served graph at all. `routes/pages.rs` deliberately falls back
//! to `static/vite/previous-manifest.json` when the published manifest cannot
//! be used, so a host whose bundle was deleted kept answering `HTTP 200` and
//! `/api/ready ready:true` while rendering a months-old graph: the surface said
//! fine while the real thing was missing (measured on the live host 2026-12-13:
//! manifest absent, HTTP 200, `ready:true`, a Dec-12 bundle on the wire).
//!
//! Two rules follow, and both are enforced here rather than in a script:
//!
//! * a fallback is a *degradation*, so it names itself: `state`, `code`,
//!   `fallback`, the digest actually in use and the digest the release was
//!   deployed with are all on the wire, and `/api/ready` stops claiming the
//!   built application is what it answers with;
//! * the document carries two verdicts because they answer two questions.
//!   `ready` is the lifecycle's: does the graph this release published render
//!   the shell? `degraded` is the audit's: is what renders exactly the bundle the
//!   deploy verified? A rebuild that no deploy recorded fails only the second
//!   (digest drift, named `frontend-bundle-mismatch`) — bouncing a process that
//!   serves a real published graph repairs nothing — while a fallback or a
//!   missing graph fails both;
//! * the fallback itself keeps working. This module measures what the renderer
//!   does (it calls the same `build_vite_asset_tags_from_manifest` the shell
//!   renderer calls) instead of forbidding it, so a checkout is never left with
//!   no UI at all — it is left with a UI that says what it is.
//!
//! The expected digest comes from the deploy receipt the publisher wrote inside
//! the slot it published (`data/releases/<sha256>/deploy-receipt.json`,
//! `frontend.manifestSha256`; see `scripts/deploy_receipt.sh` and
//! `tofu-manager::deploy_receipt`). No hand-edited pin exists: when no receipt
//! named a bundle, `expectedSource` says `unrecorded` and the document reports
//! the digest it did serve instead of inventing a comparison.

use crate::routes::pages::{build_vite_asset_tags_from_manifest, resolve_vite_entry_key};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;
use tofu_bytes_util::sha256_hex;

/// Document schema, so a reader can pin what it parses.
pub const SCHEMA: &str = "tofu.frontend-served/v1";

const STATIC: &str = "static";
const VITE: &str = "vite";
/// The published graph the shell should render from.
const MANIFEST: &str = "manifest.json";
/// The graph the renderer falls back to when the published one is unusable.
const FALLBACK_MANIFEST: &str = "previous-manifest.json";
/// Slot receipt written by `scripts/deploy_local.sh`; `current` is the slot the
/// running release was published as.
const RECEIPT_RELATIVE: &str = "data/releases/current/deploy-receipt.json";

/// Nothing is wrong: the published graph is what renders the shell.
pub const STATE_READY: &str = "ready";
/// The published graph is unusable and the shell renders an older one.
pub const STATE_FALLBACK: &str = "fallback";
/// The published graph renders, but it is not the graph the release shipped.
pub const STATE_MISMATCH: &str = "mismatch";
/// No graph renders the shell at all.
pub const STATE_UNAVAILABLE: &str = "unavailable";

/// Names shared with the deploy gate's refusals (`scripts/deploy_local.sh`
/// exits 27/28/30 for the same three conditions), so a `/api/health` reading
/// and a deploy log speak one vocabulary.
pub const CODE_MISSING: &str = "frontend-bundle-missing";
pub const CODE_MALFORMED: &str = "frontend-bundle-malformed";
pub const CODE_MISMATCH: &str = "frontend-bundle-mismatch";

const EXPECTED_SOURCE_RECEIPT: &str = "deploy-receipt";
const EXPECTED_SOURCE_UNRECORDED: &str = "unrecorded";

/// The frontend graph the release was deployed with, as recorded by the deploy.
#[derive(Clone, Debug)]
pub struct Expectation {
    /// Digest of the published manifest, when a deploy recorded one.
    pub sha256: Option<String>,
    /// `deploy-receipt` or `unrecorded`.
    pub source: &'static str,
    /// Why there is no expectation, empty when there is one.
    pub detail: String,
}

impl Expectation {
    fn unrecorded(detail: String) -> Self {
        Self {
            sha256: None,
            source: EXPECTED_SOURCE_UNRECORDED,
            detail,
        }
    }
}

/// Read the deployment's expectation for this checkout: the deploy receipt in
/// the release slot `current` points at.
pub fn expectation(project_root: &Path) -> Expectation {
    let relative = Path::new(RECEIPT_RELATIVE);
    expectation_from_receipt(&project_root.join(relative), relative)
}

/// Read one receipt document. `label` is the path to quote in diagnostics, so a
/// degraded answer names the file it looked for instead of a resolved absolute.
pub fn expectation_from_receipt(receipt: &Path, label: &Path) -> Expectation {
    let text = match std::fs::read_to_string(receipt) {
        Ok(text) => text,
        Err(error) => {
            return Expectation::unrecorded(format!(
                "{}: {error} (no deploy recorded the frontend bundle this release ships)",
                label.display()
            ))
        }
    };
    let doc: Value = match serde_json::from_str(&text) {
        Ok(doc) => doc,
        Err(error) => {
            return Expectation::unrecorded(format!(
                "{}: unreadable deploy receipt: {error}",
                label.display()
            ))
        }
    };
    // `frontend.manifestSha256` is the publisher's measurement of the graph it
    // installed; `liveFrontendManifestSha256` is the post-restart measurement,
    // which is the same digest when the restart gate passed. Read the publisher's
    // field first so the expectation is the deployed bundle, not a later reading.
    for value in [
        doc.pointer("/frontend/manifestSha256"),
        doc.get("liveFrontendManifestSha256"),
    ] {
        if let Some(digest) = value.and_then(Value::as_str).and_then(normalize_digest) {
            return Expectation {
                sha256: Some(digest),
                source: EXPECTED_SOURCE_RECEIPT,
                detail: String::new(),
            };
        }
    }
    for artifact in doc
        .pointer("/build/artifacts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        if artifact.get("role").and_then(Value::as_str) != Some("frontend") {
            continue;
        }
        if let Some(digest) = artifact
            .get("manifestSha256")
            .and_then(Value::as_str)
            .and_then(normalize_digest)
        {
            return Expectation {
                sha256: Some(digest),
                source: EXPECTED_SOURCE_RECEIPT,
                detail: String::new(),
            };
        }
    }
    Expectation::unrecorded(format!(
        "{}: the receipt records no frontend manifest digest (looked for frontend.manifestSha256, liveFrontendManifestSha256 and build.artifacts[role=frontend].manifestSha256)",
        label.display()
    ))
}

fn normalize_digest(value: &str) -> Option<String> {
    let digest = value.trim().to_ascii_lowercase();
    if digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(digest)
    } else {
        None
    }
}

/// What the renderer actually did, independent of any expectation.
#[derive(Clone, Debug)]
struct Measured {
    state: &'static str,
    code: &'static str,
    /// Digest of the manifest file the shell rendered from.
    manifest_sha256: Option<String>,
    /// The fallback manifest, when the shell rendered from it.
    served_manifest: Option<PathBuf>,
    entry_chunk: Option<String>,
    primary_error: String,
}

fn stat_signature(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

type MeasurementCache = HashMap<
    (PathBuf, String),
    (
        (Option<(SystemTime, u64)>, Option<(SystemTime, u64)>),
        Measured,
    ),
>;

fn measurement_cache() -> &'static Mutex<MeasurementCache> {
    static CACHE: OnceLock<Mutex<MeasurementCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Measure the served graph the way the renderer does — through
/// [`build_vite_asset_tags_from_manifest`] — and report which file it used.
///
/// The answer is memoised on the `(mtime, length)` of both candidate manifests:
/// `/api/health` is probed every few seconds, and a full graph validation stats
/// every referenced asset. A rewrite always changes one of those two numbers
/// (the publisher writes a temp file and renames it), so a stale answer cannot
/// outlive the bytes it describes.
fn measure(project_root: &Path) -> Measured {
    let vite_dir = project_root.join(STATIC).join(VITE);
    let entry_key = resolve_vite_entry_key(project_root, "main");
    let primary = vite_dir.join(MANIFEST);
    let fallback = vite_dir.join(FALLBACK_MANIFEST);
    let signature = (stat_signature(&primary), stat_signature(&fallback));

    let cache_key = (vite_dir.clone(), entry_key.clone());
    if let Ok(cache) = measurement_cache().lock() {
        if let Some((cached, measured)) = cache.get(&cache_key) {
            if *cached == signature {
                return measured.clone();
            }
        }
    }

    let measured = measure_uncached(&vite_dir, &primary, &fallback, &entry_key);
    if let Ok(mut cache) = measurement_cache().lock() {
        cache.insert(cache_key, (signature, measured.clone()));
    }
    measured
}

fn measure_uncached(vite_dir: &Path, primary: &Path, fallback: &Path, entry_key: &str) -> Measured {
    let primary_result = build_vite_asset_tags_from_manifest(vite_dir, primary, entry_key);
    if primary_result.is_ok() {
        let (manifest_sha256, entry_chunk) = describe(vite_dir, primary, entry_key);
        return Measured {
            state: STATE_READY,
            code: "",
            manifest_sha256,
            served_manifest: None,
            entry_chunk,
            primary_error: String::new(),
        };
    }
    let primary_error = primary_result
        .err()
        .unwrap_or_else(|| format!("{} is unusable", primary.display()));
    let missing = !primary.is_file();
    if fallback.is_file()
        && build_vite_asset_tags_from_manifest(vite_dir, fallback, entry_key).is_ok()
    {
        let (manifest_sha256, entry_chunk) = describe(vite_dir, fallback, entry_key);
        return Measured {
            state: STATE_FALLBACK,
            code: if missing {
                CODE_MISSING
            } else {
                CODE_MALFORMED
            },
            manifest_sha256,
            served_manifest: Some(fallback.to_path_buf()),
            entry_chunk,
            primary_error,
        };
    }
    Measured {
        state: STATE_UNAVAILABLE,
        code: if missing {
            CODE_MISSING
        } else {
            CODE_MALFORMED
        },
        manifest_sha256: None,
        served_manifest: None,
        entry_chunk: None,
        primary_error,
    }
}

/// Digest the manifest file and the entry chunk it names. Both are read from the
/// same file the renderer just validated; a read failure here leaves the digest
/// absent rather than guessing one.
fn describe(
    vite_dir: &Path,
    manifest_path: &Path,
    entry_key: &str,
) -> (Option<String>, Option<String>) {
    let Ok(bytes) = std::fs::read(manifest_path) else {
        return (None, None);
    };
    let digest = sha256_hex(&bytes);
    let entry_chunk = serde_json::from_slice::<serde_json::Map<String, Value>>(&bytes)
        .ok()
        .and_then(|manifest| {
            manifest
                .get(entry_key)
                .and_then(|row| row.get("file"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|file| vite_dir.join(file).is_file());
    (Some(digest), entry_chunk)
}

/// The `frontend` document `/api/health` and `/api/ready` publish.
pub fn health(project_root: &Path) -> Value {
    let expected = expectation(project_root);
    let measured = measure(project_root);
    let served_root = project_root.join(STATIC).join(VITE);
    let manifest_path = served_root.join(MANIFEST);

    // A published graph that renders is only "the deployed bundle" when the
    // deploy said so. When it does not render at all, the more specific finding
    // is why (missing/malformed) — the digest comparison still appears in
    // `detail`, and the served manifest is named separately.
    let mismatch = measured.state == STATE_READY
        && matches!(
            (&expected.sha256, &measured.manifest_sha256),
            (Some(expected), Some(served)) if expected != served
        );
    let (state, code) = if mismatch {
        (STATE_MISMATCH, CODE_MISMATCH)
    } else {
        (measured.state, measured.code)
    };
    // `ready` answers the question the worker lifecycle asks: does the graph this
    // release published render the shell? `degraded` is the stricter verdict —
    // anything that is not exactly the bundle the deploy verified. Digest drift
    // (a rebuild that no deploy recorded) is named as degraded without stopping
    // a process that is serving a real, published graph; a fallback or a missing
    // graph stops readiness because the release's own bundle is not what answers.
    let ready = state == STATE_READY || state == STATE_MISMATCH;
    let degraded = state != STATE_READY;
    let fallback = measured.state == STATE_FALLBACK;

    let expected_clause = match &expected.sha256 {
        Some(digest) => {
            format!("the release was deployed with sha256 {digest} ({EXPECTED_SOURCE_RECEIPT})")
        }
        None => expected.detail.clone(),
    };
    let detail = match state {
        STATE_READY => String::new(),
        STATE_FALLBACK => format!(
            "{} is not serving the shell ({}); static/vite/{FALLBACK_MANIFEST} is rendering it instead (sha256 {}), so this process is NOT serving the published bundle: {expected_clause}",
            display_relative(&manifest_path, project_root),
            measured.primary_error,
            measured.manifest_sha256.as_deref().unwrap_or("unmeasured"),
        ),
        STATE_MISMATCH => format!(
            "{} renders the shell but it is not the bundle this release shipped (served sha256 {}): {expected_clause}",
            display_relative(&manifest_path, project_root),
            measured.manifest_sha256.as_deref().unwrap_or("unmeasured"),
        ),
        _ => format!(
            "no usable Vite graph: {} ({}) and static/vite/{FALLBACK_MANIFEST} cannot render it either; {expected_clause}",
            display_relative(&manifest_path, project_root),
            measured.primary_error,
        ),
    };

    json!({
        "schema": SCHEMA,
        "ready": ready,
        "state": state,
        "degraded": degraded,
        "fallback": fallback,
        "code": code,
        "staticRoot": STATIC,
        "manifestPath": display_relative(&manifest_path, project_root),
        "manifestSha256": measured.manifest_sha256,
        "servedManifest": measured
            .served_manifest
            .as_deref()
            .map(|path| display_relative(path, project_root)),
        "entryChunk": measured.entry_chunk,
        "expectedManifestSha256": expected.sha256,
        "expectedSource": expected.source,
        "expectedDetail": expected.detail,
        "detail": detail,
    })
}

/// Payload paths stay relative to the checkout the host serves, so a health
/// reading is the same on any host and no absolute install path leaks.
fn display_relative(path: &Path, project_root: &Path) -> String {
    path.strip_prefix(project_root)
        .unwrap_or(path)
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn receipt(dir: &Path, document: Value) -> PathBuf {
        let path = dir.join("deploy-receipt.json");
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        path
    }

    fn label() -> PathBuf {
        PathBuf::from("data/releases/current/deploy-receipt.json")
    }

    #[test]
    fn the_publisher_field_wins_over_the_post_restart_reading() {
        let dir = tempfile::tempdir().unwrap();
        let published = "a".repeat(64);
        let live = "b".repeat(64);
        let document = json!({
            "schema": "tofu.deploy-receipt/v2",
            "frontend": { "manifestSha256": published },
            "liveFrontendManifestSha256": live,
            "build": { "artifacts": [ { "role": "frontend", "manifestSha256": "c".repeat(64) } ] },
        });
        let expectation = expectation_from_receipt(&receipt(dir.path(), document), &label());
        assert_eq!(expectation.sha256.as_deref(), Some(published.as_str()));
        assert_eq!(expectation.source, EXPECTED_SOURCE_RECEIPT);
        assert!(expectation.detail.is_empty());
    }

    #[test]
    fn a_receipt_without_the_publisher_field_still_names_the_deployed_graph() {
        let dir = tempfile::tempdir().unwrap();
        let live = "b".repeat(64);
        let document = json!({ "liveFrontendManifestSha256": live });
        let expectation = expectation_from_receipt(&receipt(dir.path(), document), &label());
        assert_eq!(expectation.sha256.as_deref(), Some(live.as_str()));

        let tree = "d".repeat(64);
        let document = json!({
            "build": { "artifacts": [
                { "role": "server", "path": "tofu-server" },
                { "role": "frontend", "path": "static/vite", "manifestSha256": tree },
            ] },
        });
        let expectation = expectation_from_receipt(&receipt(dir.path(), document), &label());
        assert_eq!(expectation.sha256.as_deref(), Some(tree.as_str()));
        assert_eq!(expectation.source, EXPECTED_SOURCE_RECEIPT);
    }

    #[test]
    fn an_absent_receipt_is_unrecorded_rather_than_a_guess() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("deploy-receipt.json");
        let expectation = expectation_from_receipt(&missing, &label());
        assert_eq!(expectation.sha256, None);
        assert_eq!(expectation.source, EXPECTED_SOURCE_UNRECORDED);
        assert!(
            expectation.detail.contains("deploy-receipt.json"),
            "the report must name what it looked for: {}",
            expectation.detail
        );
    }

    #[test]
    fn a_receipt_without_a_well_formed_digest_is_unrecorded() {
        let dir = tempfile::tempdir().unwrap();
        let document = json!({
            "frontend": { "manifestSha256": "not-a-digest" },
            "liveFrontendManifestSha256": "abc",
        });
        let expectation = expectation_from_receipt(&receipt(dir.path(), document), &label());
        assert_eq!(expectation.sha256, None);
        assert_eq!(expectation.source, EXPECTED_SOURCE_UNRECORDED);
        assert!(expectation.detail.contains("no frontend manifest digest"));
    }
}
