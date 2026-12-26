//! Unit tests for `oauth`.

use super::*;

#[test]
fn codex_model_headers_emit_required_cloaking_and_refresh_headers_stay_empty() {
    let record = OAuthTokenRecord::from_json(
        &json!({
            "provider": "codex",
            "access_token": "tok-codex",
            "refresh_token": "rt-codex",
            "account_id": "acct-123",
            "expire": 2_000_000_000.0
        }),
        OAuthProviderKind::Codex,
    )
    .unwrap();
    let headers = record.model_headers();
    let has = |k: &str| {
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(has("originator"), Some("codex-tui"));
    assert_eq!(has("chatgpt-account-id"), Some("acct-123"));
    assert!(has("user-agent").is_some_and(|ua| ua.contains("codex-tui")));
    assert!(has("session-id").is_some_and(|s| !s.is_empty()));
    assert!(has("thread-id").is_some_and(|s| !s.is_empty()));
    assert!(record.refresh_headers().is_empty());
}

const TEST_FERNET_KEY: &[u8] = b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

#[derive(Default)]
struct MemStore {
    rows: Mutex<HashMap<(u64, String, String), String>>,
    phases: Mutex<Vec<String>>,
}

impl MemStore {
    fn seed(&self, owner: u64, tenant: &str, secret_ref: &str, doc: &Value) {
        let ct = seal_secret(
            &doc.to_string(),
            owner,
            secret_ref,
            TEST_FERNET_KEY,
            [9u8; 16],
            1_800_000_000,
        )
        .unwrap();
        self.rows
            .lock()
            .unwrap()
            .insert((owner, tenant.to_owned(), secret_ref.to_owned()), ct);
    }

    fn read_json(&self, owner: u64, tenant: &str, secret_ref: &str) -> Value {
        let ct = self
            .rows
            .lock()
            .unwrap()
            .get(&(owner, tenant.to_owned(), secret_ref.to_owned()))
            .cloned()
            .unwrap();
        serde_json::from_str(&open_secret(&ct, owner, secret_ref, TEST_FERNET_KEY).unwrap())
            .unwrap()
    }
}

impl OAuthSecretStore for MemStore {
    fn read_ciphertext(
        &self,
        owner: u64,
        tenant: &str,
        secret_ref: &str,
    ) -> Result<Option<String>, RouteResolveError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .get(&(owner, tenant.to_owned(), secret_ref.to_owned()))
            .cloned())
    }
    fn write_ciphertext(
        &self,
        owner: u64,
        tenant: &str,
        secret_ref: &str,
        ct: &str,
    ) -> Result<(), RouteResolveError> {
        self.rows.lock().unwrap().insert(
            (owner, tenant.to_owned(), secret_ref.to_owned()),
            ct.to_owned(),
        );
        Ok(())
    }
    fn write_ciphertext_with_phase(
        &self,
        owner: u64,
        tenant: &str,
        secret_ref: &str,
        ct: &str,
        phase: &str,
    ) -> Result<(), RouteResolveError> {
        self.phases.lock().unwrap().push(phase.to_owned());
        self.write_ciphertext(owner, tenant, secret_ref, ct)
    }
}

struct HookTransport<F>(F);
impl<F: Fn(&str, &[u8]) -> OAuthHttpResponse + Send + Sync> OAuthRefreshTransport
    for HookTransport<F>
{
    fn post_refresh(
        &self,
        url: &str,
        _: &str,
        body: &[u8],
        _: &[(String, String)],
    ) -> Result<OAuthHttpResponse, String> {
        Ok((self.0)(url, body))
    }
}

fn temp_oauth_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tofu-oauth-cas-{label}-{}-{}",
        std::process::id(),
        now_unix_nanos()
    ));
    std::fs::create_dir_all(dir.join("oauth")).unwrap();
    std::fs::write(dir.join(".secret_encryption.key"), TEST_FERNET_KEY).unwrap();
    dir
}

fn codex_doc(at: &str, rt: &str, expire: f64) -> Value {
    json!({"type": "codex", "provider": "codex", "owner_user_id": 1, "account_id": "acct-1", "access_token": at, "refresh_token": rt, "expire": expire})
}

#[test]
fn terminal_refresh_cas_preserves_and_returns_rotated_storage_token() {
    let now = 1_800_000_000.0;
    let secret_ref = "oauth_11111111111111111111111111111111";
    let store = Arc::new(MemStore::default());
    store.seed(
        1,
        "",
        secret_ref,
        &codex_doc("at1-expired", "rt1", now - 10.0),
    );
    let winner_store = Arc::clone(&store);
    let transport = Arc::new(HookTransport(move |_: &str, body: &[u8]| {
        assert!(String::from_utf8_lossy(body).contains("refresh_token=rt1"));
        winner_store.seed(
            1,
            "",
            secret_ref,
            &codex_doc("at2-fresh", "rt2", now + 3600.0),
        );
        OAuthHttpResponse {
            status: 400,
            body: r#"{"error":"refresh_token_reused"}"#.to_owned(),
        }
    }));
    let mgr = OAuthTokenManager::with_clock(
        Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
        transport,
        SecretKeySource::Explicit(TEST_FERNET_KEY.to_vec()),
        Arc::new(move || now),
    );
    let resolved = mgr
        .resolve_access_token(1, "", secret_ref, OAuthProviderKind::Codex, None)
        .expect("losing refresh must return concurrently rotated rt2");
    assert_eq!(
        (
            resolved.access_token.as_str(),
            resolved.refresh_token.as_str()
        ),
        ("at2-fresh", "rt2")
    );
    let persisted = store.read_json(1, "", secret_ref);
    assert_eq!(
        (&persisted["refresh_token"], &persisted["access_token"]),
        (&json!("rt2"), &json!("at2-fresh"))
    );
    assert!(store.phases.lock().unwrap().is_empty());
}

#[test]
fn terminal_refresh_cas_preserves_rotated_host_file_and_clears_unrotated_dead_token() {
    let now = 1_800_000_000.0;
    let secret_ref = "oauth_22222222222222222222222222222222";
    let cfg = temp_oauth_dir("host-race");
    let codex_file = cfg.join("oauth").join("codex.json");
    let initial = codex_doc("at1-expired", "rt1", now - 10.0);
    std::fs::write(&codex_file, initial.to_string()).unwrap();
    let store = Arc::new(MemStore::default());
    store.seed(1, "", secret_ref, &initial);
    let host_for_winner = codex_file.clone();
    let transport = Arc::new(HookTransport(move |_: &str, _: &[u8]| {
        std::fs::write(
            &host_for_winner,
            codex_doc("at2-host-fresh", "rt2-host", now + 3600.0).to_string(),
        )
        .unwrap();
        OAuthHttpResponse {
            status: 401,
            body: r#"{"error":"invalid_grant"}"#.to_owned(),
        }
    }));
    let mgr = OAuthTokenManager::with_clock(
        Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
        transport,
        SecretKeySource::ConfigDir(cfg.clone()),
        Arc::new(move || now),
    );
    let resolved = mgr
        .resolve_access_token(1, "", secret_ref, OAuthProviderKind::Codex, None)
        .expect("host rotation must rescue losing refresh");
    assert_eq!(
        (
            resolved.access_token.as_str(),
            resolved.refresh_token.as_str()
        ),
        ("at2-host-fresh", "rt2-host")
    );
    let on_disk: Value = serde_json::from_slice(&std::fs::read(&codex_file).unwrap()).unwrap();
    assert_eq!(on_disk["refresh_token"], "rt2-host");

    let mgr_revoke = OAuthTokenManager::with_clock(
        Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
        Arc::new(HookTransport(|_: &str, _: &[u8]| OAuthHttpResponse {
            status: 401,
            body: r#"{"error":"invalid_grant"}"#.to_owned(),
        })),
        SecretKeySource::ConfigDir(cfg.clone()),
        Arc::new(move || now + 7200.0),
    );
    let err = mgr_revoke
        .resolve_access_token(1, "", secret_ref, OAuthProviderKind::Codex, None)
        .unwrap_err();
    assert_eq!(err.kind, RouteResolveErrorKind::CredentialRevoked);
    assert_eq!(store.read_json(1, "", secret_ref)["refresh_token"], "");
    let on_disk: Value = serde_json::from_slice(&std::fs::read(&codex_file).unwrap()).unwrap();
    assert_eq!(on_disk["refresh_token"], "");
    assert!(on_disk["refresh_invalidated_at"].as_f64().is_some());
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn idempotency_keys_within_same_second_are_distinct() {
    let sec_nanos: u128 = 1_800_000_000_000_000_000;
    let k1 = oauth_write_idempotency_key("oauth_ref", "refresh", "ct-a", sec_nanos, 1);
    let k2 = oauth_write_idempotency_key("oauth_ref", "refresh", "ct-b", sec_nanos, 2);
    let k3 = oauth_write_idempotency_key("oauth_ref", "invalidate", "ct-b", sec_nanos, 3);
    let k4 = oauth_write_idempotency_key("oauth_ref", "invalidate", "ct-b", sec_nanos, 4);
    assert_ne!(k1, k2);
    assert_ne!(k2, k3);
    assert_ne!(k3, k4);
    assert!(k1.contains(":refresh:") && k3.contains(":invalidate:"));
}

#[test]
fn concurrent_sync_personal_host_record_temp_paths_do_not_collide() {
    let cfg = temp_oauth_dir("concurrent");
    let codex_file = cfg.join("oauth").join("codex.json");
    let now = 1_800_000_000.0;
    std::fs::write(
        &codex_file,
        codex_doc("at-init", "rt-init", now + 100.0).to_string(),
    )
    .unwrap();
    let mgr = OAuthTokenManager::new(
        Arc::new(MemStore::default()),
        Arc::new(HookTransport(|_: &str, _: &[u8]| OAuthHttpResponse {
            status: 500,
            body: String::new(),
        })),
        SecretKeySource::ConfigDir(cfg.clone()),
    );
    std::thread::scope(|s| {
        for idx in 0..8u64 {
            let mgr = Arc::clone(&mgr);
            s.spawn(move || {
                let rec = OAuthTokenRecord::from_json(
                    &codex_doc(
                        &format!("at-{idx}"),
                        &format!("rt-{idx}"),
                        now + 1000.0 + idx as f64,
                    ),
                    OAuthProviderKind::Codex,
                )
                .unwrap();
                mgr.sync_personal_host_record(1, "", &rec, "rt-init", now);
            });
        }
    });
    let final_doc: Value = serde_json::from_slice(&std::fs::read(&codex_file).unwrap()).unwrap();
    assert_eq!(final_doc["account_id"], "acct-1");
    let leftover_tmps: Vec<_> = std::fs::read_dir(cfg.join("oauth"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(
        leftover_tmps.is_empty(),
        "leftover tmp files: {leftover_tmps:?}"
    );

    let borrowed_before = json!({"type": "codex", "credential_source": "local_codex", "codex_shared_reference": {"kind": "local", "owner_user_id": 1, "account_id": "acct-1"}}).to_string();
    std::fs::write(&codex_file, &borrowed_before).unwrap();
    let rec = OAuthTokenRecord::from_json(
        &codex_doc("at-overwrite", "rt-overwrite", now + 9999.0),
        OAuthProviderKind::Codex,
    )
    .unwrap();
    mgr.sync_personal_host_record(1, "", &rec, "rt-init", now);
    assert_eq!(
        std::fs::read_to_string(&codex_file).unwrap(),
        borrowed_before
    );
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn oauth_refresh_stream_body_respects_max_body_bytes() {
    use std::io::Read;
    use std::sync::atomic::AtomicUsize;

    struct CountingCursor(Vec<u8>, usize, Arc<AtomicUsize>);
    impl Read for CountingCursor {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.len().saturating_sub(self.1).min(buf.len());
            buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            self.2.fetch_add(n, Ordering::SeqCst);
            Ok(n)
        }
    }
    let run = |data: Vec<u8>, limit: usize| {
        let read = Arc::new(AtomicUsize::new(0));
        let res = read_oauth_refresh_body(&mut CountingCursor(data, 0, Arc::clone(&read)), limit);
        (res, read.load(Ordering::SeqCst))
    };

    let limit = 256;
    for over in [limit + 100, limit + 1] {
        let (res, read) = run(vec![b'a'; over], limit);
        assert!(res.unwrap_err().contains("OAuth refresh response"));
        assert_eq!(read, limit + 1);
    }
    for ok_len in [limit, limit - 10, 0] {
        let payload = vec![b'b'; ok_len];
        let (res, read) = run(payload.clone(), limit);
        assert_eq!((res.unwrap(), read), (payload, ok_len));
    }
    assert_eq!(run(Vec::new(), 0), (Ok(Vec::new()), 0));
    let (over0, read0) = run(vec![b'z'; 10], 0);
    assert!(over0.is_err() && read0 == 1);
    assert_eq!(
        run(b"hello".to_vec(), usize::MAX),
        (Ok(b"hello".to_vec()), 5)
    );
}

#[cfg(unix)]
fn run_nonblocking<T: Send + 'static>(
    fifo: &Path,
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    use std::os::unix::fs::OpenOptionsExt as _;
    let (tx, rx) = std::sync::mpsc::channel();
    let h = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(v) => {
            let _ = h.join();
            v
        }
        Err(e) => {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(fifo);
            let _ = h.join();
            panic!("{label}: FIFO failure ({e:?})");
        }
    }
}

#[cfg(unix)]
#[test]
fn host_lock_and_atomic_write_refuse_symlinked_lock_and_target() {
    use std::os::unix::fs::symlink;
    let dir = temp_oauth_dir("nofollow-write");
    let lock_path = dir.join("oauth").join("codex.json.lock");
    let lock_target = dir.join("lock-target");
    std::fs::write(&lock_target, b"lock-target").unwrap();
    symlink(&lock_target, &lock_path).unwrap();
    assert!(acquire_advisory_file_lock(&lock_path).is_none());
    std::fs::remove_file(&lock_path).unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(&lock_path)
        .status()
        .unwrap()
        .success());
    let lp = lock_path.clone();
    assert!(run_nonblocking(&lock_path, "oauth lock", move || {
        acquire_advisory_file_lock(&lp).is_none()
    }));
    std::fs::remove_file(&lock_path).unwrap();

    let host_path = dir.join("oauth").join("codex.json");
    let outside = dir.join("outside-host.json");
    std::fs::write(&outside, br#"{"refresh_token":"keep"}"#).unwrap();
    symlink(&outside, &host_path).unwrap();
    assert!(!write_host_file_atomic(
        &host_path,
        br#"{"refresh_token":"overwrite"}"#
    ));
    assert!(std::fs::symlink_metadata(&host_path)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read(&outside).unwrap(),
        br#"{"refresh_token":"keep"}"#
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn personal_host_record_reads_refuse_symlink_fifo_and_oversized_files() {
    use std::os::unix::fs::symlink;
    let dir = temp_oauth_dir("nofollow-read");
    let host_path = dir.join("oauth").join("claude.json");
    let outside = dir.join("outside-claude.json");
    std::fs::write(&outside, json!({"provider": "claude", "access_token": "target-token", "refresh_token": "target-refresh"}).to_string()).unwrap();
    symlink(&outside, &host_path).unwrap();
    let mgr = OAuthTokenManager::new(
        Arc::new(MemStore::default()),
        Arc::new(HookTransport(|_: &str, _: &[u8]| OAuthHttpResponse {
            status: 500,
            body: String::new(),
        })),
        SecretKeySource::ConfigDir(dir.clone()),
    );
    let sentinel = OAuthTokenRecord::from_json(
        &json!({"format": "tofu.credential-secret/v1", "oauth": "claude"}),
        OAuthProviderKind::Claude,
    )
    .unwrap();
    assert!(mgr
        .resolve_personal_host_record(1, "", &sentinel, 1_800_000_000.0)
        .is_none());

    std::fs::remove_file(&host_path).unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(&host_path)
        .status()
        .unwrap()
        .success());
    let (fm, fs) = (Arc::clone(&mgr), sentinel.clone());
    assert!(run_nonblocking(&host_path, "oauth host record", move || fm
        .resolve_personal_host_record(1, "", &fs, 1_800_000_000.0))
    .is_none());

    std::fs::remove_file(&host_path).unwrap();
    std::fs::write(
        &host_path,
        format!(
            "{{\"provider\":\"claude\",\"access_token\":\"big\"}}{}",
            " ".repeat(MAX_FRAME_BODY_BYTES)
        ),
    )
    .unwrap();
    assert!(mgr
        .resolve_personal_host_record(1, "", &sentinel, 1_800_000_000.0)
        .is_none());
    let _ = std::fs::remove_dir_all(&dir);
}
