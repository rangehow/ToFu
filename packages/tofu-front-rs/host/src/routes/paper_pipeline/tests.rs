use super::*;

#[test]
fn extract_arxiv_id_handles_multibyte_chinese_text() {
    assert_eq!(extract_arxiv_id("hep-th/中文测试123"), None);
    assert_eq!(
        extract_arxiv_id("hep-th/9901001"),
        Some("hep-th/9901001".to_owned())
    );
    assert_eq!(
        extract_arxiv_id("2401.12345v2"),
        Some("2401.12345v2".to_owned())
    );
}

struct StubPaperStore {
    bound_tenant: Option<u64>,
}

#[tokio::test]
async fn stop_follows_the_durable_winner_when_the_signal_disappears_during_lookup() {
    struct FinishingStore {
        first: std::sync::atomic::AtomicBool,
        last: Value,
    }
    impl crate::routes::ApiStoragePort for FinishingStore {
        fn query(
            &self,
            op: &str,
            _: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            assert_eq!(op, "record.get");
            let mut task = json!({
                "task_id":"finishing", "kind":"report", "owner_user_id":7, "tenant":"scope",
                "paper_hash":"paper", "progress":0.0, "result":null, "created_at":1.0,
                "updated_at":1.0, "aborted":false, "stage":"running", "status":"running"
            });
            // First read captured a live row before the worker committed
            // its terminal state and unregistered its signal.
            if !self.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                for (key, value) in self.last.as_object().unwrap() {
                    task[key] = value.clone();
                }
            }
            Ok(json!({"value":task}))
        }

        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            panic!("a stop request must never overwrite the worker's terminal row");
        }
    }
    async fn stop(last: Value) -> PaperTaskStop {
        let routes = NativeRoutes::with_store(Arc::new(FinishingStore {
            first: true.into(),
            last,
        }));
        stop_paper_task(
            &routes,
            7,
            "scope",
            "finishing",
            CancellablePaperKind::Report,
        )
        .await
    }
    let aborted = json!({"status":"aborted","aborted":true});
    assert!(matches!(
        stop(aborted.clone()).await,
        PaperTaskStop::Confirmed
    ));
    assert!(matches!(
        stop(json!({"status":"done"})).await,
        PaperTaskStop::Terminal
    ));
    assert!(matches!(stop(json!({})).await, PaperTaskStop::Unavailable));
    for field in ["tenant", "task_id", "kind"] {
        let mut wrong = aborted.clone();
        wrong[field] = json!("other");
        assert!(!matches!(stop(wrong).await, PaperTaskStop::Confirmed));
    }
}

impl crate::routes::ApiStoragePort for StubPaperStore {
    fn bound_tofudb_tenant(&self) -> Option<u64> {
        self.bound_tenant
    }

    fn query(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, crate::routes::RouteStorageError> {
        Ok(Value::Null)
    }

    fn command(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, crate::routes::RouteStorageError> {
        Ok(Value::Null)
    }
}

#[tokio::test]
async fn paper_media_routes_enforce_auth_private_cache_and_reject_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let uploads_dir = tmp.path().join("uploads");
    let phash = "abcdef0123456789";
    let img_dir = data_dir.join("paper_images").join(phash);
    let pdf_dir = uploads_dir.join("papers");
    std::fs::create_dir_all(&img_dir).unwrap();
    std::fs::create_dir_all(&pdf_dir).unwrap();
    let secret = tmp.path().join("secret.bin");
    std::fs::write(&secret, b"top-secret").unwrap();
    std::fs::write(img_dir.join("fig_001.png"), b"\x89PNG\r\n\x1a\nok").unwrap();
    std::fs::write(pdf_dir.join("sample.pdf"), b"%PDF-1.7\nbody").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret, img_dir.join("link.png")).unwrap();
        std::os::unix::fs::symlink(&secret, pdf_dir.join("link.pdf")).unwrap();
        std::os::unix::fs::symlink(&img_dir, data_dir.join("paper_images").join("linkedhash"))
            .unwrap();
    }

    let routes = NativeRoutes::with_store(Arc::new(StubPaperStore {
        bound_tenant: Some(42),
    }))
    .with_data_dir(&data_dir)
    .with_uploads_dir(&uploads_dir);
    let headers = HeaderMap::new();
    let open_principal = crate::auth::open_mode_admin_context(1, None).unwrap();
    let matching_tenant = crate::auth::tenant_principal_context(
        "k-match",
        "match",
        std::collections::BTreeSet::from(["agents:paper".to_owned()]),
        1,
        "acct-1",
        "42",
    )
    .unwrap();
    let wrong_tenant = crate::auth::tenant_principal_context(
        "k-wrong",
        "wrong",
        std::collections::BTreeSet::from(["agents:paper".to_owned()]),
        1,
        "acct-2",
        "99",
    )
    .unwrap();

    let img_path = format!("/api/paper/images/{phash}/fig_001.png");
    let pdf_path = "/api/paper/pdf/sample.pdf";

    // Missing principal fails closed with 401.
    for path in [img_path.as_str(), pdf_path] {
        let unauth = handle(&routes, &Method::GET, path, &headers, &[], None, "r1")
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{path}");
    }

    // Open-mode local principal and matching tenant receive private, no-store.
    for principal in [&open_principal, &matching_tenant] {
        for path in [img_path.as_str(), pdf_path] {
            let resp = handle(
                &routes,
                &Method::GET,
                path,
                &headers,
                &[],
                Some(principal),
                "r2",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(
                resp.headers()
                    .get(http::header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("private, no-store"),
                "{path}"
            );
        }
    }

    // Mismatched tenant fails closed with 404.
    for path in [img_path.as_str(), pdf_path] {
        let resp = handle(
            &routes,
            &Method::GET,
            path,
            &headers,
            &[],
            Some(&wrong_tenant),
            "r3",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
    }

    // Symlinked image, symlinked image directory, and symlinked PDF are rejected with 404.
    #[cfg(unix)]
    for path in [
        format!("/api/paper/images/{phash}/link.png"),
        "/api/paper/images/linkedhash/fig_001.png".to_owned(),
        "/api/paper/pdf/link.pdf".to_owned(),
    ] {
        let resp = handle(
            &routes,
            &Method::GET,
            &path,
            &headers,
            &[],
            Some(&open_principal),
            "r4",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[test]
fn paper_task_command_id_distinguishes_same_ms_payloads_and_is_canonical() {
    let mut a = Map::new();
    a.insert("status".to_owned(), json!("running"));
    a.insert("progress".to_owned(), json!(0.2));

    let mut a_reordered = Map::new();
    a_reordered.insert("progress".to_owned(), json!(0.2));
    a_reordered.insert("status".to_owned(), json!("running"));

    let mut b = Map::new();
    b.insert("status".to_owned(), json!("running"));
    b.insert("progress".to_owned(), json!(0.8));

    let id_a = paper_task_command_id(7, "task-1", 1_700_000_000_000, &a);
    let id_a_reordered = paper_task_command_id(7, "task-1", 1_700_000_000_000, &a_reordered);
    let id_b = paper_task_command_id(7, "task-1", 1_700_000_000_000, &b);

    assert_eq!(id_a, id_a_reordered);
    assert_ne!(id_a, id_b);
    assert!(id_a.starts_with("paper-task:7:task-1:1700000000000:"));
}

#[tokio::test]
async fn paper_pipeline_pdf_reads_and_private_writes_reject_symlink_fifo_and_oversize() {
    use http::header::CONTENT_TYPE;
    use http::HeaderValue;
    use std::io::Write as _;

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let uploads_dir = tmp.path().join("uploads");
    let pdf_dir = uploads_dir.join("papers");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&pdf_dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let routes = NativeRoutes::with_store(Arc::new(StubPaperStore { bound_tenant: None }))
        .with_data_dir(&data_dir)
        .with_uploads_dir(&uploads_dir);
    let principal = crate::auth::open_mode_admin_context(1, None).unwrap();
    let mut hdr = HeaderMap::new();
    hdr.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    let sample_pdf = b"%PDF-1.4\n1 0 obj<</Type/Page>>endobj\n";
    std::fs::write(pdf_dir.join("ok.pdf"), sample_pdf).unwrap();
    let outside_pdf = outside.join("outside.pdf");
    std::fs::write(&outside_pdf, sample_pdf).unwrap();
    let big_pdf = pdf_dir.join("big.pdf");
    {
        let mut f = std::fs::File::create(&big_pdf).unwrap();
        f.write_all(sample_pdf).unwrap();
        f.set_len(MAX_PDF_DOWNLOAD_BYTES as u64 + 1).unwrap();
    }

    let call = |endpoint: &'static str, fname: &str| {
        let routes = Arc::clone(&routes);
        let hdr = hdr.clone();
        let principal = principal.clone();
        let body = serde_json::to_vec(&json!({ "filename": fname })).unwrap();
        async move {
            handle(
                &routes,
                &Method::POST,
                endpoint,
                &hdr,
                &body,
                Some(&principal),
                "req-pp",
            )
            .await
            .unwrap()
            .status()
        }
    };

    for ep in ["/api/v4/paper/reparse", "/api/v4/paper/extract-images"] {
        assert_eq!(call(ep, "ok.pdf").await, StatusCode::OK, "{ep}");
        assert_eq!(call(ep, "missing.pdf").await, StatusCode::NOT_FOUND, "{ep}");
        assert_eq!(
            call(ep, "big.pdf").await,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{ep}"
        );
    }

    // write_private_paper_file supports creating & overwriting regular files.
    let out_file = tmp.path().join("fig.jpg");
    write_private_paper_file(&out_file, b"v1").unwrap();
    write_private_paper_file(&out_file, b"v2").unwrap();
    assert_eq!(std::fs::read(&out_file).unwrap(), b"v2");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::symlink_metadata(&out_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        std::os::unix::fs::symlink(&outside_pdf, pdf_dir.join("link.pdf")).unwrap();
        let fifo_pdf = pdf_dir.join("pipe.pdf");
        crate::test_fs_helpers::make_fifo(&fifo_pdf);
        for ep in ["/api/v4/paper/reparse", "/api/v4/paper/extract-images"] {
            assert_eq!(call(ep, "link.pdf").await, StatusCode::NOT_FOUND, "{ep}");
            let status = crate::test_fs_helpers::run_async_no_fifo_block(
                &fifo_pdf,
                false,
                ep,
                call(ep, "pipe.pdf"),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{ep}");
        }

        let victim = outside.join("victim.jpg");
        std::fs::write(&victim, b"keep").unwrap();
        let live = tmp.path().join("live.jpg");
        std::os::unix::fs::symlink(&victim, &live).unwrap();
        assert!(write_private_paper_file(&live, b"evil").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");

        let missing = outside.join("dangling.jpg");
        let dangling = tmp.path().join("dangling.jpg");
        std::os::unix::fs::symlink(&missing, &dangling).unwrap();
        assert!(write_private_paper_file(&dangling, b"evil").is_err());
        assert!(!missing.exists());

        let fifo_out = tmp.path().join("out.jpg");
        crate::test_fs_helpers::make_fifo(&fifo_out);
        let fo = fifo_out.clone();
        let rejected = crate::test_fs_helpers::run_sync_no_fifo_block(
            &fifo_out,
            true,
            "write_private_paper_file FIFO",
            move || write_private_paper_file(&fo, b"evil").is_err(),
        );
        assert!(rejected);

        // extract_embedded_jpegs refuses to overwrite a symlinked fig_001.jpg.
        let img_dir = tmp.path().join("extract_out");
        std::fs::create_dir_all(&img_dir).unwrap();
        let fig_victim = outside.join("fig_victim.jpg");
        std::fs::write(&fig_victim, b"keep-fig").unwrap();
        std::os::unix::fs::symlink(&fig_victim, img_dir.join("fig_001.jpg")).unwrap();
        let mut fake_pdf = Vec::from(&b"%PDF-1.4\n\xff\xd8\xff"[..]);
        fake_pdf.resize(fake_pdf.len() + 1200, 0x11);
        fake_pdf.extend_from_slice(&[0xff, 0xd9]);
        let extracted = extract_embedded_jpegs(&fake_pdf, &img_dir, "abcdef0123456789");
        assert!(extracted.is_empty());
        assert_eq!(std::fs::read(&fig_victim).unwrap(), b"keep-fig");
    }
}

#[test]
fn validated_local_http_url_rejects_authority_spoofing_and_accepts_loopback() {
    assert_eq!(
        validated_local_http_url("http://127.0.0.1:8080/api"),
        Some("http://127.0.0.1:8080/api".to_owned())
    );
    assert_eq!(
        validated_local_http_url("http://localhost:9000"),
        Some("http://localhost:9000".to_owned())
    );
    assert_eq!(
        validated_local_http_url("http://[::1]:8080/v1"),
        Some("http://[::1]:8080/v1".to_owned())
    );
    assert!(validated_local_http_url("http://localhost.evil.com/notes").is_none());
    assert!(validated_local_http_url("http://127.0.0.1.nip.io/notes").is_none());
    assert!(validated_local_http_url("http://localhost@evil.com/notes").is_none());
    assert!(validated_local_http_url("http://user:pass@localhost:8080/notes").is_none());
    assert!(validated_local_http_url("https://localhost:8080/notes").is_none());
    assert!(validated_local_http_url("http://169.254.169.254/latest").is_none());
}

#[tokio::test]
async fn live_paper_signal_guard_cleans_registry_and_exited_watch_on_drop() {
    let owner = 4242;
    let task_id = "paper_raii_drop_test".to_owned();
    let (requested, _rx) = tokio::sync::watch::channel(false);
    let (finished, exited) = tokio::sync::watch::channel(false);
    let stop_signal = PaperTaskStopSignal {
        requested,
        exited: exited.clone(),
    };
    {
        let _guard = LivePaperSignalGuard::new(owner, task_id.clone(), stop_signal, finished);
        assert!(has_live_signal(owner, &task_id));
        assert!(!*exited.borrow());
    }
    assert!(!has_live_signal(owner, &task_id));
    assert!(*exited.borrow());
}

#[tokio::test]
async fn spawn_paper_background_task_propagates_storage_error_without_leaking_signal() {
    struct FailingRecordPutStore;
    impl crate::routes::ApiStoragePort for FailingRecordPutStore {
        fn query(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
            _idempotency_key: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Err(RouteStorageError::new(
                "database_unavailable",
                "simulated write failure",
                true,
                None,
                None,
            ))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let routes = NativeRoutes::with_store(std::sync::Arc::new(FailingRecordPutStore))
        .with_data_dir(tmp.path().to_path_buf());
    let err = spawn_paper_background_task(
        &routes,
        77,
        "t1".to_owned(),
        "report",
        "paper_report",
        "hash-fail".to_owned(),
        None,
        None,
        "sys",
        "user".to_owned(),
        json!({"lang": "en"}),
    )
    .await
    .expect_err("initial persistence failure must propagate before spawning");
    assert_eq!(err.code, "database_unavailable");
}
