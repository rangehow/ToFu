use super::*;
use crate::routes::{ApiStoragePort, RouteStorageError};
use http_body_util::BodyExt;
use std::collections::BTreeSet;
use std::sync::Arc;

struct NoopStore;

impl ApiStoragePort for NoopStore {
    fn query(&self, _op: &str, _payload: &Map<String, Value>) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
    }

    fn command(
        &self,
        _op: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
    }
}

fn test_routes() -> Arc<NativeRoutes> {
    NativeRoutes::with_store(Arc::new(NoopStore))
}

fn bridge_principal(owner_id: i64, tenant_id: Option<&str>) -> AuthContext {
    AuthContext {
        key_id: format!("k-{owner_id}"),
        name: format!("user-{owner_id}"),
        scopes: BTreeSet::from(["agents:bridge".to_owned()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: tenant_id.is_none(),
        owner_user_id: Some(owner_id),
        account_user_id: format!("acct-{owner_id}"),
        tenant_id: tenant_id.map(str::to_owned),
    }
}

async fn call_transfer(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    body: &[u8],
    principal: &AuthContext,
) -> Option<(StatusCode, HeaderMap, Value)> {
    let mut headers = HeaderMap::new();
    if method == Method::POST && !body.is_empty() {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    let resp = handle(
        routes,
        &method,
        path,
        None,
        &headers,
        body,
        Some(principal),
        "req-ft",
    )
    .await?;
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Some((status, resp_headers, json))
}

fn chunk_count_in_map(tid: &str, tenant: &str, owner: i64) -> Option<usize> {
    let guard = browser_transfers().lock().unwrap();
    guard
        .entries
        .get(&(tenant.to_owned(), owner, tid.to_owned()))
        .map(|s| s.chunks.len())
}

#[tokio::test]
async fn browser_transfer_start_does_not_overwrite_other_owner() {
    let routes = test_routes();
    let user_a = bridge_principal(7001, Some("t-iso"));
    let user_b = bridge_principal(7002, Some("t-iso"));
    let tid = "ft-cross-owner-iso";

    let (st, _, _) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/start"),
        br#"{"filename":"a.bin","total_chunks":1}"#,
        &user_a,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/0"),
        b"secret-a",
        &user_a,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);

    // User B starting the same transfer id must NOT overwrite User A's transfer.
    let (st, _, _) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/start"),
        br#"{"filename":"b.bin","total_chunks":1}"#,
        &user_b,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _, body_a) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/complete"),
        b"",
        &user_a,
    )
    .await
    .unwrap();
    assert_eq!(
        st,
        StatusCode::OK,
        "User A's transfer was overwritten: {body_a}"
    );
    assert_eq!(body_a["filename"], "a.bin");
    assert_eq!(body_a["size_bytes"], 8);
}

#[tokio::test]
async fn browser_transfer_isolates_same_owner_across_tenants() {
    let routes = test_routes();
    let tenant_a = bridge_principal(7010, Some("tenant-alpha"));
    let tenant_b = bridge_principal(7010, Some("tenant-beta"));
    let tid = "ft-cross-tenant-iso";

    let (st, _, _) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/start"),
        br#"{"filename":"alpha.bin"}"#,
        &tenant_a,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/0"),
        b"alpha",
        &tenant_a,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _, _) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/start"),
        br#"{"filename":"beta.bin"}"#,
        &tenant_b,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _, body_a) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/complete"),
        b"",
        &tenant_a,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK, "{body_a}");
    assert_eq!(body_a["filename"], "alpha.bin");
    assert_eq!(body_a["size_bytes"], 5);
}

#[tokio::test]
async fn browser_transfer_rejects_invalid_transfer_ids_on_all_endpoints() {
    let routes = test_routes();
    let user = bridge_principal(7020, Some("t-val"));
    let too_long = "a".repeat(129);
    let bad_ids = [
        "", "a%2Fb", "a%5Cb", "a..b", "a%0Ab", "a%00b", "bad%ZZ", &too_long,
    ];

    for bad in bad_ids {
        for (method, path) in [
            (
                Method::POST,
                format!("/api/browser/file-transfers/{bad}/start"),
            ),
            (
                Method::PUT,
                format!("/api/browser/file-transfers/{bad}/chunks/0"),
            ),
            (
                Method::POST,
                format!("/api/browser/file-transfers/{bad}/complete"),
            ),
            (Method::DELETE, format!("/api/browser/file-transfers/{bad}")),
        ] {
            let res = call_transfer(&routes, method.clone(), &path, b"", &user).await;
            assert_eq!(
                res.as_ref().map(|(s, _, _)| *s),
                Some(StatusCode::BAD_REQUEST),
                "expected 400 for {method} {path}, got {res:?}"
            );
        }
    }
}

#[tokio::test]
async fn browser_transfer_enforces_chunk_bounds_completion_and_drops_chunks() {
    let routes = test_routes();
    let user = bridge_principal(7030, Some("t-mem"));
    let tid = "ft-lifecycle-mem";

    let (st, headers, _) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/start"),
        br#"{"filename":"doc.bin","total_chunks":2}"#,
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);
    let cc = headers
        .get(CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        cc.contains("private") && cc.contains("no-store"),
        "cc={cc:?}"
    );

    // Duplicate active start by same owner returns 409.
    let (st, _, _) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/start"),
        br#"{"filename":"doc.bin","total_chunks":2}"#,
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::CONFLICT);

    // seq >= total_chunks returns 400.
    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/2"),
        b"bad",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Overwriting seq 0 updates total bytes accurately.
    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/0"),
        b"hello",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/0"),
        b"hi",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/1"),
        b"world",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _, done) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/complete"),
        b"",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(done["chunks"], 2);
    assert_eq!(done["size_bytes"], 7);

    // Chunks must be immediately dropped on complete while summary remains accurate.
    assert_eq!(chunk_count_in_map(tid, "t-mem", 7030), Some(0));

    // Repeat complete keeps accurate counts (idempotent retry).
    let (st, _, done_again) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/complete"),
        b"",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK, "{done_again}");
    assert_eq!(done_again["chunks"], 2);
    assert_eq!(done_again["size_bytes"], 7);

    // PUT after complete returns 409.
    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/0"),
        b"late",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::CONFLICT);

    // DELETE removes completed summary metadata; second DELETE is 404.
    let (st, _, deleted) = call_transfer(
        &routes,
        Method::DELETE,
        &format!("/api/browser/file-transfers/{tid}"),
        b"",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["deleted"], true);
    let (st, _, _) = call_transfer(
        &routes,
        Method::DELETE,
        &format!("/api/browser/file-transfers/{tid}"),
        b"",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn browser_transfer_enforces_byte_cap_on_chunk_insert_and_overwrite() {
    let routes = test_routes();
    let user = bridge_principal(7040, Some("t-cap"));
    let tid = "ft-byte-cap";
    let max_bytes = routes.max_mutation_body_bytes(
        &Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/0"),
    );

    let (st, _, _) = call_transfer(
        &routes,
        Method::POST,
        &format!("/api/browser/file-transfers/{tid}/start"),
        br#"{"filename":"big.bin"}"#,
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Seed total_bytes near the cap without allocating 32 MiB in the unit test.
    {
        let mut guard = browser_transfers().lock().unwrap();
        let state = guard
            .entries
            .get_mut(&("t-cap".to_owned(), 7040, tid.to_owned()))
            .unwrap();
        state.total_bytes = max_bytes - 2;
    }

    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/1"),
        b"abc",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);

    // Exact-fit insert succeeds.
    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/1"),
        b"ab",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Same-size overwrite succeeds; +1 byte overwrite fails with 413 without mutating state.
    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/1"),
        b"xy",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = call_transfer(
        &routes,
        Method::PUT,
        &format!("/api/browser/file-transfers/{tid}/chunks/1"),
        b"xyz",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);

    let (st, _, _) = call_transfer(
        &routes,
        Method::DELETE,
        &format!("/api/browser/file-transfers/{tid}"),
        b"",
        &user,
    )
    .await
    .unwrap();
    assert_eq!(st, StatusCode::OK);
}

#[test]
fn browser_transfer_store_prunes_expired_and_evicts_completed_first() {
    let mut store = BrowserTransferStore::default();
    let now = Instant::now();
    let make = |completed: bool, at: Instant, seq: u64| FileTransferState {
        filename: "f.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_chunks: None,
        chunks: HashMap::new(),
        chunk_count: 0,
        total_bytes: 0,
        completed,
        updated_at: at,
        completed_at: completed.then_some(at),
        last_seq: seq,
    };

    // Insert active entries, plus one newer completed entry to fill the cap.
    for i in 0..(BROWSER_TRANSFER_RETENTION_CAP - 1) {
        let seq = store.alloc_seq();
        store.entries.insert(
            ("t".into(), 1, format!("active-{i}")),
            make(false, now, seq),
        );
    }
    let completed_seq = store.alloc_seq();
    store.entries.insert(
        ("t".into(), 1, "done-newest".into()),
        make(true, now, completed_seq),
    );
    assert_eq!(store.entries.len(), BROWSER_TRANSFER_RETENTION_CAP);

    let incoming = ("t".into(), 1, "new-entry".into());
    store.evict_for_insert(&incoming, now);
    assert!(!store
        .entries
        .contains_key(&("t".into(), 1, "done-newest".into())));
    assert!(store
        .entries
        .contains_key(&("t".into(), 1, "active-0".into())));

    // When all remaining entries expire at `now + BROWSER_TRANSFER_TTL`, pruning clears them.
    store.prune_expired(now + BROWSER_TRANSFER_TTL);
    assert!(store.entries.is_empty());
}

#[tokio::test]
async fn oauth_login_redirect_sets_no_store_and_preserves_location() {
    let routes = test_routes();
    let user = bridge_principal(1, Some("default"));
    let resp = handle(
        &routes,
        &Method::GET,
        "/api/oauth/login",
        Some("provider=codex&redirect_mode=manual&redirect=1"),
        &HeaderMap::new(),
        b"",
        Some(&user),
        "req-oauth-redirect",
    )
    .await
    .expect("oauth login route handled");
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp
        .headers()
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .expect("location header present");
    assert!(
        location.starts_with("https://") && location.contains("state="),
        "unexpected OAuth redirect location: {location}"
    );
    let cache_control = resp
        .headers()
        .get(CACHE_CONTROL)
        .and_then(|v| v.to_str().ok());
    assert_eq!(cache_control, Some("no-store"));
}

#[tokio::test]
async fn non_v4_pdf_asset_and_private_writes_enforce_nofollow_create_new_and_bounds() {
    use std::io::Write as _;

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let uploads_dir = tmp.path().join("uploads");
    let papers_dir = uploads_dir.join("papers");
    let assets_dir = data_dir.join("knowledge-files/7/assets");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&papers_dir).unwrap();
    std::fs::create_dir_all(&assets_dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let routes = test_routes()
        .with_data_dir(&data_dir)
        .with_uploads_dir(&uploads_dir);
    let owner = bridge_principal(7, Some("default"));
    let other = bridge_principal(8, Some("default"));
    let mut json_hdr = HeaderMap::new();
    json_hdr.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    // 1. /api/pdf/vlm-parse filename read: regular PDF parses; symlink, oversize, and FIFO yield 0 pages.
    let sample_pdf = b"%PDF-1.4\n1 0 obj<</Type/Page>>endobj\n";
    std::fs::write(papers_dir.join("ok.pdf"), sample_pdf).unwrap();
    let outside_pdf = outside.join("secret.pdf");
    std::fs::write(&outside_pdf, sample_pdf).unwrap();
    let big_pdf = papers_dir.join("big.pdf");
    {
        let mut f = std::fs::File::create(&big_pdf).unwrap();
        f.write_all(sample_pdf).unwrap();
        f.set_len(crate::routes::paper_pipeline::MAX_PDF_DOWNLOAD_BYTES as u64 + 1)
            .unwrap();
    }
    let call_vlm = |fname: &str| {
        let routes = Arc::clone(&routes);
        let owner = owner.clone();
        let hdr = json_hdr.clone();
        let body = serde_json::to_vec(&json!({ "filename": fname })).unwrap();
        async move {
            let resp = handle(
                &routes,
                &Method::POST,
                "/api/pdf/vlm-parse",
                None,
                &hdr,
                &body,
                Some(&owner),
                "req-vlm",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let raw = resp.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&raw).unwrap()
        }
    };
    assert_eq!(call_vlm("ok.pdf").await["pages"], json!(1));
    assert_eq!(call_vlm("missing.pdf").await["pages"], json!(0));
    assert_eq!(call_vlm("big.pdf").await["pages"], json!(0));

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside_pdf, papers_dir.join("link.pdf")).unwrap();
        assert_eq!(call_vlm("link.pdf").await["pages"], json!(0));

        let fifo_pdf = papers_dir.join("pipe.pdf");
        crate::test_fs_helpers::make_fifo(&fifo_pdf);
        let res = crate::test_fs_helpers::run_async_no_fifo_block(
            &fifo_pdf,
            false,
            "vlm-parse FIFO",
            call_vlm("pipe.pdf"),
        )
        .await;
        assert_eq!(res["pages"], json!(0));
    }

    // 2. response-assets magic sniffing & owner scoping: regular extensionless PNG sniffed; symlink & FIFO rejected.
    let png_bytes = b"\x89PNG\r\n\x1a\n0000IHDR";
    let ok_asset = assets_dir.join("imgblob");
    std::fs::write(&ok_asset, png_bytes).unwrap();
    assert_eq!(
        probe_response_asset_content_type(&ok_asset, "imgblob").await,
        Some("image/png")
    );
    assert_eq!(
        probe_response_asset_content_type(&assets_dir.join("absent"), "absent").await,
        None
    );
    let resp_other = handle(
        &routes,
        &Method::GET,
        "/api/response-assets/imgblob",
        None,
        &HeaderMap::new(),
        b"",
        Some(&other),
        "req-asset-other",
    )
    .await
    .unwrap();
    assert_eq!(resp_other.status(), StatusCode::NOT_FOUND);
    let resp_owner = handle(
        &routes,
        &Method::GET,
        "/api/response-assets/imgblob",
        None,
        &HeaderMap::new(),
        b"",
        Some(&owner),
        "req-asset-owner",
    )
    .await
    .unwrap();
    assert_eq!(resp_owner.status(), StatusCode::OK);
    assert_eq!(
        resp_owner
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );

    #[cfg(unix)]
    {
        let link_asset = assets_dir.join("linkblob");
        std::os::unix::fs::symlink(&ok_asset, &link_asset).unwrap();
        assert_eq!(
            probe_response_asset_content_type(&link_asset, "linkblob").await,
            None
        );
        let fifo_asset = assets_dir.join("pipeblob");
        crate::test_fs_helpers::make_fifo(&fifo_asset);
        let got = crate::test_fs_helpers::run_async_no_fifo_block(
            &fifo_asset,
            false,
            "probe_response_asset_content_type FIFO",
            probe_response_asset_content_type(&fifo_asset, "pipeblob"),
        )
        .await;
        assert_eq!(got, None);
    }

    // 3. write_new_private_file: create_new rejects collisions & symlinks; mode is 0o600 on Unix.
    let fresh = tmp.path().join("fresh.bin");
    write_new_private_file(&fresh, b"hello").unwrap();
    assert_eq!(std::fs::read(&fresh).unwrap(), b"hello");
    assert!(write_new_private_file(&fresh, b"overwrite").is_err());
    assert_eq!(std::fs::read(&fresh).unwrap(), b"hello");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::symlink_metadata(&fresh)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let victim = outside.join("victim.bin");
        std::fs::write(&victim, b"keep").unwrap();
        let live = tmp.path().join("live_link.bin");
        std::os::unix::fs::symlink(&victim, &live).unwrap();
        assert!(write_new_private_file(&live, b"evil").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");

        let missing_target = outside.join("dangling_target.bin");
        let dangling = tmp.path().join("dangling_link.bin");
        std::os::unix::fs::symlink(&missing_target, &dangling).unwrap();
        assert!(write_new_private_file(&dangling, b"evil").is_err());
        assert!(!missing_target.exists());

        let fifo_out = tmp.path().join("fifo_out.bin");
        crate::test_fs_helpers::make_fifo(&fifo_out);
        let fifo_for_thread = fifo_out.clone();
        let res = crate::test_fs_helpers::run_sync_no_fifo_block(
            &fifo_out,
            true,
            "write_new_private_file FIFO",
            move || write_new_private_file(&fifo_for_thread, b"evil").is_err(),
        );
        assert!(res);
    }
}
