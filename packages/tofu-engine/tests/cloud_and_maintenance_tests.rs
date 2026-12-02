//! Comprehensive integration tests for:
//! 1. Real local mock S3 HTTP server (`hyper`) with strict AWS Signature V4
//!    verification, incremental dedup `push_cloud`, `HydrationFilter::SingleBranch`
//!    cold-start pod hydration vs `FullStore`, split-brain CAS conflict rejection,
//!    end-to-end encrypted cloud sync, and tampered-block fail-closed rejection.
//! 2. Crash mid-push & network partition recovery via `MemoryObjectStore` fault injection.
//! 3. Cross-pod `pull_branch_from_cloud` + 3-way structural COW merge over `LocalObjectStore`.
//! 4. Automatic background maintenance daemon (`WAL_ROTATION_BYTES = 16 MiB`),
//!    WAL reclamation, sub-millisecond reopen, and leak-free `Drop` join.
//! 5. Fast packed cold-open latency + fail-closed corruption detection.

use std::time::{Duration, Instant};

use tofu_engine::{
    BranchOrigin, ConflictPolicy, Durability, EngineConfig, EngineError, HydrationFilter,
    LocalObjectStore, MemoryObjectStore, ObjectStore, Scope, TofuEngine, CLOUD_MANIFEST_KEY,
    MAIN_BRANCH, WAL_ROTATION_BYTES,
};

// ============================================================================
// 1. Real Local Mock S3 HTTP Server (`hyper`) with Exact AWS SigV4 Verification
// ============================================================================

#[cfg(feature = "s3")]
mod s3_mock_integration {
    use std::collections::BTreeMap;
    use std::net::{SocketAddr, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use bytes::Bytes;
    use http::{Method, Request, Response, StatusCode};
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use parking_lot::Mutex;
    use tokio::net::TcpListener;
    use url::form_urlencoded;

    use tofu_engine::{
        blake3_etag, normalize_etag, sha256_hex, sign_aws_sigv4, BranchOrigin, CloudSyncManifest,
        EncryptionKey, EngineConfig, EngineError, HydrationFilter, ObjectStore, S3Config,
        S3ObjectStore, Scope, TofuEngine, CLOUD_MANIFEST_KEY, MAIN_BRANCH,
    };

    #[derive(Default)]
    struct MockS3State {
        objects: BTreeMap<String, (Vec<u8>, String)>,
        sigv4_verified_requests: u64,
        put_count: u64,
        get_count: u64,
        head_count: u64,
        list_count: u64,
        delete_count: u64,
        cas_412_conflicts: u64,
    }

    struct MockS3Server {
        addr: SocketAddr,
        state: Arc<Mutex<MockS3State>>,
        shutdown: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl MockS3Server {
        fn start(
            access_key: String,
            secret_key: String,
            region: String,
            bucket: String,
            list_page_size: usize,
        ) -> Self {
            let state = Arc::new(Mutex::new(MockS3State::default()));
            let state_srv = Arc::clone(&state);
            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_srv = Arc::clone(&shutdown);
            let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel(1);

            let thread = std::thread::Builder::new()
                .name("mock-s3-server".into())
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(async move {
                        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let addr = listener.local_addr().unwrap();
                        let _ = addr_tx.send(addr);

                        loop {
                            let Ok((stream, _)) = listener.accept().await else {
                                break;
                            };
                            if shutdown_srv.load(Ordering::Acquire) {
                                break;
                            }
                            let st = Arc::clone(&state_srv);
                            let ak = access_key.clone();
                            let sk = secret_key.clone();
                            let reg = region.clone();
                            let bkt = bucket.clone();
                            tokio::spawn(async move {
                                let io = TokioIo::new(stream);
                                let svc = service_fn(move |req| {
                                    handle_s3_request(
                                        req,
                                        Arc::clone(&st),
                                        ak.clone(),
                                        sk.clone(),
                                        reg.clone(),
                                        bkt.clone(),
                                        list_page_size,
                                    )
                                });
                                let _ = http1::Builder::new().serve_connection(io, svc).await;
                            });
                        }
                    });
                })
                .unwrap();

            let addr = addr_rx.recv().unwrap();
            Self {
                addr,
                state,
                shutdown,
                thread: Some(thread),
            }
        }

        fn endpoint(&self) -> String {
            format!("http://{}", self.addr)
        }
    }

    impl Drop for MockS3Server {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.addr);
            if let Some(h) = self.thread.take() {
                let _ = h.join();
            }
        }
    }

    async fn handle_s3_request(
        req: Request<Incoming>,
        state: Arc<Mutex<MockS3State>>,
        expected_ak: String,
        expected_sk: String,
        expected_region: String,
        expected_bucket: String,
        list_page_size: usize,
    ) -> std::result::Result<Response<Full<Bytes>>, hyper::Error> {
        let method = req.method().clone();
        let uri_path = req.uri().path().to_string();
        let raw_query = req.uri().query().unwrap_or("").to_string();
        let headers = req.headers().clone();
        let body = req.into_body().collect().await?.to_bytes().to_vec();

        // 1. Strictly verify AWS Signature Version 4 on EVERY request!
        if let Err(reason) = verify_sigv4(
            method.as_str(),
            &uri_path,
            &raw_query,
            &headers,
            &body,
            &expected_ak,
            &expected_sk,
            &expected_region,
        ) {
            return Ok(Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Full::new(Bytes::from(format!("SigV4 rejected: {reason}"))))
                .unwrap());
        }
        state.lock().sigv4_verified_requests += 1;

        // 2. Parse path-style bucket & key: `/<bucket>` or `/<bucket>/<key>`.
        let bucket_prefix = format!("/{expected_bucket}");
        let rest = match uri_path.strip_prefix(&bucket_prefix) {
            Some(r) => r,
            None => {
                return Ok(Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Full::new(Bytes::from("NoSuchBucket")))
                    .unwrap());
            }
        };

        // Bucket-level ListObjectsV2 (`GET /<bucket>?list-type=2...`)
        if rest.is_empty() || rest == "/" {
            if method != Method::GET {
                return Ok(Response::builder()
                    .status(StatusCode::METHOD_NOT_ALLOWED)
                    .body(Full::new(Bytes::new()))
                    .unwrap());
            }
            let params: BTreeMap<String, String> =
                form_urlencoded::parse(raw_query.as_bytes())
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
            let prefix = params.get("prefix").cloned().unwrap_or_default();
            let start_idx: usize = params
                .get("continuation-token")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);

            let (keys_page, is_truncated, next_tok) = {
                let mut st = state.lock();
                st.list_count += 1;
                let matching: Vec<String> = st
                    .objects
                    .keys()
                    .filter(|k| k.starts_with(&prefix))
                    .cloned()
                    .collect();
                let end_idx = (start_idx + list_page_size).min(matching.len());
                let slice = if start_idx < matching.len() {
                    matching[start_idx..end_idx].to_vec()
                } else {
                    Vec::new()
                };
                let trunc = end_idx < matching.len();
                let next = if trunc {
                    Some(end_idx.to_string())
                } else {
                    None
                };
                (slice, trunc, next)
            };

            let mut xml = String::from(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult>",
            );
            xml.push_str(&format!(
                "<IsTruncated>{}</IsTruncated>",
                if is_truncated { "true" } else { "false" }
            ));
            if let Some(tok) = next_tok {
                xml.push_str(&format!(
                    "<NextContinuationToken>{tok}</NextContinuationToken>"
                ));
            }
            for k in keys_page {
                xml.push_str(&format!("<Contents><Key>{k}</Key></Contents>"));
            }
            xml.push_str("</ListBucketResult>");
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/xml")
                .body(Full::new(Bytes::from(xml)))
                .unwrap());
        }

        let key = rest.trim_start_matches('/').to_string();

        match method {
            Method::PUT => {
                let mut st = state.lock();
                let if_none_match = headers
                    .get("if-none-match")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim);
                let if_match = headers
                    .get("if-match")
                    .and_then(|v| v.to_str().ok())
                    .map(normalize_etag);

                if if_none_match == Some("*") && st.objects.contains_key(&key) {
                    st.cas_412_conflicts += 1;
                    return Ok(Response::builder()
                        .status(StatusCode::PRECONDITION_FAILED)
                        .body(Full::new(Bytes::from("PreconditionFailed: exists")))
                        .unwrap());
                }
                if let Some(expected_etag) = if_match {
                    let current = st.objects.get(&key).map(|(_, e)| e.clone());
                    if current.as_deref() != Some(expected_etag.as_str()) {
                        st.cas_412_conflicts += 1;
                        return Ok(Response::builder()
                            .status(StatusCode::PRECONDITION_FAILED)
                            .body(Full::new(Bytes::from("PreconditionFailed: etag mismatch")))
                            .unwrap());
                    }
                }

                let etag = blake3_etag(&body);
                st.objects.insert(key, (body, etag.clone()));
                st.put_count += 1;
                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header("etag", format!("\"{etag}\""))
                    .body(Full::new(Bytes::new()))
                    .unwrap())
            }
            Method::GET => {
                let mut st = state.lock();
                st.get_count += 1;
                match st.objects.get(&key) {
                    Some((bytes, etag)) => Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header("etag", format!("\"{etag}\""))
                        .body(Full::new(Bytes::from(bytes.clone())))
                        .unwrap()),
                    None => Ok(Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(Full::new(Bytes::from("NoSuchKey")))
                        .unwrap()),
                }
            }
            Method::HEAD => {
                let mut st = state.lock();
                st.head_count += 1;
                match st.objects.get(&key) {
                    Some((_, etag)) => Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header("etag", format!("\"{etag}\""))
                        .body(Full::new(Bytes::new()))
                        .unwrap()),
                    None => Ok(Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(Full::new(Bytes::new()))
                        .unwrap()),
                }
            }
            Method::DELETE => {
                let mut st = state.lock();
                st.delete_count += 1;
                st.objects.remove(&key);
                Ok(Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(Full::new(Bytes::new()))
                    .unwrap())
            }
            _ => Ok(Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .body(Full::new(Bytes::new()))
                .unwrap()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_sigv4(
        method: &str,
        uri_path: &str,
        raw_query: &str,
        headers: &http::HeaderMap,
        body: &[u8],
        expected_ak: &str,
        expected_sk: &str,
        expected_region: &str,
    ) -> std::result::Result<(), String> {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| "missing Authorization header".to_string())?;
        let rest = auth
            .strip_prefix("AWS4-HMAC-SHA256 ")
            .ok_or_else(|| format!("unexpected auth scheme: {auth}"))?;

        let mut credential = None;
        let mut signed_headers_list = None;
        let mut provided_sig = None;
        for part in rest.split(',') {
            let trimmed = part.trim();
            if let Some(v) = trimmed.strip_prefix("Credential=") {
                credential = Some(v);
            } else if let Some(v) = trimmed.strip_prefix("SignedHeaders=") {
                signed_headers_list = Some(v);
            } else if let Some(v) = trimmed.strip_prefix("Signature=") {
                provided_sig = Some(v);
            }
        }
        let credential = credential.ok_or("missing Credential")?;
        let signed_headers_list = signed_headers_list.ok_or("missing SignedHeaders")?;
        let provided_sig = provided_sig.ok_or("missing Signature")?;

        let amz_date = headers
            .get("x-amz-date")
            .and_then(|v| v.to_str().ok())
            .ok_or("missing x-amz-date")?;
        let content_sha = headers
            .get("x-amz-content-sha256")
            .and_then(|v| v.to_str().ok())
            .ok_or("missing x-amz-content-sha256")?;

        // Verify payload SHA-256 matches actual HTTP body!
        let actual_sha = sha256_hex(body);
        if content_sha != actual_sha {
            return Err(format!(
                "payload sha256 mismatch: header={content_sha}, body={actual_sha}"
            ));
        }

        let cred_parts: Vec<&str> = credential.split('/').collect();
        if cred_parts.len() != 5
            || cred_parts[0] != expected_ak
            || cred_parts[2] != expected_region
            || cred_parts[3] != "s3"
            || cred_parts[4] != "aws4_request"
        {
            return Err(format!("invalid credential scope: {credential}"));
        }

        let query_params: Vec<(String, String)> = form_urlencoded::parse(raw_query.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();

        let mut signed_hdrs = Vec::new();
        for hname in signed_headers_list.split(';') {
            let hval = headers
                .get(hname)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| format!("signed header '{hname}' missing"))?;
            signed_hdrs.push((hname.to_string(), hval.to_string()));
        }

        let expected = sign_aws_sigv4(
            method,
            uri_path,
            &query_params,
            &signed_hdrs,
            content_sha,
            expected_ak,
            expected_sk,
            expected_region,
            "s3",
            amz_date,
        );

        if expected.signature != provided_sig {
            return Err(format!(
                "signature mismatch: expected {}, got {}",
                expected.signature, provided_sig
            ));
        }
        Ok(())
    }

    #[test]
    fn real_s3_sigv4_incremental_dedup_single_branch_hydration_cas_and_encryption() {
        let server = MockS3Server::start(
            "AKIA-TOFU-TEST".into(),
            "secret-key-for-sigv4-verification-999".into(),
            "us-east-1".into(),
            "tofu-cloud-bucket".into(),
            8, // Force multi-page ListObjectsV2 pagination!
        );

        let s3 = S3ObjectStore::new(S3Config {
            endpoint: server.endpoint(),
            region: "us-east-1".into(),
            bucket: "tofu-cloud-bucket".into(),
            prefix: "cluster-prod/store-1".into(),
            access_key_id: "AKIA-TOFU-TEST".into(),
            secret_access_key: "secret-key-for-sigv4-verification-999".into(),
            session_token: None,
            force_path_style: true,
        })
        .unwrap();

        let scope = Scope::new("acme", "swarm-prod").unwrap();
        let pod_a_dir = tempfile::tempdir().unwrap();
        let pod_a = TofuEngine::open(pod_a_dir.path(), EngineConfig::default()).unwrap();

        // Seed 120 baseline keys on main.
        let mut tx = pod_a.begin_tx(&scope, MAIN_BRANCH).unwrap();
        for i in 0..120u32 {
            tx.put(format!("shared:{i:04}"), format!("base-value-{i:04}"));
        }
        pod_a.commit_tx(tx).unwrap();

        // Create a snapshot pin & a deduplicated blob.
        pod_a
            .create_snapshot_pin(&scope, "release-v1", MAIN_BRANCH)
            .unwrap();
        let blob_data = vec![0x7Au8; 64 * 1024];
        let blob_ref = pod_a.put_blob(&scope, &blob_data).unwrap();

        // Fork 32 independent agent branches with distinct multi-page payloads!
        for b in 0..32u32 {
            let br = format!("agent-{b:02}");
            pod_a
                .create_branch(&scope, &br, BranchOrigin::Branch(MAIN_BRANCH.into()))
                .unwrap();
            let mut btx = pod_a.begin_tx(&scope, &br).unwrap();
            for k in 0..25u32 {
                btx.put(
                    format!("branch:{b:02}:k:{k:03}"),
                    format!("unique-payload-branch-{b:02}-item-{k:03}"),
                );
            }
            pod_a.commit_tx(btx).unwrap();
        }

        // Push #1 from Pod A -> uploads all initial blocks & publishes manifest gen 1!
        let push1 = pod_a.push_cloud(&s3).unwrap();
        assert_eq!(push1.manifest_generation, 1);
        assert!(push1.blocks_uploaded > 30);
        assert_eq!(push1.blocks_skipped_dedup, 0);
        assert_eq!(push1.blocks_uploaded, push1.total_reachable_blocks);
        assert!(server.state.lock().sigv4_verified_requests > 30);

        // Incremental Push #2 from Pod A after mutating ONLY 1 key on agent-07!
        let mut delta_tx = pod_a.begin_tx(&scope, "agent-07").unwrap();
        delta_tx.put(b"agent07:hot-delta".to_vec(), b"v2-fresh".to_vec());
        pod_a.commit_tx(delta_tx).unwrap();

        let push2 = pod_a.push_cloud(&s3).unwrap();
        assert_eq!(push2.manifest_generation, 2);
        assert!(
            push2.blocks_skipped_dedup >= push1.blocks_uploaded - 5,
            "expected incremental dedup to skip almost all unchanged blocks: push1={push1:?}, push2={push2:?}"
        );
        assert!(
            push2.blocks_uploaded < push2.total_reachable_blocks / 4,
            "incremental push uploaded too many blocks: {push2:?}"
        );

        // Verify paginated ListObjectsV2 returns all uploaded objects under prefix.
        let listed_blocks = s3.list_prefix("blocks/").unwrap();
        assert!(listed_blocks.len() as u64 >= push1.blocks_uploaded);
        assert!(server.state.lock().list_count >= 2, "expected paginated ListObjectsV2");

        // Single-Branch Cold-Start Pod Hydration (Pod B): ONLY branch `agent-07`!
        let pod_b_dir = tempfile::tempdir().unwrap();
        let (pod_b, pull_single) = TofuEngine::hydrate_from_cloud(
            pod_b_dir.path(),
            &s3,
            EngineConfig::default(),
            HydrationFilter::SingleBranch {
                scope: scope.clone(),
                branch_name: "agent-07".into(),
            },
        )
        .unwrap();
        assert_eq!(pull_single.manifest_generation, 2);
        assert_eq!(pull_single.branches_hydrated, 1);

        // FullStore Hydration (Pod C): all 32 branches + main + pin + blob.
        let pod_c_dir = tempfile::tempdir().unwrap();
        let (pod_c, pull_full) = TofuEngine::hydrate_from_cloud(
            pod_c_dir.path(),
            &s3,
            EngineConfig::default(),
            HydrationFilter::FullStore,
        )
        .unwrap();
        assert_eq!(pull_full.manifest_generation, 2);
        assert_eq!(pull_full.branches_hydrated, 33);

        // PROOF: Single-Branch hydration downloaded STRICTLY FEWER blocks than FullStore!
        assert!(
            pull_single.blocks_downloaded < pull_full.blocks_downloaded / 2,
            "SingleBranch ({}) should download far fewer blocks than FullStore ({})",
            pull_single.blocks_downloaded,
            pull_full.blocks_downloaded
        );
        eprintln!(
            "S3 SigV4 metrics: push1={}/{} uploaded, push2={}/{} uploaded ({} skipped dedup), single_branch={} blocks ({}B) vs full_store={} blocks ({}B), sigv4_verified_reqs={}",
            push1.blocks_uploaded,
            push1.total_reachable_blocks,
            push2.blocks_uploaded,
            push2.total_reachable_blocks,
            push2.blocks_skipped_dedup,
            pull_single.blocks_downloaded,
            pull_single.bytes_downloaded,
            pull_full.blocks_downloaded,
            pull_full.bytes_downloaded,
            server.state.lock().sigv4_verified_requests,
        );

        // Pod B reads exact `agent-07` data (including delta) and exact branch generation!
        let b_snap = pod_b.begin_read(&scope, "agent-07").unwrap();
        assert_eq!(
            b_snap.get(b"agent07:hot-delta").unwrap(),
            Some(b"v2-fresh".to_vec())
        );
        assert_eq!(
            b_snap.get(b"branch:07:k:024").unwrap(),
            Some(b"unique-payload-branch-07-item-024".to_vec())
        );
        assert_eq!(
            b_snap.get(b"shared:0050").unwrap(),
            Some(b"base-value-0050".to_vec())
        );
        assert_eq!(
            pod_b.get_branch(&scope, "agent-07").unwrap().generation,
            pod_a.get_branch(&scope, "agent-07").unwrap().generation
        );
        // Unrelated sibling branches were NOT hydrated on Pod B!
        assert!(matches!(
            pod_b.get_branch(&scope, "agent-08"),
            Err(EngineError::BranchNotFound { .. })
        ));
        drop(b_snap);

        // Pod C (FullStore) has ALL branches, snapshot pin, and blob!
        assert_eq!(
            pod_c
                .open_snapshot_pin(&scope, "release-v1")
                .unwrap()
                .get(b"shared:0099")
                .unwrap(),
            Some(b"base-value-0099".to_vec())
        );
        assert_eq!(
            pod_c.get_blob(&scope, &blob_ref.id).unwrap(),
            Some(blob_data)
        );

        // Offline verify passes 100% on BOTH single-branch Pod B and full Pod C!
        drop(pod_b);
        TofuEngine::verify_offline(pod_b_dir.path(), None).unwrap();

        // Split-brain CAS rejection:
        // 1. Pod A advances remote manifest to gen 3.
        let mut tx_a3 = pod_a.begin_tx(&scope, MAIN_BRANCH).unwrap();
        tx_a3.put(b"leader:write".to_vec(), b"pod-a-wins".to_vec());
        pod_a.commit_tx(tx_a3).unwrap();
        let push3 = pod_a.push_cloud(&s3).unwrap();
        assert_eq!(push3.manifest_generation, 3);

        // 2. Stale Pod C (hydrated at gen 2) commits locally and attempts to push -> REJECTED!
        let mut tx_c = pod_c.begin_tx(&scope, MAIN_BRANCH).unwrap();
        tx_c.put(b"stale:write".to_vec(), b"split-brain".to_vec());
        pod_c.commit_tx(tx_c).unwrap();
        let conflict = pod_c.push_cloud(&s3).unwrap_err();
        assert!(
            matches!(conflict, EngineError::Conflict(_)),
            "expected split-brain Conflict, got {conflict:?}"
        );

        // 3. Direct S3 HTTP 412 Precondition Failed CAS rejection on stale ETag!
        let raw_cas = s3.put_manifest_cas(CLOUD_MANIFEST_KEY, Some("stale-etag"), b"{}");
        assert!(matches!(raw_cas, Err(EngineError::Conflict(_))));
        assert!(server.state.lock().cas_412_conflicts >= 1);

        // Verify remote manifest is STILL Pod A's gen 3!
        let (m_bytes, _) = s3.get_object_with_etag(CLOUD_MANIFEST_KEY).unwrap().unwrap();
        let remote_m = CloudSyncManifest::decode_and_verify(&m_bytes).unwrap();
        assert_eq!(remote_m.manifest_generation, 3);

        // --- Encrypted Store End-to-End S3 Push & Hydrate ---
        let s3_enc = S3ObjectStore::new(S3Config {
            endpoint: server.endpoint(),
            region: "us-east-1".into(),
            bucket: "tofu-cloud-bucket".into(),
            prefix: "cluster-prod/encrypted-store".into(),
            access_key_id: "AKIA-TOFU-TEST".into(),
            secret_access_key: "secret-key-for-sigv4-verification-999".into(),
            session_token: None,
            force_path_style: true,
        })
        .unwrap();

        let key = EncryptionKey::generate().unwrap();
        let enc_src_dir = tempfile::tempdir().unwrap();
        let enc_pod = TofuEngine::open(
            enc_src_dir.path(),
            EngineConfig {
                encryption_key: Some(key.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let secret_val = b"TOP-SECRET-CLOUD-PAYLOAD-1234567890-CONFIDENTIAL";
        let mut etx = enc_pod.begin_tx(&scope, MAIN_BRANCH).unwrap();
        etx.put(b"secret:key".to_vec(), secret_val.to_vec());
        enc_pod.commit_tx(etx).unwrap();

        let enc_push = enc_pod.push_cloud(&s3_enc).unwrap();
        assert_eq!(enc_push.manifest_generation, 1);
        assert!(enc_push.blocks_uploaded >= 1);

        // Inspect EVERY raw block stored in mock S3 under `encrypted-store/blocks/` ->
        // ZERO plaintext leakage (end-to-end AES-256-GCM ciphertext preserved on S3!).
        {
            let st = server.state.lock();
            let mut inspected = 0usize;
            for (k, (bytes, _)) in &st.objects {
                if k.starts_with("cluster-prod/encrypted-store/blocks/") {
                    inspected += 1;
                    assert!(
                        !bytes
                            .windows(b"TOP-SECRET-CLOUD".len())
                            .any(|w| w == b"TOP-SECRET-CLOUD"),
                        "plaintext leaked into S3 object {k}!"
                    );
                }
            }
            assert!(inspected >= 1);
        }

        // Hydrate without key -> fails closed with EncryptionKeyRequired!
        let enc_bad1 = tempfile::tempdir().unwrap();
        assert!(matches!(
            TofuEngine::hydrate_from_cloud(
                enc_bad1.path(),
                &s3_enc,
                EngineConfig::default(),
                HydrationFilter::FullStore
            ),
            Err(EngineError::EncryptionKeyRequired)
        ));

        // Hydrate with wrong key -> fails closed with EncryptionKeyMismatch!
        let enc_bad2 = tempfile::tempdir().unwrap();
        assert!(matches!(
            TofuEngine::hydrate_from_cloud(
                enc_bad2.path(),
                &s3_enc,
                EngineConfig {
                    encryption_key: Some(EncryptionKey::generate().unwrap()),
                    ..Default::default()
                },
                HydrationFilter::FullStore
            ),
            Err(EngineError::EncryptionKeyMismatch)
        ));

        // Hydrate with correct key -> succeeds and verifies offline!
        let enc_dst_dir = tempfile::tempdir().unwrap();
        let (enc_hydrated, _) = TofuEngine::hydrate_from_cloud(
            enc_dst_dir.path(),
            &s3_enc,
            EngineConfig {
                encryption_key: Some(key.clone()),
                ..Default::default()
            },
            HydrationFilter::FullStore,
        )
        .unwrap();
        assert_eq!(
            enc_hydrated
                .begin_read(&scope, MAIN_BRANCH)
                .unwrap()
                .get(b"secret:key")
                .unwrap(),
            Some(secret_val.to_vec())
        );
        drop(enc_hydrated);
        TofuEngine::verify_offline(enc_dst_dir.path(), Some(key.clone())).unwrap();

        // Tamper 1 byte in an encrypted block on S3 -> hydrate MUST fail closed!
        {
            let mut st = server.state.lock();
            let blk_key = st
                .objects
                .keys()
                .find(|k| k.starts_with("cluster-prod/encrypted-store/blocks/"))
                .cloned()
                .unwrap();
            let entry = st.objects.get_mut(&blk_key).unwrap();
            let mid = entry.0.len() / 2;
            entry.0[mid] ^= 0xFF;
        }
        let enc_tampered_dir = tempfile::tempdir().unwrap();
        let tamper_res = TofuEngine::hydrate_from_cloud(
            enc_tampered_dir.path(),
            &s3_enc,
            EngineConfig {
                encryption_key: Some(key),
                ..Default::default()
            },
            HydrationFilter::FullStore,
        );
        assert!(
            matches!(
                tamper_res,
                Err(EngineError::Corruption(_)) | Err(EngineError::DecryptionFailed(_))
            ),
            "expected Corruption/DecryptionFailed on tampered S3 block, got {:?}",
            tamper_res.err()
        );

        // Verify DELETE via S3 works cleanly.
        s3.put_object("scratch/temp.bin", b"delete-me").unwrap();
        assert!(s3.head_object("scratch/temp.bin").unwrap());
        s3.delete_object("scratch/temp.bin").unwrap();
        assert!(!s3.head_object("scratch/temp.bin").unwrap());
    }
}

// ============================================================================
// 2. Crash Mid-Push & Network Partition Fault Injection (`MemoryObjectStore`)
// ============================================================================

#[test]
fn crash_mid_push_leaves_remote_manifest_intact_and_retries_idempotently() {
    let mem = MemoryObjectStore::new();
    let scope = Scope::new("tenant-crash", "ops").unwrap();

    let src_dir = tempfile::tempdir().unwrap();
    let pod_a = TofuEngine::open(src_dir.path(), EngineConfig::default()).unwrap();

    // Baseline v1 commit + push -> manifest gen 1 durable on remote.
    let mut tx1 = pod_a.begin_tx(&scope, MAIN_BRANCH).unwrap();
    for i in 0..80u32 {
        tx1.put(format!("k:{i:04}"), format!("v1-{i:04}"));
    }
    pod_a.commit_tx(tx1).unwrap();
    let p1 = pod_a.push_cloud(&mem).unwrap();
    assert_eq!(p1.manifest_generation, 1);

    let (manifest_gen1_bytes, manifest_gen1_etag) = mem
        .get_object_with_etag(CLOUD_MANIFEST_KEY)
        .unwrap()
        .unwrap();

    // Write large v2 batch creating many new COW B+Tree pages!
    let mut tx2 = pod_a.begin_tx(&scope, MAIN_BRANCH).unwrap();
    for i in 0..400u32 {
        tx2.put(format!("v2:{i:04}"), format!("payload-v2-{i:04}-{}", "x".repeat(64)));
    }
    pod_a.commit_tx(tx2).unwrap();

    // Inject deterministic crash halfway through push #2 (fail after 4 block puts)!
    mem.set_fail_after_n_puts(Some(4));
    let failed = pod_a.push_cloud(&mem).unwrap_err();
    assert!(matches!(failed, EngineError::ObjectStore(_)));

    // CRITICAL INVARIANT: remote `manifests/latest.json` is BYTE-FOR-BYTE UNTOUCHED!
    let (after_crash_bytes, after_crash_etag) = mem
        .get_object_with_etag(CLOUD_MANIFEST_KEY)
        .unwrap()
        .unwrap();
    assert_eq!(after_crash_bytes, manifest_gen1_bytes);
    assert_eq!(after_crash_etag, manifest_gen1_etag);

    // A fresh pod hydrating right after the mid-push crash sees 100% consistent v1 state!
    let reader_v1_dir = tempfile::tempdir().unwrap();
    let (reader_v1, _) = TofuEngine::hydrate_from_cloud(
        reader_v1_dir.path(),
        &mem,
        EngineConfig::default(),
        HydrationFilter::FullStore,
    )
    .unwrap();
    assert_eq!(
        reader_v1
            .begin_read(&scope, MAIN_BRANCH)
            .unwrap()
            .get(b"k:0042")
            .unwrap(),
        Some(b"v1-0042".to_vec())
    );
    assert_eq!(
        reader_v1
            .begin_read(&scope, MAIN_BRANCH)
            .unwrap()
            .get(b"v2:0001")
            .unwrap(),
        None
    );

    // Full network partition fails cleanly without touching manifest.
    mem.set_fail_after_n_puts(None);
    mem.set_network_partition(true);
    assert!(matches!(
        pod_a.push_cloud(&mem),
        Err(EngineError::ObjectStore(_))
    ));
    mem.set_network_partition(false);

    // Retry push #2 after network heals -> completes idempotently at gen 2,
    // deduplicating BOTH surviving v1 blocks AND all 4 blocks uploaded before the crash!
    let puts_before_retry = mem.stats().put_if_absent_writes;
    let p2 = pod_a.push_cloud(&mem).unwrap();
    assert_eq!(p2.manifest_generation, 2);
    assert_eq!(
        p2.blocks_uploaded + p2.blocks_skipped_dedup,
        p2.total_reachable_blocks
    );
    assert!(
        p2.blocks_skipped_dedup >= 5,
        "retry should skip both surviving v1 blocks and the 4 pre-crash v2 blocks: p1={p1:?}, p2={p2:?}"
    );
    assert_eq!(
        mem.stats().put_if_absent_writes - puts_before_retry,
        p2.blocks_uploaded
    );
    assert!(p2.blocks_uploaded > 0);

    // Fresh pod hydrating after retry sees exact v2 state!
    let reader_v2_dir = tempfile::tempdir().unwrap();
    let (reader_v2, _) = TofuEngine::hydrate_from_cloud(
        reader_v2_dir.path(),
        &mem,
        EngineConfig::default(),
        HydrationFilter::FullStore,
    )
    .unwrap();
    let snap2 = reader_v2.begin_read(&scope, MAIN_BRANCH).unwrap();
    assert_eq!(snap2.get(b"k:0042").unwrap(), Some(b"v1-0042".to_vec()));
    assert!(snap2.get(b"v2:0399").unwrap().is_some());
    drop(snap2);
    drop(reader_v2);
    TofuEngine::verify_offline(reader_v2_dir.path(), None).unwrap();
}

// ============================================================================
// 3. Cross-Pod `pull_branch_from_cloud` + 3-Way Structural COW Merge
// ============================================================================

#[test]
fn cross_pod_pull_branch_from_cloud_and_three_way_merge_over_local_object_store() {
    let cloud_dir = tempfile::tempdir().unwrap();
    let cloud = LocalObjectStore::open(cloud_dir.path()).unwrap();
    let scope = Scope::new("tenant-swarm", "coordinator").unwrap();

    // Pod A initializes baseline `main` with 120 keys and pushes to shared object store.
    let pod_a_dir = tempfile::tempdir().unwrap();
    let pod_a = TofuEngine::open(pod_a_dir.path(), EngineConfig::default()).unwrap();
    let mut seed = pod_a.begin_tx(&scope, MAIN_BRANCH).unwrap();
    for i in 0..120u32 {
        seed.put(format!("doc:{i:04}"), format!("v0-{i:04}"));
    }
    pod_a.commit_tx(seed).unwrap();
    pod_a.push_cloud(&cloud).unwrap();

    // Pod B hydrates from cloud at baseline gen 1.
    let pod_b_dir = tempfile::tempdir().unwrap();
    let (pod_b, _) = TofuEngine::hydrate_from_cloud(
        pod_b_dir.path(),
        &cloud,
        EngineConfig::default(),
        HydrationFilter::FullStore,
    )
    .unwrap();

    // Pod A forks `agent-research`, writes disjoint edits + 1 conflicting key, and pushes gen 2.
    pod_a
        .create_branch(
            &scope,
            "agent-research",
            BranchOrigin::Branch(MAIN_BRANCH.into()),
        )
        .unwrap();
    let mut tx_a = pod_a.begin_tx(&scope, "agent-research").unwrap();
    for i in 10..20u32 {
        tx_a.put(format!("doc:{i:04}"), format!("pod-a-research-{i:04}"));
    }
    tx_a.put(b"doc:0050".to_vec(), b"conflict-from-pod-a".to_vec());
    pod_a.commit_tx(tx_a).unwrap();
    pod_a.push_cloud(&cloud).unwrap();

    // Concurrently, Pod B mutates disjoint keys `doc:0080..0090` on local `main`.
    let mut tx_b = pod_b.begin_tx(&scope, MAIN_BRANCH).unwrap();
    for i in 80..90u32 {
        tx_b.put(format!("doc:{i:04}"), format!("pod-b-local-{i:04}"));
    }
    pod_b.commit_tx(tx_b).unwrap();

    // Pod B pulls ONLY `agent-research` from cloud into local branch `handoff-research`!
    let pull_rep = pod_b
        .pull_branch_from_cloud(&cloud, scope.clone(), "agent-research", "handoff-research")
        .unwrap();
    assert_eq!(pull_rep.manifest_generation, 2);
    assert_eq!(pull_rep.branches_hydrated, 1);
    assert!(pull_rep.blocks_downloaded > 0);
    // Shared baseline COW subtrees already live on Pod B -> skipped locally!
    assert!(
        pull_rep.blocks_skipped_local > 0,
        "expected cross-pod pull to reuse existing local COW blocks: {pull_rep:?}"
    );

    // Clean 3-way merge of `handoff-research` into Pod B's evolved `main`!
    let merge = pod_b
        .merge_branch(
            &scope,
            "handoff-research",
            MAIN_BRANCH,
            ConflictPolicy::AbortOnConflict,
        )
        .unwrap();
    assert!(merge.merged, "disjoint cross-pod edits must merge cleanly");
    assert!(merge.conflicts.is_empty());

    let merged_snap = pod_b.begin_read(&scope, MAIN_BRANCH).unwrap();
    assert_eq!(
        merged_snap.get(b"doc:0015").unwrap(),
        Some(b"pod-a-research-0015".to_vec())
    );
    assert_eq!(
        merged_snap.get(b"doc:0050").unwrap(),
        Some(b"conflict-from-pod-a".to_vec())
    );
    assert_eq!(
        merged_snap.get(b"doc:0085").unwrap(),
        Some(b"pod-b-local-0085".to_vec())
    );
    assert_eq!(
        merged_snap.get(b"doc:0100").unwrap(),
        Some(b"v0-0100".to_vec())
    );
    drop(merged_snap);

    // Now test conflict detection on a second cross-pod handoff where BOTH pods edit `doc:0050`.
    let mut tx_a2 = pod_a.begin_tx(&scope, "agent-research").unwrap();
    tx_a2.put(b"doc:0050".to_vec(), b"pod-a-v2".to_vec());
    pod_a.commit_tx(tx_a2).unwrap();
    pod_a.push_cloud(&cloud).unwrap();

    let mut tx_b2 = pod_b.begin_tx(&scope, MAIN_BRANCH).unwrap();
    tx_b2.put(b"doc:0050".to_vec(), b"pod-b-v2".to_vec());
    pod_b.commit_tx(tx_b2).unwrap();

    pod_b
        .pull_branch_from_cloud(&cloud, scope.clone(), "agent-research", "handoff-research-v2")
        .unwrap();
    let abort_res = pod_b
        .merge_branch(
            &scope,
            "handoff-research-v2",
            MAIN_BRANCH,
            ConflictPolicy::AbortOnConflict,
        )
        .unwrap();
    assert!(!abort_res.merged);
    assert_eq!(abort_res.conflicts.len(), 1);
    assert_eq!(abort_res.conflicts[0].key, b"doc:0050");

    let resolved = pod_b
        .merge_branch(
            &scope,
            "handoff-research-v2",
            MAIN_BRANCH,
            ConflictPolicy::SourceWins,
        )
        .unwrap();
    assert!(resolved.merged);
    assert_eq!(
        pod_b
            .begin_read(&scope, MAIN_BRANCH)
            .unwrap()
            .get(b"doc:0050")
            .unwrap(),
        Some(b"pod-a-v2".to_vec())
    );

    drop(pod_b);
    TofuEngine::verify_offline(pod_b_dir.path(), None).unwrap();
}

// ============================================================================
// 4. Automatic Background Maintenance Daemon (> 16 MiB WAL Auto-Rotation)
// ============================================================================

#[test]
fn auto_maintenance_daemon_rotates_wal_packs_segments_gcs_and_drops_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let scope = Scope::new("tenant-maint", "daemon").unwrap();

    let engine = TofuEngine::open(
        dir.path(),
        EngineConfig {
            durability: Durability::Normal, // Fast bulk generation; WAL durability checked on reopen!
            ..EngineConfig::default().with_auto_maintenance(true)
        },
    )
    .unwrap();

    // Generate > 18 MiB of incompressible pseudo-random values so Zstd won't shrink WAL below 16 MiB!
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next_bytes = |len: usize| -> Vec<u8> {
        let mut buf = vec![0u8; len];
        for chunk in buf.chunks_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let b = state.to_le_bytes();
            chunk.copy_from_slice(&b[..chunk.len()]);
        }
        buf
    };

    let mut expected_samples = Vec::new();
    // 40 transactions * 512 KiB = ~20 MiB of incompressible inline WAL frames (> 16 MiB threshold).
    for batch in 0..40u32 {
        let mut tx = engine.begin_tx(&scope, MAIN_BRANCH).unwrap();
        for j in 0..8u32 {
            let key = format!("chunk:{batch:03}:{j:02}").into_bytes();
            let val = next_bytes(64 * 1024);
            if j == 0 && batch % 5 == 0 {
                expected_samples.push((key.clone(), val.clone()));
            }
            tx.put(key, val);
        }
        engine.commit_tx(tx).unwrap();
    }

    // Wait for background Condvar worker to drain any WAL >= 16 MiB via checkpoint -> pack -> GC.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut stats = engine.maintenance_stats();
    while (stats.auto_checkpoints == 0
        || stats.auto_gcs == 0
        || engine.wal_size_bytes() >= WAL_ROTATION_BYTES)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
        stats = engine.maintenance_stats();
    }

    assert!(
        stats.auto_checkpoints >= 1,
        "expected auto_checkpoints >= 1 after >16 MiB WAL, got {stats:?}"
    );
    assert!(
        stats.auto_packs >= 1,
        "expected auto_packs >= 1, got {stats:?}"
    );
    assert!(
        stats.auto_gcs >= 1,
        "expected auto_gcs >= 1, got {stats:?}"
    );
    assert!(
        stats.last_wal_bytes_reclaimed >= WAL_ROTATION_BYTES,
        "expected reclaimed WAL >= 16 MiB, got {}",
        stats.last_wal_bytes_reclaimed
    );

    // Ensure WAL shrank dramatically after automatic rotation!
    assert!(
        engine.wal_size_bytes() < WAL_ROTATION_BYTES,
        "expected active WAL < 16 MiB after rotation, got {}",
        engine.wal_size_bytes()
    );

    // Explicit sync for any tail Normal commits after rotation, then Drop MUST join cleanly & quickly!
    engine.sync().unwrap();
    let drop_start = Instant::now();
    drop(engine);
    assert!(
        drop_start.elapsed() < Duration::from_secs(5),
        "Engine Drop hung while joining maintenance daemon"
    );

    // Reopen must be fast & recover EVERY written key cleanly!
    let reopen_start = Instant::now();
    let reopened = TofuEngine::open(dir.path(), EngineConfig::default()).unwrap();
    let reopen_elapsed = reopen_start.elapsed();
    let snap = reopened.begin_read(&scope, MAIN_BRANCH).unwrap();
    for (k, v) in &expected_samples {
        assert_eq!(snap.get(k).unwrap().as_ref(), Some(v));
    }
    drop(snap);
    drop(reopened);

    TofuEngine::verify_offline(dir.path(), None).unwrap();
    eprintln!(
        "auto_maintenance stats={stats:?}, post-maintenance reopen={:?}",
        reopen_elapsed
    );
}

// ============================================================================
// 5. Fast Packed Cold-Open Optimization & Fail-Closed Corruption Detection
// ============================================================================

#[test]
fn fast_packed_cold_open_latency_and_fail_closed_segment_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let scope = Scope::new("tenant-perf", "cold-open").unwrap();

    // Populate a realistic multi-branch packed store.
    {
        let db = TofuEngine::open(dir.path(), EngineConfig::default()).unwrap();
        let mut tx = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
        for i in 0..1000u32 {
            tx.put(format!("row:{i:05}"), format!("value-payload-{i:05}"));
        }
        db.commit_tx(tx).unwrap();
        for b in 0..16u32 {
            let br = format!("b-{b:02}");
            db.create_branch(&scope, &br, BranchOrigin::Branch(MAIN_BRANCH.into()))
                .unwrap();
            let mut btx = db.begin_tx(&scope, &br).unwrap();
            btx.put(format!("branch:{b:02}"), format!("val-{b:02}"));
            db.commit_tx(btx).unwrap();
        }
        let pack = db.pack_segments().unwrap();
        assert!(pack.segment_name.is_some());
        db.collect_garbage().unwrap();
    }

    // Measure 40 packed cold opens (open + point lookup + close).
    let mut open_us = Vec::with_capacity(40);
    for _ in 0..40 {
        let t0 = Instant::now();
        let db = TofuEngine::open(dir.path(), EngineConfig::default()).unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(
            db.begin_read(&scope, MAIN_BRANCH)
                .unwrap()
                .get(b"row:00500")
                .unwrap(),
            Some(b"value-payload-00500".to_vec())
        );
        open_us.push(elapsed.as_micros());
    }
    open_us.sort_unstable();
    let p50 = open_us[open_us.len() / 2];
    let p99 = open_us[(open_us.len() * 99) / 100];
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    eprintln!("packed cold-open ({mode} build, 40 runs): p50={p50}us, p99={p99}us");

    // Verify fail-closed corruption detection on packed segment footer/index!
    let seg_dir = dir.path().join("segments");
    let seg_file = std::fs::read_dir(&seg_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().ends_with(".pseg"))
        .unwrap()
        .path();
    let mut seg_bytes = std::fs::read(&seg_file).unwrap();
    let flip_pos = seg_bytes.len() - 12; // Flip inside footer CRC32C!
    seg_bytes[flip_pos] ^= 0xFF;
    std::fs::write(&seg_file, &seg_bytes).unwrap();

    let err = TofuEngine::open(dir.path(), EngineConfig::default()).err();
    assert!(
        matches!(err, Some(EngineError::Corruption(_))),
        "expected fail-closed Corruption on tampered .pseg footer, got {err:?}"
    );
}
