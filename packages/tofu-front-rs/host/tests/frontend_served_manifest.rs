//! "Which frontend am I being served?" must be answerable from the wire.
//!
//! The built-bundle gate (`35cb0564a`) proves the bundle a DEPLOY measures. It
//! says nothing about the bundle a RUNNING server renders: `routes/pages.rs`
//! falls back to `static/vite/previous-manifest.json` when the published
//! `manifest.json` cannot be used, and `/api/ready` used to answer
//! `ready:true, HTTP 200` for that shell. A probe measured exactly that on the
//! live host: manifest absent, HTTP 200, `ready:true`, a Dec-12 bundle on the
//! wire. The surface said fine while the real thing was missing.
//!
//! These tests drive the two public answers over the native route surface:
//!
//!   * the degraded case (published manifest missing, fallback serving) must
//!     NAME itself — `/api/health` carries the `frontend` projection with the
//!     fallback flag, the manifest digest actually in use, the digest the
//!     release was deployed with, and `/api/ready` stops claiming readiness;
//!   * the healthy release path still reports the real manifest digest, so the
//!     field is evidence rather than a constant;
//!   * a published manifest that is NOT the deployed one is named as a mismatch
//!     in health instead of passing as the bundle the deploy verified. That one
//!     is a degradation, not a stop: it repairs nothing to bounce a process that
//!     is serving a real published graph, so the lifecycle is left alone.

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tofu_bytes_util::sha256_hex;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};

/// The health/ready projections must not need storage; anything reaching this
/// stub is a bug in the test, and it fails closed rather than panicking.
struct NoStorage;

impl NoStorage {
    fn refuse(operation: &str) -> RouteStorageError {
        RouteStorageError::new(
            "database_not_found",
            format!("no storage authority in this test ({operation})"),
            false,
            None,
            None,
        )
    }
}

impl ApiStoragePort for NoStorage {
    fn query(
        &self,
        operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        Err(Self::refuse(operation))
    }

    fn command(
        &self,
        operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Err(Self::refuse(operation))
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("repository root")
}

/// A checkout shaped like the one the host serves `/` from: an `index.html`
/// with exactly one app asset marker, and a `static/vite` bundle.
fn checkout(label: &str) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("temp dir");
    let root = tmp.path().join(label);
    std::fs::create_dir_all(root.join("static").join("vite").join("assets")).expect("static/vite");
    std::fs::copy(repo_root().join("index.html"), root.join("index.html")).expect("index.html");
    (tmp, root)
}

fn write_manifest(root: &Path, name: &str, entry_file: &str) -> Vec<u8> {
    let bytes = serde_json::to_vec(&json!({
        "frontend/src/main.ts": {"file": entry_file, "isEntry": true},
    }))
    .expect("manifest json");
    std::fs::write(root.join("static").join("vite").join(name), &bytes).expect("manifest");
    std::fs::write(
        root.join("static").join("vite").join(entry_file),
        b"export const served = true;\n",
    )
    .expect("entry chunk");
    bytes
}

/// The deploy receipt the release was published with: `tofu.deploy-receipt/v2`
/// records the measured frontend bundle (`frontend.manifestSha256`).
fn write_deploy_receipt(root: &Path, manifest_sha256: &str) {
    let dir = root.join("data").join("releases").join("current");
    std::fs::create_dir_all(&dir).expect("receipt dir");
    std::fs::write(
        dir.join("deploy-receipt.json"),
        serde_json::to_vec_pretty(&json!({
            "schema": "tofu.deploy-receipt/v2",
            "state": "verified",
            "sourceRevision": "0123456789abcdef0123456789abcdef01234567",
            "frontend": {
                "source": "checkout",
                "path": "static/vite",
                "manifestPath": "static/vite/manifest.json",
                "manifestSha256": manifest_sha256,
            },
        }))
        .expect("receipt json"),
    )
    .expect("deploy receipt");
}

fn routes_for(root: &Path) -> Arc<NativeRoutes> {
    NativeRoutes::with_store(Arc::new(NoStorage)).with_project_root(root)
}

async fn get_json(routes: &Arc<NativeRoutes>, path: &str) -> (StatusCode, Value) {
    let response = routes
        .handle(
            &Method::GET,
            path,
            None,
            &HeaderMap::new(),
            Bytes::new(),
            None,
            "frontend-served",
        )
        .await
        .unwrap_or_else(|| panic!("GET {path} must be owned by the native surface"));
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).expect("json body"))
}

#[tokio::test]
async fn missing_published_manifest_names_the_fallback_instead_of_reporting_ready() {
    let (_tmp, root) = checkout("fallback");
    // Only the fallback graph exists: this is the state the live host was
    // measured in (published manifest absent, older bundle on the wire).
    let fallback = write_manifest(&root, "previous-manifest.json", "assets/main-stale.js");
    let fallback_sha = sha256_hex(&fallback);
    let published_sha = "b".repeat(64);
    write_deploy_receipt(&root, &published_sha);

    let routes = routes_for(&root);

    let (status, health) = get_json(&routes, "/api/health").await;
    assert_eq!(status, StatusCode::OK, "health is liveness and stays 200");
    let frontend = &health["frontend"];
    assert_eq!(
        frontend["fallback"], true,
        "health must say the shell is rendering from the fallback graph: {health}"
    );
    assert_eq!(frontend["state"], "fallback", "state: {health}");
    assert_eq!(frontend["ready"], false, "ready: {health}");
    assert_eq!(frontend["degraded"], true, "degraded: {health}");
    assert_eq!(
        frontend["code"], "frontend-bundle-missing",
        "the name must be the one the deploy already refuses with: {health}"
    );
    assert_eq!(
        frontend["manifestSha256"], fallback_sha,
        "health must report the manifest digest actually in use: {health}"
    );
    assert_eq!(
        frontend["expectedManifestSha256"], published_sha,
        "health must report the digest the release was deployed with: {health}"
    );
    assert_eq!(frontend["expectedSource"], "deploy-receipt", "{health}");
    assert!(
        frontend["manifestPath"]
            .as_str()
            .unwrap_or_default()
            .ends_with("static/vite/manifest.json"),
        "health must name the manifest it expected to serve: {health}"
    );
    assert!(
        frontend["servedManifest"]
            .as_str()
            .unwrap_or_default()
            .ends_with("static/vite/previous-manifest.json"),
        "health must name the graph it actually served: {health}"
    );
    let detail = frontend["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("static/vite/manifest.json") && detail.contains("previous-manifest.json"),
        "the degraded condition must name itself: {health}"
    );

    let (status, ready) = get_json(&routes, "/api/ready").await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a fallback shell is not the built application: {ready}"
    );
    assert_eq!(ready["ready"], false, "{ready}");
    assert_eq!(ready["status"], "degraded", "{ready}");
    assert_eq!(ready["checks"]["frontend"]["state"], "fallback", "{ready}");
}

#[tokio::test]
async fn healthy_release_reports_the_real_manifest_digest() {
    let (_tmp, root) = checkout("ready");
    let published = write_manifest(&root, "manifest.json", "assets/main-fresh.js");
    let published_sha = sha256_hex(&published);
    write_deploy_receipt(&root, &published_sha);

    let routes = routes_for(&root).with_storage_readiness_gate();

    // Storage readiness gates the lifecycle: until the authority is ready,
    // readiness names the explicit starting state with the storage projection
    // instead of a generic 503.
    let (status, gated) = get_json(&routes, "/api/ready").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{gated}");
    assert_eq!(gated["ready"], false, "{gated}");
    assert_eq!(gated["state"], "starting", "{gated}");
    assert_eq!(gated["storage"]["ready"], false, "{gated}");
    assert_eq!(gated["storage"]["state"], "starting", "{gated}");
    routes.mark_storage_ready();

    let (status, health) = get_json(&routes, "/api/health").await;
    assert_eq!(status, StatusCode::OK);
    let frontend = &health["frontend"];
    assert_eq!(frontend["state"], "ready", "{health}");
    assert_eq!(frontend["ready"], true, "{health}");
    assert_eq!(frontend["degraded"], false, "{health}");
    assert_eq!(frontend["fallback"], false, "{health}");
    assert_eq!(
        frontend["manifestSha256"], published_sha,
        "the digest must be the bytes on disk, not a constant: {health}"
    );
    assert_eq!(
        frontend["expectedManifestSha256"], published_sha,
        "{health}"
    );
    assert_eq!(frontend["entryChunk"], "assets/main-fresh.js", "{health}");
    assert_eq!(frontend["servedManifest"], Value::Null, "{health}");

    let (status, ready) = get_json(&routes, "/api/ready").await;
    assert_eq!(status, StatusCode::OK, "{ready}");
    assert_eq!(ready["ready"], true, "{ready}");
    assert_eq!(ready["checks"]["frontend"]["ready"], true, "{ready}");
    assert_eq!(
        ready["checks"]["frontend"]["manifestSha256"], published_sha,
        "readiness must carry the same digest as health: {ready}"
    );
}

#[tokio::test]
async fn published_manifest_that_is_not_the_deployed_one_is_named_a_mismatch() {
    let (_tmp, root) = checkout("mismatch");
    let on_disk = write_manifest(&root, "manifest.json", "assets/main-other.js");
    let on_disk_sha = sha256_hex(&on_disk);
    let published_sha = "c".repeat(64);
    write_deploy_receipt(&root, &published_sha);

    let routes = routes_for(&root);

    let (_, health) = get_json(&routes, "/api/health").await;
    let frontend = &health["frontend"];
    assert_eq!(frontend["state"], "mismatch", "{health}");
    assert_eq!(
        frontend["ready"], true,
        "the published graph still renders, so the lifecycle is not stopped: {health}"
    );
    assert_eq!(
        frontend["degraded"], true,
        "but this process is not serving the bundle the deploy verified: {health}"
    );
    assert_eq!(frontend["code"], "frontend-bundle-mismatch", "{health}");
    assert_eq!(frontend["manifestSha256"], on_disk_sha, "{health}");
    assert_eq!(
        frontend["expectedManifestSha256"], published_sha,
        "{health}"
    );

    let (status, ready) = get_json(&routes, "/api/ready").await;
    assert_eq!(status, StatusCode::OK, "{ready}");
    assert_eq!(
        ready["checks"]["frontend"]["degraded"], true,
        "readiness must not hide the drift it keeps serving: {ready}"
    );
    assert_eq!(ready["checks"]["frontend"]["state"], "mismatch", "{ready}");
}

#[tokio::test]
async fn no_bundle_at_all_is_named_unavailable() {
    let (_tmp, root) = checkout("empty");
    let routes = routes_for(&root);

    let (_, health) = get_json(&routes, "/api/health").await;
    let frontend = &health["frontend"];
    assert_eq!(frontend["state"], "unavailable", "{health}");
    assert_eq!(frontend["ready"], false, "{health}");
    assert_eq!(frontend["manifestSha256"], Value::Null, "{health}");

    let (status, _) = get_json(&routes, "/api/ready").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}
